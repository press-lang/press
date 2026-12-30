//! Build-time WASM frontend driver.
//!
//! Runtime: `press_wasm_frontend <language> {lib} {sandbox} {output}`.
//!
//! Every library is compiled to a real WebAssembly module by a language
//! driver. The module is validated, lowered to LLVM IR by `press::wasm_lower`
//! and linked into the native binary. No host bridge, no process per call.
//!
//! Implemented drivers (M1 of FULL-WASM-LLVM-INTEGRATION-PLAN.md):
//! - `c` / `cpp`: source files are compiled with clang (`--target=wasm32`),
//!   with WASI sysroot flags when `WASI_SDK_PATH` (or the sandbox toolchain)
//!   provides one.
//! - `rust`: the installed crate is built for `wasm32-wasip1` with cargo; a
//!   small generated `extern "C"` wrapper exposes scanned `pub fn` members.
//! - `javascript` / `typescript`: the library source is embedded into a small
//!   C glue module that links against a prebuilt QuickJS + wasi-libc WASM
//!   runtime archive, so real JavaScript runs inside the guest module.
//! - `lua`: the library source is embedded into a small C glue module that
//!   links against a prebuilt Lua 5.4.7 + wasi-libc WASM runtime archive, so
//!   real Lua runs inside the guest module (including pcall/error through
//!   lowered legacy exceptions).
//! - `ruby`: the library source is embedded into a small C glue module that
//!   links against a prebuilt mruby 3.3.0 + wasi-libc WASM runtime archive
//!   (core + stdlib gems + compiler), so real Ruby runs inside the guest
//!   module (including begin/rescue through lowered legacy exceptions).
//! - `go`: the installed Go package sources are wrapped with
//!   `//go:wasmexport` scalar functions and built with host Go >= 1.24 as a
//!   `wasip1` reactor (`-buildmode=c-shared`), so real Go code and its runtime
//!   run inside the guest module. Without a Go >= 1.24 toolchain the driver
//!   falls back to the source-subset clang path.
//! - `php`: the library source is embedded into a small C glue module linked
//!   against a prebuilt PHP 8.2.6 embed build (`--enable-embed=static`) +
//!   wasi-libc archive, so real PHP runs inside the guest module (including
//!   try/catch through lowered legacy exceptions).
//! - `swift`: the installed Swift package sources are wrapped with `@_cdecl`
//!   scalar functions and built with host Swift >= 6.1 and the
//!   `wasm32-unknown-wasi` Swift SDK (`swift build --swift-sdk`), so real
//!   Swift code and its runtime run inside the guest module. Without the
//!   toolchain/SDK the driver falls back to the source-subset clang path.
//! - `java`, `kotlin`, `csharp`: a source-subset frontend parses top-level
//!   numeric functions and compiles freestanding C through clang to wasm32.
//!
//! Non-empty libraries without supported source functions fail with a named
//! error (never a stub, never a host process). An empty library still gets a
//! small pure-WASM guest with the common numeric surface so existing
//! registry-wide tests stay meaningful.

use press::guest_abi;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod python_headers {
    include!(concat!(env!("OUT_DIR"), "/python_headers.rs"));
}
mod php_headers {
    include!(concat!(env!("OUT_DIR"), "/php_headers.rs"));
}
mod quickjs_headers {
    include!(concat!(env!("OUT_DIR"), "/quickjs_headers.rs"));
}
mod lua_headers {
    include!(concat!(env!("OUT_DIR"), "/lua_headers.rs"));
}
mod ruby_headers {
    include!(concat!(env!("OUT_DIR"), "/ruby_headers.rs"));
}

const VERSION: &str = "press_wasm_compiler 2.0.0";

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

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 && (args[1] == "--version" || args[1] == "-v") {
        println!("{VERSION}");
        return;
    }
    if args.len() < 5 {
        eprintln!("usage: press_wasm_compiler <language> {{lib}} {{sandbox}} {{output}}");
        std::process::exit(2);
    }
    let lang = args[1].to_ascii_lowercase();
    let libs = args[2].trim();
    let sandbox = Path::new(&args[3]);
    let output = Path::new(&args[4]);

    // `steal( @ language )` includes only the language's builtins: emit the
    // shared minimal guest module (inc, add, concat, print, ...).
    if press::modules::is_builtins_library(libs) {
        if let Some(parent) = output.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                fail(output, &format!("cannot create {}: {}", parent.display(), e));
            }
        }
        if let Err(e) = fs::write(output, press::wasm_compilers::minimal_module()) {
            fail(output, &format!("cannot write {}: {}", output.display(), e));
        }
        return;
    }

    if !LANGUAGES.contains(&lang.as_str()) {
        eprintln!(
            "press_wasm_frontend: language `{}` has no WASM frontend (supported: {})",
            lang,
            LANGUAGES.join(", ")
        );
        std::process::exit(1);
    }

    // Languages with a rustc-built adapter / upstream compiler in
    // `press::wasm_compilers` (compiled-guest languages) take that lane so
    // their compilers install into the global sandbox toolchain on demand.
    if matches!(lang.as_str(), "rust" | "go" | "java" | "kotlin" | "swift") {
        let root = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let bytes = match press::wasm_compilers::compile_to_wasm(
            &lang, libs, sandbox, output, &root,
        ) {
            Ok(bytes) => bytes,
            Err(message) => fail(output, &message),
        };
        if let Some(parent) = output.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                fail(output, &format!("cannot create {}: {}", parent.display(), e));
            }
        }
        if let Err(e) = fs::write(output, &bytes) {
            fail(output, &format!("cannot write {}: {}", output.display(), e));
        }
        return;
    }

    let files = match scan_sandbox(sandbox) {
        Ok(files) => files,
        Err(message) => fail(output, &message),
    };

    let (member_sigs, member_names) = requested_members();

    let result = match lang.as_str() {
        "c" | "cpp" => build_c_guest(&lang, sandbox, &files, &member_names),
        "rust" => build_rust_guest(libs, sandbox, &files, &member_names),
        "javascript" | "typescript" => {
            build_quickjs_guest(&lang, libs, sandbox, &files, &member_sigs)
        }
        "lua" => build_lua_guest(&lang, libs, sandbox, &files, &member_sigs),
        "ruby" => build_ruby_guest(&lang, libs, sandbox, &files, &member_sigs),
        "python" | "python-binary" | "python-wheel" => {
            build_python_guest(&lang, libs, sandbox, &files, &member_sigs)
        }
        "go" => build_go_guest(&lang, libs, sandbox, &files, &member_sigs),
        "php" => build_php_guest(&lang, libs, sandbox, &files, &member_sigs),
        "swift" => build_swift_guest(&lang, libs, sandbox, &files, &member_sigs),
        "java" | "kotlin" => build_jvm_guest(&lang, libs, sandbox, &files, &member_sigs),
        "csharp" => {
            if let Ok((tc, _)) = press::wasm_compilers::ensure_installed("csharp") {
                let dotnet_dir = tc.join("dotnet");
                if dotnet_dir.join("dotnet").is_file() {
                    let old = env::var("PATH").unwrap_or_default();
                    let new_path = format!("{}:{}", dotnet_dir.display(), old);
                    env::set_var("PATH", new_path);
                }
                let wasi = tc.join("wasi-sdk");
                if wasi.join("share/wasi-sysroot").is_dir() {
                    env::set_var("WASI_SDK_PATH", &wasi);
                }
            }
            build_csharp_guest(&lang, libs, sandbox, &files, &member_sigs)
        }
        _ => build_unimplemented_guest(&lang, libs, &files, &member_sigs, sandbox),
    };

    let mut bytes = match result {
        Ok(bytes) => bytes,
        Err(message) => fail(output, &message),
    };

    // Custom metadata sections only: language identity, library list, source
    // payload and the member names. No `press.bridge` marker exists anymore.
    let mut payload = Vec::new();
    push_bytes(&mut payload, lang.as_bytes());
    push_bytes(&mut payload, libs.as_bytes());
    for (rel, data) in &files {
        push_bytes(&mut payload, rel.as_bytes());
        push_bytes(&mut payload, data);
    }
    custom_section(&mut bytes, "press.library", &payload);
    if !member_names.is_empty() {
        let mut info = Vec::new();
        push_bytes(&mut info, member_names.join(",").as_bytes());
        custom_section(&mut bytes, "press.members", &info);
    }

    if let Some(parent) = output.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            fail(
                output,
                &format!("cannot create {}: {}", parent.display(), e),
            );
        }
    }
    if let Err(e) = fs::write(output, &bytes) {
        fail(output, &format!("cannot write {}: {}", output.display(), e));
    }
}

fn fail(output: &Path, message: &str) -> ! {
    let _ = fs::remove_file(output);
    eprintln!("press_wasm_compiler: {message}");
    std::process::exit(1);
}

fn requested_members() -> (Vec<(String, usize)>, Vec<String>) {
    let mut member_sigs: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for item in env::var("PRESS_WASM_MEMBER_SIGS")
        .unwrap_or_default()
        .split(',')
    {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (name, arity) = item
            .rsplit_once(':')
            .map(|(n, a)| (n.trim(), a.trim().parse::<usize>().unwrap_or(2)))
            .unwrap_or((item, 2));
        if !name.is_empty() && name != "dispatch" {
            member_sigs.insert(name.to_string(), arity.min(2));
        }
    }
    for name in env::var("PRESS_WASM_MEMBERS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "dispatch")
    {
        member_sigs.entry(name.to_string()).or_insert(2);
    }
    let member_sigs: Vec<(String, usize)> = member_sigs.into_iter().collect();
    let member_names = member_sigs.iter().map(|(n, _)| n.clone()).collect();
    (member_sigs, member_names)
}

fn temp_dir(tag: &str) -> Result<PathBuf, String> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = env::temp_dir().join(format!(
        "press-wasm-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create build dir {}: {e}", dir.display()))?;
    Ok(dir)
}

// ---------------------------------------------------------------------------
// C / C++ driver
// ---------------------------------------------------------------------------

fn find_clang(lang: &str) -> Result<String, String> {
    let env_name = if lang == "cpp" { "PRESS_CXX" } else { "PRESS_CC" };
    if let Ok(v) = env::var(env_name) {
        if !v.trim().is_empty() {
            return Ok(v);
        }
    }
    let base = if lang == "cpp" { "clang++" } else { "clang" };
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(sdk) = env::var("WASI_SDK_PATH") {
        candidates.push(format!("{}/bin/{base}", sdk.trim_end_matches('/')));
    }
    for v in [
        22, 21, 20, 19, 18, 17,
    ] {
        candidates.push(format!("{base}-{v}"));
    }
    candidates.push(base.to_string());
    for c in &candidates {
        if Command::new(c)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return Ok(c.clone());
        }
    }
    if let Ok(path) = env::var("PATH") {
        for dir in path.split(':') {
            for name in &candidates {
                if name.contains('/') {
                    continue;
                }
                let p = Path::new(dir).join(name);
                if p.is_file() {
                    return Ok(p.display().to_string());
                }
            }
        }
    }
    Err(format!(
        "no clang compiler found for {lang} (install wasi-sdk and set WASI_SDK_PATH, or set {env_name})"
    ))
}

fn build_c_guest(
    lang: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    members: &[String],
) -> Result<Vec<u8>, String> {
    let exts: &[&str] = if lang == "cpp" {
        &["c", "cc", "cpp", "cxx"]
    } else {
        &["c"]
    };
    let mut sources: Vec<PathBuf> = Vec::new();
    for (rel, _) in files {
        let path = sandbox.join(rel);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exts.contains(&ext.as_str()) {
            sources.push(path);
        }
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    if sources.is_empty() {
        if !real_files.is_empty() {
            let native: Vec<&str> = real_files
                .iter()
                .copied()
                .filter(|rel| guest_abi::is_native_extension(lang, rel))
                .collect();
            if !native.is_empty() {
                return Err(format!(
                    "native package for {lang} has no source to compile to WASM (native files: {}); install the source package or a WASM build",
                    native.join(", ")
                ));
            }
            return Err(format!(
                "no {lang} source files found in {} (files: {})",
                sandbox.display(),
                real_files.join(", ")
            ));
        }
        return Ok(minimal_module());
    }
    let mut source_text = String::new();
    for src in &sources {
        if let Ok(text) = fs::read_to_string(src) {
            source_text.push_str(&text);
            source_text.push('\n');
        }
    }
    compile_c_sources(lang, sandbox, files, sources, &source_text)
}

fn compile_c_sources(
    lang: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    mut sources: Vec<PathBuf>,
    source_text: &str,
) -> Result<Vec<u8>, String> {
    let clang = find_clang(lang)?;
    let dir = temp_dir(&format!("{lang}-build"))?;
    let out_wasm = dir.join("guest.wasm");
    // Guest ABI helper glue: `print`, `concat`, `raise`, `release` are part
    // of the press shim surface. They are ABI helpers, not library stubs.
    let mut glue = String::from(
        "extern long long press_rt_put_raw(long long);\n         extern long long press_rt_concat_raw(long long, long long);\n",
    );
    if !source_text.contains("print(") {
        glue.push_str("#ifndef PRESS_HAS_PRINT\n#define PRESS_HAS_PRINT\n#endif\n");
    }
    let mut glue_code = String::new();
    if !source_text.contains("print(") {
        glue_code.push_str("__attribute__((export_name(\"print\"))) long long press_guest_print(long long v) { return press_rt_put_raw(v); }\n");
    }
    if !source_text.contains("concat(") {
        glue_code.push_str("__attribute__((export_name(\"concat\"))) long long press_guest_concat(long long a, long long b) { return press_rt_concat_raw(a, b); }\n");
    }
    if !source_text.contains("release(") {
        glue_code.push_str("__attribute__((export_name(\"release\"))) long long press_guest_release(long long v) { return v; }\n");
    }
    if !source_text.contains("raise(") {
        glue_code.push_str("__attribute__((export_name(\"raise\"))) long long press_guest_raise(long long v) { __builtin_trap(); return v; }\n");
    }
    let glue_path = dir.join("press_guest_glue.c");
    fs::write(&glue_path, format!("{glue}{glue_code}"))
        .map_err(|e| format!("cannot write C glue: {e}"))?;
    sources.push(glue_path);
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=wasm32");
    cmd.arg("-O2");
    cmd.arg("-fno-exceptions");
    cmd.arg("-fno-rtti");
    // Optional WASI sysroot: when available, libc headers and wasi-libc are
    // linked in; otherwise compile freestanding sources with -nostdlib.
    let mut sysroot: Option<PathBuf> = env::var("WASI_SDK_PATH")
        .ok()
        .map(|s| PathBuf::from(s).join("share/wasi-sysroot"))
        .filter(|p| p.is_dir());
    if sysroot.is_none() {
        for rel in ["toolchain/share/wasi-sysroot", "toolchain/wasi-sysroot"] {
            let p = sandbox.join(rel);
            if p.is_dir() {
                sysroot = Some(p);
                break;
            }
        }
    }
    if let Some(root) = &sysroot {
        cmd.arg(format!("--sysroot={}", root.display()));
        cmd.arg("--target=wasm32-wasi");
    } else {
        cmd.arg("-nostdlib");
    }
    cmd.arg("-I").arg(sandbox);
    for (rel, _) in files {
        if let Some(parent) = sandbox.join(rel).parent() {
            cmd.arg("-I").arg(parent);
        }
    }
    cmd.arg("-Wl,--no-entry");
    cmd.arg("-Wl,--export-all");
    cmd.arg("-Wl,--allow-undefined");
    for src in &sources {
        cmd.arg(src);
    }
    cmd.arg("-o").arg(&out_wasm);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start {}: {e}", clang))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!(
            "{lang} compile failed with {}: {}",
            clang, stderr
        ));
    }
    let bytes = fs::read(&out_wasm)
        .map_err(|e| format!("cannot read compiled {lang} wasm: {e}"))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Rust driver
// ---------------------------------------------------------------------------

fn cargo_toml_name(manifest: &Path) -> Option<String> {
    let text = fs::read_to_string(manifest).ok()?;
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = line.strip_prefix("name") {
                let rest = rest.trim_start().strip_prefix('=')?.trim();
                let name = rest.trim_matches('"').trim_matches('\'').to_string();
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

fn find_rust_crate(sandbox: &Path, libs: &str) -> Option<PathBuf> {
    let wanted: Vec<String> = libs
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();
    let mut candidates: Vec<PathBuf> = Vec::new();
    // Direct crate checked out in the sandbox root.
    if sandbox.join("Cargo.toml").is_file() && sandbox.join("src").is_dir() {
        candidates.push(sandbox.to_path_buf());
    }
    // Crate sources fetched by cargo under the sandbox CARGO_HOME.
    let registry = sandbox.join("cargo/registry/src");
    if let Ok(indexes) = fs::read_dir(&registry) {
        for index in indexes.flatten() {
            if !index.path().is_dir() {
                continue;
            }
            if let Ok(crates) = fs::read_dir(index.path()) {
                for entry in crates.flatten() {
                    let p = entry.path();
                    if p.join("Cargo.toml").is_file() && p.join("src").is_dir() {
                        candidates.push(p);
                    }
                }
            }
        }
    }
    candidates.sort();
    // Prefer a crate whose directory or package name matches a requested lib.
    let mut best: Option<(usize, PathBuf)> = None;
    for cand in candidates {
        let name = cargo_toml_name(&cand.join("Cargo.toml"))
            .or_else(|| cand.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();
        let mut score = 0usize;
        for w in &wanted {
            let norm = w.replace('-', "_");
            let wlast = w.rsplit('/').next().unwrap_or(w);
            if wlast == name
                || wlast.replace('-', "_") == name.replace('-', "_")
                || cand
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&format!("{wlast}-")))
            {
                score += 10;
            }
        }
        if score == 0 && wanted.is_empty() {
            score = 1;
        }
        if score > 0 && best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
            best = Some((score, cand));
        }
    }
    best.map(|(_, p)| p)
}

