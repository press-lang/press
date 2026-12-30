use super::*;
/// Package managers probed on the host, in order, with the binary that proves
/// each one is installed.
pub(super) const PACKAGE_MANAGERS: [(&str, &str); 4] = [
    ("apt", "apt-get"),
    ("dnf", "dnf"),
    ("zypper", "zypper"),
    ("pacman", "pacman"),
];

/// Make sure every language recorded for this project has its host toolchain
/// before any build output starts. A missing toolchain is installed through the
/// host package manager after the user confirms; sudo verifies the password up
/// front so the install itself does not stall on a prompt.
pub(super) fn ensure_toolchains(root: &Path) -> Result<(), String> {
    let mut languages: Vec<String> = scan_pressl_files(root)?
        .into_iter()
        .map(|e| e.language)
        .collect();
    languages.sort();
    languages.dedup();
    let store = EnvironmentStore::from_env();
    for lang in languages {
        let Ok(def) = press::ecosystem::resolve_language(&lang) else {
            continue;
        };
        apply_toolchain_env(&store, &def.key);
        // A WASM-frontend language compiles libraries to WASM at build time
        // and lowers them through wasm_lower; the produced binary never starts
        // a language runtime. No backend interpreter is needed on PATH.
        let needs_backend = !def.is_wasm_frontend();
        if needs_backend {
            if let Some(check) = def.tool_check.clone() {
                let skip_java_home = def
                    .shim_ldflags
                    .as_deref()
                    .is_some_and(|flags| flags.contains("${JAVA_HOME}"))
                    && detect_java_home().is_some();
                if !skip_java_home && !tool_present(&check) {
                    ensure_toolchain(&def, &check, &store)?;
                }
            }
        }

        if def.is_wasm_frontend() {
            if let Some(frontend_tool) = def.frontend_tool.clone() {
                if !tool_present(&frontend_tool) {
                    install_toolchain(&def, &frontend_tool)?;
                }
            }
        }
    }
    Ok(())
}

fn toolchain_root(store: &EnvironmentStore, language: &str) -> PathBuf {
    store.language_dir(language).join("toolchain")
}

fn toolchain_dirs(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>, Option<PathBuf>) {
    let mut bins = Vec::new();
    for rel in ["usr/bin", "usr/sbin", "bin", "sbin", "usr/libexec/swift/bin"] {
        let dir = root.join(rel);
        if dir.is_dir() {
            bins.push(dir);
        }
    }
    // JDK layouts keep java/javac under usr/lib/jvm/<name>/bin.
    if let Ok(entries) = fs::read_dir(root.join("usr/lib/jvm")) {
        let mut jvms: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        jvms.sort();
        for jvm in jvms {
            let bin = jvm.join("bin");
            if bin.is_dir() {
                bins.push(bin);
            }
        }
    }
    let mut libs = Vec::new();
    for rel in [
        "usr/lib/swift/linux",
        "usr/lib/x86_64-linux-gnu",
        "lib/x86_64-linux-gnu",
        "usr/lib/aarch64-linux-gnu",
        "lib/aarch64-linux-gnu",
        "usr/lib",
        "lib",
    ] {
        let dir = root.join(rel);
        if dir.is_dir() {
            libs.push(dir);
        }
    }
    let mut ruby_libs = Vec::new();
    for rel in [
        "usr/lib/ruby",
        "usr/lib/x86_64-linux-gnu/ruby",
        "usr/lib/aarch64-linux-gnu/ruby",
    ] {
        let dir = root.join(rel);
        if dir.is_dir() {
            ruby_libs.push(dir.clone());
            if let Ok(entries) = fs::read_dir(&dir) {
                let mut children: Vec<_> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                children.sort();
                for child in children {
                    let is_gems = child
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n == "gems" || n == "vendor_ruby");
                    ruby_libs.push(child.clone());
                    if is_gems {
                        if let Ok(grand) = fs::read_dir(&child) {
                            let mut g: Vec<_> = grand
                                .flatten()
                                .map(|e| e.path())
                                .filter(|p| p.is_dir())
                                .collect();
                            g.sort();
                            ruby_libs.extend(g);
                        }
                    }
                }
            }
        }
    }
    let mut java_home = None;
    if let Ok(entries) = fs::read_dir(root.join("usr/lib/jvm")) {
        let mut jvms: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        jvms.sort();
        for jvm in jvms {
            if jvm.join("bin/java").is_file() {
                java_home = Some(jvm);
            }
        }
    }
    (bins, libs, ruby_libs, java_home)
}

