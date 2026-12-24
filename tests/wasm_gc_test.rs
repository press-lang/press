//! GC lowering gates: structs, arrays, i31, casts/tests, ref.eq, and
//! data/element segment array initialisers. WAT comes from the `wat` crate;
//! the lowered object runs natively with `PATH=/nonexistent`.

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
        "press_wasm_gc_{}_{}_{}",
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

fn run_calls(tag: &str, wat: &str, calls: &[(&str, Vec<i32>)]) -> Vec<(u32, i64)> {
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
fn wasm_gc_structs_and_packed_fields() {
    let wat = r#"
(module
  (type $pt (struct (field i32) (field (mut i64))))
  (type $packed (struct (field (mut i8)) (field (mut i16)) (field (mut i32))))
  (func (export "point") (param i32 i64) (result i32)
    (local $p (ref $pt))
    (local.set $p (struct.new $pt (local.get 0) (local.get 1)))
    (struct.set $pt 1 (local.get $p) (i64.add (struct.get $pt 1 (local.get $p)) (i64.const 10)))
    (i32.wrap_i64
      (i64.add
        (i64.extend_i32_s (struct.get $pt 0 (local.get $p)))
        (struct.get $pt 1 (local.get $p)))))
  (func (export "packed") (param i32) (result i32)
    (local $p (ref $packed))
    (local.set $p (struct.new_default $packed))
    (struct.set $packed 0 (local.get $p) (local.get 0))
    (struct.set $packed 1 (local.get $p) (local.get 0))
    (struct.set $packed 2 (local.get $p) (local.get 0))
    (i32.add
      (i32.add
        (struct.get_s $packed 0 (local.get $p))
        (struct.get_u $packed 0 (local.get $p)))
      (i32.add
        (struct.get_s $packed 1 (local.get $p))
        (struct.get_u $packed 1 (local.get $p)))))
  (func (export "nullget") (result i32)
    (struct.get $pt 0 (ref.null $pt)))
)
"#;
    let r = run_calls(
        "gcstruct",
        wat,
        &[
            ("point", vec![5, 7]),
            ("packed", vec![0x180]),
            ("nullget", vec![]),
        ],
    );
    assert_eq!(r[0], (0, 22));
    // i8 0x80: get_s=-128, get_u=128; i16 0x180: get_s=384, get_u=384.
    assert_eq!(r[1], (0, 768));
    assert_ne!(r[2].0, 0, "struct.get on null must trap");
}

#[test]
fn wasm_gc_arrays_and_bounds() {
    let wat = r#"
(module
  (type $ai (array (mut i32)))
  (type $ab (array (mut i8)))
  (func (export "fill") (param i32 i32) (result i32)
    (local $a (ref $ai))
    (local.set $a (array.new $ai (local.get 1) (local.get 0)))
    (array.set $ai (local.get $a) (i32.const 1) (i32.add (local.get 1) (i32.const 5)))
    (array.fill $ai (local.get $a) (i32.const 2) (i32.const 9) (i32.const 1))
    (i32.add
      (i32.add
        (array.get $ai (local.get $a) (i32.const 0))
        (array.get $ai (local.get $a) (i32.const 1)))
      (i32.add
        (array.get $ai (local.get $a) (i32.const 2))
        (i32.add (array.len (local.get $a)) (i32.const 0)))))
  (func (export "fixed") (param i32) (result i32)
    (local $a (ref $ai))
    (local.set $a (array.new_fixed $ai 3 (local.get 0) (i32.const 2) (i32.const 3)))
    (i32.add
      (array.get $ai (local.get $a) (i32.const 0))
      (i32.add
        (array.get $ai (local.get $a) (i32.const 1))
        (array.get $ai (local.get $a) (i32.const 2)))))
  (func (export "copy") (result i32)
    (local $a (ref $ai))
    (local $b (ref $ai))
    (local.set $a (array.new_fixed $ai 3 (i32.const 1) (i32.const 2) (i32.const 3)))
    (local.set $b (array.new_default $ai (i32.const 3)))
    (array.copy $ai $ai (local.get $b) (i32.const 0) (local.get $a) (i32.const 1) (i32.const 2))
    (i32.add
      (array.get $ai (local.get $b) (i32.const 0))
      (i32.add
        (array.get $ai (local.get $b) (i32.const 1))
        (array.get $ai (local.get $b) (i32.const 2)))))
  (func (export "packed") (param i32) (result i32)
    (local $a (ref $ab))
    (local.set $a (array.new_default $ab (i32.const 2)))
    (array.set $ab (local.get $a) (i32.const 0) (local.get 0))
    (i32.add
      (array.get_s $ab (local.get $a) (i32.const 0))
      (array.get_u $ab (local.get $a) (i32.const 0))))
  (func (export "oob") (result i32)
    (local $a (ref $ai))
    (local.set $a (array.new_default $ai (i32.const 2)))
    (array.get $ai (local.get $a) (i32.const 2)))
)
"#;
    let r = run_calls(
        "gcarray",
        wat,
        &[
            ("fill", vec![3, 4]),
            ("fixed", vec![1]),
            ("copy", vec![]),
            ("packed", vec![0x80]),
            ("oob", vec![]),
        ],
    );
    // fill: array [4,9,9], sum 22 + len 3 = 25.
    assert_eq!(r[0], (0, 25));
    assert_eq!(r[1], (0, 6));
    // copy: b = [0,2,3] -> sum 5.
    assert_eq!(r[2], (0, 5));
    assert_eq!(r[3], (0, 0)); // -128 + 128 = 0
    assert_ne!(r[4].0, 0, "array.get out of bounds must trap");
}

#[test]
fn wasm_gc_i31_refeq_casts_subtyping() {
    let wat = r#"
(module
  (type $base (sub (struct (field i32))))
  (type $derived (sub $base (struct (field i32) (field i32))))
  (type $other (struct (field i32)))
  (func (export "i31s") (param i32) (result i32)
    (i31.get_s (ref.i31 (local.get 0))))
  (func (export "i31u") (param i32) (result i32)
    (i31.get_u (ref.i31 (local.get 0))))
  (func (export "req") (param i32) (result i32)
    (i32.add
      (ref.eq (ref.i31 (local.get 0)) (ref.i31 (local.get 0)))
      (i32.add
        (ref.eq (ref.i31 (local.get 0)) (ref.i31 (i32.const 9)))
        (i32.add
          (ref.eq (ref.null none) (ref.null none))
          (ref.eq (ref.null none) (ref.i31 (i32.const 0)))))))
  (func (export "test") (param i32) (result i32)
    (local $a anyref)
    (if (local.get 0)
      (then (local.set $a (struct.new $derived (i32.const 1) (i32.const 2))))
      (else (local.set $a (struct.new $other (i32.const 3)))))
    (i32.add
      (i32.add
        (ref.test (ref $base) (local.get $a))
        (i32.shl (ref.test (ref $derived) (local.get $a)) (i32.const 1)))
      (i32.add
        (i32.shl (ref.test (ref $other) (local.get $a)) (i32.const 2))
        (i32.shl (ref.test (ref $base) (ref.null $base)) (i32.const 3)))))
  (func (export "test_null") (param i32) (result i32)
    (local $a anyref)
    (if (local.get 0)
      (then (local.set $a (struct.new $other (i32.const 1)))))
    (i32.add
      (ref.test (ref null $base) (local.get $a))
      (i32.shl (ref.test (ref $base) (local.get $a)) (i32.const 1))))
  (func (export "cast_ok") (param i32) (result i32)
    (local $a anyref)
    (local.set $a (struct.new $derived (local.get 0) (i32.const 2)))
    (struct.get $base 0 (ref.cast (ref $base) (local.get $a))))
  (func (export "cast_bad") (result i32)
    (local $a anyref)
    (local.set $a (struct.new $other (i32.const 1)))
    (struct.get $base 0 (ref.cast (ref $base) (local.get $a))))
)
"#;
    let r = run_calls(
        "gccast",
        wat,
        &[
            ("i31s", vec![-5]),
            ("i31u", vec![-5]),
            ("req", vec![3]),
            ("test", vec![1]),
            ("test", vec![0]),
            ("test_null", vec![0]),
            ("test_null", vec![1]),
            ("cast_ok", vec![42]),
            ("cast_bad", vec![]),
        ],
    );
    assert_eq!(r[0], (0, -5));
    assert_eq!(r[1], (0, 0x7fff_fffb));
    // ref.eq same i31 =1, different i31 =0, null=null=1, null!=i31=0 -> 2.
    assert_eq!(r[2], (0, 2));
    // derived: test base=1, derived=1, other=0, nonnull null=0 -> 1 + 2 = 3.
    assert_eq!(r[3], (0, 3));
    // other: test base=0, derived=0, other=1, nonnull null=0 -> 4.
    assert_eq!(r[4], (0, 4));
    // null: nullable base=1, nonnull base=0 -> 1.
    assert_eq!(r[5], (0, 1));
    // other: nullable base=0 (struct type other not subtype base), nonnull 0 -> 0.
    assert_eq!(r[6], (0, 0));
    assert_eq!(r[7], (0, 42));
    assert_ne!(r[8].0, 0, "ref.cast failure must trap");
}

#[test]
fn wasm_gc_data_and_elem_arrays() {
    let wat = r#"
(module
  (type $bytes (array (mut i8)))
  (type $fs (array (mut funcref)))
  (data $d "\01\02\03\04")
  (elem $e func $f0 $f1)
  (func $f0 (result i32) (i32.const 1))
  (func $f1 (result i32) (i32.const 2))
  (func (export "fromdata") (result i32)
    (local $a (ref $bytes))
    (local.set $a (array.new_data $bytes $d (i32.const 1) (i32.const 3)))
    (i32.add
      (array.get_u $bytes (local.get $a) (i32.const 0))
      (i32.add
        (array.get_u $bytes (local.get $a) (i32.const 1))
        (array.get_u $bytes (local.get $a) (i32.const 2)))))
  (func (export "initdata") (result i32)
    (local $a (ref $bytes))
    (local.set $a (array.new_default $bytes (i32.const 4)))
    (array.init_data $bytes $d (local.get $a) (i32.const 1) (i32.const 0) (i32.const 2))
    (i32.add
      (array.get_u $bytes (local.get $a) (i32.const 0))
      (i32.add
        (array.get_u $bytes (local.get $a) (i32.const 1))
        (array.get_u $bytes (local.get $a) (i32.const 2)))))
  (func (export "fromelem") (result i32)
    (local $a (ref $fs))
    (local.set $a (array.new_elem $fs $e (i32.const 0) (i32.const 2)))
    (i32.add
      (array.len (local.get $a))
      (i32.shl
        (ref.is_null (array.get $fs (local.get $a) (i32.const 1)))
        (i32.const 4))))
)
"#;
    let r = run_calls(
        "gcseg",
        wat,
        &[("fromdata", vec![]), ("initdata", vec![]), ("fromelem", vec![])],
    );
    assert_eq!(r[0], (0, 9)); // 2+3+4
    assert_eq!(r[1], (0, 3)); // 1+2+0
    assert_eq!(r[2], (0, 2)); // len 2, element not null
}

#[test]
fn wasm_gc_boundary_sweep_reclaims_garbage_and_keeps_globals() {
    let wat = r#"
(module
  (type $a (array (mut i32)))
  (type $s (struct (field (mut (ref null $a)))))
  (type $ar (array (mut (ref null $a))))
  (global $gs (mut (ref null $s)) (ref.null $s))
  (global $gar (mut (ref null $ar)) (ref.null $ar))
  (func (export "alloc") (param i32) (result i32)
    (local $a (ref $a))
    (local.set $a (array.new_default $a (i32.const 100000)))
    (array.set $a (local.get $a) (i32.const 0) (local.get 0))
    (array.get $a (local.get $a) (i32.const 0)))
  (func (export "setg") (param i32) (result i32)
    (local $a (ref $a))
    (local $s (ref $s))
    (local.set $a (array.new $a (local.get 0) (i32.const 16)))
    (local.set $s (struct.new $s (local.get $a)))
    (global.set $gs (local.get $s))
    (array.get $a (local.get $a) (i32.const 1)))
  (func (export "getg") (result i32)
    (array.get $a
      (ref.as_non_null
        (struct.get $s 0 (ref.as_non_null (global.get $gs))))
      (i32.const 1)))
  (func (export "setar") (param i32) (result i32)
    (local $a (ref $a))
    (local $ar (ref $ar))
    (local.set $a (array.new $a (local.get 0) (i32.const 8)))
    (local.set $ar (array.new_fixed $ar 1 (local.get $a)))
    (global.set $gar (local.get $ar))
    (array.get $a (array.get $ar (local.get $ar) (i32.const 0)) (i32.const 1)))
  (func (export "getar") (result i32)
    (array.get $a
      (ref.as_non_null
        (array.get $ar (ref.as_non_null (global.get $gar)) (i32.const 0)))
      (i32.const 1)))
)
"#;
    let bytes = wat::parse_str(wat).expect("wat parse");
    let dir = temp_dir("gcsweep");
    let obj = dir.join("lowered.o");
    press::wasm_lower::lower_to_object(&bytes, &press::wasm_lower::LowerOptions::default(), &obj)
        .expect("lower gc sweep module");
    let harness_rs = r#"#![allow(non_camel_case_types, dead_code)]
use std::ffi::{CStr, c_char};
#[repr(C)]
struct FnEntry { name: *const c_char, f: usize }
#[repr(C)]
struct Shim { language: *const c_char, nfns: u32, _pad: u32, fns: *const FnEntry, _init: usize, _fini: usize }
type PressFn = unsafe extern "C" fn(*const u64, u32, *mut u64) -> u32;
extern "C" { fn press_shim_wasm_aot() -> *const Shim; }
fn call_export(name: &str, args: &[u64]) -> (u32, i64) {
    unsafe {
        let shim = press_shim_wasm_aot();
        let fns = std::slice::from_raw_parts((*shim).fns, (*shim).nfns as usize);
        for e in fns {
            if CStr::from_ptr(e.name).to_str().unwrap() == name {
                let f: PressFn = std::mem::transmute(e.f);
                let mut out: u64 = 0;
                let status = f(args.as_ptr(), args.len() as u32, &mut out as *mut u64);
                return (status, f64::from_bits(out) as i64);
            }
        }
        panic!("export {name} not found");
    }
}
fn rss_pages() -> u64 {
    std::fs::read_to_string("/proc/self/statm").ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        .unwrap_or(0)
}
fn main() {
    let r0 = call_export("setg", &[7]);
    let r1 = call_export("setar", &[9]);
    let r2 = call_export("alloc", &[1]);
    let before = rss_pages();
    for i in 0..350u64 {
        let (s, v) = call_export("alloc", &[i]);
        assert_eq!((s, v), (0, i as i64));
    }
    let after = rss_pages();
    let r3 = call_export("getg", &[]);
    let r4 = call_export("getar", &[]);
    println!("{} {} {} {} {} {} {} {} {} {} {} {}",
        r0.0, r0.1, r1.0, r1.1, r2.0, r2.1,
        r3.0, r3.1, r4.0, r4.1, before, after);
}
"#;
    let harness = dir.join("harness.rs");
    fs::write(&harness, harness_rs).expect("write harness");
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
        "gcsweep: harness compile failed:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let out = Command::new(&exe)
        .env("PATH", "/nonexistent")
        .output()
        .expect("run harness");
    assert!(
        out.status.success(),
        "gcsweep: harness failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let vals: Vec<i64> = stdout
        .split_whitespace()
        .map(|s| s.parse().expect("harness integer"))
        .collect();
    assert_eq!(vals.len(), 12, "stdout: {stdout}");
    assert_eq!(&vals[..2], &[0, 7], "setg/getg root");
    assert_eq!(&vals[2..4], &[0, 9], "setar/getar array-of-ref root");
    assert_eq!(&vals[4..6], &[0, 1], "alloc");
    assert_eq!(&vals[6..8], &[0, 7], "struct->array global after sweep");
    assert_eq!(&vals[8..10], &[0, 9], "array-of-ref global after sweep");
    let before = vals[10].max(0) as u64;
    let after = vals[11].max(0) as u64;
    if after > 0 {
        let delta = after.saturating_sub(before);
        assert!(
            delta < 12_000,
            "GC boundary sweep did not bound memory: RSS grew by {delta} pages \
             ({before} -> {after}); stdout: {stdout}"
        );
    }
}

#[test]
fn wasm_gc_br_on_cast() {
    let wat = r#"
(module
  (type $base (sub (struct (field i32))))
  (type $derived (sub $base (struct (field i32) (field i32))))
  (type $other (struct (field i32)))
  (func (export "broncast") (param i32) (result i32)
    (local $a anyref)
    (if (local.get 0)
      (then (local.set $a (struct.new $derived (i32.const 10) (i32.const 20))))
      (else (local.set $a (struct.new $other (i32.const 30)))))
    (block $fail (result i32)
      (block $ok (result (ref $base))
        (local.get $a)
        (br_on_cast $ok anyref (ref $base))
        (return (i32.const 7)))
      (struct.get $base 0)))
  (func (export "broncastfail") (param i32) (result i32)
    (local $a anyref)
    (if (local.get 0)
      (then (local.set $a (struct.new $derived (i32.const 10) (i32.const 20))))
      (else (local.set $a (struct.new $other (i32.const 30)))))
    (block $f (result i32)
      (block $nf (result anyref)
        (local.get $a)
        (br_on_cast_fail $nf anyref (ref $base))
        (return (struct.get $base 0)))
      (drop)
      (i32.const 7)))
)
"#;
    let r = run_calls(
        "gcbroncast",
        wat,
        &[
            ("broncast", vec![1]),
            ("broncast", vec![0]),
            ("broncastfail", vec![1]),
            ("broncastfail", vec![0]),
        ],
    );
    assert_eq!(r, vec![(0, 10), (0, 7), (0, 10), (0, 7)]);
}
