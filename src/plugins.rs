//! Installed plugins, their manifests, and the project-level plugin lockfile.
//!
//! A plugin is a tagged set of Press-callable functions shipped as an
//! executable. It is installed under the rho store at
//! `plugins/<tag>/<version>/` and run as a persistent child process speaking the
//! framed protocol documented in `press-rs-lib/PROTOCOL.md`. Plugins are never
//! linked into a Press program: the compiled program talks to the plugin
//! process at run time.
//!
//! Install location follows the store root, so `PRESS_RHO_HOME` moves plugins
//! together with language environments and shims.
//!
//! Which plugin a *build* may use is decided by the tracked project lockfile
//! (`press-plugins.json`), not by whatever happens to be in the shared store:
//! every pin records a version and the digest of the executable it was made
//! from. `rho build` never installs, fetches, or builds a plugin.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::ecosystem;
use crate::environment::EnvironmentStore;

/// Manifest schema version this rho understands.
pub const MANIFEST_VERSION: u64 = 1;
/// Host/plugin protocol version this rho speaks.
pub const PROTOCOL_VERSION: u16 = 1;
/// Name of the manifest file inside a plugin directory.
pub const MANIFEST_FILE: &str = "plugin.json";
/// Tracked project file recording which plugin version a build must use.
pub const LOCK_FILE: &str = "press-plugins.json";

/// Manifest timeout spellings.
pub const TIMEOUT_DEFAULT: &str = "default";
pub const TIMEOUT_NONE: &str = "none";

/// Idle deadline for `"default"` calls when the environment does not override
/// it. A frame in either direction resets the deadline.
pub const DEFAULT_IDLE_MS: u64 = 10_000;
/// Budget for the install handshake (`HELLO` -> `HELLO_REPLY`).
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Graceful shutdown budget before `SIGKILL`.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest frame the host will accept, matching `PROTOCOL.md`.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

/// Words a plugin may never own. The first group are language keywords and
/// builtins that would read wrong with `@` after them; the second are store
/// directory names that are not languages.
pub const RESERVED_TAGS: &[&str] = &[
    "press", "rho", "shim", "shims", "plugin", "plugins", "steal", "use", "arr", "len", "get",
    "set", "true", "false", "null",
];

// Protocol message types (host -> plugin).
const MSG_HELLO: u8 = 1;
const MSG_SHUTDOWN: u8 = 4;
// Protocol message types (plugin -> host).
const MSG_HELLO_REPLY: u8 = 10;

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One exported function as declared by the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFunction {
    pub name: String,
    /// `"default"` (idle deadline) or `"none"` (long-running, e.g. an event loop).
    #[serde(default = "default_timeout")]
    pub timeout: String,
}

fn default_timeout() -> String {
    TIMEOUT_DEFAULT.to_string()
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
fn staging_dir(store: &EnvironmentStore, tag: &str) -> PathBuf {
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

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

/// Where an install came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallSource {
    /// The directory the manifest lives in; the payload is relative to it.
    pub directory: PathBuf,
    /// The manifest file that was read.
    pub manifest_path: PathBuf,
}

/// What `rho manage plugins install` would write, computed without running anything.
#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub manifest: PluginManifest,
    pub source: InstallSource,
    /// Absolute path of the payload executable in the source directory.
    pub exe: PathBuf,
    /// Digest of the payload; empty when `build_command` must run first.
    pub sha256: String,
    /// Final install directory inside the store.
    pub target_dir: PathBuf,
    /// True while the payload has to be built before it can be installed.
    pub needs_build: bool,
    /// True when this version is already installed and would be replaced.
    pub replaces: bool,
}