fn prepend_env_paths(var: &str, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let old = std::env::var(var).unwrap_or_default();
    let mut parts: Vec<String> = paths
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    if !old.is_empty() {
        for p in old.split(':') {
            if !parts.iter().any(|x| x == p) {
                parts.push(p.to_string());
            }
        }
    }
    std::env::set_var(var, parts.join(":"));
}

fn apply_toolchain_env(store: &EnvironmentStore, language: &str) {
    let root = toolchain_root(store, language);
    if !root.is_dir() {
        return;
    }
    ensure_tool_aliases(&root, language);
    if let Some(scan_dir) = repair_toolchain_paths(&root, language) {
        std::env::set_var("PHP_INI_SCAN_DIR", scan_dir);
    }
    let (bins, libs, ruby_libs, java_home) = toolchain_dirs(&root);
    prepend_env_paths("PATH", &bins);
    prepend_env_paths("LD_LIBRARY_PATH", &libs);
    if !ruby_libs.is_empty() {
        prepend_env_paths("RUBYLIB", &ruby_libs);
    }
    if let Some(home) = java_home {
        std::env::set_var("JAVA_HOME", home);
    }
}

fn ensure_toolchain(
    def: &LanguageDef,
    check: &str,
    store: &EnvironmentStore,
) -> Result<(), String> {
    if tool_present(check) {
        return Ok(());
    }
    match install_toolchain_into_sandbox(def, store) {
        Ok(true) => {
            apply_toolchain_env(store, &def.key);
            if tool_present(check) {
                return Ok(());
            }
        }
        Ok(false) => {}
        Err(e) => {
            // Fall through to the system package-manager path so the user sees
            // the same actionable error/prompt as before.
            let _ = e;
        }
    }
    install_toolchain(def, check)
}

/// Install the distro packages for a toolchain into the global language
/// sandbox (`$PRESS_RHO_HOME/<language>/toolchain`) without root. Returns
/// `Ok(false)` when apt/dpkg is not available.
fn install_toolchain_into_sandbox(
    def: &LanguageDef,
    store: &EnvironmentStore,
) -> Result<bool, String> {
    if !command_exists("apt-get") || !command_exists("apt-cache") || !command_exists("dpkg-deb")
    {
        return Ok(false);
    }
    let Some(packages) = def.toolchain_packages.get("apt") else {
        return Ok(false);
    };
    if packages.trim().is_empty() {
        return Ok(false);
    }
    let root = toolchain_root(store, &def.key);
    let ready = root.join(".ready");
    if ready.is_file() {
        return Ok(true);
    }
    let sandbox = store.language_dir(&def.key);
    fs::create_dir_all(&sandbox)
        .map_err(|e| format!("cannot create {}: {}", sandbox.display(), e))?;
    let staging = sandbox.join(format!(
        ".toolchain-download-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&staging)
        .map_err(|e| format!("cannot create {}: {}", staging.display(), e))?;

    let requested: Vec<String> = packages
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();
    let output = Command::new("apt-cache")
        .args([
            "depends",
            "--recurse",
            "--no-recommends",
            "--no-suggests",
            "--no-conflicts",
            "--no-breaks",
            "--no-replaces",
            "--no-enhances",
        ])
        .args(&requested)
        .output()
        .map_err(|e| format!("apt-cache failed: {}", e))?;
    let mut names: std::collections::BTreeSet<String> = requested.iter().cloned().collect();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if line.starts_with(char::is_whitespace) || line.trim().is_empty() {
            continue;
        }
        let name = line.split(':').next().unwrap_or("").trim();
        if !name.is_empty() && !name.contains('<') && !name.contains('>') {
            names.insert(name.to_string());
        }
    }
    let names: Vec<String> = names.into_iter().collect();
    let dl = Command::new("apt-get")
        .arg("download")
        .args(&names)
        .current_dir(&staging)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("apt-get download failed: {}", e))?;
    if !dl.status.success() {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!(
            "apt-get download failed: {}",
            String::from_utf8_lossy(&dl.stderr).trim()
        ));
    }
    fs::create_dir_all(&root)
        .map_err(|e| format!("cannot create {}: {}", root.display(), e))?;
    let mut debs: Vec<_> = fs::read_dir(&staging)
        .map_err(|e| format!("cannot read {}: {}", staging.display(), e))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("deb"))
        .collect();
    debs.sort();
    for deb in debs {
        let status = Command::new("dpkg-deb")
            .arg("-x")
            .arg(&deb)
            .arg(&root)
            .status()
            .map_err(|e| format!("dpkg-deb failed: {}", e))?;
        if !status.success() {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!("dpkg-deb could not extract {}", deb.display()));
        }
    }
    let _ = fs::remove_dir_all(&staging);
    ensure_tool_aliases(&root, &def.key);
    fs::write(&ready, packages).map_err(|e| format!("cannot write {}: {}", ready.display(), e))?;
    Ok(true)
}

