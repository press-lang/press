//! New integration test for the all-backend WASM lane build.
//! Each backend language builds through `shim_lang = "wasm-frontend"`
//! with `shim_src = ""`, so no native shim crate is compiled or linked.

use std::path::PathBuf;
use std::process::Command;

fn temp_project(name: &str) -> PathBuf {
    let dir = PathBuf::from("/tmp/press_test").join(name);
    let _ = std::fs::create_dir_all(&dir);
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

#[test]
fn all_backend_languages_build_through_one_wasm_lane() {
    let dir = temp_project("all_languages");
    let src = dir.join("pressSRC");
    std::fs::create_dir_all(&src).unwrap();

    let mut main = String::new();
    for (lang, line) in main_presses() {
        let _ = std::fs::write(dir.join(format!("lib.{lang}")), "");
        main.push_str(line);
        main.push('\n');
    }
    main.push_str("add(2,3)@lua\n");
    std::fs::write(src.join("main.pressl"), &main).unwrap();

    let rho = std::env::var("RHO_BIN")
        .unwrap_or_else(|_| "../target/debug/rho".into());
    let home = std::env::var("PRESS_RHO_HOME")
        .unwrap_or_else(|_| "../target/debug/.rho".into());
    let env = vec![
        (
            "PATH".to_owned(),
            "../target/debug:.:".to_owned()
                + &std::env::var("PATH").unwrap(),
        ),
        ("PRESS_RHO_HOME".to_owned(), home),
    ];

    let build = Command::new(&rho)
        .args(["build", "--json"])
        .current_dir(&dir)
        .envs(env)
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&build.stdout);
    let stderr = String::from_utf8_lossy(&build.stderr);
    let log_path = std::path::PathBuf::from("/tmp/press_test_build_out.log");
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
}
