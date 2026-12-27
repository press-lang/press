//! Build and run the Rust window guest demo crate.
//!
//! Used by `press-window-demo` and by `rho build` when the project is a
//! standalone Rust guest crate (a `Cargo.toml` with no Press source entry
//! point). The crate is compiled to `wasm32-unknown-unknown`, lowered through
//! `wasm_lower`, linked with `press-rt`, and wrapped in a tiny native harness
//! that calls the `window_demo` export.

use std::path::{Path, PathBuf};
use std::process::Command;

fn run_cmd(cmd: &mut Command, what: &str) -> Result<std::process::Output, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("failed to start {what}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{what} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(out)
}

const HARNESS_SRC: &str = r#"#![allow(non_camel_case_types, dead_code)]
use std::ffi::{CStr, c_char};
#[repr(C)]
struct FnEntry { name: *const c_char, f: usize }
#[repr(C)]
struct Shim {
    language: *const c_char,
    nfns: u32,
    _pad: u32,
    fns: *const FnEntry,
    _init: usize,
    _fini: usize,
}
type PressFn = unsafe extern "C" fn(*const u64, u32, *mut u64) -> u32;
extern "C" { fn press_shim_wasm_aot() -> *const Shim; }
fn main() {
    unsafe {
        let shim = press_shim_wasm_aot();
        assert!(!shim.is_null(), "shim descriptor is null");
        let fns = std::slice::from_raw_parts((*shim).fns, (*shim).nfns as usize);
        for e in fns {
            if CStr::from_ptr(e.name).to_str().unwrap() == "window_demo" {
                let f: PressFn = std::mem::transmute(e.f);
                let mut out: u64 = 0;
                let status = f(std::ptr::null(), 0, &mut out as *mut u64);
                println!("window_demo status={status} out={out}");
                if status != 0 {
                    std::process::exit(1);
                }
                return;
            }
        }
        panic!("window_demo export not found");
    }
}
"#;

/// Build a Rust guest demo crate into a native harness executable.
/// `work_dir` must be an empty scratch directory; the executable is written
/// inside it and the caller may remove the directory after copying it.
pub fn build_demo_exe(demo_dir: &Path, work_dir: &Path) -> Result<PathBuf, String> {
    let manifest = demo_dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Err(format!(
            "guest demo crate manifest not found at {}",
            manifest.display()
        ));
    }
    std::fs::create_dir_all(work_dir)
        .map_err(|e| format!("cannot create {}: {e}", work_dir.display()))?;

    // 1. Build the guest crate for wasm32-unknown-unknown.
    let demo_target = work_dir.join("demo-target");
    run_cmd(
        Command::new("cargo")
            .args([
                "build",
                "--release",
                "--target",
                "wasm32-unknown-unknown",
                "--manifest-path",
            ])
            .arg(&manifest)
            .arg("--target-dir")
            .arg(&demo_target),
        "cargo build (window_demo)",
    )?;
    let crate_name = std::fs::read_to_string(&manifest)
        .ok()
        .and_then(|text| {
            let mut in_package = false;
            for line in text.lines() {
                let line = line.trim();
                if line == "[package]" {
                    in_package = true;
                    continue;
                }
                if line.starts_with('[') && in_package {
                    break;
                }
                if in_package && line.starts_with("name") {
                    if let Some((_, value)) = line.split_once('=') {
                        let name = value.trim().trim_matches('"');
                        if !name.is_empty() {
                            return Some(name.replace('-', "_"));
                        }
                    }
                }
            }
            None
        })
        .unwrap_or_else(|| "window_demo".to_string());
    let wasm_path = demo_target
        .join("wasm32-unknown-unknown/release")
        .join(format!("{crate_name}.wasm"));
    let bytes = std::fs::read(&wasm_path)
        .map_err(|e| format!("cannot read {}: {e}", wasm_path.display()))?;

    // 2. Lower the demo module into a native object.
    let object = work_dir.join("window_demo.o");
    let opts = crate::wasm_lower::LowerOptions::default();
    crate::wasm_lower::lower_to_object(&bytes, &opts, &object)
        .map_err(|e| format!("lower failed: {e}"))?;

    // 3. Build press-rt as a staticlib.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let rt_manifest = root.join("src/press-rt/Cargo.toml");
    let rt_target = work_dir.join("rt-target");
    run_cmd(
        Command::new("cargo")
            .args(["build", "--release", "--manifest-path"])
            .arg(&rt_manifest)
            .arg("--target-dir")
            .arg(&rt_target),
        "cargo build (press-rt)",
    )?;
    let archive = rt_target.join("release/libpress_rt.a");
    if !archive.is_file() {
        return Err(format!(
            "press-rt archive not found at {}",
            archive.display()
        ));
    }

    // 4. Generate and compile the tiny harness.
    let harness_src = work_dir.join("harness.rs");
    std::fs::write(&harness_src, HARNESS_SRC)
        .map_err(|e| format!("cannot write harness: {e}"))?;
    let exe = work_dir.join("window_demo_harness");
    run_cmd(
        Command::new("rustc")
            .args(["--edition", "2021", "-C", "relocation-model=static"])
            .arg(&harness_src)
            .arg("-o")
            .arg(&exe)
            .arg("-C")
            .arg(format!("link-arg={}", object.display()))
            .arg("-C")
            .arg(format!("link-arg={}", archive.display())),
        "rustc (demo harness)",
    )?;
    Ok(exe)
}

/// Run the built harness with no display and a missing window host so the
/// guest takes the headless fallback path. Returns the harness output.
pub fn run_headless(exe: &Path, work_dir: &Path) -> Result<String, String> {
    let run = run_cmd(
        Command::new(exe)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env(
                "PRESS_WINDOW",
                work_dir.join("no-such-press-window"),
            ),
        "window demo",
    )?;
    Ok(format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    ))
}