/// Fix paths baked into extracted distro packages. Debian's Composer package
/// hard-codes `/usr/share/php` and `#!/usr/bin/php`; inside the sandbox
/// toolchain those paths must point at the toolchain root instead.
fn repair_toolchain_paths(root: &Path, language: &str) -> Option<PathBuf> {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let prefix = canonical.display().to_string();
    if language == "lua" {
        // Debian's lua-any/luarocks wrappers call /usr/bin/lua* directly.
        let bin = root.join("usr/bin");
        if let Ok(entries) = fs::read_dir(&bin) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                if text.contains("/usr/bin/lua") {
                    let bytes = text.as_bytes();
                    let marker = "/usr/bin/lua";
                    let mut out = String::with_capacity(text.len() + prefix.len());
                    let mut i = 0usize;
                    while let Some(rel) = text[i..].find(marker) {
                        let abs = i + rel;
                        let mut start = abs;
                        while start > 0 {
                            let c = bytes[start - 1];
                            if c.is_ascii_whitespace()
                                || matches!(c, b'\'' | b'"' | b'=' | b'(' | b';' | b'`')
                            {
                                break;
                            }
                            start -= 1;
                        }
                        out.push_str(&text[i..start]);
                        out.push_str(&prefix);
                        out.push_str(marker);
                        i = abs + marker.len();
                    }
                    out.push_str(&text[i..]);
                    let _ = fs::write(&path, out);
                }
            }
        }
        // Prefer the bundled Lua 5.4 interpreter for luarocks wrappers and
        // point Lua's module search paths at the toolchain share/lib trees.
        let lua_any = bin.join("lua-any");
        let _ = fs::write(
            &lua_any,
            format!("#!/bin/bash\nexec {prefix}/usr/bin/lua5.4 \"$@\"\n"),
        );
        std::env::set_var(
            "LUA_PATH",
            format!(
                "{p}/usr/share/lua/5.4/?.lua;{p}/usr/share/lua/5.4/?/init.lua;{p}/usr/local/share/lua/5.4/?.lua;{p}/usr/local/share/lua/5.4/?/init.lua;;",
                p = prefix
            ),
        );
        std::env::set_var(
            "LUA_CPATH",
            format!(
                "{p}/usr/lib/x86_64-linux-gnu/lua/5.4/?.so;{p}/usr/lib/lua/5.4/?.so;{p}/usr/local/lib/lua/5.4/?.so;;",
                p = prefix
            ),
        );
        return None;
    }
    if language != "php" {
        return None;
    }
    let composer = root.join("usr/bin/composer");
    if let Ok(text) = fs::read_to_string(&composer) {
        let fixed = text.replacen("#!/usr/bin/php", "#!/usr/bin/env php", 1);
        if fixed != text {
            let _ = fs::write(&composer, fixed);
        }
    }
    let share = root.join("usr/share/php");
    let mut pending = vec![share];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("php") {
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                if !text.contains("/usr/share/php") {
                    continue;
                }
                let bytes = text.as_bytes();
                let mut out = String::with_capacity(text.len() + prefix.len());
                let mut i = 0usize;
                while let Some(rel) = text[i..].find("/usr/share/php") {
                    let abs = i + rel;
                    let mut start = abs;
                    while start > 0 {
                        let c = bytes[start - 1];
                        if c == b'\'' || c == b'"' || c == b' ' || c == b'=' || c == b'(' {
                            break;
                        }
                        start -= 1;
                    }
                    out.push_str(&text[i..start]);
                    out.push_str(&prefix);
                    out.push_str("/usr/share/php");
                    i = abs + "/usr/share/php".len();
                }
                out.push_str(&text[i..]);
                if out != text {
                    let _ = fs::write(&path, out);
                }
            }
        }
    }
    // Enable the bundled PHP extensions with paths inside the toolchain.
    let mut ext_dir: Option<PathBuf> = None;
    if let Ok(entries) = fs::read_dir(canonical.join("usr/lib/php")) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        ext_dir = dirs
            .into_iter()
            .find(|d| d.is_dir() && d.join("mbstring.so").is_file());
    }
    let mut scan_dir: Option<PathBuf> = None;
    if let Some(ext_dir) = ext_dir {
        let mut etc = canonical.join("etc/php");
        if let Ok(entries) = fs::read_dir(&etc) {
            let mut versions: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            versions.sort();
            if let Some(v) = versions
                .iter()
                .rev()
                .find(|p| p.join("cli").is_dir())
            {
                etc = v.join("cli/conf.d");
            }
        } else {
            etc = canonical.join("etc/php/cli/conf.d");
        }
        if fs::create_dir_all(&etc).is_ok() {
            let ini = format!(
                "extension_dir={}\nextension=iconv.so\nextension=mbstring.so\nextension=intl.so\nextension=phar.so\nextension=tokenizer.so\nextension=fileinfo.so\nextension=posix.so\nextension=ctype.so\n",
                ext_dir.display()
            );
            let ini_path = etc.join("99-press.ini");
            let _ = fs::write(&ini_path, ini);
            scan_dir = Some(etc);
        }
    }
    scan_dir
}

