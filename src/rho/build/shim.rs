use super::*;
/// Deterministic content hash input for a library sandbox tree: sorted
/// relative paths followed by file bytes, separated by NUL.
fn tree_hash_bytes(root: &Path) -> Vec<u8> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                files.push((rel, path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (rel, path) in files {
        out.extend_from_slice(rel.as_bytes());
        out.push(0);
        if let Ok(bytes) = fs::read(&path) {
            out.extend_from_slice(&bytes);
        }
        out.push(0);
    }
    out
}

/// SHA-256 of several byte strings, each followed by a NUL so adjacent parts
/// cannot alias each other. Computed in-process (no coreutils needed).
pub(crate) fn sha256_of_parts(parts: &[&[u8]]) -> Result<String, String> {
    let mut hash = press::sha256::Sha256::new();
    for part in parts {
        hash.update(part);
        hash.update(&[0]);
    }
    Ok(hash.finish_hex())
}

/// Publish cached bytes atomically beside a SHA-256 sidecar, so a concurrent
/// build never reads a half-written cache entry.
fn publish_cached_bytes(out_dir: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "cache".to_string());
    let temporary = out_dir.join(format!(".{}.{}.{}.tmp", name, std::process::id(), counter));
    fs::write(&temporary, bytes)
        .map_err(|e| format!("cannot write {}: {}", temporary.display(), e))?;
    let recorded = sha256_of_parts(&[bytes])?;
    let digest_temporary = out_dir.join(format!(
        ".{}.{}.{}.sha256",
        name,
        std::process::id(),
        counter
    ));
    fs::write(&digest_temporary, format!("{recorded}\n"))
        .map_err(|e| format!("cannot write {}: {}", digest_temporary.display(), e))?;
    fs::rename(&digest_temporary, shim_digest_path(target)).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_file(&digest_temporary);
        format!("failed to publish digest for {}: {}", target.display(), e)
    })?;
    fs::rename(&temporary, target).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("failed to publish {}: {}", target.display(), e)
    })?;
    Ok(())
}

/// Return the frontend `.wasm` bytes for a content key, running `run` only on
/// a cache miss. The cache lives in the shared cache directory
/// (`PRESS_RHO_CACHE`), so builds with different stores or test temp dirs can
/// reuse the frontend output.
fn cached_frontend_wasm(
    progress: &rho_ui::Progress,
    store: &EnvironmentStore,
    cache_name: &str,
    digest_parts: &[&[u8]],
    label: &str,
    run: impl FnOnce() -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    let digest = sha256_of_parts(digest_parts)?;
    let short: String = digest.chars().take(16).collect();
    let out_dir = store.frontend_cache_dir();
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;
    let cached = out_dir.join(format!("{cache_name}-{short}.wasm"));
    if cached.is_file() && shim_object_intact(&cached) {
        progress.log(format!(
            "{} frontend wasm up to date ({})",
            label,
            cached.display()
        ));
        return fs::read(&cached)
            .map_err(|e| format!("cannot read cached frontend wasm {}: {}", cached.display(), e));
    }
    let bytes = run()?;
    publish_cached_bytes(&out_dir, &cached, &bytes)?;
    progress.log(format!(
        "cached {} frontend wasm -> {}",
        label,
        cached.display()
    ));
    Ok(bytes)
}

