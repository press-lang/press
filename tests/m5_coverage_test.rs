#![cfg(unix)]
//! M5 coverage gate: one installed library per real-runtime language, laid out
//! the way its package manager installs it into the sandbox, builds through
//! `rho build` -> `press_wasm_compiler` -> `wasm_lower` -> native link and
//! runs with `PATH=/nonexistent` (no host language process).
//!
//! C and Rust are native-source fixtures: their package code is compiled to
//! WASM at build time (clang / cargo). The embedded-runtime languages are
//! QuickJS (JavaScript/TypeScript), Lua, mruby, CPython and PHP; Go and Swift
//! use their host toolchains with the wasip1/SwiftWasm wasm targets.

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
    let dir = std::env::temp_dir().join(format!("press_m5_{}_{}_{}", name, std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
}

fn has_clang() -> bool {
    ["clang-21", "clang-20", "clang-19", "clang"]
        .iter()
        .any(|c| {
            Command::new(c)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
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

fn run_without_language(dir: &Path) -> std::process::Output {
    Command::new(dir.join("press"))
        .env("PATH", "/nonexistent")
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary")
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

#[test]
fn c_source_fixture_runs_without_host_runtime() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("c");
    let sandbox = dir.join(".rho/c");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("demo_lib.c"),
        "int add(int a, int b) { return a + b; }\ndouble mul(double a, double b) { return a * b; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( demo-lib @ c \"true\" )\nprint(add(2, 3)@c)\nprint(mul(4, 5)@c)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "c build failed: {combined}");
    let run = run_without_language(&dir);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "c binary failed: {stdout}{stderr}");
    let lines: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(lines, vec!["5", "20"], "c unexpected output: {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rust_crate_fixture_runs_without_host_runtime() {
    if !tool_available("cargo", "--version") {
        eprintln!("skipping: cargo not available");
        return;
    }
    let has_target = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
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
        "[package]\nname = \"demo_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        sandbox.join("src/lib.rs"),
        "pub fn add(a: f64, b: f64) -> f64 { a + b }\npub fn mul(a: f64, b: f64) -> f64 { a * b }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( demo-lib @ rust \"true\" )\nprint(add(2, 3)@rust)\nprint(mul(4, 5)@rust)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "rust build failed: {combined}");
    let run = run_without_language(&dir);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "rust binary failed: {stdout}{stderr}");
    let lines: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(lines, vec!["5", "20"], "rust unexpected output: {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn go_version_ok() -> bool {
    let go = std::env::var("PRESS_GO").unwrap_or_else(|_| "go".to_string());
    let Ok(out) = Command::new(&go).arg("version").output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(pos) = text.find("go1.") else {
        return false;
    };
    let minor: u32 = text[pos + 4..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0);
    minor >= 24
}

#[test]
fn go_installed_module_runs_without_go() {
    if !go_version_ok() {
        eprintln!("skipping: Go >= 1.24 toolchain not available");
        return;
    }
    let dir = temp_project("go");
    let sandbox = dir.join(".rho/go");
    std::fs::create_dir_all(sandbox.join("demo-lib")).unwrap();
    std::fs::write(
        sandbox.join("demo-lib/lib.go"),
        "package lib\n\nfunc add(a, b int) int { return a + b }\nfunc mul(a, b float64) float64 { return a * b }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( demo-lib @ go \"true\" )\nprint(add(2, 3)@go)\nprint(mul(4, 5)@go)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "go build failed: {combined}");
    let run = run_without_language(&dir);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "go binary failed: {stdout}{stderr}");
    let lines: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec!["5", "20"],
        "go produced unexpected output: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn swift_sdk_available() -> bool {
    let mut swiftc = std::env::var("PRESS_SWIFTC").unwrap_or_default();
    if swiftc.is_empty() {
        if let Ok(home) = std::env::var("HOME") {
            for rel in [
                ".rho/swift/toolchain/usr/libexec/swift/bin/swiftc",
                ".rho/swift/toolchain/usr/bin/swiftc",
            ] {
                let p = format!("{home}/{rel}");
                if Path::new(&p).is_file() {
                    swiftc = p;
                    break;
                }
            }
        }
    }
    if swiftc.is_empty() {
        swiftc = "swiftc".to_string();
    }
    let Ok(ver) = Command::new(&swiftc).arg("--version").output() else {
        return false;
    };
    if !ver.status.success() {
        return false;
    }
    let Some(dir) = Path::new(&swiftc).parent() else {
        return false;
    };
    let swift = dir.join("swift");
    let Ok(list) = Command::new(&swift).args(["sdk", "list"]).output() else {
        return false;
    };
    list.status.success() && String::from_utf8_lossy(&list.stdout).contains("wasm32-unknown-wasi")
}

#[test]
fn swift_installed_package_runs_without_swift() {
    if !swift_sdk_available() {
        eprintln!("skipping: Swift >= 6.1 with a wasm32-unknown-wasi Swift SDK is not available");
        return;
    }
    check_installed_fixture(
        "swift",
        &[(
            "demo-lib/Sources/demo-lib/lib.swift",
            "func add(_ a: Int, _ b: Int) -> Int { return a + b }\nfunc mul(_ a: Double, _ b: Double) -> Double { return a * b }\n",
        )],
    );
}

fn check_installed_fixture(lang: &str, files: &[(&str, &str)]) {
    let dir = temp_project(lang);
    let sandbox = dir.join(format!(".rho/{lang}"));
    for (rel, body) in files {
        let path = sandbox.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
    }
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        format!(
            "steal( demo-lib @ {lang} \"true\" )\nprint(add(2, 3)@{lang})\nprint(mul(4, 5)@{lang})\n"
        ),
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{lang} build failed: {combined}");
    let ll = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(
        !ll.contains("press_bridge") && !ll.contains("press_rt_bridge_call"),
        "{lang} IR still references the host bridge"
    );
    let run = run_without_language(&dir);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success(),
        "{lang} binary failed: {stdout}{stderr}"
    );
    let lines: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec!["5", "20"],
        "{lang} produced unexpected output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn javascript_installed_package_runs_without_node() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    check_installed_fixture(
        "javascript",
        &[
            (
                "node_modules/demo-lib/package.json",
                "{\"name\":\"demo-lib\",\"version\":\"1.0.0\",\"main\":\"index.js\"}\n",
            ),
            (
                "node_modules/demo-lib/index.js",
                "function add(a, b) { return a + b; }\nfunction mul(a, b) { return a * b; }\nmodule.exports = { add, mul };\n",
            ),
        ],
    );
}

#[test]
fn typescript_installed_package_runs_without_node() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    check_installed_fixture(
        "typescript",
        &[
            (
                "node_modules/demo-lib/package.json",
                "{\"name\":\"demo-lib\",\"version\":\"1.0.0\",\"types\":\"index.ts\"}\n",
            ),
            (
                "node_modules/demo-lib/index.ts",
                "export function add(a: number, b: number): number { return a + b; }\nexport const mul = (a: number, b: number): number => a * b;\n",
            ),
        ],
    );
}

#[test]
fn lua_installed_rock_runs_without_lua() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    check_installed_fixture(
        "lua",
        &[(
            "share/lua/5.4/demo_lib.lua",
            "function add(a, b)\n  return a + b\nend\nfunction mul(a, b)\n  return a * b\nend\n",
        )],
    );
}

