#![cfg(unix)]
//! Real-runtime build gate plus fallback-frontend refusal.
//!
//! Python is used as the real-runtime proof because its embedded CPython-WASI
//! guest needs only clang at build time. The fallback WASM frontend is tested
//! directly: it must refuse a non-empty library instead of pretending to run
//! it.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Shared build cache so test builds reuse frontend output and lowered shims.
fn test_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PRESS_TEST_CACHE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("press-test-cache")
}

fn temp_project(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "press_native_backend_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let src = dir.join("pressSRC");
    std::fs::create_dir_all(&src).unwrap();
    dir
}

fn run_rho_build(dir: &Path) -> std::process::Output {
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home = dir.join(".rho");
    Command::new(rho)
        .args(["build", "--json", "--keep-intermediates"])
        .current_dir(dir)
        .env("PATH", path)
        .env("PRESS_RHO_HOME", &home)
        .env("PRESS_RHO_CACHE", test_cache_dir())
        .output()
        .unwrap()
}

#[test]
fn python_native_shim_builds_and_runs() {
    let dir = temp_project("python");
    let src = dir.join("pressSRC");
    std::fs::write(
        src.join("main.pressl"),
        "steal( lib @ python \"true\" )\nprint(inc(41)@python)@python\n",
    )
    .unwrap();
    let build = run_rho_build(&dir);
    let stdout = String::from_utf8_lossy(&build.stdout);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        stdout.contains("\"ok\":true"),
        "rho build failed:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    let ll = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(
        ll.contains("press_shim_python") || ll.contains("press_shim_"),
        "native shim getter missing from IR"
    );
    let run = Command::new(dir.join("press"))
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(run.status.success(), "binary failed: {}", combined);
    assert!(
        combined.contains("42"),
        "python shim did not return 42: {}",
        combined
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn python_native_shim_supports_spawn() {
    let dir = temp_project("python_spawn");
    let src = dir.join("pressSRC");
    std::fs::write(
        src.join("main.pressl"),
        "steal( lib @ python \"true\" )\ndef (work(n))( print(n)@python )\nupdate(t = spawn(work, 7))\njoin(t)\n",
    )
    .unwrap();
    let build = run_rho_build(&dir);
    let stdout = String::from_utf8_lossy(&build.stdout);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        stdout.contains("\"ok\":true"),
        "spawn build failed:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    let run = Command::new(dir.join("press"))
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(run.status.success(), "binary failed: {}", combined);
    assert!(combined.contains("7"), "spawned shim call missing: {}", combined);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_package_without_source_is_a_named_build_error() {
    let dir = temp_project("native_no_source");
    let src = dir.join("pressSRC");
    std::fs::write(
        src.join("main.pressl"),
        "steal( lib @ python \"true\" )\nprint(inc(1)@python)@python\n",
    )
    .unwrap();
    let native_dir = dir.join(".rho/python/lib");
    std::fs::create_dir_all(&native_dir).unwrap();
    std::fs::write(native_dir.join("_speedups.so"), b"native").unwrap();
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home = dir.join(".rho");
    let build = Command::new(rho)
        .args(["build"])
        .current_dir(&dir)
        .env("PATH", path)
        .env("PRESS_RHO_HOME", &home)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(
        !build.status.success(),
        "a native file with no source must fail the build: {combined}"
    );
    assert!(
        combined.contains("no real WASM runtime frontend yet") || combined.contains("_speedups.so"),
        "build error must name the native file/missing runtime: {combined}"
    );
    assert!(
        !combined.contains("using host bridge"),
        "the host bridge must be gone: {combined}"
    );
    assert!(!dir.join("press").exists(), "no binary may be produced");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fallback_frontend_refuses_non_empty_library() {
    let dir = temp_project("non_empty");
    let lib = dir.join("lib.lua");
    std::fs::write(&lib, "real lua code").unwrap();
    let out = dir.join("out.wasm");
    let status = Command::new(env!("CARGO_BIN_EXE_wasm_frontend_default"))
        .args([
            "lua",
            lib.to_str().unwrap(),
            dir.to_str().unwrap(),
            out.to_str().unwrap(),
        ])
        .output()
        .expect("run fallback frontend");
    assert!(!status.status.success());
    let stderr = String::from_utf8_lossy(&status.stderr);
    assert!(
        stderr.contains("no real WASM runtime frontend"),
        "expected a clear error, got: {}",
        stderr
    );
    assert!(!out.exists(), "no wasm output may be produced on refusal");
    let _ = std::fs::remove_dir_all(&dir);
}
