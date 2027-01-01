use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// A language known to the press ecosystem.
///
/// Every language is treated equally: it has an optional package manager,
/// an install command that can be run inside the project sandbox, and an
/// optional per-entry custom command override that `steal{ lib @ lang "cmd" }`
/// can provide.
///
/// The source of truth for the default registry is `ecosystems/*.toml`
/// (Part 8: registry as data), embedded at compile time. There are no
/// per-language Rust constructors anymore: adding language #19 is one file
/// plus, if it needs one, a shim row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguageDef {
    pub key: String,
    pub name: String,
    /// Alternate spellings accepted for this language (`py` for `python`).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Optional package manager label (pip, npm, cargo, go, ...).
    #[serde(default)]
    pub manager: Option<String>,

    /// Command to run to install *one* dependency into the sandbox for this
    /// language. `{lib}` is replaced with the library name. This is used for
    /// auto-managed ecosystems (pip install, npm install, cargo add, ...).
    /// TOML field name: `install`.
    #[serde(default, rename = "install")]
    pub install_command_template: Option<String>,

    /// Whether the language toolchain is required to exist on the host at all.
    /// If `Some`, `rho build` will refuse when the tool is missing.
    /// TOML field name: `tool`.
    #[serde(default, rename = "tool")]
    pub tool_check: Option<String>,
    /// System packages that provide the toolchain, keyed by package manager
    /// (`apt`, `dnf`, `zypper`, `pacman`). TOML keys: `pkg_<manager>`.
    #[serde(default)]
    pub toolchain_packages: BTreeMap<String, String>,

    /// Legacy backend marker kept for old ecosystem TOMLs; the WASM lane is
    /// the only build path now, so this field is informational.
    #[serde(default)]
    pub backend: Option<String>,
    /// Import snippet template (`import {lib}`). Used when building an index
    /// file (via `rho build`) when an `index` template exists.
    #[serde(default)]
    pub import_t: Option<String>,
    /// Shim shared object name implementing `press_shim_<lang>`. The getter
    /// symbol is derived from this (Part 6 step 2).
    #[serde(default)]
    pub shim: Option<String>,
    /// Source file for the shim, relative to the press checkout. `rho build`
    /// compiles it and links the object when this language is stolen.
    #[serde(default)]
    pub shim_src: Option<String>,
    /// Extra compiler flags for the shim (C++ compiler, include dirs, ...).
    #[serde(default)]
    pub shim_cxxflags: Option<String>,
    /// Extra linker flags needed by the shim runtime (`-lnode`, ...).
    #[serde(default)]
    pub shim_ldflags: Option<String>,
    /// Shim implementation language (plan §18.4): `wasm-aot` (a guest `.wasm`
    /// file named by `shim_src`, lowered at build time by
    /// `press::wasm_lower`, §4).
    /// `wasm-frontend` runs a build-time frontend command to produce a
    /// `.wasm` module, then lowers it through the same WASM lane (plan
    /// docs/wasm-every-language-plan.md).
    /// Registry data only; `rho build` branches on it exactly here, never
    /// per language in Rust code (P6).
    #[serde(default)]
    pub shim_lang: Option<String>,
    /// Shim thread-safety class (plan §3.4, decision D2).
    /// `none` (default) = foreign calls reject `spawn` targets at compile
    /// time; `serialized` = calls take the shim lock; `free` = instances
    /// are thread-local (wasm candidate). Registry data only; enforcement
    /// stays the compile-time rejection in `codegen.rs` until D2 lands.
    #[serde(default)]
    pub threadsafe: Option<String>,
    /// Legacy capability declarations. Kept for registry compatibility and
    /// ignored: guest modules get full host access (the WASI capability gate
    /// was removed in docs/wasm-every-language-plan.md).
    #[serde(default)]
    pub capabilities: Vec<String>,

    /// Build-time WASM frontend command (plan docs/wasm-every-language-plan.md).
    /// Runs at build time to produce a `.wasm` module for a stolen library.
    /// Placeholders: `{lib}`, `{sandbox}`, `{output}`, `{language}`, `{root}`.
    #[serde(default)]
    pub frontend: Option<String>,
    /// Tool check for the WASM frontend (like `tool`).
    #[serde(default)]
    pub frontend_tool: Option<String>,
    /// Command that prints the frontend version for cache keying.
    #[serde(default)]
    pub frontend_version: Option<String>,
    /// Static host-import bindings for the frontend's WASM module:
    /// each entry is `"module.name=runtime_symbol"`.
    #[serde(default)]
    pub frontend_imports: Vec<String>,
    /// Guest runtime asset name/version needed in the store
    /// (`$STORE/runtime/<language>/<version>/`), plan "Language frontend
    /// contract".
    #[serde(default)]
    pub runtime: Option<String>,
    /// WASM target feature set the frontend emits (plan "Language frontend
    /// contract"), e.g. `wasm32-wasip1`, `wasm32-wasip1+bulk-memory`.
    #[serde(default)]
    pub wasm_target: Option<String>,
    /// Guest ABI imports the emitted runtime/module requires. A missing
    /// import fails lowering with a named build error (plan "Language
    /// frontend contract").
    #[serde(default)]
    pub imports: Vec<String>,
}

