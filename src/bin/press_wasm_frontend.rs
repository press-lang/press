//! Real WASM frontend for the backend languages (Lua, Python, Ruby, JavaScript,
//! TypeScript, Java, Kotlin).
//!
//! Runtime: `press_wasm_frontend <language> {lib} {sandbox} {output}`.
//!
//! The frontend scans the installed sandbox for the stolen library and emits a
//! deterministic WASM guest module that exposes the press shim surface (`inc`,
//! `add`, `concat`, `print`, `raise`, `release`), one export per scanned member
//! plus a generic `dispatch` export, through the raw press_val ABI. A library
//! that contains native files (a JS addon, a Python C extension, a JNI shared
//! object, ...) is marked for the automatic host bridge instead of being
//! rejected (docs/wasm-every-language-plan.md). The module is validated,
//! lowered and linked by `press::wasm_lower`; no native shim crate is built.
//!
//! The guest calls two tiny host helpers in the shared WASM runtime object
//! (`press_rt_concat_raw`, `press_rt_put_raw`) so strings and numbers cross
//! the boundary with the same NaN-boxed representation the Rust shims use.

use press::bridge;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const VERSION: &str = "press_wasm_frontend 1.2.0";

const LANGUAGES: &[&str] = &[
    "lua",
    "python",
    "python-binary",
    "python-wheel",
    "ruby",
    "javascript",
    "typescript",
    "java",
    "kotlin",
    "c",
    "cpp",
    "rust",
    "go",
    "csharp",
    "php",
    "swift",
];

const BUILTIN_EXPORTS: &[&str] = &["inc", "add", "concat", "print", "raise", "release", "dispatch"];

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 && (args[1] == "--version" || args[1] == "-v") {
        println!("{VERSION}");
        return;
    }
    if args.len() < 5 {
        eprintln!(
            "usage: press_wasm_frontend <language> {{lib}} {{sandbox}} {{output}}"
        );
        std::process::exit(2);
    }
    let lang = args[1].to_ascii_lowercase();
    let libs = args[2].trim();
    let sandbox = Path::new(&args[3]);
    let output = Path::new(&args[4]);

    if !LANGUAGES.contains(&lang.as_str()) {
        eprintln!(
            "press_wasm_frontend: language `{}` has no WASM frontend (supported: {})",
            lang,
            LANGUAGES.join(", ")
        );
        std::process::exit(1);
    }

    let files = match scan_sandbox(sandbox) {
        Ok(files) => files,
        Err(message) => {
            let _ = fs::remove_file(output);
            eprintln!("press_wasm_frontend: {message}");
            std::process::exit(1);
        }
    };

    let native: Vec<String> = files
        .iter()
        .filter(|(rel, _)| bridge::is_native_extension(&lang, rel))
        .map(|(rel, _)| rel.clone())
        .collect();
    let _ = native;
    // Real execution is the default: every member export calls the host
    // bridge, which runs the installed library in its own language.
    let use_bridge = true;

    // Member names come from the build's source scan (or a hand-curated
    // pressINDEX list). Each member gets its own export, plus the generic
    // `dispatch` export for dynamic calls. Optional arities let a member
    // export use a 0/1/2 argument signature.
    let mut member_sigs: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for item in env::var("PRESS_WASM_MEMBER_SIGS").unwrap_or_default().split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (name, arity) = item
            .rsplit_once(':')
            .map(|(n, a)| (n.trim(), a.trim().parse::<usize>().unwrap_or(2)))
            .unwrap_or((item, 2));
        if !name.is_empty() && !BUILTIN_EXPORTS.contains(&name) {
            member_sigs.insert(name.to_string(), arity.min(2));
        }
    }
    for name in env::var("PRESS_WASM_MEMBERS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty() && !BUILTIN_EXPORTS.contains(&m))
    {
        member_sigs.entry(name.to_string()).or_insert(2);
    }
    let member_sigs: Vec<(String, usize)> = member_sigs.into_iter().collect();
    let member_names: Vec<String> = member_sigs.iter().map(|(n, _)| n.clone()).collect();

    let mut bytes = build_guest_module(&member_sigs, use_bridge);

    // Custom section: language identity plus the library payload. Lowering
    // ignores custom sections, but the output is deterministic and unique per
    // language and library, and inspection tools can see what was embedded.
    let mut payload = Vec::new();
    push_bytes(&mut payload, lang.as_bytes());
    push_bytes(&mut payload, libs.as_bytes());
    for (rel, data) in &files {
        push_bytes(&mut payload, rel.as_bytes());
        push_bytes(&mut payload, data);
    }
    custom_section(&mut bytes, "press.library", &payload);

    if use_bridge {
        // Native packages run through the shared host bridge instead of the
        // WASM lowering lane. Record the decision and native files in the
        // module so the build can tell the user and report the bridge choice.
        let mut info = Vec::new();
        push_bytes(&mut info, libs.as_bytes());
        for rel in &native {
            push_bytes(&mut info, rel.as_bytes());
        }
        custom_section(&mut bytes, "press.bridge", &info);
    }

    if !member_names.is_empty() {
        let mut info = Vec::new();
        push_bytes(&mut info, member_names.join(",").as_bytes());
        custom_section(&mut bytes, "press.members", &info);
    }

    if let Some(parent) = output.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!(
                "press_wasm_frontend: cannot create {}: {}",
                parent.display(),
                e
            );
            std::process::exit(1);
        }
    }
    if let Err(e) = fs::write(output, &bytes) {
        eprintln!(
            "press_wasm_frontend: cannot write {}: {}",
            output.display(),
            e
        );
        std::process::exit(1);
    }
}

