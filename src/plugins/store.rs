use super::*;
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