/// Resolve a path that may be a plugin directory or a `plugin.json` file.
pub fn locate_manifest(path: &Path) -> Result<InstallSource, String> {
    if path.is_dir() {
        let manifest_path = path.join(MANIFEST_FILE);
        if !manifest_path.is_file() {
            return Err(format!("no {} found in {}", MANIFEST_FILE, display(path)));
        }
        return Ok(InstallSource {
            directory: path.to_path_buf(),
            manifest_path,
        });
    }
    if !path.is_file() {
        return Err(format!("no plugin found at {}", display(path)));
    }
    if path.file_name().and_then(|n| n.to_str()) != Some(MANIFEST_FILE) {
        return Err(format!(
            "{} is not a {MANIFEST_FILE} file; pass the directory holding it",
            display(path)
        ));
    }
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(InstallSource {
        directory,
        manifest_path: path.to_path_buf(),
    })
}

/// Read and validate a manifest and its payload. Nothing is written and nothing
/// is run; this is also what `rho manage plugins install` reports.
pub fn plan_install(store: &EnvironmentStore, path: &Path) -> Result<InstallPlan, String> {
    let source = locate_manifest(path)?;
    let text = fs::read_to_string(&source.manifest_path)
        .map_err(|e| format!("failed to read {}: {}", display(&source.manifest_path), e))?;
    let manifest = PluginManifest::parse(&text, &source.manifest_path)?;

    let exe = source.directory.join(&manifest.executable);
    let needs_build = !exe.is_file();
    if needs_build && manifest.build_command.is_none() {
        return Err(format!(
            "plugin {}: executable {} is missing from {} and the manifest declares no \
             build_command",
            manifest.tag,
            manifest.executable,
            display(&source.directory)
        ));
    }
    let sha256 = if needs_build {
        String::new()
    } else {
        check_executable(&exe, &manifest.tag)?;
        sha256_file(&exe)?
    };
    if let Some(other) = tag_capitalization_conflict(store, &manifest.tag) {
        return Err(format!(
            "plugin tag `{}` collides with the already installed tag `{other}`; tags differ only \
             in capitalization",
            manifest.tag
        ));
    }
    let target_dir = plugin_dir(store, &manifest.tag, &manifest.version);
    Ok(InstallPlan {
        replaces: plugin_versions(store, &manifest.tag).contains(&manifest.version),
        manifest,
        source,
        exe,
        sha256,
        target_dir,
        needs_build,
    })
}