/// Create the command names the frontend expects when a package only installs
/// a versioned binary (for example `lua5.4` -> `lua`).
fn ensure_tool_aliases(root: &Path, language: &str) {
    let bin = root.join("usr/bin");
    if !bin.is_dir() {
        return;
    }
    let mut aliases: Vec<(&str, Vec<String>)> = Vec::new();
    match language {
        "lua" => aliases.push(("lua", vec!["lua5.4".into(), "lua5.3".into()])),
        "php" => aliases.push(("php", Vec::new())),
        "node" | "javascript" | "typescript" => {
            aliases.push(("node", vec!["nodejs".into()]));
        }
        _ => {}
    }
    for (alias, mut candidates) in aliases {
        if bin.join(alias).exists() {
            continue;
        }
        if candidates.is_empty() {
            if let Ok(entries) = fs::read_dir(&bin) {
                let mut names: Vec<String> = entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                    .filter(|n| n.starts_with(alias) && n != alias)
                    .filter(|n| {
                        if alias == "php" {
                            n.strip_prefix("php")
                                .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
                        } else {
                            true
                        }
                    })
                    .collect();
                names.sort();
                names.reverse();
                candidates = names;
            }
        }
        if let Some(target) = candidates
            .iter()
            .find(|c| bin.join(c).is_file())
            .cloned()
        {
            #[cfg(unix)]
            {
                let _ = std::os::unix::fs::symlink(&target, bin.join(alias));
            }
            #[cfg(not(unix))]
            {
                let _ = fs::copy(bin.join(&target), bin.join(alias));
            }
        }
    }
}

