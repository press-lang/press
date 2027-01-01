use super::*;

/// Prepare a plugin-mode build (`rho.list` has `"plugins": true`).
///
/// A project may ship its own `plugin.json` (tag, version, functions,
/// executable). Without one, `rho build` derives a manifest from the binary
/// name (or project directory) and every top-level Press function except
/// `main`, writes `plugin.json`, and builds to `bin/<binary>` so the project
/// directory can be installed from the plugin manager.
/// Make a tag-shaped name from a file or directory name: ASCII letters,
/// digits and `_`, starting with a letter, at most 64 characters. If the
/// result is still reserved or collides with a language, the caller tries
/// other candidates.
fn sanitize_plugin_tag(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_start_matches(|c: char| !c.is_ascii_alphabetic());
    if trimmed.is_empty() {
        format!("plugin_{}", out.trim_matches('_'))
    } else {
        trimmed.to_string()
    }
}

fn with_plugin_extension(path: &str) -> String {
    if path.ends_with(press::plugins::PLUGIN_EXTENSION) {
        path.to_string()
    } else {
        format!("{path}{}", press::plugins::PLUGIN_EXTENSION)
    }
}

fn prepare_plugin_build(
    progress: &rho_ui::Progress,
    root: &Path,
    binary: &str,
    analysis: &press::codegen::Analysis,
) -> Result<(press::plugins::PluginManifest, press::codegen::PluginServer), String> {
    let manifest_path = root.join(press::plugins::MANIFEST_FILE);
    let source_names: Vec<&str> = analysis
        .fn_defs
        .iter()
        .map(|(name, _, _)| name.as_str())
        .collect();
    let manifest = if manifest_path.is_file() {
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("failed to read {}: {}", manifest_path.display(), e))?;
        let mut manifest = press::plugins::PluginManifest::parse(&text, &manifest_path)?;
        for function in manifest.function_names() {
            if !source_names.contains(&function) {
                return Err(format!(
                    "plugin {}: function `{function}` is declared in {} but not defined in the press source",
                    manifest.tag,
                    manifest_path.display()
                ));
            }
        }
        let executable = with_plugin_extension(&manifest.executable);
        if executable != manifest.executable {
            manifest.executable = executable;
            manifest.validate()?;
            let updated = manifest.to_json();
            std::fs::write(&manifest_path, format!("{updated}\n")).map_err(|e| {
                format!("failed to write {}: {}", manifest_path.display(), e)
            })?;
        }
        manifest
    } else {
        let raw_names = [Some(binary), root.file_name().and_then(|n| n.to_str())];
        let mut tag = None;
        for raw in raw_names.into_iter().flatten() {
            for candidate in [raw.to_string(), sanitize_plugin_tag(raw)] {
                if press::plugins::validate_tag(&candidate).is_ok() {
                    tag = Some(candidate);
                    break;
                }
            }
            if tag.is_some() {
                break;
            }
        }
        let tag = tag.ok_or_else(|| {
            "plugin build needs a valid plugin tag: set `binary` in rho.list or add plugin.json"
                .to_string()
        })?;
        let mut functions: Vec<press::plugins::PluginFunction> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for name in source_names {
            if name == "main" || seen.iter().any(|n| n == name) {
                continue;
            }
            press::plugins::validate_function_name(name)
                .map_err(|e| format!("plugin {tag}: {e}"))?;
            seen.push(name.to_string());
            functions.push(press::plugins::PluginFunction {
                name: name.to_string(),
                timeout: press::plugins::TIMEOUT_DEFAULT.to_string(),
            });
        }
        if functions.is_empty() {
            return Err(format!(
                "plugin {tag} has no exported functions: define at least one top-level `def` other than main"
            ));
        }
        let manifest = press::plugins::PluginManifest {
            manifest_version: press::plugins::MANIFEST_VERSION,
            protocol: press::plugins::PROTOCOL_VERSION as u64,
            tag,
            version: "0.1.0".to_string(),
            executable: with_plugin_extension(&format!("bin/{binary}")),
            functions,
            build_command: Some("rho build".to_string()),
        };
        manifest.validate()?;
        let text = serde_json::to_string_pretty(&manifest)
            .map_err(|e| format!("failed to serialize {}: {}", manifest_path.display(), e))?;
        std::fs::write(&manifest_path, format!("{text}\n"))
            .map_err(|e| format!("failed to write {}: {}", manifest_path.display(), e))?;
        progress.log(format!(
            "generated {} for plugin {} {}",
            manifest_path.display(),
            manifest.tag,
            manifest.version
        ));
        manifest
    };
    let server = press::codegen::PluginServer {
        tag: manifest.tag.clone(),
        version: manifest.version.clone(),
        functions: manifest
            .function_names()
            .into_iter()
            .map(str::to_string)
            .collect(),
    };
    progress.log(format!(
        "building plugin {} {} -> {}",
        server.tag, server.version, manifest.executable
    ));
    Ok((manifest, server))
}