/// Human-readable account of an install, printed before any third-party code
/// runs. This is the trust decision the user is being asked to make.
pub fn describe_install(plan: &InstallPlan) -> String {
    let mut out = String::new();
    out.push_str(&format!("tag        : {}\n", plan.manifest.tag));
    out.push_str(&format!("version    : {}\n", plan.manifest.version));
    out.push_str(&format!(
        "source     : {}\n",
        display(&plan.source.directory)
    ));
    out.push_str(&format!("executable : {}\n", display(&plan.exe)));
    if plan.sha256.is_empty() {
        out.push_str("sha256     : (payload not built yet)\n");
    } else {
        out.push_str(&format!("sha256     : {}\n", plan.sha256));
    }
    out.push_str(&format!(
        "functions  : {}\n",
        plan.manifest
            .functions
            .iter()
            .map(|f| format!("{}[{timeout}]", f.name, timeout = f.timeout))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push_str(&format!(
        "protocol   : {} (this rho speaks {PROTOCOL_VERSION})\n",
        plan.manifest.protocol
    ));
    out.push_str(&format!("install to : {}\n", display(&plan.target_dir)));
    if let Some(cmd) = &plan.manifest.build_command {
        out.push_str(&format!("build step : {cmd}\n"));
    }
    if plan.replaces {
        out.push_str("note       : this version is already installed and would be replaced\n");
    }
    out.push_str(&format!(
        "\nInstalling means rho will run this executable to check it, and every Press\n\
         program that calls @{tag} will run it as a child process. It is not sandboxed.\n\
         Install it from the `rho manage plugins` manager, which asks before running anything.\n",
        tag = plan.manifest.tag
    ));
    out
}

/// Stage the payload, prove it against its manifest with a handshake, then
/// publish it atomically.
///
/// `trust` must be true, because the handshake runs third-party code. Without
/// it callers should print [`describe_install`] and stop. Replacing an installed
/// version requires `force`.
pub fn install(
    store: &EnvironmentStore,
    path: &Path,
    trust: bool,
    force: bool,
) -> Result<InstalledPlugin, String> {
    let mut plan = plan_install(store, path)?;
    if !trust {
        return Err(format!("not installed.\n{}", describe_install(&plan)));
    }
    if plan.replaces && !force {
        return Err(format!(
            "plugin {} {} is already installed at {}; replace it from `rho manage plugins`",
            plan.manifest.tag,
            plan.manifest.version,
            display(&plan.target_dir)
        ));
    }

    if plan.needs_build {
        let cmd = plan
            .manifest
            .build_command
            .clone()
            .expect("plan_install required build_command");
        run_build_command(&plan.source.directory, &cmd, &plan.manifest.tag)?;
        if !plan.exe.is_file() {
            return Err(format!(
                "plugin {}: the build step finished but {} still does not exist",
                plan.manifest.tag, plan.manifest.executable
            ));
        }
        plan.needs_build = false;
    }
    check_executable(&plan.exe, &plan.manifest.tag)?;
    plan.sha256 = sha256_file(&plan.exe)?;

    if force {
        remove(store, &plan.manifest.tag, Some(&plan.manifest.version))?;
    }
    fs::create_dir_all(tag_dir(store, &plan.manifest.tag)).map_err(|e| {
        format!(
            "failed to create {}: {}",
            display(&tag_dir(store, &plan.manifest.tag)),
            e
        )
    })?;

    let staging = staging_dir(store, &plan.manifest.tag);
    let result = install_staged(&plan, &staging).and_then(|plugin| {
        let _ = fs::remove_dir_all(&staging);
        Ok(plugin)
    });
    if result.is_err() {
        // A failed install must leave nothing behind, not even the tag
        // directory the staging area needed.
        let _ = fs::remove_dir_all(&staging);
        let dir = tag_dir(store, &plan.manifest.tag);
        if fs::read_dir(&dir)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
        {
            let _ = fs::remove_dir(&dir);
        }
    }
    result
}

fn install_staged(plan: &InstallPlan, staging: &Path) -> Result<InstalledPlugin, String> {
    let tag = plan.manifest.tag.as_str();
    fs::create_dir_all(staging.join("bin"))
        .map_err(|e| format!("failed to create {}: {}", display(staging), e))?;
    let staged_exe = staging.join(&plan.manifest.executable);
    fs::copy(&plan.exe, &staged_exe)
        .map_err(|e| format!("plugin {tag}: failed to copy the executable: {e}"))?;
    set_executable_bit(&staged_exe, tag)?;
    // The staged manifest is the validated model, not the author's text: it is
    // what later builds and `rho manage plugins inspect` read.
    fs::write(staging.join(MANIFEST_FILE), plan.manifest.to_json())
        .map_err(|e| format!("plugin {tag}: failed to write the staged manifest: {e}"))?;

    // Prove the binary agrees with its declaration before it becomes visible.
    handshake(&staged_exe, &plan.manifest)?;

    let staged = sha256_file(&staged_exe)?;
    if staged != plan.sha256 {
        return Err(format!(
            "plugin {tag}: the staged executable digest {staged} differs from the source digest {}",
            plan.sha256
        ));
    }
    if let Some(parent) = plan.target_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {}", display(parent), e))?;
    }
    fs::rename(staging, &plan.target_dir).map_err(|e| {
        format!(
            "plugin {tag}: failed to publish {}: {e}",
            display(&plan.target_dir)
        )
    })?;
    Ok(InstalledPlugin {
        manifest: plan.manifest.clone(),
        exe: plan.target_dir.join(&plan.manifest.executable),
        dir: plan.target_dir.clone(),
        sha256: staged,
    })
}

fn run_build_command(dir: &Path, command: &str, tag: &str) -> Result<(), String> {
    // Output is captured rather than inherited: installs run inside the
    // plugin manager's full-screen terminal, where stray output would corrupt
    // the display. The tail is reported only if the build fails.
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("plugin {tag}: failed to run the build step: {e}"))?;
    if !output.status.success() {
        let log = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        let lines: Vec<&str> = log.lines().chain(err.lines()).collect();
        let tail = lines[lines.len().saturating_sub(20)..].join("\n");
        return Err(format!(
            "plugin {tag}: the build step failed ({}): {command}\n{tail}",
            output.status
        ));
    }
    Ok(())
}

