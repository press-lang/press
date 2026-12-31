#![cfg(unix)]
//! Real managed-language lanes: Java/Kotlin sound + bytecode are compiled to a
//! core WASI module by TeaVM 0.10.0, and C# is compiled/published by the .NET
//! 10 WASI/Mono workload to a core WASI module. Both are lowered through
//! `wasm_lower` and linked into a native binary which runs with
//! `PATH=/nonexistent` (no JVM, Kotlin, TeaVM or .NET process at run time).
//!
//! Fixtures cover loops, recursion, strings and Bool, plus M5 installed-layout
//! packages in `m5_coverage_test.rs`.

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
        "press_managed_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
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

fn output_lines(out: &std::process::Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn run_fixture(lang: &str, rel: &str, source: &str, main: &str, expected: &[&str]) {
    let dir = temp_project(lang);
    let sandbox = dir.join(format!(".rho/{lang}"));
    let path = sandbox.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, source).unwrap();
    std::fs::write(dir.join("pressSRC/main.pressl"), main).unwrap();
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
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "{lang} binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        expected,
        "{lang} unexpected output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn java_teavm_available() -> bool {
    let cp_ok = std::env::var("PRESS_TEAVM_CP")
        .or_else(|_| std::env::var("TEAVM_CP"))
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
        || Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/backends/java/teavm/jars"
        ))
        .is_dir();
    if !cp_ok {
        return false;
    }
    let java_ok = std::env::var("PRESS_TEAVM_JAVA")
        .ok()
        .map(|p| Path::new(&p).is_file())
        .unwrap_or(false)
        || std::env::var("HOME")
            .ok()
            .map(|h| {
                [
                    format!("{h}/.rho/kotlin/toolchain/usr/lib/jvm/java-17-openjdk-amd64/bin/java"),
                    format!("{h}/.rho/kotlin/toolchain/usr/lib/jvm/java-21-openjdk-amd64/bin/java"),
                    "/usr/bin/java".to_string(),
                ]
                .iter()
                .any(|p| Path::new(p).is_file())
            })
            .unwrap_or(false);
    let javac_ok = std::env::var("PRESS_JAVAC")
        .ok()
        .map(|p| Path::new(&p).is_file())
        .unwrap_or(false)
        || std::env::var("HOME")
            .ok()
            .map(|h| {
                [
                    format!("{h}/.rho/java/toolchain/usr/lib/jvm/java-25-openjdk-amd64/bin/javac"),
                    format!("{h}/.rho/java/toolchain/usr/lib/jvm/java-21-openjdk-amd64/bin/javac"),
                    format!("{h}/.rho/java/toolchain/usr/lib/jvm/java-17-openjdk-amd64/bin/javac"),
                ]
                .iter()
                .any(|p| Path::new(p).is_file())
            })
            .unwrap_or(false)
        || Command::new("javac").arg("-version").output().is_ok();
    java_ok && javac_ok
}

fn kotlin_available() -> bool {
    let kotlinc = std::env::var("PRESS_KOTLINC").ok().map(|p| Path::new(&p).to_path_buf()).unwrap_or_else(|| {
        std::env::var("HOME")
            .map(|h| PathBuf::from(h).join(".rho/kotlin/toolchain/usr/bin/kotlinc"))
            .unwrap_or_else(|_| PathBuf::from("kotlinc"))
    });
    kotlinc.is_file() && java_teavm_available()
}

fn csharp_available() -> bool {
    let dotnet_ok = std::env::var("PRESS_DOTNET")
        .ok()
        .map(|p| Path::new(&p).is_file())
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
        .or_else(|_| std::env::var("WASI_SDK_PATH"))
        .map(|p| Path::new(&p).is_dir())
        .unwrap_or(false)
        || Path::new("/tmp/wasisdk25").is_dir()
        || Path::new("/opt/wasi-sdk").is_dir();
    dotnet_ok && wasi_ok
}

#[test]
fn java_teavm_runtime_runs_without_jvm() {
    if !java_teavm_available() {
        eprintln!("skipping: TeaVM jars / Java 17-21 / javac not available");
        return;
    }
    let source = r#"public class Lib {
  public static double add(double a, double b) { return a + b; }
  public static double mul(double a, double b) { return a * b; }
  public static int sumloop(int n) {
    int t = 0;
    for (int i = 0; i <= n; i++) t += i;
    return t;
  }
  public static int fib(int n) {
    if (n < 2) return n;
    return fib(n - 1) + fib(n - 2);
  }
  public static int strcheck(int n) {
    String s = "hello";
    return s.length() + n;
  }
  public static int flag(double a, double b) { return a < b ? 1 : 0; }
}
"#;
    let main = "steal( lib @ java \"true\" )\n\
        print(add(2, 3)@java)\n\
        print(mul(4, 5)@java)\n\
        print(sumloop(10)@java)\n\
        print(fib(10)@java)\n\
        print(strcheck(5)@java)\n\
        print(flag(1, 2)@java)\n";
    run_fixture(
        "java",
        "lib.java",
        source,
        main,
        &["5", "20", "55", "55", "10", "1"],
    );
}

#[test]
fn kotlin_teavm_runtime_runs_without_jvm() {
    if !kotlin_available() {
        eprintln!("skipping: Kotlin compiler or TeaVM/Java runtime not available");
        return;
    }
    let source = r#"fun add(a: Double, b: Double): Double = a + b
fun mul(a: Double, b: Double): Double = a * b

fun sumloop(n: Int): Int {
    var t = 0
    for (i in 0..n) t += i
    return t
}

fun fib(n: Int): Int {
    if (n < 2) return n
    return fib(n - 1) + fib(n - 2)
}

fun strcheck(n: Int): Int {
    val s = "hello"
    return s.length + n
}

fun flag(a: Double, b: Double): Int = if (a < b) 1 else 0
"#;
    let main = "steal( lib @ kotlin \"true\" )\n\
        print(add(2, 3)@kotlin)\n\
        print(mul(4, 5)@kotlin)\n\
        print(sumloop(10)@kotlin)\n\
        print(fib(10)@kotlin)\n\
        print(strcheck(5)@kotlin)\n\
        print(flag(1, 2)@kotlin)\n";
    run_fixture(
        "kotlin",
        "lib.kt",
        source,
        main,
        &["5", "20", "55", "55", "10", "1"],
    );
}

#[test]
fn csharp_dotnet_wasi_runtime_runs_without_dotnet() {
    if !csharp_available() {
        eprintln!("skipping: .NET 10 WASI workload or wasi-sdk not available");
        return;
    }
    let source = r#"public class Lib {
  public static int add(int a, int b) { return a + b; }
  public static double mul(double a, double b) => a * b;
  public static int sumloop(int n) {
    int t = 0;
    for (int i = 0; i <= n; i++) t += i;
    return t;
  }
  public static int fib(int n) {
    if (n < 2) return n;
    return fib(n - 1) + fib(n - 2);
  }
  public static int strcheck(int n) {
    string s = "hello";
    return s.Length + n;
  }
  public static int flag(double a, double b) => a < b ? 1 : 0;
}
"#;
    let main = "steal( lib @ csharp \"true\" )\n\
        print(add(2, 3)@csharp)\n\
        print(mul(4, 5)@csharp)\n\
        print(sumloop(10)@csharp)\n\
        print(fib(10)@csharp)\n\
        print(strcheck(5)@csharp)\n\
        print(flag(1, 2)@csharp)\n";
    run_fixture(
        "csharp",
        "lib.cs",
        source,
        main,
        &["5", "20", "55", "55", "10", "1"],
    );
}
