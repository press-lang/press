//! Build-time WebAssembly compiler driver.
//!
//! Runtime: `press_wasm_compiler <language> {lib} {sandbox} {output}`.
//!
//! The driver installs the language's known WebAssembly compiler into the
//! global sandbox (`$PRESS_RHO_HOME/<language>/toolchain`) when it is missing,
//! runs that compiler on the sandbox library, and writes the produced `.wasm`
//! to `{output}` for `press::wasm_lower`. It emits no Press glue code and
//! does not compile anything itself.

use press::wasm_compilers;
use std::env;
use std::fs;
use std::path::Path;

const VERSION: &str = "press_wasm_compiler 1.0.0";

fn fail(output: &Path, message: &str) -> ! {
    let _ = fs::remove_file(output);
    eprintln!("press_wasm_compiler: {message}");
    std::process::exit(1);
}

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

    let root = env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let bytes = match wasm_compilers::compile_to_wasm(&lang, libs, sandbox, output, &root) {
        Ok(bytes) => bytes,
        Err(message) => fail(output, &message),
    };
    if let Some(parent) = output.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            fail(output, &format!("cannot create {}: {e}", parent.display()));
        }
    }
    if let Err(e) = fs::write(output, &bytes) {
        fail(output, &format!("cannot write {}: {e}", output.display()));
    }
}