fn set_executable_bit(path: &Path, tag: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta =
            fs::metadata(path).map_err(|e| format!("plugin {tag}: cannot read {tag}: {e}"))?;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(meta.permissions().mode() | 0o111),
        )
        .map_err(|e| format!("plugin {tag}: failed to make the executable runnable: {e}"))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, tag);
    }
    Ok(())
}

fn check_executable(path: &Path, tag: &str) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("plugin {tag}: {}: {e}", display(path)))?;
    if !meta.is_file() {
        return Err(format!(
            "plugin {tag}: {} is not a regular file",
            display(path)
        ));
    }
    if meta.len() == 0 {
        return Err(format!("plugin {tag}: {} is empty", display(path)));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!("plugin {tag}: {} is not executable", display(path)));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
    }
    Ok(())
}

/// Read, validate and digest one installed plugin directory.
pub fn read_plugin_dir(dir: &Path) -> Result<InstalledPlugin, String> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed to read {}: {}", display(&manifest_path), e))?;
    let manifest = PluginManifest::parse(&text, &manifest_path)?;
    let exe = dir.join(&manifest.executable);
    check_executable(&exe, &manifest.tag)?;
    let sha256 = sha256_file(&exe)?;
    Ok(InstalledPlugin {
        manifest,
        dir: dir.to_path_buf(),
        exe,
        sha256,
    })
}

/// Every installed plugin, one entry per installed version, plus a note for
/// each directory that failed validation. A broken install cannot hide the
/// healthy ones.
pub fn list(store: &EnvironmentStore) -> (Vec<InstalledPlugin>, Vec<String>) {
    let mut plugins = Vec::new();
    let mut broken = Vec::new();
    let entries = match fs::read_dir(store.plugins_dir()) {
        Ok(entries) => entries,
        Err(_) => return (plugins, broken),
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !dir.is_dir() || name.starts_with('.') {
            continue;
        }
        if let Err(e) = validate_tag_dir(&name) {
            broken.push(format!("{}: {e}", display(&dir)));
            continue;
        }
        for version in plugin_versions(store, &name) {
            let version_dir = plugin_dir(store, &name, &version);
            match read_plugin_dir(&version_dir) {
                // The directory name is where rho puts a plugin, so a manifest
                // that disagrees with it is broken even if it is valid on its own.
                Ok(plugin) if plugin.tag() == name && plugin.version() == version => {
                    plugins.push(plugin)
                }
                Ok(plugin) => broken.push(format!(
                    "{}: manifest says {} {} but it is installed as {name} {version}",
                    display(&version_dir),
                    plugin.tag(),
                    plugin.version()
                )),
                Err(e) => broken.push(format!("{}: {e}", display(&version_dir))),
            }
        }
    }
    plugins.sort_by(|a, b| {
        a.tag()
            .cmp(b.tag())
            .then_with(|| a.version().cmp(b.version()))
    });
    (plugins, broken)
}