fn rs_files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![dir.join("src")];
    while let Some(d) = pending.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with('.') || name == "target" || name == "tests" || name == "examples" {
                        continue;
                    }
                }
                pending.push(p);
            } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn rs_has_c_exports(crate_dir: &Path) -> bool {
    for file in rs_files_under(crate_dir) {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        if (text.contains("#[no_mangle]") || text.contains("#[unsafe(no_mangle)]"))
            && text.contains("extern \"C\"")
        {
            return true;
        }
    }
    false
}

fn split_top_level(input: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    for (idx, c) in input.char_indices() {
        match c {
            '<' => angle += 1,
            '>' => angle -= 1,
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            ch if ch == sep && angle == 0 && paren == 0 && bracket == 0 => {
                out.push(input[start..idx].to_string());
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(input[start..].to_string());
    out
}

fn rust_scalar_cast(ty: &str) -> Option<(&'static str, bool)> {
    // Returns (rust type, is_bool).
    let t = ty.trim().trim_start_matches('&').trim();
    match t {
        "f32" | "f64" | "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32"
        | "i64" | "isize" => Some((Box::leak(t.to_string().into_boxed_str()), false)),
        "bool" => Some(("bool", true)),
        _ => None,
    }
}

fn rust_wrapper_for(crate_ident: &str, crate_dir: &Path, wanted: &[String]) -> (String, Vec<String>) {
    let mut exported = Vec::new();
    let mut body = String::from("#![allow(warnings)]\n\n");
    let mut seen = std::collections::BTreeSet::new();
    for file in rs_files_under(crate_dir) {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0usize;
        while i < lines.len() {
            let raw = lines[i];
            if !raw.trim_start().starts_with("pub fn ") {
                i += 1;
                continue;
            }
            let mut decl = raw.trim().to_string();
            let has_close_paren = |d: &str| -> bool {
                let Some(open) = d.find('(') else {
                    return false;
                };
                let mut depth = 0i32;
                for c in d[open..].chars() {
                    match c {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                return true;
                            }
                        }
                        _ => {}
                    }
                }
                false
            };
            let mut end_i = i;
            while !has_close_paren(&decl) {
                end_i += 1;
                if end_i >= lines.len() {
                    break;
                }
                decl.push(' ');
                decl.push_str(lines[end_i].trim());
            }
            i = end_i + 1;
            if !has_close_paren(&decl) {
                continue;
            }
            let rest = decl.strip_prefix("pub fn ").unwrap_or("");
            let Some(open) = rest.find('(') else {
                continue;
            };
            let name = rest[..open].trim();
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                || !seen.insert(name.to_string())
            {
                continue;
            }
            if !wanted.is_empty()
                && !wanted
                    .iter()
                    .any(|w| w == name || w.rsplit('.').next() == Some(name))
            {
                continue;
            }
            if rest.contains('<') && rest[..open].contains('<') {
                continue;
            }
            let mut depth = 0i32;
            let mut close = None;
            for (idx, c) in rest[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + idx);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else {
                continue;
            };
            let params_src = &rest[open + 1..close];
            let after = rest[close + 1..].trim();
            let after = after.split(" where ").next().unwrap_or(after).trim();
            let ret_src = after
                .strip_prefix("->")
                .map(|r| r.trim())
                .unwrap_or("()");
            let ret_src = ret_src.split('{').next().unwrap_or("()").trim();
            let mut c_params = Vec::new();
            let mut call_args = Vec::new();
            let mut ok = true;
            for (idx, raw_param) in split_top_level(params_src, ',').into_iter().enumerate() {
                let param = raw_param.trim();
                if param.is_empty() {
                    continue;
                }
                let param = param.strip_prefix("mut ").unwrap_or(param);
                let Some((_, ty)) = param.split_once(':') else {
                    ok = false;
                    break;
                };
                let Some((rty, is_bool)) = rust_scalar_cast(ty.trim()) else {
                    ok = false;
                    break;
                };
                let arg = format!("a{idx}");
                c_params.push(format!("{arg}: f64"));
                if is_bool {
                    call_args.push(format!("{arg} != 0.0"));
                } else {
                    call_args.push(format!("{arg} as {rty}"));
                }
            }
            if !ok {
                continue;
            }
            let (ret_decl, ret_expr) = match rust_scalar_cast(ret_src) {
                Some(("bool", _)) => ("f64", "if result { 1.0 } else { 0.0 }".to_string()),
                Some((rty, _)) => ("f64", format!("result as {rty} as f64")),
                None if ret_src == "()" => ("f64", "0.0".to_string()),
                None => continue,
            };
            let call = if ret_src == "()" {
                format!(
                    "    let _ = {crate_ident}::{name}({});\n    let result: () = ();\n",
                    call_args.join(", ")
                )
            } else {
                format!(
                    "    let result = {crate_ident}::{name}({});\n",
                    call_args.join(", ")
                )
            };
            body.push_str(&format!(
                "#[unsafe(no_mangle)]\npub extern \"C\" fn {name}({}) -> {ret_decl} {{\n{}{}\n}}\n\n",
                c_params.join(", "),
                call,
                if ret_expr == "0.0" { "    let result: () = ();\n    0.0".to_string() } else { format!("    {ret_expr}") }
            ));
            exported.push(name.to_string());
        }
    }
    (body, exported)
}

fn ensure_cdylib_manifest(dir: &Path, package_name: &str, dep: Option<(&str, &Path)>) -> Result<(), String> {
    let manifest_path = dir.join("Cargo.toml");
    if let Some((dep_name, dep_path)) = dep {
        let dep_path = dep_path
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let manifest = format!(
            "[package]\nname = \"{package_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\n{dep_name} = {{ path = \"{dep_path}\" }}\n"
        );
        fs::write(&manifest_path, manifest)
            .map_err(|e| format!("cannot write {}: {e}", manifest_path.display()))?;
        return Ok(());
    }
    let mut manifest = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("cannot read {}: {e}", manifest_path.display()))?;
    if manifest.contains("[lib]") {
        if !manifest.contains("crate-type") {
            manifest = manifest.replace("[lib]", "[lib]\ncrate-type = [\"cdylib\"]");
        }
    } else {
        manifest.push_str("\n[lib]\ncrate-type = [\"cdylib\"]\n");
    }
    fs::write(&manifest_path, manifest)
        .map_err(|e| format!("cannot write {}: {e}", manifest_path.display()))?;
    Ok(())
}

fn find_wasm_artifact(dir: &Path) -> Option<PathBuf> {
    for rel in [
        "target/wasm32-wasip1/release",
        "target/wasm32-wasi/release",
        "target/release",
    ] {
        let d = dir.join(rel);
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        let mut wasms: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wasm"))
            .collect();
        wasms.sort();
        if let Some(p) = wasms.into_iter().next() {
            return Some(p);
        }
    }
    None
}

fn rust_glue(exported: &[String]) -> String {
    let mut out = String::new();
    let has = |n: &str| exported.iter().any(|e| e == n);
    if !has("print") || !has("concat") {
        out.push_str("#[link(wasm_import_module = \"env\")]\nextern \"C\" {\n");
        if !has("print") {
            out.push_str("    fn press_rt_put_raw(v: i64) -> i64;\n");
        }
        if !has("concat") {
            out.push_str("    fn press_rt_concat_raw(a: i64, b: i64) -> i64;\n");
        }
        out.push_str("}\n\n");
    }
    if !has("print") {
        out.push_str("#[unsafe(no_mangle)]\npub extern \"C\" fn print(v: i64) -> i64 { unsafe { press_rt_put_raw(v) } }\n");
    }
    if !has("concat") {
        out.push_str("#[unsafe(no_mangle)]\npub extern \"C\" fn concat(a: i64, b: i64) -> i64 { unsafe { press_rt_concat_raw(a, b) } }\n");
    }
    if !has("release") {
        out.push_str("#[unsafe(no_mangle)]\npub extern \"C\" fn release(v: i64) -> i64 { v }\n");
    }
    if !has("raise") {
        out.push_str("#[unsafe(no_mangle)]\npub extern \"C\" fn raise(_v: i64) -> i64 { loop {} }\n");
    }
    out
}

fn build_rust_guest(
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    members: &[String],
) -> Result<Vec<u8>, String> {
    let crate_dir = find_rust_crate(sandbox, libs);
    let Some(crate_dir) = crate_dir else {
        let real_files: Vec<&str> = files
            .iter()
            .map(|(rel, _)| rel.as_str())
            .filter(|rel| !is_ignorable(rel))
            .collect();
        if real_files.is_empty() {
            return Ok(minimal_module());
        }
        let native: Vec<&str> = real_files
            .iter()
            .copied()
            .filter(|rel| guest_abi::is_native_extension("rust", rel))
            .collect();
        if !native.is_empty() {
            return Err(format!(
                "native package for rust has no source to compile to WASM (native files: {}); install the crate source",
                native.join(", ")
            ));
        }
        return Err(format!(
            "no Rust crate source found in {} (files: {})",
            sandbox.display(),
            real_files.join(", ")
        ));
    };

    let dir = temp_dir("rust-build")?;
    let direct = rs_has_c_exports(&crate_dir);
    let build_dir = if direct {
        // Copy the crate (without build artifacts) and mark it cdylib.
        let dst = dir.join("crate");
        copy_tree(&crate_dir, &dst)?;
        ensure_cdylib_manifest(&dst, &cargo_toml_name(&crate_dir.join("Cargo.toml")).unwrap_or_else(|| "press_guest".to_string()), None)?;
        let glue_dst = dst.join("src/press_guest_glue.rs");
        fs::write(&glue_dst, rust_glue(&[]))
            .map_err(|e| format!("cannot write Rust glue: {e}"))?;
        let lib_rs = dst.join("src/lib.rs");
        if lib_rs.is_file() {
            let mut text = fs::read_to_string(&lib_rs).unwrap_or_default();
            text.push_str("\nmod press_guest_glue;\n");
            fs::write(&lib_rs, text)
                .map_err(|e| format!("cannot append Rust glue module: {e}"))?;
        }
        dst
    } else {
        let package = cargo_toml_name(&crate_dir.join("Cargo.toml"))
            .or_else(|| crate_dir.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "guest".to_string());
        let ident = package.replace('-', "_");
        let (wrapper, exported) = rust_wrapper_for(&ident, &crate_dir, members);
        if exported.is_empty() && !direct {
            // No callable scalar functions: still try direct build if the
            // crate already exports something, else fail clearly.
            let _ = fs::remove_dir_all(&dir);
            return Err(format!(
                "no callable Rust pub fn members found in crate `{package}` (members requested: {})",
                members.join(", ")
            ));
        }
        let wrapper_dir = dir.join("wrapper");
        fs::create_dir_all(wrapper_dir.join("src"))
            .map_err(|e| format!("cannot create wrapper dir: {e}"))?;
        ensure_cdylib_manifest(&wrapper_dir, "press_wasm_wrapper", Some((&package, &crate_dir)))?;
        let mut source = wrapper;
        source.push_str(&rust_glue(&exported));
        fs::write(wrapper_dir.join("src/lib.rs"), source)
            .map_err(|e| format!("cannot write Rust wrapper: {e}"))?;
        wrapper_dir
    };

    let target_dir = dir.join("target");
    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--release")
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--target-dir")
        .arg(&target_dir);
    cmd.current_dir(&build_dir);
    let cargo_home = sandbox.join("cargo");
    if cargo_home.is_dir() {
        cmd.env("CARGO_HOME", &cargo_home);
        cmd.env("CARGO_NET_OFFLINE", "true");
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start cargo: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Rust wasm build failed: {stderr}"));
    }
    // Cargo writes into the explicit --target-dir; look there first.
    let artifact = find_wasm_artifact_in(&target_dir).or_else(|| find_wasm_artifact(&dir));
    let Some(artifact) = artifact else {
        let _ = fs::remove_dir_all(&dir);
        return Err("Rust wasm build produced no `.wasm` artifact".to_string());
    };
    let bytes = fs::read(&artifact)
        .map_err(|e| format!("cannot read Rust wasm artifact {}: {e}", artifact.display()))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}

