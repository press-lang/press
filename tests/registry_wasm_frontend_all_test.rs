#![cfg(unix)]
//! Registry gate for the backend languages: each one must use a real WASM
//! frontend (not a Rust staticlib shim and not the fallback helper), and every
//! backend language must build and run through the one WASM lane.

use press::ecosystem::{environment_languages, LanguageDef};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Shared build cache so test builds reuse frontend output and lowered shims.
fn test_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PRESS_TEST_CACHE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("press-test-cache")
}

const BACKEND_LANGUAGES: [&str; 9] = [
    "lua",
    "python",
    "ruby",
    "javascript",
    "typescript",
    "java",
    "kotlin",
    "go",
    "php",
];

fn language(key: &str) -> LanguageDef {
    environment_languages()
        .into_iter()
        .find(|l| l.key == key)
        .unwrap_or_else(|| panic!("missing ecosystem `{}`", key))
}

#[test]
fn backend_languages_use_real_wasm_frontends() {
    for key in BACKEND_LANGUAGES {
        let def = language(key);
        assert!(
            def.is_wasm_frontend(),
            "{} must use the WASM frontend lane, not a native shim",
            key
        );
        assert!(
            def.runtime.is_some(),
            "{} must declare a guest runtime asset",
            key
        );
        assert!(
            def.wasm_target.as_deref().is_some_and(|t| t.contains("wasm32")),
            "{} must declare a wasm32 target feature set",
            key
        );
        assert!(
            !def.imports.is_empty(),
            "{} must declare its guest ABI imports",
            key
        );
        let frontend = def
            .frontend
            .as_deref()
            .unwrap_or_else(|| panic!("{} has no frontend command", key));
        assert!(
            frontend.contains("press_wasm_compiler"),
            "{} must use the WASM compiler frontend, got `{}`",
            key,
            frontend
        );
        assert!(
            !frontend.contains("wasm_frontend_default"),
            "{} must not use the fallback frontend: `{}`",
            key,
            frontend
        );
        assert!(
            def.frontend_tool.is_some(),
            "{} must declare a frontend_tool",
            key
        );
        assert!(
            def.shim_src.is_none(),
            "{} must not point at a native shim crate",
            key
        );
        assert!(
            !def.imports.iter().any(|b| b.contains("bridge")),
            "{} still lists a host bridge import",
            key
        );
        assert!(def.shim.is_some(), "{} has no shim library name", key);
        assert!(
            matches!(def.thread_class(), "serialized" | "none" | "free"),
            "{} has an unknown thread class",
            key
        );
    }
}

fn temp_project(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "press_wasm_compiler_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let src = dir.join("pressSRC");
    std::fs::create_dir_all(&src).unwrap();
    dir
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
        .args(["build", "--json", "--keep-intermediates"])
        .current_dir(dir)
        .env("PATH", path)
        .env("PRESS_RHO_HOME", &home)
        .env("PRESS_RHO_CACHE", test_cache_dir())
        .output()
        .unwrap()
}

#[test]
fn every_backend_language_builds_and_runs_through_one_wasm_lane() {
    let dir = temp_project("all_languages");
    let src = dir.join("pressSRC");
    let mut main = String::new();
    for lang in BACKEND_LANGUAGES {
        main.push_str(&format!("steal( lib @ {} \"true\" )\n", lang));
    }
    main.push_str("print(add(2,3)@lua)@lua\n");
    std::fs::write(src.join("main.pressl"), &main).unwrap();

    let build = run_rho_build(&dir);
    let stdout = String::from_utf8_lossy(&build.stdout);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        stdout.contains("\"ok\":true"),
        "rho build failed for all-backend project:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );

    let ll_text = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(
        !ll_text.contains("src/backends/"),
        "press.ll references a native shim path under src/backends/"
    );
    assert!(
        ll_text.contains("press_shim_"),
        "press.ll should reference WASM-lane shim objects"
    );

    let run = Command::new(dir.join("press"))
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run binary");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(run.status.success(), "binary failed: {}", combined);
    assert!(
        combined.contains('5'),
        "WASM frontend did not return the expected value: {}",
        combined
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pong_shape_builds_for_each_backend_language_without_native_shim() {
    for (i, lang) in BACKEND_LANGUAGES.iter().enumerate() {
        let dir = temp_project(&format!("pong_{i}"));
        let src = dir.join("pressSRC");
        let main = format!(
            "steal( lib @ {lang} \"true\" )\n\
             def (frame(x))( add(x, inc(x)@{lang})@{lang} )\n\
             print(frame(2))@{lang}\n"
        );
        std::fs::write(src.join("main.pressl"), main).unwrap();
        let build = run_rho_build(&dir);
        let stdout = String::from_utf8_lossy(&build.stdout);
        let stderr = String::from_utf8_lossy(&build.stderr);
        assert!(
            stdout.contains("\"ok\":true"),
            "rho build failed for {lang}:\n{stdout}\n{stderr}"
        );
        let ll_text = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
        assert!(
            !ll_text.contains("src/backends/"),
            "{lang}: press.ll references a native shim path under src/backends/"
        );
        let run = Command::new(dir.join("press"))
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run binary");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(run.status.success(), "{lang} binary failed: {combined}");
        assert!(combined.contains('5'), "{lang} wrong output: {combined}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