/// One installed plugin by tag, optionally by version. Without a version the
/// only installed one is used, and more than one is an error that says what to
/// pin.
pub fn find(
    store: &EnvironmentStore,
    tag: &str,
    version: Option<&str>,
) -> Result<InstalledPlugin, String> {
    validate_tag_dir(tag)?;
    let tag_dir = tag_dir(store, tag);
    // Find the actual tag directory case-insensitively
    let actual_tag = if tag_dir.exists() {
        tag.to_string()
    } else {
        // Search for a directory with matching name case-insensitively
        let parent = store.plugins_dir();
        let mut found = None;
        if let Ok(entries) = fs::read_dir(&parent) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.eq_ignore_ascii_case(tag) && entry.path().is_dir() {
                    found = Some(name);
                    break;
                }
            }
        }
        found.ok_or_else(|| {
            format!(
                "plugin `{tag}` is not installed in {}; install it with `rho manage plugins`",
                display(&store.plugins_dir())
            )
        })?
    };
    let versions = match version {
        Some(v) => {
            validate_version(v)?;
            vec![v.to_string()]
        }
        None => plugin_versions(store, &actual_tag),
    };
    if versions.is_empty() {
        return Err(format!(
            "plugin `{tag}` is not installed in {}; install it with `rho manage plugins`",
            display(&store.plugins_dir())
        ));
    }
    let mut found = Vec::new();
    for v in &versions {
        let dir = plugin_dir(store, &actual_tag, v);
        if !dir.is_dir() {
            return Err(format!(
                "plugin `{tag}` version {v} is not installed in {} (install it with `rho manage plugins`)",
                display(&dir)
            ));
        }
        found.push(read_plugin_dir(&dir)?);
    }
    if found.len() == 1 {
        return Ok(found.pop().expect("length 1"));
    }
    Err(format!(
        "plugin `{tag}` has several installed versions ({}); pin one with `rho manage plugins pin {tag} \
         <version>`",
        versions.join(", ")
    ))
}

/// Remove one installed version, or every version of a tag.
pub fn remove(
    store: &EnvironmentStore,
    tag: &str,
    version: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    validate_tag_dir(tag)?;
    let mut removed = Vec::new();
    let versions: Vec<String> = match version {
        Some(v) => {
            validate_version(v)?;
            let dir = plugin_dir(store, tag, v);
            if !dir.is_dir() {
                return Err(format!(
                    "plugin {tag} {v} is not installed (looked in {})",
                    display(&dir)
                ));
            }
            vec![v.to_string()]
        }
        None => {
            let versions = plugin_versions(store, tag);
            if versions.is_empty() {
                return Err(format!(
                    "plugin {tag} is not installed (looked in {})",
                    display(&tag_dir(store, tag))
                ));
            }
            versions
        }
    };
    for v in versions {
        let dir = plugin_dir(store, tag, &v);
        fs::remove_dir_all(&dir).map_err(|e| format!("failed to remove {}: {e}", display(&dir)))?;
        removed.push(dir);
    }
    // Leave no empty tag directory behind, or `rho manage plugins list` would show a tag
    // with no versions.
    let dir = tag_dir(store, tag);
    if fs::read_dir(&dir)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false)
    {
        let _ = fs::remove_dir(&dir);
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// Build-time view of the store
// ---------------------------------------------------------------------------

/// One tag a build resolved to an installed plugin, ready to be baked into the
/// generated host config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginBinding {
    pub tag: String,
    pub version: String,
    /// Absolute path of the executable the program will spawn.
    pub exe: PathBuf,
    pub sha256: String,
    /// `(function, idle timeout in milliseconds)`; zero means no deadline.
    pub functions: Vec<(String, u64)>,
}

impl PluginBinding {
    pub fn exports(&self, function: &str) -> bool {
        self.functions.iter().any(|(name, _)| name == function)
    }

    pub fn function_names(&self) -> Vec<&str> {
        self.functions
            .iter()
            .map(|(name, _)| name.as_str())
            .collect()
    }
}