/// Version string for a WASM frontend, used in the shim cache key. Runs the
/// registry `frontend_version` command when present; otherwise falls back to
/// the command text itself so a frontend edit still invalidates the cache.
fn frontend_version_string(def: &LanguageDef) -> Result<String, String> {
    let Some(cmd) = def.frontend_version.as_deref() else {
        return Ok(def.frontend.clone().unwrap_or_default());
    };
    let output = press::shell_command(cmd)
        .current_dir(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        .output()
        .map_err(|e| format!("failed to run frontend_version for {}: {}", def.key, e))?;
    if !output.status.success() {
        return Err(format!(
            "frontend_version command failed for {}: {}",
            def.key, cmd
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run a registry WASM frontend for every stolen library of one language and
/// return the produced `.wasm` bytes. One module per language (the plan's
/// "one object per language module" rule); the frontend sees all libraries.
fn run_wasm_frontend(
    progress: &rho_ui::Progress,
    root: &Path,
    shim: &ShimBuild,
    store: &EnvironmentStore,
    members: &str,
) -> Result<Vec<u8>, String> {
    let def = &shim.def;
    let template = def
        .frontend
        .as_deref()
        .ok_or_else(|| format!("language '{}' has no frontend command", def.key))?;
    let output = store.shims_dir().join(format!(
        ".frontend-{}-{}.wasm",
        def.key,
        std::process::id()
    ));
    let _ = fs::remove_file(&output);
    let sandbox = store.language_dir(&def.key);
    let libs: Vec<String> = shim
        .entries
        .iter()
        .map(|e| e.library.clone())
        .collect();
    let lib = libs.join(" ");
    let quote = |s: &str| -> String {
        let mut out = String::from("'");
        for b in s.bytes() {
            if b == b'\'' {
                out.push('\'');
                out.push('\'');
            } else {
                out.push(b as char);
            }
        }
        out.push('\'');
        out
    };
    let command = template
        .replace("{lib}", &quote(&lib))
        .replace("{sandbox}", &quote(&sandbox.display().to_string()))
        .replace("{output}", &quote(&output.display().to_string()))
        .replace("{language}", &quote(&def.key))
        .replace("{root}", &quote(&root.display().to_string()));
    progress.log(format!(
        "running {} frontend: {}",
        def.key, command
    ));
    let mut frontend = press::shell_command(&command);
    frontend.current_dir(root);
    if !members.is_empty() {
        frontend.env("PRESS_WASM_MEMBERS", members);
    }
    let debug_out = frontend
        .output()
        .map_err(|e| format!("frontend failed to start for {}: {}", def.key, e))?;
    let status = debug_out.status;
    if !status.success() {
        let _ = fs::remove_file(&output);
        let detail = format!(
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&debug_out.stdout),
            String::from_utf8_lossy(&debug_out.stderr)
        );
        progress.log(detail.clone());
        return Err(format!(
            "frontend command failed for {}: {} ({})",
            def.key, command, detail
        ));
    }
    let bytes = fs::read(&output).map_err(|e| {
        format!(
            "frontend for {} did not produce {}: {}",
            def.key,
            output.display(),
            e
        )
    });
    let _ = fs::remove_file(&output);
    bytes
}

/// Build (or reuse) the one shared runtime object for a language (or the
/// generic object for wasm-aot). `None` emits the unsuffixed generic object.
pub(crate) fn build_wasm_runtime(
    progress: &rho_ui::Progress,
    language: Option<&str>,
) -> Result<PathBuf, String> {
    let store = EnvironmentStore::from_env();
    let out_dir = store.shims_dir();
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;
    let label = language
        .map(|l| press::guest_abi::symbol_part(l))
        .unwrap_or_else(|| "generic".to_string());
    let mut digest_parts: Vec<&[u8]> = vec![
        press::wasm_runtime::RUNTIME_VERSION.as_bytes(),
        label.as_bytes(),
    ];
    if let Some(lang) = language {
        digest_parts.push(lang.as_bytes());
    }
    let digest = sha256_of_parts(&digest_parts)?;
    let short: String = digest.chars().take(16).collect();
    let object = out_dir.join(format!("press_wasm_runtime_{label}.{short}.o"));
    if object.is_file() && shim_object_intact(&object) {
        return Ok(object);
    }
    let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = out_dir.join(format!(
        ".press_wasm_runtime_{label}.{}.{}.o",
        std::process::id(),
        counter
    ));
    press::wasm_runtime::emit_runtime_object_for(&temporary, language)?;
    let built = fs::read(&temporary)
        .map_err(|e| format!("cannot read built wasm runtime: {e}"))?;
    let recorded = sha256_of_parts(&[built.as_slice()])?;
    let digest_temporary = out_dir.join(format!(
        ".press_wasm_runtime.{}.{}.sha256",
        std::process::id(),
        counter
    ));
    fs::write(&digest_temporary, format!("{recorded}\n"))
        .map_err(|e| format!("cannot record wasm runtime digest: {e}"))?;
    fs::rename(&digest_temporary, shim_digest_path(&object))
        .map_err(|e| format!("cannot publish wasm runtime digest: {e}"))?;
    fs::rename(&temporary, &object)
        .map_err(|e| format!("cannot publish wasm runtime object: {e}"))?;
    progress.log(format!("built shared wasm runtime -> {}", object.display()));
    Ok(object)
}

/// Run the registry frontend for exactly one library and return the produced
/// `.wasm` bytes. `member_sigs` carries scanned arities so member exports use
/// the right wasm signature.
fn run_frontend_one(
    progress: &rho_ui::Progress,
    root: &Path,
    shim: &ShimBuild,
    store: &EnvironmentStore,
    library: &str,
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let def = &shim.def;
    let template = def
        .frontend
        .as_deref()
        .ok_or_else(|| format!("language '{}' has no frontend command", def.key))?;
    let part = press::guest_abi::symbol_part(library);
    let output = store.shims_dir().join(format!(
        ".frontend-{}-{}-{}.wasm",
        def.key,
        part,
        std::process::id()
    ));
    let _ = fs::remove_file(&output);
    let sandbox = store.language_dir(&def.key);
    let quote = |s: &str| -> String {
        let mut out = String::from("'");
        for b in s.bytes() {
            if b == b'\'' {
                out.push('\'');
                out.push('\'');
            } else {
                out.push(b as char);
            }
        }
        out.push('\'');
        out
    };
    let command = template
        .replace("{lib}", &quote(library))
        .replace("{sandbox}", &quote(&sandbox.display().to_string()))
        .replace("{output}", &quote(&output.display().to_string()))
        .replace("{language}", &quote(&def.key))
        .replace("{root}", &quote(&root.display().to_string()));
    progress.log(format!("running {} frontend: {}", def.key, command));
    let mut frontend = press::shell_command(&command);
    frontend.current_dir(root);
    let names: Vec<String> = member_sigs.iter().map(|(n, _)| n.clone()).collect();
    if !names.is_empty() {
        frontend.env("PRESS_WASM_MEMBERS", names.join(","));
        let sigs: Vec<String> = member_sigs
            .iter()
            .map(|(n, a)| format!("{n}:{a}"))
            .collect();
        frontend.env("PRESS_WASM_MEMBER_SIGS", sigs.join(","));
    }
    let debug_out = frontend
        .output()
        .map_err(|e| format!("frontend failed to start for {}: {}", def.key, e))?;
    let status = debug_out.status;
    if !status.success() {
        let _ = fs::remove_file(&output);
        let detail = format!(
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&debug_out.stdout),
            String::from_utf8_lossy(&debug_out.stderr)
        );
        progress.log(detail.clone());
        return Err(format!(
            "frontend command failed for {}: {} ({})",
            def.key, command, detail
        ));
    }
    let bytes = fs::read(&output).map_err(|e| {
        format!(
            "frontend for {} did not produce {}: {}",
            def.key,
            output.display(),
            e
        )
    });
    let _ = fs::remove_file(&output);
    bytes
}

/// Dotted call spellings used in project sources whose final segment is a
/// known member of this library. These become extra descriptor aliases so
/// callers can qualify a member with a class/module name that differs from
/// the package name (for example PHP `Uuid.uuid4` for `ramsey/uuid`).
fn source_call_spellings(
    root: &Path,
    known: &std::collections::BTreeMap<String, usize>,
) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let Ok(files) = find_pressl_files(root) else {
        return out;
    };
    for path in files {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(calls) = press::rho_scan::collect_call_spellings_from_text(&text) else {
            continue;
        };
        for (name, arity) in calls {
            let last = name.rsplit('.').next().unwrap_or("");
            if known.is_empty() {
                if name.contains('.') {
                    out.push((name, arity));
                }
            } else if known.contains_key(&name) || known.contains_key(last) {
                out.push((name, arity));
            }
        }
    }
    out
}

/// Build per-library objects for one wasm-frontend language, plus an
/// aggregate getter object whose descriptor lists every library's members.
fn build_wasm_frontend_shim(
    progress: &rho_ui::Progress,
    root: &Path,
    shim: &ShimBuild,
) -> Result<Vec<PathBuf>, String> {
    let def = &shim.def;
    let getter = &shim.getter;
    let store = EnvironmentStore::from_env();
    let out_dir = store.shims_dir();
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;
    let sandbox = store.language_dir(&def.key);
    let dump_ir = std::env::var_os("PRESS_WASM_DUMP_IR").is_some_and(|v| {
        let v = v.to_string_lossy();
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    });
    let frontend_version = frontend_version_string(def)?;
    let frontend_cmd = def.frontend.clone().unwrap_or_default();
    let lane_version = press::wasm_lower::LOWERING_VERSION.to_string();
    let baked_sandbox = fs::canonicalize(&sandbox).unwrap_or_else(|_| sandbox.clone());

    let mut objects: Vec<PathBuf> = Vec::new();
    let mut aggregate_entries: Vec<(String, String)> = Vec::new();
    let mut aggregate_inits: Vec<String> = Vec::new();
    let mut aggregate_finis: Vec<String> = Vec::new();
    let mut seen_libraries: HashSet<String> = HashSet::new();

    for entry in &shim.entries {
        let library = &entry.library;
        if !seen_libraries.insert(library.clone()) {
            continue;
        }
        // Member list: hand-curated pressINDEX entries first, then the source
        // scan; arities come from pressINDEX (`member_arities`), the scanner,
        // or default 2.
        let mut members: Vec<String> = Vec::new();
        let mut index_arities: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let index = root
            .join("pressINDEX")
            .join(&def.key)
            .join(format!("{}.json", library));
        if let Ok(text) = fs::read_to_string(&index) {
            if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(list) = doc.get("members").and_then(|m| m.as_array()) {
                    for m in list {
                        if let Some(name) = m.as_str() {
                            if !members.iter().any(|n| n == name) {
                                members.push(name.to_string());
                            }
                        }
                    }
                }
                if let Some(map) = doc
                    .get("member_arities")
                    .and_then(|m| m.as_object())
                {
                    for (name, value) in map {
                        if let Some(arity) = value.as_u64() {
                            index_arities.insert(name.clone(), arity.min(2) as usize);
                        }
                    }
                }
            }
        }
        let scanned = press::guest_abi::scan_library_arities(&def.key, &sandbox, library);
        if members.is_empty() {
            members = scanned.iter().map(|(n, _)| n.clone()).collect();
        }
        let mut member_sigs: Vec<(String, usize)> = Vec::new();
        let mut member_arity: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for name in &members {
            let arity = index_arities
                .get(name)
                .copied()
                .or_else(|| {
                    scanned
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, a)| *a)
                })
                .unwrap_or(2);
            member_sigs.push((name.clone(), arity));
            member_arity.insert(name.clone(), arity);
            // Call sites may use `lib.member`, the bare member name, or a
            // module-table path whose last segment is the member (for example
            // Lua `function M.greet` scanned as `M.greet` but called as
            // `mymod.greet`). The guest ABI accepts these forms, so register
            // the spellings in the descriptor.
            let bare_from_lib = name.strip_prefix(&format!("{library}."));
            if let Some(bare) = bare_from_lib {
                if !bare.is_empty() {
                    member_sigs.push((bare.to_string(), arity));
                }
            } else if !library.is_empty() {
                member_sigs.push((format!("{library}.{name}"), arity));
            }
            if let Some(last) = name.rsplit('.').next() {
                if !last.is_empty() && last != name {
                    member_sigs.push((last.to_string(), arity));
                    if !library.is_empty() {
                        member_sigs.push((format!("{library}.{last}"), arity));
                    }
                }
            }
        }
        let call_spellings = source_call_spellings(root, &member_arity);
        let wanted_calls: Vec<String> = call_spellings.iter().map(|(n, _)| n.clone()).collect();
        let mut sig_map: std::collections::BTreeMap<String, usize> =
            member_sigs.into_iter().collect();
        for (name, arity) in call_spellings {
            sig_map.insert(name, arity);
        }
        let member_sigs: Vec<(String, usize)> = sig_map.into_iter().collect();
        let _ = &wanted_calls;
        let lib_part = press::guest_abi::symbol_part(library);
        let lib_getter = format!("{getter}__{lib_part}");
        let prefix = format!("press_{}_{}", press::guest_abi::symbol_part(&def.key), lib_part);
        let members_key: String = member_sigs
            .iter()
            .map(|(n, a)| format!("{n}:{a}"))
            .collect::<Vec<_>>()
            .join(",");
        let sandbox_tree = tree_hash_bytes(&sandbox);
        let cache_name = format!(
            "{}-{}",
            press::guest_abi::symbol_part(&def.key),
            lib_part
        );
        let wasm = cached_frontend_wasm(
            progress,
            &store,
            &cache_name,
            &[
                def.key.as_bytes(),
                frontend_cmd.as_bytes(),
                frontend_version.as_bytes(),
                library.as_bytes(),
                members_key.as_bytes(),
                &sandbox_tree,
                shim.runtime_version.as_bytes(),
            ],
            &lib_getter,
            || run_frontend_one(progress, root, shim, &store, library, &member_sigs),
        )?;
        let digest = sha256_of_parts(&[
            lib_getter.as_bytes(),
            shim.runtime_version.as_bytes(),
            members_key.as_bytes(),
            &[(def.thread_class() == "free") as u8],
            frontend_cmd.as_bytes(),
            frontend_version.as_bytes(),
            &wasm,
            lane_version.as_bytes(),
            def.shim_lang.as_deref().unwrap_or("").as_bytes(),
            &[dump_ir as u8],
        ])?;
        let short: String = digest.chars().take(16).collect();
        let object = out_dir.join(format!("{lib_getter}.{short}.o"));
        let lib_object = if object.is_file() && shim_object_intact(&object) {
            progress.log(format!("shim {} up to date ({})", lib_getter, object.display()));
            object
        } else {
            let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temporary = out_dir.join(format!(
                ".{}.{}.{}.o",
                lib_getter,
                std::process::id(),
                counter
            ));
            progress.step(format!("Validate wasm-frontend guest ({library})"), || {
                press::wasm_lower::validate_lane(&wasm).map_err(|e| e.to_string())
            })?;
            let mut opts = press::wasm_lower::LowerOptions::default();
            opts.language = def.key.clone();
            opts.module_name = format!("press-{}-{lib_part}", def.key);
            opts.getter = lib_getter.clone();
            opts.symbol_prefix = prefix.clone();
            opts.capabilities = def.capabilities.clone();
            opts.preopen_dir = Some(baked_sandbox.display().to_string());
            let mut bindings = def.frontend_imports.clone();
            for (imp, sym) in [
                ("env.press_rt_concat_raw", "press_rt_concat_raw"),
                ("env.press_rt_put_raw", "press_rt_put_raw"),
            ] {
                if !bindings.iter().any(|b| b.starts_with(&format!("{imp}="))) {
                    bindings.push(format!("{imp}={sym}"));
                }
            }
            for binding in &bindings {
                let (imp, symbol) = binding.split_once('=').ok_or_else(|| {
                    format!(
                        "language '{}' frontend_imports entry `{}` must be `module.name=symbol`",
                        def.key, binding
                    )
                })?;
                let (module, name) = imp.split_once('.').ok_or_else(|| {
                    format!(
                        "language '{}' frontend_imports entry `{}` must be `module.name=symbol`",
                        def.key, binding
                    )
                })?;
                let symbol = symbol.trim();
                let bound = if symbol.starts_with("press_") {
                    press::wasm_runtime::scoped_symbol(symbol, &def.key)
                } else {
                    symbol.to_string()
                };
                opts.bind_host_import(module.trim(), name.trim(), &bound);
            }
            opts.dump_ir = dump_ir;
            opts.per_thread = def.thread_class() == "free";
            progress.step(format!("Lower wasm-frontend guest ({library})"), || {
                press::wasm_lower::lower_to_object(&wasm, &opts, &temporary)
                    .map_err(|e| e.to_string())
            })?;
            let built = fs::read(&temporary)
                .map_err(|e| format!("cannot read built shim {lib_getter}: {e}"))?;
            let recorded = sha256_of_parts(&[built.as_slice()])?;
            let digest_tmp = out_dir.join(format!(
                ".{lib_getter}.{}.{}.sha256",
                std::process::id(),
                counter
            ));
            fs::write(&digest_tmp, format!("{recorded}\n"))
                .map_err(|e| format!("cannot record digest for {lib_getter}: {e}"))?;
            let _ = fs::rename(&digest_tmp, shim_digest_path(&object));
            fs::rename(&temporary, &object)
                .map_err(|e| format!("failed to publish shim {lib_getter}: {e}"))?;
            if dump_ir {
                let src_ll = temporary.with_extension("ll");
                let dst_ll = object.with_extension("ll");
                if src_ll.is_file() {
                    let _ = fs::rename(&src_ll, &dst_ll);
                }
            }
            progress.log(format!("built shim {lib_getter} -> {}", object.display()));
            object
        };
        objects.push(lib_object);

        // Aggregate only the functions the validated guest module really
        // exports. The old stub frontend always emitted a fixed builtin
        // surface; a real C/Rust module exports just its own symbols.
        let actual_exports = press::wasm_lower::wasm_export_names(&wasm)
            .map_err(|e| e.to_string())?;
        let mut export_entries: Vec<(String, String)> = Vec::new();
        for exp in &actual_exports {
            export_entries.push((
                exp.clone(),
                format!("{prefix}$entry_{}", press::guest_abi::symbol_part(exp)),
            ));
        }
        // Register dotted call spellings (lib.member, module.member) whose
        // final segment is an actual guest export.
        for (member, _) in &member_sigs {
            if export_entries.iter().any(|(n, _)| n == member) {
                continue;
            }
            let last = member.rsplit('.').next().unwrap_or(member);
            if let Some(exp) = actual_exports.iter().find(|e| e.as_str() == last) {
                export_entries.push((
                    member.clone(),
                    format!("{prefix}$entry_{}", press::guest_abi::symbol_part(exp)),
                ));
            }
        }
        for (name, sym) in export_entries {
            if aggregate_entries.iter().any(|(n, _)| n == &name) {
                continue;
            }
            aggregate_entries.push((name, sym));
        }
        aggregate_inits.push(format!("{prefix}$shim_init"));
        aggregate_finis.push(format!("{prefix}$shim_fini"));
    }

    // Aggregate getter object: the one visible `press_shim_<lang>()` symbol.
    let mut aggregate_key = String::new();
    for (name, sym) in &aggregate_entries {
        aggregate_key.push_str(name);
        aggregate_key.push(':');
        aggregate_key.push_str(sym);
        aggregate_key.push('\n');
    }
    for sym in &aggregate_inits {
        aggregate_key.push_str(sym);
        aggregate_key.push('\n');
    }
    let agg_digest = sha256_of_parts(&[
        getter.as_bytes(),
        def.key.as_bytes(),
        aggregate_key.as_bytes(),
        lane_version.as_bytes(),
        b"aggregate-getter-v2",
    ])?;
    let ashort: String = agg_digest.chars().take(16).collect();
    let agg_obj = out_dir.join(format!("{getter}.{ashort}.o"));
    if !(agg_obj.is_file() && shim_object_intact(&agg_obj)) {
        let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = out_dir.join(format!(
            ".{getter}.{}.{}.o",
            std::process::id(),
            counter
        ));
        progress.step(format!("Build {} getter", getter), || {
            press::wasm_lower::emit_aggregate_getter_object(
                &tmp,
                &def.key,
                getter,
                &aggregate_entries,
                &aggregate_inits,
                &aggregate_finis,
            )
            .map_err(|e| e.to_string())
        })?;
        let built = fs::read(&tmp).map_err(|e| format!("cannot read aggregate getter: {e}"))?;
        let recorded = sha256_of_parts(&[built.as_slice()])?;
        let dt = out_dir.join(format!(
            ".{getter}.{}.{}.sha256",
            std::process::id(),
            counter
        ));
        fs::write(&dt, format!("{recorded}\n"))
            .map_err(|e| format!("cannot record getter digest: {e}"))?;
        let _ = fs::rename(&dt, shim_digest_path(&agg_obj));
        fs::rename(&tmp, &agg_obj)
            .map_err(|e| format!("failed to publish aggregate getter: {e}"))?;
        progress.log(format!("built aggregate getter {getter} -> {}", agg_obj.display()));
    }
    objects.push(agg_obj);
    Ok(objects)
}

