use super::*;
/// Merge aliases into canonical environment names. For example, `python`,
/// `py` and `py3` all share the single global `python` environment.
pub(crate) fn canonical_environments(list: &RhoList) -> BTreeMap<String, Vec<RhoEntry>> {
    let mut environments: BTreeMap<String, Vec<RhoEntry>> = BTreeMap::new();
    for (language, entries) in &list.languages {
        let canonical = press::ecosystem::resolve_language(language)
            .map(|definition| definition.key)
            .unwrap_or_else(|_| language.clone());
        environments
            .entry(canonical)
            .or_default()
            .extend(entries.clone());
    }
    environments
}

/// Prepare a canonical language environment in the global store. A library is
/// installed only when its successful installation is not already recorded in
/// that environment.
pub(crate) fn install_language_sandbox(
    progress: &rho_ui::Progress,
    store: &EnvironmentStore,
    root: &Path,
    environment: &str,
    entries: &[RhoEntry],
) -> Result<(), String> {
    let def = match press::ecosystem::resolve_language(environment) {
        Ok(d) => d,
        Err(e) => {
            progress.log(format!(
                "Warning: skipping unknown language '{}': {}",
                environment, e
            ));
            return Ok(());
        }
    };
    let lang_sandbox = store.language_dir(environment);
    fs::create_dir_all(&lang_sandbox)
        .map_err(|e| format!("failed to create sandbox for {}: {}", environment, e))?;
    // Hold the lock across the check, install and record steps so two builds
    // never install the same package into one environment at once.
    let _install_lock = store.lock_installs(environment)?;

    // Toolchains were already detected and installed by `ensure_toolchains`
    // before the build UI started, so only the libraries are handled here.
    for e in entries {
        install_entry(progress, store, root, environment, &lang_sandbox, &def, e)?;
    }
    Ok(())
}

pub(crate) fn install_entry(
    progress: &rho_ui::Progress,
    store: &EnvironmentStore,
    root: &Path,
    environment: &str,
    sandbox: &Path,
    def: &LanguageDef,
    entry: &RhoEntry,
) -> Result<(), String> {
    let lib = &entry.library;
    let lang = &entry.language;

    // A plugin project can ship its guest crate in the project itself (for
    // example `guest/Cargo.toml`). rho copies that crate into the language
    // sandbox, so the project needs no install command and no helper script.
    if entry.command.is_none() {
        if let Some(crate_dir) = local_guest_crate(root, lib) {
            let signature = local_guest_signature(&crate_dir)?;
            if store.is_installed(environment, lib, Some(&signature)) {
                progress.log(format!(
                    "using local guest {}@{} from global environment",
                    lib, lang
                ));
                return Ok(());
            }
            copy_local_guest(&crate_dir, sandbox)?;
            store.mark_installed(environment, lib, Some(&signature))?;
            progress.log(format!(
                "installed {}@{} from local guest {}",
                lib,
                lang,
                crate_dir.display()
            ));
            return Ok(());
        }
    }

    let automatic_install = def.install_command(lib, sandbox);

    // The recorded command is the installation signature. If the registry's
    // install template changes, the old package is not reused blindly.
    let install_signature = entry
        .command
        .as_deref()
        .or_else(|| automatic_install.as_deref());
    if store.is_installed(environment, lib, install_signature) {
        progress.log(format!(
            "using installed {}@{} from global environment",
            lib, lang
        ));
        return Ok(());
    }

    // Custom command takes precedence over the language's auto install template.
    if let Some(cmd) = &entry.command {
        let command = cmd
            .replace("{lib}", lib)
            .replace("{sandbox}", &sandbox.display().to_string());
        let status = progress
            .run(
                press::shell_command(&command).current_dir(sandbox),
            )
            .map_err(|io_err| {
                format!(
                    "failed to run custom command for {}@{}: {}",
                    lib, lang, io_err
                )
            })?;
        if !status.success() {
            return Err(format!(
                "custom command failed for {}@{}: {}",
                lib, lang, cmd
            ));
        }
        store.mark_installed(environment, lib, Some(cmd))?;
        progress.log(format!(
            "installed {}@{} into global environment",
            lib, lang
        ));
        return Ok(());
    }

    // Built-in/standard-library modules are already available in the host
    // runtime, so they never run a package-manager install template.
    if automatic_install.is_some() && def.is_builtin_library(lib) {
        progress.log(format!(
            "using built-in {}@{}", lib, lang
        ));
        return Ok(());
    }

    // WASM-frontend languages compile stolen libraries to WASM at build time,
    // so third-party packages are installed into the sandbox with the
    // language's own package manager before the frontend runs.
    if let Some(install_cmd) = automatic_install {
        let status = progress
            .run(
                press::shell_command(&install_cmd).current_dir(sandbox),
            )
            .map_err(|io_err| format!("failed to run install for {}@{}: {}", lib, lang, io_err))?;
        if !status.success() {
            return Err(format!(
                "install command failed for {}@{}: {}",
                lib, lang, install_cmd
            ));
        }
        store.mark_installed(environment, lib, Some(&install_cmd))?;
        progress.log(format!(
            "installed {}@{} into global environment",
            lib, lang
        ));
        return Ok(());
    }

    // No auto install path available. Record-only for manual ecosystems.
    progress.log(format!(
        "recorded {}@{} (no auto install path; install manually into {})",
        lib,
        lang,
        sandbox.display()
    ));
    Ok(())
}