/// Pull the line number out of a `parse error at line N: ...` message so a
/// build diagnostic can place the error on that line. Returns the line and
/// the message to show (the location is carried by the diagnostic itself).
fn split_parse_error_line(message: &str) -> (Option<u32>, String) {
    let Some(rest) = message.strip_prefix("parse error at line ") else {
        return (None, message.to_string());
    };
    let Some((digits, tail)) = rest.split_once(':') else {
        return (None, message.to_string());
    };
    match digits.trim().parse::<u32>() {
        Ok(line) => (Some(line), format!("parse error:{tail}")),
        Err(_) => (None, message.to_string()),
    }
}

/// Sidecar that holds the SHA-256 of a cached shim object.
pub(crate) fn shim_digest_path(object: &Path) -> PathBuf {
    let mut name = object.as_os_str().to_owned();
    name.push(".sha256");
    PathBuf::from(name)
}

/// True only when the object still matches the digest recorded when it was built.
pub(crate) fn shim_object_intact(object: &Path) -> bool {
    let Ok(recorded) = fs::read_to_string(shim_digest_path(object)) else {
        return false;
    };
    let Ok(bytes) = fs::read(object) else {
        return false;
    };
    sha256_of_parts(&[bytes.as_slice()]).is_ok_and(|actual| actual == recorded.trim())
}

/// Deterministic partition (plan §19.3.1): `names` must be sorted; chunk
/// round-robin into `units` buckets so the split does not depend on `--jobs`.
pub(crate) fn partition_units(names: &[String], units: usize) -> Vec<Vec<String>> {
    let units = units.max(1);
    let mut out: Vec<Vec<String>> = vec![Vec::new(); units];
    for (i, name) in names.iter().enumerate() {
        out[i % units].push(name.clone());
    }
    // Keep empty trailing units out: with fewer functions than units there
    // is nothing extra to lower, and unit 0 must still exist.
    out.retain(|u| !u.is_empty());
    if out.is_empty() {
        out.push(Vec::new());
    }
    out
}

