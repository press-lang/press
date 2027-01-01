#![cfg(unix)]
//! Guest ABI v1 lane proof (`press.wiki/Guest-ABI.md`).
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
        .args(["build", "--json", "--keep-intermediates"])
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
        .args(["build", "--json", "--keep-intermediates"])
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

// ---------------------------------------------------------------------------
// press:window capabilities (Rust guest crate fixtures only)
// ---------------------------------------------------------------------------

const WINDOW_FIXTURE_LIB: &str = r#"
use press_guest::*;

#[no_mangle]
pub extern "C" fn headless_probe() -> i32 {
    let Some(w) = Window::create(64, 64) else { return 1; };
    let mut failures = 0;
    let pixels = [0u8; 64 * 64 * 4];
    if w.present(&pixels, 64, 64) != NO_WINDOW { failures += 1; }
    if w.begin_drag() != NO_WINDOW { failures += 1; }
    if w.set_title("demo") != NO_WINDOW { failures += 1; }
    if w.set_cursor(CURSOR_DEFAULT) != NO_WINDOW { failures += 1; }
    if w.begin_resize(EDGE_RIGHT) != NO_WINDOW { failures += 1; }
    if w.set_click_through(true) != NO_WINDOW { failures += 1; }
    let rects = [[0i32, 0, 10, 10]];
    if w.set_hit_rects(&rects) != NO_WINDOW { failures += 1; }
    if w.set_ime_allowed(true) != NO_WINDOW { failures += 1; }
    if w.set_ime_area(0, 0, 10, 10) != NO_WINDOW { failures += 1; }
    let mut text = [0u8; 16];
    if w.get_text(&mut text) != NO_WINDOW { failures += 1; }
    let mut ev = [0i32; 5];
    if w.poll_code(&mut ev) != 0 { failures += 1; }
    if w.destroy() != 1 { failures += 1; }
    failures
}

#[no_mangle]
pub extern "C" fn pointer_probe() -> i32 {
    let Some(w) = Window::create(32, 32) else { return 1; };
    let mut failures = 0;
    if w.set_title("hello") != 0 { failures += 1; }
    let rects = [[1i32, 2, 3, 4], [5i32, 6, 7, 8]];
    if w.set_hit_rects(&rects) != 0 { failures += 1; }
    let mut text = [0u8; 8];
    let n = w.get_text(&mut text);
    if n != 2 || &text[..2] != b"hi" { failures += 1; }
    if w.close() != 0 { failures += 1; }
    failures
}
"#;

