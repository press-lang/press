//! New integration test for the all-backend WASM lane build.
//! Each backend language builds through `shim_lang = "wasm-frontend"`
//! with `shim_src = ""`, so no native shim crate is compiled or linked.

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_project(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "press_wasm_frontend_build_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let src = dir.join("pressSRC");
    std::fs::create_dir_all(&src).unwrap();
    dir
}

fn main_presses() -> Vec<(&'static str, &'static str)> {
    vec![
        ("lua", "steal( lib.lua @ lua )"),
        ("python", "steal( lib.python @ python )"),
        ("ruby", "steal( lib.ruby @ ruby )"),
        ("javascript", "steal( lib.javascript @ javascript )"),
        ("typescript", "steal( lib.typescript @ typescript )"),
        ("java", "steal( lib.java @ java )"),
        ("kotlin", "steal( lib.kotlin @ kotlin )"),
        ("worker", "steal( lib.worker @ worker )"),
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
fn all_backend_languages_build_through_one_wasm_lane() {
    let dir = temp_project("all_languages");
    let src = dir.join("pressSRC");

    let mut main = String::new();
    for (lang, line) in main_presses() {
        let _ = std::fs::write(dir.join(format!("lib.{lang}")), "");
        main.push_str(line);
        main.push('\n');
    }
    main.push_str("add(2,3)@lua\n");
    std::fs::write(src.join("main.pressl"), &main).unwrap();

    let build = run_rho_build(&dir);

    let stdout = String::from_utf8_lossy(&build.stdout);
    let stderr = String::from_utf8_lossy(&build.stderr);
    let log_path = std::env::temp_dir().join(format!(
        "press_test_build_out_{}.log",
        std::process::id()
    ));
    eprintln!("log_path: {:?}", log_path);
    std::fs::write(&log_path, format!("stdout:\n{}\nstderr:\n{}", stdout, stderr)).unwrap();
    assert!(
        stdout.contains("\"ok\":true"),
        "rho build failed for all-backend project:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );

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
