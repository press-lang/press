use super::*;
pub(super) const MSG_HELLO: u8 = 1;
pub(super) const MSG_SHUTDOWN: u8 = 4;
// Protocol message types (plugin -> host).
pub(super) const MSG_HELLO_REPLY: u8 = 10;

pub(super) static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One exported function as declared by the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFunction {
    pub name: String,
    /// `"default"` (idle deadline) or `"none"` (long-running, e.g. an event loop).
    #[serde(default = "default_timeout")]
    pub timeout: String,
}

pub(super) fn default_timeout() -> String {
    TIMEOUT_DEFAULT.to_string()
}

/// Magic footer of a `.Rhoplugin` binary. The file ends with the manifest
/// JSON, its length as a little-endian `u64`, and this magic.
const EMBEDDED_MANIFEST_MAGIC: &[u8; 10] = b"RHOPLUGIN1";

/// Append `manifest` to a built plugin binary so the file can be installed
/// without a separate `plugin.json`.
pub fn embed_manifest(path: &Path, manifest: &PluginManifest) -> Result<(), String> {
    use std::io::Write;
    let json = manifest.to_json();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|e| format!("cannot open {} to embed the manifest: {e}", display(path)))?;
    file.write_all(json.as_bytes())
        .and_then(|_| file.write_all(&(json.len() as u64).to_le_bytes()))
        .and_then(|_| file.write_all(EMBEDDED_MANIFEST_MAGIC))
        .map_err(|e| format!("cannot embed the manifest in {}: {e}", display(path)))?;
    Ok(())
}

/// Read the manifest embedded in a `.Rhoplugin` binary.
pub fn read_embedded_manifest(path: &Path) -> Result<PluginManifest, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file =
        fs::File::open(path).map_err(|e| format!("failed to read {}: {e}", display(path)))?;
    let total = file
        .metadata()
        .map_err(|e| format!("failed to read {}: {e}", display(path)))?
        .len();
    let footer_len = 8 + EMBEDDED_MANIFEST_MAGIC.len() as u64;
    if total < footer_len {
        return Err(format!(
            "{} is not a valid {} file (too small for an embedded manifest)",
            display(path),
            PLUGIN_EXTENSION.trim_start_matches('.')
        ));
    }
    file.seek(SeekFrom::End(-(footer_len as i64)))
        .map_err(|e| format!("failed to read {}: {e}", display(path)))?;
    let mut footer = [0u8; 18];
    file.read_exact(&mut footer)
        .map_err(|e| format!("failed to read {}: {e}", display(path)))?;
    if &footer[8..] != EMBEDDED_MANIFEST_MAGIC {
        return Err(format!(
            "{} has no embedded plugin manifest; rebuild it with `rho build`",
            display(path)
        ));
    }
    let json_len = u64::from_le_bytes(footer[..8].try_into().expect("8 bytes"));
    if json_len == 0 || json_len > total - footer_len {
        return Err(format!("{} has a corrupt embedded manifest", display(path)));
    }
    let json_start = total - footer_len - json_len;
    file.seek(SeekFrom::Start(json_start))
        .map_err(|e| format!("failed to read {}: {e}", display(path)))?;
    let mut json = vec![0u8; json_len as usize];
    file.read_exact(&mut json)
        .map_err(|e| format!("failed to read {}: {e}", display(path)))?;
    let text = String::from_utf8(json)
        .map_err(|e| format!("{} has a non-UTF-8 embedded manifest: {e}", display(path)))?;
    PluginManifest::parse(&text, path)
}

/// The declarative half of a plugin: `plugin.json`.
///
/// Unknown fields are rejected rather than ignored, so a manifest written for a
/// future schema cannot be installed and then mean something else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub manifest_version: u64,
    pub protocol: u64,
    pub tag: String,
    pub version: String,
    /// Executable path relative to the directory holding `plugin.json`,
    /// always `bin/<name>`.
    pub executable: String,
    pub functions: Vec<PluginFunction>,
    /// Optional build step, run with `sh -c` in the source directory when
    /// installing from a plugin project whose executable is not built yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_command: Option<String>,
}

impl PluginManifest {
    /// Parse and validate manifest text. `origin` appears in error messages.
    pub fn parse(text: &str, origin: &Path) -> Result<Self, String> {
        let manifest: PluginManifest = serde_json::from_str(text)
            .map_err(|e| format!("malformed {}: {}", display(origin), e))?;
        manifest
            .validate()
            .map_err(|e| format!("{}: {e}", display(origin)))?;
        Ok(manifest)
    }