impl LanguageDef {
    pub fn by_key<'a>(languages: &'a [LanguageDef], key: &'a str) -> Option<&'a LanguageDef> {
        languages.iter().find(|l| l.key == key)
    }

    /// True when this language uses the build-time WASM frontend lane.
    pub fn is_wasm_frontend(&self) -> bool {
        self.frontend.is_some() || self.shim_lang.as_deref() == Some("wasm-frontend")
    }

    /// Look up by primary key *or* alias (`py` finds `python`).
    pub fn by_key_or_alias<'a>(
        languages: &'a [LanguageDef],
        key: &'a str,
    ) -> Option<&'a LanguageDef> {
        languages
            .iter()
            .find(|l| l.key == key || l.aliases.iter().any(|a| a == key))
    }

    /// Thread class for this language's shim (`none` when unset).
    /// See the `threadsafe` field docs; valid values are enforced at parse.
    pub fn thread_class(&self) -> &str {
        self.threadsafe.as_deref().unwrap_or("none")
    }

    /// Legacy capability check. Kept for callers of the old API; the lowerer
    /// no longer consults it because guests have full host access.
    pub fn grants(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| {
            c == capability
                || c.strip_suffix(":*")
                    .is_some_and(|p| capability.starts_with(p))
        })
    }

    /// Command to install one library into a sandbox directory for this
    /// language. `{lib}` and `{sandbox}` are substituted.
    pub fn install_command(&self, lib: &str, sandbox: &Path) -> Option<String> {
        let tmpl = self.install_command_template.as_ref()?;
        let sandbox = sandbox.display().to_string();
        Some(tmpl.replace("{lib}", lib).replace("{sandbox}", &sandbox))
    }
}

