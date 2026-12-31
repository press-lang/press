#![cfg(unix)]
//! Real Ruby lane proof: the frontend embeds source into an mruby 3.3.0 guest
//! compiled to wasm32-wasi. Programs exercise language features the source
//! subset could not run (blocks, arrays, lambdas, recursion, begin/rescue
//! through setjmp/longjmp), and the linked native binary runs with no Ruby
//! runtime on PATH.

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
        "press_ruby_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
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

fn run_without_language_runtime(dir: &Path) -> std::process::Output {
    Command::new(dir.join("press"))
        .env("PATH", "/nonexistent")
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary")
}

fn output_lines(out: &std::process::Output) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn ruby_runtime_runs_real_language_features_without_ruby_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("ruby");
    let sandbox = dir.join(".rho/ruby");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.rb"),
        r#"def add(a, b)
  a + b
end
def mul(a, b)
  a * b
end
def fact(n)
  n <= 1 ? 1 : n * fact(n - 1)
end
def sumloop(n)
  t = 0
  (1..n).each { |i| t += i }
  t
end
def caught
  begin
    raise "boom"
  rescue => e
    7
  end
end
def arrayprod
  [2, 3, 4].map { |x| x * 2 }.reduce(1) { |a, b| a * b }
end
def fib(n)
  n < 2 ? n : fib(n - 1) + fib(n - 2)
end
def closure
  mk = ->(n) { ->(x) { x + n } }
  mk.call(5).call(37)
end
def strlen
  "abc".length
end
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ ruby \"true\" )\n\
         print(add(2, 3)@ruby)\n\
         print(mul(4, 5)@ruby)\n\
         print(sumloop(10)@ruby)\n\
         print(fact(6)@ruby)\n\
         print(caught()@ruby)\n\
         print(arrayprod()@ruby)\n\
         print(fib(10)@ruby)\n\
         print(closure()@ruby)\n\
         print(strlen()@ruby)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "build failed: {combined}");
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
    assert!(run.status.success(), "binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20", "55", "720", "7", "192", "55", "42", "3"],
        "unexpected Ruby output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ruby_native_gem_runs_without_ruby_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("ruby-ext");
    let gem = dir.join(".rho/ruby/gems/demo-lib-1.0");
    std::fs::create_dir_all(gem.join("lib/demo_lib")).unwrap();
    std::fs::create_dir_all(gem.join("ext/cext")).unwrap();
    std::fs::write(
        gem.join("lib/demo_lib.rb"),
        r#"def add(a, b)
  a + b
end
def mul(a, b)
  Cext.mul(a, b)
end
"#,
    )
    .unwrap();
    std::fs::write(
        gem.join("ext/cext/cext.c"),
        r#"#include <mruby.h>

static mrb_value cext_mul(mrb_state *mrb, mrb_value self) {
  mrb_float a, b;
  (void)self;
  mrb_get_args(mrb, "ff", &a, &b);
  return mrb_float_value(mrb, a * b);
}

void mrb_cext_gem_init(mrb_state *mrb) {
  struct RClass *cext = mrb_define_module(mrb, "Cext");
  mrb_define_module_function(mrb, cext, "mul", cext_mul, MRB_ARGS_REQ(2));
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( demo-lib @ ruby \"true\" )\n\
         print(add(2, 3)@ruby)\n\
         print(mul(4, 5)@ruby)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "build failed: {combined}");
    let run = run_without_language_runtime(&dir);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20"],
        "unexpected Ruby extension output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
