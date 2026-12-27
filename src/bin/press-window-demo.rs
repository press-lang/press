//! Host demo runner for `examples/window_demo`.
//!
//! Builds the Rust guest crate for `wasm32-unknown-unknown`, lowers the
//! module through `press::wasm_lower`, links it with `press-rt`, and runs
//! its `window_demo` export. With no display (or when `PRESS_WINDOW` points
//! at a missing host binary) the guest takes the headless fallback path and
//! still finishes cleanly.

use std::path::PathBuf;

fn main() {
    if let Err(e) = run() {
        eprintln!("press-window-demo: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let demo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/window_demo");
    let tmp = std::env::temp_dir().join(format!("press_window_demo_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)
        .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
    let exe = press::window_demo::build_demo_exe(&demo_dir, &tmp)?;
    let output = press::window_demo::run_headless(&exe, &tmp)?;
    print!("{output}");
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}