/// Resolve every tag a project actually uses against its lockfile and the
/// store. Errors here are build errors: a pinned plugin that is not installed,
/// a tag that is not pinned at all, and a digest that no longer matches are all
/// rejected rather than quietly repaired.
pub fn bindings_for(
    store: &EnvironmentStore,
    lock: &PluginLock,
    tags_used: &[String],
) -> Result<Vec<PluginBinding>, String> {
    let idle = idle_timeout_ms();
    let mut out = Vec::new();
    for tag in tags_used {
        if lock.pinned(tag).is_none() {
            continue; // not a plugin tag: the shim path handles it
        }
        // A registry entry cannot be shadowed by a plugin of the same name, even
        // if the plugin was installed before the registry gained that language.
        if let Some(def) = language_conflict(tag) {
            return Err(format!(
                "plugin tag `{tag}` collides with the `{}` language ecosystem",
                def.key
            ));
        }
        let plugin = lock.resolve(store, tag)?;
        if !plugin.tag().eq_ignore_ascii_case(tag) {
            return Err(format!(
                "plugin pinned as `{tag}` reports the tag `{}`",
                plugin.tag()
            ));
        }
        let mut functions = Vec::new();
        for f in &plugin.manifest.functions {
            let ms = match f.timeout.as_str() {
                TIMEOUT_NONE => 0,
                _ => idle,
            };
            functions.push((f.name.clone(), ms));
        }
        out.push(PluginBinding {
            tag: plugin.manifest.tag.clone(),
            version: plugin.manifest.version.clone(),
            exe: plugin.exe,
            sha256: plugin.sha256,
            functions,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Project pinning: press-plugins.json
// ---------------------------------------------------------------------------

/// One pinned plugin. The digest makes the pin reproducible: a build refuses an
/// installed executable that does not match it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPin {
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
    /// Where the plugin came from, recorded for whoever reads the lockfile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// The tracked project-level plugin manifest. `rho build` reads it and never
/// rewrites it, and it is separate from `rho.list` (generated from `steal()`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLock {
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginPin>,
}

impl PluginLock {
    pub fn path(root: &Path) -> PathBuf {
        root.join(LOCK_FILE)
    }

    /// Load the lockfile. A missing file means "no plugin dependencies"; a
    /// malformed one is an error, because silently resetting it would drop the
    /// project's trust decisions.
    pub fn load(root: &Path) -> Result<Self, String> {
        let path = Self::path(root);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", display(&path)))?;
        let lock: PluginLock = serde_json::from_str(&text)
            .map_err(|e| format!("malformed {}: {e}", display(&path)))?;
        for (tag, pin) in &lock.plugins {
            validate_tag(tag).map_err(|e| format!("{}: {e}", display(&path)))?;
            validate_version(&pin.version).map_err(|e| format!("{}: {e}", display(&path)))?;
        }
        Ok(lock)
    }

    /// Write the lockfile atomically: a build may be reading it concurrently.
    pub fn save(&self, root: &Path) -> Result<PathBuf, String> {
        let path = Self::path(root);
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize {LOCK_FILE}: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, format!("{text}\n"))
            .map_err(|e| format!("failed to write {}: {e}", display(&tmp)))?;
        fs::rename(&tmp, &path).map_err(|e| format!("failed to update {}: {e}", display(&path)))?;
        Ok(path)
    }

    pub fn pinned(&self, tag: &str) -> Option<&PluginPin> {
        self.plugins.get(&tag.to_ascii_lowercase())
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn tags(&self) -> Vec<String> {
        self.plugins.keys().cloned().collect()
    }

    /// Pin one installed plugin, replacing any previous pin for that tag.
    pub fn pin(
        &mut self,
        store: &EnvironmentStore,
        tag: &str,
        version: Option<&str>,
        source: Option<String>,
    ) -> Result<PluginPin, String> {
        let plugin = find(store, tag, version)?;
        let pin = PluginPin {
            version: plugin.version().to_string(),
            sha256: plugin.sha256.clone(),
            source,
        };
        self.plugins
            .insert(plugin.tag().to_ascii_lowercase(), pin.clone());
        Ok(pin)
    }

    pub fn unpin(&mut self, tag: &str) -> bool {
        self.plugins.remove(&tag.to_ascii_lowercase()).is_some()
    }

    /// The installed plugin a build must use for `tag`, validated against the
    /// pin.
    pub fn resolve(&self, store: &EnvironmentStore, tag: &str) -> Result<InstalledPlugin, String> {
        let lowered = tag.to_ascii_lowercase();
        let pin = self.plugins.get(&lowered).ok_or_else(|| {
            format!(
                "plugin `{tag}` is used by this project but not pinned in {LOCK_FILE}; run `rho \
                 plugin pin {tag} <version>`"
            )
        })?;
        let plugin = find(store, tag, Some(&pin.version))?;
        if !pin.sha256.is_empty() && plugin.sha256 != pin.sha256 {
            return Err(format!(
                "plugin {tag}: pinned digest {} does not match the installed executable ({}); \
                 install the intended build and re-run `rho manage plugins pin {tag} {}`",
                pin.sha256, plugin.sha256, pin.version
            ));
        }
        check_executable(&plugin.exe, tag)?;
        Ok(plugin)
    }
}

// ---------------------------------------------------------------------------
// Host side of the protocol
// ---------------------------------------------------------------------------

/// Spawn a plugin process. stdin/stdout carry frames; stderr is inherited so
/// plugin logs reach the terminal (or whatever the build redirected).
///
/// A file that was just written can briefly be "busy" (ETXTBSY) while another
/// thread forks a child that still holds its write descriptor, so that one
/// error is retried for a short, bounded time.
fn spawn_plugin(exe: &Path, tag: &str) -> Result<Child, String> {
    let mut attempts = 0;
    loop {
        let result = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn();
        match result {
            Err(e) if e.raw_os_error() == Some(26) && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => {
                return other
                    .map_err(|e| format!("plugin {tag}: failed to start {}: {e}", display(exe)))
            }
        }
    }
}

/// Introduce ourselves to a staged plugin and require that its answer agrees
/// with its manifest. This is the validation step of an install: rho does not
/// infer a plugin's identity from arbitrary executable behaviour, it checks the
/// declaration against the binary.
pub fn handshake(exe: &Path, manifest: &PluginManifest) -> Result<(), String> {
    let tag = manifest.tag.as_str();
    let mut child = spawn_plugin(exe, tag)?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("plugin {tag}: no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("plugin {tag}: no stdout"))?;

    let mut hello = vec![MSG_HELLO];
    hello.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    let mut stdin = stdin;
    if let Err(e) = write_frame(&mut stdin, &hello) {
        kill(&mut child);
        return Err(format!("plugin {tag}: failed to send HELLO: {e}"));
    }

    let result = match read_frame_with_timeout(stdout, HELLO_TIMEOUT, tag) {
        Ok(None) => Err(format!(
            "plugin {tag}: closed the connection without answering HELLO"
        )),
        Ok(Some(payload)) => check_hello_reply(&payload, manifest),
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            let _ = write_frame(&mut stdin, &[MSG_SHUTDOWN]);
            let _ = stdin.flush();
            drop(stdin);
            let _ = stdin_closed(&mut child, tag);
            Ok(())
        }
        Err(e) => {
            kill(&mut child);
            Err(e)
        }
    }
}

fn stdin_closed(child: &mut Child, tag: &str) -> Result<(), String> {
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("plugin {tag}: exited {status} after SHUTDOWN"))
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                kill(child);
                return Err(format!(
                    "plugin {tag}: did not exit within {} s of SHUTDOWN",
                    SHUTDOWN_TIMEOUT.as_secs()
                ));
            }
            Err(e) => {
                kill(child);
                return Err(format!("plugin {tag}: failed to wait for shutdown: {e}"));
            }
        }
    }
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Decode `HELLO_REPLY` and compare it with the manifest.
fn check_hello_reply(payload: &[u8], manifest: &PluginManifest) -> Result<(), String> {
    let tag = manifest.tag.as_str();
    let Some((&kind, rest)) = payload.split_first() else {
        return Err(format!("plugin {tag}: empty frame"));
    };
    if kind != MSG_HELLO_REPLY {
        return Err(format!(
            "plugin {tag}: expected HELLO_REPLY ({MSG_HELLO_REPLY}), got message type {kind}"
        ));
    }
    let (protocol, rest) = take_u16(rest)
        .ok_or_else(|| format!("plugin {tag}: HELLO_REPLY is missing its protocol version"))?;
    let (reported_tag, rest) = take_string(rest, tag)?;
    let (reported_version, _) = take_string(rest, tag)?;
    if protocol != PROTOCOL_VERSION as u64 {
        return Err(format!(
            "plugin {tag}: the executable speaks protocol {protocol}, its manifest says {}; this \
             rho speaks {PROTOCOL_VERSION}",
            manifest.protocol
        ));
    }
    if !reported_tag.eq_ignore_ascii_case(tag) {
        return Err(format!(
            "plugin {tag}: the executable reported tag `{reported_tag}`"
        ));
    }
    if reported_version != manifest.version {
        return Err(format!(
            "plugin {tag}: the executable reported version {reported_version}, its manifest says {}",
            manifest.version
        ));
    }
    Ok(())
}

