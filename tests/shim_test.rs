//! End-to-end tests for the Part 9 shim dispatch and its backends.
//! Each test builds a throwaway press project with `rho build`, which compiles
//! the relevant shim, links it into the generated executable, and runs it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn locate(cmd: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(PathBuf::from)
        .collect();
    dirs.push(PathBuf::from("/usr/bin"));
    dirs.push(PathBuf::from("/usr/lib/llvm-21/bin"));
    dirs.into_iter()
        .map(|d| d.join(cmd))
        .find(|p| p.is_file())
}

fn node_available() -> bool {
    let libnode = Command::new("gcc")
        .arg("-print-file-name=libnode.so")
        .output()
        .ok()
        .map(|o| {
            let name = String::from_utf8_lossy(&o.stdout).trim().to_string();
            !name.is_empty() && Path::new(&name).exists()
        })
        .unwrap_or(false);
    locate("llc").is_some()
        && locate("gcc").is_some()
        && locate("g++").is_some()
        && locate("npm").is_some()
        && Path::new("/usr/include/node/node.h").exists()
        && libnode
}

fn valid_java_home(path: &Path) -> bool {
    path.join("include/jni.h").is_file() && path.join("lib/server/libjvm.so").is_file()
}

fn find_java_home() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("JAVA_HOME") {
        let path = PathBuf::from(home);
        if valid_java_home(&path) {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    for dir in [Path::new("/usr/lib/jvm"), Path::new("/opt")] {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    candidates.push(path.clone());
                    candidates.push(path.join("jbr"));
                }
            }
        }
    }
    candidates.sort();
    candidates.reverse();
    candidates.into_iter().find(|p| valid_java_home(p))
}

fn jvm_available() -> bool {
    locate("llc").is_some()
        && locate("gcc").is_some()
        && locate("g++").is_some()
        && find_java_home().is_some()
}

fn library_present(prefix: &str) -> bool {
    for dir in [
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/usr/lib64",
        "/usr/lib",
        "/usr/local/lib",
    ] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let found = entries.flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            name.starts_with(prefix) && name.contains(".so")
        });
        if found {
            return true;
        }
    }
    false
}

fn header_dir_with(prefix: &str, file: &str) -> bool {
    for root in ["/usr/include", "/usr/local/include"] {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        let found = entries.flatten().any(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            path.is_dir() && name.starts_with(prefix) && path.join(file).is_file()
        });
        if found {
            return true;
        }
    }
    false
}