/// Compile one shim to localized object file(s). Only the getter(s) stay
/// visible; everything else is hidden so two shims cannot collide.
pub(crate) fn build_shim(
    progress: &rho_ui::Progress,
    root: &Path,
    shim: &ShimBuild,
) -> Result<Vec<PathBuf>, String> {
    let getter = &shim.getter;
    let def = &shim.def;
    let is_rust = def.shim_lang.as_deref() == Some("rust");
    let is_wasm_aot = def.shim_lang.as_deref() == Some("wasm-aot");
    let is_wasm_frontend = def.is_wasm_frontend();
    if is_wasm_frontend {
        return build_wasm_frontend_shim(progress, root, shim);
    }

    let source = if is_wasm_frontend {
        None
    } else if let Some(relative) = def.shim_src.as_deref() {
        Some(
            locate_shim_source(root, relative)
                .or_else(|| locate_shim_dir(root, relative))
                .ok_or_else(|| {
                    format!(
                        "shim source {} not found (looked near {} and the press checkout)",
                        relative,
                        root.display()
                    )
                })?,
        )
    } else {
        return Err(format!(
            "language '{}' declares shim {} but no shim_src",
            def.key, getter
        ));
    };
    let store = EnvironmentStore::from_env();
    let out_dir = store.shims_dir();
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;

    let dump_ir = std::env::var_os("PRESS_WASM_DUMP_IR").is_some_and(|v| {
        let v = v.to_string_lossy();
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    });
    let sandbox = store.language_dir(&def.key);
    let mut member_lists = Vec::new();
    for entry in &shim.entries {
        let index = root
            .join("pressINDEX")
            .join(&def.key)
            .join(format!("{}.json", entry.library));
        if let Ok(text) = fs::read_to_string(&index) {
            if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(members) = doc.get("members").and_then(|m| m.as_array()) {
                    let names: Vec<String> = members
                        .iter()
                        .filter_map(|m| m.as_str().map(str::to_string))
                        .collect();
                    if !names.is_empty() {
                        member_lists.extend(names);
                    }
                }
            }
        }
    }
    let members = member_lists.join(",");

    // Frontend-driven WASM builds (docs/wasm-every-language-plan.md): run the
    // build-time frontend before the cache lookup so its output hash joins the
    // cache key. A cache hit still skips validate/lower/emit.
    let frontend_wasm = if is_wasm_frontend && def.frontend.is_some() {
        Some(run_wasm_frontend(
            progress,
            root,
            shim,
            &store,
            &members,
        )?)
    } else {
        None
    };

    // Rust shims (§18.4) are cargo `staticlib` crates in a directory;
    // wasm-aot shims (§4) are guest `.wasm` files lowered in-process.
    // wasm-frontend shims run a build-time frontend to produce a .wasm, then
    // lower it through the same WASM lane (docs/wasm-every-language-plan.md).
    // The registry decides (`shim_lang`), never per-language Rust code (P6).
    let cxx = if is_rust || is_wasm_aot || is_wasm_frontend {
        String::new()
    } else {
        let cxx = def
            .shim_cxxflags
            .as_deref()
            .unwrap_or("-std=c++17 -O2 -fPIC -fvisibility=hidden");
        expand_env_vars(cxx)?
    };
    // Bake the active store into the shim so a binary still finds its packages
    // when it runs without PRESS_RHO_HOME set. An explicit environment value
    // at runtime still wins.
    let baked_root = fs::canonicalize(store.root()).unwrap_or_else(|_| store.root().to_path_buf());

    // Cache objects by content. The key covers the shim source only for Rust
    // staticlib shims; for wasm-aot and wasm-frontend the shim source is empty
    // and must not participate in the cache key, so edits to an unused
    // `src/backends/` tree never invalidate a WASM-shim cache entry.
    let source_bytes = if is_rust {
        let source = source
            .as_ref()
            .ok_or_else(|| format!("shim {} missing source dir", getter))?;
        let mut files = vec![source.join("Cargo.toml"), source.join("Cargo.lock")];
        let src_dir = source.join("src");
        let mut rs_files: Vec<PathBuf> = Vec::new();
        let mut pending = vec![src_dir];
        while let Some(dir) = pending.pop() {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        pending.push(path);
                    } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                        rs_files.push(path);
                    }
                }
            }
        }
        rs_files.sort();
        files.extend(rs_files);
        files.retain(|p| p.is_file());
        if files.is_empty() {
            return Err(format!("no Rust shim sources under {}", source.display()));
        }
        let mut bytes = Vec::new();
        for path in files {
            bytes.extend_from_slice(
                &fs::read(&path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?,
            );
        }
        bytes
    } else {
        Vec::new()
    };
    let header_bytes: Vec<u8> = Vec::new();

    // Frontend-driven WASM builds (docs/wasm-every-language-plan.md): the
    // frontend version and library identity join the cache key so a toolchain
    // or library change produces a new object. Lane version is included for
    // both static wasm-aot and frontend builds.
    let frontend_version = if is_wasm_frontend {
        frontend_version_string(def)?
    } else {
        String::new()
    };
    let frontend_cmd = def.frontend.clone().unwrap_or_default();
    let libs_key = shim
        .entries
        .iter()
        .map(|e| {
            format!(
                "{}@{}\0{}",
                e.library,
                e.language,
                e.command.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let lane_version = if is_wasm_aot || is_wasm_frontend {
        press::wasm_lower::LOWERING_VERSION.to_string()
    } else {
        String::new()
    };
    let caps_key = def.capabilities.join(",");
    let frontend_imports_key = def.frontend_imports.join(",");
    // Library bytes join the cache key for the WASM lanes so an installed
    // package edit produces a new object (plan stage 1/4).
    let library_bytes = if is_wasm_aot || is_wasm_frontend {
        tree_hash_bytes(&store.language_dir(&def.key))
    } else {
        Vec::new()
    };
    let wasm_output: &[u8] = frontend_wasm
        .as_deref()
        .unwrap_or(source_bytes.as_slice());
    let target = cargo_target_triple();
    let target_key = target.as_deref().unwrap_or("");

    let digest = sha256_of_parts(&[
        getter.as_bytes(),
        shim.runtime_version.as_bytes(),
        members.as_bytes(),
        &source_bytes,
        &header_bytes,
        cxx.as_bytes(),
        frontend_cmd.as_bytes(),
        frontend_version.as_bytes(),
        frontend_imports_key.as_bytes(),
        libs_key.as_bytes(),
        &library_bytes,
        wasm_output,
        lane_version.as_bytes(),
        caps_key.as_bytes(),
        &[dump_ir as u8],
        def.shim_lang.as_deref().unwrap_or("").as_bytes(),
        target_key.as_bytes(),
    ])?;
    let short: String = digest.chars().take(16).collect();
    let object = out_dir.join(format!("{}.{}.o", getter, short));
    if object.is_file() {
        if shim_object_intact(&object) {
            progress.log(format!("shim {} up to date ({})", getter, object.display()));
            return Ok(vec![object]);
        }
        // A bit-flipped, truncated or unrecorded object must never be linked.
        progress.log(format!(
            "shim {} cache entry is corrupt; recompiling",
            getter
        ));
        let _ = fs::remove_file(&object);
        let _ = fs::remove_file(shim_digest_path(&object));
    }

    // Concurrent projects may need the same shim. Compile into a unique file
    // and publish it atomically so one build can never observe a half-written
    // object from another build.
    let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = out_dir.join(format!(".{}.{}.{}.o", getter, std::process::id(), counter));

    if is_rust {
        // Cargo-build the shim crate into a private target dir (its staticlib
        // lands under target/release/), then publish that archive as the
        // shim object. One invocation per shim; the content digest above
        // keeps the cache honest, so cargo's own fingerprint is belt-and-
        // braces (plan §19.2 L2: no shared target dir between shims).
        let source = source
            .as_ref()
            .ok_or_else(|| format!("shim {} missing source dir", getter))?;
        let target_dir = out_dir.join(format!(".cargo-{}-{}", getter, std::process::id()));
        let mut cmd = Command::new("cargo");
        cmd.arg("build")
            .arg("--release")
            .arg("--manifest-path")
            .arg(source.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target_dir)
            // The baked store root, as an env the crate reads via
            // `option_env!` at *its* compile time: cargo forwards
            // `CARGO_CFG_*`... no — env vars are inherited, so set it
            // explicitly and let the crate use `env!` fallback.
            .env("PRESS_RHO_HOME_DEFAULT", baked_root.display().to_string());
        if let Some(triple) = &target {
            cmd.arg("--target").arg(triple);
        }
        let status = progress
            .run(&mut cmd)
            .map_err(|e| format!("cargo invocation failed for {}: {}", getter, e))?;
        if !status.success() {
            let _ = fs::remove_dir_all(&target_dir);
            return Err(format!("shim {} failed to compile", getter));
        }
        // The crate names its staticlib after the getter
        // (`libpress_shim_<lang>.a`, or `.lib` on MSVC); find the release
        // archive for the selected target.
        let release_dir = cargo_release_dir(&target_dir, target.as_deref());
        let archive = fs::read_dir(&release_dir)
            .ok()
            .and_then(|entries| {
                entries.flatten().map(|e| e.path()).find(|p| {
                    matches!(p.extension().and_then(|e| e.to_str()), Some("a") | Some("lib"))
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.contains(getter))
                })
            })
            .ok_or_else(|| {
                format!(
                    "cargo built no {} archive in {}",
                    getter,
                    release_dir.display()
                )
            })?;
        fs::copy(&archive, &temporary)
            .map_err(|e| format!("cannot stage built shim {}: {}", getter, e))?;
        let _ = fs::remove_dir_all(&target_dir);
    } else if is_wasm_aot || is_wasm_frontend {
        // Production WASM->LLVM lane (§4, §18.2 stages 2-4): validate,
        // lower and emit the guest module in-process. Stage names feed
        // `rho build --timings=json` (§21.4). `wasm-frontend` runs a
        // build-time frontend to produce the .wasm first (plan
        // docs/wasm-every-language-plan.md).
        let wasm_bytes = frontend_wasm.unwrap_or_else(|| source_bytes.clone());
        let label = if is_wasm_frontend {
            "wasm-frontend"
        } else {
            "wasm-aot"
        };
        progress.step(format!("Validate {label} guest"), || {
            press::wasm_lower::validate_lane(&wasm_bytes).map_err(|e| e.to_string())
        })?;
        let mut opts = press::wasm_lower::LowerOptions::default();
        opts.language = def.key.clone();
        opts.getter = getter.to_string();
        opts.symbol_prefix = format!("press_{}", def.key.replace('-', "_"));
        opts.capabilities = def.capabilities.clone();
        // Bake the language sandbox as the WASI preopen directory so the
        // binary finds installed data without environment variables.
        let sandbox = store.language_dir(&def.key);
        opts.preopen_dir = Some(
            fs::canonicalize(&sandbox)
                .unwrap_or(sandbox)
                .display()
                .to_string(),
        );
        for binding in &def.frontend_imports {
            let (imp, symbol) = binding.split_once('=').ok_or_else(|| {
                format!(
                    "language '{}' frontend_imports entry `{}` must be `module.name=symbol`",
                    def.key, binding
                )
            })?;
            let (module, name) = imp.split_once('.').ok_or_else(|| {
                format!(
                    "language '{}' frontend_imports entry `{}` must be `module.name=symbol`",
                    def.key, binding
                )
            })?;
            opts.bind_host_import(module.trim(), name.trim(), symbol.trim());
        }
        opts.dump_ir = dump_ir;
        opts.per_thread = def.thread_class() == "free";
        progress.step(format!("Lower {label} guest"), || {
            press::wasm_lower::lower_to_object(&wasm_bytes, &opts, &temporary)
                .map_err(|e| e.to_string())
        })?;
    } else {
        return Err(format!(
            "shim {getter}: unsupported shim_lang {:?}; registry shims must be \"rust\", \"wasm-aot\", or \"wasm-frontend\" (plan §18.4 / docs/wasm-every-language-plan.md)",
            def.shim_lang
        ));
    }

    // No `objcopy --localize-hidden` (§18.4): shim sources build with
    // `-fvisibility=hidden` (registry `shim_cxxflags`) and only the
    // `press_shim_<lang>` getter carries default visibility, so the weak
    // reference in the IR still resolves and every other symbol stays local
    // to the shim object. The Rust shims (§18.4) get the same guarantee from
    // Rust visibility instead.
    // Record the digest before publishing the object, so a published object
    // always has its sidecar.
    let built = fs::read(&temporary).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("cannot read built shim {}: {}", getter, e)
    })?;
    let recorded = sha256_of_parts(&[built.as_slice()])?;
    let digest_temporary = out_dir.join(format!(
        ".{}.{}.{}.sha256",
        getter,
        std::process::id(),
        counter
    ));
    fs::write(&digest_temporary, format!("{recorded}\n")).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("cannot record digest for shim {}: {}", getter, e)
    })?;
    fs::rename(&digest_temporary, shim_digest_path(&object)).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_file(&digest_temporary);
        format!("failed to publish digest for shim {}: {}", getter, e)
    })?;
    fs::rename(&temporary, &object).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("failed to publish shim {}: {}", getter, e)
    })?;
    if dump_ir {
        // lower_to_object wrote the IR beside the hidden temporary; publish it
        // beside the final cached object as `<getter>.<hash>.ll`.
        let src_ll = temporary.with_extension("ll");
        let dst_ll = object.with_extension("ll");
        if src_ll.is_file() {
            let _ = fs::rename(&src_ll, &dst_ll);
        }
    }
    progress.log(format!("built shim {} -> {}", getter, object.display()));
    Ok(vec![object])
}