/// Package name declared in a Cargo.toml (`name = "..."` under `[package]`).
fn cargo_package_name(text: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim();
                if let Some(value) = rest.strip_prefix('\"') {
                    if let Some(end) = value.find('\"') {
                        return Some(value[..end].to_string());
                    }
                }
            }
        }
    }
    None
}

fn normalized_crate_name(name: &str) -> String {
    name.replace('-', "_").to_ascii_lowercase()
}

/// Find a crate shipped in the project whose package name matches `library`.
/// `guest/` is the conventional location; any directory directly under the
/// project root is accepted.
fn local_guest_crate(root: &Path, library: &str) -> Option<PathBuf> {
    let wanted = normalized_crate_name(library);
    let mut candidates = Vec::new();
    let guest = root.join("guest");
    if guest.join("Cargo.toml").is_file() {
        candidates.push(guest);
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("Cargo.toml").is_file() && !candidates.contains(&path) {
                candidates.push(path);
            }
        }
    }
    candidates.sort();
    candidates.into_iter().find(|dir| {
        fs::read_to_string(dir.join("Cargo.toml"))
            .ok()
            .and_then(|text| cargo_package_name(&text))
            .is_some_and(|name| normalized_crate_name(&name) == wanted)
    })
}

/// Relative files of a project-local guest crate, skipping build output and
/// version-control metadata so the signature covers only source inputs.
fn local_guest_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if name == "target" || name == ".git" {
                    continue;
                }
                pending.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(dir)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                files.push((rel, path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn local_guest_signature(dir: &Path) -> Result<String, String> {
    let files = local_guest_files(dir);
    if files.is_empty() {
        return Err(format!("local guest {} has no files", dir.display()));
    }
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for (rel, path) in &files {
        let mut part = rel.as_bytes().to_vec();
        part.push(0);
        part.extend_from_slice(
            &fs::read(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?,
        );
        parts.push(part);
    }
    let slices: Vec<&[u8]> = parts.iter().map(|part| part.as_slice()).collect();
    let digest = sha256_of_parts(&slices)?;
    Ok(format!("local-guest:{digest}"))
}

fn copy_local_guest(dir: &Path, sandbox: &Path) -> Result<(), String> {
    fs::create_dir_all(sandbox)
        .map_err(|e| format!("cannot create {}: {}", sandbox.display(), e))?;
    // Replace the crate files recorded by an earlier build; leave shared
    // toolchain and cargo cache directories alone.
    for name in ["Cargo.toml", "Cargo.lock", "build.rs"] {
        let path = sandbox.join(name);
        if path.is_file() {
            let _ = fs::remove_file(&path);
        }
    }
    let src = sandbox.join("src");
    if src.is_dir() {
        let _ = fs::remove_dir_all(&src);
    }
    for (rel, path) in local_guest_files(dir) {
        let target = sandbox.join(&rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
        }
        fs::copy(&path, &target)
            .map_err(|e| format!("cannot copy {} to {}: {}", path.display(), target.display(), e))?;
    }
    Ok(())
}

/// Check pinned runtimes in `rho.list` on every build. A pinned runtime that
/// is already cached is reused. A missing pinned runtime is offered for
/// installation in a terminal; a non-terminal build fails with the exact
/// install command (docs/wasm-every-language-plan.md).
pub(crate) fn ensure_project_runtimes(
    progress: &rho_ui::Progress,
    store: &EnvironmentStore,
    root: &Path,
    list: &mut RhoList,
) -> Result<(), String> {
    let pinned: Vec<(String, press::ecosystem::RuntimePin)> = list
        .runtimes
        .iter()
        .map(|(language, pin)| (language.clone(), pin.clone()))
        .collect();
    for (language, pin) in &pinned {
        let pin = pin.clone();
        let language = language.as_str();
        let pin = &pin;
        if store.has_runtime(language, &pin.version) {
            progress.log(format!(
                "using cached runtime {} {} from {}",
                language,
                pin.version,
                store.runtime_dir(language, &pin.version).display()
            ));
            continue;
        }
        let command = press::runtime::install_command(store, language, pin);
        if !std::io::stdin().is_terminal() {
            return Err(format!(
                "runtime: pinned runtime {} {} is not installed; install it with `{}`",
                language, pin.version, command
            ));
        }
        println!(
            "{} runtime {} is missing.\nInstall from {} (sha256 {})? [Y/n] ",
            language, pin.version, pin.url, pin.sha256
        );
        std::io::stdout()
            .flush()
            .map_err(|e| format!("failed to write prompt: {e}"))?;
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .map_err(|e| format!("failed to read answer: {e}"))?;
        let answer = answer.trim().to_ascii_lowercase();
        if !(answer.is_empty() || answer == "y" || answer == "yes") {
            return Err(format!(
                "runtime: {} {} is required; install it with `{}`",
                language, pin.version, command
            ));
        }
        progress.step(format!("Install {} runtime {}", language, pin.version), || {
            press::runtime::install_runtime(store, language, pin).map(|_| ())
        })?;
        // Record the pin only when the user has not written their own.
        let _ = press::runtime::write_runtime_pin(root, language, pin);
        progress.log(format!(
            "installed runtime {} {} -> {}",
            language,
            pin.version,
            store.runtime_dir(language, &pin.version).display()
        ));
    }

    // No pin yet: look up the newest upstream runtime when a manifest is set
    // or the build is interactive. Non-terminal builds with no manifest stay
    // on the self-contained frontend path so CI never waits on a network.
    let manifest_mode = std::env::var_os("PRESS_RUNTIME_MANIFEST").is_some();
    let interactive = std::io::stdin().is_terminal();
    if !manifest_mode && !interactive {
        return Ok(());
    }
    let mut languages: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for language in list.languages.keys() {
        let def = match press::ecosystem::resolve_language(language) {
            Ok(def) => def,
            Err(_) => continue,
        };
        if def.is_wasm_frontend() {
            languages.insert(def.key);
        }
    }
    for language in languages {
        if list.runtimes.contains_key(&language) {
            continue;
        }
        let Some(pin) = press::runtime::latest_runtime(&language) else {
            continue;
        };
        if store.has_runtime(&language, &pin.version) {
            progress.log(format!(
                "using cached runtime {} {} from {}",
                language,
                pin.version,
                store.runtime_dir(&language, &pin.version).display()
            ));
            let _ = press::runtime::write_runtime_pin(root, &language, &pin);
            list.runtimes.insert(language, pin);
            continue;
        }
        let command = press::runtime::install_command(store, &language, &pin);
        if !interactive {
            return Err(format!(
                "runtime: newest runtime {} {} is not installed; install it with `{}`",
                language, pin.version, command
            ));
        }
        println!(
            "{} runtime {} is missing. Install newest upstream release from {} (sha256 {})? [Y/n] ",
            language,
            pin.version,
            pin.url,
            if pin.sha256.is_empty() {
                "from upstream sidecar"
            } else {
                &pin.sha256
            }
        );
        std::io::stdout()
            .flush()
            .map_err(|e| format!("failed to write prompt: {e}"))?;
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .map_err(|e| format!("failed to read answer: {e}"))?;
        let answer = answer.trim().to_ascii_lowercase();
        if !(answer.is_empty() || answer == "y" || answer == "yes") {
            return Err(format!(
                "runtime: {} {} is required; install it with `{}`",
                language, pin.version, command
            ));
        }
        progress.step(format!("Install {} runtime {}", language, pin.version), || {
            press::runtime::install_runtime(store, &language, &pin).map(|_| ())
        })?;
        let _ = press::runtime::write_runtime_pin(root, &language, &pin);
        list.runtimes.insert(language, pin);
    }
    Ok(())
}

/// Plugin tags this project uses, validated against the store and the project
/// lockfile. Returns the bindings that codegen and the plugin host config are
/// built from. `rho build` installs nothing: an installed plugin the sources use
/// without a pin is an error, and a pin that no longer matches the store is an
/// error, so a build cannot be moved onto a different binary by accident.
pub(crate) fn resolve_plugins(
    progress: &rho_ui::Progress,
    root: &Path,
) -> Result<Vec<press::plugins::PluginBinding>, String> {
    let store = EnvironmentStore::from_env();
    let lock = press::plugins::PluginLock::load(root)?;
    let tags = project_foreign_tags(root)?;
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let mut bindings = press::plugins::bindings_for(&store, &lock, &tags)?;
    // Installed plugins join the build even without a pin in
    // `press-plugins.json`: their tags and functions become part of the
    // compiler's plugin set together with builtins and other plugins. A pin,
    // when present, still fixes the version and digest.
    let idle = press::plugins::idle_timeout_ms();
    for tag in &tags {
        if lock.pinned(tag).is_some() {
            continue;
        }
        let plugin = match press::plugins::find(&store, tag, None) {
            Ok(plugin) => plugin,
            Err(_) => continue,
        };
        if let Some(def) = press::plugins::language_conflict(&plugin.manifest.tag) {
            return Err(format!(
                "plugin tag `{}` collides with the `{}` language ecosystem",
                plugin.manifest.tag, def.key
            ));
        }
        let functions = plugin
            .manifest
            .functions
            .iter()
            .map(|f| {
                let ms = match f.timeout.as_str() {
                    press::plugins::TIMEOUT_NONE => 0,
                    _ => idle,
                };
                (f.name.clone(), ms)
            })
            .collect();
        bindings.push(press::plugins::PluginBinding {
            tag: plugin.manifest.tag.clone(),
            version: plugin.manifest.version.clone(),
            exe: plugin.exe,
            sha256: plugin.sha256,
            functions,
        });
    }
    for binding in &bindings {
        progress.log(format!(
            "using plugin {} {} ({} functions)",
            binding.tag,
            binding.version,
            binding.functions.len()
        ));
    }
    Ok(bindings)
}

/// Every `@tag` used by an explicit foreign call in this project. Parser-based,
/// so comments and string literals cannot create a dependency.
pub(crate) fn project_foreign_tags(root: &Path) -> Result<Vec<String>, String> {
    let mut tags: Vec<String> = Vec::new();
    for path in find_pressl_files(root)? {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        let targets = press::rho_scan::collect_foreign_targets_from_text(&text)
            .map_err(|e| format!("{}: {}", path.display(), e))?;
        for target in targets {
            let lowered = target.tag.to_ascii_lowercase();
            if !tags.contains(&lowered) {
                tags.push(lowered);
            }
        }
    }
    Ok(tags)
}

/// One shim to build for a language (or alias group).
#[derive(Clone)]
pub(crate) struct ShimBuild {
    pub getter: String,
    pub def: LanguageDef,
    /// rho.list entries for this canonical language (all stolen libraries).
    pub entries: Vec<RhoEntry>,
    /// Pinned runtime version from `rho.list` (joins the shim cache key).
    pub runtime_version: String,
}

/// Shims needed by the languages present in `rho.list`, deduplicated by
/// exported getter symbol. Aliases (`js`, `node`) map to the same shim.
pub(crate) fn collect_shims(
    progress: &rho_ui::Progress,
    list: &RhoList,
) -> Result<Vec<ShimBuild>, String> {
    if !list.bridge.is_empty() {
        progress.log("Warning: rho.list `bridge` entries are ignored; every library is compiled through the WASM lane".to_string());
    }
    let mut seen = HashSet::new();
    let mut shims = Vec::new();
    for (lang, entries) in &list.languages {
        let def = press::ecosystem::resolve_language(lang)?;
        let Some(file) = def.shim.as_deref() else {
            continue;
        };
        let Some(getter) = press::abi::shim_symbol_for(file) else {
            continue;
        };
        let is_frontend = def.is_wasm_frontend();
        if def.shim_src.is_none() && !is_frontend {
            progress.log(format!(
                "Warning: language '{}' declares shim {} but no shim_src; its foreign calls will report an error",
                def.key, getter
            ));
            continue;
        }
        if is_frontend && def.frontend.is_none() && def.shim_src.is_none() {
            progress.log(format!(
                "Warning: language '{}' declares wasm-frontend shim but no frontend command or shim_src; its foreign calls will report an error",
                def.key
            ));
            continue;
        }
        let runtime_version = list
            .runtimes
            .get(&def.key)
            .or_else(|| list.runtimes.get(lang))
            .map(|pin| pin.version.clone())
            .unwrap_or_default();
        if seen.insert(getter.clone()) {
            shims.push(ShimBuild {
                getter,
                def,
                entries: entries.clone(),
                runtime_version,
            });
        } else if let Some(existing) = shims.iter_mut().find(|s| s.getter == getter) {
            // Same getter (alias) — merge entries so the frontend sees all libs.
            existing.entries.extend(entries.clone());
        }
    }
    Ok(shims)
}

/// Registry paths are relative to the press checkout, not to the project
/// being built. Walk up from the executable and the cwd to find them.
pub(crate) fn locate_shim_source(root: &Path, relative: &str) -> Option<PathBuf> {
    let rel = Path::new(relative);
    let mut bases = vec![root.to_path_buf()];
    if let Ok(cwd) = std::env::current_dir() {
        bases.extend(cwd.ancestors().take(5).map(Path::to_path_buf));
    }
    if let Ok(exe) = std::env::current_exe() {
        bases.extend(exe.ancestors().take(5).map(Path::to_path_buf));
    }
    // The checkout the binary was built from. An installed binary (for
    // example /usr/bin/rho) has no checkout above it, so this is the only
    // place the registry shim sources can be found.
    bases.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    bases
        .into_iter()
        .map(|base| base.join(rel))
        .find(|path| path.is_file())
}

/// Same search as [`locate_shim_source`], for a shim *directory* (a Rust
/// `staticlib` crate, §18.4): the directory must contain a `Cargo.toml`.
pub(crate) fn locate_shim_dir(root: &Path, relative: &str) -> Option<PathBuf> {
    let rel = Path::new(relative);
    let mut bases = vec![root.to_path_buf()];
    if let Ok(cwd) = std::env::current_dir() {
        bases.extend(cwd.ancestors().take(5).map(Path::to_path_buf));
    }
    if let Ok(exe) = std::env::current_exe() {
        bases.extend(exe.ancestors().take(6).map(Path::to_path_buf));
    }
    // Same fallback as `locate_shim_source`: the checkout the binary was
    // built from, for installed binaries with no checkout above them.
    bases.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    bases
        .into_iter()
        .map(|base| base.join(rel))
        .find(|path| path.join("Cargo.toml").is_file())
}

/// A JDK that can embed a JVM: JNI headers plus the `libjvm` server library.
pub(crate) fn valid_java_home(path: &Path) -> bool {
    path.join("include/jni.h").is_file()
        && (path.join("lib/server/libjvm.so").is_file()
            || path.join("bin/server/jvm.dll").is_file())
}

/// Target triple requested for generated programs (`PRESS_TARGET`), if set.
/// Used to build `press_rt` and Rust shims for a 32-bit target on a 64-bit
/// host.
pub(crate) fn cargo_target_triple() -> Option<String> {
    std::env::var("PRESS_TARGET")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Directory under a cargo `--target-dir` where the release staticlib lands.
pub(crate) fn cargo_release_dir(target_dir: &Path, triple: Option<&str>) -> PathBuf {
    match triple {
        Some(triple) => target_dir.join(triple).join("release"),
        None => target_dir.join("release"),
    }
}

/// Find a usable JDK when `JAVA_HOME` is not exported. Distro JDKs live under
/// `/usr/lib/jvm`; IDE-bundled runtimes (used in CI here) live under `/opt`.
pub(crate) fn detect_java_home() -> Option<PathBuf> {
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        let home = PathBuf::from(java_home);
        if valid_java_home(&home) {
            return Some(home);
        }
    }
    #[cfg(windows)]
    let lookup = Command::new("where").arg("javac").output();
    #[cfg(not(windows))]
    let lookup = press::shell_command("command -v javac").output();
    if let Ok(out) = lookup {
        let text = String::from_utf8_lossy(&out.stdout);
        let first = text.lines().next().unwrap_or("").trim().to_string();
        let path = PathBuf::from(first);
        if path.is_file() {
            if let Ok(canonical) = fs::canonicalize(path) {
                if let Some(home) = canonical.parent().and_then(Path::parent) {
                    if valid_java_home(home) {
                        return Some(home.to_path_buf());
                    }
                }
            }
        }
    }

    let mut candidates = Vec::new();
    for dir in [Path::new("/usr/lib/jvm"), Path::new("/opt")] {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    candidates.push(path.clone());
                    candidates.push(path.join("jbr"));
                }
            }
        }
    }
    // Prefer the newest-looking path when several runtimes are installed.
    candidates.sort();
    candidates.reverse();
    candidates.into_iter().find(|p| valid_java_home(p))
}

