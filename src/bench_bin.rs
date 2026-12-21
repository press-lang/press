use inkwell::context::Context;
use press::codegen::Codegen;
use std::env;
use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    // Walk up from the binary location to find the project root
    let mut dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    while !dir.join("Cargo.toml").exists() {
        dir = dir.parent().unwrap().to_path_buf();
    }
    dir
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: press_bench <source.pressl> <output_dir> [--debug]");
        std::process::exit(1);
    }
    // Production `rho build` forces ARC (see src/rho/build/mod.rs); this bench
    // tool builds ARC as well (there is deliberately no --arc flag).
    let debug = args.iter().any(|a| a == "--debug");
    let src_path = PathBuf::from(&args[1]);
    let out_dir = PathBuf::from(&args[2]);

    // Ensure absolute paths
    let src_path = if src_path.is_absolute() {
        src_path
    } else {
        repo_root().join(src_path)
    };
    let out_dir = if out_dir.is_absolute() {
        out_dir
    } else {
        repo_root().join(out_dir)
    };

    fs::create_dir_all(&out_dir).expect("cannot create output dir");

    let src = fs::read_to_string(&src_path).expect("cannot read source");
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    // ARC (plan §20, forced): real retain/release bodies + headered
    // blocks. The cache-key in run.sh's compile_fixture is the binary mtime,
    // so an ARC bench binary must be built into its own cache entry by callers.
    cg.set_arc(true);
    cg.compile_entry(&src).expect("compile_entry failed");

    let ll = out_dir.join("press.ll");
    let o = out_dir.join("press.o");
    let out = out_dir.join("press_bin");

    cg.module().print_to_file(&ll).expect("failed to write LL");
    println!("LLVM IR written to: {}", ll.display());

    // Stage 4 of the no-C pipeline (§18.2): optimise and emit in-process, so
    // the bench harness no longer needs `llc` on PATH.
    press::emit::write_object(cg.module(), &o).expect("object emission failed");
    println!("Object written to: {}", o.display());

    // With ARC forced, the generated code calls `press_arc_alloc` /
    // `press_retain_*` / `press_release_*`, which live in the `press_rt`
    // staticlib (src/press-rt/src/arc.rs, plan §20). `rho build`
    // links that archive via `build_plugin_host`; the bench must do the
    // same or its binaries fail to link (undefined references).
    let mut objects: Vec<PathBuf> = vec![o.clone()];
    let archive = build_press_rt_archive(&out_dir, debug);
    objects.push(archive);

    // Stage 5 of the no-C pipeline (§18.2): link with `ld.lld` through the
    // shared helper. No C driver fallback remains (§18 exit): hosts
    // without ld.lld fail here naming the missing tool.
    let Some(ld) = press::linker::find_ld_lld() else {
        eprintln!("ld.lld not found: install LLVM 21's lld or set LLVM_SYS_211_PREFIX (press links without a C driver, §18)");
        std::process::exit(1);
    };
    // No extra ldflags: glibc >= 2.34 folds libpthread into libc, and
    // `linker::link` passes explicit CRT paths, so neither `-pthread`
    // (gcc-driver only) nor `-lpthread` (no driver search path) is valid.
    if let Err(e) = press::linker::link(&ld, &objects, &out, &[]) {
        eprintln!("ld.lld link failed: {e}");
        std::process::exit(1);
    }
    println!("Binary written to: {}", out.display());
    println!("BIN={}", out.display());
}

/// Cargo-build the `press_rt` staticlib (the §20 ARC entry points live
/// there) into `out_dir` and return its path. Mirrors the small part of
/// `rho build`'s `build_plugin_host` the bench needs; the host's content
/// cache is a `rho` concern, and the bench rebuilds are cheap and rare.
fn build_press_rt_archive(out_dir: &PathBuf, debug: bool) -> PathBuf {
    let root = repo_root();
    let crate_toml = root.join("src/press-rt/Cargo.toml");
    // §20.4/§20.5: --debug mirrors `rho build --debug` — press_rt built with
    // poisoning + exit-time leak report. The feature set gets its own
    // target dir so a debug archive is never reused by a normal build.
    let tag = if debug { "-debug" } else { "" };
    let target_dir = out_dir.join(format!(".cargo-rt{tag}"));
    let mut cargo = std::process::Command::new("cargo");
    cargo
        .args(["build", "--release", "--manifest-path"])
        .arg(&crate_toml);
    if debug {
        cargo.args(["--features", "press-arc-debug,press-arc-leak"]);
    }
    let target = std::env::var("PRESS_TARGET")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if let Some(triple) = &target {
        cargo.arg("--target").arg(triple);
    }
    let status = cargo
        .arg("--target-dir")
        .arg(&target_dir)
        .status()
        .expect("cargo invocation failed for press_rt");
    assert!(status.success(), "press_rt failed to compile");
    let release = match &target {
        Some(triple) => target_dir.join(triple).join("release"),
        None => target_dir.join("release"),
    };
    let archive_src = release.join("libpress_rt.a");
    let archive = out_dir.join(format!("libpress_rt{tag}.a"));
    fs::copy(&archive_src, &archive).expect("failed to stage press_rt archive");
    archive
}