/// Parse one registry TOML document. The schema is intentionally tiny —
/// flat `key = "value"` pairs plus `aliases = ["a", "b"]` — so the registry
/// needs no general TOML dependency. Unknown keys are ignored to stay
/// forward-compatible with Part 9 fields.
pub fn parse_registry_toml(text: &str) -> Result<LanguageDef, String> {
    let mut key: Option<String> = None;
    let mut name: Option<String> = None;
    let mut aliases: Vec<String> = Vec::new();
    let mut manager: Option<String> = None;
    let mut install: Option<String> = None;
    let mut tool: Option<String> = None;
    let mut toolchain_packages: BTreeMap<String, String> = BTreeMap::new();
    let mut backend: Option<String> = None;
    let mut import_t: Option<String> = None;
    let mut shim: Option<String> = None;
    let mut shim_src: Option<String> = None;
    let mut shim_cxxflags: Option<String> = None;
    let mut shim_ldflags: Option<String> = None;
    let mut threadsafe: Option<String> = None;
    let mut shim_lang: Option<String> = None;
    let mut capabilities: Vec<String> = Vec::new();
    let mut frontend: Option<String> = None;
    let mut frontend_tool: Option<String> = None;
    let mut frontend_version: Option<String> = None;
    let mut frontend_imports: Vec<String> = Vec::new();
    let mut runtime: Option<String> = None;
    let mut wasm_target: Option<String> = None;
    let mut imports: Vec<String> = Vec::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let eq = line.find('=').ok_or_else(|| {
            format!(
                "ecosystems TOML line {}: expected `key = value`",
                lineno + 1
            )
        })?;
        let k = line[..eq].trim();
        let v = line[eq + 1..].trim();
        match k {
            "aliases" => {
                aliases = parse_string_array(v)
                    .map_err(|e| format!("ecosystems TOML line {}: {}", lineno + 1, e))?
            }
            "capabilities" => {
                capabilities = parse_string_array(v)
                    .map_err(|e| format!("ecosystems TOML line {}: {}", lineno + 1, e))?
            }
            "frontend_imports" => {
                frontend_imports = parse_string_array(v)
                    .map_err(|e| format!("ecosystems TOML line {}: {}", lineno + 1, e))?
            }
            "imports" => {
                imports = parse_string_array(v)
                    .map_err(|e| format!("ecosystems TOML line {}: {}", lineno + 1, e))?
            }
            "runtime" => runtime = Some(parse_string(v, lineno)?),
            "wasm_target" => wasm_target = Some(parse_string(v, lineno)?),
            "key" => key = Some(parse_string(v, lineno)?),
            "name" => name = Some(parse_string(v, lineno)?),
            "manager" => manager = Some(parse_string(v, lineno)?),
            "install" => install = Some(parse_string(v, lineno)?),
            "tool" => tool = Some(parse_string(v, lineno)?),
            k if k.starts_with("pkg_") => {
                toolchain_packages.insert(k[4..].to_string(), parse_string(v, lineno)?);
            }
            "backend" => backend = Some(parse_string(v, lineno)?),
            "import_t" => import_t = Some(parse_string(v, lineno)?),
            "shim" => shim = Some(parse_string(v, lineno)?),
            "shim_src" => shim_src = Some(parse_string(v, lineno)?),
            "shim_cxxflags" => shim_cxxflags = Some(parse_string(v, lineno)?),
            "shim_ldflags" => shim_ldflags = Some(parse_string(v, lineno)?),
            "shim_lang" => {
                let value = parse_string(v, lineno)?;
                match value.as_str() {
                    "rust" | "wasm-aot" | "wasm-frontend" => shim_lang = Some(value),
                    _ => {
                        return Err(format!(
                        "ecosystems TOML line {}: shim_lang must be \"rust\", \"wasm-aot\", or \"wasm-frontend\", got `{}`",
                        lineno + 1,
                        value
                    ))
                    }
                }
            }
            "frontend" => frontend = Some(parse_string(v, lineno)?),
            "frontend_tool" => frontend_tool = Some(parse_string(v, lineno)?),
            "frontend_version" => frontend_version = Some(parse_string(v, lineno)?),
            "threadsafe" => {
                let value = parse_string(v, lineno)?;
                match value.as_str() {
                    "serialized" | "free" | "none" => threadsafe = Some(value),
                    _ => {
                        return Err(format!(
                            "ecosystems TOML line {}: threadsafe must be one of \"serialized\", \"free\", \"none\", got `{}`",
                            lineno + 1,
                            value
                        ))
                    }
                }
            }
            // `index` (member-listing template) and any future Part 9/10
            // fields are accepted and ignored here; `rho build`'s index step consumes
            // them once a language defines one.
            _ => {}
        }
    }
    Ok(LanguageDef {
        key: key.ok_or("ecosystems TOML: missing `key`")?,
        name: name.ok_or("ecosystems TOML: missing `name`")?,
        aliases,
        manager,
        install_command_template: install,
        tool_check: tool,
        toolchain_packages,
        backend,
        import_t,
        shim,
        shim_src,
        shim_cxxflags,
        shim_ldflags,
        shim_lang,
        threadsafe,
        capabilities,
        frontend,
        frontend_tool,
        frontend_version,
        frontend_imports,
        runtime,
        wasm_target,
        imports,
    })
}

