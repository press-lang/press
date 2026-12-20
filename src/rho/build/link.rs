use super::*;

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
    let out = root.join(binary);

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
        match shim.def.shim_lang.as_deref() {
            Some("wasm-aot") => {
                runtime_objects.insert(None);
            }
            Some("wasm-frontend") => {
                runtime_objects.insert(Some(shim.def.key.clone()));
            }
            _ => {}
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
        let is_wasm = matches!(def.shim_lang.as_deref(), Some("wasm-aot") | Some("wasm-frontend"));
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

    // press_rt also carries the ARC slow paths (§20.2: press_arc_alloc,
    // retain/release LOCAL+ATOMIC). Under --arc it is linked unconditionally;
    // with no plugins its generated table is empty and the host stays inert.
    let store_for_bridge = EnvironmentStore::from_env();
    let has_bridge = shims.iter().any(|s| {
        s.def.shim_lang.as_deref() == Some("wasm-frontend")
            && (!s.bridge.is_empty()
                || !press::bridge::native_files(
                    &s.def.key,
                    &store_for_bridge.language_dir(&s.def.key),
                )
                .is_empty())
    });
    if (arc || has_bridge) && plugins.is_empty() {
        let objects_new = progress.step("Build press_rt (ARC runtime)", || {
            build_plugin_host(progress, root, plugins, &rt_features)
        })?;
        objects.extend(objects_new);
    }

    // Plugin host runtime: one object for the runtime and one generated from
    // the pinned installs, so the produced binary carries the exact plugin
    // versions the project agreed to.
    if !plugins.is_empty() {
        let objects_new = progress.step(
            format!("Build plugin host ({} plugin(s))", plugins.len()),
            || build_plugin_host(progress, root, plugins, &rt_features),
        )?;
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

    Ok(out)
}
