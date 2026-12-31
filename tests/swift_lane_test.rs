#![cfg(unix)]
//! Real Swift lane proof: the frontend wraps Swift package functions with
//! `@_cdecl` scalar exports and builds the package with host Swift 6.1+ and the
//! installed `wasm32-unknown-wasi` Swift SDK (`swift build --swift-sdk`). The
//! resulting module is lowered through `wasm_lower` and linked into the native
//! Press binary; no Swift process or runtime is started at run time.
//!
//! Fixture covers loops, recursion, strings, floating point and Bool.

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
    let dir =
        std::env::temp_dir().join(format!("press_swift_{}_{}_{}", name, std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
}

fn swiftc_candidates() -> Vec<String> {
    let mut out = Vec::new();
    for var in ["PRESS_SWIFTC", "SWIFTC"] {
        if let Ok(v) = std::env::var(var) {
            if !v.trim().is_empty() {
                out.push(v);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        for rel in [
            ".rho/swift/toolchain/usr/libexec/swift/bin/swiftc",
            ".rho/swift/toolchain/usr/bin/swiftc",
            ".local/swift/usr/bin/swiftc",
        ] {
            out.push(format!("{home}/{rel}"));
        }
    }
    out.push("/usr/bin/swiftc".to_string());
    out.push("/usr/local/bin/swiftc".to_string());
    out.push("swiftc".to_string());
    out
}

fn swift_toolchain() -> Option<(String, String)> {
    for swiftc in swiftc_candidates() {
        let Ok(ver) = Command::new(&swiftc).arg("--version").output() else {
            continue;
        };
        if !ver.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&ver.stdout).to_string();
        let Some(pos) = text.find("Swift version ") else {
            continue;
        };
        let rest = &text[pos + "Swift version ".len()..];
        let mut parts = rest.split('.');
        let major: u32 = parts
            .next()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let minor: u32 = parts
            .next()
            .map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
            })
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if major < 6 || (major == 6 && minor < 1) {
            continue;
        }
        let Some(bin_dir) = Path::new(&swiftc).parent() else {
            continue;
        };
        let swift = bin_dir.join("swift");
        if !swift.is_file() {
            continue;
        }
        let Ok(list) = Command::new(&swift).args(["sdk", "list"]).output() else {
            continue;
        };
        if !list.status.success() {
            continue;
        }
        let ids: Vec<String> = String::from_utf8_lossy(&list.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("wasm32-unknown-wasi"))
            .map(str::to_string)
            .collect();
        if let Some(id) = ids.into_iter().next() {
            return Some((text.trim().to_string(), id));
        }
    }
    None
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

fn output_lines(out: &std::process::Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn swift_wasm_runtime_runs_without_swift_on_path() {
    let Some((version, sdk)) = swift_toolchain() else {
        eprintln!("skipping: Swift >= 6.1 with a wasm32-unknown-wasi Swift SDK is not available");
        return;
    };
    eprintln!("using {version} with Swift SDK {sdk}");
    let dir = temp_project("swift");
    let sandbox = dir.join(".rho/swift");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.swift"),
        r#"func add(_ a: Int, _ b: Int) -> Int { return a + b }

func mul(_ a: Double, _ b: Double) -> Double { return a * b }

func sumloop(_ n: Int) -> Int {
    var t = 0
    for i in 0...n { t += i }
    return t
}

func fib(_ n: Int) -> Int {
    if n < 2 { return n }
    return fib(n - 1) + fib(n - 2)
}

func strcheck(_ n: Int) -> Int {
    let s = "hello"
    return s.count + n
}

func flag(_ a: Double, _ b: Double) -> Bool { return a < b }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ swift \"true\" )\n\
         print(add(2, 3)@swift)\n\
         print(mul(4, 5)@swift)\n\
         print(sumloop(10)@swift)\n\
         print(fib(10)@swift)\n\
         print(strcheck(5)@swift)\n\
         print(flag(1, 2)@swift)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "Swift build failed: {combined}");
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
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "Swift binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20", "55", "55", "10", "1"],
        "unexpected Swift output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
