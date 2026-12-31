#![cfg(unix)]
//! M1 lane proof: a real C library and a real Rust crate compile to WASM at
//! build time, lower through `wasm_lower`, link into the native binary, and
//! run with no language runtime on PATH.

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
        "press_m1_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
}

fn tool_available(cmd: &str, arg: &str) -> bool {
    Command::new(cmd)
        .arg(arg)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn build(dir: &Path) -> std::process::Output {
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new(rho)
        .args(["build", "--json", "--keep-intermediates"])
        .current_dir(dir)
        .env("PATH", path)
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .env("PRESS_RHO_CACHE", test_cache_dir())
        .output()
        .unwrap()
}

fn run_without_language_runtime(dir: &Path) -> std::process::Output {
    Command::new(dir.join("press"))
        .env("PATH", "/nonexistent")
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary")
}

#[test]
fn c_library_lowers_and_runs_without_host_runtime() {
    let has_clang = ["clang-21", "clang-20", "clang-19", "clang"]
        .iter()
        .any(|c| tool_available(c, "--version"));
    if !has_clang {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("c");
    let sandbox = dir.join(".rho/c");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.c"),
        "int add(int a, int b) { return a + b; }\ndouble mul(double a, double b) { return a * b; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ c \"true\" )\nprint(add(2, 3)@c)\nprint(mul(4, 5)@c)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "C build failed: {combined}");
    let ll = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(
        !ll.contains("press_bridge"),
        "host bridge still referenced in IR"
    );
    assert!(
        !ll.contains("press_rt_bridge_call"),
        "host bridge call still referenced in IR"
    );
    let run = run_without_language_runtime(&dir);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "C binary failed: {stdout}{stderr}");
    assert!(stdout.contains('5'), "missing add result: {stdout}{stderr}");
    assert!(stdout.contains("20"), "missing mul result: {stdout}{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rust_crate_lowers_and_runs_without_host_runtime() {
    if !tool_available("cargo", "--version") {
        eprintln!("skipping: cargo not available");
        return;
    }
    let target_list = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output();
    let has_target = target_list
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("wasm32-wasip1"))
        .unwrap_or(false);
    if !has_target {
        eprintln!("skipping: wasm32-wasip1 target not installed");
        return;
    }
    let dir = temp_project("rust");
    let sandbox = dir.join(".rho/rust");
    std::fs::create_dir_all(sandbox.join("src")).unwrap();
    std::fs::write(
        sandbox.join("Cargo.toml"),
        "[package]\nname = \"lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        sandbox.join("src/lib.rs"),
        "pub fn add(a: f64, b: f64) -> f64 { a + b }\npub fn inc(a: f64) -> f64 { a + 1.0 }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ rust \"true\" )\nprint(add(2, 3)@rust)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "Rust build failed: {combined}");
    let run = run_without_language_runtime(&dir);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "Rust binary failed: {stdout}{stderr}");
    assert!(stdout.contains('5'), "missing add result: {stdout}{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn script_subset_libraries_lower_and_run_without_host_runtime() {
    let has_clang = ["clang-21", "clang-20", "clang-19", "clang"]
        .iter()
        .any(|c| tool_available(c, "--version"));
    if !has_clang {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let cases = [
        ("python", "def add(a, b):\n    return a + b\n\ndef mul(a, b):\n    return a * b\n"),
        ("lua", "function add(a, b)\n  return a + b\nend\nfunction mul(a, b)\n  return a * b\nend\n"),
        ("ruby", "def add(a, b)\n  return a + b\nend\ndef mul(a, b)\n  return a * b\nend\n"),
        ("javascript", "export function add(a, b) { return a + b; }\nconst mul = (a, b) => a * b;\n"),
        ("typescript", "export function add(a: number, b: number): number { return a + b; }\nconst mul = (a: number, b: number) => a * b;\n"),
        ("php", "<?php\nfunction add($a, $b) { return $a + $b; }\nfunction mul($a, $b) { return $a * $b; }\n"),
        ("go", "package lib\nfunc add(a int, b int) int { return a + b }\nfunc mul(a, b float64) float64 { return a * b }\n"),
        ("java", "class Lib {\n  static int add(int a, int b) { return a + b; }\n  static double mul(double a, double b) { return a * b; }\n}\n"),
        ("kotlin", "fun add(a: Int, b: Int): Int { return a + b }\nfun mul(a: Double, b: Double): Double = a * b\n"),
        ("csharp", "class Lib {\n  static int add(int a, int b) { return a + b; }\n  static double mul(double a, double b) => a * b;\n}\n"),
        ("swift", "func add(_ a: Int, _ b: Int) -> Int { return a + b }\nfunc mul(a: Double, b: Double) -> Double { return a * b }\n"),
    ];
    for (lang, source) in cases {
        let dir = temp_project(lang);
        let sandbox = dir.join(format!(".rho/{lang}"));
        std::fs::create_dir_all(&sandbox).unwrap();
        let ext = match lang {
            "python" => "py",
            "lua" => "lua",
            "ruby" => "rb",
            "javascript" => "js",
            "typescript" => "ts",
            "php" => "php",
            "go" => "go",
            "java" => "java",
            "kotlin" => "kt",
            "csharp" => "cs",
            _ => "swift",
        };
        std::fs::write(sandbox.join(format!("lib.{ext}")), source).unwrap();
        std::fs::write(
            dir.join("pressSRC/main.pressl"),
            format!("steal( lib @ {lang} \"true\" )\nprint(add(2, 3)@{lang})\nprint(mul(4, 5)@{lang})\n"),
        )
        .unwrap();
        let out = build(&dir);
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{lang} build failed: {combined}");
        let run = run_without_language_runtime(&dir);
        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{lang} binary failed: {stdout}{stderr}");
        assert!(stdout.contains('5'), "{lang} missing add result: {stdout}{stderr}");
        assert!(stdout.contains("20"), "{lang} missing mul result: {stdout}{stderr}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