fn parse_string(v: &str, lineno: usize) -> Result<String, String> {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        Ok(v[1..v.len() - 1].to_string())
    } else {
        Err(format!(
            "ecosystems TOML line {}: expected quoted string, got `{}`",
            lineno + 1,
            v
        ))
    }
}

fn parse_string_array(v: &str) -> Result<Vec<String>, String> {
    let v = v.trim();
    if !v.starts_with('[') || !v.ends_with(']') {
        return Err(format!("expected `[\"a\", \"b\"]`, got `{}`", v));
    }
    let inner = v[1..v.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|item| {
            let item = item.trim();
            if item.len() >= 2 && item.starts_with('"') && item.ends_with('"') {
                Ok(item[1..item.len() - 1].to_string())
            } else {
                Err(format!("expected quoted string, got `{}`", item))
            }
        })
        .collect()
}

/// Embedded default registry: the source of truth is `ecosystems/*.toml`.
/// Adding a language is adding a file; no Rust changes.
macro_rules! registry_tomls {
    ($($file:literal),*) => {
        vec![$(
            parse_registry_toml(include_str!(concat!("../ecosystems/", $file)))
                .expect(concat!("invalid embedded registry TOML: ", $file)),
        )*]
    };
}

/// All known language ecosystems.
pub fn environment_languages() -> Vec<LanguageDef> {
    registry_tomls!(
        "python.toml",
        "python-binary.toml",
        "python-wheel.toml",
        "javascript.toml",
        "typescript.toml",
        "rust.toml",
        "go.toml",
        "c.toml",
        "cpp.toml",
        "swift.toml",
        "php.toml",
        "java.toml",
        "ruby.toml",
        "lua.toml",
        "kotlin.toml",
        "csharp.toml",
        "wasm-aot.toml"
    )
}

/// Load a registry override from a directory of `*.toml` files (same schema).
/// Files that fail to parse are errors; a missing directory is *not* an
/// error — the caller falls back to [`environment_languages`]. This is what
/// lets the registry be swapped without recompiling `rho`: drop replacement
/// files in `ecosystems/` and they win over the embedded defaults key by key.
pub fn load_registry_from_dir(dir: &Path) -> Result<Vec<LanguageDef>, String> {
    if !dir.exists() {
        return Ok(environment_languages());
    }
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read registry dir {}: {}", dir.display(), e))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Ok(environment_languages());
    }
    let mut base = environment_languages();
    for path in files {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
        let def = parse_registry_toml(&text).map_err(|e| format!("{}: {}", path.display(), e))?;
        if let Some(slot) = base.iter_mut().find(|l| l.key == def.key) {
            *slot = def;
        } else {
            base.push(def);
        }
    }
    Ok(base)
}

/// Resolve `key` against an explicit registry (built-in or loaded).
/// Unknown keys keep the historical open-ended behavior: a user-defined
/// custom slot with no toolchain, installable only via an explicit command.
pub fn resolve_language_in(languages: &[LanguageDef], key: &str) -> Result<LanguageDef, String> {
    if let Some(def) = LanguageDef::by_key_or_alias(languages, key) {
        return Ok(def.clone());
    }
    if key.is_empty() {
        return Err("language name must not be empty".to_string());
    }
    if key.contains(char::is_whitespace) {
        return Err("language name must not contain whitespace".to_string());
    }
    if key.contains('"') {
        return Err("language name must not contain double quotes".to_string());
    }
    if key == "." || key == ".." || key.contains('/') || key.contains('\\') {
        return Err("language name must not contain path separators".to_string());
    }
    // `shims` is the shared compiled-shim directory in the store, `runtime`
    // holds cached language runtimes, and dot-names are hidden from the store
    // listing, so none of them can be a language environment.
    if key == "shims" || key == "runtime" || key.starts_with('.') {
        return Err(format!(
            "language name '{}' is reserved for the press store; choose another name",
            key
        ));
    }
    Ok(LanguageDef {
        key: key.to_string(),
        name: key.to_string(),
        aliases: Vec::new(),
        manager: None,
        install_command_template: None,
        tool_check: None,
        toolchain_packages: BTreeMap::new(),
        backend: None,
        import_t: None,
        shim: None,
        shim_src: None,
        shim_cxxflags: None,
        shim_ldflags: None,
        shim_lang: None,
        threadsafe: None,
        capabilities: Vec::new(),
        frontend: None,
        frontend_tool: None,
        frontend_version: None,
        frontend_imports: Vec::new(),
        runtime: None,
        wasm_target: None,
        imports: Vec::new(),
    })
}

