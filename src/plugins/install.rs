use super::*;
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

/// What installing a plugin would write, computed without running anything.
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

/// True when the path is a built plugin binary (`.Rhoplugin`).
pub fn is_plugin_binary(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("Rhoplugin")
}

fn find_plugin_binary(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_plugin_binary(p))
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Resolve a path that may be a plugin directory, a `plugin.json` file, or a
/// built `.Rhoplugin` binary.
pub fn locate_manifest(path: &Path) -> Result<InstallSource, String> {
    if path.is_dir() {
        let manifest_path = path.join(MANIFEST_FILE);
        if manifest_path.is_file() {
            return Ok(InstallSource {
                directory: path.to_path_buf(),
                manifest_path,
            });
        }
        if let Some(binary) = find_plugin_binary(path) {
            return Ok(InstallSource {
                directory: path.to_path_buf(),
                manifest_path: binary,
            });
        }
        return Err(format!(
            "no {} or *{PLUGIN_EXTENSION} found in {}",
            MANIFEST_FILE,
            display(path)
        ));
    }
    if !path.is_file() {
        return Err(format!("no plugin found at {}", display(path)));
    }
    let is_manifest = path.file_name().and_then(|n| n.to_str()) == Some(MANIFEST_FILE);
    let is_binary = is_plugin_binary(path);
    if !is_manifest && !is_binary {
        return Err(format!(
            "{} is not a {MANIFEST_FILE} or *{PLUGIN_EXTENSION} file",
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
/// is run; this is also what the plugin manager reports.
pub fn plan_install(store: &EnvironmentStore, path: &Path) -> Result<InstallPlan, String> {
    let source = locate_manifest(path)?;
    let embedded = is_plugin_binary(&source.manifest_path);
    let manifest = if embedded {
        read_embedded_manifest(&source.manifest_path)?
    } else {
        let text = fs::read_to_string(&source.manifest_path)
            .map_err(|e| format!("failed to read {}: {}", display(&source.manifest_path), e))?;
        PluginManifest::parse(&text, &source.manifest_path)?
    };

    let exe = if embedded {
        source.manifest_path.clone()
    } else {
        source.directory.join(&manifest.executable)
    };
    let needs_build = !embedded && !exe.is_file();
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
         Install it from the interactive `manage` menu, which asks before running anything.\n",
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
            "plugin {} {} is already installed at {}; replace it from the interactive `manage` menu",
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

pub(super) fn install_staged(plan: &InstallPlan, staging: &Path) -> Result<InstalledPlugin, String> {
    let tag = plan.manifest.tag.as_str();
    fs::create_dir_all(staging.join("bin"))
        .map_err(|e| format!("failed to create {}: {}", display(staging), e))?;
    let staged_exe = staging.join(&plan.manifest.executable);
    fs::copy(&plan.exe, &staged_exe)
        .map_err(|e| format!("plugin {tag}: failed to copy the executable: {e}"))?;
    set_executable_bit(&staged_exe, tag)?;
    // The staged manifest is the validated model, not the author's text: it is
    // what later builds and the plugin manager read.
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

pub(super) fn run_build_command(dir: &Path, command: &str, tag: &str) -> Result<(), String> {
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

pub(super) fn set_executable_bit(path: &Path, tag: &str) -> Result<(), String> {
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

pub(super) fn check_executable(path: &Path, tag: &str) -> Result<(), String> {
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