pub(crate) fn build_with_llvm(
    progress: &rho_ui::Progress,
    root: &Path,
    entry: Option<&Path>,
    binary: &str,
    shims: &[ShimBuild],
    plugins: &[press::plugins::PluginBinding],
    jobs: usize,
    codegen_units: usize,
    arc: bool,
    debug: bool,
    plugin_binary: bool,
    keep_intermediates: bool,
    release: bool,
) -> Result<PathBuf, String> {
    // Use the entry point the caller named, or find a single one:
    // pressSRC/main.pressl, otherwise main.pressl.
    let named = entry.map(Path::to_path_buf);
    let candidates = [root.join("pressSRC/main.pressl"), root.join("main.pressl")];
    let entry = match &named {
        Some(path) => path.clone(),
        None => candidates
            .iter()
            .find(|p| p.exists())
            .cloned()
            .ok_or_else(|| {
                "no entry point found (expected pressSRC/main.pressl or main.pressl)".to_string()
            })?,
    };

    let source = std::fs::read_to_string(&entry)
        .map_err(|e| format!("failed to read {}: {}", entry.display(), e))?;

    let ll = root.join("press.ll");
    let o = root.join("press.o");
    let mut out = root.join(binary);

    // §20.4/§20.5: a --debug ARC build compiles press_rt with poisoning and
    // the exit-time leak report. The feature set joins the cache key, so the
    // archives never mix.
    let mut rt_features: Vec<&str> = Vec::new();
    if debug {
        rt_features.push("press-arc-debug");
        rt_features.push("press-arc-leak");
    }

    // Codegen (plan §19.3, option A): the whole-program analysis is computed
    // once; functions are partitioned deterministically (sorted by name)
    // into `codegen_units` units; each unit lowers and emits on its own
    // thread with its own inkwell `Context`. Unit 0 owns the runtime
    // surface and `main`; other units declare cross-unit symbols. Objects
    // are linked in unit order. `--codegen-units 1` (the default) is the
    // serial path and produces `press.o` exactly as before.
    let analysis = press::codegen::Analysis::analyze(&source).map_err(|e| {
        let (line, message) = split_parse_error_line(&e);
        progress.diagnostic(crate::rho_ui::Diagnostic {
            stage: Some("codegen".into()),
            message: message.clone(),
            file: Some(entry.display().to_string()),
            line,
        });
        format!("codegen error: {}", e)
    })?;
    let plugin_server = if plugin_binary {
        let (manifest, server) = prepare_plugin_build(progress, root, binary, &analysis)?;
        out = root.join(&manifest.executable);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
        }
        Some((manifest, server))
    } else {
        None
    };
    let mut names: Vec<String> = analysis.fn_defs.iter().map(|(n, _, _)| n.clone()).collect();
    names.sort();
    names.dedup();
    let units = partition_units(&names, codegen_units.max(1));
    let plugin_targets: Vec<press::codegen::PluginTarget> = plugins
        .iter()
        .map(|binding| press::codegen::PluginTarget {
            tag: binding.tag.clone(),
            functions: binding
                .functions
                .iter()
                .map(|(name, _)| name.clone())
                .collect(),
        })
        .collect();
    let unit_objects: Vec<PathBuf> =
        progress.step("Generate LLVM IR", || -> Result<Vec<PathBuf>, String> {
            // Threads: min(jobs, unit count). Rayon's pool is global; bound the
            // fan-out here so `--jobs 1` really is serial (plan §19.5 RSS gate).
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(jobs.max(1))
                .build()
                .map_err(|e| format!("cannot build thread pool: {}", e))?;
            let results: Vec<Result<PathBuf, String>> = pool.install(|| {
                units
                    .par_iter()
                    .enumerate()
                    .map(|(index, unit_names)| -> Result<PathBuf, String> {
                        let owns = index == 0;
                        let ctx = inkwell::context::Context::create();
                        let mut cg = press::codegen::Codegen::with_runtime(&ctx, owns);
                        if !plugin_targets.is_empty() {
                            cg.set_plugins(plugin_targets.clone());
                        }
                        if let Some((_, server)) = &plugin_server {
                            cg.set_plugin_server(server.clone());
                        }
                        cg.set_arc(arc);
                        cg.apply_analysis(analysis.clone());
                        cg.declare_all_functions()?;
                        if owns {
                            cg.ensure_main();
                            for t in analysis.spawn_targets.clone() {
                                cg.prepare_thread_thunk(&t)?;
                            }
                            if analysis.uses_free {
                                cg.prepare_free_helper();
                            }
                        }
                        cg.compile_unit_bodies(unit_names)?;
                        if owns {
                            cg.compile_main_body()?;
                            cg.localize_defined_symbols();
                        }
                        let obj = if units.len() == 1 {
                            o.clone()
                        } else {
                            root.join(format!("press_unit_{}.o", index))
                        };
                        press::emit::write_object(cg.module(), &obj)
                            .map_err(|e| format!("unit {} object emission failed: {}", index, e))?;
                        if index == 0 {
                            // `press.ll` stays as the human-readable artifact of
                            // unit 0 (the runtime + main unit).
                            let _ = cg.module().print_to_file(&ll);
                        }
                        Ok(obj)
                    })
                    .collect()
            });
            let mut objects = Vec::new();
            for r in results {
                objects.push(r?);
            }
            Ok(objects)
        })?;

    // Shims are independent translation units, so compile them in parallel.
    // `collect` keeps input order, so link order stays deterministic.
    let built: Vec<PathBuf> = shims
        .par_iter()
        .map(|shim| {
            progress.step(format!("Build shim {}", shim.getter), || {
                build_shim(progress, root, shim)
            })
        })
        .collect::<Result<Vec<Vec<PathBuf>>, String>>()?
        .into_iter()
        .flatten()
        .collect();
    let mut objects: Vec<PathBuf> = unit_objects.clone();
    objects.extend(built);
    // One shared runtime object per language for wasm-frontend, plus the
    // generic shared object for static wasm-aot modules.
    let mut runtime_objects: std::collections::BTreeSet<Option<String>> =
        std::collections::BTreeSet::new();
    for shim in shims {
        if shim.def.shim_lang.as_deref() == Some("wasm-aot") {
            runtime_objects.insert(None);
        } else if shim.def.is_wasm_frontend() {
            runtime_objects.insert(Some(shim.def.key.clone()));
        }
    }
    for language in runtime_objects {
        let label = language.clone().unwrap_or_else(|| "shared".to_string());
        let rt = progress.step(format!("Build shared wasm runtime ({label})"), || {
            build_wasm_runtime(progress, language.as_deref())
        })?;
        objects.push(rt);
    }
    let mut ldflags = Vec::new();
    for shim in shims {
        let def = &shim.def;
        let getter = &shim.getter;
        let is_wasm = def.shim_lang.as_deref() == Some("wasm-aot") || def.is_wasm_frontend();
        if !is_wasm {
            if let Some(flags) = &def.shim_ldflags {
                let flags = expand_env_vars(flags)?;
                ldflags.extend(flags.split_whitespace().map(str::to_string));
            }
            // A Rust shim is a cargo archive: the linker only pulls members that
            // resolve an undefined symbol, and the weak getter reference is
            // satisfied by the archive's index copy before the real members are
            // considered. `-u <getter>` forces the getter's member in, which
            // drags in the whole shim (plan §18.4, spike D). wasm-aot objects
            // are plain `.o`s and need no such forcing.
            if def.shim_lang.as_deref() == Some("rust") {
                ldflags.push("-u".to_string());
                ldflags.push(getter.clone());
            }
        }
    }

    // press_rt carries the ARC slow paths (§20.2: press_arc_alloc,
    // retain/release LOCAL+ATOMIC. The host bridge is removed: wasm-frontend
    // builds link only the shared WASM runtime object, never press_rt for a
    // language process.
    // Plugin host runtime: one object for the runtime and one generated from
    // the pinned installs, so the produced binary carries the exact plugin
    // versions the project agreed to. A plugin-mode build also needs
    // press_rt for `press_plugin_serve`.
    if !plugins.is_empty() {
        let objects_new = progress.step(
            format!("Build plugin host ({} plugin(s))", plugins.len()),
            || build_plugin_host(progress, root, plugins, &rt_features),
        )?;
        objects.extend(objects_new);
    } else if arc || analysis.uses_tidy || plugin_server.is_some() {
        let _ = plugin_server.as_ref();
        let objects_new = progress.step("Build press_rt (ARC runtime)", || {
            build_plugin_host(progress, root, plugins, &rt_features)
        })?;
        objects.extend(objects_new);
    }

    // Link the executable with `ld.lld` directly (§18.2 stage 5, spike
    // A): no C driver is invoked, ever (§18 exit). Hosts without ld.lld
    // or a locatable CRT set fail here naming the missing tool.
    let Some(ld_path) = press::linker::find_ld_lld() else {
        progress.diagnostic(crate::rho_ui::Diagnostic {
            stage: Some("link".into()),
            message: "ld.lld not found: install LLVM 21's lld or set LLVM_SYS_211_PREFIX (press links without a C driver, §18)".into(),
            file: Some(entry.display().to_string()),
            line: None,
        });
        return Err(
            "ld.lld not found (install LLVM 21 lld or set LLVM_SYS_211_PREFIX)".to_string(),
        );
    };
    progress
        .step("Link executable (ld.lld)", || {
            press::linker::link(&ld_path, &objects, &out, &ldflags)
        })
        .map_err(|e| {
            progress.diagnostic(crate::rho_ui::Diagnostic {
                stage: Some("link".into()),
                message: format!("assembly -> executable failed ({e})"),
                file: Some(entry.display().to_string()),
                line: None,
            });
            format!("assembly -> executable failed ({e})")
        })?;

    if release {
        progress.step("Strip executable", || strip_executable(&out))?;
        progress.log(format!("stripped debug info and symbols from {}", out.display()));
    }

    if let Some((manifest, _)) = &plugin_server {
        press::plugins::embed_manifest(&out, manifest)?;
        progress.log(format!(
            "embedded manifest in {} ({} {})",
            out.display(),
            manifest.tag,
            manifest.version
        ));
    }

    if let Some(host) =
        progress.step("Embed press-window host", || embed_window_host(&out, root))?
    {
        progress.log(format!(
            "embedded {} in {}",
            host.display(),
            out.display()
        ));
    }

    // Clear intermediate artifacts (.o, .ll) that are only needed for linking,
    // unless the caller asked to keep them (for example to inspect the IR).
    if !keep_intermediates {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if name.ends_with(".o") || name.ends_with(".ll") {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Remove debug info and symbols from a linked executable. Tries LLVM's strip
/// first, then the system `strip`.
fn strip_executable(out: &Path) -> Result<(), String> {
    let mut last_error = String::new();
    for tool in ["llvm-strip-21", "llvm-strip", "strip"] {
        match Command::new(tool).arg(out).output() {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                last_error = format!(
                    "{} failed: {}",
                    tool,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Err(e) => last_error = format!("{tool}: {e}"),
        }
    }
    Err(format!(
        "--release needs a strip tool (llvm-strip or strip): {last_error}"
    ))
}

/// Footer marker appended after the embedded `press-window` host. `press-rt`
/// reads the last 16 bytes of its own executable to find it.
const WINDOW_HOST_MAGIC: &[u8; 8] = b"PRESSWIN";

/// Find the built `press-window` host binary: `PRESS_WINDOW_BIN`, a sibling
/// of the `rho` executable (cargo target dir), or `target/release` in the
/// press checkout.
fn find_window_host(root: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "press-window.exe"
    } else {
        "press-window"
    };
    if let Some(v) = std::env::var_os("PRESS_WINDOW_BIN") {
        let path = PathBuf::from(v);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(name));
            candidates.push(dir.join("debug").join(name));
        }
    }
    if let Some(crate_dir) = locate_shim_dir(root, "src/press-rt") {
        if let Some(press_root) = crate_dir.parent().and_then(|p| p.parent()) {
            candidates.push(press_root.join("target/release").join(name));
            candidates.push(press_root.join("target/debug").join(name));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Append the `press-window` host binary to the produced executable, followed
/// by the footer (`PRESSWIN` + host size as `u64` LE). `press-rt` then extracts
/// the host to a temp file at run time and starts it, so running `./press`
/// opens the window with no separate binary and no environment variable.
fn embed_window_host(out: &Path, root: &Path) -> Result<Option<PathBuf>, String> {
    let Some(host) = find_window_host(root) else {
        return Ok(None);
    };
    let bytes = fs::read(&host)
        .map_err(|e| format!("cannot read {}: {}", host.display(), e))?;
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(out)
        .map_err(|e| {
            format!(
                "cannot open {} to embed press-window: {}",
                out.display(),
                e
            )
        })?;
    file.write_all(&bytes)
        .and_then(|_| file.write_all(WINDOW_HOST_MAGIC))
        .and_then(|_| file.write_all(&(bytes.len() as u64).to_le_bytes()))
        .map_err(|e| {
            format!(
                "cannot embed press-window in {}: {}",
                out.display(),
                e
            )
        })?;
    Ok(Some(host))
}