pub fn resolve_language(key: &str) -> Result<LanguageDef, String> {
    // The @lang model is open-ended. Any non-empty language key is allowed as
    // long as it does not conflict with an existing built-in key that has a
    // distinct install/runtime meaning. User-defined custom flags share the same
    // kind as built-in flags; the only restriction is the conflict rule.
    // Registry overrides (`ecosystems/*.toml`, or PRESS_RHO_REGISTRY) win
    // over the embedded defaults key by key, so a project can declare its own
    // WASM frontend as data without recompiling rho.
    for var in ["PRESS_RHO_REGISTRY", "PRESS_RHO_ECOSYSTEMS"] {
        if let Ok(dir) = std::env::var(var) {
            if !dir.trim().is_empty() {
                let languages = load_registry_from_dir(Path::new(dir.trim()))?;
                return resolve_language_in(&languages, key);
            }
        }
    }
    let local = Path::new("ecosystems");
    if local.is_dir() {
        let languages = load_registry_from_dir(local)?;
        if languages.iter().any(|l| l.key == key || l.aliases.iter().any(|a| a == key)) {
            return resolve_language_in(&languages, key);
        }
    }
    let languages = environment_languages();
    resolve_language_in(&languages, key)
}

/// An entry recorded in `rho.list` for one dependency.
/// The language field is the @lang flag. It can be any non-conflicting
/// language name, including user-defined custom language flags.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RhoEntry {
    pub language: String,
    pub library: String,
    /// Optional custom command supplied by the user in the `steal{}` form.
    /// This is part of the standard for languages that do not have a
    /// universal package manager.
    pub command: Option<String>,
}

/// A pinned language runtime recorded in `rho.list` (plan frontends and
/// runtimes). Each record carries the upstream release URL and checksum, and
/// is cached under `$HOME/.rho/runtime/<language>/<version>/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimePin {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

/// A project view written into `rho.list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RhoList {
    /// Optional output executable name set by the user in `rho.list`.
    /// `rho build` keeps this field when it rewrites the file. When absent,
    /// the executable is named `press`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    #[serde(default)]
    pub languages: std::collections::BTreeMap<String, Vec<RhoEntry>>,
    /// Runtime pins keyed by language. `rho build` reads this on every build
    /// and keeps user edits when it rewrites `rho.list`.
    #[serde(default)]
    pub runtimes: std::collections::BTreeMap<String, RuntimePin>,
    /// Legacy `language:library` entries that forced the native-package host
    /// bridge. Read-only and ignored: the host bridge is removed.
    #[serde(default)]
    pub bridge: Vec<String>,
    /// When true, `rho build` builds the program as an installable plugin
    /// binary that speaks the plugin protocol, and writes `plugin.json` when
    /// the project does not have one. `rho build` keeps this field when it
    /// rewrites the file.
    #[serde(default)]
    pub plugins: bool,
    /// CI verification key for `rho CI` commands. `rho init` writes a valid
    /// key. `rho build` keeps it when it rewrites the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl RhoList {
    pub fn new() -> Self {
        RhoList {
            binary: None,
            languages: std::collections::BTreeMap::new(),
            runtimes: std::collections::BTreeMap::new(),
            bridge: Vec::new(),
            plugins: false,
            key: None,
        }
    }

    pub fn add(&mut self, language: String, library: String, command: Option<String>) {
        self.languages
            .entry(language.clone())
            .or_default()
            .push(RhoEntry {
                language,
                library,
                command,
            });
    }

    /// True when `language:library` is listed in the legacy `bridge` list.
    /// Informational only: every library uses the WASM lane.
    pub fn bridge_requested(&self, language: &str, library: &str) -> bool {
        self.bridge.iter().any(|entry| {
            entry == &format!("{language}:{library}")
                || entry == library
        })
    }

    /// Runtime pin for a language, if any.
    pub fn runtime_pin(&self, language: &str) -> Option<&RuntimePin> {
        self.runtimes.get(language)
    }
}