    /// Validate identity, tag and version rules, export names, and the
    /// executable path.
    pub fn validate(&self) -> Result<(), String> {
        if self.manifest_version != MANIFEST_VERSION {
            return Err(format!(
                "manifest_version {} is not supported; this rho speaks manifest version {}",
                self.manifest_version, MANIFEST_VERSION
            ));
        }
        if self.protocol != PROTOCOL_VERSION as u64 {
            return Err(format!(
                "plugin {}: protocol {} is not supported; this rho speaks protocol {}",
                self.tag, self.protocol, PROTOCOL_VERSION
            ));
        }
        validate_tag(&self.tag)?;
        validate_version(&self.version).map_err(|e| format!("plugin {}: {e}", self.tag))?;
        validate_executable(&self.executable).map_err(|e| format!("plugin {}: {e}", self.tag))?;
        if self.functions.is_empty() {
            return Err(format!("plugin {}: declares no functions", self.tag));
        }
        let mut seen: Vec<&str> = Vec::new();
        for f in &self.functions {
            validate_function_name(&f.name).map_err(|e| format!("plugin {}: {e}", self.tag))?;
            if f.timeout != TIMEOUT_DEFAULT && f.timeout != TIMEOUT_NONE {
                return Err(format!(
                    "plugin {}: function `{}` has timeout `{}`; expected \"{TIMEOUT_DEFAULT}\" or \
                     \"{TIMEOUT_NONE}\"",
                    self.tag, f.name, f.timeout
                ));
            }
            if seen.contains(&f.name.as_str()) {
                return Err(format!(
                    "plugin {}: function `{}` is declared twice",
                    self.tag, f.name
                ));
            }
            seen.push(f.name.as_str());
        }
        Ok(())
    }

    /// Declared export names, in manifest order.
    pub fn function_names(&self) -> Vec<&str> {
        self.functions.iter().map(|f| f.name.as_str()).collect()
    }

    /// Timeout policy for one declared export.
    pub fn timeout_for(&self, function: &str) -> Option<&str> {
        self.functions
            .iter()
            .find(|f| f.name == function)
            .map(|f| f.timeout.as_str())
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a validated manifest serializes")
    }
}

/// A plugin installed in the store: its validated manifest plus the address and
/// digest of its executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    /// `plugins/<tag>/<version>/`, the directory holding `plugin.json`.
    pub dir: PathBuf,
    /// Absolute path of the installed executable.
    pub exe: PathBuf,
    /// SHA-256 of the installed executable; the lockfile pins against it.
    pub sha256: String,
}

impl InstalledPlugin {
    pub fn tag(&self) -> &str {
        &self.manifest.tag
    }

    pub fn version(&self) -> &str {
        &self.manifest.version
    }

    /// Whether the installed file still matches the recorded digest.
    pub fn digest_matches(&self) -> Result<bool, String> {
        Ok(sha256_file(&self.exe)? == self.sha256)
    }

    /// Whether this plugin exports `function` according to its manifest.
    pub fn exports(&self, function: &str) -> bool {
        self.manifest.functions.iter().any(|f| f.name == function)
    }
}

// ---------------------------------------------------------------------------
// Naming rules (PROTOCOL.md "Identity and tags")
// ---------------------------------------------------------------------------

/// Tag rule: `[A-Za-z][A-Za-z0-9_]{0,63}`, not reserved, and not a language
/// key or alias in the registry. The comparison is case-insensitive on purpose:
/// dispatch folds case, so `@Python` and a plugin tagged `python` would be the
/// same tag.
pub fn validate_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty() {
        return Err("plugin tag must not be empty".to_string());
    }
    if tag.len() > 64 {
        return Err(format!(
            "plugin tag `{tag}` is too long ({} characters, limit 64)",
            tag.len()
        ));
    }
    let mut chars = tag.chars();
    let first = chars.next().expect("non-empty");
    if !first.is_ascii_alphabetic() {
        return Err(format!("plugin tag `{tag}` must start with a letter"));
    }
    if !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "plugin tag `{tag}` may only contain ASCII letters, digits and underscores"
        ));
    }
    if RESERVED_TAGS.contains(&tag.to_ascii_lowercase().as_str()) {
        return Err(format!(
            "plugin tag `{tag}` is reserved by the press language; choose another name"
        ));
    }
    if let Some(def) = language_conflict(tag) {
        return Err(format!(
            "plugin tag `{tag}` collides with the `{}` language ecosystem; plugin tags must be \
             unique across ecosystems and plugins",
            def.key
        ));
    }
    Ok(())
}

