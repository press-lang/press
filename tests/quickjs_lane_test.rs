#![cfg(unix)]
//! Real JavaScript/TypeScript lane proof: the frontend embeds source into a
//! QuickJS guest compiled to wasm32-wasi. Programs exercise language features
//! the old expression-subset driver could not run (loops, closures, arrays,
//! regexes, exceptions, recursion, TypeScript interfaces and `as`), and the
//! linked native binary runs with no JavaScript runtime on PATH.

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
        "press_quickjs_{}_{}_{}",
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
fn quickjs_javascript_runs_real_language_features_without_node() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("javascript");
    let sandbox = dir.join(".rho/javascript");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.js"),
        r#"export function add(a, b) { return a + b; }
const mul = (a, b) => a * b;
let counter = 0;
function bump() { counter += 1; return counter; }
function sumLoop(n) { let t = 0; for (let i = 1; i <= n; i++) t = t + i; return t; }
function checksum() {
  const words = ["alpha", "beta", "gamma"];
  return words.map((w) => w.length).reduce((a, b) => a + b, 0);
}
function caught() { try { throw new Error("x"); } catch (e) { return 7; } }
function vowels() { const s = "education"; return (s.match(/[aeiou]/g) || []).length; }
function fib(n) { return n <= 1 ? n : fib(n - 1) + fib(n - 2); }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ javascript \"true\" )\n\
         print(add(2, 3)@javascript)\n\
         print(mul(4, 5)@javascript)\n\
         print(bump()@javascript)\n\
         print(bump()@javascript)\n\
         print(bump()@javascript)\n\
         print(sumLoop(10)@javascript)\n\
         print(checksum()@javascript)\n\
         print(caught()@javascript)\n\
         print(vowels()@javascript)\n\
         print(fib(10)@javascript)\n",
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
        !ll.contains("src/backends/"),
        "press.ll references a native shim under src/backends/"
    );
    let run = run_without_language_runtime(&dir);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20", "1", "2", "3", "55", "14", "7", "5", "55"],
        "unexpected JavaScript output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quickjs_typescript_strips_types_and_runs_without_node() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("typescript");
    let sandbox = dir.join(".rho/typescript");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.ts"),
        r#"interface Pair { a: number; b: number; }
type Num = number;
export function add(a: number, b: number): number { return a + b; }
const mul = (a: number, b: number): number => a * b;
function area(p: Pair): Num { return p.a * p.b; }
function dims(): number {
  const p = { a: 6, b: 7 } as Pair;
  return area(p);
}
function sumSquares(): number {
  const xs = [3, 4, 5];
  return xs.reduce((s, x) => s + x * x, 0);
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ typescript \"true\" )\n\
         print(add(2, 3)@typescript)\n\
         print(mul(4, 5)@typescript)\n\
         print(dims()@typescript)\n\
         print(sumSquares()@typescript)\n",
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
        vec!["5", "20", "42", "50"],
        "unexpected TypeScript output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quickjs_native_extension_runs_without_node() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("javascript-ext");
    let package = dir.join(".rho/javascript/node_modules/demo-lib");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("package.json"),
        "{\"name\":\"demo-lib\",\"version\":\"1.0.0\",\"main\":\"index.js\"}\n",
    )
    .unwrap();
    std::fs::write(
        package.join("index.js"),
        r#"const native = globalThis.cext;
function add(a, b) { return a + b; }
function mul(a, b) { return native.mul(a, b); }
module.exports = { add, mul };
"#,
    )
    .unwrap();
    std::fs::write(
        package.join("cext.c"),
        r#"#include "quickjs.h"

#define countof(x) (sizeof(x) / sizeof((x)[0]))

static JSValue cext_mul(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    double a, b;
    (void)this_val;
    if (argc != 2 || JS_ToFloat64(ctx, &a, argv[0]) || JS_ToFloat64(ctx, &b, argv[1]))
        return JS_ThrowTypeError(ctx, "expected two numbers");
    return JS_NewFloat64(ctx, a * b);
}

static const JSCFunctionListEntry cext_funcs[] = {
    JS_CFUNC_DEF("mul", 2, cext_mul),
};

static int cext_init(JSContext *ctx, JSModuleDef *m) {
    return JS_SetModuleExportList(ctx, m, cext_funcs, countof(cext_funcs));
}

JSModuleDef *js_init_module_cext(JSContext *ctx, const char *module_name) {
    JSModuleDef *m = JS_NewCModule(ctx, module_name, cext_init);
    if (!m) return NULL;
    JS_AddModuleExportList(ctx, m, cext_funcs, countof(cext_funcs));
    return m;
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( demo-lib @ javascript \"true\" )\n\
         print(add(2, 3)@javascript)\n\
         print(mul(4, 5)@javascript)\n",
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
        "unexpected QuickJS extension output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