#[test]
fn ruby_installed_gem_runs_without_ruby() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    check_installed_fixture(
        "ruby",
        &[
            (
                "gems/demo-lib-1.0/lib/demo_lib/version.rb",
                "VERSION = \"1.0.0\"\n",
            ),
            (
                "gems/demo-lib-1.0/lib/demo_lib.rb",
                "def add(a, b)\n  a + b\nend\ndef mul(a, b)\n  a * b\nend\n",
            ),
        ],
    );
}

#[test]
fn python_installed_package_runs_without_python() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    check_installed_fixture(
        "python",
        &[(
            "site-packages/demo_lib.py",
            "def add(a, b):\n    return a + b\n\ndef mul(a, b):\n    return a * b\n",
        )],
    );
}

#[test]
fn php_installed_package_runs_without_php() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    check_installed_fixture(
        "php",
        &[(
            "vendor/demo-lib/lib.php",
            "<?php\nfunction add($a, $b) { return $a + $b; }\nfunction mul($a, $b) { return $a * $b; }\n",
        )],
    );
}

fn teavm_available() -> bool {
    let Ok(cp) = std::env::var("PRESS_TEAVM_CP").or_else(|_| std::env::var("TEAVM_CP")) else {
        // Probe the default store/repo locations the frontend searches.
        let Ok(home) = std::env::var("HOME") else { return false };
        let dirs = [
            format!("{home}/.rho/java/toolchain/teavm/jars"),
            format!("{home}/.rho/java/toolchain/teavm"),
            format!("{}/src/backends/java/teavm", env!("CARGO_MANIFEST_DIR")),
            "/tmp/teavm/jars".to_string(),
        ];
        if !dirs.iter().any(|d| Path::new(d).is_dir()) {
            return false;
        }
        return Command::new("sh")
            .args(["-c", "test -x \"$HOME/.rho/kotlin/toolchain/usr/lib/jvm/java-17-openjdk-amd64/bin/java\" || test -x /usr/bin/java"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    };
    !cp.trim().is_empty()
}

#[test]
fn java_installed_jar_package_runs_without_jvm() {
    if !teavm_available() {
        eprintln!("skipping: TeaVM jars or Java 17/21 runtime not available");
        return;
    }
    check_installed_fixture(
        "java",
        &[(
            "demo-lib/Lib.java",
            "public class Lib {\n  public static double add(double a, double b) { return a + b; }\n  public static double mul(double a, double b) { return a * b; }\n}\n",
        )],
    );
}

#[test]
fn kotlin_installed_package_runs_without_jvm() {
    if !teavm_available()
        || !Command::new("sh")
            .args(["-c", "test -x \"$HOME/.rho/kotlin/toolchain/usr/bin/kotlinc\" || command -v kotlinc >/dev/null"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    {
        eprintln!("skipping: Kotlin compiler or TeaVM jars not available");
        return;
    }
    check_installed_fixture(
        "kotlin",
        &[(
            "demo-lib/demo_lib.kt",
            "fun add(a: Double, b: Double): Double = a + b\nfun mul(a: Double, b: Double): Double = a * b\n",
        )],
    );
}

fn csharp_dotnet_wasi_available() -> bool {
    let dotnet_ok = std::env::var("PRESS_DOTNET")
        .ok()
        .filter(|p| Path::new(p).is_file())
        .is_some()
        || std::env::var("DOTNET_ROOT")
            .ok()
            .map(|r| Path::new(&r).join("dotnet").is_file())
            .unwrap_or(false)
        || std::env::var("HOME")
            .ok()
            .map(|h| {
                [
                    format!("{h}/.rho/csharp/toolchain/usr/lib/dotnet/dotnet"),
                    format!("{h}/.dotnet/dotnet"),
                ]
                .iter()
                .any(|p| Path::new(p).is_file())
            })
            .unwrap_or(false);
    let wasi_ok = std::env::var("PRESS_WASI_SDK")
        .ok()
        .filter(|p| Path::new(p).is_dir())
        .is_some()
        || std::env::var("WASI_SDK_PATH")
            .ok()
            .map(|p| Path::new(&p).is_dir())
            .unwrap_or(false)
        || Path::new("/tmp/wasisdk25").is_dir()
        || Path::new("/opt/wasi-sdk").is_dir();
    dotnet_ok && wasi_ok
}

#[test]
fn csharp_installed_package_runs_without_dotnet() {
    if !csharp_dotnet_wasi_available() {
        eprintln!("skipping: .NET WASI workload or wasi-sdk not available");
        return;
    }
    check_installed_fixture(
        "csharp",
        &[(
            "demo-lib/Lib.cs",
            "public class Lib {\n  public static int add(int a, int b) { return a + b; }\n  public static double mul(double a, double b) => a * b;\n}\n",
        )],
    );
}