/// A tag is also a directory name under `plugins/`, so it must not be a hidden
/// or staging name.
pub fn validate_tag_dir(tag: &str) -> Result<(), String> {
    validate_tag(tag)?;
    if tag.starts_with('.') {
        return Err(format!("plugin tag `{tag}` is not a usable directory name"));
    }
    Ok(())
}

/// Version rule: `[0-9A-Za-z][0-9A-Za-z._+-]{0,63}`, never starting with a dot,
/// never a path.
pub fn validate_version(version: &str) -> Result<(), String> {
    if version.is_empty() {
        return Err("plugin version must not be empty".to_string());
    }
    if version.len() > 64 {
        return Err(format!(
            "plugin version `{version}` is too long ({} characters, limit 64)",
            version.len()
        ));
    }
    if version.starts_with('.') {
        return Err(format!(
            "plugin version `{version}` must not start with a dot"
        ));
    }
    let mut chars = version.chars();
    let first = chars.next().expect("non-empty");
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "plugin version `{version}` must start with a letter or digit"
        ));
    }
    if !version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
    {
        return Err(format!(
            "plugin version `{version}` may only contain letters, digits, dots, underscores, \
             plus and minus"
        ));
    }
    Ok(())
}

/// Function name rule: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn validate_function_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("function name must not be empty".to_string());
    }
    let mut chars = name.chars();
    let first = chars.next().expect("non-empty");
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(format!(
            "function name `{name}` must start with a letter or `_`"
        ));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "function name `{name}` may only contain letters, digits and underscores"
        ));
    }
    Ok(())
}

/// Executable rule: exactly `bin/<name>`, relative to `plugin.json`.
pub fn validate_executable(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("executable must not be empty".to_string());
    }
    if path.starts_with('/') || path.contains('\\') {
        return Err(format!(
            "executable `{path}` must be a relative path with no backslashes"
        ));
    }
    let parts: Vec<Component<'_>> = Path::new(path).components().collect();
    let ok = matches!(
        parts.as_slice(),
        [Component::Normal(bin), Component::Normal(_)] if bin.to_str() == Some("bin")
    );
    if !ok {
        return Err(format!(
            "executable `{path}` must be a path like bin/<name> relative to plugin.json"
        ));
    }
    Ok(())
}

/// The ecosystem entry this tag would collide with, comparing keys and aliases
/// case-insensitively.
pub fn language_conflict(tag: &str) -> Option<ecosystem::LanguageDef> {
    let lowered = tag.to_ascii_lowercase();
    ecosystem::environment_languages().into_iter().find(|def| {
        def.key.to_ascii_lowercase() == lowered
            || def
                .aliases
                .iter()
                .any(|a| a.to_ascii_lowercase() == lowered)
    })
}

// ---------------------------------------------------------------------------
// Store paths
// ---------------------------------------------------------------------------

/// Directory holding every version of one tag.
pub fn tag_dir(store: &EnvironmentStore, tag: &str) -> PathBuf {
    store.plugins_dir().join(tag)
}

/// Directory of one installed plugin version; holds `plugin.json` and `bin/`.
pub fn plugin_dir(store: &EnvironmentStore, tag: &str, version: &str) -> PathBuf {
    tag_dir(store, tag).join(version)
}

/// Installed versions of one tag, sorted by version string.
pub fn plugin_versions(store: &EnvironmentStore, tag: &str) -> Vec<String> {
    let dir = tag_dir(store, tag);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut versions: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            (e.path().is_dir() && !name.starts_with('.')).then_some(name)
        })
        .collect();
    versions.sort();
    versions
}

/// Fresh staging directory for an atomic install, inside the tag directory so
/// the final rename cannot cross a filesystem boundary.
pub(super) fn staging_dir(store: &EnvironmentStore, tag: &str) -> PathBuf {
    let n = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    tag_dir(store, tag).join(format!(".stage-{}-{n}", std::process::id()))
}

/// Tags already present in the store under a different capitalization, which
/// would be the same dispatch tag.
pub fn tag_capitalization_conflict(store: &EnvironmentStore, tag: &str) -> Option<String> {
    let Ok(entries) = fs::read_dir(store.plugins_dir()) else {
        return None;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        if name != tag && name.eq_ignore_ascii_case(tag) {
            return Some(name);
        }
    }
    None
}

