use super::*;

mod env;
mod link;
mod plugin_host;
mod shim;
mod shim_detect;
pub(crate) use env::*;
pub(crate) use link::*;
pub(crate) use plugin_host::*;
pub(crate) use shim::*;
pub(crate) use shim_detect::*;

pub(super) fn wants_json(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--json")
        || std::env::var("RHO_JSON").is_ok_and(|value| {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        })
}

/// True when `--timings` was passed or `RHO_TIMINGS` is set to a true value.
/// Accepts `--timings` and `--timings=json`; any other `--timings=*` value
/// is rejected at parse time so scripts fail loudly instead of silently
/// losing the timing stream (§21.4).
pub(super) fn wants_timings(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--timings" || arg == "--timings=json")
        || std::env::var("RHO_TIMINGS").is_ok_and(|value| {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        })
}

pub(super) fn build_error_json(project: Option<&Path>, stage: Option<&str>, message: &str) -> String {
    serde_json::json!({
        "ok": false,
        "command": "build",
        "project": project.map(|path| path.display().to_string()),
        "stage": stage,
        "error": message,
    })
    .to_string()
}

/// Report a build failure as one JSON object on stderr, so a caller never
/// waits for a prompt, a key press or a screen to be dismissed.
pub(super) fn fail_build(project: Option<&Path>, stage: Option<&str>, message: &str) -> ! {
    eprintln!("{}", build_error_json(project, stage, message));
    std::process::exit(1);
}

/// Resolve the optional build argument to a project root and, when the user
/// named a main.pressl file, the exact entry point to compile.
pub(super) fn resolve_project(arg: Option<&str>) -> Result<(PathBuf, Option<PathBuf>), String> {
    let Some(arg) = arg else {
        return Ok((project_root(), None));
    };
    let path = PathBuf::from(arg);
    let metadata =
        fs::metadata(&path).map_err(|e| format!("cannot read '{}': {}", path.display(), e))?;
    if metadata.is_dir() {
        let mut root = fs::canonicalize(&path).unwrap_or(path);
        // Accept the source directory itself as a project path.
        if root.file_name().and_then(|name| name.to_str()) == Some("pressSRC") {
            if let Some(parent) = root.parent() {
                root = parent.to_path_buf();
            }
        }
        return Ok((root, None));
    }
    if !metadata.is_file() {
        return Err(format!("'{}' is not a file or directory", path.display()));
    }
    if path.extension().and_then(|ext| ext.to_str()) != Some("pressl") {
        return Err(format!("'{}' is not a .pressl file", path.display()));
    }
    let entry = fs::canonicalize(&path).unwrap_or(path);
    let mut root = entry
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    // `pressSRC/main.pressl` belongs to the directory above `pressSRC`.
    if root.file_name().and_then(|name| name.to_str()) == Some("pressSRC") {
        if let Some(parent) = root.parent() {
            root = parent.to_path_buf();
        }
    }
    Ok((root, Some(entry)))
}

