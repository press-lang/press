#![cfg(unix)]
//! Guest ABI v1 lane proof (`docs/GUEST-ABI-V1.md`).
//!
//! Two halves:
//! 1. The fixed `press` import table and its named errors: unknown names,
//!    wrong signatures and unavailable `press:*` capability modules fail
//!    lowering with an error that names the import.
//! 2. A real C guest compiled to wasm32 that imports `press_make_handle`,
//!    `press_release`, `press_string`, `press_array` and `press_object`,
//!    lowered through `wasm_lower`, linked with press_rt into the native
//!    binary and run with `PATH=/nonexistent`.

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
        "press_guest_abi_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
}

fn has_clang() -> bool {
    ["clang-22", "clang-21", "clang-20", "clang-19", "clang"]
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

fn lower_error(wat: &str) -> press::wasm_lower::LowerError {
    let bytes = wat::parse_str(wat).expect("wat parse");
    let ctx = inkwell::context::Context::create();
    press::wasm_lower::lower_module(&ctx, &bytes, &press::wasm_lower::LowerOptions::default())
        .err()
        .expect("module must be rejected")
}

#[test]
fn unknown_guest_abi_import_is_a_named_error() {
    let err = lower_error(
        r#"(module (import "press" "press_teleport" (func (param i64) (result i64))))"#,
    );
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(
        err.message.contains("press.press_teleport"),
        "error must name the import: {err}"
    );
    assert!(
        err.message.contains("Guest ABI v1 provides"),
        "error must list the fixed table: {err}"
    );
    assert!(
        err.message.contains("press_make_handle"),
        "error must list provided imports: {err}"
    );
}

#[test]
fn guest_abi_import_with_wrong_signature_is_a_named_error() {
    let err =
        lower_error(r#"(module (import "press" "press_array" (func (param i64) (result i64))))"#);
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(err.message.contains("press.press_array"), "got: {err}");
    assert!(
        err.message.contains("expects (i32) -> (i64)"),
        "error must show the expected signature: {err}"
    );
}

#[test]
fn unknown_capability_is_a_named_error() {
    let err =
        lower_error(r#"(module (import "press:window" "teleport" (func (param i32) (result i32))))"#);
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(
        err.message.contains("press:window.teleport"),
        "error must name module and field: {err}"
    );
    assert!(
        err.message.contains("not provided by this build"),
        "error must say the capability is unavailable: {err}"
    );
}

#[test]
fn capability_import_with_wrong_signature_is_a_named_error() {
    let err =
        lower_error(r#"(module (import "press:window" "create" (func (param i32) (result i32))))"#);
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(err.message.contains("press:window.create"), "got: {err}");
    assert!(err.message.contains("expected"), "got: {err}");
}

#[test]
fn pointer_import_without_memory_is_a_named_error() {
    let err = lower_error(
        r#"(module (import "press" "press_string" (func (param i32 i32) (result i64))))"#,
    );
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(err.message.contains("press.press_string"), "got: {err}");
    assert!(err.message.contains("linear memory"), "got: {err}");
}

#[test]
fn c_guest_uses_guest_abi_handle_and_value_builders() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("c");
    let sandbox = dir.join(".rho/c");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.c"),
        r#"
__attribute__((import_module("press"), import_name("press_make_handle")))
extern long long press_make_handle(long long value);
__attribute__((import_module("press"), import_name("press_release")))
extern long long press_release(long long handle);
__attribute__((import_module("press"), import_name("press_string")))
extern long long press_string(int ptr, int len);
__attribute__((import_module("press"), import_name("press_array")))
extern long long press_array(int len);
__attribute__((import_module("press"), import_name("press_object")))
extern long long press_object(void);
__attribute__((import_module("press:window"), import_name("create")))
extern long long window_create(int width, int height);
__attribute__((import_module("press:window"), import_name("destroy")))
extern int window_destroy(long long window);
__attribute__((import_module("press:gpu"), import_name("create_context")))
extern long long gpu_create_context(long long window);
__attribute__((import_module("press:gpu"), import_name("destroy_context")))
extern int gpu_destroy_context(long long context);

static unsigned long long raw_bits(double v) {
  union { double d; unsigned long long u; } x;
  x.d = v;
  return x.u;
}
static unsigned long long tag_nibble(unsigned long long v) {
  return (v >> 48) & 0xfULL;
}
static unsigned long long payload(unsigned long long v) {
  return v & 0xffffffffffffULL;
}

double handles(double v) {
  unsigned long long h = (unsigned long long)press_make_handle((long long)raw_bits(v));
  unsigned long long t = tag_nibble(h);
  unsigned long long p = payload(h);
  long long r1 = press_release((long long)h);
  long long r2 = press_release((long long)h);
  return (t == 14ULL && p != 0ULL && r1 == 1 && r2 == 0) ? 1.0 : 0.0;
}

double strings(void) {
  const char *s = "hello";
  unsigned long long v = (unsigned long long)press_string((int)(long)s, 5);
  return (tag_nibble(v) == 12ULL && payload(v) != 0ULL) ? 1.0 : 0.0;
}

double arrays(void) {
  unsigned long long a = (unsigned long long)press_array(3);
  return (tag_nibble(a) == 13ULL && payload(a) != 0ULL) ? 1.0 : 0.0;
}

double objects(void) {
  unsigned long long o = (unsigned long long)press_object();
  return (tag_nibble(o) == 14ULL && payload(o) != 0ULL) ? 1.0 : 0.0;
}

double capabilities(void) {
  long long window = window_create(640, 480);
  long long context = gpu_create_context(window);
  int ok = window > 0 && context > 0
    && gpu_destroy_context(context) == 1
    && window_destroy(window) == 1
    && gpu_destroy_context(context) == 0
    && window_destroy(window) == 0
    && gpu_create_context(window) == 0;
  return ok ? 1.0 : 0.0;
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ c \"true\" )\n\
         print(handles(7)@c)\n\
         print(strings()@c)\n\
         print(arrays()@c)\n\
         print(objects()@c)\n\
         print(capabilities()@c)\n",
    )
    .unwrap();
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let build = Command::new(rho)
        .args(["build", "--json"])
        .current_dir(&dir)
        .env("PATH", &path)
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .env("PRESS_RHO_CACHE", test_cache_dir())
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(
        build.status.success(),
        "guest ABI C build failed: {combined}"
    );

    let ll = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(!ll.contains("press_bridge"), "host bridge referenced in IR");

    let run = Command::new(dir.join("press"))
        .env("PATH", "/nonexistent")
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary");
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stdout}{stderr}");
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        lines,
        vec!["1", "1", "1", "1", "1"],
        "unexpected output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn c_guest_calls_a_registered_press_callback() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("callback");
    let sandbox = dir.join(".rho/c");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.c"),
        r#"
__attribute__((import_module("press"), import_name("press_callback")))
extern long long press_callback(long long id, int args, int argc);

long long call_press_add(long long a, long long b) {
  unsigned long long args[2];
  args[0] = (unsigned long long)a;
  args[1] = (unsigned long long)b;
  /* FNV-1a("press_add"), shared with press::guest_abi::callback_id. */
  return press_callback(1983070797205487336LL, (int)(long)args, 2);
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ c \"true\" )\n\
         def (press_add(a, b))(a + b)\n\
         print(call_press_add(2, 3)@c)\n",
    )
    .unwrap();
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let build = Command::new(rho)
        .args(["build", "--json"])
        .current_dir(&dir)
        .env("PATH", &path)
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .env("PRESS_RHO_CACHE", test_cache_dir())
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(build.status.success(), "callback C build failed: {combined}");
    let ll = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(ll.contains("press_guest_register_callback_typed"));
    assert!(ll.contains("press_guest_callback"));
    let run = Command::new(dir.join("press"))
        .env("PATH", "/nonexistent")
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary");
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stdout}{stderr}");
    assert_eq!(stdout.trim(), "5", "unexpected callback output: {stdout}{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}
