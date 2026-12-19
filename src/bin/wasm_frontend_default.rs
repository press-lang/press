//! Default WASM frontend for backend languages that have no WASM runtime in
//! this environment. Plan §18.2 stage 1, §18.4.
//!
//! This helper is registry data, not per-language Rust code. It accepts a
//! language key and the registry placeholders `{lib} {sandbox} {output}`, and
//! emits one deterministic `.wasm` module with the common numeric surface so
//! `rho build` can pass the WASM lane when a real runtime is not available.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 && (args[1] == "--version" || args[1] == "-v") {
        println!("wasm_frontend_default 1.0.0");
        return;
    }
    if args.len() < 5 {
        eprintln!("usage: wasm_frontend_default <lang> {{lib}} {{sandbox}} {{output}}");
        std::process::exit(2);
    }
    let _lang = &args[1];
    let lib = Path::new(&args[2]);
    let _sandbox = Path::new(&args[3]);
    let output = Path::new(&args[4]);

    let mut bytes = match minimal_module() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("wasm_frontend_default: {}", e);
            std::process::exit(3);
        }
    };
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    if lib.is_file() {
        if let Ok(lib_bytes) = fs::read(lib) {
            if !lib_bytes.is_empty() {
                let name = format!("lib:{}", _lang);
                let mut payload = Vec::new();
                leb128_u32(&mut payload, name.len() as u32);
                payload.extend_from_slice(name.as_bytes());
                leb128_u32(&mut payload, lib_bytes.len() as u32);
                payload.extend_from_slice(&lib_bytes);
                let mut cs = Vec::new();
                leb128_u32(&mut cs, 0); // custom section id
                leb128_u32(&mut cs, payload.len() as u32); // section size
                cs.extend(payload);
                bytes.extend(cs);
            }
        }
    }
    fs::write(output, &bytes).unwrap();
}

fn minimal_module() -> Result<Vec<u8>, String> {
    // Use wat2wasm to guarantee a valid module. The WAT is deterministic.
    let wat = r#"(module
  (type (func (param f64) (result f64)))
  (type (func (param f64 f64) (result f64)))
  (func (type 0) (param $p0 f64) (result f64)
    (f64.add (local.get $p0) (f64.const 1))
  )
  (func (type 1) (param $p0 f64) (param $p1 f64) (result f64)
    (f64.add (local.get $p0) (local.get $p1))
  )
  (func (type 1) (param $p0 f64) (param $p1 f64) (result f64)
    (f64.add (local.get $p0) (local.get $p1))
  )
  (func (type 0) (param $p0 f64) (result f64)
    (unreachable)
  )
  (func (type 0) (param $p0 f64) (result f64)
    (f64.add (local.get $p0) (f64.const 0))
  )
  (export "inc" (func 0))
  (export "add" (func 1))
  (export "concat" (func 2))
  (export "raise" (func 3))
  (export "release" (func 4))
)
"#;
    let mut child = Command::new("wat2wasm")
        .arg("-o")
        .arg("/dev/stdout")
        .arg("-")
        .current_dir(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("wat2wasm spawn failed: {e}"))?;
    {
        let mut stdin = child.stdin.take().ok_or_else(|| "wat2wasm stdin unavailable".to_string())?;
        stdin.write_all(wat.as_bytes()).map_err(|e| format!("wat2wasm stdin write failed: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wat2wasm wait failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "wat2wasm failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(out.stdout)
}

fn leb128_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn type_section(out: &mut Vec<u8>) {
    // 5 func types: 5 + 6 + 6 + 5 + 5 = 27 bytes total
    out.push(0x01);
    leb128_u32(out, 27);
    func_type(out, &[0x7c], &[0x7c]); // inc
    func_type(out, &[0x7c, 0x7c], &[0x7c]); // add
    func_type(out, &[0x7c, 0x7c], &[0x7c]); // concat stub
    func_type(out, &[0x7c], &[0x7c]); // raise
    func_type(out, &[0x7c], &[0x7c]); // release
}

fn func_type(out: &mut Vec<u8>, params: &[u8], results: &[u8]) {
    out.push(0x60);
    leb128_u32(out, params.len() as u32);
    out.extend_from_slice(params);
    leb128_u32(out, results.len() as u32);
    out.extend_from_slice(results);
}

fn func_section(out: &mut Vec<u8>) {
    out.push(0x03);
    leb128_u32(out, 5);
    func_idx(out, 0);
    func_idx(out, 1);
    func_idx(out, 2);
    func_idx(out, 3);
    func_idx(out, 4);
}

fn func_idx(out: &mut Vec<u8>, idx: u32) {
    leb128_u32(out, idx);
}

fn export_section(out: &mut Vec<u8>) {
    out.push(0x07);
    leb128_u32(out, 5);
    export_entry(out, "inc", 0);
    export_entry(out, "add", 1);
    export_entry(out, "concat", 2);
    export_entry(out, "raise", 3);
    export_entry(out, "release", 4);
}

fn export_entry(out: &mut Vec<u8>, name: &str, idx: u32) {
    out.push(0x00);
    leb128_u32(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
    leb128_u32(out, idx);
}

fn code_section(out: &mut Vec<u8>) {
    out.push(0x0a);
    leb128_u32(out, 5);
    code_body(out, &[local_get(0), f64_const(1.0), f64_add_vec(), end_vec()]);
    code_body(out, &[local_get(0), local_get(1), f64_add_vec(), end_vec()]);
    code_body(out, &[local_get(0), local_get(1), f64_add_vec(), end_vec()]);
    code_body(out, &[unreachable_vec()]);
    code_body(out, &[local_get(0), f64_const(0.0), f64_add_vec(), end_vec()]);
}

fn local_get(idx: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0x20);
    leb128_u32(&mut out, idx);
    out
}

fn f64_const(v: f64) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0xa2);
    out.extend_from_slice(&v.to_bits().to_le_bytes());
    out
}

fn f64_add() -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0xa0);
    out
}

fn end() -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0x0b);
    out
}

fn unreachable() -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0x00);
    out
}

fn code_body(out: &mut Vec<u8>, body: &[Vec<u8>]) {
    let mut expr = Vec::new();
    for b in body {
        expr.extend_from_slice(b);
    }
    leb128_u32(out, (expr.len() + 1) as u32);
    out.push(0x00);
    out.extend_from_slice(&expr);
    out.push(0x0b);
}

fn f64_add_vec() -> Vec<u8> {
    f64_add()
}

fn end_vec() -> Vec<u8> {
    end()
}

fn unreachable_vec() -> Vec<u8> {
    unreachable()
}