fn build_rust_wasm(name: &str, dep_press_guest: bool, lib_rs: &str) -> Vec<u8> {
    let dir = temp_project(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let dep = if dep_press_guest {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/press-guest");
        format!(
            "press-guest = {{ path = \"{}\" }}\n",
            path.display()
        )
    } else {
        String::new()
    };
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[workspace]\n[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\n{dep}"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("src/lib.rs"), lib_rs).unwrap();
    let target_dir = dir.join("target");
    let out = Command::new("cargo")
        .args(["build", "--release", "--target", "wasm32-unknown-unknown"])
        .arg("--manifest-path")
        .arg(dir.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .output()
        .expect("run cargo for Rust guest fixture");
    assert!(
        out.status.success(),
        "Rust guest build failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let wasm = target_dir
        .join(format!("wasm32-unknown-unknown/release/{name}.wasm"));
    let bytes = std::fs::read(&wasm).unwrap_or_else(|e| panic!("read {}: {e}", wasm.display()));
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

fn press_rt_archive() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/press-rt/Cargo.toml");
    let target_dir = test_cache_dir().join("press-rt-fixture");
    let out = Command::new("cargo")
        .args(["build", "--release", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_dir)
        .output()
        .expect("run cargo for press-rt");
    assert!(
        out.status.success(),
        "press-rt build failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    target_dir.join("release/libpress_rt.a")
}

/// Lower a Rust guest module with wasm_lower, link it with press-rt and run
/// one export. Returns `(success, stdout+stderr)`.
fn run_lowered_export(
    wasm: &[u8],
    export: &str,
    envs: &[(&str, &str)],
) -> (bool, String) {
    let dir = temp_project("window_run");
    let object = dir.join("guest.o");
    press::wasm_lower::lower_to_object(wasm, &press::wasm_lower::LowerOptions::default(), &object)
        .expect("lower guest");
    let archive = press_rt_archive();
    let harness = dir.join("harness.rs");
    std::fs::write(
        &harness,
        format!(
            r#"#![allow(non_camel_case_types, dead_code)]
use std::ffi::{{CStr, c_char}};
#[repr(C)]
struct FnEntry {{ name: *const c_char, f: usize }}
#[repr(C)]
struct Shim {{ language: *const c_char, nfns: u32, _pad: u32, fns: *const FnEntry, _init: usize, _fini: usize }}
type PressFn = unsafe extern "C" fn(*const u64, u32, *mut u64) -> u32;
extern "C" {{ fn press_shim_wasm_aot() -> *const Shim; }}
fn main() {{
    unsafe {{
        let shim = press_shim_wasm_aot();
        let fns = std::slice::from_raw_parts((*shim).fns, (*shim).nfns as usize);
        for e in fns {{
            if CStr::from_ptr(e.name).to_str().unwrap() == "{export}" {{
                let f: PressFn = std::mem::transmute(e.f);
                let mut out: u64 = 0;
                let status = f(std::ptr::null(), 0, &mut out as *mut u64);
                println!("status={{status}} result={{}}", out as i64);
                std::process::exit(if status == 0 {{ 0 }} else {{ 1 }});
            }}
        }}
        panic!("export not found");
    }}
}}
"#
        ),
    )
    .unwrap();
    let exe = dir.join("harness");
    let compiled = Command::new("rustc")
        .args(["--edition", "2021", "-C", "relocation-model=static"])
        .arg(&harness)
        .arg("-o")
        .arg(&exe)
        .arg("-C")
        .arg(format!("link-arg={}", object.display()))
        .arg("-C")
        .arg(format!("link-arg={}", archive.display()))
        .output()
        .expect("rustc harness");
    assert!(
        compiled.status.success(),
        "harness compile failed:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let mut cmd = Command::new(&exe);
    cmd.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let run = cmd.output().expect("run harness");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
    (run.status.success(), combined)
}

#[test]
fn rust_guest_window_imports_are_accepted_and_pointer_thunks_generated() {
    let wasm = build_rust_wasm("window_good", true, WINDOW_FIXTURE_LIB);
    let ctx = inkwell::context::Context::create();
    let module = press::wasm_lower::lower_module(&ctx, &wasm, &press::wasm_lower::LowerOptions::default())
        .expect("Rust guest with press:window imports must lower");
    let ir = module.print_to_string().to_string();
    for symbol in [
        "press_guest_window_create",
        "press_guest_window_destroy",
        "press_guest_window_present",
        "press_guest_window_poll",
        "press_guest_window_begin_drag",
        "press_guest_window_close",
        "press_guest_window_set_title",
        "press_guest_window_set_cursor",
        "press_guest_window_begin_resize",
        "press_guest_window_set_click_through",
        "press_guest_window_set_hit_rects",
        "press_guest_window_set_ime_allowed",
        "press_guest_window_set_ime_area",
        "press_guest_window_get_text",
    ] {
        assert!(ir.contains(symbol), "lowered IR must declare {symbol}");
    }
    // Five pointer-taking imports: present, poll, set_title, set_hit_rects,
    // get_text. Each thunk must translate its guest offset with a GEP.
    let translates = ir.matches("abi_ptr").count();
    assert!(
        translates >= 5,
        "expected at least 5 capability pointer translations, got {translates}"
    );
}

#[test]
fn rust_guest_window_bad_signature_is_a_named_error() {
    let source = r#"
#[link(wasm_import_module = "press:window")]
extern "C" { fn begin_resize(win: i64) -> i32; }
#[no_mangle]
pub extern "C" fn call_it(win: i64) -> i32 { unsafe { begin_resize(win) } }
"#;
    let wasm = build_rust_wasm("window_bad_sig", false, source);
    let ctx = inkwell::context::Context::create();
    let err = press::wasm_lower::lower_module(&ctx, &wasm, &press::wasm_lower::LowerOptions::default())
        .err()
        .expect("bad signature must be rejected");
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(err.message.contains("press:window.begin_resize"), "got: {err}");
    assert!(err.message.contains("expected"), "got: {err}");
}

#[test]
fn rust_guest_window_headless_fallback_returns_right_codes() {
    let wasm = build_rust_wasm("window_headless", true, WINDOW_FIXTURE_LIB);
    let (ok, out) = run_lowered_export(
        &wasm,
        "headless_probe",
        &[("PRESS_WINDOW", "/nonexistent/press-window")],
    );
    assert!(ok, "headless probe failed: {out}");
    assert!(
        out.lines().any(|l| l.contains("result=0")),
        "headless fallback returned wrong codes: {out}"
    );
}

#[test]
fn rust_guest_window_pointer_translation_reaches_host() {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = temp_project("fake_window_host");
    let host = dir.join("fake_press_window.py");
    std::fs::write(
        &host,
        r#"#!/usr/bin/env python3
import struct, sys

def rd(n):
    data = b''
    while len(data) < n:
        c = sys.stdin.buffer.read(n - len(data))
        if not c:
            sys.exit(0)
        data += c
    return data

def frame(p):
    sys.stdout.buffer.write(struct.pack('>I', len(p)) + p)
    sys.stdout.buffer.flush()

while True:
    n = struct.unpack('>I', rd(4))[0]
    p = rd(n)
    k = p[0]
    if k == 1:
        frame(bytes([0x81]) + struct.pack('>iq', 0, 1))
    elif k == 6:
        win, ln = struct.unpack('>qI', p[1:13])
        title = p[13:13 + ln]
        assert title == b'hello', title
        frame(bytes([0x80]) + struct.pack('>i', 0))
    elif k == 10:
        win, cnt = struct.unpack('>qI', p[1:13])
        vals = struct.unpack('>8i', p[13:13 + 32])
        assert cnt == 2 and vals == (1, 2, 3, 4, 5, 6, 7, 8), (cnt, vals)
        frame(bytes([0x80]) + struct.pack('>i', 0))
    elif k == 13:
        frame(bytes([0x83]) + struct.pack('>iI', 0, 2) + b'hi')
    elif k == 5 or k == 14:
        frame(bytes([0x80]) + struct.pack('>i', 0))
        break
    else:
        frame(bytes([0x80]) + struct.pack('>i', 0))
"#,
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&host).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&host, perms).unwrap();
    }
    let wasm = build_rust_wasm("window_pointer", true, WINDOW_FIXTURE_LIB);
    let (ok, out) = run_lowered_export(
        &wasm,
        "pointer_probe",
        &[("PRESS_WINDOW", host.to_str().unwrap())],
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ok, "pointer probe failed: {out}");
    assert!(
        out.lines().any(|l| l.contains("result=0")),
        "pointer translation did not reach the host: {out}"
    );
}