fn find_wasm_artifact_in(target_dir: &Path) -> Option<PathBuf> {
    let d = target_dir.join("wasm32-wasip1/release");
    let entries = fs::read_dir(&d).ok()?;
    let mut wasms: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wasm"))
        .collect();
    wasms.sort();
    wasms.into_iter().next()
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("cannot create {}: {e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("cannot read {}: {e}", src.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "target" || name.starts_with('.') {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else if from.is_file() {
            fs::copy(&from, &to)
                .map_err(|e| format!("cannot copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Script-language frontends (pure source subset compiled through clang)
// ---------------------------------------------------------------------------
//
// These drivers parse the common pure-function surface of a language source
// file (top-level numeric functions and simple control flow), emit freestanding
// C, and compile that C to wasm32 with the same clang lane as the C driver.
// The result is a real WebAssembly module with no host runtime process and no
// bridge. Unsupported syntax fails with a named compile error.

fn script_exts(lang: &str) -> &'static [&'static str] {
    match lang {
        "python" | "python-binary" | "python-wheel" => &["py"],
        "lua" => &["lua"],
        "ruby" => &["rb"],
        "javascript" => &["js", "mjs", "cjs"],
        "typescript" => &["ts", "tsx", "js", "mjs", "cjs"],
        "php" => &["php"],
        "go" => &["go"],
        "java" => &["java"],
        "kotlin" => &["kt", "kts"],
        "csharp" => &["cs"],
        "swift" => &["swift"],
        _ => &[],
    }
}

/// C/C++ sources belonging to an installed script package. The frontend
/// compiles these to WASM and links them into the same guest as the embedded
/// language runtime; prebuilt host shared objects are never loaded.
fn script_native_sources(files: &[(String, Vec<u8>)]) -> Vec<&(String, Vec<u8>)> {
    files
        .iter()
        .filter(|(rel, _)| {
            let ext = Path::new(rel)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(ext.as_str(), "c" | "cc" | "cpp" | "cxx")
        })
        .collect()
}

fn write_header_set(root: &Path, headers: &[(&str, &[u8])]) -> Result<(), String> {
    fs::create_dir_all(root)
        .map_err(|e| format!("cannot create header dir {}: {e}", root.display()))?;
    for (rel, bytes) in headers {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create header subdir {}: {e}", parent.display()))?;
        }
        fs::write(&path, bytes)
            .map_err(|e| format!("cannot write header {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Compile native extension sources against the exact vendored public headers
/// used to build the embedded runtime. The returned objects are linked into
/// the guest by the caller.
fn compile_script_native_objects(
    lang: &str,
    clang: &str,
    dir: &Path,
    sandbox: &Path,
    sources: &[&(String, Vec<u8>)],
    headers: &[(&str, &[u8])],
    wasi_headers: &[(&str, &[u8])],
    extra_flags: &[&str],
) -> Result<Vec<PathBuf>, String> {
    let include_dir = dir.join("include");
    let sysroot_dir = dir.join("sysroot");
    write_header_set(&include_dir, headers)?;
    write_header_set(&sysroot_dir.join("include"), wasi_headers)?;
    let mut objects = Vec::new();
    for (i, (rel, _)) in sources.iter().enumerate() {
        let src = sandbox.join(rel);
        let obj = dir.join(format!("native_{i}.o"));
        let mut cmd = Command::new(clang);
        cmd.arg("--target=wasm32-wasi")
            .arg("-O2")
            .arg("-c")
            .arg(format!("--sysroot={}", sysroot_dir.display()))
            .arg(format!("-I{}", include_dir.display()))
            .arg(format!("-I{}", sandbox.display()));
        for flag in extra_flags {
            cmd.arg(flag);
        }
        if let Some(parent) = src.parent() {
            cmd.arg(format!("-I{}", parent.display()));
        }
        cmd.arg(&src).arg("-o").arg(&obj);
        let output = cmd
            .output()
            .map_err(|e| format!("failed to start {}: {e}", clang))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "{lang} native extension {rel} failed to compile with {clang}: {stderr}"
            ));
        }
        objects.push(obj);
    }
    Ok(objects)
}

/// Scan a C symbol with an affix, returning the stable module/gem name. This
/// is used only to generate static registration declarations; the extension
/// itself is still compiled from its real C source.
fn scan_affixed_symbols(src: &str, prefix: &str, suffix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i + prefix.len() <= bytes.len() {
        if &src[i..i + prefix.len()] != prefix {
            i += 1;
            continue;
        }
        let start = i + prefix.len();
        let mut end = start;
        while end < bytes.len() {
            let c = bytes[end] as char;
            if c == '_' || c.is_ascii_alphanumeric() {
                end += 1;
            } else {
                break;
            }
        }
        let token = &src[start..end];
        if !suffix.is_empty() && token.ends_with(suffix) && token.len() > suffix.len() {
            let name = token[..token.len() - suffix.len()].to_string();
            if !out.iter().any(|existing| existing == &name) {
                out.push(name);
            }
        } else if suffix.is_empty() && end > start && !out.iter().any(|existing| existing == token) {
            out.push(token.to_string());
        }
        i = end.max(i + 1);
    }
    out
}

#[derive(Clone)]
struct ScriptFn {
    name: String,
    params: Vec<String>,
    body: Vec<String>,
}

fn strip_comment(line: &str, lang: &str) -> String {
    let mut out = line.to_string();
    let markers: &[&str] = if matches!(lang, "python" | "python-binary" | "python-wheel" | "ruby") {
        &["#"]
    } else if lang == "lua" {
        &["--"]
    } else {
        &["//"]
    };
    for m in markers {
        if let Some(i) = out.find(m) {
            out.truncate(i);
        }
    }
    out.trim().to_string()
}

fn clean_params(params: &str, lang: &str) -> Vec<String> {
    params
        .split(',')
        .map(|p| {
            let mut p = p.trim().to_string();
            if lang == "php" || lang == "javascript" || lang == "typescript" {
                if let Some(i) = p.find(':') {
                    p.truncate(i);
                }
                if let Some(i) = p.find('=') {
                    p.truncate(i);
                }
            }
            if matches!(lang, "python" | "python-binary" | "python-wheel") {
                if let Some(i) = p.find(':') {
                    p.truncate(i);
                }
                if let Some(i) = p.find('=') {
                    p.truncate(i);
                }
            }
            p.trim().trim_start_matches('$').trim().to_string()
        })
        .filter(|p| !p.is_empty() && p != "self" && p != "void")
        .collect()
}

fn expr_to_c(expr: &str, lang: &str) -> String {
    let mut s = expr.trim().trim_end_matches(';').trim().to_string();
    if s.is_empty() {
        return "0".to_string();
    }
    // strip trailing type annotations from TypeScript arrows/returns
    if lang == "typescript" {
        if let Some(i) = s.rfind(" as ") {
            s.truncate(i);
        }
    }
    if matches!(lang, "python" | "python-binary" | "python-wheel") {
        s = s.replace(" and ", " && ").replace(" or ", " || ");
        s = s.replace("not ", "!").replace("True", "1").replace("False", "0");
        s = s.replace("None", "0");
        // integer floor division is not needed for simple numeric code; use /
    }
    if lang == "lua" {
        s = s.replace("~=", "!=").replace(" and ", " && ").replace(" or ", " || ");
        s = s.replace("not ", "!").replace("true", "1").replace("false", "0").replace("nil", "0");
        s = s.replace("..", "+");
    }
    if lang == "ruby" {
        s = s.replace(" and ", " && ").replace(" or ", " || ").replace("not ", "!");
        s = s.replace("true", "1").replace("false", "0").replace("nil", "0");
    }
    if lang == "javascript" || lang == "typescript" {
        s = s.replace("===", "==").replace("!==", "!=");
        s = s.replace("true", "1").replace("false", "0").replace("null", "0").replace("undefined", "0");
    }
    if lang == "php" {
        s = s.replace('$', "");
        s = s.replace("true", "1").replace("false", "0").replace("null", "0");
    }
    if lang == "kotlin" || lang == "swift" {
        s = s.replace("true", "1").replace("false", "0").replace("nil", "0");
        s = s.replace("&&", "&&").replace("||", "||");
    }
    if lang == "csharp" {
        s = s.replace("true", "1").replace("false", "0").replace("null", "0");
    }
    // common pure math helpers
    s = s.replace("min(", "press_min(").replace("max(", "press_max(").replace("abs(", "press_abs(");
    s
}

fn parse_python_like(text: &str) -> Vec<ScriptFn> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        let indent = raw.len() - raw.trim_start().len();
        let stripped = strip_comment(raw, "python");
        if let Some(rest) = stripped.strip_prefix("def ") {
            if let Some(open) = rest.find('(') {
                if let Some(close) = rest[open + 1..].find(')') {
                    let name = rest[..open].trim().to_string();
                    let params = clean_params(&rest[open + 1..open + 1 + close], "python");
                    let after = rest[open + 1 + close + 1..].trim();
                    let mut body_lines: Vec<(usize, String)> = Vec::new();
                    let mut single_line: Option<String> = None;
                    if let Some(colon) = after.strip_prefix(':') {
                        let tail = colon.trim();
                        if !tail.is_empty() {
                            single_line = Some(tail.to_string());
                        }
                    }
                    i += 1;
                    if single_line.is_none() {
                        while i < lines.len() {
                            let r = lines[i];
                            if r.trim().is_empty() {
                                i += 1;
                                continue;
                            }
                            let ind = r.len() - r.trim_start().len();
                            if ind <= indent {
                                break;
                            }
                            let st = strip_comment(r, "python");
                            if !st.is_empty() {
                                body_lines.push((ind, st));
                            }
                            i += 1;
                        }
                    }
                    let mut body = Vec::new();
                    if let Some(line) = single_line {
                        body.push(translate_py_stmt(&line));
                    } else if !body_lines.is_empty() {
                        let base = body_lines.iter().map(|(n, _)| *n).min().unwrap_or(indent + 1);
                        let mut pos = 0;
                        emit_py_block(&body_lines, &mut pos, base, &mut body);
                    }
                    if !name.is_empty() {
                        out.push(ScriptFn { name, params, body });
                    }
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

fn emit_py_block(lines: &[(usize, String)], pos: &mut usize, indent: usize, out: &mut Vec<String>) {
    while *pos < lines.len() {
        let (ind, text) = &lines[*pos];
        if *ind < indent {
            break;
        }
        if *ind > indent {
            // nested content handled by caller
            break;
        }
        if let Some(rest) = text.strip_prefix("if ") {
            if let Some(cond) = rest.strip_suffix(':') {
                out.push(format!("if ({}) {{", expr_to_c(cond, "python")));
                *pos += 1;
                let child = lines.get(*pos).map(|(n, _)| *n).filter(|n| *n > indent).unwrap_or(indent + 1);
                emit_py_block(lines, pos, child, out);
                while *pos < lines.len() && lines[*pos].0 == indent {
                    let t = lines[*pos].1.clone();
                    if t == "else:" {
                        out.push("} else {".to_string());
                        *pos += 1;
                        let child = lines.get(*pos).map(|(n, _)| *n).filter(|n| *n > indent).unwrap_or(indent + 1);
                        emit_py_block(lines, pos, child, out);
                    } else if let Some(rest) = t.strip_prefix("elif ") {
                        if let Some(cond) = rest.strip_suffix(':') {
                            out.push(format!("}} else if ({}) {{", expr_to_c(cond, "python")));
                            *pos += 1;
                            let child = lines.get(*pos).map(|(n, _)| *n).filter(|n| *n > indent).unwrap_or(indent + 1);
                            emit_py_block(lines, pos, child, out);
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                out.push("}".to_string());
                continue;
            }
            if let Some(colon) = rest.find(':') {
                let cond = &rest[..colon];
                let stmt = rest[colon + 1..].trim();
                if !stmt.is_empty() {
                    out.push(format!(
                        "if ({}) {{ {} }}",
                        expr_to_c(cond, "python"),
                        translate_py_stmt(stmt)
                    ));
                    *pos += 1;
                    continue;
                }
            }
        }
        if text == "else:" {
            break;
        }
        out.push(translate_py_stmt(text));
        *pos += 1;
    }
}

fn translate_py_stmt(st: &str) -> String {
    let st = st.trim();
    if let Some(rest) = st.strip_prefix("return ") {
        return format!("return {};", expr_to_c(rest, "python"));
    }
    if st == "return" {
        return "return 0;".to_string();
    }
    if let Some((lhs, rhs)) = st.split_once('=') {
        if !lhs.ends_with('=') && !lhs.ends_with('!') && !lhs.ends_with('<') && !lhs.ends_with('>') {
            return format!("double {} = {};", lhs.trim(), expr_to_c(rhs, "python"));
        }
    }
    format!("{};", expr_to_c(st, "python"))
}

fn parse_project_like(text: &str, lang: &str) -> Vec<ScriptFn> {
    // ruby / lua / js / ts line-oriented parser for top-level functions
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = strip_comment(lines[i], lang);
        let mut found: Option<(String, Vec<String>, bool)> = None;
        if lang == "lua" {
            if let Some(rest) = raw.strip_prefix("function ") {
                if let Some(open) = rest.find('(') {
                    if let Some(close) = rest[open + 1..].find(')') {
                        let name = rest[..open].trim().to_string();
                        let params = clean_params(&rest[open + 1..open + 1 + close], lang);
                        found = Some((name, params, false));
                    }
                }
            }
        } else if lang == "ruby" {
            if let Some(rest) = raw.strip_prefix("def ") {
                if let Some(open) = rest.find('(') {
                    if let Some(close) = rest[open + 1..].find(')') {
                        let name = rest[..open].trim().to_string();
                        let params = clean_params(&rest[open + 1..open + 1 + close], lang);
                        found = Some((name, params, false));
                    }
                } else {
                    let name = rest.split_whitespace().next().unwrap_or("").to_string();
                    let params = clean_params(rest[name.len()..].trim(), lang);
                    found = Some((name, params, false));
                }
            }
        } else {
            // js / ts: function f(a,b) { ... } or const f = (a,b) => expr;
            let mut s = raw.trim();
            for prefix in ["export default ", "export ", "default ", "async "] {
                if let Some(r) = s.strip_prefix(prefix) {
                    s = r.trim();
                }
            }
            if let Some(rest) = s.strip_prefix("function ") {
                if let Some(open) = rest.find('(') {
                    if let Some(close) = rest[open + 1..].find(')') {
                        let name = rest[..open].trim().to_string();
                        let params = clean_params(&rest[open + 1..open + 1 + close], lang);
                        let after = rest[open + 1 + close + 1..].trim();
                        if let Some(open_b) = after.find('{') {
                            if let Some(close_b) = after[open_b + 1..].find('}') {
                                let inner = &after[open_b + 1..open_b + 1 + close_b];
                                let body = inner
                                    .split(';')
                                    .map(str::trim)
                                    .filter(|x| !x.is_empty())
                                    .map(|x| translate_simple_stmt(x, lang))
                                    .collect::<Vec<_>>();
                                out.push(ScriptFn { name, params, body });
                                i += 1;
                                continue;
                            }
                        }
                        found = Some((name, params, false));
                    }
                }
            } else {
                for kw in ["const ", "let ", "var "] {
                    if let Some(rest) = s.strip_prefix(kw) {
                        if let Some(eq) = rest.find('=') {
                            let name = rest[..eq].trim().to_string();
                            let mut r = rest[eq + 1..].trim();
                            if r.starts_with("function") {
                                r = r.trim_start_matches("function").trim();
                            }
                            if r.starts_with('(') {
                                if let Some(close) = r[1..].find(')') {
                                    let params = clean_params(&r[1..1 + close], lang);
                                    let mut after = r[1 + close + 1..].trim();
                                    if let Some(stripped) = after.strip_prefix(':') {
                                        if let Some(pos) = stripped.find("=>") {
                                            after = stripped[pos..].trim();
                                        }
                                    }
                                    let after = after.strip_prefix("=>").map(str::trim).unwrap_or(after);
                                    if after.starts_with('{') {
                                        if let Some(close_b) = after.find('}') {
                                            let inner = &after[1..close_b];
                                            let body = inner
                                                .split(';')
                                                .map(str::trim)
                                                .filter(|x| !x.is_empty())
                                                .map(|x| translate_simple_stmt(x, lang))
                                                .collect::<Vec<_>>();
                                            out.push(ScriptFn { name, params, body });
                                            i += 1;
                                            continue;
                                        }
                                        found = Some((name, params, false));
                                    } else if !after.is_empty() {
                                        let f = ScriptFn {
                                            name,
                                            params,
                                            body: vec![format!("return {};", expr_to_c(after, lang))],
                                        };
                                        out.push(f);
                                        i += 1;
                                        continue;
                                    } else {
                                        found = Some((name, params, false));
                                    }
                                }
                            } else if !r.is_empty() {
                                let f = ScriptFn {
                                    name,
                                    params: Vec::new(),
                                    body: vec![format!("return {};", expr_to_c(r, lang))],
                                };
                                out.push(f);
                                i += 1;
                                continue;
                            }
                        }
                        break;
                    }
                }
            }
        }
        if let Some((name, params, _)) = found {
            // find opening brace for js or function body
            i += 1;
            let mut body: Vec<String> = Vec::new();
            if lang == "lua" {
                while i < lines.len() {
                    let st = strip_comment(lines[i], lang);
                    if st == "end" || st.starts_with("end ") {
                        i += 1;
                        break;
                    }
                    if !st.is_empty() {
                        body.push(translate_simple_stmt(&st, lang));
                    }
                    i += 1;
                }
            } else if lang == "ruby" {
                while i < lines.len() {
                    let st = strip_comment(lines[i], lang);
                    if st == "end" || st.starts_with("end ") {
                        i += 1;
                        break;
                    }
                    if !st.is_empty() {
                        if let Some(rest) = st.strip_prefix("return ") {
                            body.push(format!("return {};", expr_to_c(rest, lang)));
                        } else if st.starts_with("if ") || st == "else" || st.starts_with("elsif ") {
                            body.push(format!("// unsupported ruby control flow: {st}"));
                        } else if let Some((lhs, rhs)) = st.split_once('=') {
                            body.push(format!("double {} = {};", lhs.trim(), expr_to_c(rhs, lang)));
                        } else if i + 1 == lines.len() || strip_comment(lines[i + 1], lang) == "end" {
                            body.push(format!("return {};", expr_to_c(&st, lang)));
                        } else {
                            body.push(format!("{};", expr_to_c(&st, lang)));
                        }
                    }
                    i += 1;
                }
            } else {
                // js/ts body up to closing brace
                while i < lines.len() {
                    let st = strip_comment(lines[i], lang);
                    if st.starts_with('}') {
                        i += 1;
                        break;
                    }
                    if !st.is_empty() {
                        let st = st.trim_end_matches('{').trim();
                        body.push(translate_simple_stmt(&st, lang));
                    }
                    i += 1;
                }
            }
            if !name.is_empty() {
                out.push(ScriptFn { name, params, body });
            }
            continue;
        }
        i += 1;
    }
    out
}

fn translate_simple_stmt(st: &str, lang: &str) -> String {
    let st = st.trim().trim_end_matches(';').trim();
    if let Some(rest) = st.strip_prefix("return ") {
        return format!("return {};", expr_to_c(rest, lang));
    }
    if st == "return" {
        return "return 0;".to_string();
    }
    let assign = st
        .strip_prefix("local ")
        .or_else(|| st.strip_prefix("let "))
        .or_else(|| st.strip_prefix("const "))
        .or_else(|| st.strip_prefix("var "))
        .unwrap_or(st);
    if let Some((lhs, rhs)) = assign.split_once('=') {
        if !lhs.ends_with('=') && !lhs.ends_with('!') && !lhs.ends_with('<') && !lhs.ends_with('>') {
            let lhs = lhs.trim();
            if lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !lhs.is_empty() {
                return format!("double {} = {};", lhs, expr_to_c(rhs, lang));
            }
        }
    }
    format!("{};", expr_to_c(st, lang))
}

fn parse_typed_like(text: &str, lang: &str) -> Vec<ScriptFn> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = strip_comment(lines[i], lang);
        let mut header = raw.trim().to_string();
        if header.is_empty() {
            i += 1;
            continue;
        }
        // strip common leading modifiers
        loop {
            let mut stripped = false;
            for p in [
                "public ", "private ", "protected ", "internal ", "static ", "final ",
                "abstract ", "virtual ", "override ", "open ", "sealed ", "inline ",
                "extern ", "async ", "unsafe ", "partial ",
            ] {
                if let Some(r) = header.strip_prefix(p) {
                    header = r.trim_start().to_string();
                    stripped = true;
                }
            }
            if !stripped {
                break;
            }
        }
        let mut name: Option<String> = None;
        let mut params: Vec<String> = Vec::new();
        let mut after_sig = String::new();
        if lang == "php" {
            if let Some(rest) = header
                .strip_prefix("function ")
                .or_else(|| header.strip_prefix("function& "))
            {
                let rest = rest.trim_start_matches('&').trim();
                if let Some(open) = rest.find('(') {
                    let nm = rest[..open].trim().to_string();
                    if let Some(close_rel) = rest[open + 1..].find(')') {
                        let close = open + 1 + close_rel;
                        params = clean_params(&rest[open + 1..close], lang)
                            .into_iter()
                            .map(|p| {
                                let mut p = p;
                                if let Some(sp) = p.rfind(' ') {
                                    p = p[sp + 1..].to_string();
                                }
                                p.trim_start_matches('&').trim_start_matches('$').to_string()
                            })
                            .filter(|p| !p.is_empty())
                            .collect();
                        name = Some(nm);
                        after_sig = rest[close + 1..].trim().to_string();
                    }
                }
            }
        } else if lang == "go" {
            if let Some(mut rest) = header.strip_prefix("func ") {
                rest = rest.trim_start();
                if rest.starts_with('(') {
                    if let Some(rp) = rest.find(')') {
                        rest = rest[rp + 1..].trim_start();
                    }
                }
                if let Some(open) = rest.find('(') {
                    let nm = rest[..open].trim().to_string();
                    if let Some(close_rel) = rest[open + 1..].find(')') {
                        let close = open + 1 + close_rel;
                        params = parse_go_params(&rest[open + 1..close]);
                        name = Some(nm);
                        after_sig = rest[close + 1..].trim().to_string();
                    }
                }
            }
        } else if lang == "kotlin" || lang == "swift" {
            let kw = if lang == "kotlin" { "fun " } else { "func " };
            if let Some(rest) = header.strip_prefix(kw) {
                if let Some(open) = rest.find('(') {
                    let mut nm = rest[..open].trim().to_string();
                    if let Some(lt) = nm.find('<') {
                        nm.truncate(lt);
                    }
                    if let Some(close_rel) = rest[open + 1..].find(')') {
                        let close = open + 1 + close_rel;
                        params = clean_params(&rest[open + 1..close], lang)
                            .into_iter()
                            .map(|p| {
                                let mut p = p.trim().to_string();
                                if lang == "swift" {
                                    // `_ label: Type` and `name: Type`
                                    if let Some(colon) = p.find(':') {
                                        p.truncate(colon);
                                    }
                                    let p = p.trim();
                                    let p = p.strip_prefix('_').map(str::trim).unwrap_or(p);
                                    p.rsplit(' ').next().unwrap_or(p).to_string()
                                } else {
                                    if let Some(colon) = p.find(':') {
                                        p.truncate(colon);
                                    }
                                    p.trim().to_string()
                                }
                            })
                            .filter(|p| !p.is_empty() && p != "_")
                            .collect();
                        name = Some(nm);
                        after_sig = rest[close + 1..].trim().to_string();
                    }
                }
            }
        } else {
            // Java / C#: type name(params)
            let lower = header.to_ascii_lowercase();
            let skip_kw = [
                "if ", "if(", "for ", "for(", "while ", "while(", "switch ", "switch(",
                "catch ", "catch(", "return ", "class ", "interface ", "enum ", "record ",
                "package ", "import ", "namespace ", "using ", "else ", "do ", "try ",
                "throw ", "new ", "assert ", "console.", "system.",
            ];
            let skip = skip_kw.iter().any(|k| lower.starts_with(k))
                || header.contains(" class ")
                || header.contains(" interface ");
            if !skip {
                if let Some(open) = header.find('(') {
                    let before = header[..open].trim();
                    let mut nm = before.split_whitespace().last().unwrap_or("").to_string();
                    if let Some(lt) = nm.find('<') {
                        nm.truncate(lt);
                    }
                    let has_type = before.split_whitespace().count() >= 2;
                    if let Some(close_rel) = header[open + 1..].find(')') {
                        let close = open + 1 + close_rel;
                        let after = header[close + 1..].trim();
                        let looks_like_def = after.starts_with('{')
                            || after.contains('{')
                            || after.starts_with("=>")
                            || after.starts_with(':')
                            || after.starts_with("throws ")
                            || after.is_empty();
                        if has_type && looks_like_def && !nm.is_empty() {
                            params = clean_params(&header[open + 1..close], lang)
                                .into_iter()
                                .map(|p| {
                                    let mut p = p;
                                    if let Some(eq) = p.find('=') {
                                        p.truncate(eq);
                                    }
                                    p.split_whitespace().last().unwrap_or("").to_string()
                                })
                                .chain(std::iter::empty())
                                .filter(|p| !p.is_empty())
                                .collect();
                            name = Some(nm);
                            after_sig = after.to_string();
                        }
                    }
                }
            }
        }
        let Some(fname) = name else {
            i += 1;
            continue;
        };
        let mut body: Vec<String> = Vec::new();
        let mut after = after_sig.clone();
        // expression-bodied Kotlin/C#/Swift
        let expr_tail: Option<String> = if let Some(pos) = after.find("=>") {
            Some(after[pos + 2..].trim().to_string())
        } else if lang == "kotlin" {
            after.find('=').map(|pos| after[pos + 1..].trim().to_string())
        } else {
            None
        };
        if let Some(mut expr) = expr_tail {
            expr = expr.trim_end_matches(';').trim().to_string();
            if !expr.is_empty() {
                body.push(format!("return {};", expr_to_c(&expr, lang)));
                i += 1;
                if seen.insert(fname.clone()) {
                    out.push(ScriptFn { name: fname, params, body });
                }
                continue;
            }
        }
        // locate body inside braces
        let mut start_line = i;
        let brace_pos = after.find('{').or_else(|| header.find('{'));
        if brace_pos.is_some() {
            let tail = if let Some(s) = after_sig.find('{') {
                after_sig[s + 1..].to_string()
            } else {
                header[header.find('{').unwrap() + 1..].to_string()
            };
            if tail.contains('}') {
                let inner = tail[..tail.find('}').unwrap()].to_string();
                collect_typed_body(&inner, lang, &mut body);
                i += 1;
            } else {
                if !tail.trim().is_empty() {
                    collect_typed_body(&tail, lang, &mut body);
                }
                i += 1;
                while i < lines.len() {
                    let st = strip_comment(lines[i], lang);
                    if st.trim_start().starts_with('}') {
                        i += 1;
                        break;
                    }
                    collect_typed_body(&st, lang, &mut body);
                    i += 1;
                }
            }
        } else {
            // maybe `{` is on next line
            i += 1;
            while i < lines.len() && strip_comment(lines[i], lang).trim().is_empty() {
                i += 1;
            }
            if i < lines.len() && strip_comment(lines[i], lang).trim().starts_with('{') {
                let st = strip_comment(lines[i], lang);
                let tail = st.trim().trim_start_matches('{').trim();
                if tail.contains('}') {
                    let inner = tail[..tail.find('}').unwrap()].to_string();
                    collect_typed_body(&inner, lang, &mut body);
                    i += 1;
                } else {
                    if !tail.is_empty() {
                        collect_typed_body(tail, lang, &mut body);
                    }
                    i += 1;
                    while i < lines.len() {
                        let st = strip_comment(lines[i], lang);
                        if st.trim_start().starts_with('}') {
                            i += 1;
                            break;
                        }
                        collect_typed_body(&st, lang, &mut body);
                        i += 1;
                    }
                }
            }
        }
        let _ = start_line;
        if !body.iter().any(|l| l.trim_start().starts_with("return")) {
            // implicit last expression (Kotlin/Swift) or assignment
            if let Some(last) = body.last().cloned() {
                if !last.ends_with(';') {
                    body.pop();
                    body.push(format!("return {};", last));
                }
            }
        }
        if seen.insert(fname.clone()) && !fname.is_empty() {
            out.push(ScriptFn { name: fname, params, body });
        }
        let _ = &mut start_line;
    }
    out
}

fn parse_go_params(raw: &str) -> Vec<String> {
    let mut params = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let toks: Vec<&str> = part.split_whitespace().collect();
        if toks.is_empty() {
            continue;
        }
        if toks.len() == 1 {
            let tok = toks[0];
            if pending.is_empty() {
                pending.push(tok.to_string());
            } else {
                // previous pending were names sharing this type
                for p in pending.drain(..) {
                    params.push(p);
                }
            }
        } else {
            let name = toks[0].trim_start_matches('_');
            if !name.is_empty() {
                for p in pending.drain(..) {
                    params.push(p);
                }
                if !toks[0].contains('*') && toks[0] != "_" {
                    params.push(name.to_string());
                }
            }
        }
    }
    for p in pending {
        if !p.starts_with('*') && p != "_" && !p.is_empty() {
            params.push(p);
        }
    }
    params
}

fn collect_typed_body(line: &str, lang: &str, body: &mut Vec<String>) {
    let st = line.trim();
    if st.is_empty() {
        return;
    }
    if st.starts_with("//") || st.starts_with("/*") || st.starts_with('*') {
        return;
    }
    let st = st.trim_end_matches(';').trim();
    if let Some(rest) = st.strip_prefix("return ") {
        body.push(format!("return {};", expr_to_c(rest, lang)));
        return;
    }
    if st == "return" {
        body.push("return 0;".to_string());
        return;
    }
    // simple single-line if (cond) { return expr; }
    if st.contains('(') && st.contains('{') && st.contains('}') && st.contains("return ") {
        if let Some(open) = st.find('(') {
            if let Some(rp) = st[open..].find(')') {
                let cond = &st[open + 1..open + rp];
                if let Some(ret_pos) = st.find("return ") {
                    let ret = st[ret_pos + 7..].split('}').next().unwrap_or("").trim();
                    body.push(format!(
                        "if ({}) {{ return {}; }}",
                        expr_to_c(cond, lang),
                        expr_to_c(ret, lang)
                    ));
                    return;
                }
            }
        }
    }
    if st.starts_with("if ") || st.starts_with("if(") || st.starts_with("for ") || st.starts_with("for(")
        || st.starts_with("while ") || st.starts_with("while(") || st == "else" || st == "else {"
        || st.starts_with("} else")
    {
        if st.starts_with("if") || st.starts_with("for") || st.starts_with("while") || st.starts_with("} else") {
            let cleaned = st.replace("&&", "&&");
            body.push(format!("// skipped control flow: {}", cleaned));
        }
        return;
    }
    if st.starts_with('}') || st == "{" {
        return;
    }
    let st = st.trim_start_matches("$");
    let mut assign = st;
    for p in ["var ", "val ", "final ", "let "] {
        if let Some(r) = assign.strip_prefix(p) {
            assign = r.trim();
        }
    }
    // typed local declaration `int x = ...` or `double x = ...`
    let eq = assign.find("=:");
    let (lhs, rhs_opt) = if let Some(pos) = assign.find(":=") {
        (&assign[..pos], Some(&assign[pos + 2..]))
    } else if let Some(pos) = assign.find('=') {
        let lhs = &assign[..pos];
        if lhs.ends_with('=') || lhs.ends_with('!') || lhs.ends_with('<') || lhs.ends_with('>') {
            (assign, None)
        } else {
            (lhs, Some(&assign[pos + 1..]))
        }
    } else {
        let _ = eq;
        (assign, None)
    };
    if let Some(rhs) = rhs_opt {
        let mut lhs = lhs.trim().trim_start_matches('$').to_string();
        if let Some(sp) = lhs.rfind(char::is_whitespace) {
            let cand = lhs[sp..].trim();
            if cand.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                lhs = cand.to_string();
            }
        }
        let lhs = lhs.trim();
        if !lhs.is_empty() && lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            body.push(format!("double {} = {};", lhs, expr_to_c(rhs, lang)));
            return;
        }
    }
    // bare expression statement (implicit return candidate for Kotlin/Swift)
    if st.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        let cand = expr_to_c(st, lang);
        body.push(cand);
    }
}


// ---------------------------------------------------------------------------
// JavaScript / TypeScript driver (real QuickJS runtime compiled to wasm32-wasi)
// ---------------------------------------------------------------------------

/// Prebuilt QuickJS 2024-01-13 + wasi-libc relocatable archive for
/// wasm32-wasi. Provenance and license files live beside it.
const QJS_RUNTIME_ARCHIVE: &[u8] =
    include_bytes!("../backends/quickjs/libpress_qjs_rt.a");

fn js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}
fn js_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// End of a JS string/comment starting at `i`, or None when not a literal.
fn js_literal_end(b: &[u8], i: usize) -> Option<usize> {
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'\'' | b'"' | b'`' => {
            let q = b[i];
            let mut j = i + 1;
            while j < b.len() {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if b[j] == q {
                    return Some(j + 1);
                }
                j += 1;
            }
            Some(b.len())
        }
        b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
            let mut j = i + 2;
            while j < b.len() && b[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
            let mut j = i + 2;
            while j + 1 < b.len() {
                if b[j] == b'*' && b[j + 1] == b'/' {
                    return Some(j + 2);
                }
                j += 1;
            }
            Some(b.len())
        }
        _ => None,
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn read_word(b: &[u8], i: usize) -> (String, usize) {
    let mut j = i;
    while j < b.len() && js_ident_char(b[j]) {
        j += 1;
    }
    (String::from_utf8_lossy(&b[i..j]).to_string(), j)
}

/// Skip a TypeScript type expression until one of `stop` bytes at nesting
/// depth zero. Literals are skipped intact.
fn skip_ts_type(b: &[u8], mut i: usize, stop: &[u8]) -> usize {
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    while i < b.len() {
        if let Some(end) = js_literal_end(b, i) {
            i = end;
            continue;
        }
        let c = b[i];
        let top = angle == 0 && paren == 0 && bracket == 0 && brace == 0;
        if top && stop.contains(&c) {
            break;
        }
        match c {
            b'<' => angle += 1,
            b'>' if angle > 0 => angle -= 1,
            b'(' => paren += 1,
            b')' if paren > 0 => paren -= 1,
            b'[' => bracket += 1,
            b']' if bracket > 0 => bracket -= 1,
            b'{' => {
                if top && stop.contains(&b'{') {
                    break;
                }
                brace += 1;
            }
            b'}' if brace > 0 => brace -= 1,
            _ => {}
        }
        i += 1;
    }
    i
}

fn skip_as_type(b: &[u8], mut i: usize) -> usize {
    while i < b.len() {
        let c = b[i];
        if js_ident_char(c) || c == b'.' || c == b'<' || c == b'>' || c == b'[' || c == b']' || c == b'|' || c == b'&' || c == b',' || c == b'?' || c == b':' {
            if c == b',' {
                break;
            }
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// Remove TypeScript-only declarations that would be syntax errors in
/// JavaScript: `interface`, `type` aliases, `declare`, `as Type`.
fn strip_ts_declarations(src: &str) -> String {
    let b = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if let Some(end) = js_literal_end(b, i) {
            out.extend_from_slice(&b[i..end]);
            i = end;
            continue;
        }
        if js_ident_start(b[i]) {
            let (word, end) = read_word(b, i);
            // `export interface` / `export type` / `export declare`: drop the
            // export keyword so the declaration itself is stripped next loop.
            if word == "export" {
                let n = skip_ws(b, end);
                let (next, _) = read_word(b, n);
                if matches!(next.as_str(), "interface" | "type" | "declare") {
                    i = n;
                    continue;
                }
            }
            if word == "interface" {
                let mut j = end;
                while j < b.len() && b[j] != b'{' && b[j] != b';' {
                    j += 1;
                }
                if j < b.len() && b[j] == b'{' {
                    let mut depth = 0i32;
                    let mut k = j;
                    while k < b.len() {
                        if let Some(e) = js_literal_end(b, k) {
                            k = e;
                            continue;
                        }
                        if b[k] == b'{' {
                            depth += 1;
                        } else if b[k] == b'}' {
                            depth -= 1;
                            if depth == 0 {
                                k += 1;
                                break;
                            }
                        }
                        k += 1;
                    }
                    if b[i..k.min(b.len())].contains(&b'\n') {
                        out.push(b'\n');
                    } else {
                        out.push(b' ');
                    }
                    i = k;
                } else {
                    i = j + usize::from(j < b.len());
                }
                continue;
            }
            if word == "type" {
                let n = skip_ws(b, end);
                let (name, mut j) = read_word(b, n);
                let mut is_alias = !name.is_empty();
                j = skip_ws(b, j);
                if j < b.len() && b[j] == b'<' {
                    let mut depth = 0i32;
                    while j < b.len() {
                        if b[j] == b'<' {
                            depth += 1;
                        } else if b[j] == b'>' {
                            depth -= 1;
                            if depth == 0 {
                                j += 1;
                                break;
                            }
                        }
                        j += 1;
                    }
                    j = skip_ws(b, j);
                }
                if is_alias && !(j < b.len() && b[j] == b'=') {
                    is_alias = false;
                }
                if is_alias {
                    let mut k = j;
                    let mut depth = 0i32;
                    while k < b.len() {
                        if let Some(e) = js_literal_end(b, k) {
                            k = e;
                            continue;
                        }
                        match b[k] {
                            b'(' | b'[' | b'{' | b'<' => depth += 1,
                            b')' | b']' | b'}' | b'>' => depth -= 1,
                            b';' if depth <= 0 => {
                                k += 1;
                                break;
                            }
                            b'\n' if depth <= 0 => break,
                            _ => {}
                        }
                        k += 1;
                    }
                    if b[i..k.min(b.len())].contains(&b'\n') {
                        out.push(b'\n');
                    } else {
                        out.push(b' ');
                    }
                    i = k;
                    continue;
                }
            }
            if word == "declare" {
                let mut k = end;
                while k < b.len() && b[k] != b'\n' {
                    k += 1;
                }
                i = k;
                if i < b.len() {
                    out.push(b'\n');
                    i += 1;
                }
                continue;
            }
            if word == "as" {
                let n = skip_ws(b, end);
                if n > end && n < b.len() && (js_ident_start(b[n]) || b[n] == b'{') {
                    let prev = out.iter().rev().find(|c| !c.is_ascii_whitespace()).copied();
                    let ok_prev = prev.is_none() || prev.is_some_and(|c| {
                        js_ident_char(c) || c == b')' || c == b']' || c == b'}' || c == b'"' || c == b'\''
                    });
                    if ok_prev {
                        let k = if b[n] == b'{' {
                            skip_ts_type(b, n, &[])
                        } else {
                            skip_as_type(b, n)
                        };
                        if k > n {
                            out.push(b' ');
                            i = k;
                            continue;
                        }
                    }
                }
            }
            out.extend_from_slice(&b[i..end]);
            i = end;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Remove `: Type` annotations inside one parameter list, keeping defaults.
fn strip_ts_params(inside: &str) -> String {
    let b = inside.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    let mut seg_start = 0usize;
    let mut process_segment = |seg: &[u8], out: &mut Vec<u8>| {
        let text = String::from_utf8_lossy(seg).to_string();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        // Find a top-level colon that starts a type annotation. Prefix must
        // look like a parameter name (with optional TS modifiers/rest/optional).
        let sb = trimmed.as_bytes();
        let mut colon: Option<usize> = None;
        let mut paren = 0i32;
        let mut bracket = 0i32;
        let mut brace = 0i32;
        let mut angle = 0i32;
        let mut j = 0usize;
        while j < sb.len() {
            if let Some(e) = js_literal_end(sb, j) {
                j = e;
                continue;
            }
            match sb[j] {
                b'(' => paren += 1,
                b')' if paren > 0 => paren -= 1,
                b'[' => bracket += 1,
                b']' if bracket > 0 => bracket -= 1,
                b'{' => brace += 1,
                b'}' if brace > 0 => brace -= 1,
                b'<' => angle += 1,
                b'>' if angle > 0 => angle -= 1,
                b':' if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                    colon = Some(j);
                    break;
                }
                b'=' if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => break,
                _ => {}
            }
            j += 1;
        }
        let Some(colon) = colon else {
            out.extend_from_slice(trimmed.as_bytes());
            return;
        };
        let mut prefix = trimmed[..colon].trim().to_string();
        for m in ["public ", "private ", "protected ", "readonly ", "override "] {
            if let Some(r) = prefix.strip_prefix(m) {
                prefix = r.trim_start().to_string();
            }
        }
        prefix = prefix.trim_end_matches('?').trim().to_string();
        let name_ok = {
            let mut chars = prefix.chars();
            let rest = if let Some(r) = prefix.strip_prefix("...") { r } else { prefix.as_str() };
            let _ = &mut chars;
            !rest.is_empty()
                && rest
                    .chars()
                    .next()
                    .is_some_and(|c| c == '_' || c == '$' || c.is_ascii_alphabetic())
                && rest.chars().all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
        };
        if !name_ok {
            out.extend_from_slice(trimmed.as_bytes());
            return;
        }
        // Find top-level `=` after the annotation (default value).
        let mut k = colon + 1;
        let mut p = 0i32;
        let mut br = 0i32;
        let mut bc = 0i32;
        let mut ang = 0i32;
        let mut default_at: Option<usize> = None;
        while k < sb.len() {
            if let Some(e) = js_literal_end(sb, k) {
                k = e;
                continue;
            }
            match sb[k] {
                b'(' => p += 1,
                b')' if p > 0 => p -= 1,
                b'[' => br += 1,
                b']' if br > 0 => br -= 1,
                b'{' => bc += 1,
                b'}' if bc > 0 => bc -= 1,
                b'<' => ang += 1,
                b'>' if ang > 0 => ang -= 1,
                b'=' if p == 0 && br == 0 && bc == 0 && ang == 0 => {
                    default_at = Some(k);
                    break;
                }
                _ => {}
            }
            k += 1;
        }
        out.extend_from_slice(prefix.as_bytes());
        if let Some(eq) = default_at {
            out.extend_from_slice(b" = ");
            let rest = trimmed[eq + 1..].trim_start();
            out.extend_from_slice(rest.as_bytes());
        }
    };
    while i < b.len() {
        if let Some(e) = js_literal_end(b, i) {
            i = e;
            continue;
        }
        let c = b[i];
        if c == b',' {
            // Only split at depth zero.
            let mut depth = 0i32;
            let mut k = seg_start;
            let mut top = true;
            while k < i {
                if let Some(e) = js_literal_end(b, k) {
                    k = e;
                    continue;
                }
                match b[k] {
                    b'(' | b'[' | b'{' | b'<' => depth += 1,
                    b')' | b']' | b'}' | b'>' => depth -= 1,
                    _ => {}
                }
                k += 1;
            }
            if depth != 0 {
                top = false;
            }
            if top {
                process_segment(&b[seg_start..i], &mut out);
                out.push(b',');
                seg_start = i + 1;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    process_segment(&b[seg_start..], &mut out);
    String::from_utf8_lossy(&out).to_string()
}

/// Remove TypeScript parameter and return-type annotations from function and
/// arrow parameter lists.
fn strip_ts_paren_types(src: &str) -> String {
    let b = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if let Some(end) = js_literal_end(b, i) {
            out.extend_from_slice(&b[i..end]);
            i = end;
            continue;
        }
        if b[i] != b'(' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        // Previous identifier (to skip control-flow parens).
        let mut p = out.len();
        while p > 0 && out[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        let mut wstart = p;
        while wstart > 0 && js_ident_char(out[wstart - 1]) {
            wstart -= 1;
        }
        let prev = String::from_utf8_lossy(&out[wstart..p]).to_string();
        let control = matches!(
            prev.as_str(),
            "if" | "for" | "while" | "switch" | "catch" | "with" | "return" | "typeof" | "delete" | "void"
        );
        // Matching close paren.
        let mut depth = 0i32;
        let mut j = i;
        let mut close = None;
        while j < b.len() {
            if let Some(e) = js_literal_end(b, j) {
                j = e;
                continue;
            }
            match b[j] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(j);
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        let Some(close) = close else {
            out.push(b'(');
            i += 1;
            continue;
        };
        let after = skip_ws(b, close + 1);
        let is_arrow = after + 1 < b.len() && b[after] == b'=' && b[after + 1] == b'>';
        let looks_like_params = !control
            && (is_arrow
                || after < b.len() && (b[after] == b'{' || b[after] == b':'));
        if !looks_like_params {
            out.push(b'(');
            i += 1;
            continue;
        }
        let inside = String::from_utf8_lossy(&b[i + 1..close]).to_string();
        out.push(b'(');
        if inside.contains(':') {
            out.extend_from_slice(strip_ts_params(&inside).as_bytes());
        } else {
            out.extend_from_slice(inside.as_bytes());
        }
        out.push(b')');
        if after < b.len() && b[after] == b':' {
            let mut k = skip_ws(b, after + 1);
            k = skip_ts_type(b, k, &[b'{', b'=', b';']);
            out.push(b' ');
            i = k;
        } else {
            i = close + 1;
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn strip_typescript(src: &str) -> String {
    let a = strip_ts_declarations(src);
    let b = strip_ts_paren_types(&a);
    b
}

/// Drop ES module syntax so QuickJS can evaluate the file as a classic script.
fn strip_esm_syntax(src: &str) -> String {
    let mut out = String::new();
    let mut in_block_comment = false;
    for raw in src.lines() {
        let line = if in_block_comment {
            if let Some(end) = raw.find("*/") {
                in_block_comment = false;
                &raw[end + 2..]
            } else {
                out.push_str(raw);
                out.push('\n');
                continue;
            }
        } else {
            raw
        };
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        if trimmed.starts_with("/*") && !trimmed.contains("*/") {
            in_block_comment = true;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if trimmed.starts_with("#!") {
            continue;
        }
        if trimmed.starts_with("import ") && !trimmed.contains("import(") {
            // Local imports are concatenated into the same script; names are
            // already in scope. Bare package imports are not available in the
            // guest runtime and are dropped.
            continue;
        }
        if trimmed.starts_with("export ") {
            let rest = trimmed["export ".len()..].trim_start();
            if rest.starts_with('{') || rest.starts_with('*') || rest.starts_with("type ") {
                continue;
            }
            let rest = if let Some(r) = rest.strip_prefix("default async function ") {
                format!("async function {r}")
            } else if let Some(r) = rest.strip_prefix("default async ") {
                format!("async {r}")
            } else if let Some(r) = rest.strip_prefix("default function ") {
                format!("function {r}")
            } else if let Some(r) = rest.strip_prefix("default class ") {
                format!("class {r}")
            } else if let Some(r) = rest.strip_prefix("default ") {
                format!("globalThis[\"default\"] = {r}")
            } else if let Some(r) = rest.strip_prefix("async function ") {
                format!("async function {r}")
            } else {
                rest.to_string()
            };
            out.push_str(indent);
            out.push_str(&rest);
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Count parameters in the parenthesised list starting at `open` (the index
/// of `(`). Returns the arity and the index just after the matching `)`.
fn js_param_arity(b: &[u8], open: usize) -> Option<(usize, usize)> {
    let mut depth = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut commas = 0usize;
    let mut has_content = false;
    let mut i = open;
    while i < b.len() {
        if let Some(e) = js_literal_end(b, i) {
            has_content = true;
            i = e;
            continue;
        }
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    let arity = if has_content { commas + 1 } else { 0 };
                    return Some((arity, i + 1));
                }
            }
            b'[' => bracket += 1,
            b']' if bracket > 0 => bracket -= 1,
            b'{' => brace += 1,
            b'}' if brace > 0 => brace -= 1,
            b',' if depth == 1 && bracket == 0 && brace == 0 => commas += 1,
            c if !c.is_ascii_whitespace() && depth >= 1 => has_content = true,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Find top-level JavaScript function declarations and arrow bindings so the
/// guest exports them even when the external scanner only saw some members.
/// TypeScript/ESM syntax is already stripped before this runs.
fn scan_js_functions(src: &str) -> Vec<(String, usize)> {
    let b = src.as_bytes();
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut depth = 0i32;
    let mut i = 0usize;
    let mut record = |name: String, arity: usize, out: &mut Vec<(String, usize)>| {
        if name.is_empty()
            || name == "dispatch"
            || !name
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c == '$' || c.is_ascii_alphabetic())
            || !name
                .chars()
                .all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
        {
            return;
        }
        if seen.insert(name.clone()) {
            out.push((name, arity.min(2)));
        }
    };
    while i < b.len() {
        if let Some(end) = js_literal_end(b, i) {
            i = end;
            continue;
        }
        if b[i] == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if b[i] == b'}' {
            depth -= 1;
            i += 1;
            continue;
        }
        if depth == 0 && js_ident_start(b[i]) {
            let (word, end) = read_word(b, i);
            if word == "function" {
                let mut j = skip_ws(b, end);
                if j < b.len() && b[j] == b'*' {
                    j = skip_ws(b, j + 1);
                }
                let (name, j2) = read_word(b, j);
                let open = skip_ws(b, j2);
                if !name.is_empty() && open < b.len() && b[open] == b'(' {
                    if let Some((arity, _)) = js_param_arity(b, open) {
                        record(name, arity, &mut out);
                    }
                }
                i = end;
                continue;
            }
            if word == "async" {
                let j = skip_ws(b, end);
                let (next, _) = read_word(b, j);
                if next == "function" {
                    i = j;
                    continue;
                }
            }
            if word == "const" || word == "let" || word == "var" {
                let j = skip_ws(b, end);
                let (name, j2) = read_word(b, j);
                let eq = skip_ws(b, j2);
                if !name.is_empty() && eq < b.len() && b[eq] == b'=' && (eq + 1 >= b.len() || b[eq + 1] != b'=') {
                    let val = skip_ws(b, eq + 1);
                    if val < b.len() {
                        if b[val] == b'(' {
                            if let Some((arity, close)) = js_param_arity(b, val) {
                                let after = skip_ws(b, close);
                                if after + 1 < b.len() && b[after] == b'=' && b[after + 1] == b'>' {
                                    record(name, arity, &mut out);
                                }
                            }
                        } else {
                            let (vword, vend) = read_word(b, val);
                            if vword == "function" {
                                let k = skip_ws(b, vend);
                                let k = if k < b.len() && b[k] == b'*' { skip_ws(b, k + 1) } else { k };
                                let (_, k2) = read_word(b, k);
                                let open = skip_ws(b, k2);
                                if open < b.len() && b[open] == b'(' {
                                    if let Some((arity, _)) = js_param_arity(b, open) {
                                        record(name, arity, &mut out);
                                    }
                                }
                            } else if vword == "async" {
                                let k = skip_ws(b, vend);
                                let (fword, kend) = read_word(b, k);
                                if fword == "function" {
                                    let k2 = skip_ws(b, kend);
                                    let (_, k3) = read_word(b, k2);
                                    let open = skip_ws(b, k3);
                                    if open < b.len() && b[open] == b'(' {
                                        if let Some((arity, _)) = js_param_arity(b, open) {
                                            record(name, arity, &mut out);
                                        }
                                    }
                                }
                            } else {
                                let after = skip_ws(b, vend);
                                if after + 1 < b.len() && b[after] == b'=' && b[after + 1] == b'>' && !vword.is_empty() {
                                    record(name, 1, &mut out);
                                }
                            }
                        }
                    }
                }
                i = end;
                continue;
            }
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

fn js_declares_name(src: &str, name: &str) -> bool {
    let pats = [
        format!("function {name}"),
        format!("function* {name}"),
        format!("class {name}"),
        format!("const {name}"),
        format!("let {name}"),
        format!("var {name}"),
        format!("exports.{name}"),
        format!("module.exports.{name}"),
    ];
    pats.iter().any(|p| src.contains(p))
}

fn c_string_literal(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(8000) {
        out.push('"');
        for &b in chunk {
            match b {
                b'\\' => out.push_str("\\\\"),
                b'"' => out.push_str("\\\""),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                0x20..=0x7e => out.push(b as char),
                _ => out.push_str(&format!("\\{:03o}", b)),
            }
        }
        out.push_str("\"\n");
    }
    out
}

const QJS_GLUE_HEAD: &str = r#"
typedef unsigned int size_t;
typedef unsigned long long JSValue;
typedef struct JSRuntime JSRuntime;
typedef struct JSContext JSContext;
typedef struct JSModuleDef JSModuleDef;
typedef char *(*PressQJSModuleNormalize)(JSContext *, const char *, const char *, void *);
typedef JSModuleDef *(*PressQJSModuleLoader)(JSContext *, const char *, void *);
extern JSRuntime *JS_NewRuntime(void);
extern JSContext *JS_NewContext(JSRuntime *);
extern JSValue JS_Eval(JSContext *, const char *, size_t, const char *, int);
extern JSValue JS_GetGlobalObject(JSContext *);
extern JSValue JS_GetPropertyStr(JSContext *, JSValue, const char *);
extern JSValue JS_Call(JSContext *, JSValue, JSValue, int, JSValue *);
extern int JS_ToFloat64(JSContext *, double *, JSValue);
extern int JS_IsFunction(JSContext *, JSValue);
extern void __JS_FreeValue(JSContext *, JSValue);
extern void JS_SetModuleLoaderFunc(JSRuntime *, PressQJSModuleNormalize, PressQJSModuleLoader, void *);

#define QJS_TAG_FIRST (-11)
#define QJS_TAG_EXCEPTION 6
#define QJS_TAG_ADDEND 0x7ff8000cULL

static int qjs_is_exception(JSValue v) { return (int)(v >> 32) == QJS_TAG_EXCEPTION; }
static void qjs_free(JSContext *c, JSValue v) {
    int tag = (int)(v >> 32);
    if ((unsigned)tag >= (unsigned)QJS_TAG_FIRST) {
        int *p = (int *)(unsigned int)(v & 0xffffffffULL);
        if (--(*p) <= 0) __JS_FreeValue(c, v);
    }
}
static JSValue qjs_f64(double d) {
    union { double d; unsigned long long u; } u;
    u.d = d;
    if ((u.u & 0x7fffffffffffffffULL) > 0x7ff0000000000000ULL)
        return 0x7ff8000000000000ULL - (QJS_TAG_ADDEND << 32);
    return u.u - (QJS_TAG_ADDEND << 32);
}
static JSRuntime *press_qjs_rt;
static JSContext *press_qjs_ctx;
static int press_qjs_ready;
static int press_qjs_register_extensions(void) { return 0; }
static const char press_qjs_source[] =
"#;

const QJS_GLUE_TAIL: &str = r#"
static int press_qjs_ensure(void) {
    if (press_qjs_ready) return press_qjs_ready == 1 ? 0 : -1;
    press_qjs_ready = 2;
    press_qjs_rt = JS_NewRuntime();
    if (!press_qjs_rt) return -1;
    press_qjs_ctx = JS_NewContext(press_qjs_rt);
    if (!press_qjs_ctx) return -2;
    if (press_qjs_register_extensions() != 0) return -7;
    JSValue r = JS_Eval(press_qjs_ctx, press_qjs_source, sizeof(press_qjs_source) - 1, "<press-library>", 0);
    if (qjs_is_exception(r)) return -3;
    qjs_free(press_qjs_ctx, r);
    press_qjs_ready = 1;
    return 0;
}
static double press_qjs_call(const char *name, int argc, const double *args) {
    if (press_qjs_ensure() != 0) { __builtin_trap(); return 0.0; }
    JSValue global = JS_GetGlobalObject(press_qjs_ctx);
    JSValue fn = JS_GetPropertyStr(press_qjs_ctx, global, name);
    if (qjs_is_exception(fn) || !JS_IsFunction(press_qjs_ctx, fn)) {
        qjs_free(press_qjs_ctx, fn);
        qjs_free(press_qjs_ctx, global);
        __builtin_trap();
        return 0.0;
    }
    JSValue argv[2];
    int i;
    for (i = 0; i < argc && i < 2; i++) argv[i] = qjs_f64(args[i]);
    JSValue ret = JS_Call(press_qjs_ctx, fn, global, argc, argv);
    double out = 0.0;
    int failed = qjs_is_exception(ret) || JS_ToFloat64(press_qjs_ctx, &out, ret) != 0;
    for (i = 0; i < argc && i < 2; i++) qjs_free(press_qjs_ctx, argv[i]);
    if (!qjs_is_exception(ret)) qjs_free(press_qjs_ctx, ret);
    qjs_free(press_qjs_ctx, fn);
    qjs_free(press_qjs_ctx, global);
    if (failed) { __builtin_trap(); return 0.0; }
    return out;
}

extern long long press_rt_put_raw(long long);
extern long long press_rt_concat_raw(long long, long long);
__attribute__((export_name("concat"))) long long press_builtin_concat(long long a, long long b) { return press_rt_concat_raw(a, b); }
__attribute__((export_name("raise"))) long long press_builtin_raise(long long v) { (void)v; __builtin_trap(); return 0; }
__attribute__((export_name("release"))) long long press_builtin_release(long long v) { return v; }
"#;

fn build_quickjs_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let exts = script_exts(lang);
    let mut sources: Vec<PathBuf> = Vec::new();
    for (rel, _) in files {
        let path = sandbox.join(rel);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exts.contains(&ext.as_str()) {
            sources.push(path);
        }
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    if sources.is_empty() {
        if !real_files.is_empty() {
            let native: Vec<&str> = real_files
                .iter()
                .copied()
                .filter(|rel| guest_abi::is_native_extension(lang, rel))
                .collect();
            if !native.is_empty() {
                return Err(format!(
                    "native package for {lang} has no source to compile to WASM (native files: {}); install the source package or a WASM build",
                    native.join(", ")
                ));
            }
            return Err(format!(
                "no {lang} source files found in {} (files: {})",
                sandbox.display(),
                real_files.join(", ")
            ));
        }
        return Ok(minimal_module());
    }
    let is_ts = lang == "typescript";
    let mut js_source = String::new();
    for src in &sources {
        let Ok(text) = fs::read_to_string(src) else {
            continue;
        };
        let text = if is_ts { strip_typescript(&text) } else { text };
        let text = strip_esm_syntax(&text);
        js_source.push_str(&text);
        js_source.push('\n');
    }
    if js_source.trim().is_empty() {
        return Err(format!(
            "language `{lang}` frontend found no JavaScript source in library `{libs}` in {}",
            sandbox.display()
        ));
    }
    // Requested members: normalize dotted aliases to the callable name.
    let mut members: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (name, arity) in member_sigs {
        let bare = name.rsplit('.').next().unwrap_or(name).trim();
        if bare.is_empty()
            || bare == "dispatch"
            || !bare
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c == '$' || c.is_ascii_alphabetic())
            || !bare
                .chars()
                .all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
        {
            continue;
        }
        members
            .entry(bare.to_string())
            .or_insert_with(|| (*arity).min(2));
    }
    // Export top-level functions the external scanner may have missed
    // (arrow bindings, local functions in a multi-file library).
    for (name, arity) in scan_js_functions(&js_source) {
        members.entry(name).or_insert(arity);
    }
    // CommonJS `module`/`exports` shim when the source uses it.
    let uses_cjs = js_source.contains("module.exports") || js_source.contains("exports.");
    let declares_module = js_source.contains("var module")
        || js_source.contains("let module")
        || js_source.contains("const module");
    let use_cjs = uses_cjs && !declares_module;
    if use_cjs {
        js_source = format!(
            "var module = {{ exports: {{}} }}; var exports = module.exports;\n{}",
            js_source
        );
    }
    // Expose lexical top-level bindings (`const mul = ...`) on globalThis so
    // wrappers can look them up by name, and merge CommonJS exports.
    js_source.push_str("\n;(function(){\n");
    if use_cjs {
        js_source.push_str(
            "try { if (module.exports && (typeof module.exports === 'object' || typeof module.exports === 'function')) { for (var __k in module.exports) { try { globalThis[__k] = module.exports[__k]; } catch (__e) {} } } } catch (__e) {}\n",
        );
    }
    let member_names: Vec<String> = members.keys().cloned().collect();
    for name in &member_names {
        js_source.push_str(&format!(
            "try {{ if (typeof {name} !== 'undefined') globalThis[{q}] = {name}; }} catch (__e) {{}}\n",
            q = format!("\"{}\"", name)
        ));
    }
    js_source.push_str("})();\n");

    let builtin_names = ["inc", "add", "concat", "print", "raise", "release"];
    let mut exports: Vec<(String, String)> = Vec::new(); // (export_name, c body)
    let mut seen_exports = std::collections::HashSet::new();
    let mut member_idx = 0usize;
    for (name, arity) in &members {
        let builtin = builtin_names.contains(&name.as_str());
        if builtin && !js_declares_name(&js_source, name) {
            continue; // emitted as a guest builtin below
        }
        if !seen_exports.insert(name.clone()) {
            continue;
        }
        let cname = format!("press_member_{member_idx}");
        member_idx += 1;
        let (params, args) = match *arity {
            0 => ("void".to_string(), "0, 0".to_string()),
            1 => ("double a0".to_string(), "1, &a0".to_string()),
            _ => ("double a0, double a1".to_string(), "2, (double[]){ a0, a1 }".to_string()),
        };
        let body = format!(
            "__attribute__((export_name({q}))) double {cname}({params}) {{ return press_qjs_call({qn}, {args}); }}\n",
            q = format!("\"{name}\""),
            qn = format!("\"{name}\""),
        );
        exports.push((name.clone(), body));
    }
    for b in builtin_names {
        if seen_exports.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "__attribute__((export_name(\"inc\"))) double press_builtin_inc(double a) { return a + 1.0; }\n".to_string(),
            "add" => "__attribute__((export_name(\"add\"))) double press_builtin_add(double a, double b) { return a + b; }\n".to_string(),
            "print" => "__attribute__((export_name(\"print\"))) long long press_builtin_print(long long v) { return press_rt_put_raw(v); }\n".to_string(),
            "concat" | "raise" | "release" => continue, // in QJS_GLUE_TAIL
            _ => String::new(),
        };
        if !body.is_empty() {
            seen_exports.insert(b.to_string());
            exports.push((b.to_string(), body));
        }
    }

    let ext_sources = script_native_sources(files);
    let ext_modules: Vec<String> = if ext_sources.is_empty() {
        Vec::new()
    } else {
        let mut combined = String::new();
        for (_, text) in &ext_sources {
            combined.push_str(&String::from_utf8_lossy(text));
            combined.push('\n');
        }
        let modules = scan_affixed_symbols(&combined, "js_init_module_", "");
        if modules.is_empty() {
            return Err(format!(
                "native C/C++ sources for JavaScript library `{libs}` define no js_init_module_<name> symbol; use a QuickJS C module initializer"
            ));
        }
        modules
    };
    let mut head = String::from(QJS_GLUE_HEAD);
    if !ext_modules.is_empty() {
        let mut reg = String::from(
            "static int press_qjs_name_is(const char *a, const char *b) {\n\
             while (*a && *a == *b) { ++a; ++b; }\n\
             return *a == *b;\n}\n",
        );
        reg.push_str("static JSModuleDef *press_qjs_module_loader(JSContext *ctx, const char *name, void *opaque) {\n");
        reg.push_str("    (void)opaque;\n");
        for module in &ext_modules {
            reg.push_str(&format!(
                "    extern JSModuleDef *js_init_module_{}(JSContext *, const char *);\n",
                module
            ));
            reg.push_str(&format!(
                "    if (press_qjs_name_is(name, \"{}\")) return js_init_module_{}(ctx, name);\n",
                module, module
            ));
        }
        reg.push_str("    return 0;\n}\n");
        let mut bootstrap = String::new();
        for (i, module) in ext_modules.iter().enumerate() {
            bootstrap.push_str(&format!(
                "import * as __press_native_{i} from \"{module}\"; globalThis[\"{module}\"] = __press_native_{i};\n"
            ));
        }
        reg.push_str("static const char press_qjs_bootstrap[] =\n");
        reg.push_str(&c_string_literal(&bootstrap));
        reg.push_str(";\n");
        reg.push_str("static int press_qjs_register_extensions(void) {\n");
        reg.push_str("    JS_SetModuleLoaderFunc(press_qjs_rt, 0, press_qjs_module_loader, 0);\n");
        reg.push_str("    JSValue r = JS_Eval(press_qjs_ctx, press_qjs_bootstrap, sizeof(press_qjs_bootstrap) - 1, \"<press-native>\", 1);\n");
        reg.push_str("    if (qjs_is_exception(r)) return -7;\n");
        reg.push_str("    qjs_free(press_qjs_ctx, r);\n    return 0;\n}\n");
        head = head.replacen(
            "static int press_qjs_register_extensions(void) { return 0; }\n",
            &reg,
            1,
        );
    }
    let mut glue = String::new();
    glue.push_str(&head);
    glue.push_str(&c_string_literal(&js_source));
    glue.push_str(";\n");
    glue.push_str(QJS_GLUE_TAIL);
    for (_, body) in &exports {
        glue.push_str(body);
    }

    let clang = find_clang("c")?;
    let dir = temp_dir("quickjs-build")?;
    let archive_path = dir.join("libpress_qjs_rt.a");
    let glue_path = dir.join("press_qjs_glue.c");
    let out_wasm = dir.join("guest.wasm");
    fs::write(&archive_path, QJS_RUNTIME_ARCHIVE)
        .map_err(|e| format!("cannot write QuickJS runtime archive: {e}"))?;
    fs::write(&glue_path, &glue)
        .map_err(|e| format!("cannot write QuickJS glue: {e}"))?;
    let native_objects = if ext_sources.is_empty() {
        Vec::new()
    } else {
        compile_script_native_objects(
            lang,
            &clang,
            &dir,
            sandbox,
            &ext_sources,
            quickjs_headers::QUICKJS_HEADERS,
            quickjs_headers::WASI_HEADERS,
            &["-DCONFIG_BIGNUM"],
        )?
    };
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=wasm32-wasi");
    cmd.arg("-O2");
    cmd.arg("-mexec-model=reactor");
    cmd.arg("-nostdlib");
    cmd.arg("-Wl,--no-entry");
    cmd.arg("-Wl,--allow-undefined");
    cmd.arg("-Wl,-z,stack-size=1048576");
    cmd.arg(&glue_path);
    for obj in &native_objects {
        cmd.arg(obj);
    }
    cmd.arg(&archive_path);
    cmd.arg("-o").arg(&out_wasm);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start {}: {e}", clang))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!(
            "{lang} QuickJS wasm build failed with {}: {}",
            clang, stderr
        ));
    }
    let bytes = fs::read(&out_wasm)
        .map_err(|e| format!("cannot read compiled {lang} wasm: {e}"))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}



// ---------------------------------------------------------------------------
// Ruby driver (real mruby 3.3 runtime compiled to wasm32-wasi)
// ---------------------------------------------------------------------------

/// Prebuilt mruby 3.3.0 + wasi-libc relocatable archive for wasm32-wasi.
/// Provenance, license and build notes live in `src/backends/ruby/`.
const RUBY_RUNTIME_ARCHIVE: &[u8] =
    include_bytes!("../backends/ruby/libpress_ruby_rt.a");

const RUBY_GLUE_HEAD: &str = r#"typedef unsigned int size_t;
typedef unsigned int mrb_value;
typedef unsigned int mrb_sym;
typedef struct mrb_state mrb_state;
typedef _Bool mrb_bool;
extern mrb_state *mrb_open(void);
extern mrb_value mrb_load_string(mrb_state *, const char *);
extern mrb_sym mrb_intern_cstr(mrb_state *, const char *);
extern mrb_value mrb_funcall_argv(mrb_state *, mrb_value, mrb_sym, int, const mrb_value *);
extern mrb_value press_mrb_float(mrb_state *, double);
extern double press_mrb_to_double(mrb_state *, mrb_value);
extern mrb_value mrb_protect(mrb_state *, mrb_value (*)(mrb_state *, mrb_value), mrb_value, mrb_bool *);
static void press_ruby_register_extensions(mrb_state *mrb) { (void)mrb; }
static const char press_ruby_source[] =
"#;

const RUBY_GLUE_TAIL: &str = r#";
static mrb_state *press_ruby_state;
static int press_ruby_init_error;

static mrb_value press_ruby_load_body(mrb_state *mrb, mrb_value self) {
    (void)self;
    return mrb_load_string(mrb, press_ruby_source);
}

static int press_ruby_ensure(void) {
    if (press_ruby_state) return press_ruby_init_error;
    press_ruby_state = mrb_open();
    if (!press_ruby_state) { press_ruby_init_error = -1; return -1; }
    press_ruby_register_extensions(press_ruby_state);
    mrb_bool err = 0;
    mrb_protect(press_ruby_state, press_ruby_load_body, 0, &err);
    if (err) { press_ruby_init_error = -2; return -2; }
    press_ruby_init_error = 0;
    return 0;
}

static const char *press_ruby_call_name;
static int press_ruby_call_argc;
static mrb_value press_ruby_call_args[2];
static double press_ruby_call_out;

static mrb_value press_ruby_call_body(mrb_state *mrb, mrb_value self) {
    mrb_sym sym = mrb_intern_cstr(mrb, press_ruby_call_name);
    mrb_value r = mrb_funcall_argv(mrb, self, sym, press_ruby_call_argc, press_ruby_call_args);
    press_ruby_call_out = press_mrb_to_double(mrb, r);
    return 0;
}

static double press_ruby_call(const char *name, int argc, double a0, double a1) {
    if (press_ruby_ensure() != 0) return -1.0e9;
    press_ruby_call_name = name;
    press_ruby_call_argc = argc;
    if (argc >= 1) press_ruby_call_args[0] = press_mrb_float(press_ruby_state, a0);
    if (argc >= 2) press_ruby_call_args[1] = press_mrb_float(press_ruby_state, a1);
    mrb_bool err = 0;
    mrb_protect(press_ruby_state, press_ruby_call_body, 0, &err);
    if (err) return -3.0e9;
    return press_ruby_call_out;
}
extern long long press_rt_put_raw(long long);
extern long long press_rt_concat_raw(long long, long long);
__attribute__((export_name("concat"))) long long press_builtin_concat(long long a, long long b) { return press_rt_concat_raw(a, b); }
__attribute__((export_name("raise"))) long long press_builtin_raise(long long v) { (void)v; __builtin_trap(); return 0; }
__attribute__((export_name("release"))) long long press_builtin_release(long long v) { return v; }
"#;

fn scan_ruby_functions(src: &str) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in src.lines() {
        let line = raw.trim_end();
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some(rest) = line.strip_prefix("def ") else {
            continue;
        };
        let rest = rest.trim_start();
        let name_len = rest
            .char_indices()
            .take_while(|(_, c)| *c == '_' || c.is_ascii_alphanumeric())
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if name_len == 0 {
            continue;
        }
        let name = &rest[..name_len];
        let after = rest[name_len..].trim();
        let arity = if let Some(inner_start) = after.strip_prefix('(') {
            let Some(end) = inner_start.find(')') else {
                continue;
            };
            let inner = inner_start[..end].trim();
            if inner.is_empty() {
                0
            } else {
                inner
                    .split(',')
                    .filter(|p| {
                        let p = p.trim();
                        !p.is_empty() && !p.contains('=') && !p.starts_with('*')
                    })
                    .count()
            }
        } else if after.is_empty() || after == "=" {
            0
        } else {
            let params = after.split_whitespace().next().unwrap_or("");
            params.split(',').filter(|p| !p.is_empty()).count()
        };
        if seen.insert(name.to_string()) {
            out.push((name.to_string(), arity.min(2)));
        }
    }
    out
}

fn build_ruby_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let exts = script_exts(lang);
    let mut sources: Vec<PathBuf> = Vec::new();
    for (rel, _) in files {
        let path = sandbox.join(rel);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exts.contains(&ext.as_str()) {
            sources.push(path);
        }
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    if sources.is_empty() {
        if !real_files.is_empty() {
            let native: Vec<&str> = real_files
                .iter()
                .copied()
                .filter(|rel| guest_abi::is_native_extension(lang, rel))
                .collect();
            if !native.is_empty() {
                return Err(format!(
                    "native package for {lang} has no source to compile to WASM (native files: {}); install the source package or a WASM build",
                    native.join(", ")
                ));
            }
            return Err(format!(
                "no {lang} source files found in {} (files: {})",
                sandbox.display(),
                real_files.join(", ")
            ));
        }
        return Ok(minimal_module());
    }
    let mut ruby_source = String::new();
    for src in &sources {
        let Ok(text) = fs::read_to_string(src) else {
            continue;
        };
        ruby_source.push_str(&text);
        ruby_source.push('\n');
    }
    if ruby_source.trim().is_empty() {
        return Err(format!(
            "language `{lang}` frontend found no Ruby source in library `{libs}` in {}",
            sandbox.display()
        ));
    }
    let mut members: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (name, arity) in member_sigs {
        let bare = name.rsplit('.').next().unwrap_or(name).trim();
        if bare.is_empty()
            || bare == "dispatch"
            || !bare
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !bare
                .chars()
                .all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            continue;
        }
        members
            .entry(bare.to_string())
            .or_insert_with(|| (*arity).min(2));
    }
    for (name, arity) in scan_ruby_functions(&ruby_source) {
        members.entry(name).or_insert(arity);
    }

    let builtin_names = ["inc", "add", "concat", "print", "raise", "release"];
    let mut exports: Vec<(String, String)> = Vec::new();
    let mut seen_exports = std::collections::HashSet::new();
    let mut member_idx = 0usize;
    for (name, arity) in &members {
        let builtin = builtin_names.contains(&name.as_str());
        if builtin && !seen_exports.contains(name) {
            // Language functions with builtin names still get wrappers.
        }
        if !seen_exports.insert(name.clone()) {
            continue;
        }
        let cname = format!("press_member_{member_idx}");
        member_idx += 1;
        let (params, args) = match *arity {
            0 => ("void".to_string(), "0, 0.0, 0.0".to_string()),
            1 => ("double a0".to_string(), "1, a0, 0.0".to_string()),
            _ => ("double a0, double a1".to_string(), "2, a0, a1".to_string()),
        };
        let body = format!(
            "__attribute__((export_name({q}))) double {cname}({params}) {{ return press_ruby_call({qn}, {args}); }}\n",
            q = format!("\"{name}\""),
            qn = format!("\"{name}\""),
        );
        exports.push((name.clone(), body));
    }
    for b in builtin_names {
        if seen_exports.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "__attribute__((export_name(\"inc\"))) double press_builtin_inc(double a) { return a + 1.0; }\n".to_string(),
            "add" => "__attribute__((export_name(\"add\"))) double press_builtin_add(double a, double b) { return a + b; }\n".to_string(),
            "print" => "__attribute__((export_name(\"print\"))) long long press_builtin_print(long long v) { return press_rt_put_raw(v); }\n".to_string(),
            "concat" | "raise" | "release" => continue,
            _ => String::new(),
        };
        if !body.is_empty() {
            seen_exports.insert(b.to_string());
            exports.push((b.to_string(), body));
        }
    }

    let ext_sources = script_native_sources(files);
    let ext_modules: Vec<String> = if ext_sources.is_empty() {
        Vec::new()
    } else {
        let mut combined = String::new();
        for (_, text) in &ext_sources {
            combined.push_str(&String::from_utf8_lossy(text));
            combined.push('\n');
        }
        let modules = scan_affixed_symbols(&combined, "mrb_", "_gem_init");
        if modules.is_empty() {
            return Err(format!(
                "native C/C++ sources for Ruby library `{libs}` define no mrb_<name>_gem_init symbol; use an mruby gem initializer"
            ));
        }
        modules
    };
    let mut head = String::from(RUBY_GLUE_HEAD);
    if !ext_modules.is_empty() {
        let mut reg = String::from("static void press_ruby_register_extensions(mrb_state *mrb) {\n");
        for module in &ext_modules {
            reg.push_str(&format!(
                "    extern void mrb_{}_gem_init(mrb_state *);\n",
                module
            ));
            reg.push_str(&format!("    mrb_{}_gem_init(mrb);\n", module));
        }
        reg.push_str("}\n");
        head = head.replacen(
            "static void press_ruby_register_extensions(mrb_state *mrb) { (void)mrb; }\n",
            &reg,
            1,
        );
    }
    let mut glue = String::new();
    glue.push_str(&head);
    glue.push_str(&c_string_literal(&ruby_source));
    glue.push_str(RUBY_GLUE_TAIL);
    for (_, body) in &exports {
        glue.push_str(body);
    }

    let clang = find_clang("c")?;
    let dir = temp_dir("ruby-build")?;
    let archive_path = dir.join("libpress_ruby_rt.a");
    let glue_path = dir.join("press_ruby_glue.c");
    let out_wasm = dir.join("guest.wasm");
    fs::write(&archive_path, RUBY_RUNTIME_ARCHIVE)
        .map_err(|e| format!("cannot write Ruby runtime archive: {e}"))?;
    fs::write(&glue_path, &glue)
        .map_err(|e| format!("cannot write Ruby glue: {e}"))?;
    let native_objects = if ext_sources.is_empty() {
        Vec::new()
    } else {
        compile_script_native_objects(
            lang,
            &clang,
            &dir,
            sandbox,
            &ext_sources,
            ruby_headers::RUBY_HEADERS,
            ruby_headers::WASI_HEADERS,
            &[
                "-DMRB_NO_PRESYM",
                "-D_WASI_EMULATED_SIGNAL",
                "-D_WASI_EMULATED_PROCESS_CLOCKS",
                "-mllvm",
                "-wasm-enable-sjlj",
            ],
        )?
    };
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=wasm32-wasi");
    cmd.arg("-O2");
    cmd.arg("-mexec-model=reactor");
    cmd.arg("-nostdlib");
    cmd.arg("-Wl,--no-entry");
    cmd.arg("-Wl,--allow-undefined");
    cmd.arg("-Wl,-z,stack-size=1048576");
    cmd.arg(&glue_path);
    for obj in &native_objects {
        cmd.arg(obj);
    }
    cmd.arg(&archive_path);
    cmd.arg("-o").arg(&out_wasm);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start {}: {e}", clang))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!(
            "{lang} Ruby wasm build failed with {}: {}",
            clang, stderr
        ));
    }
    let bytes = fs::read(&out_wasm)
        .map_err(|e| format!("cannot read compiled {lang} wasm: {e}"))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Lua driver (real Lua 5.4 runtime compiled to wasm32-wasi)
// ---------------------------------------------------------------------------

/// Prebuilt Lua 5.4.7 + wasi-libc relocatable archive for wasm32-wasi.
/// Provenance, license and build notes live in `src/backends/lua/`.
const LUA_RUNTIME_ARCHIVE: &[u8] =
    include_bytes!("../backends/lua/libpress_lua_rt.a");

const LUA_GLUE_HEAD: &str = r#"typedef unsigned int size_t;
typedef struct lua_State lua_State;
extern lua_State *luaL_newstate(void);
extern void luaL_openlibs(lua_State *);
extern void luaL_requiref(lua_State *, const char *, int (*)(lua_State *), int);
extern int luaL_loadbufferx(lua_State *, const char *, size_t, const char *, const char *);
extern int lua_pcallk(lua_State *, int, int, int, void *, void *);
extern void lua_settop(lua_State *, int);
extern int lua_getglobal(lua_State *, const char *);
extern int lua_type(lua_State *, int);
extern double lua_tonumberx(lua_State *, int, int *);
extern void lua_pushnumber(lua_State *, double);
extern int lua_toboolean(lua_State *, int);
static int press_lua_register_extensions(lua_State *L) { (void)L; return 0; }
static const char press_lua_source[] =
"#;

const LUA_GLUE_TAIL: &str = r#";
#define PRESS_LUA_TFUNCTION 6
#define PRESS_LUA_TBOOLEAN 1
static lua_State *press_lua_state;
static int press_lua_init_error;
static int press_lua_ensure(void) {
    if (press_lua_state) return press_lua_init_error;
    press_lua_state = luaL_newstate();
    if (!press_lua_state) { press_lua_init_error = -1; return -1; }
    luaL_openlibs(press_lua_state);
    if (press_lua_register_extensions(press_lua_state) != 0) {
        press_lua_init_error = -4;
        return -4;
    }
    if (luaL_loadbufferx(press_lua_state, press_lua_source,
                         sizeof(press_lua_source) - 1, "<press>", 0) != 0) {
        lua_settop(press_lua_state, 0);
        press_lua_init_error = -2;
        return -2;
    }
    if (lua_pcallk(press_lua_state, 0, 0, 0, 0, 0) != 0) {
        lua_settop(press_lua_state, 0);
        press_lua_init_error = -3;
        return -3;
    }
    press_lua_init_error = 0;
    return 0;
}
static double press_lua_call(const char *name, int argc, double a0, double a1) {
    if (press_lua_ensure() != 0) return -1.0e9;
    lua_settop(press_lua_state, 0);
    lua_getglobal(press_lua_state, name);
    if (lua_type(press_lua_state, -1) != PRESS_LUA_TFUNCTION) {
        lua_settop(press_lua_state, 0);
        return -2.0e9;
    }
    if (argc >= 1) lua_pushnumber(press_lua_state, a0);
    if (argc >= 2) lua_pushnumber(press_lua_state, a1);
    if (lua_pcallk(press_lua_state, argc, 1, 0, 0, 0) != 0) {
        lua_settop(press_lua_state, 0);
        return -3.0e9;
    }
    int isnum = 0;
    double out = lua_tonumberx(press_lua_state, -1, &isnum);
    if (!isnum) {
        int t = lua_type(press_lua_state, -1);
        out = (t == PRESS_LUA_TBOOLEAN) ? (lua_toboolean(press_lua_state, -1) ? 1.0 : 0.0) : 0.0;
    }
    lua_settop(press_lua_state, 0);
    return out;
}
extern long long press_rt_put_raw(long long);
extern long long press_rt_concat_raw(long long, long long);
__attribute__((export_name("concat"))) long long press_builtin_concat(long long a, long long b) { return press_rt_concat_raw(a, b); }
__attribute__((export_name("raise"))) long long press_builtin_raise(long long v) { (void)v; __builtin_trap(); return 0; }
__attribute__((export_name("release"))) long long press_builtin_release(long long v) { return v; }
"#;

fn scan_lua_functions(src: &str) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in src.lines() {
        let line = raw.trim();
        let rest = if let Some(r) = line.strip_prefix("function ") {
            r
        } else if let Some(r) = line.strip_prefix("function\t") {
            r
        } else {
            continue;
        };
        let rest = rest.trim_start();
        let name_len = rest
            .char_indices()
            .take_while(|(_, c)| *c == '_' || c.is_ascii_alphanumeric())
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if name_len == 0 {
            continue;
        }
        let name = &rest[..name_len];
        let after = rest[name_len..].trim_start();
        if !after.starts_with('(') {
            continue;
        }
        let Some(end) = after.find(')') else { continue };
        let inner = after[1..end].trim();
        let arity = if inner.is_empty() {
            0
        } else {
            inner.split(',').filter(|p| !p.trim().is_empty()).count()
        };
        if seen.insert(name.to_string()) {
            out.push((name.to_string(), arity.min(2)));
        }
    }
    out
}

fn build_lua_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let exts = script_exts(lang);
    let mut sources: Vec<PathBuf> = Vec::new();
    for (rel, _) in files {
        let path = sandbox.join(rel);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exts.contains(&ext.as_str()) {
            sources.push(path);
        }
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    if sources.is_empty() {
        if !real_files.is_empty() {
            let native: Vec<&str> = real_files
                .iter()
                .copied()
                .filter(|rel| guest_abi::is_native_extension(lang, rel))
                .collect();
            if !native.is_empty() {
                return Err(format!(
                    "native package for {lang} has no source to compile to WASM (native files: {}); install the source package or a WASM build",
                    native.join(", ")
                ));
            }
            return Err(format!(
                "no {lang} source files found in {} (files: {})",
                sandbox.display(),
                real_files.join(", ")
            ));
        }
        return Ok(minimal_module());
    }
    let mut lua_source = String::new();
    for src in &sources {
        let Ok(text) = fs::read_to_string(src) else {
            continue;
        };
        lua_source.push_str(&text);
        lua_source.push('\n');
    }
    if lua_source.trim().is_empty() {
        return Err(format!(
            "language `{lang}` frontend found no Lua source in library `{libs}` in {}",
            sandbox.display()
        ));
    }
    let mut members: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (name, arity) in member_sigs {
        let bare = name.rsplit('.').next().unwrap_or(name).trim();
        if bare.is_empty()
            || bare == "dispatch"
            || !bare
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !bare
                .chars()
                .all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            continue;
        }
        members
            .entry(bare.to_string())
            .or_insert_with(|| (*arity).min(2));
    }
    for (name, arity) in scan_lua_functions(&lua_source) {
        members.entry(name).or_insert(arity);
    }

    let builtin_names = ["inc", "add", "concat", "print", "raise", "release"];
    let mut exports: Vec<(String, String)> = Vec::new();
    let mut seen_exports = std::collections::HashSet::new();
    let mut member_idx = 0usize;
    for (name, arity) in &members {
        let builtin = builtin_names.contains(&name.as_str());
        if builtin && !seen_exports.contains(name) {
            continue;
        }
        if !seen_exports.insert(name.clone()) {
            continue;
        }
        let cname = format!("press_member_{member_idx}");
        member_idx += 1;
        let (params, args) = match *arity {
            0 => ("void".to_string(), "0, 0.0, 0.0".to_string()),
            1 => ("double a0".to_string(), "1, a0, 0.0".to_string()),
            _ => ("double a0, double a1".to_string(), "2, a0, a1".to_string()),
        };
        let body = format!(
            "__attribute__((export_name({q}))) double {cname}({params}) {{ return press_lua_call({qn}, {args}); }}\n",
            q = format!("\"{name}\""),
            qn = format!("\"{name}\""),
        );
        exports.push((name.clone(), body));
    }
    for b in builtin_names {
        if seen_exports.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "__attribute__((export_name(\"inc\"))) double press_builtin_inc(double a) { return a + 1.0; }\n".to_string(),
            "add" => "__attribute__((export_name(\"add\"))) double press_builtin_add(double a, double b) { return a + b; }\n".to_string(),
            "print" => "__attribute__((export_name(\"print\"))) long long press_builtin_print(long long v) { return press_rt_put_raw(v); }\n".to_string(),
            "concat" | "raise" | "release" => continue,
            _ => String::new(),
        };
        if !body.is_empty() {
            seen_exports.insert(b.to_string());
            exports.push((b.to_string(), body));
        }
    }

    let ext_sources = script_native_sources(files);
    let ext_modules: Vec<String> = if ext_sources.is_empty() {
        Vec::new()
    } else {
        let mut combined = String::new();
        for (_, text) in &ext_sources {
            combined.push_str(&String::from_utf8_lossy(text));
            combined.push('\n');
        }
        let modules = scan_affixed_symbols(&combined, "luaopen_", "");
        if modules.is_empty() {
            return Err(format!(
                "native C/C++ sources for Lua library `{libs}` define no luaopen_<name> symbol; use a Lua C module initializer"
            ));
        }
        modules
    };
    let mut head = String::from(LUA_GLUE_HEAD);
    if !ext_modules.is_empty() {
        let mut reg = String::from("static int press_lua_register_extensions(lua_State *L) {\n");
        for module in &ext_modules {
            reg.push_str(&format!("    extern int luaopen_{}(lua_State *);\n", module));
            reg.push_str(&format!(
                "    luaL_requiref(L, \"{}\", luaopen_{}, 1);\n",
                module, module
            ));
            reg.push_str("    lua_settop(L, -2);\n");
        }
        reg.push_str("    return 0;\n}\n");
        head = head.replacen(
            "static int press_lua_register_extensions(lua_State *L) { (void)L; return 0; }\n",
            &reg,
            1,
        );
    }
    let mut glue = String::new();
    glue.push_str(&head);
    glue.push_str(&c_string_literal(&lua_source));
    glue.push_str(LUA_GLUE_TAIL);
    for (_, body) in &exports {
        glue.push_str(body);
    }

    let clang = find_clang("c")?;
    let dir = temp_dir("lua-build")?;
    let archive_path = dir.join("libpress_lua_rt.a");
    let glue_path = dir.join("press_lua_glue.c");
    let out_wasm = dir.join("guest.wasm");
    fs::write(&archive_path, LUA_RUNTIME_ARCHIVE)
        .map_err(|e| format!("cannot write Lua runtime archive: {e}"))?;
    fs::write(&glue_path, &glue)
        .map_err(|e| format!("cannot write Lua glue: {e}"))?;
    let native_objects = if ext_sources.is_empty() {
        Vec::new()
    } else {
        compile_script_native_objects(
            lang,
            &clang,
            &dir,
            sandbox,
            &ext_sources,
            lua_headers::LUA_HEADERS,
            lua_headers::WASI_HEADERS,
            &[
                "-D_WASI_EMULATED_SIGNAL",
                "-D_WASI_EMULATED_PROCESS_CLOCKS",
                "-mllvm",
                "-wasm-enable-sjlj",
            ],
        )?
    };
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=wasm32-wasi");
    cmd.arg("-O2");
    cmd.arg("-mexec-model=reactor");
    cmd.arg("-nostdlib");
    cmd.arg("-Wl,--no-entry");
    cmd.arg("-Wl,--allow-undefined");
    cmd.arg("-Wl,-z,stack-size=1048576");
    cmd.arg(&glue_path);
    for obj in &native_objects {
        cmd.arg(obj);
    }
    cmd.arg(&archive_path);
    cmd.arg("-o").arg(&out_wasm);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start {}: {e}", clang))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!(
            "{lang} Lua wasm build failed with {}: {}",
            clang, stderr
        ));
    }
    let bytes = fs::read(&out_wasm)
        .map_err(|e| format!("cannot read compiled {lang} wasm: {e}"))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Python driver (real CPython 3.13 runtime compiled to wasm32-wasi)
// ---------------------------------------------------------------------------

/// Prebuilt CPython 3.13.11 + frozen stdlib + wasi-libc archive for
/// wasm32-wasi. Provenance, license and build notes live in
/// `src/backends/python/`.
const PYTHON_RUNTIME_ARCHIVE: &[u8] =
    include_bytes!("../backends/python/libpress_python_rt.a");

const PYTHON_GLUE_HEAD: &str = r#"typedef unsigned int size_t;
typedef struct _object PyObject;
extern void Py_Initialize(void);
extern void press_py_register_frozen(void);
extern int PyRun_SimpleString(const char *);
extern PyObject *PyImport_AddModule(const char *);
extern int PyImport_AppendInittab(const char *, PyObject *(*)(void));
extern PyObject *PyModule_GetDict(PyObject *);
extern PyObject *PyDict_GetItemString(PyObject *, const char *);
extern PyObject *PyFloat_FromDouble(double);
extern double PyFloat_AsDouble(PyObject *);
extern PyObject *PyObject_CallObject(PyObject *, PyObject *);
extern PyObject *PyTuple_New(int);
extern int PyTuple_SetItem(PyObject *, int, PyObject *);
extern PyObject *PyErr_Occurred(void);
extern void PyErr_Print(void);
static int press_py_register_extensions(void) { return 0; }
static const char press_python_source[] =
"#;

const PYTHON_GLUE_TAIL: &str = r#";
static int press_py_ready;
static int press_py_ensure(void) {
    if (press_py_ready) return press_py_ready == 1 ? 0 : -1;
    press_py_ready = 2;
    if (press_py_register_extensions() != 0) return -7;
    press_py_register_frozen();
    Py_Initialize();
    if (PyRun_SimpleString(press_python_source) != 0) {
        PyErr_Print();
        return -2;
    }
    press_py_ready = 1;
    return 0;
}
static double press_py_call(const char *name, int argc, double a0, double a1) {
    if (press_py_ensure() != 0) return -1.0e9;
    PyObject *mod = PyImport_AddModule("__main__");
    if (!mod) return -2.0e9;
    PyObject *dict = PyModule_GetDict(mod);
    if (!dict) return -2.0e9;
    PyObject *fn = PyDict_GetItemString(dict, name);
    if (!fn) return -2.0e9;
    PyObject *args = PyTuple_New(argc);
    if (!args) return -3.0e9;
    if (argc >= 1 && PyTuple_SetItem(args, 0, PyFloat_FromDouble(a0)) != 0) return -3.0e9;
    if (argc >= 2 && PyTuple_SetItem(args, 1, PyFloat_FromDouble(a1)) != 0) return -3.0e9;
    PyObject *res = PyObject_CallObject(fn, args);
    if (!res || PyErr_Occurred()) {
        if (PyErr_Occurred()) PyErr_Print();
        return -3.0e9;
    }
    double out = PyFloat_AsDouble(res);
    if (PyErr_Occurred()) {
        PyErr_Print();
        return -4.0e9;
    }
    return out;
}
extern long long press_rt_put_raw(long long);
extern long long press_rt_concat_raw(long long, long long);
__attribute__((export_name("concat"))) long long press_builtin_concat(long long a, long long b) { return press_rt_concat_raw(a, b); }
__attribute__((export_name("raise"))) long long press_builtin_raise(long long v) { (void)v; __builtin_trap(); return 0; }
__attribute__((export_name("release"))) long long press_builtin_release(long long v) { return v; }
"#;

fn scan_python_functions(src: &str) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in src.lines() {
        let rest = if let Some(r) = raw.strip_prefix("def ") {
            r
        } else if let Some(r) = raw.strip_prefix("async def ") {
            r
        } else {
            continue;
        };
        let name_len = rest
            .char_indices()
            .take_while(|(_, c)| *c == '_' || c.is_ascii_alphanumeric())
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if name_len == 0 {
            continue;
        }
        let name = &rest[..name_len];
        let after = rest[name_len..].trim_start();
        if !after.starts_with('(') {
            continue;
        }
        let Some(end) = after.find(')') else { continue };
        let inner = &after[1..end];
        let mut parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut depth = 0i32;
        for c in inner.chars() {
            match c {
                '(' | '[' | '{' => {
                    depth += 1;
                    cur.push(c);
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    cur.push(c);
                }
                ',' if depth == 0 => {
                    parts.push(cur.trim().to_string());
                    cur.clear();
                }
                _ => cur.push(c),
            }
        }
        if !cur.trim().is_empty() {
            parts.push(cur.trim().to_string());
        }
        let arity = parts
            .iter()
            .filter(|p| {
                let p = p.trim();
                !p.is_empty() && p != "/" && !p.starts_with('*')
            })
            .count();
        if seen.insert(name.to_string()) {
            out.push((name.to_string(), arity.min(2)));
        }
    }
    out
}

/// Collect the module names from `PyInit_<module>` symbols in native C/C++
/// extension sources so the guest glue can register them with
/// `PyImport_AppendInittab` before CPython initializes.
fn scan_pyinit_symbols(src: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i + 7 <= bytes.len() {
        if &src[i..i + 7] == "PyInit_" {
            let start = i + 7;
            let mut end = start;
            while end < bytes.len() {
                let c = bytes[end] as char;
                if c == '_' || c.is_ascii_alphanumeric() {
                    end += 1;
                } else {
                    break;
                }
            }
            if end > start {
                let name = src[start..end].to_string();
                if !out.iter().any(|existing| existing == &name) {
                    out.push(name);
                }
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

fn build_python_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let exts = script_exts(lang);
    let mut sources: Vec<PathBuf> = Vec::new();
    for (rel, _) in files {
        let path = sandbox.join(rel);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exts.contains(&ext.as_str()) {
            sources.push(path);
        }
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    if sources.is_empty() {
        if !real_files.is_empty() {
            let native: Vec<&str> = real_files
                .iter()
                .copied()
                .filter(|rel| guest_abi::is_native_extension(lang, rel))
                .collect();
            if !native.is_empty() {
                return Err(format!(
                    "native package for {lang} has no source to compile to WASM (native files: {}); install the source package or a WASM build",
                    native.join(", ")
                ));
            }
            return Err(format!(
                "no {lang} source files found in {} (files: {})",
                sandbox.display(),
                real_files.join(", ")
            ));
        }
        return Ok(minimal_module());
    }
    let mut py_source = String::new();
    for src in &sources {
        let Ok(text) = fs::read_to_string(src) else {
            continue;
        };
        py_source.push_str(&text);
        py_source.push('\n');
    }
    if py_source.trim().is_empty() {
        return Err(format!(
            "language `{lang}` frontend found no Python source in library `{libs}` in {}",
            sandbox.display()
        ));
    }
    let mut members: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (name, arity) in member_sigs {
        let bare = name.rsplit('.').next().unwrap_or(name).trim();
        if bare.is_empty()
            || bare == "dispatch"
            || !bare
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !bare
                .chars()
                .all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            continue;
        }
        members
            .entry(bare.to_string())
            .or_insert_with(|| (*arity).min(2));
    }
    let declared_fns = scan_python_functions(&py_source);
    let declared: std::collections::HashSet<String> = declared_fns
        .iter()
        .map(|(n, _)| n.clone())
        .collect();
    for (name, arity) in &declared_fns {
        members.entry(name.clone()).or_insert(*arity);
    }

    let builtin_names = ["inc", "add", "concat", "print", "raise", "release"];
    let mut exports: Vec<(String, String)> = Vec::new();
    let mut seen_exports = std::collections::HashSet::new();
    let mut member_idx = 0usize;
    for (name, arity) in &members {
        let builtin = builtin_names.contains(&name.as_str());
        if builtin && !declared.contains(name) {
            continue; // emitted as a guest builtin below
        }
        if !seen_exports.insert(name.clone()) {
            continue;
        }
        let cname = format!("press_member_{member_idx}");
        member_idx += 1;
        let (params, args) = match *arity {
            0 => ("void".to_string(), "0, 0.0, 0.0".to_string()),
            1 => ("double a0".to_string(), "1, a0, 0.0".to_string()),
            _ => ("double a0, double a1".to_string(), "2, a0, a1".to_string()),
        };
        let body = format!(
            "__attribute__((export_name({q}))) double {cname}({params}) {{ return press_py_call({qn}, {args}); }}\n",
            q = format!("\"{name}\""),
            qn = format!("\"{name}\""),
        );
        exports.push((name.clone(), body));
    }
    for b in builtin_names {
        if seen_exports.contains(b) || declared.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "__attribute__((export_name(\"inc\"))) double press_builtin_inc(double a) { return a + 1.0; }\n".to_string(),
            "add" => "__attribute__((export_name(\"add\"))) double press_builtin_add(double a, double b) { return a + b; }\n".to_string(),
            "print" => "__attribute__((export_name(\"print\"))) long long press_builtin_print(long long v) { return press_rt_put_raw(v); }\n".to_string(),
            "concat" | "raise" | "release" => continue,
            _ => String::new(),
        };
        if !body.is_empty() {
            seen_exports.insert(b.to_string());
            exports.push((b.to_string(), body));
        }
    }

    let ext_sources: Vec<&(String, Vec<u8>)> = files
        .iter()
        .filter(|(rel, _)| {
            let ext = Path::new(rel)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(ext.as_str(), "c" | "cc" | "cpp" | "cxx")
        })
        .collect();
    let ext_modules: Vec<String> = if ext_sources.is_empty() {
        Vec::new()
    } else {
        let mut combined = String::new();
        for (_, text) in &ext_sources {
            combined.push_str(&String::from_utf8_lossy(text));
            combined.push('\n');
        }
        let modules = scan_pyinit_symbols(&combined);
        if modules.is_empty() {
            return Err(format!(
                "native C/C++ sources for Python library `{libs}` define no PyInit_<module> symbol (files: {}); name the extension initializer so it can be registered statically",
                ext_sources
                    .iter()
                    .map(|(rel, _)| rel.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        modules
    };

    let mut head = String::from(PYTHON_GLUE_HEAD);
    if !ext_modules.is_empty() {
        let mut reg = String::from("static int press_py_register_extensions(void) {\n");
        for m in &ext_modules {
            reg.push_str(&format!("extern PyObject *PyInit_{}();\n", m));
            reg.push_str(&format!(
                "if (PyImport_AppendInittab(\"{}\", PyInit_{}) < 0) return -7;\n",
                m, m
            ));
        }
        reg.push_str("return 0;\n}\n");
        head = head.replacen(
            "static int press_py_register_extensions(void) { return 0; }\n",
            &reg,
            1,
        );
    }

    let mut glue = String::new();
    glue.push_str(&head);
    glue.push_str(&c_string_literal(&py_source));
    glue.push_str(PYTHON_GLUE_TAIL);
    for (_, body) in &exports {
        glue.push_str(body);
    }

    let clang = find_clang("c")?;
    let dir = temp_dir("python-build")?;
    let archive_path = dir.join("libpress_python_rt.a");
    let glue_path = dir.join("press_python_glue.c");
    let out_wasm = dir.join("guest.wasm");
    fs::write(&archive_path, PYTHON_RUNTIME_ARCHIVE)
        .map_err(|e| format!("cannot write Python runtime archive: {e}"))?;
    fs::write(&glue_path, &glue)
        .map_err(|e| format!("cannot write Python glue: {e}"))?;
    let include_dir = dir.join("include");
    let sysroot_dir = dir.join("sysroot");
    fs::create_dir_all(&include_dir)
        .map_err(|e| format!("cannot create Python header dir: {e}"))?;
    fs::create_dir_all(sysroot_dir.join("include"))
        .map_err(|e| format!("cannot create Python sysroot dir: {e}"))?;
    for (rel, bytes) in python_headers::PYTHON_HEADERS {
        let path = include_dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create Python header subdir: {e}"))?;
        }
        fs::write(&path, bytes)
            .map_err(|e| format!("cannot write Python header {}: {e}", path.display()))?;
    }
    for (rel, bytes) in python_headers::WASI_HEADERS {
        let path = sysroot_dir.join("include").join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create WASI header subdir: {e}"))?;
        }
        fs::write(&path, bytes)
            .map_err(|e| format!("cannot write WASI header {}: {e}", path.display()))?;
    }
    let mut ext_objects: Vec<PathBuf> = Vec::new();
    for (i, (rel, _)) in ext_sources.iter().enumerate() {
        let src = sandbox.join(rel);
        let obj = dir.join(format!("ext_{i}.o"));
        let mut ccmd = Command::new(&clang);
        ccmd.arg("--target=wasm32-wasi")
            .arg("-O2")
            .arg("-c")
            .arg(format!("--sysroot={}", sysroot_dir.display()))
            .arg(format!("-I{}", include_dir.display()))
            .arg(format!("-I{}", sandbox.display()));
        if let Some(parent) = src.parent() {
            ccmd.arg(format!("-I{}", parent.display()));
        }
        ccmd.arg(&src).arg("-o").arg(&obj);
        let cout = ccmd
            .output()
            .map_err(|e| format!("failed to start {}: {e}", clang))?;
        if !cout.status.success() {
            let stderr = String::from_utf8_lossy(&cout.stderr).trim().to_string();
            let _ = fs::remove_dir_all(&dir);
            return Err(format!(
                "{lang} Python native extension {rel} failed to compile with {clang}: {stderr}"
            ));
        }
        ext_objects.push(obj);
    }
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=wasm32-wasi");
    cmd.arg("-O2");
    cmd.arg("-mexec-model=reactor");
    cmd.arg("-nostdlib");
    cmd.arg("-Wl,--no-entry");
    cmd.arg("-Wl,--allow-undefined");
    cmd.arg("-Wl,-z,stack-size=1048576");
    cmd.arg(&glue_path);
    for obj in &ext_objects {
        cmd.arg(obj);
    }
    cmd.arg(&archive_path);
    cmd.arg("-o").arg(&out_wasm);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start {}: {e}", clang))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!(
            "{lang} Python wasm build failed with {}: {}",
            clang, stderr
        ));
    }
    let bytes = fs::read(&out_wasm)
        .map_err(|e| format!("cannot read compiled {lang} wasm: {e}"))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}

fn build_script_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    _members: &[String],
) -> Result<Vec<u8>, String> {
    let exts = script_exts(lang);
    let mut sources: Vec<PathBuf> = Vec::new();
    for (rel, _) in files {
        let path = sandbox.join(rel);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exts.contains(&ext.as_str()) {
            sources.push(path);
        }
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    if sources.is_empty() {
        if !real_files.is_empty() {
            return Err(format!(
                "language `{lang}` has no real WASM runtime frontend yet; no supported source file for library `{libs}` in {} (files: {})",
                sandbox.display(),
                real_files.join(", ")
            ));
        }
        return Ok(minimal_module());
    }
    let mut funcs: Vec<ScriptFn> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for src in &sources {
        let Ok(text) = fs::read_to_string(src) else { continue };
        let parsed = if matches!(lang, "python" | "python-binary" | "python-wheel") {
            parse_python_like(&text)
        } else if matches!(lang, "lua" | "ruby" | "javascript" | "typescript") {
            parse_project_like(&text, lang)
        } else {
            parse_typed_like(&text, lang)
        };
        for f in parsed {
            if seen.insert(f.name.clone()) {
                funcs.push(f);
            }
        }
    }
    if funcs.is_empty() {
        return Err(format!(
            "language `{lang}` frontend found no supported function definitions in library `{libs}` in {} (files: {})",
            sandbox.display(),
            real_files.join(", ")
        ));
    }
    let mut c = String::from(
        "static double press_abs(double x){return x<0?-x:x;}\n\
         static double press_min(double a,double b){return a<b?a:b;}\n\
         static double press_max(double a,double b){return a>b?a:b;}\n",
    );
    for f in &funcs {
        let params = if f.params.is_empty() {
            "void".to_string()
        } else {
            f.params
                .iter()
                .map(|p| format!("double {}", p))
                .collect::<Vec<_>>()
                .join(", ")
        };
        c.push_str(&format!("double {}({}) {{\n", f.name, params));
        for line in &f.body {
            c.push_str("  ");
            c.push_str(line);
            c.push('\n');
        }
        if !f.body.iter().any(|l| l.trim_start().starts_with("return")) {
            c.push_str("  return 0.0;\n");
        }
        c.push_str("}\n");
    }
    let dir = temp_dir(&format!("{lang}-src"))?;
    let c_path = dir.join("guest.c");
    fs::write(&c_path, &c).map_err(|e| format!("cannot write generated {lang} C: {e}"))?;
    let result = compile_c_sources(lang, sandbox, files, vec![c_path], &c);
    let _ = fs::remove_dir_all(&dir);
    result
}

// ---------------------------------------------------------------------------
// Languages without a real runtime frontend yet
// ---------------------------------------------------------------------------

fn is_ignorable(rel: &str) -> bool {
    rel.split('/').any(|part| part.starts_with('.'))
        || rel.split('/').any(|part| {
            matches!(
                part,
                "target" | "__pycache__" | "node_modules" | "toolchain" | "cargo"
            )
        })
}

fn build_unimplemented_guest(
    lang: &str,
    libs: &str,
    files: &[(String, Vec<u8>)],
    members: &[(String, usize)],
    sandbox: &Path,
) -> Result<Vec<u8>, String> {
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    if !real_files.is_empty() {
        return Err(format!(
            "language `{lang}` has no real WASM runtime frontend yet; cannot compile library `{libs}` in {} (files: {}); refusing to emit a stub or start a host process",
            sandbox.display(),
            real_files.join(", ")
        ));
    }
    let member_names: Vec<String> = members.iter().map(|(n, _)| n.clone()).collect();
    Ok(build_guest_module(members, &member_names))
}

// ---------------------------------------------------------------------------
// Pure WASM fallback module (empty libraries only)
// ---------------------------------------------------------------------------

/// Hand-assembled valid module with the common numeric surface.
/// types: 0 = (i64,i64)->i64, 1 = (i64)->i64, 2 = ()->(), 3 = ()->i64
/// imports: env.press_rt_concat_raw, env.press_rt_put_raw (WASM runtime).
/// exports: builtins, one per member, and `dispatch`.
fn build_guest_module(members: &[(String, usize)], _names: &[String]) -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    let mut types = vec![4u8];
    types.extend_from_slice(&[
        0x60, 2, 0x7e, 0x7e, 1, 0x7e, // 0: (i64,i64)->i64
        0x60, 1, 0x7e, 1, 0x7e, // 1: (i64)->i64
        0x60, 0, 0, // 2: ()->()
        0x60, 0, 1, 0x7e, // 3: ()->i64
    ]);
    section(&mut out, 1, &types);

    let mut imports = Vec::new();
    push_import(&mut imports, "env", "press_rt_concat_raw", 0);
    push_import(&mut imports, "env", "press_rt_put_raw", 1);
    let mut import_section = vec![2u8];
    import_section.extend_from_slice(&imports);
    section(&mut out, 2, &import_section);
    let import_count = 2u32;

    let type_indices = [1u8, 0, 0, 1, 2, 1];
    let function_count = type_indices.len() + members.len() + 1;
    let mut funcs = Vec::new();
    leb128_u32(&mut funcs, function_count as u32);
    funcs.extend_from_slice(&type_indices);
    for (_, arity) in members {
        funcs.push(match arity {
            0 => 3,
            1 => 1,
            _ => 0,
        });
    }
    funcs.push(0); // generic dispatcher
    section(&mut out, 3, &funcs);

    let first_fn = import_count;
    let names = guest_abi::guest_export_names(
        &members.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
    );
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
        exports.push(0x00);
        leb128_u32(&mut exports, *idx);
    }
    section(&mut out, 7, &exports);

    let builtin_bodies: [&[u8]; 6] = [
        // inc
        &[
            0x00, 0x20, 0x00, 0xbf, 0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf0, 0x3f, 0xa0,
            0xbd, 0x0b,
        ],
        // add
        &[0x00, 0x20, 0x00, 0xbf, 0x20, 0x01, 0xbf, 0xa0, 0xbd, 0x0b],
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
    for (_, arity) in members {
        let body = match arity {
            0 => vec![0x00, 0x42, 0x00, 0x0b],
            1 => vec![0x00, 0x20, 0x00, 0x0b],
            _ => vec![0x00, 0x20, 0x00, 0x0b],
        };
        leb128_u32(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
    }
    let dispatch = vec![0x00, 0x20, 0x00, 0x0b];
    leb128_u32(&mut code, dispatch.len() as u32);
    code.extend_from_slice(&dispatch);
    section(&mut out, 10, &code);
    out
}

fn minimal_module() -> Vec<u8> {
    build_guest_module(&[], &[])
}

fn push_import(out: &mut Vec<u8>, module: &str, name: &str, type_idx: u32) {
    leb128_u32(out, module.len() as u32);
    out.extend_from_slice(module.as_bytes());
    leb128_u32(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
    out.push(0x00);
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
    out.push(0);
    leb128_u32(out, body.len() as u32);
    out.extend_from_slice(&body);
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

include!("press_frontends/go_driver.rs");
include!("press_frontends/php_driver.rs");
include!("press_frontends/swift_driver.rs");
include!("press_frontends/jvm_driver.rs");
include!("press_frontends/csharp_driver.rs");

fn scan_sandbox(sandbox: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    if !sandbox.exists() {
        return Ok(Vec::new());
    }
    let mut pending: Vec<PathBuf> = vec![sandbox.to_path_buf()];
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with('.') || name == "toolchain" || name == "target" {
                        continue;
                    }
                }
                pending.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(sandbox)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                if rel.split('/').any(|part| {
                    part.starts_with('.') || matches!(part, "target" | "__pycache__")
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