/// Read one frame on a worker thread: a plugin that never answers must not
/// wedge `rho manage plugins install`. On timeout the thread is left holding the pipe
/// and finishes when the killed child closes it.
fn read_frame_with_timeout(
    stdout: std::process::ChildStdout,
    timeout: Duration,
    tag: &str,
) -> Result<Option<Vec<u8>>, String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = stdout;
        let result = read_frame(&mut reader).map_err(|e| e.to_string());
        let _ = tx.send(result);
    });
    rx.recv_timeout(timeout)
        .map_err(|_| {
            format!(
                "plugin {tag}: did not answer HELLO within {} s",
                timeout.as_secs()
            )
        })?
        .map_err(|e| format!("plugin {tag}: {e}"))
}

// Frame helpers, matching `PROTOCOL.md`: a big-endian u32 length (excluding
// itself) followed by the payload.

fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    writer.write_all(&len.to_be_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    if !read_exact_or_eof(reader, &mut header)? {
        return Ok(None);
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    if !read_exact_or_eof(reader, &mut payload)? {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "frame ended early",
        ));
    }
    Ok(Some(payload))
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "frame ended early",
                ))
            }
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn take_u16(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (head, rest) = bytes.split_first()?;
    let (next, rest) = rest.split_first()?;
    Some(((u64::from(*head) << 8) | u64::from(*next), rest))
}