pub(super) fn cmd_build(args: &[String]) {
    let json = wants_json(args);
    let timings = wants_timings(args);
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("Usage: rho build [<path to main.pressl or project directory>] [--json] [--release] [--refresh] [--jobs N] [--codegen-units N] [--timings=json] [--dump-ir] [--keep-intermediates]");
        println!("  --release: strip debug info and symbols from the linked executable");
        println!("  --refresh: ignore cached build output and rebuild from source");
        println!("  --keep-intermediates: keep press.ll and .o files after the link (removed by default)");
        println!("  --jobs N: parallel stages (env installs, shim compiles); function codegen stays serial until §3.2 gate");
        println!("  --codegen-units N: deterministic codegen partition count (§19.3); default 1 preserves serial output");
        println!("  ARC is mandatory: reference counting cannot be disabled (there are no ARC flags)");
        println!("  --debug: with ARC, poison freed blocks (§20.5) and print a leak report at exit (§20.4); diagnostic only, exit code unchanged");
        println!("  --timings=json: write one JSON timing line per build stage to stderr (§21.4)");
        println!("  --dump-ir: write the lowered WASM LLVM IR next to each cached object (.ll)");
        return;
    }
    let mut path_arg: Option<&str> = None;
    let mut jobs: Option<usize> = None;
    let mut codegen_units: Option<usize> = None;
    let arc = true;
    let mut debug = false;
    let mut dump_ir = false;
    let mut keep_intermediates = false;
    let mut release = false;
    let mut refresh = false;
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--json" || arg == "--timings" || arg == "--timings=json" {
            continue;
        }
        if arg == "--dump-ir" || arg == "--dump-wasm-ir" {
            dump_ir = true;
            continue;
        }
        if arg == "--keep-intermediates" {
            keep_intermediates = true;
            continue;
        }
        if arg == "--release" {
            release = true;
            continue;
        }
        if arg == "--refresh" {
            refresh = true;
            continue;
        }
        if arg.starts_with("--timings") {
            fail_build(None, None, "--timings requires `--timings=json`");
        }
        if arg == "--jobs" {
            let value = iter.next().map(String::as_str).unwrap_or("");
            match value.parse::<usize>() {
                Ok(n) if n >= 1 => jobs = Some(n),
                _ => fail_build(None, None, "--jobs requires a positive integer"),
            }
            continue;
        }
        if arg.starts_with("--jobs=") {
            match arg["--jobs=".len()..].parse::<usize>() {
                Ok(n) if n >= 1 => jobs = Some(n),
                _ => fail_build(None, None, "--jobs requires a positive integer"),
            }
            continue;
        }
        if arg == "--codegen-units" {
            let value = iter.next().map(String::as_str).unwrap_or("");
            match value.parse::<usize>() {
                Ok(n) if n >= 1 => codegen_units = Some(n),
                _ => fail_build(None, None, "--codegen-units requires a positive integer"),
            }
            continue;
        }
        if arg == "--debug" {
            debug = true;
            continue;
        }
        if arg.starts_with("--codegen-units=") {
            match arg["--codegen-units=".len()..].parse::<usize>() {
                Ok(n) if n >= 1 => codegen_units = Some(n),
                _ => fail_build(None, None, "--codegen-units requires a positive integer"),
            }
            continue;
        }
        if arg.starts_with('-') {
            fail_build(None, None, &format!("unknown build option '{}'", arg));
        }
        if path_arg.is_some() {
            fail_build(None, None, "rho build takes at most one path");
        }
        path_arg = Some(arg);
    }
    let jobs = jobs.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    });
    let codegen_units = codegen_units.unwrap_or(1);
    let (root, entry) = match resolve_project(path_arg) {
        Ok(resolved) => resolved,
        Err(e) => fail_build(None, None, &e),
    };
    if dump_ir {
        std::env::set_var("PRESS_WASM_DUMP_IR", "1");
    }
    // A project may ship its own registry overrides (`ecosystems/*.toml`);
    // resolve languages against them for this build.
    let local_registry = root.join("ecosystems");
    if local_registry.is_dir() && std::env::var_os("PRESS_RHO_REGISTRY").is_none() {
        std::env::set_var("PRESS_RHO_REGISTRY", &local_registry);
    }
    if let Err(e) = ensure_toolchains(&root) {
        fail_build(Some(&root), None, &e);
    }
    let (mut progress, updates) = rho_ui::Progress::new();
    progress.set_timings(timings);
    let monitor = progress.clone();
    let build_root = root.clone();
    progress.log(format!("build parallelism: jobs={} codegen-units={} (per-unit codegen in parallel; env/shim stages parallel)", jobs, codegen_units));
    if timings {
        eprintln!(
            "{{\"ok\":true,\"command\":\"build\",\"stage\":\"config\",\"jobs\":{},\"codegen_units\":{}}}",
            jobs, codegen_units
        );
    }
    std::thread::spawn(move || {
        let result = run_build(
            &progress,
            &build_root,
            entry.as_deref(),
            jobs,
            codegen_units,
            arc,
            debug,
            keep_intermediates,
            release,
            refresh,
        );
        progress.finish(result);
    });
    let outcome = if json {
        Some(rho_ui::collect_build(updates))
    } else {
        rho_ui::watch_build(updates, std::io::stdout().is_terminal(), &root)
    };
    // After the build finishes, present any collected diagnostics (§8): an
    // interactive terminal gets the pager view (`n`/`p`/`Enter`/`q`), a
    // non-terminal or cancelled run gets plain text, one line each.
    let queue = monitor.diagnostics();
    let interactive = !json && std::io::stdout().is_terminal();
    let has_diagnostics = !queue.is_empty();
    match outcome {
        Some(Ok(out)) => {
            if has_diagnostics {
                if interactive {
                    let _ = rho_ui::run_diagnostics_pager(queue);
                } else {
                    rho_ui::print_diagnostics(&queue);
                }
            }
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "command": "build",
                        "project": root.display().to_string(),
                        "output": out.display().to_string(),
                    })
                );
            } else {
                println!("Build successful: {}", out.display());
            }
        }
        Some(Err(e)) => {
            // Prefer the named lane stage carried by the error (`validate`,
            // `lower`, `frontend`, `runtime`) over the pipeline step label
            // so failure JSON always names the failing stage (plan gates).
            let prefix_stage = e
                .split_once(": ")
                .map(|(p, _)| p)
                .filter(|p| matches!(*p, "validate" | "lower" | "frontend" | "runtime"))
                .map(str::to_string)
                .or_else(|| {
                    e.starts_with("frontend")
                        .then(|| "frontend".to_string())
                });
            let stage = prefix_stage.or_else(|| monitor.failed_stage());
            if has_diagnostics {
                if interactive {
                    let _ = rho_ui::run_diagnostics_pager(queue);
                } else {
                    rho_ui::print_diagnostics(&queue);
                }
            }
            fail_build(Some(&root), stage.as_deref(), &e)
        }
        None => {
            if has_diagnostics {
                if interactive {
                    let _ = rho_ui::run_diagnostics_pager(queue);
                } else {
                    rho_ui::print_diagnostics(&queue);
                }
            }
            eprintln!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "command": "build",
                    "project": root.display().to_string(),
                    "cancelled": true,
                    "error": "build cancelled",
                })
            );
            std::process::exit(130);
        }
    }
}

