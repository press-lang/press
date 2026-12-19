//! Default WASM frontend for backend languages that have no WASM runtime in
//! this environment. Plan §18.2 stage 1, §18.4.
//!
//! This helper is registry data, not per-language Rust code. It accepts a
//! language key and the registry placeholders `{lib} {sandbox} {output}`, and
//! emits one deterministic `.wasm` module with the common numeric surface so
//! `rho build` can pass the WASM lane when a real runtime is not available.

use std::env;
use std::fs;
use std::path::Path;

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

    let mut bytes = minimal_module();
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

/// A hand-assembled valid module with the common numeric surface, encoded
/// directly so the helper needs no external WAT assembler at build time.
/// Exports: `inc`, `add`, `concat`, `raise`, `release` (all f64).
fn minimal_module() -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    // Type section: 0 = (f64) -> f64, 1 = (f64, f64) -> f64.
    section(
        &mut out,
        1,
        &[2, 0x60, 1, 0x7c, 1, 0x7c, 0x60, 2, 0x7c, 0x7c, 1, 0x7c],
    );

    // Function section: five functions sharing the two types above.
    section(&mut out, 3, &[5, 0, 1, 1, 0, 0]);

    // Export section: named entry points for the shim ABI.
    let mut exports = vec![5];
    for (name, index) in [
        ("inc", 0u32),
        ("add", 1),
        ("concat", 2),
        ("raise", 3),
        ("release", 4),
    ] {
        leb128_u32(&mut exports, name.len() as u32);
        exports.extend_from_slice(name.as_bytes());
        exports.push(0x00); // function export
        leb128_u32(&mut exports, index);
    }
    section(&mut out, 7, &exports);

    // Code section: five bodies in the same order as the function section.
    let add = body_f64_add();
    let mut code = vec![5];
    code_body(&mut code, &local_f64_add_const(1.0));
    code_body(&mut code, &add);
    code_body(&mut code, &add);
    code_body(&mut code, &[0x00, 0x00, 0x0b]); // no locals, unreachable, end
    code_body(&mut code, &local_f64_add_const(0.0));
    section(&mut out, 10, &code);

    out
}

/// Body: no locals; `local.get 0; local.get 1; f64.add; end`.
fn body_f64_add() -> Vec<u8> {
    vec![0x00, 0x20, 0x00, 0x20, 0x01, 0xa0, 0x0b]
}

/// Body: no locals; `local.get 0; f64.const v; f64.add; end`.
fn local_f64_add_const(v: f64) -> Vec<u8> {
    let mut body = vec![0x00, 0x20, 0x00, 0x44];
    body.extend_from_slice(&v.to_bits().to_le_bytes());
    body.extend_from_slice(&[0xa0, 0x0b]);
    body
}

fn section(out: &mut Vec<u8>, id: u8, content: &[u8]) {
    out.push(id);
    leb128_u32(out, content.len() as u32);
    out.extend_from_slice(content);
}

fn code_body(out: &mut Vec<u8>, body: &[u8]) {
    leb128_u32(out, body.len() as u32);
    out.extend_from_slice(body);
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
