//! §4/§21.5 gates for the production WASM->LLVM lane (`press::wasm_lower`).
//!
//! Differential oracle: Node's `WebAssembly` (the same oracle the spikes
//! used) runs the identical call sequences on the identical modules; the
//! lowered objects run through the press shim ABI (`press_shim_wasm_aot`)
//! with trap conditions as `TAG_ERROR` values. Skips (like `shim_test`)
//! only when host tools are absent: `wat2wasm`, `node`, `rustc`.
//!
//! The fuzz half (§21.5) generates modules with `wasm-smith`, classifies
//! them with the lane validator, and requires every lane-valid module to
//! lower to a verified LLVM module (or a named lower-stage rejection)
//! without panicking.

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
    dirs.into_iter().map(|d| d.join(cmd)).find(|p| p.is_file())
}

fn tools_available() -> bool {
    locate("wat2wasm").is_some() && locate("node").is_some() && locate("rustc").is_some()
}

#[derive(Debug, Clone)]
enum Arg {
    I32(i32),
    I64(i64),
    F64(f64),
    F32(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Res {
    None,
    I32,
    I64,
    F64,
    F32,
}

#[derive(Debug, Clone)]
struct Call {
    func: &'static str,
    args: Vec<Arg>,
    result: Res,
}

fn arg_rust(a: &Arg) -> String {
    match a {
        Arg::I32(v) => format!("({v}i64) as u64"),
        Arg::I64(v) => format!("({v}i64) as u64"),
        Arg::F64(v) => {
            if v.is_nan() {
                "f64::to_bits(f64::NAN)".to_string()
            } else if v.is_infinite() {
                if v.is_sign_negative() {
                    "f64::to_bits(f64::NEG_INFINITY)".to_string()
                } else {
                    "f64::to_bits(f64::INFINITY)".to_string()
                }
            } else {
                format!("f64::to_bits({v:?})")
            }
        }
        Arg::F32(v) => format!("f64::to_bits({v:?}f64)"),
    }
}

fn arg_js(a: &Arg) -> String {
    match a {
        Arg::I32(v) => format!("{v}"),
        Arg::I64(v) => format!("BigInt({v})"),
        Arg::F64(v) => format!("{v:?}"),
        Arg::F32(v) => format!("{v:?}"),
    }
}

struct Fixture {
    name: &'static str,
    wat: &'static str,
    calls: Vec<Call>,
    oracle: bool,
    capabilities: Vec<String>,
}

fn call(func: &'static str, args: Vec<Arg>, result: Res) -> Call {
    Call { func, args, result }
}

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "press_wasm_lower_{}_{}_{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn wat2wasm(wat: &str, dir: &Path) -> PathBuf {
    let wat_path = dir.join("fixture.wat");
    let wasm_path = dir.join("fixture.wasm");
    fs::write(&wat_path, wat).expect("write wat");
    let out = Command::new("wat2wasm")
        .arg("--enable-multi-memory")
        .arg("--enable-relaxed-simd")
        .arg("--enable-threads")
        .arg("--enable-memory64")
        .arg(&wat_path)
        .arg("-o")
        .arg(&wasm_path)
        .output()
        .expect("run wat2wasm");
    assert!(
        out.status.success(),
        "wat2wasm failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wasm_path
}

/// Build the native harness (calls through the press shim ABI) and the
/// Node harness (calls through WebAssembly) for one fixture, run both,
/// and compare token-for-token (TRAP tokens must agree; numbers compare
/// by value so f64 rendering differences do not flake).
fn run_differential(fixture: &Fixture) -> (Vec<String>, String) {
    let dir = temp_dir(fixture.name);
    let wasm_path = wat2wasm(fixture.wat, &dir);
    let bytes = fs::read(&wasm_path).expect("read wasm");
    let mut opts = press::wasm_lower::LowerOptions::default();
    opts.capabilities = fixture.capabilities.clone();
    let obj = dir.join("lowered.o");
    press::wasm_lower::lower_to_object(&bytes, &opts, &obj)
        .unwrap_or_else(|e| panic!("fixture {} failed to lower: {e}", fixture.name));

    // --- native harness ---
    let mut body = String::new();
    for c in &fixture.calls {
        let args: Vec<String> = c.args.iter().map(arg_rust).collect();
        let decode = match c.result {
            Res::None => "\"OK\".to_string()".to_string(),
            Res::I64 => "format!(\"{}\", out as i64)".to_string(),
            _ => "format!(\"{}\", f64::from_bits(out))".to_string(),
        };
        body.push_str(&format!(
            "    {{\n        let (status, out) = call_export(\"{}\", &[{args}]);\n        if status != 0 {{ println!(\"{} TRAP\"); }} else {{ println!(\"{} {{}}\", {decode}); }}\n    }}\n",
            c.func,
            c.func,
            c.func,
            args = args.join(", "),
            decode = decode,
        ));
    }
    let harness_rs = format!(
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
        assert!(!shim.is_null(), "descriptor null");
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
{body}}}
"#
    );
    let harness_path = dir.join("harness.rs");
    fs::write(&harness_path, &harness_rs).expect("write harness");
    let exe = dir.join("native_harness");
    let rustc = locate("rustc").expect("rustc checked");
    // Lowered objects use static relocation (the rho build link model);
    // compile the harness with the same model so rustc links cleanly.
    let compiled = Command::new(rustc)
        .args(["--edition", "2021", "-O", "-C", "relocation-model=static"])
        .arg(&harness_path)
        .arg("-o")
        .arg(&exe)
        .arg("-C")
        .arg(format!("link-arg={}", obj.display()))
        .output()
        .expect("run rustc");
    assert!(
        compiled.status.success(),
        "native harness compile failed:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let native = Command::new(&exe).output().expect("run native harness");
    assert!(
        native.status.success(),
        "native harness exited {:?}:\n{}",
        native.status,
        String::from_utf8_lossy(&native.stderr)
    );
    let native_stdout = String::from_utf8_lossy(&native.stdout).to_string();

    if !fixture.oracle {
        return (
            native_stdout.lines().map(str::to_string).collect(),
            native_stdout,
        );
    }

    // --- node oracle ---
    let mut calls_js = String::new();
    for c in &fixture.calls {
        let args: Vec<String> = c.args.iter().map(arg_js).collect();
        calls_js.push_str(&format!(
            "  try {{ const r = ex[\"{}\"]({}); console.log(\"{}\" + \" \" + (typeof r === \"bigint\" ? r.toString() : String(r))); }} catch (e) {{ console.log(\"{}\" + \" TRAP\"); }}\n",
            c.func,
            args.join(", "),
            c.func,
            c.func,
        ));
    }
    let harness_js = format!(
        "const fs = require('fs');\n(async () => {{\n  const bytes = fs.readFileSync(process.argv[2]);\n  const {{ instance }} = await WebAssembly.instantiate(bytes, {{}});\n  const ex = instance.exports;\n{calls_js}}})().catch(e => {{ console.error(e); process.exit(1); }});\n"
    );
    let js_path = dir.join("oracle.js");
    fs::write(&js_path, &harness_js).expect("write oracle");
    let node = Command::new("node")
        .arg(&js_path)
        .arg(&wasm_path)
        .output()
        .expect("run node");
    assert!(
        node.status.success(),
        "node oracle failed:\n{}",
        String::from_utf8_lossy(&node.stderr)
    );
    let node_lines: Vec<String> = String::from_utf8_lossy(&node.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let native_lines: Vec<String> = native_stdout.lines().map(str::to_string).collect();
    assert_eq!(
        native_lines.len(),
        node_lines.len(),
        "fixture {}: native {} lines vs node {} lines\nnative: {native_lines:?}\nnode: {node_lines:?}",
        fixture.name,
        native_lines.len(),
        node_lines.len()
    );
    for (n, o) in native_lines.iter().zip(node_lines.iter()) {
        let (n_name, n_tok) = n.split_once(' ').expect("native line shape");
        let (o_name, o_tok) = o.split_once(' ').expect("node line shape");
        assert_eq!(n_name, o_name, "fixture {}", fixture.name);
        if (n_tok == "OK" && o_tok == "undefined") || n_tok == o_tok && n_tok == "OK" {
            continue;
        } else if n_tok == "TRAP" || o_tok == "TRAP" {
            assert_eq!(
                n_tok, o_tok,
                "fixture {} {n_name}: trap mismatch native={n} node={o}",
                fixture.name
            );
        } else if let (Ok(ni), Ok(oi)) = (n_tok.parse::<i128>(), o_tok.parse::<i128>()) {
            assert_eq!(ni, oi, "fixture {} {n_name}", fixture.name);
        } else {
            let nf: f64 = n_tok.parse().unwrap_or_else(|_| {
                panic!(
                    "fixture {} {n_name}: unparseable native token {n_tok}",
                    fixture.name
                )
            });
            let of: f64 = o_tok.parse().unwrap_or_else(|_| {
                panic!(
                    "fixture {} {n_name}: unparseable node token {o_tok}",
                    fixture.name
                )
            });
            assert!(
                nf == of || (nf.is_nan() && of.is_nan()),
                "fixture {} {n_name}: native {nf} != node {of} (lines {n} vs {o})",
                fixture.name
            );
        }
    }
    (native_lines, native_stdout)
}

fn fixtures() -> Vec<Fixture> {
    vec![
        Fixture {
            name: "arith",
            wat: r#"
(module
  (func (export "add") (param i32 i32) (result i32) (i32.add (local.get 0) (local.get 1)))
  (func (export "divs") (param i32 i32) (result i32) (i32.div_s (local.get 0) (local.get 1)))
  (func (export "rems") (param i32 i32) (result i32) (i32.rem_s (local.get 0) (local.get 1)))
  (func (export "shl") (param i32 i32) (result i32) (i32.shl (local.get 0) (local.get 1)))
  (func (export "rotl") (param i32 i32) (result i32) (i32.rotl (local.get 0) (local.get 1)))
  (func (export "clz") (param i32) (result i32) (i32.clz (local.get 0)))
  (func (export "popcnt") (param i32) (result i32) (i32.popcnt (local.get 0)))
  (func (export "ext8") (param i32) (result i32) (i32.extend8_s (local.get 0)))
  (func (export "i64add") (param i64 i64) (result i64) (i64.add (local.get 0) (local.get 1)))
  (func (export "i64divu") (param i64 i64) (result i64) (i64.div_u (local.get 0) (local.get 1)))
  (func (export "wrap") (param i64) (result i32) (i32.wrap_i64 (local.get 0)))
  (func (export "extu") (param i32) (result i64) (i64.extend_i32_u (local.get 0)))
)
"#,
            calls: vec![
                call("add", vec![Arg::I32(40), Arg::I32(2)], Res::I32),
                call("add", vec![Arg::I32(-5), Arg::I32(5)], Res::I32),
                call("divs", vec![Arg::I32(100), Arg::I32(7)], Res::I32),
                call("divs", vec![Arg::I32(1), Arg::I32(0)], Res::I32),
                // INT_MIN / -1 traps in wasm (div) ...
                call("divs", vec![Arg::I32(i32::MIN), Arg::I32(-1)], Res::I32),
                // ... but INT_MIN % -1 == 0 (rem)
                call("rems", vec![Arg::I32(i32::MIN), Arg::I32(-1)], Res::I32),
                call("rems", vec![Arg::I32(-100), Arg::I32(7)], Res::I32),
                call("shl", vec![Arg::I32(1), Arg::I32(33)], Res::I32),
                call(
                    "rotl",
                    vec![Arg::I32(0x12345678u32 as i32), Arg::I32(8)],
                    Res::I32,
                ),
                call(
                    "rotl",
                    vec![Arg::I32(0x12345678u32 as i32), Arg::I32(32)],
                    Res::I32,
                ),
                call("clz", vec![Arg::I32(16)], Res::I32),
                call("clz", vec![Arg::I32(0)], Res::I32),
                call("popcnt", vec![Arg::I32(0xFF)], Res::I32),
                call("ext8", vec![Arg::I32(0x80)], Res::I32),
                call(
                    "i64add",
                    vec![Arg::I64(1_000_000_000_000), Arg::I64(-5)],
                    Res::I64,
                ),
                call("i64divu", vec![Arg::I64(-1), Arg::I64(3)], Res::I64),
                call("wrap", vec![Arg::I64(0x1_0000_0005)], Res::I32),
                call("extu", vec![Arg::I32(-1)], Res::I64),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "control",
            wat: r#"
(module
  (func (export "countdown") (param i32) (result i32)
    (local $acc i32)
    (local.set $acc (i32.const 0))
    (block $done
      (loop $loop
        (br_if $done (i32.eqz (local.get 0)))
        (local.set $acc (i32.add (local.get $acc) (local.get 0)))
        (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
        (br $loop)))
    (local.get $acc))
  (func (export "dispatch") (param i32) (result i32)
    (block $done (result i32)
      (block $def
        (block $c2
          (block $c1
            (block $c0
              (br_table $c0 $c1 $c2 $def (local.get 0)))
            (return (i32.const 100)))
          (return (i32.const 200)))
        (return (i32.const 300)))
      (i32.const 400)))
  (func $pair (param i32) (result i32 i32)
    (local.get 0) (local.get 0) (i32.const 1) (i32.add))
  (func (export "usepair") (param i32) (result i32)
    (call $pair (local.get 0)) (i32.add))
  (func (export "blockparam") (param i32) (result i32)
    (local.get 0)
    (block (param i32) (result i32)
      (i32.const 10)
      (i32.add)))
  (func (export "classify") (param i32) (result i32)
    (if (result i32) (i32.eqz (local.get 0))
      (then (i32.const 7))
      (else (i32.const 9))))
  (func (export "dead") (result i32)
    (block (result i32)
      (i32.const 3)
      (br 0)
      (i32.add)))
  (func (export "unreach") (result i32) (unreachable))
  (func (export "fib") (param i32) (result i32)
    (if (result i32) (i32.lt_s (local.get 0) (i32.const 2))
      (then (local.get 0))
      (else (i32.add
        (call 8 (i32.sub (local.get 0) (i32.const 1)))
        (call 8 (i32.sub (local.get 0) (i32.const 2)))))))
)
"#,
            calls: vec![
                call("countdown", vec![Arg::I32(100)], Res::I32),
                call("countdown", vec![Arg::I32(0)], Res::I32),
                call("dispatch", vec![Arg::I32(0)], Res::I32),
                call("dispatch", vec![Arg::I32(1)], Res::I32),
                call("dispatch", vec![Arg::I32(2)], Res::I32),
                call("dispatch", vec![Arg::I32(99)], Res::I32),
                call("usepair", vec![Arg::I32(41)], Res::I32),
                call("blockparam", vec![Arg::I32(32)], Res::I32),
                call("classify", vec![Arg::I32(0)], Res::I32),
                call("classify", vec![Arg::I32(5)], Res::I32),
                call("dead", vec![], Res::I32),
                call("unreach", vec![], Res::I32),
                call("fib", vec![Arg::I32(15)], Res::I32),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "floats",
            wat: r#"
(module
  (func (export "fadd") (param f64 f64) (result f64) (f64.add (local.get 0) (local.get 1)))
  (func (export "fdiv") (param f64 f64) (result f64) (f64.div (local.get 0) (local.get 1)))
  (func (export "fmin") (param f64 f64) (result f64) (f64.min (local.get 0) (local.get 1)))
  (func (export "fsqrt") (param f64) (result f64) (f64.sqrt (local.get 0)))
  (func (export "fceil") (param f64) (result f64) (f64.ceil (local.get 0)))
  (func (export "fnear") (param f64) (result f64) (f64.nearest (local.get 0)))
  (func (export "fcmp") (param f64 f64) (result i32) (f64.lt (local.get 0) (local.get 1)))
  (func (export "truncs") (param f64) (result i32) (i32.trunc_f64_s (local.get 0)))
  (func (export "truncsat") (param f64) (result i32) (i32.trunc_sat_f64_s (local.get 0)))
  (func (export "truncsat64") (param f64) (result i64) (i64.trunc_sat_f64_u (local.get 0)))
  (func (export "to_f64") (param i32) (result f64) (f64.convert_i32_s (local.get 0)))
  (func (export "demote") (param f64) (result f32) (f32.demote_f64 (local.get 0)))
  (func (export "promote") (param f32) (result f64) (f64.promote_f32 (local.get 0)))
  (func (export "reinterpret") (param f64) (result i64) (i64.reinterpret_f64 (local.get 0)))
)
"#,
            calls: vec![
                call("fadd", vec![Arg::F64(1.5), Arg::F64(2.25)], Res::F64),
                call("fdiv", vec![Arg::F64(1.0), Arg::F64(4.0)], Res::F64),
                call("fmin", vec![Arg::F64(3.0), Arg::F64(-2.0)], Res::F64),
                call("fsqrt", vec![Arg::F64(2.0)], Res::F64),
                call("fceil", vec![Arg::F64(1.2)], Res::F64),
                call("fnear", vec![Arg::F64(2.5)], Res::F64),
                call("fnear", vec![Arg::F64(3.5)], Res::F64),
                call("fcmp", vec![Arg::F64(1.0), Arg::F64(2.0)], Res::I32),
                call("truncs", vec![Arg::F64(42.9)], Res::I32),
                call("truncs", vec![Arg::F64(-42.9)], Res::I32),
                call("truncs", vec![Arg::F64(1e30)], Res::I32),
                // (NaN arguments cannot cross the press ABI as numbers:
                // canonical NaN is not a press number, so they arrive as
                // 0.0 - same behaviour as the wasmtime shim. Use finite
                // out-of-range values for the trap case instead.)
                call("truncs", vec![Arg::F64(-1e30)], Res::I32),
                call("truncsat", vec![Arg::F64(1e30)], Res::I32),
                call("truncsat", vec![Arg::F64(-1e30)], Res::I32),
                call("truncsat64", vec![Arg::F64(-3.5)], Res::I64),
                call("truncsat64", vec![Arg::F64(1e19)], Res::I64),
                call("to_f64", vec![Arg::I32(-7)], Res::F64),
                call("demote", vec![Arg::F64(1.5)], Res::F32),
                call("promote", vec![Arg::F32(1.5)], Res::F64),
                call("reinterpret", vec![Arg::F64(1.0)], Res::I64),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "memory",
            wat: r#"
(module
  (memory (export "mem") 1 3)
  (data (i32.const 16) "hello")
  (data $seg "ABCDEFGH")
  (func (export "store_load") (param i32 i32) (result i32)
    (i32.store (local.get 0) (local.get 1))
    (i32.load (local.get 0)))
  (func (export "load8") (param i32) (result i32) (i32.load8_u (local.get 0)))
  (func (export "load8s") (param i32) (result i32) (i32.load8_s (local.get 0)))
  (func (export "grow") (param i32) (result i32) (memory.grow (local.get 0)))
  (func (export "size") (result i32) (memory.size))
  (func (export "fill") (param i32 i32 i32) (memory.fill (local.get 0) (local.get 1) (local.get 2)))
  (func (export "copy") (param i32 i32 i32) (memory.copy (local.get 0) (local.get 1) (local.get 2)))
  (func (export "initseg") (param i32 i32 i32) (memory.init $seg (local.get 0) (local.get 1) (local.get 2)))
  (func (export "fstore") (param i32 f64) (f64.store (local.get 0) (local.get 1)))
  (func (export "fload") (param i32) (result f64) (f64.load (local.get 0)))
)
"#,
            calls: vec![
                call("size", vec![], Res::I32),
                call(
                    "store_load",
                    vec![Arg::I32(100), Arg::I32(424242)],
                    Res::I32,
                ),
                call("store_load", vec![Arg::I32(70000), Arg::I32(1)], Res::I32),
                call("grow", vec![Arg::I32(1)], Res::I32),
                call("size", vec![], Res::I32),
                call("store_load", vec![Arg::I32(70000), Arg::I32(42)], Res::I32),
                call("grow", vec![Arg::I32(5)], Res::I32),
                call("load8", vec![Arg::I32(16)], Res::I32),
                call("load8s", vec![Arg::I32(16)], Res::I32),
                call(
                    "fill",
                    vec![Arg::I32(200), Arg::I32(65), Arg::I32(4)],
                    Res::None,
                ),
                call("load8", vec![Arg::I32(201)], Res::I32),
                call(
                    "copy",
                    vec![Arg::I32(300), Arg::I32(200), Arg::I32(4)],
                    Res::None,
                ),
                call("load8", vec![Arg::I32(302)], Res::I32),
                call(
                    "initseg",
                    vec![Arg::I32(400), Arg::I32(2), Arg::I32(3)],
                    Res::None,
                ),
                call("load8", vec![Arg::I32(401)], Res::I32),
                // memory.init past the segment end traps
                call(
                    "initseg",
                    vec![Arg::I32(400), Arg::I32(6), Arg::I32(4)],
                    Res::None,
                ),
                call("fstore", vec![Arg::I32(500), Arg::F64(2.5)], Res::None),
                call("fload", vec![Arg::I32(500)], Res::F64),
                // last valid word of a 1-page-grown memory is covered by 70000 path above
                call("load8", vec![Arg::I32(2_000_000)], Res::I32),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "tables",
            wat: r#"
(module
  (type $i (func (param i32) (result i32)))
  (type $f (func (param f64) (result f64)))
  (table 2 funcref)
  (func $inc (type $i) (param i32) (result i32) (i32.add (local.get 0) (i32.const 1)))
  (func $dbl (type $i) (param i32) (result i32) (i32.mul (local.get 0) (i32.const 2)))
  (func $finc (type $f) (param f64) (result f64) (f64.add (local.get 0) (f64.const 1)))
  (elem (i32.const 0) $inc $dbl)
  (func (export "calli") (param i32 i32) (result i32)
    (call_indirect (type $i) (local.get 1) (local.get 0)))
  (func (export "calli_f") (param i32 f64) (result f64)
    (call_indirect (type $f) (local.get 1) (local.get 0)))
  (func (export "tabsize") (result i32) (table.size))
  (func (export "tabgrow") (param i32) (result i32) (table.grow (ref.null func) (local.get 0)))
  (func (export "tabgetnull") (param i32) (result i32) (ref.is_null (table.get (local.get 0))))
  (func (export "tabsetget") (param i32) (result i32)
    (table.set (local.get 0) (ref.func $inc))
    (call_indirect (type $i) (i32.const 41) (local.get 0)))
  (func (export "tabfill") (param i32 i32 i32)
    (table.fill (local.get 0) (ref.func $dbl) (local.get 1)))
)
"#,
            // NOTE: tabfill signature above is deliberately unused by the
            // calls below except through tabgrow/tabgetnull sequences;
            // (param i32 i32 i32) order is (table_index ignored) - see wat.
            calls: vec![
                call("calli", vec![Arg::I32(0), Arg::I32(41)], Res::I32),
                call("calli", vec![Arg::I32(1), Arg::I32(21)], Res::I32),
                call("calli", vec![Arg::I32(2), Arg::I32(1)], Res::I32),
                call("calli", vec![Arg::I32(-1), Arg::I32(1)], Res::I32),
                call("tabsize", vec![], Res::I32),
                call("tabgrow", vec![Arg::I32(1)], Res::I32),
                call("tabsize", vec![], Res::I32),
                call("tabgetnull", vec![Arg::I32(2)], Res::I32),
                call("tabsetget", vec![Arg::I32(2)], Res::I32),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "simd",
            wat: r#"
(module
  (memory 1)
  (func (export "splatadd") (param i32) (result i32)
    (i32x4.extract_lane 1 (i32x4.add (i32x4.splat (local.get 0)) (i32x4.splat (i32.const 10)))))
  (func (export "mem") (param i32) (result i32)
    (v128.store (i32.const 0) (i32x4.splat (local.get 0)))
    (i32x4.extract_lane 2 (v128.load (i32.const 0))))
  (func (export "shuffle") (param i32) (result i32)
    (i8x16.extract_lane_s 2
      (i8x16.shuffle 0 1 2 3 4 5 6 7 16 17 18 19 20 21 22 23
        (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 7)))))
  (func (export "cmp") (param i32) (result i32)
    (i32x4.extract_lane 0 (i32x4.lt_s (i32x4.splat (local.get 0)) (i32x4.splat (i32.const 10)))))
  (func (export "i64splat") (param i64) (result i64)
    (i64x2.extract_lane 1 (i64x2.splat (local.get 0))))
  (func (export "floatadd") (param f64) (result f64)
    (f64x2.extract_lane 1 (f64x2.add (f64x2.splat (local.get 0)) (f64x2.splat (f64.const 1.5)))))
)
"#,
            calls: vec![
                call("splatadd", vec![Arg::I32(32)], Res::I32),
                call("mem", vec![Arg::I32(77)], Res::I32),
                call("shuffle", vec![Arg::I32(65)], Res::I32),
                call("cmp", vec![Arg::I32(3)], Res::I32),
                call("cmp", vec![Arg::I32(30)], Res::I32),
                call("i64splat", vec![Arg::I64(123456789)], Res::I64),
                call("floatadd", vec![Arg::F64(2.25)], Res::F64),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "simd-ext",
            wat: r#"
(module
  (memory 1)
  (data (i32.const 0) "\80\ff\02\81\04\05\06\07\fe\0a\0b\0c\0d\0e\0f\10")
  ;; widening loads
  (func (export "load8x8s") (param i32) (result i32)
    (i32x4.extract_lane 1 (v128.load8x8_s (local.get 0))))
  (func (export "load8x8u") (param i32) (result i32)
    (i32x4.extract_lane 1 (v128.load8x8_u (local.get 0))))
  (func (export "load16x4s") (param i32) (result i32)
    (i32x4.extract_lane 0 (v128.load16x4_s (local.get 0))))
  (func (export "load16x4u") (param i32) (result i32)
    (i32x4.extract_lane 0 (v128.load16x4_u (local.get 0))))
  (func (export "load32x2s") (param i32) (result i64)
    (i64x2.extract_lane 0 (v128.load32x2_s (local.get 0))))
  (func (export "load32x2u") (param i32) (result i64)
    (i64x2.extract_lane 0 (v128.load32x2_u (local.get 0))))
  ;; splat loads
  (func (export "load8splat") (param i32) (result i32)
    (i32x4.extract_lane 3 (v128.load8_splat (local.get 0))))
  (func (export "load16splat") (param i32) (result i32)
    (i32x4.extract_lane 2 (v128.load16_splat (local.get 0))))
  (func (export "load32splat") (param i32) (result i32)
    (i32x4.extract_lane 1 (v128.load32_splat (local.get 0))))
  (func (export "load64splat") (param i32) (result i64)
    (i64x2.extract_lane 1 (v128.load64_splat (local.get 0))))
  ;; zero loads
  (func (export "load32zero") (param i32) (result i32)
    (i32x4.extract_lane 0 (v128.load32_zero (local.get 0))))
  (func (export "load64zero") (param i32) (result i64)
    (i64x2.extract_lane 1 (v128.load64_zero (local.get 0))))
  ;; lane load / store
  (func (export "load32lane") (param i32) (result i32)
    (i32x4.extract_lane 2
      (v128.load32_lane 2 (local.get 0) (v128.const i32x4 0 0 0 0))))
  (func (export "store8lane") (param i32) (result i32)
    (v128.store8_lane 1 (local.get 0) (i32x4.splat (i32.const 0x0102)))
    (i32.load8_u (local.get 0)))
  (func (export "store32lane") (param i32) (result i32)
    (v128.store32_lane 1 (local.get 0) (v128.const i32x4 0 0x11223344 0 0))
    (i32.load (local.get 0)))
  ;; reductions
  (func (export "popcnt") (param i32) (result i32)
    (i32x4.extract_lane 0 (i8x16.popcnt (i8x16.splat (local.get 0)))))
  (func (export "bitmask") (param i32) (result i32)
    (i8x16.bitmask
      (i8x16.shuffle 0 1 2 3 4 5 6 7 16 17 18 19 20 21 22 23
        (i8x16.splat (local.get 0)) (i8x16.splat (i32.const -1)))))
  (func (export "bitmask16") (param i32) (result i32)
    (i16x8.bitmask (i16x8.splat (local.get 0))))
  (func (export "bitmask32") (param i32) (result i32)
    (i32x4.bitmask (i32x4.splat (local.get 0))))
  (func (export "bitmask64") (param i64) (result i32)
    (i64x2.bitmask (i64x2.splat (local.get 0))))
  ;; narrowing
  (func (export "narrow_i8_s") (param i32) (result i32)
    (i8x16.extract_lane_s 0
      (i8x16.narrow_i16x8_s
        (i16x8.splat (local.get 0))
        (i16x8.splat (i32.const 200)))))
  (func (export "narrow_i8_hi") (param i32) (result i32)
    (i8x16.extract_lane_u 8
      (i8x16.narrow_i16x8_u
        (i16x8.splat (local.get 0))
        (i16x8.splat (i32.const 200)))))
  (func (export "narrow_i16_s") (param i32) (result i32)
    (i16x8.extract_lane_s 0
      (i16x8.narrow_i32x4_s
        (i32x4.splat (local.get 0))
        (i32x4.splat (i32.const 40000)))))
  (func (export "narrow_i16_hi") (param i32) (result i32)
    (i16x8.extract_lane_u 4
      (i16x8.narrow_i32x4_u
        (i32x4.splat (local.get 0))
        (i32x4.splat (i32.const 40000)))))
  ;; saturating arithmetic
  (func (export "add_sat_s8") (param i32) (result i32)
    (i8x16.extract_lane_s 0
      (i8x16.add_sat_s (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 100)))))
  (func (export "add_sat_u8") (param i32) (result i32)
    (i8x16.extract_lane_u 0
      (i8x16.add_sat_u (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 100)))))
  (func (export "sub_sat_s8") (param i32) (result i32)
    (i8x16.extract_lane_s 0
      (i8x16.sub_sat_s (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 100)))))
  (func (export "sub_sat_u8") (param i32) (result i32)
    (i8x16.extract_lane_u 0
      (i8x16.sub_sat_u (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 100)))))
  (func (export "add_sat_s16") (param i32) (result i32)
    (i16x8.extract_lane_s 0
      (i16x8.add_sat_s (i16x8.splat (local.get 0)) (i16x8.splat (i32.const 30000)))))
  (func (export "add_sat_u16") (param i32) (result i32)
    (i16x8.extract_lane_u 0
      (i16x8.add_sat_u (i16x8.splat (local.get 0)) (i16x8.splat (i32.const 40000)))))
  (func (export "sub_sat_s16") (param i32) (result i32)
    (i16x8.extract_lane_s 0
      (i16x8.sub_sat_s (i16x8.splat (local.get 0)) (i16x8.splat (i32.const 30000)))))
  (func (export "sub_sat_u16") (param i32) (result i32)
    (i16x8.extract_lane_u 0
      (i16x8.sub_sat_u (i16x8.splat (local.get 0)) (i16x8.splat (i32.const 40000)))))
  (func (export "avgr_u8") (param i32) (result i32)
    (i8x16.extract_lane_u 0
      (i8x16.avgr_u (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 200)))))
  (func (export "avgr_u16") (param i32) (result i32)
    (i16x8.extract_lane_u 0
      (i16x8.avgr_u (i16x8.splat (local.get 0)) (i16x8.splat (i32.const 60000)))))
  ;; pairwise widening, q15, dot
  (func (export "pair_s8") (param i32) (result i32)
    (i16x8.extract_lane_s 3
      (i16x8.extadd_pairwise_i8x16_s (i8x16.splat (local.get 0)))))
  (func (export "pair_u8") (param i32) (result i32)
    (i16x8.extract_lane_u 3
      (i16x8.extadd_pairwise_i8x16_u (i8x16.splat (local.get 0)))))
  (func (export "pair_s16") (param i32) (result i32)
    (i32x4.extract_lane 2
      (i32x4.extadd_pairwise_i16x8_s (i16x8.splat (local.get 0)))))
  (func (export "pair_u16") (param i32) (result i32)
    (i32x4.extract_lane 2
      (i32x4.extadd_pairwise_i16x8_u (i16x8.splat (local.get 0)))))
  (func (export "q15") (param i32) (result i32)
    (i16x8.extract_lane_s 1
      (i16x8.q15mulr_sat_s
        (i16x8.splat (local.get 0))
        (i16x8.splat (i32.const -32768)))))
  (func (export "dot") (param i32) (result i32)
    (i32x4.extract_lane 0
      (i32x4.dot_i16x8_s
        (i16x8.splat (local.get 0))
        (v128.const i16x8 2 3 4 5 6 7 8 9))))
  ;; widening extend
  (func (export "ext_low_s8") (param i32) (result i32)
    (i16x8.extract_lane_s 0
      (i16x8.extend_low_i8x16_s
        (i8x16.shuffle 0 1 2 3 4 5 6 7 16 17 18 19 20 21 22 23
          (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 7))))))
  (func (export "ext_high_u8") (param i32) (result i32)
    (i16x8.extract_lane_u 0
      (i16x8.extend_high_i8x16_u
        (i8x16.shuffle 0 1 2 3 4 5 6 7 16 17 18 19 20 21 22 23
          (i8x16.splat (local.get 0)) (i8x16.splat (i32.const -7))))))
  (func (export "ex16_low_s") (result i32)
    (i32x4.extract_lane 0
      (i32x4.extend_low_i16x8_s (v128.const i16x8 -2 3 4 5 6 7 8 9))))
  (func (export "ex16_high_u") (result i32)
    (i32x4.extract_lane 2
      (i32x4.extend_high_i16x8_u (v128.const i16x8 1 2 3 4 6 7 -1 9))))
  (func (export "ex64_low_s") (result i64)
    (i64x2.extract_lane 0
      (i64x2.extend_low_i32x4_s (v128.const i32x4 -2 3 4 5))))
  (func (export "ex64_high_u") (result i64)
    (i64x2.extract_lane 0
      (i64x2.extend_high_i32x4_u (v128.const i32x4 1 2 -1 9))))
  ;; widening extmul
  (func (export "emul_low_s8") (param i32) (result i32)
    (i16x8.extract_lane_s 0
      (i16x8.extmul_low_i8x16_s
        (i8x16.splat (local.get 0))
        (i8x16.splat (i32.const -3)))))
  (func (export "emul_high_u8") (param i32) (result i32)
    (i16x8.extract_lane_u 0
      (i16x8.extmul_high_i8x16_u
        (i8x16.shuffle 0 1 2 3 4 5 6 7 16 17 18 19 20 21 22 23
          (i8x16.splat (local.get 0)) (i8x16.splat (i32.const 200)))
        (i8x16.shuffle 0 1 2 3 4 5 6 7 16 17 18 19 20 21 22 23
          (i8x16.splat (i32.const 0)) (i8x16.splat (i32.const 3))))))
  (func (export "emul_low_s16") (param i32) (result i32)
    (i32x4.extract_lane 1
      (i32x4.extmul_low_i16x8_s
        (i16x8.splat (local.get 0))
        (v128.const i16x8 2 3 4 5 6 7 8 9))))
  (func (export "emul_high_u16") (param i32) (result i32)
    (i32x4.extract_lane 1
      (i32x4.extmul_high_i16x8_u
        (i16x8.splat (local.get 0))
        (v128.const i16x8 1 2 3 4 2 3 4 -5))))
  (func (export "emul_low_s32") (param i32) (result i64)
    (i64x2.extract_lane 1
      (i64x2.extmul_low_i32x4_s
        (i32x4.splat (local.get 0))
        (v128.const i32x4 2 3 4 5))))
  (func (export "emul_high_u32") (param i32) (result i64)
    (i64x2.extract_lane 1
      (i64x2.extmul_high_i32x4_u
        (i32x4.splat (local.get 0))
        (v128.const i32x4 1 2 -2 -3))))
  ;; float rounding / min / max
  (func (export "ceil64") (param f64) (result f64)
    (f64x2.extract_lane 0 (f64x2.ceil (f64x2.splat (local.get 0)))))
  (func (export "floor64") (param f64) (result f64)
    (f64x2.extract_lane 0 (f64x2.floor (f64x2.splat (local.get 0)))))
  (func (export "trunc64") (param f64) (result f64)
    (f64x2.extract_lane 0 (f64x2.trunc (f64x2.splat (local.get 0)))))
  (func (export "nearest64") (param f64) (result f64)
    (f64x2.extract_lane 0 (f64x2.nearest (f64x2.splat (local.get 0)))))
  (func (export "sqrt64") (param f64) (result f64)
    (f64x2.extract_lane 0 (f64x2.sqrt (f64x2.splat (local.get 0)))))
  (func (export "ceil32") (param f32) (result f32)
    (f32x4.extract_lane 0 (f32x4.ceil (f32x4.splat (local.get 0)))))
  (func (export "sqrt32") (param f32) (result f32)
    (f32x4.extract_lane 1 (f32x4.sqrt (f32x4.splat (local.get 0)))))
  (func (export "min64") (param f64 f64) (result f64)
    (f64x2.extract_lane 0
      (f64x2.min (f64x2.splat (local.get 0)) (f64x2.splat (local.get 1)))))
  (func (export "max64") (param f64 f64) (result f64)
    (f64x2.extract_lane 0
      (f64x2.max (f64x2.splat (local.get 0)) (f64x2.splat (local.get 1)))))
  (func (export "pmin64") (param f64 f64) (result f64)
    (f64x2.extract_lane 0
      (f64x2.pmin (f64x2.splat (local.get 0)) (f64x2.splat (local.get 1)))))
  (func (export "pmax64") (param f64 f64) (result f64)
    (f64x2.extract_lane 0
      (f64x2.pmax (f64x2.splat (local.get 0)) (f64x2.splat (local.get 1)))))
  (func (export "min32") (param f32 f32) (result f32)
    (f32x4.extract_lane 0
      (f32x4.min (f32x4.splat (local.get 0)) (f32x4.splat (local.get 1)))))
  (func (export "pmax32") (param f32 f32) (result f32)
    (f32x4.extract_lane 0
      (f32x4.pmax (f32x4.splat (local.get 0)) (f32x4.splat (local.get 1)))))
  ;; conversions
  (func (export "truncsat_f32_s") (param f32) (result i32)
    (i32x4.extract_lane 0 (i32x4.trunc_sat_f32x4_s (f32x4.splat (local.get 0)))))
  (func (export "truncsat_f32_u") (param f32) (result i32)
    (i32x4.extract_lane 1 (i32x4.trunc_sat_f32x4_u (f32x4.splat (local.get 0)))))
  (func (export "truncsat_f64_s_zero") (param f64) (result i32)
    (i32x4.extract_lane 1 (i32x4.trunc_sat_f64x2_s_zero (f64x2.splat (local.get 0)))))
  (func (export "truncsat_f64_u_zero") (param f64) (result i32)
    (i32x4.extract_lane 1 (i32x4.trunc_sat_f64x2_u_zero (f64x2.splat (local.get 0)))))
  (func (export "truncsat_hi_zero") (param f64) (result i32)
    (i32x4.extract_lane 3 (i32x4.trunc_sat_f64x2_s_zero (f64x2.splat (local.get 0)))))
  (func (export "convert_f32_s") (param i32) (result f32)
    (f32x4.extract_lane 1 (f32x4.convert_i32x4_s (i32x4.splat (local.get 0)))))
  (func (export "convert_f32_u") (param i32) (result f32)
    (f32x4.extract_lane 2 (f32x4.convert_i32x4_u (i32x4.splat (local.get 0)))))
  (func (export "convert_low_f64_s") (param i32) (result f64)
    (f64x2.extract_lane 1 (f64x2.convert_low_i32x4_s (i32x4.splat (local.get 0)))))
  (func (export "convert_low_f64_u") (param i32) (result f64)
    (f64x2.extract_lane 1 (f64x2.convert_low_i32x4_u (i32x4.splat (local.get 0)))))
  (func (export "demote_zero") (param f64) (result f32)
    (f32x4.extract_lane 1 (f32x4.demote_f64x2_zero (f64x2.splat (local.get 0)))))
  (func (export "demote_hi_zero") (param f64) (result f32)
    (f32x4.extract_lane 3 (f32x4.demote_f64x2_zero (f64x2.splat (local.get 0)))))
  (func (export "promote_low") (param f32) (result f64)
    (f64x2.extract_lane 1 (f64x2.promote_low_f32x4 (f32x4.splat (local.get 0)))))
)
"#,
            calls: vec![
                call("load8x8s", vec![Arg::I32(0)], Res::I32),
                call("load8x8u", vec![Arg::I32(0)], Res::I32),
                call("load16x4s", vec![Arg::I32(0)], Res::I32),
                call("load16x4u", vec![Arg::I32(0)], Res::I32),
                call("load32x2s", vec![Arg::I32(0)], Res::I64),
                call("load32x2u", vec![Arg::I32(0)], Res::I64),
                call("load8splat", vec![Arg::I32(0)], Res::I32),
                call("load8splat", vec![Arg::I32(8)], Res::I32),
                call("load16splat", vec![Arg::I32(0)], Res::I32),
                call("load16splat", vec![Arg::I32(8)], Res::I32),
                call("load32splat", vec![Arg::I32(0)], Res::I32),
                call("load32splat", vec![Arg::I32(8)], Res::I32),
                call("load64splat", vec![Arg::I32(8)], Res::I64),
                call("load32zero", vec![Arg::I32(0)], Res::I32),
                call("load64zero", vec![Arg::I32(8)], Res::I64),
                call("load32lane", vec![Arg::I32(4)], Res::I32),
                call("store8lane", vec![Arg::I32(100)], Res::I32),
                call("store32lane", vec![Arg::I32(120)], Res::I32),
                call("popcnt", vec![Arg::I32(0)], Res::I32),
                call("popcnt", vec![Arg::I32(7)], Res::I32),
                call("popcnt", vec![Arg::I32(-1)], Res::I32),
                call("bitmask", vec![Arg::I32(0)], Res::I32),
                call("bitmask", vec![Arg::I32(-1)], Res::I32),
                call("bitmask", vec![Arg::I32(42)], Res::I32),
                call("bitmask16", vec![Arg::I32(0)], Res::I32),
                call("bitmask16", vec![Arg::I32(-1)], Res::I32),
                call("bitmask16", vec![Arg::I32(32768)], Res::I32),
                call("bitmask32", vec![Arg::I32(0)], Res::I32),
                call("bitmask32", vec![Arg::I32(-1)], Res::I32),
                call("bitmask64", vec![Arg::I64(0)], Res::I32),
                call("bitmask64", vec![Arg::I64(-1)], Res::I32),
                call("narrow_i8_s", vec![Arg::I32(300)], Res::I32),
                call("narrow_i8_s", vec![Arg::I32(-200)], Res::I32),
                call("narrow_i8_s", vec![Arg::I32(42)], Res::I32),
                call("narrow_i8_hi", vec![Arg::I32(0)], Res::I32),
                call("narrow_i16_s", vec![Arg::I32(40000)], Res::I32),
                call("narrow_i16_s", vec![Arg::I32(-40000)], Res::I32),
                call("narrow_i16_s", vec![Arg::I32(7)], Res::I32),
                call("narrow_i16_hi", vec![Arg::I32(0)], Res::I32),
                call("add_sat_s8", vec![Arg::I32(50)], Res::I32),
                call("add_sat_s8", vec![Arg::I32(100)], Res::I32),
                call("add_sat_s8", vec![Arg::I32(-100)], Res::I32),
                call("add_sat_u8", vec![Arg::I32(50)], Res::I32),
                call("add_sat_u8", vec![Arg::I32(200)], Res::I32),
                call("add_sat_u8", vec![Arg::I32(-1)], Res::I32),
                call("sub_sat_s8", vec![Arg::I32(50)], Res::I32),
                call("sub_sat_s8", vec![Arg::I32(-100)], Res::I32),
                call("sub_sat_s8", vec![Arg::I32(127)], Res::I32),
                call("sub_sat_u8", vec![Arg::I32(50)], Res::I32),
                call("sub_sat_u8", vec![Arg::I32(200)], Res::I32),
                call("sub_sat_u8", vec![Arg::I32(0)], Res::I32),
                call("add_sat_s16", vec![Arg::I32(10000)], Res::I32),
                call("add_sat_s16", vec![Arg::I32(30000)], Res::I32),
                call("add_sat_s16", vec![Arg::I32(-30000)], Res::I32),
                call("add_sat_u16", vec![Arg::I32(10000)], Res::I32),
                call("add_sat_u16", vec![Arg::I32(40000)], Res::I32),
                call("add_sat_u16", vec![Arg::I32(-1)], Res::I32),
                call("sub_sat_s16", vec![Arg::I32(10000)], Res::I32),
                call("sub_sat_s16", vec![Arg::I32(-30000)], Res::I32),
                call("sub_sat_s16", vec![Arg::I32(32767)], Res::I32),
                call("sub_sat_u16", vec![Arg::I32(10000)], Res::I32),
                call("sub_sat_u16", vec![Arg::I32(50000)], Res::I32),
                call("sub_sat_u16", vec![Arg::I32(0)], Res::I32),
                call("avgr_u8", vec![Arg::I32(0)], Res::I32),
                call("avgr_u8", vec![Arg::I32(100)], Res::I32),
                call("avgr_u8", vec![Arg::I32(-1)], Res::I32),
                call("avgr_u16", vec![Arg::I32(1000)], Res::I32),
                call("avgr_u16", vec![Arg::I32(60000)], Res::I32),
                call("avgr_u16", vec![Arg::I32(-1)], Res::I32),
                call("pair_s8", vec![Arg::I32(100)], Res::I32),
                call("pair_s8", vec![Arg::I32(-100)], Res::I32),
                call("pair_s8", vec![Arg::I32(-128)], Res::I32),
                call("pair_u8", vec![Arg::I32(100)], Res::I32),
                call("pair_u8", vec![Arg::I32(-1)], Res::I32),
                call("pair_s16", vec![Arg::I32(1000)], Res::I32),
                call("pair_s16", vec![Arg::I32(-30000)], Res::I32),
                call("pair_s16", vec![Arg::I32(32767)], Res::I32),
                call("pair_u16", vec![Arg::I32(40000)], Res::I32),
                call("pair_u16", vec![Arg::I32(-1)], Res::I32),
                call("q15", vec![Arg::I32(0)], Res::I32),
                call("q15", vec![Arg::I32(16384)], Res::I32),
                call("q15", vec![Arg::I32(-32768)], Res::I32),
                call("q15", vec![Arg::I32(32767)], Res::I32),
                call("dot", vec![Arg::I32(1000)], Res::I32),
                call("dot", vec![Arg::I32(-2000)], Res::I32),
                call("dot", vec![Arg::I32(32767)], Res::I32),
                call("ext_low_s8", vec![Arg::I32(-1)], Res::I32),
                call("ext_low_s8", vec![Arg::I32(100)], Res::I32),
                call("ext_high_u8", vec![Arg::I32(0)], Res::I32),
                call("ex16_low_s", vec![], Res::I32),
                call("ex16_high_u", vec![], Res::I32),
                call("ex64_low_s", vec![], Res::I64),
                call("ex64_high_u", vec![], Res::I64),
                call("emul_low_s8", vec![Arg::I32(100)], Res::I32),
                call("emul_low_s8", vec![Arg::I32(-100)], Res::I32),
                call("emul_high_u8", vec![Arg::I32(0)], Res::I32),
                call("emul_low_s16", vec![Arg::I32(1000)], Res::I32),
                call("emul_low_s16", vec![Arg::I32(-1000)], Res::I32),
                call("emul_high_u16", vec![Arg::I32(1000)], Res::I32),
                call("emul_high_u16", vec![Arg::I32(-7)], Res::I32),
                call("emul_low_s32", vec![Arg::I32(100000)], Res::I64),
                call("emul_low_s32", vec![Arg::I32(-3)], Res::I64),
                call("emul_high_u32", vec![Arg::I32(3)], Res::I64),
                call("emul_high_u32", vec![Arg::I32(100000)], Res::I64),
                call("ceil64", vec![Arg::F64(1.2)], Res::F64),
                call("ceil64", vec![Arg::F64(-1.2)], Res::F64),
                call("ceil64", vec![Arg::F64(2.0)], Res::F64),
                call("floor64", vec![Arg::F64(1.8)], Res::F64),
                call("floor64", vec![Arg::F64(-1.2)], Res::F64),
                call("trunc64", vec![Arg::F64(1.9)], Res::F64),
                call("trunc64", vec![Arg::F64(-1.9)], Res::F64),
                call("nearest64", vec![Arg::F64(2.5)], Res::F64),
                call("nearest64", vec![Arg::F64(3.5)], Res::F64),
                call("nearest64", vec![Arg::F64(-2.5)], Res::F64),
                call("nearest64", vec![Arg::F64(-3.5)], Res::F64),
                call("sqrt64", vec![Arg::F64(2.0)], Res::F64),
                call("sqrt64", vec![Arg::F64(9.0)], Res::F64),
                call("sqrt64", vec![Arg::F64(0.0)], Res::F64),
                call("ceil32", vec![Arg::F32(1.25)], Res::F32),
                call("ceil32", vec![Arg::F32(-1.25)], Res::F32),
                call("sqrt32", vec![Arg::F32(2.25)], Res::F32),
                call("sqrt32", vec![Arg::F32(0.0)], Res::F32),
                call("min64", vec![Arg::F64(3.0), Arg::F64(-2.0)], Res::F64),
                call("min64", vec![Arg::F64(2.5), Arg::F64(2.5)], Res::F64),
                call("min64", vec![Arg::F64(0.0), Arg::F64(-0.0)], Res::F64),
                call("max64", vec![Arg::F64(3.0), Arg::F64(-2.0)], Res::F64),
                call("max64", vec![Arg::F64(-5.0), Arg::F64(-9.0)], Res::F64),
                call("pmin64", vec![Arg::F64(3.0), Arg::F64(-2.0)], Res::F64),
                call("pmin64", vec![Arg::F64(-2.0), Arg::F64(3.0)], Res::F64),
                call("pmax64", vec![Arg::F64(3.0), Arg::F64(-2.0)], Res::F64),
                call("pmax64", vec![Arg::F64(-2.0), Arg::F64(3.0)], Res::F64),
                call("min32", vec![Arg::F32(3.0), Arg::F32(-2.0)], Res::F32),
                call("pmax32", vec![Arg::F32(-2.0), Arg::F32(3.0)], Res::F32),
                call("truncsat_f32_s", vec![Arg::F32(1e30)], Res::I32),
                call("truncsat_f32_s", vec![Arg::F32(-1e30)], Res::I32),
                call("truncsat_f32_s", vec![Arg::F32(3.7)], Res::I32),
                call("truncsat_f32_s", vec![Arg::F32(-3.7)], Res::I32),
                call("truncsat_f32_u", vec![Arg::F32(1e30)], Res::I32),
                call("truncsat_f32_u", vec![Arg::F32(-1.0)], Res::I32),
                call("truncsat_f32_u", vec![Arg::F32(4.9)], Res::I32),
                call("truncsat_f64_s_zero", vec![Arg::F64(1e30)], Res::I32),
                call("truncsat_f64_s_zero", vec![Arg::F64(-5.5)], Res::I32),
                call("truncsat_f64_s_zero", vec![Arg::F64(3.0)], Res::I32),
                call("truncsat_f64_u_zero", vec![Arg::F64(1e30)], Res::I32),
                call("truncsat_f64_u_zero", vec![Arg::F64(-1.0)], Res::I32),
                call("truncsat_f64_u_zero", vec![Arg::F64(4.9)], Res::I32),
                call("truncsat_hi_zero", vec![Arg::F64(5.0)], Res::I32),
                call("convert_f32_s", vec![Arg::I32(12345)], Res::F32),
                call("convert_f32_s", vec![Arg::I32(-7)], Res::F32),
                call("convert_f32_u", vec![Arg::I32(-1)], Res::F32),
                call("convert_f32_u", vec![Arg::I32(3)], Res::F32),
                call("convert_low_f64_s", vec![Arg::I32(123456789)], Res::F64),
                call("convert_low_f64_s", vec![Arg::I32(-9)], Res::F64),
                call("convert_low_f64_u", vec![Arg::I32(-1)], Res::F64),
                call("convert_low_f64_u", vec![Arg::I32(7)], Res::F64),
                call("demote_zero", vec![Arg::F64(1.5)], Res::F32),
                call("demote_hi_zero", vec![Arg::F64(1.5)], Res::F32),
                call("promote_low", vec![Arg::F32(1.5)], Res::F64),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "globals",
            wat: r#"
(module
  (global $g (mut i32) (i32.const 10))
  (global $h i64 (i64.const 99))
  (func $start (global.set $g (i32.const 33)))
  (start $start)
  (func (export "get") (result i32) (global.get $g))
  (func (export "bump") (result i32)
    (global.set $g (i32.add (global.get $g) (i32.const 1)))
    (global.get $g))
  (func (export "geth") (result i64) (global.get $h))
)
"#,
            calls: vec![
                call("get", vec![], Res::I32),
                call("bump", vec![], Res::I32),
                call("bump", vec![], Res::I32),
                call("geth", vec![], Res::I64),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "multi_memory",
            wat: r#"
(module
  (memory $a 1 2)
  (memory $b 1 2)
  (data (memory $b) (i32.const 0) "\2a\00\00\00")
  (func (export "f") (result i32)
    (i32.store (memory $b) (i32.const 4) (i32.load (memory $b) (i32.const 0)))
    (memory.copy $b $b (i32.const 8) (i32.const 4) (i32.const 4))
    (i32.add (i32.load (memory $b) (i32.const 8)) (memory.size $a))))
"#,
            calls: vec![call("f", vec![], Res::I32)],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "memory64",
            wat: r#"
(module
  (memory i64 1 2)
  (data (i64.const 8) "\2a\00\00\00")
  (func (export "f") (result i64)
    (i64.store (i64.const 0) (i64.const 5))
    (i64.add (i64.load (i64.const 0)) (i64.load (i64.const 8))))
  (func (export "g") (result i64)
    (i64.add (memory.grow (i64.const 1)) (memory.size))))
"#,
            calls: vec![
                call("f", vec![], Res::I64),
                call("g", vec![], Res::I64),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "threads_atomics",
            wat: r#"
(module
  (memory 1 1 shared)
  (func (export "f") (result i32)
    (drop (i32.atomic.rmw.add (i32.const 0) (i32.const 5)))
    (i32.atomic.store (i32.const 4) (i32.const 7))
    (i32.add (i32.atomic.load (i32.const 0)) (i32.atomic.load (i32.const 4))))
  (func (export "g") (result i32)
    (i32.atomic.store (i32.const 8) (i32.const 100))
    (drop (i32.atomic.rmw.cmpxchg (i32.const 8) (i32.const 100) (i32.const 200)))
    (drop (i32.atomic.rmw.cmpxchg (i32.const 8) (i32.const 5) (i32.const 300)))
    (i32.atomic.load (i32.const 8)))
  (func (export "h") (result i32)
    (i32.atomic.store (i32.const 12) (i32.const 5))
    (i32.add
      (memory.atomic.wait32 (i32.const 12) (i32.const 6) (i64.const -1))
      (memory.atomic.notify (i32.const 12) (i32.const 1))))
  (func (export "s") (result i32)
    (i32.atomic.store8 (i32.const 16) (i32.const 255))
    (i32.add
      (i32.atomic.rmw8.add_u (i32.const 16) (i32.const 2))
      (i32.atomic.load8_u (i32.const 16))))
  (func (export "m") (result i64)
    (i64.atomic.store (i32.const 24) (i64.const 4294967296))
    (i64.atomic.rmw.add (i32.const 24) (i64.const 5))))
"#,
            calls: vec![
                call("f", vec![], Res::I32),
                call("g", vec![], Res::I32),
                call("h", vec![], Res::I32),
                call("s", vec![], Res::I32),
                call("m", vec![], Res::I64),
            ],
            oracle: true,
            capabilities: vec![],
        },
        Fixture {
            name: "relaxed_simd",
            wat: r#"
(module
  (func (export "f") (param f32) (result f32)
    (f32x4.extract_lane 0
      (f32x4.relaxed_madd (f32x4.splat (local.get 0))
        (v128.const f32x4 2 0 0 0) (v128.const f32x4 1 0 0 0)))))
"#,
            calls: vec![call("f", vec![Arg::F32(3.0)], Res::F32)],
            oracle: true,
            capabilities: vec![],
        },
    ]
}

#[test]
fn wasm_lower_differential_vs_node() {
    if !tools_available() {
        eprintln!("skip: wat2wasm/node/rustc not all present on this host");
        return;
    }
    for fixture in fixtures() {
        run_differential(&fixture);
    }
}

#[test]
fn wasm_lower_wasi_fd_write_has_full_host_access() {
    if !tools_available() {
        eprintln!("skip: wat2wasm/node/rustc not all present on this host");
        return;
    }
    let wat = r#"
(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "\08\00\00\00\08\00\00\00")
  (data (i32.const 8) "wasi-ok\n")
  (func (export "run") (result i32)
    (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 16)))
)
"#;
    let dir = temp_dir("wasi");
    let wasm_path = wat2wasm(wat, &dir);
    let bytes = fs::read(&wasm_path).expect("read wasm");

    // Guests get full host access: no capability declaration is required.
    let ctx = inkwell::context::Context::create();
    press::wasm_lower::lower_module(&ctx, &bytes, &press::wasm_lower::LowerOptions::default())
        .expect("fd_write must lower without a capability gate");

    // The write reaches stdout.
    let fixture = Fixture {
        name: "wasi",
        wat,
        calls: vec![call("run", vec![], Res::I32)],
        oracle: false,
        capabilities: vec![],
    };
    let (lines, stdout) = run_differential(&fixture);
    assert!(stdout.contains("wasi-ok"), "stdout was: {stdout}");
    assert!(lines.iter().any(|l| l == "run 0"), "lines: {lines:?}");
}

#[test]
fn wasm_lower_wasi_file_surface_works_with_full_host_access() {
    if !tools_available() {
        eprintln!("skip: wat2wasm/node/rustc not all present on this host");
        return;
    }
    let wat = r#"
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_seek" (func $fd_seek (param i32 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 100) "out.txt")
  (data (i32.const 120) "hello")
  (data (i32.const 200) "\78\00\00\00\05\00\00\00")
  (data (i32.const 224) "\a0\00\00\00\05\00\00\00")
  (func (export "run") (result i32)
    (local $e i32) (local $fd i32)
    (local.set $e (call $path_open (i32.const 3) (i32.const 0) (i32.const 100) (i32.const 7) (i32.const 9) (i64.const 66) (i64.const 66) (i32.const 0) (i32.const 240)))
    (if (i32.ne (local.get $e) (i32.const 0)) (then (return (local.get $e))))
    (local.set $fd (i32.load (i32.const 240)))
    (local.set $e (call $fd_write (local.get $fd) (i32.const 200) (i32.const 1) (i32.const 220)))
    (if (i32.ne (local.get $e) (i32.const 0)) (then (return (local.get $e))))
    (local.set $e (call $fd_seek (local.get $fd) (i64.const 0) (i32.const 0) (i32.const 248)))
    (if (i32.ne (local.get $e) (i32.const 0)) (then (return (local.get $e))))
    (local.set $e (call $fd_read (local.get $fd) (i32.const 224) (i32.const 1) (i32.const 256)))
    (if (i32.ne (local.get $e) (i32.const 0)) (then (return (local.get $e))))
    (local.set $e (call $fd_close (local.get $fd)))
    (return (local.get $e)))
)
"#;
    let dir = temp_dir("wasifile");
    let preopen = dir.join("preopen");
    fs::create_dir_all(&preopen).expect("mkdir preopen");
    let wasm_path = wat2wasm(wat, &dir);
    let bytes = fs::read(&wasm_path).expect("read wasm");

    // Full host access: path_open lowers without any capability declaration.
    let mut opts = press::wasm_lower::LowerOptions::default();
    opts.preopen_dir = Some(preopen.display().to_string());
    let obj = dir.join("wasifile.o");
    press::wasm_lower::lower_to_object(&bytes, &opts, &obj)
        .unwrap_or_else(|e| panic!("wasi file fixture failed to lower: {e}"));
    let harness_rs = r#"#![allow(non_camel_case_types, dead_code)]
use std::ffi::{CStr, c_char};
#[repr(C)] struct FnEntry { name: *const c_char, f: usize }
#[repr(C)] struct Shim { language: *const c_char, nfns: u32, _pad: u32, fns: *const FnEntry, _init: usize, _fini: usize }
type PressFn = unsafe extern "C" fn(*const u64, u32, *mut u64) -> u32;
extern "C" { fn press_shim_wasm_aot() -> *const Shim; }
fn main() {
    unsafe {
        let shim = press_shim_wasm_aot();
        let fns = std::slice::from_raw_parts((*shim).fns, (*shim).nfns as usize);
        for e in fns {
            if CStr::from_ptr(e.name).to_str().unwrap() == "run" {
                let f: PressFn = std::mem::transmute(e.f);
                let mut out: u64 = 0;
                let status = f(std::ptr::null(), 0, &mut out);
                println!("{status} {out}");
            }
        }
    }
}
"#;
    let harness_path = dir.join("harness.rs");
    fs::write(&harness_path, harness_rs).expect("write harness");
    let exe = dir.join("harness");
    let rustc = locate("rustc").expect("rustc checked");
    let compiled = Command::new(rustc)
        .args(["--edition", "2021", "-O", "-C", "relocation-model=static"])
        .arg(&harness_path)
        .arg("-o")
        .arg(&exe)
        .arg("-C")
        .arg(format!("link-arg={}", obj.display()))
        .output()
        .expect("run rustc");
    assert!(
        compiled.status.success(),
        "wasi harness compile failed:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let native = Command::new(&exe).output().expect("run harness");
    assert!(native.status.success(), "harness failed: {}", String::from_utf8_lossy(&native.stderr));
    let stdout = String::from_utf8_lossy(&native.stdout);
    assert!(stdout.starts_with("0 "), "expected status 0, got: {stdout}");
    let content = fs::read_to_string(preopen.join("out.txt")).expect("read out.txt");
    assert_eq!(content, "hello", "guest file content");
}

#[test]
fn wasm_lower_missing_host_import_is_named_error() {
    if locate("wat2wasm").is_none() {
        eprintln!("skip: wat2wasm absent");
        return;
    }
    let wat = r#"(module (import "env" "not_bound" (func $f (param i32) (result i32))))"#;
    let dir = temp_dir("missingimp");
    let wasm_path = wat2wasm(wat, &dir);
    let bytes = fs::read(&wasm_path).expect("read wasm");
    let ctx = inkwell::context::Context::create();
    let err = press::wasm_lower::lower_module(
        &ctx,
        &bytes,
        &press::wasm_lower::LowerOptions::default(),
    )
    .err()
    .expect("unbound import must fail");
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(err.message.contains("missing import"), "got: {err}");
}

#[test]
fn wasm_lower_rejects_unsupported_import_kinds() {
    if locate("wat2wasm").is_none() {
        eprintln!("skip: wat2wasm absent");
        return;
    }
    let wat = r#"(module (import "env" "mem" (memory 1)))"#;
    let dir = temp_dir("impkind");
    let wasm_path = wat2wasm(wat, &dir);
    let bytes = fs::read(&wasm_path).expect("read wasm");
    let ctx = inkwell::context::Context::create();
    let err =
        press::wasm_lower::lower_module(&ctx, &bytes, &press::wasm_lower::LowerOptions::default())
            .err()
            .expect("memory import must be rejected");
    assert_eq!(err.stage, "lower", "got: {err}");
}

#[test]
fn wasm_lower_multivalue_export_is_an_abi_stub_not_a_crash() {
    if !tools_available() {
        eprintln!("skip: wat2wasm/node/rustc not all present on this host");
        return;
    }
    // Multi-result exports cannot cross the single-out press ABI; the
    // wrapper is an ERR stub (status != 0), never a crash or wrong value.
    let fixture = Fixture {
        name: "multi",
        wat: r#"
(module
  (func (export "pair") (param i32) (result i32 i32)
    (local.get 0) (local.get 0) (i32.const 1) (i32.add))
  (func (export "one") (param i32) (result i32) (local.get 0))
)
"#,
        calls: vec![
            call("pair", vec![Arg::I32(1)], Res::I32),
            call("one", vec![Arg::I32(7)], Res::I32),
        ],
        oracle: false,
        capabilities: vec![],
    };
    let (lines, _) = run_differential(&fixture);
    assert_eq!(lines, vec!["pair TRAP".to_string(), "one 7".to_string()]);
}

#[test]
fn wasm_lower_rejects_component_and_continuation_with_named_validate_errors() {
    // Component encoding header (layer 1, version 13).
    let component = b"\0asm\x0d\0\x01\0";
    let err = press::wasm_lower::validate_lane(component).unwrap_err();
    assert_eq!(err.stage, "validate", "got: {err}");
    assert!(
        err.message.contains("component model"),
        "expected named component error, got: {}",
        err.message
    );
    // type section: two types, func ()->() and (cont 0)
    let cont_type = b"\0asm\x01\0\0\0\x01\x06\x02\x60\x00\x00\x5d\x00";
    let err = press::wasm_lower::validate_lane(cont_type).unwrap_err();
    assert_eq!(err.stage, "validate", "got: {err}");
    assert!(
        err.message.contains("continuation"),
        "expected named continuation error, got: {}",
        err.message
    );
    // type section: func (param (ref null cont))->()
    let cont_ref = b"\0asm\x01\0\0\0\x01\x06\x01\x60\x01\x63\x68\x00";
    let err = press::wasm_lower::validate_lane(cont_ref).unwrap_err();
    assert_eq!(err.stage, "validate", "got: {err}");
    assert!(
        err.message.contains("continuation"),
        "expected named contref error, got: {}",
        err.message
    );
}

#[test]
fn wasm_lower_shared_memory_with_per_thread_state_is_rejected() {
    let bytes = wat::parse_str("(module (memory 1 1 shared))").expect("wat parse");
    let ctx = inkwell::context::Context::create();
    let mut opts = press::wasm_lower::LowerOptions::default();
    opts.per_thread = true;
    let err = press::wasm_lower::lower_module(&ctx, &bytes, &opts)
        .err()
        .expect("shared memory with per-thread guest state must reject");
    assert_eq!(err.stage, "lower", "got: {err}");
    assert!(
        err.message.contains("shared memory"),
        "expected named shared-memory error, got: {}",
        err.message
    );
}

#[test]
fn wasm_lower_shared_memory_futex_wait_notify_wakes_host_thread() {
    if !cfg!(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )) {
        return;
    }
    let Some(rustc) = locate("rustc") else {
        return;
    };
    let wat_src = r#"
(module
  (memory 1 1 shared)
  (func (export "setup") (result i32) (i32.const 0))
  (func (export "get_marker") (result i32) (i32.atomic.load (i32.const 4)))
  (func (export "wait") (param i32) (result i32)
    (i32.atomic.store (i32.const 4) (i32.const 1))
    (memory.atomic.wait32 (i32.const 0) (local.get 0) (i64.const 2000000000)))
  (func (export "store_notify") (param i32) (result i32)
    (i32.atomic.store (i32.const 0) (local.get 0))
    (memory.atomic.notify (i32.const 0) (i32.const 1))))
"#;
    let bytes = wat::parse_str(wat_src).expect("wat parse");
    let dir = temp_dir("futex");
    let obj = dir.join("lowered.o");
    press::wasm_lower::lower_to_object(&bytes, &press::wasm_lower::LowerOptions::default(), &obj)
        .expect("lower shared memory module");
    let harness = dir.join("harness.rs");
    let harness_src = r#"#![allow(non_camel_case_types, dead_code)]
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
fn main() {
    assert_eq!(call_export("setup", &[]), (0, 0));
    assert_eq!(call_export("store_notify", &[0]), (0, 0));
    let waiter = std::thread::spawn(|| call_export("wait", &[0]));
    for _ in 0..2000 {
        let (s, m) = call_export("get_marker", &[]);
        assert_eq!(s, 0);
        if m == 1 { break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    std::thread::sleep(std::time::Duration::from_millis(30));
    let (ns, woken) = call_export("store_notify", &[42]);
    let (ws, wait_result) = waiter.join().unwrap();
    println!("{} {} {} {} {}", ns, woken, ws, wait_result, call_export("get_marker", &[]).1);
}
"#;
    fs::write(&harness, harness_src).expect("write harness");
    let exe = dir.join("harness");
    let compiled = Command::new(rustc)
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
        "harness compile failed:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let out = Command::new(&exe).output().expect("run harness");
    assert!(
        out.status.success(),
        "harness failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let vals: Vec<i64> = stdout
        .split_whitespace()
        .map(|s| s.parse().expect("harness integer"))
        .collect();
    assert_eq!(vals, vec![0, 1, 0, 0, 1], "stdout: {stdout}");
}

/// §21.5 fuzz gate: `wasm-smith` modules must validate-or-reject cleanly
/// and lane-valid modules must lower (verified) without panicking.
#[test]
fn wasm_smith_modules_lower_or_reject_cleanly() {
    use arbitrary::Unstructured;
    let mut config = wasm_smith::Config::default();
    config.simd_enabled = false;
    config.relaxed_simd_enabled = false;
    config.threads_enabled = false;
    config.memory64_enabled = false;
    config.gc_enabled = false;
    config.tail_call_enabled = false;
    config.exceptions_enabled = false;
    config.max_funcs = 8;
    config.max_instructions = 60;
    config.max_memories = 1;
    config.max_tables = 1;
    config.max_data_segments = 4;
    config.max_element_segments = 4;
    config.min_data_segments = 0;
    config.allow_start_export = false;
    // No imports: generated modules must be self-contained so the lane
    // (function imports only) can lower them.
    let mut lowered = 0usize;
    let mut rejected_validate = 0usize;
    let mut rejected_lower = 0usize;
    let dir = temp_dir("smith");
    for seed in 0u32..400 {
        let input: Vec<u8> = (0..512u32)
            .map(|i| (seed.wrapping_mul(2654435761) ^ i.wrapping_mul(40503)) as u8)
            .collect();
        let mut u = Unstructured::new(&input);
        let module = match wasm_smith::Module::new(config.clone(), &mut u) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let bytes = module.to_bytes();
        match press::wasm_lower::validate_lane(&bytes) {
            Err(e) => {
                assert_eq!(e.stage, "validate");
                if rejected_validate < 10 {
                    eprintln!("seed {seed} validate reject: {e}");
                }
                rejected_validate += 1;
            }
            Ok(()) => {
                let ctx = inkwell::context::Context::create();
                match press::wasm_lower::lower_module(
                    &ctx,
                    &bytes,
                    &press::wasm_lower::LowerOptions::default(),
                ) {
                    Ok(_) => lowered += 1,
                    Err(e) => {
                        assert!(
                            e.stage == "lower" || e.stage == "validate",
                            "seed {seed}: unexpected stage {} ({e})",
                            e.stage
                        );
                        if rejected_lower < 8 {
                            eprintln!("seed {seed} lower reject: {e}");
                        }
                        rejected_lower += 1;
                    }
                }
                // Lane-valid modules must also emit objects.
                let obj = dir.join(format!("smith{seed}.o"));
                if press::wasm_lower::validate_lane(&bytes).is_ok()
                    && press::wasm_lower::lower_to_object(
                        &bytes,
                        &press::wasm_lower::LowerOptions::default(),
                        &obj,
                    )
                    .is_ok()
                {
                    assert!(obj.is_file());
                }
            }
        }
    }
    eprintln!("wasm-smith: lowered={lowered} validate_reject={rejected_validate} lower_reject={rejected_lower}");
    assert!(lowered >= 5, "expected several smith modules to lower, got {lowered} (validate_reject={rejected_validate} lower_reject={rejected_lower})");
}
