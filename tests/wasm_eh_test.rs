//! Exception-handling lowering gates: legacy `rethrow` and the new
//! `try_table` / `throw_ref` proposal (plus `exnref` values).
//!
//! Modules are assembled from WAT with the `wat` crate so the tests do not
//! depend on the host `wat2wasm` version. Each test lowers the module to an
//! object, links a small native harness against the press shim ABI, and runs
//! it with `PATH=/nonexistent` (no host runtime).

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
        "press_wasm_eh_{}_{}_{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn harness_rs(calls: &[(&str, i32)]) -> String {
    let mut body = String::new();
    for (name, arg) in calls {
        body.push_str(&format!(
            "    {{ let (s, out) = call_export(\"{name}\", &[{arg}i64 as u64]); println!(\"{name} {{}} {{}}\", s, if s == 0 {{ f64::from_bits(out) as i64 }} else {{ -1 }}); }}\n"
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

/// Lower `wat` and run the listed `(export, i32 arg)` calls. Returns one
/// `(status, value)` pair per call.
fn run_calls(tag: &str, wat: &str, calls: &[(&str, i32)]) -> Vec<(u32, i32)> {
    let bytes = wat::parse_str(wat).unwrap_or_else(|e| panic!("{tag}: wat parse failed: {e}"));
    let dir = temp_dir(tag);
    let obj = dir.join("lowered.o");
    press::wasm_lower::lower_to_object(
        &bytes,
        &press::wasm_lower::LowerOptions::default(),
        &obj,
    )
    .unwrap_or_else(|e| panic!("{tag}: lower failed: {e}"));
    let rs = harness_rs(calls);
    let harness = dir.join("harness.rs");
    fs::write(&harness, rs).expect("write harness");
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
        results.push((parts[1].parse().expect("status"), parts[2].parse().expect("value")));
    }
    assert_eq!(results.len(), calls.len());
    results
}

#[test]
fn wasm_lower_legacy_rethrow() {
    let wat = r#"
(module
  (tag $e (param i32))
  (func (export "rethrow") (param i32) (result i32)
    (block $out (result i32)
      try (result i32)
        try (result i32)
          block $skip
            local.get 0
            i32.eqz
            br_if $skip
            i32.const 7
            throw $e
          end
          i32.const 0
        catch $e
          drop
          rethrow 0
        end
      catch $e
        i32.const 100
        i32.add
      end
    ))
  (func (export "plain") (param i32) (result i32)
    try (result i32)
      local.get 0
    catch $e
      i32.const 1
      i32.add
    end)
)
"#;
    // rethrow(1): inner catch rethrows 7 -> outer catch adds 100 = 107.
    // rethrow(0): no throw -> 0.
    // plain(5): no throw -> 5.
    let r = run_calls("rethrow", wat, &[("rethrow", 1), ("rethrow", 0), ("plain", 5)]);
    assert_eq!(r, vec![(0, 107), (0, 0), (0, 5)]);
}

#[test]
fn wasm_lower_try_table_catch() {
    let wat = r#"
(module
  (tag $e (param i32))
  (tag $f (param i64))
  (tag $g (param i32))
  (func (export "catch") (param i32) (result i32)
    (block $h (result i32)
      (try_table (result i32) (catch $e $h)
        (if (local.get 0)
          (then (throw $e (i32.const 42))))
        (i32.const 1))
      (i32.add (i32.const 100)))
  )
  (func (export "catch_all") (param i32) (result i32)
    (local $r i32)
    (block $h
      (try_table (result i32) (catch_all $h)
        (if (local.get 0)
          (then (throw $f (i64.const 9))))
        (i32.const 3))
      (local.set $r)
      (return (i32.add (local.get $r) (i32.const 200))))
    (i32.const 77)
  )
  (func (export "nested") (param i32) (result i32)
    (block $outer (result i32)
      (try_table (result i32) (catch $e $outer)
        (block $inner (result i32)
          (try_table (result i32) (catch $g $inner)
            (if (local.get 0)
              (then (throw $e (i32.const 11))))
            (i32.const 2))
          (i32.add (i32.const 10))))
      (i32.add (i32.const 1000)))
  )
)
"#;
    let r = run_calls(
        "trytable",
        wat,
        &[
            ("catch", 1),
            ("catch", 0),
            ("catch_all", 1),
            ("catch_all", 0),
            ("nested", 1),
            ("nested", 0),
        ],
    );
    assert_eq!(
        r,
        vec![
            (0, 42),
            (0, 101),
            (0, 77),
            (0, 203),
            (0, 11),
            (0, 1012),
        ]
    );
}

#[test]
fn wasm_lower_try_table_catch_ref_throw_ref() {
    let wat = r#"
(module
  (tag $e (param i32))
  (func $reraise (param exnref)
    (throw_ref (local.get 0)))
  (func (export "roundtrip") (param i32) (result i32)
    (local $x exnref)
    (block $h (result exnref)
      (try_table (result i32) (catch_all_ref $h)
        (if (local.get 0)
          (then (throw $e (i32.const 5))))
        (i32.const 0))
      (drop)
      (return (i32.const 99)))
    (local.set $x)
    (block $out (result i32)
      (try_table (result i32) (catch $e $out)
        (call $reraise (local.get $x))
        (i32.const 7))
      (return (i32.const 55)))
    (i32.add (i32.const 100)))
  (func (export "null_throw_ref") (result i32)
    (throw_ref (ref.null exn)))
  (func (export "unhandled") (result i32)
    (throw $e (i32.const 1)))
)
"#;
    let r = run_calls(
        "trytable_ref",
        wat,
        &[("roundtrip", 1), ("roundtrip", 0), ("null_throw_ref", 0), ("unhandled", 0)],
    );
    // param 1: 5 caught as exnref, rethrown, caught again -> 5 + 100 = 105.
    // param 0: returns 99.
    // null throw_ref traps; unhandled throw traps (non-zero status).
    assert_eq!(r[0], (0, 105));
    assert_eq!(r[1], (0, 99));
    assert_ne!(r[2].0, 0, "null throw_ref must trap");
    assert_ne!(r[3].0, 0, "unhandled throw must trap");
}