/// Check a CI verification key against the required shape: at least 20
/// characters, at least 10 letters, at least 5 digits and at least 5 special
/// symbols.
pub fn validate_ci_key(key: &str) -> Result<(), String> {
    let chars: Vec<char> = key.chars().collect();
    let letters = chars.iter().filter(|c| c.is_ascii_alphabetic()).count();
    let digits = chars.iter().filter(|c| c.is_ascii_digit()).count();
    let symbols = chars
        .iter()
        .filter(|c| c.is_ascii() && !c.is_ascii_alphanumeric() && !c.is_ascii_whitespace())
        .count();
    if chars.len() < 20 {
        return Err(format!(
            "CI key is too short: {} characters, need at least 20",
            chars.len()
        ));
    }
    if letters < 10 {
        return Err(format!(
            "CI key needs at least 10 letters, found {letters}"
        ));
    }
    if digits < 5 {
        return Err(format!("CI key needs at least 5 digits, found {digits}"));
    }
    if symbols < 5 {
        return Err(format!(
            "CI key needs at least 5 special symbols, found {symbols}"
        ));
    }
    Ok(())
}

/// Make a random CI key that meets [`validate_ci_key`].
pub fn generate_ci_key() -> String {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const DIGITS: &[u8] = b"0123456789";
    const SYMBOLS: &[u8] = b"!@#$%^&*()-_=+[]{}:;,.?/~";
    let mut chars: Vec<char> = Vec::new();
    for i in 0..12 {
        chars.push(LETTERS[(next() % LETTERS.len() as u64) as usize] as char);
        if i < 6 {
            chars.push(DIGITS[(next() % DIGITS.len() as u64) as usize] as char);
        }
        if i < 6 {
            chars.push(SYMBOLS[(next() % SYMBOLS.len() as u64) as usize] as char);
        }
    }
    // Fisher-Yates shuffle so the character classes are mixed.
    for i in (1..chars.len()).rev() {
        let j = (next() % (i as u64 + 1)) as usize;
        chars.swap(i, j);
    }
    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wasm_frontend_registry() {
        let toml = r#"
key = "lua"
name = "Lua"
shim = "libpress_shim_lua.so"
shim_lang = "wasm-frontend"
frontend = "lua-to-wasm {lib} -o {output}"
frontend_tool = "lua -v"
frontend_version = "lua -v"
capabilities = ["wasi:fd_write"]
"#;
        let def = parse_registry_toml(toml).unwrap();
        assert_eq!(def.shim_lang.as_deref(), Some("wasm-frontend"));
        assert_eq!(
            def.frontend.as_deref(),
            Some("lua-to-wasm {lib} -o {output}")
        );
        assert_eq!(def.frontend_tool.as_deref(), Some("lua -v"));
        assert_eq!(def.frontend_version.as_deref(), Some("lua -v"));
        assert!(def.grants("wasi:fd_write"));
    }

    #[test]
    fn parse_wasm_aot_still_accepted() {
        let toml = r#"
key = "wasm-aot"
name = "WebAssembly (AOT)"
shim = "libpress_shim_wasm_aot.so"
shim_lang = "wasm-aot"
shim_src = "src/backends/wasm-aot/bootstrap.wasm"
"#;
        let def = parse_registry_toml(toml).unwrap();
        assert_eq!(def.shim_lang.as_deref(), Some("wasm-aot"));
        assert!(def.frontend.is_none());
    }
}