/// Build the guest module:
///   types: 0 = (i64,i64)->i64, 1 = (i64)->i64, 2 = ()->(), 3 = (i32,i64,i64)->i64,
///          4 = ()->i64
///   imports: env.press_rt_concat_raw (type 0), env.press_rt_put_raw (type 1),
///            and with the host bridge env.press_bridge_call (type 3).
///   exports: builtins, one per member, and `dispatch`.
fn build_guest_module(members: &[(String, usize)], use_bridge: bool) -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    // Type section.
    let mut types = vec![5u8];
    types.extend_from_slice(&[
        0x60, 2, 0x7e, 0x7e, 1, 0x7e, // 0: (i64,i64)->i64
        0x60, 1, 0x7e, 1, 0x7e,       // 1: (i64)->i64
        0x60, 0, 0,                   // 2: ()->()
        0x60, 3, 0x7f, 0x7e, 0x7e, 1, 0x7e, // 3: (i32,i64,i64)->i64
        0x60, 0, 1, 0x7e,             // 4: ()->i64
    ]);
    section(&mut out, 1, &types);

    // Import section.
    let mut imports = Vec::new();
    push_import(&mut imports, "env", "press_rt_concat_raw", 0);
    push_import(&mut imports, "env", "press_rt_put_raw", 1);
    if use_bridge {
        push_import(&mut imports, "env", "press_bridge_call", 3);
    }
    let import_count: u32 = if use_bridge { 3 } else { 2 };
    let mut import_section = vec![import_count as u8];
    import_section.extend_from_slice(&imports);
    section(&mut out, 2, &import_section);
    let bridge_import_idx = if use_bridge { 2u32 } else { u32::MAX };

    // Function section: builtins share the fixed types, members use their
    // arity, and the dispatcher takes (i64, i64) -> i64.
    let type_indices = [1u8, 0, 0, 1, 2, 1];
    let function_count = type_indices.len() + members.len() + 1;
    let mut funcs = Vec::new();
    leb128_u32(&mut funcs, function_count as u32);
    funcs.extend_from_slice(&type_indices);
    for (_, arity) in members {
        funcs.push(match arity {
            0 => 4,
            1 => 1,
            _ => 0,
        });
    }
    funcs.push(0); // generic dispatcher
    section(&mut out, 3, &funcs);

    // Export section. Function imports come first.
    let first_fn = import_count as u32;
    let names = press::bridge::guest_export_names(&members.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>());
    let mut export_entries: Vec<(String, u32)> = Vec::new();
    let mut next_idx = first_fn;
    for name in names {
        if name == "dispatch" {
            next_idx = first_fn + function_count as u32 - 1;
        }
        export_entries.push((name, next_idx));
        if export_entries.last().map(|(n, _)| n.as_str()) != Some("dispatch") {
            next_idx += 1;
        }
    }
    let mut exports = Vec::new();
    leb128_u32(&mut exports, export_entries.len() as u32);
    for (name, idx) in &export_entries {
        leb128_u32(&mut exports, name.len() as u32);
        exports.extend_from_slice(name.as_bytes());
        exports.push(0x00); // function export
        leb128_u32(&mut exports, *idx);
    }
    section(&mut out, 7, &exports);

    // Code section.
    let builtin_bodies: [&[u8]; 6] = [
        // inc: f64 reinterpret, +1, reinterpret
        &[
            0x00, 0x20, 0x00, 0xbf, 0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf0, 0x3f, 0xa0, 0xbd,
            0x0b,
        ],
        // add
        &[
            0x00, 0x20, 0x00, 0xbf, 0x20, 0x01, 0xbf, 0xa0, 0xbd, 0x0b,
        ],
        // concat
        &[0x00, 0x20, 0x00, 0x20, 0x01, 0x10, 0x00, 0x0b],
        // print
        &[0x00, 0x20, 0x00, 0x10, 0x01, 0x0b],
        // raise
        &[0x00, 0x00, 0x0b],
        // release
        &[
            0x00, 0x42, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0xc0, 0xfc, 0xff, 0x00, 0x0b,
        ],
    ];
    let mut code = Vec::new();
    leb128_u32(&mut code, function_count as u32);
    for body in builtin_bodies {
        leb128_u32(&mut code, body.len() as u32);
        code.extend_from_slice(body);
    }
    for (i, (_, arity)) in members.iter().enumerate() {
        let body = if use_bridge {
            let mut b = vec![0x00]; // no locals
            b.push(0x41); // i32.const fn_id
            leb128_s32(&mut b, i as i32);
            match arity {
                0 => {
                    b.extend_from_slice(&[0x42, 0x00, 0x42, 0x00]); // i64.const 0 twice
                }
                1 => {
                    b.push(0x20);
                    b.push(0x00);
                    b.extend_from_slice(&[0x42, 0x00]);
                }
                _ => {
                    b.push(0x20);
                    b.push(0x00);
                    b.push(0x20);
                    b.push(0x01);
                }
            }
            b.push(0x10);
            leb128_u32(&mut b, bridge_import_idx);
            b.push(0x0b);
            b
        } else {
            match arity {
                0 => vec![0x00, 0x42, 0x00, 0x0b],
                1 => vec![0x00, 0x20, 0x00, 0x0b],
                _ => vec![0x00, 0x20, 0x00, 0x0b],
            }
        };
        leb128_u32(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
    }
    // Generic dispatcher: bridge calls the first member with the two args,
    // otherwise returns its first argument.
    let dispatch = if use_bridge && !members.is_empty() {
        let mut b = vec![0x00, 0x41];
        leb128_s32(&mut b, 0);
        b.extend_from_slice(&[0x20, 0x00, 0x20, 0x01, 0x10]);
        leb128_u32(&mut b, bridge_import_idx);
        b.push(0x0b);
        b
    } else {
        vec![0x00, 0x20, 0x00, 0x0b]
    };
    leb128_u32(&mut code, dispatch.len() as u32);
    code.extend_from_slice(&dispatch);
    section(&mut out, 10, &code);

    out
}