fn python_available() -> bool {
    locate("llc").is_some()
        && locate("gcc").is_some()
        && locate("g++").is_some()
        && locate("python3").is_some()
        // `rho` checks the same command before installing into the global
        // Python environment, so a Python without pip cannot build these tests.
        && Command::new("python3")
            .args(["-m", "pip", "--version"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
}

/// A shim's development files can live outside the system directories (a local
/// prefix, a downloaded C API tarball). `rho build` accepts `RUBY_CFLAGS`,
/// `LUA_CFLAGS` and `WASMTIME_CFLAGS` as overrides, so an explicit `-I` there
/// means the corresponding tests should run instead of skipping.
fn env_include_override(var: &str) -> bool {
    std::env::var(var)
        .map(|value| value.split_whitespace().any(|flag| flag.starts_with("-I")))
        .unwrap_or(false)
}

fn ruby_available() -> bool {
    locate("llc").is_some()
        && locate("gcc").is_some()
        && locate("g++").is_some()
        && locate("ruby").is_some()
        && (env_include_override("RUBY_CFLAGS")
            || (header_dir_with("ruby-", "ruby.h") && library_present("libruby")))
}

fn lua_available() -> bool {
    locate("llc").is_some()
        && locate("gcc").is_some()
        && locate("g++").is_some()
        && (env_include_override("LUA_CFLAGS")
            || (header_dir_with("lua5.", "lua.h") && library_present("liblua5.")))
}

fn wasmtime_available() -> bool {
    locate("llc").is_some()
        && locate("gcc").is_some()
        && locate("g++").is_some()
        && (env_include_override("WASMTIME_CFLAGS")
            || (header_dir_with("wasmtime", "wasmtime.h") && library_present("libwasmtime")))
}

fn worker_available() -> bool {
    locate("llc").is_some()
        && locate("gcc").is_some()
        && locate("g++").is_some()
}

struct Project {
    #[allow(dead_code)]
    dir: PathBuf,
    binary: PathBuf,
}

fn build_project(source: &str) -> Project {
    build_project_with_env(source, &[])
}

fn build_project_with_env(source: &str, vars: &[(&str, &str)]) -> Project {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("press_shim_test_{}_{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("pressSRC")).expect("create pressSRC");
    fs::write(dir.join("pressSRC/main.pressl"), source).expect("write main.pressl");

    let mut path = std::env::var("PATH").unwrap_or_default();
    if let Some(llc) = locate("llc") {
        if let Some(parent) = llc.parent() {
            path = format!("{}:{}", parent.display(), path);
        }
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rho"));
    cmd.arg("build")
        .current_dir(&dir)
        .env("PATH", path)
        // Keep concurrent end-to-end tests from sharing global manifests or
        // compiled shim objects.
        .env("PRESS_RHO_HOME", dir.join(".rho"));
    for (key, value) in vars {
        cmd.env(key, value);
    }
    let build = cmd.output().expect("run rho build");
    assert!(
        build.status.success(),
        "rho build failed:\n{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let binary = dir.join("press");
    Project { dir, binary }
}

/// Builds `prelude` followed by `expr` as the final line and returns its stdout
/// and stderr. Press prints only a program's final value, so each checked value
/// gets its own build.
fn run_final(prelude: &str, expr: &str) -> (String, String) {
    run_final_with_env(prelude, expr, &[])
}

fn run_final_with_env(prelude: &str, expr: &str, vars: &[(&str, &str)]) -> (String, String) {
    let project = build_project_with_env(&format!("{}\n{}\n", prelude, expr), vars);
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    (
        String::from_utf8_lossy(&run.stdout).into_owned(),
        String::from_utf8_lossy(&run.stderr).into_owned(),
    )
}

#[test]
fn node_shim_numeric_string_and_exception() {
    if !node_available() {
        eprintln!("skipping: Node development toolchain not available");
        return;
    }
    let prelude = r#"steal( js @ javascript "true" )"#;
    let (stdout, _) = run_final(prelude, "inc(41)");
    assert!(stdout.contains("Number(42)"), "stdout: {}", stdout);
    let (stdout, _) = run_final(prelude, r#"concat("press", "-js")"#);
    assert!(stdout.contains("press-js"), "stdout: {}", stdout);
    let (stdout, stderr) = run_final(prelude, "raise()");
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
    assert!(
        stderr.contains("intentional"),
        "exception did not reach the host: {}",
        stderr
    );
}

#[test]
fn node_shim_handles_a_million_cached_crossings() {
    if !node_available() {
        eprintln!("skipping: Node development toolchain not available");
        return;
    }
    let project = build_project(
        r#"steal( js @ javascript "true" )
def count(n, acc)(if(n < 1)(acc)else(count(n - 1, inc(acc))))
count(1000000, 0)
"#,
    );
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("1e+06"),
        "stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn python_shim_numeric_string_and_exception() {
    if !python_available() {
        eprintln!("skipping: Python 3 not available");
        return;
    }
    let prelude = r#"steal( lib @ python "true" )"#;
    let (stdout, _) = run_final(prelude, "inc(41)");
    assert!(stdout.contains("Number(42)"), "stdout: {}", stdout);
    let (stdout, _) = run_final(prelude, r#"concat("press", "-python")"#);
    assert!(stdout.contains("press-python"), "stdout: {}", stdout);
    let (stdout, stderr) = run_final(prelude, "raise()");
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
    assert!(
        stderr.contains("intentional"),
        "exception did not reach the host: {}",
        stderr
    );
}

#[test]
fn python_shim_handles_a_million_cached_crossings() {
    if !python_available() {
        eprintln!("skipping: Python 3 not available");
        return;
    }
    let project = build_project(
        r#"steal( lib @ python "true" )
def count(n, acc)(if(n < 1)(acc)else(count(n - 1, inc(acc))))
count(1000000, 0)
"#,
    );
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("1e+06"),
        "stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn ruby_shim_numeric_string_and_exception() {
    if !ruby_available() {
        eprintln!("skipping: Ruby development toolchain not available");
        return;
    }
    let prelude = r#"steal( lib @ ruby "true" )"#;
    let (stdout, _) = run_final(prelude, "inc(41)");
    assert!(stdout.contains("Number(42)"), "stdout: {}", stdout);
    let (stdout, _) = run_final(prelude, r#"concat("press", "-ruby")"#);
    assert!(stdout.contains("press-ruby"), "stdout: {}", stdout);
    let (stdout, stderr) = run_final(prelude, "raise()");
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
    assert!(
        stderr.contains("intentional"),
        "exception did not reach the host: {}",
        stderr
    );
}

#[test]
fn ruby_shim_handles_a_million_cached_crossings() {
    if !ruby_available() {
        eprintln!("skipping: Ruby development toolchain not available");
        return;
    }
    let project = build_project(
        r#"steal( lib @ ruby "true" )
def count(n, acc)(if(n < 1)(acc)else(count(n - 1, inc(acc))))
count(1000000, 0)
"#,
    );
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("1e+06"),
        "stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn lua_shim_numeric_string_and_exception() {
    if !lua_available() {
        eprintln!("skipping: Lua development toolchain not available");
        return;
    }
    let prelude = r#"steal( lib @ lua "true" )"#;
    let (stdout, _) = run_final(prelude, "inc(41)");
    assert!(stdout.contains("Number(42)"), "stdout: {}", stdout);
    let (stdout, _) = run_final(prelude, r#"concat("press", "-lua")"#);
    assert!(stdout.contains("press-lua"), "stdout: {}", stdout);
    let (stdout, stderr) = run_final(prelude, "raise()");
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
    assert!(
        stderr.contains("intentional"),
        "exception did not reach the host: {}",
        stderr
    );
}

#[test]
fn lua_shim_handles_a_million_cached_crossings() {
    if !lua_available() {
        eprintln!("skipping: Lua development toolchain not available");
        return;
    }
    let project = build_project(
        r#"steal( lib @ lua "true" )
def count(n, acc)(if(n < 1)(acc)else(count(n - 1, inc(acc))))
count(1000000, 0)
"#,
    );
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("1e+06"),
        "stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn missing_shim_is_an_error_not_a_crash() {
    if locate("llc").is_none() || locate("gcc").is_none() {
        eprintln!("skipping: llc/gcc not available");
        return;
    }
    let (stdout, _) = run_final(r#"steal( lib @ custom "true" )"#, "foo(1)");
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
}

#[test]
fn wasm_shim_numeric_string_and_exception() {
    if !wasmtime_available() {
        eprintln!("skipping: Wasmtime development toolchain not available");
        return;
    }
    let prelude = r#"steal( lib @ wasm "true" )"#;
    let (stdout, _) = run_final(prelude, "inc(41)");
    assert!(stdout.contains("Number(42)"), "stdout: {}", stdout);
    let (stdout, _) = run_final(prelude, r#"concat("press", "-wasm")"#);
    assert!(stdout.contains("press-wasm"), "stdout: {}", stdout);
    let (stdout, stderr) = run_final(prelude, "raise()");
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
    assert!(
        stderr.contains("intentional"),
        "exception did not reach the host: {}",
        stderr
    );
}

#[test]
fn wasm_shim_handles_a_million_cached_crossings() {
    if !wasmtime_available() {
        eprintln!("skipping: Wasmtime development toolchain not available");
        return;
    }
    let project = build_project(
        r#"steal( lib @ wasm "true" )
def count(n, acc)(if(n < 1)(acc)else(count(n - 1, inc(acc))))
count(1000000, 0)
"#,
    );
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("1e+06"),
        "stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn worker_shim_numeric_string_and_exception() {
    if !worker_available() {
        eprintln!("skipping: worker toolchain not available");
        return;
    }
    let prelude = r#"steal( lib @ worker "true" )"#;
    let (stdout, _) = run_final(prelude, "inc(41)");
    assert!(stdout.contains("Number(42)"), "stdout: {}", stdout);
    let (stdout, _) = run_final(prelude, r#"concat("press", "-worker")"#);
    assert!(stdout.contains("press-worker"), "stdout: {}", stdout);
    let (stdout, stderr) = run_final(prelude, "raise()");
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
    assert!(
        stderr.contains("intentional"),
        "exception did not reach the host: {}",
        stderr
    );
}

#[test]
fn worker_shim_handles_a_million_cached_crossings() {
    if !worker_available() {
        eprintln!("skipping: worker toolchain not available");
        return;
    }
    let project = build_project(
        r#"steal( lib @ worker "true" )
def count(n, acc)(if(n < 1)(acc)else(count(n - 1, inc(acc))))
count(1000000, 0)
"#,
    );
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("1e+06"),
        "stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn jvm_shim_numeric_string_and_exception() {
    if !jvm_available() {
        eprintln!("skipping: JDK/JNI toolchain not available");
        return;
    }
    let home = find_java_home().expect("Java home");
    let vars = [("JAVA_HOME", home.to_str().expect("UTF-8 Java home"))];
    let prelude = r#"steal( lib @ java "true" )"#;
    let (stdout, _) = run_final_with_env(prelude, "inc(41)", &vars);
    assert!(stdout.contains("Number(42)"), "stdout: {}", stdout);
    let (stdout, _) = run_final_with_env(prelude, r#"concat("press", "-jvm")"#, &vars);
    assert!(stdout.contains("press-jvm"), "stdout: {}", stdout);
    let (stdout, stderr) = run_final_with_env(prelude, "raise()", &vars);
    assert!(stdout.contains("Error("), "stdout: {}", stdout);
    assert!(
        stderr.contains("intentional"),
        "exception did not reach the host: {}",
        stderr
    );
}

#[test]
fn jvm_shim_handles_a_million_cached_crossings() {
    if !jvm_available() {
        eprintln!("skipping: JDK/JNI toolchain not available");
        return;
    }
    let home = find_java_home().expect("Java home");
    let project = build_project_with_env(
        r#"steal( lib @ jvm "true" )
def count(n, acc)(if(n < 1)(acc)else(count(n - 1, inc(acc))))
count(1000000, 0)
"#,
        &[("JAVA_HOME", home.to_str().expect("UTF-8 Java home"))],
    );
    let run = Command::new(&project.binary).output().expect("run press");
    assert!(run.status.success(), "press exited with {:?}", run.status);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("1e+06"),
        "stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}