pub(super) fn install_toolchain(def: &LanguageDef, check: &str) -> Result<(), String> {
    let name = &def.name;
    let Some(manager) = PACKAGE_MANAGERS
        .iter()
        .find(|(_, bin)| command_exists(bin))
        .map(|(manager, _)| *manager)
    else {
        return Err(format!(
            "{} toolchain is missing and no supported package manager was found; \
             install it and run `{}` to verify",
            name, check
        ));
    };
    let Some(packages) = def.toolchain_packages.get(manager) else {
        return Err(format!(
            "{} toolchain is missing and has no {} package; install it and run `{}` to verify",
            name, manager, check
        ));
    };

    let install = match manager {
        "apt" => format!("apt-get update && apt-get install -y {}", packages),
        "dnf" => format!("dnf install -y {}", packages),
        "zypper" => format!("zypper --non-interactive install {}", packages),
        _ => format!("pacman -S --noconfirm --needed {}", packages),
    };
    let command = if is_root() {
        install
    } else {
        format!("sudo -v && sudo sh -c '{}'", install)
    };

    let prompt = format!(
        "{} toolchain is missing (`{}` failed).\nrho can install it with:\n  {}\n\nInstall now?",
        name, check, command
    );
    let answer = super::rho_ui::confirm(&prompt)
        .map_err(|e| format!("failed to write prompt: {}", e))?;
    let Some(answer) = answer else {
        return Err(format!(
            "{} toolchain is missing; install it with `{}`",
            name, command
        ));
    };
    if !answer {
        return Err(format!(
            "{} toolchain is required; installation declined",
            name
        ));
    }

    let status = press::shell_command(&command)
        .status()
        .map_err(|e| format!("failed to run `{}`: {}", command, e))?;
    if !status.success() {
        return Err(format!(
            "installing the {} toolchain failed: `{}`",
            name, command
        ));
    }
    if !tool_present(check) {
        return Err(format!(
            "{} toolchain is still missing after installing; run `{}` to verify",
            name, check
        ));
    }
    println!("{} toolchain installed.", name);
    Ok(())
}

pub(super) fn tool_present(check: &str) -> bool {
    let trimmed = check.trim();
    if trimmed.is_empty() {
        return false;
    }
    for prefix in ["command -v ", "which "] {
        if let Some(bin) = trimmed.strip_prefix(prefix) {
            let bin = bin.trim();
            // Only use the direct PATH lookup for a bare command name. Compound
            // shell lines such as `which cc || which clang` must run through sh.
            if !bin.is_empty()
                && !bin
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '|' | '&' | ';' | '<' | '>' | '(' | ')'))
            {
                return command_exists(bin);
            }
        }
    }
    press::shell_command(trimmed)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub(super) fn command_exists(bin: &str) -> bool {
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let bin = bin.trim();
        if bin.is_empty() {
            return false;
        }
        let executable = |path: &Path| {
            fs::metadata(path)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        };
        if bin.contains('/') {
            return executable(Path::new(bin));
        }
        let path = match std::env::var_os("PATH") {
            Some(p) => p,
            None => return false,
        };
        std::env::split_paths(&path).any(|dir| executable(&dir.join(bin)))
    }
    #[cfg(windows)]
    {
        let path = match std::env::var_os("PATH") {
            Some(p) => p,
            None => return false,
        };
        for dir in std::env::split_paths(&path) {
            for ext in [".exe", ".cmd", ".bat", ""] {
                if dir.join(format!("{bin}{ext}")).is_file() {
                    return true;
                }
            }
        }
        false
    }
}

/// Verify the system (sudo) password up front, so the following privileged
/// step does not stall on a prompt. `action` names the operation in the error.
pub(super) fn require_system_password(action: &str) -> Result<(), String> {
    if is_root() {
        return Ok(());
    }
    let status = Command::new("sudo")
        .arg("-v")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    match status {
        Ok(s) if s.success() => Ok(()),
        _ => Err(format!("`{action}` requires the system password")),
    }
}

pub(super) fn is_root() -> bool {
    #[cfg(windows)]
    {
        false
    }
    #[cfg(not(windows))]
    {
        Command::new("id")
            .arg("-u")
            .output()
            .map(|o| o.stdout == b"0\n")
            .unwrap_or(false)
    }
}
