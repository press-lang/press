use super::*;
pub(super) fn project_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Create the starter project layout in `root`: `pressSRC/main.pressl` and
/// an empty `rho.list`. Refuses if any of the project files already exist.
pub(super) fn init_project(root: &Path) -> Result<(), String> {
    let src_dir = root.join("pressSRC");
    let main_file = src_dir.join("main.pressl");
    let rho_list = root.join("rho.list");
    for path in [&src_dir, &root.join("main.pressl"), &rho_list] {
        if path.exists() {
            return Err(format!(
                "refusing to initialise: {} already exists",
                path.display()
            ));
        }
    }
    fs::create_dir(&src_dir)
        .map_err(|e| format!("failed to create {}: {e}", src_dir.display()))?;
    fs::write(
        &main_file,
        "steal( @python )\nprint(\"hello world\")@python\n",
    )
        .map_err(|e| format!("failed to write {}: {e}", main_file.display()))?;
    let mut list = RhoList::new();
    list.key = Some(press::ecosystem::generate_ci_key());
    let text = serde_json::to_string_pretty(&list)
        .map_err(|e| format!("failed to serialize rho.list: {e}"))?;
    fs::write(&rho_list, text)
        .map_err(|e| format!("failed to write {}: {e}", rho_list.display()))?;
    Ok(())
}

