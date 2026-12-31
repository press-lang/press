#![cfg(unix)]
//! Real PHP lane proof: the frontend embeds source into a PHP 8.2.6 embed
//! (php_embed SAPI) guest compiled to wasm32-wasi. Programs exercise language
//! features the source subset could not run (loops, arrays, closures,
//! recursion, exceptions, JSON), and the linked native binary runs with no
//! PHP runtime on PATH.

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

fn temp_project(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("press_php_{}_{}_{}", name, std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
}

fn has_clang() -> bool {
    ["clang-21", "clang-20", "clang-19", "clang"]
        .iter()
        .any(|c| {
            Command::new(c)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
}

fn build(dir: &Path) -> std::process::Output {
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new(rho)
        .args(["build", "--json", "--keep-intermediates"])
        .current_dir(dir)
        .env("PATH", path)
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .env("PRESS_RHO_CACHE", test_cache_dir())
        .output()
        .unwrap()
}

fn run_without_language_runtime(dir: &Path) -> std::process::Output {
    Command::new(dir.join("press"))
        .env("PATH", "/nonexistent")
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary")
}

fn output_lines(out: &std::process::Output) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn php_runtime_runs_real_language_features_without_php_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("php");
    let sandbox = dir.join(".rho/php");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.php"),
        r#"<?php
function add($a, $b) {
    return $a + $b;
}
function mul($a, $b) {
    return $a * $b;
}
function fib($n) {
    if ($n < 2) return $n;
    return fib($n - 1) + fib($n - 2);
}
function sumloop($n) {
    $t = 0;
    for ($i = 1; $i <= (int)$n; $i++) {
        $t += $i;
    }
    return $t;
}
function caught() {
    try {
        throw new Exception("boom");
    } catch (Exception $e) {
        return 7;
    }
}
function arr() {
    $xs = [1, 2, 3, 4];
    $evens = 0;
    foreach ($xs as $x) {
        if ($x % 2 == 0) $evens += $x;
    }
    $d = ["a" => 3, "b" => 4];
    return $evens + $d["a"] * $d["b"];
}
function closure() {
    $mk = function($n) {
        return function($x) use ($n) {
            return $x + $n;
        };
    };
    $f = $mk(5);
    return $f(37);
}
function stdlib() {
    $d = json_decode('{"v": 9}', true);
    return $d["v"] + 4;
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ php \"true\" )\n\
         print(add(2, 3)@php)\n\
         print(mul(4, 5)@php)\n\
         print(sumloop(10)@php)\n\
         print(fib(10)@php)\n\
         print(caught()@php)\n\
         print(arr()@php)\n\
         print(closure()@php)\n\
         print(stdlib()@php)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "build failed: {combined}");
    let ll = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(
        !ll.contains("press_bridge"),
        "host bridge still referenced in IR"
    );
    assert!(
        !ll.contains("press_rt_bridge_call"),
        "host bridge call still referenced in IR"
    );
    let run = run_without_language_runtime(&dir);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20", "55", "55", "7", "18", "42", "13"],
        "unexpected PHP output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn php_native_extension_runs_without_php_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("phpext");
    let sandbox = dir.join(".rho/php");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("cext.c"),
        r#"#include "php.h"

PHP_FUNCTION(cext_mul) {
    zend_long a, b;
    ZEND_PARSE_PARAMETERS_START(2, 2)
        Z_PARAM_LONG(a)
        Z_PARAM_LONG(b)
    ZEND_PARSE_PARAMETERS_END();
    RETURN_LONG(a * b);
}

ZEND_BEGIN_ARG_INFO_EX(arginfo_cext_mul, 0, 0, 2)
    ZEND_ARG_INFO(0, a)
    ZEND_ARG_INFO(0, b)
ZEND_END_ARG_INFO()

static const zend_function_entry cext_functions[] = {
    PHP_FE(cext_mul, arginfo_cext_mul)
    PHP_FE_END
};

zend_module_entry cext_module_entry = {
    STANDARD_MODULE_HEADER,
    "cext",
    cext_functions,
    NULL, NULL, NULL, NULL, NULL,
    "1.0",
    STANDARD_MODULE_PROPERTIES
};
"#,
    )
    .unwrap();
    std::fs::write(
        sandbox.join("lib.php"),
        r#"<?php
function mul($a, $b) { return cext_mul((int)$a, (int)$b); }
function add($a, $b) { return $a + $b; }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ php \"true\" )\n\
         print(add(2, 3)@php)\n\
         print(mul(4, 5)@php)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "build failed: {combined}");
    let run = run_without_language_runtime(&dir);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20"],
        "unexpected PHP extension output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
