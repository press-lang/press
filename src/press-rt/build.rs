//! Point the crate at the generated plugin table.
//!
//! `rho build` writes `press_plugins_gen.rs` (the pinned plugins, their
//! executables and functions) into the project, then builds this crate with
//! `PRESS_PLUGINS_GEN_RS` set to its absolute path. Baked together, the
//! resulting `libpress_rt.a` carries exactly the plugins that build pinned.
//! Without the variable (standalone `cargo build`/`cargo test` here) an
//! empty table is used, so the crate still compiles and its unit tests run.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=PRESS_PLUGINS_GEN_RS");
    let generated = match std::env::var("PRESS_PLUGINS_GEN_RS") {
        Ok(path) if !path.is_empty() => PathBuf::from(path),
        _ => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("empty_plugins_gen.rs"),
    };
    if generated.is_file() {
        println!("cargo:rerun-if-changed={}", generated.display());
    }
    println!(
        "cargo:rustc-env=PRESS_PLUGINS_GEN_RS={}",
        generated.display()
    );
}
