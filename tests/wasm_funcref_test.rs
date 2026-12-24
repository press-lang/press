//! Function-references lowering gates: typed `ref.func`/`ref.null`,
//! `call_ref`, `return_call_ref`, `ref.as_non_null`, `br_on_null` and
//! `br_on_non_null`. Modules come from WAT via the `wat` crate; the lowered
//! object runs natively with `PATH=/nonexistent`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Find `rustc` on PATH (or at `/usr/bin/rustc`): rustup installs it under
/// its own bin directory, not next to the test's working directory.
fn find_rustc() -> PathBuf {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let candidate = Path::new(dir).join("rustc");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let fallback = PathBuf::from("/usr/bin/rustc");
    assert!(
        fallback.is_file(),
        "rustc not found on PATH or at /usr/bin/rustc"
    );
    fallback
}

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "press_wasm_funcref_{}_{}_{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn harness_rs(calls: &[(&str, Vec<i32>)]) -> String {
    let mut body = String::new();
    for (name, args) in calls {
        let arr: Vec<String> = args.iter().map(|a| format!("{a}i64 as u64")).collect();
        body.push_str(&format!(
            "    {{ let (s, out) = call_export(\"{name}\", &[{}]); println!(\"{name} {{}} {{}}\", s, if s == 0 {{ f64::from_bits(out) as i64 }} else {{ -1 }}); }}\n",
            arr.join(", ")
        ));
    }
    format!(
        r#"#![allow(non_camel_case_types, dead_code)]
use std::ffi::{{CStr, c_char}};
#[repr(C)]
struct FnEntry {{ name: *const c_char, f: usize }}
#[repr(C)]
struct Shim {{ language: *const c_char, nfns: u32, _pad: u32, fns: *const FnEntry, _init: usize, _fini: usize }}
type PressFn = unsafe extern "C" fn(*const u64, u32, *mut u64) -> u32;
extern "C" {{ fn press_shim_wasm_aot() -> *const Shim; }}
fn call_export(name: &str, args: &[u64]) -> (u32, u64) {{
    unsafe {{
        let shim = press_shim_wasm_aot();
        let fns = std::slice::from_raw_parts((*shim).fns, (*shim).nfns as usize);
        for e in fns {{
            if CStr::from_ptr(e.name).to_str().unwrap() == name {{
                let f: PressFn = std::mem::transmute(e.f);
                let mut out: u64 = 0;
                let status = f(args.as_ptr(), args.len() as u32, &mut out as *mut u64);
                return (status, out);
            }}
        }}
        panic!("export {{name}} not found in descriptor");
    }}
}}
fn main() {{
{body}
}}
"#
    )
}

fn run_calls(tag: &str, wat: &str, calls: &[(&str, Vec<i32>)]) -> Vec<(u32, i32)> {
    let bytes = wat::parse_str(wat).unwrap_or_else(|e| panic!("{tag}: wat parse failed: {e}"));
    let dir = temp_dir(tag);
    let obj = dir.join("lowered.o");
    press::wasm_lower::lower_to_object(&bytes, &press::wasm_lower::LowerOptions::default(), &obj)
        .unwrap_or_else(|e| panic!("{tag}: lower failed: {e}"));
    let harness = dir.join("harness.rs");
    fs::write(&harness, harness_rs(calls)).expect("write harness");
    let exe = dir.join("harness");
    let rustc = find_rustc();
    let compiled = Command::new(&rustc)
        .args(["--edition", "2021", "-O", "-C", "relocation-model=static"])
        .arg(&harness)
        .arg("-o")
        .arg(&exe)
        .arg("-C")
        .arg(format!("link-arg={}", obj.display()))
        .output()
        .expect("run rustc");
    assert!(
        compiled.status.success(),
        "{tag}: harness compile failed:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let out = Command::new(&exe)
        .env("PATH", "/nonexistent")
        .output()
        .expect("run harness");
    assert!(
        out.status.success(),
        "{tag}: harness failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut results = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(parts.len(), 3, "bad harness line: {line}");
        results.push((
            parts[1].parse().expect("status"),
            parts[2].parse().expect("value"),
        ));
    }
    assert_eq!(results.len(), calls.len());
    results
}

#[test]
fn wasm_lower_call_ref_and_tail_ref() {
    let wat = r#"
(module
  (type $bin (func (param i32 i32) (result i32)))
  (type $inc (func (param i32) (result i32)))
  (func $add (type $bin) (i32.add (local.get 0) (local.get 1)))
  (func $sub (type $bin) (i32.sub (local.get 0) (local.get 1)))
  (func $inc (type $inc) (i32.add (local.get 0) (i32.const 1)))
  (elem declare func $add $sub $inc)
  (func (export "call") (param i32 i32 i32) (result i32)
    (local $f (ref null $bin))
    (local.set $f
      (if (result (ref null $bin)) (local.get 2)
        (then (ref.func $add))
        (else (ref.func $sub))))
    (call_ref $bin (local.get 0) (local.get 1) (ref.as_non_null (local.get $f))))
  (func (export "tail") (param i32) (result i32)
    (return_call_ref $inc (local.get 0) (ref.func $inc)))
)
"#;
    let r = run_calls(
        "callref",
        wat,
        &[
            ("call", vec![10, 3, 1]),
            ("call", vec![10, 3, 0]),
            ("tail", vec![41]),
        ],
    );
    assert_eq!(r, vec![(0, 13), (0, 7), (0, 42)]);
}

#[test]
fn wasm_lower_br_on_null_and_non_null() {
    let wat = r#"
(module
  (type $inc (func (param i32) (result i32)))
  (func $inc (type $inc) (i32.add (local.get 0) (i32.const 1)))
  (elem declare func $inc)
  (func (export "br_on_null") (param i32) (result i32)
    (local $f (ref null $inc))
    (local.set $f (ref.func $inc))
    (if (local.get 0)
      (then (local.set $f (ref.null $inc))))
    (block $null
      (local.get $f)
      (br_on_null $null)
      (local.set $f)
      (return (call_ref $inc (i32.const 41) (ref.as_non_null (local.get $f)))))
    (i32.const 7))
  (func (export "br_on_non_null") (param i32) (result i32)
    (local $f (ref null $inc))
    (local.set $f (ref.func $inc))
    (if (local.get 0)
      (then (local.set $f (ref.null $inc))))
    (block $nonnull (result (ref null $inc))
      (local.get $f)
      (br_on_non_null $nonnull)
      (return (i32.const 5)))
    (local.set $f)
    (call_ref $inc (i32.const 10) (ref.as_non_null (local.get $f))))
  (func (export "as_non_null") (param i32) (result i32)
    (local $f (ref null $inc))
    (local.set $f (ref.func $inc))
    (if (local.get 0)
      (then (local.set $f (ref.null $inc))))
    (call_ref $inc (i32.const 0) (ref.as_non_null (local.get $f))))
)
"#;
    let r = run_calls(
        "brnull",
        wat,
        &[
            ("br_on_null", vec![0]),
            ("br_on_null", vec![1]),
            ("br_on_non_null", vec![0]),
            ("br_on_non_null", vec![1]),
            ("as_non_null", vec![0]),
            ("as_non_null", vec![1]),
        ],
    );
    assert_eq!(r[0], (0, 42));
    assert_eq!(r[1], (0, 7));
    assert_eq!(r[2], (0, 11));
    assert_eq!(r[3], (0, 5));
    assert_eq!(r[4], (0, 1));
    assert_ne!(r[5].0, 0, "ref.as_non_null on null must trap");
}