fn take_string<'a>(bytes: &'a [u8], tag: &str) -> Result<(String, &'a [u8]), String> {
    if bytes.len() < 4 {
        return Err(format!("plugin {tag}: truncated string"));
    }
    let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let rest = &bytes[4..];
    if rest.len() < len {
        return Err(format!("plugin {tag}: truncated string"));
    }
    let text = std::str::from_utf8(&rest[..len])
        .map_err(|e| format!("plugin {tag}: string is not valid UTF-8: {e}"))?
        .to_string();
    Ok((text, &rest[len..]))
}

// ---------------------------------------------------------------------------
// Digests and timeouts
// ---------------------------------------------------------------------------

/// SHA-256 of a file, from coreutils. This workspace has no crypto dependency,
/// and adding one for a single digest is a supply-chain decision rather than an
/// implementation detail.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|e| format!("failed to run sha256sum (is coreutils installed?): {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "sha256sum failed for {}: {}",
            display(path),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let digest = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("unexpected sha256sum output for {}", display(path)));
    }
    Ok(digest)
}

/// Idle deadline used for `"default"` calls, in milliseconds.
pub fn idle_timeout_ms() -> u64 {
    std::env::var("PRESS_PLUGIN_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_IDLE_MS)
}

fn display(path: &Path) -> String {
    path.display().to_string()
}