pub(super) fn cmd_init() {
    let root = project_root();
    match init_project(&root) {
        Ok(()) => {
            println!("initialised press project in {}", root.display());
            println!("  pressSRC/main.pressl");
            println!("  rho.list");
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

/// Scan every `.pressl` file anywhere under the project root for
/// `steal{ lib @ lang ["custom"] }` forms and return a consolidated list.
pub(super) fn scan_pressl_files(root: &Path) -> Result<Vec<RhoEntry>, String> {
    let press_files = find_pressl_files(root)?;
    let mut entries = Vec::new();
    for path in &press_files {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        let file_entries = collect_steals_from_text(&text)
            .map_err(|e| format!("{}: {}", path.display(), e))?;
        entries.extend(file_entries);
    }
    Ok(entries)
}

pub(super) fn find_pressl_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    walk_dir(root, &mut out)?;
    Ok(out)
}

pub(super) fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let read =
        fs::read_dir(dir).map_err(|e| format!("cannot read dir {}: {}", dir.display(), e))?;
    for entry in read {
        let entry = entry.map_err(|e| format!("dir entry error: {}", e))?;
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Hidden/tool/build directories and nested projects (a directory
            // with its own rho.list) are not part of this project's sources.
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            if path.join("rho.list").is_file() {
                continue;
            }
            walk_dir(&path, out)?;
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(".pressl") {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// Write `pressINDEX/<lang>/<lib>.json` member lists for every steal/use in
/// the project. The file records the binding with an empty member list so
/// the resolver treats that library's members as unknown rather than empty.
/// Hand-curated lists are never overwritten. Called by `rho build`, so
/// there is no separate `rho index` command.
pub(super) fn write_press_index(root: &Path, entries: &[RhoEntry]) -> Result<(), String> {
    let dir = root.join("pressINDEX");
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create pressINDEX/: {e}"))?;
    let mut seen = std::collections::BTreeSet::new();
    for e in entries {
        if !seen.insert((e.language.clone(), e.library.clone())) {
            continue;
        }
        let lang_dir = dir.join(&e.language);
        fs::create_dir_all(&lang_dir)
            .map_err(|e| format!("failed to create {}: {e}", lang_dir.display()))?;
        let path = lang_dir.join(format!("{}.json", e.library));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        // Never overwrite hand-curated member lists.
        if path.exists() {
            let existing = fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
            let already = existing
                .as_ref()
                .and_then(|doc| doc.get("members").and_then(|m| m.as_array()))
                .is_some_and(|m| !m.is_empty());
            if already {
                continue;
            }
        }
        let doc = serde_json::json!({
            "library": e.library,
            "language": e.language,
            "members": [],
        });
        let text = serde_json::to_string_pretty(&doc)
            .map_err(|e| format!("failed to serialize index: {e}"))?;
        fs::write(&path, text).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Scan installed library sandboxes for member names and fill empty
/// `pressINDEX` member lists. Hand-curated lists are never overwritten.
pub(super) fn fill_press_index_members(
    root: &Path,
    store: &EnvironmentStore,
    list: &RhoList,
) -> Result<(), String> {
    for (language, entries) in &list.languages {
        let canonical = press::ecosystem::resolve_language(language)
            .map(|def| def.key)
            .unwrap_or_else(|_| language.clone());
        let sandbox = store.language_dir(&canonical);
        for entry in entries {
            let members = press::guest_abi::scan_library_members(&canonical, &sandbox, &entry.library);
            if members.is_empty() {
                continue;
            }
            let mut dirs = vec![entry.language.clone()];
            if canonical != entry.language {
                dirs.push(canonical.clone());
            }
            for lang in dirs {
                let lang_dir = root.join("pressINDEX").join(&lang);
                fs::create_dir_all(&lang_dir)
                    .map_err(|e| format!("failed to create {}: {e}", lang_dir.display()))?;
                let path = lang_dir.join(format!("{}.json", entry.library));
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
                }
                let existing = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
                let already = existing
                    .as_ref()
                    .and_then(|doc| doc.get("members").and_then(|m| m.as_array()))
                    .is_some_and(|m| !m.is_empty());
                if already {
                    continue;
                }
                let doc = serde_json::json!({
                    "library": entry.library,
                    "language": lang,
                    "members": members,
                });
                let text = serde_json::to_string_pretty(&doc)
                    .map_err(|e| format!("failed to serialize index: {e}"))?;
                fs::write(&path, text)
                    .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// Read the existing `rho.list`, if present and valid. A build keeps the
/// user-set `binary` field across the regenerated dependency list.
pub(super) fn read_existing_rho_list(root: &Path) -> Option<RhoList> {
    let text = fs::read_to_string(root.join("rho.list")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Output executable name from `rho.list` (default `press`). Only a plain
/// file name is allowed, so the binary stays inside the project root.
pub(super) fn binary_name(list: &RhoList) -> Result<String, String> {
    let name = list.binary.as_deref().unwrap_or("press").trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
    {
        return Err(format!(
            "invalid binary name '{}' in rho.list: use a plain file name",
            name
        ));
    }
    Ok(name.to_string())
}

pub(super) fn write_rho_list(root: &Path, entries: &[RhoEntry]) -> Result<RhoList, String> {
    // Keep every user-owned field in `rho.list`: the output name, runtime
    // pins and the native-bridge force list.
    let existing = read_existing_rho_list(root);
    let mut list = RhoList::new();
    if let Some(existing) = existing {
        list.binary = existing.binary;
        list.runtimes = existing.runtimes;
        list.bridge = existing.bridge;
        list.plugins = existing.plugins;
        list.key = existing.key;
    }
    for e in entries {
        list.add(e.language.clone(), e.library.clone(), e.command.clone());
    }
    let path = root.join("rho.list");
    let text = serde_json::to_string_pretty(&list)
        .map_err(|e| format!("failed to serialize rho.list: {}", e))?;
    fs::write(&path, text).map_err(|e| format!("failed to write rho.list: {}", e))?;
    Ok(list)
}

/// Hash of every file that changes build output: project `.pressl` sources,
/// `guest/` crates and `ecosystems/*.toml` overrides. Used to invalidate stale
/// caches when the source changes.
pub(super) fn source_fingerprint(root: &Path) -> String {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_fingerprint_files(root, root, &mut files);
    files.sort();
    let mut blobs: Vec<Vec<u8>> = Vec::new();
    for (rel, path) in files {
        blobs.push(rel.into_bytes());
        if let Ok(bytes) = fs::read(&path) {
            blobs.push(bytes);
        }
    }
    let refs: Vec<&[u8]> = blobs.iter().map(|b| b.as_slice()).collect();
    press::sha256::hex_digest(&refs)
}

fn collect_fingerprint_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if name.starts_with('.')
                || name == "target"
                || name == "node_modules"
                || name == "pressINDEX"
            {
                continue;
            }
            collect_fingerprint_files(root, &path, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let wanted = name.ends_with(".pressl")
                || rel.starts_with("guest/")
                || (rel.starts_with("ecosystems/") && name.ends_with(".toml"));
            if wanted {
                out.push((rel, path));
            }
        }
    }
}

/// Delete generated build files and environment markers for `languages`.
/// `rho build` calls this when the source hash changes or `--refresh` is set;
/// `rho clean` calls it directly.
pub(super) fn refresh_generated_caches(
    root: &Path,
    store: &EnvironmentStore,
    languages: &[String],
) -> Result<(), String> {
    let index = root.join("pressINDEX");
    if index.is_dir() {
        fs::remove_dir_all(&index)
            .map_err(|e| format!("failed to remove {}: {}", index.display(), e))?;
    }
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_file()
            && (name == "press.ll"
                || name.ends_with(".o")
                || name == "press_plugins_gen.rs")
        {
            let _ = fs::remove_file(&path);
        }
    }
    for lang in languages {
        let canonical = press::ecosystem::resolve_language(lang)
            .map(|def| def.key)
            .unwrap_or_else(|_| lang.clone());
        let sandbox = store.language_dir(&canonical);
        for dir in [root.to_path_buf(), sandbox.clone()] {
            for base in [lang.as_str(), canonical.as_str()] {
                for ext in ["rs", "go", "py", "js", "ts", "lua", "rb"] {
                    let _ = fs::remove_file(dir.join(format!("{base}.{ext}")));
                }
            }
        }
        let _ = fs::remove_file(sandbox.join(".rho-environment.json"));
    }
    Ok(())
}

/// Stamp file recording the source hash of the last build in `root`.
pub(super) fn source_stamp_path(root: &Path) -> PathBuf {
    root.join(".rho-source-hash")
}
