//!
//! One WASM lane for every backend language (plan §4, §18.4).
//! FORCE_REBUILD_MARKER_2026_12_19
//!
//! Each backend language now builds through `shim_lang = "wasm-frontend"`
//! with `shim_src = ""`, so no native shim crate is compiled or linked.

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_project(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "press_wasm_frontend_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let src = dir.join("pressSRC");
    std::fs::create_dir_all(&src).unwrap();
    dir
}

fn main_presses() -> Vec<&'static str> {
    vec![
        "steal( lib.lua @ lua )",
        "steal( lib.python @ python )",
        "steal( lib.ruby @ ruby )",
        "steal( lib.javascript @ javascript )",
        "steal( lib.typescript @ typescript )",
        "steal( lib.java @ java )",
        "steal( lib.kotlin @ kotlin )",
        "steal( lib.worker @ worker )",
    ]
}

fn run_rho_build(dir: &Path) -> std::process::Output {
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home = dir.join(".rho");
    Command::new(rho)
        .args(["build", "--json"])
        .current_dir(dir)
        .env("PATH", path)
        .env("PRESS_RHO_HOME", &home)
        .output()
        .unwrap()
}

#[test]
fn every_backend_language_builds_through_one_wasm_lane() {
    let dir = temp_project("all_languages");
    let src = dir.join("pressSRC");

    let mut main = String::new();
    for line in main_presses() {
        main.push_str(line);
        main.push('\n');
    }
    main.push_str("add(2,3)@lua\n");
    std::fs::write(src.join("main.pressl"), &main).unwrap();

    // Empty library files so the default frontend embeds nothing beyond the
    // base module.
    for lib in [
        "lua",
        "python",
        "ruby",
        "javascript",
        "typescript",
        "java",
        "kotlin",
        "worker",
    ] {
        std::fs::write(dir.join(format!("lib.{lib}")), "").unwrap();
    }

    eprintln!("TEST_CWD: {:?}", std::env::current_dir().unwrap());
    // RECOMPILE_MARKER_2026_12_19_XYZ
    let build = run_rho_build(&dir);

    let stdout = String::from_utf8_lossy(&build.stdout);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        stdout.contains("\"ok\":true"),
        "rho build failed for all-backend project:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );

    // Check the link line has no native shim objects from `src/backends/`.
    let mut entries = Vec::new();
    if let Ok(mut d) = std::fs::read_dir(&dir) {
        while let Some(e) = d.next() {
            if let Ok(e) = e {
                entries.push(e.path());
            }
        }
    }
    eprintln!("workspace entries: {:?}", entries);
    let ll = dir.join("press.ll");
    let ll_text = std::fs::read_to_string(&ll).unwrap();
    assert!(
        !ll_text.contains("src/backends/"),
        "press.ll references a native shim path under src/backends/"
    );
    assert!(
        ll_text.contains("press_shim_"),
        "press.ll should reference WASM-lane shim objects"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