pub(super) fn run_build(
    progress: &rho_ui::Progress,
    root: &Path,
    entry: Option<&Path>,
    jobs: usize,
    codegen_units: usize,
    arc: bool,
    debug: bool,
    keep_intermediates: bool,
    release: bool,
    refresh: bool,
) -> Result<PathBuf, String> {
    // Standalone Rust guest crate project: a Cargo.toml with no Press source
    // entry point is built for wasm32-unknown-unknown and wrapped in a native
    // harness (the window demo path).
    if root.join("Cargo.toml").is_file()
        && !root.join("pressSRC/main.pressl").exists()
        && !root.join("main.pressl").exists()
        && entry.is_none()
    {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!(
            "press_guest_build_{}_{}",
            std::process::id(),
            stamp
        ));
        let exe = press::window_demo::build_demo_exe(root, &tmp)?;
        let out = root.join(if cfg!(windows) { "press.exe" } else { "press" });
        fs::copy(&exe, &out)
            .map_err(|e| format!("cannot publish {}: {e}", out.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&out)
                .map_err(|e| format!("cannot stat {}: {e}", out.display()))?
                .permissions();
            perms.set_mode(0o755);
            let _ = fs::set_permissions(&out, perms);
        }
        let _ = fs::remove_dir_all(&tmp);
        progress.log(format!("built guest demo -> {}", out.display()));
        return Ok(out);
    }
    let store = EnvironmentStore::from_env();
    fs::create_dir_all(store.root())
        .map_err(|e| format!("failed to create {}: {}", store.root().display(), e))?;

    // Invalidate stale guest caches when the sources or local ecosystems
    // change, and when `--refresh` is passed.
    let fingerprint = source_fingerprint(root);
    let stamp = source_stamp_path(root);
    let previous = fs::read_to_string(&stamp).ok();
    let stale = refresh || previous.as_deref().map(str::trim) != Some(fingerprint.as_str());
    if stale {
        let languages: Vec<String> = read_existing_rho_list(root)
            .map(|list| list.languages.keys().cloned().collect())
            .unwrap_or_default();
        refresh_generated_caches(root, &store, &languages)?;
        progress.log(if refresh {
            "refreshing caches (--refresh)".to_string()
        } else {
            "source changed; clearing stale build caches".to_string()
        });
    }
    let _ = fs::write(&stamp, format!("{fingerprint}\n"));

    let mut list = progress.step("Scan .pressl files", || {
        let entries = scan_pressl_files(&root)?;
        write_press_index(&root, &entries)?;
        write_rho_list(&root, &entries)
    })?;
    let binary = binary_name(&list)?;
    ensure_project_runtimes(progress, &store, root, &mut list)?;

    if list.languages.is_empty() {
        progress.log("No dependencies recorded. Building press sources directly with LLVM.");
    } else {
        let environments = canonical_environments(&list);
        progress.log(format!(
            "Preparing {} language ecosystem(s) in {}...",
            environments.len(),
            store.root().display()
        ));
        environments.par_iter().try_for_each(|(lang, vec)| {
            progress.step(format!("Prepare {} environment", lang), || {
                install_language_sandbox(progress, &store, &root, lang, vec)
            })
        })?;
    }

    if let Err(e) = fill_press_index_members(root, &store, &list) {
        return Err(e);
    }
    let shims = collect_shims(progress, &list)?;
    let plugins = resolve_plugins(progress, root)?;
    build_with_llvm(
        progress,
        root,
        entry,
        &binary,
        &shims,
        &plugins,
        jobs,
        codegen_units,
        arc,
        debug,
        list.plugins,
        keep_intermediates,
        release,
    )
}