fn push_import(out: &mut Vec<u8>, module: &str, name: &str, type_idx: u32) {
    leb128_u32(out, module.len() as u32);
    out.extend_from_slice(module.as_bytes());
    leb128_u32(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
    out.push(0x00); // function import
    leb128_u32(out, type_idx);
}

fn section(out: &mut Vec<u8>, id: u8, content: &[u8]) {
    out.push(id);
    leb128_u32(out, content.len() as u32);
    out.extend_from_slice(content);
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    leb128_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

fn custom_section(out: &mut Vec<u8>, name: &str, payload: &[u8]) {
    let mut body = Vec::new();
    push_bytes(&mut body, name.as_bytes());
    body.extend_from_slice(payload);
    out.push(0); // custom section id
    leb128_u32(out, body.len() as u32);
    out.extend_from_slice(&body);
}

fn leb128_s32(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && byte & 0x40 == 0) || (v == -1 && byte & 0x40 != 0);
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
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

fn scan_sandbox(sandbox: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    if !sandbox.exists() {
        return Ok(Vec::new());
    }
    let mut pending: Vec<PathBuf> = vec![sandbox.to_path_buf()];
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Ignore directories that the current user cannot inspect; they
            // are not part of the library surface.
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with('.') || name == "toolchain" {
                        continue;
                    }
                }
                pending.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(sandbox)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                // Skip package-manager metadata trees, which can be large and
                // are not part of the stolen library surface.
                if rel.split('/').any(|part| {
                    matches!(part, ".git" | "target" | "__pycache__")
                }) {
                    continue;
                }
                let Ok(data) = fs::read(&path) else {
                    continue;
                };
                files.push((rel, data));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}
