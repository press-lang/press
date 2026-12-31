#![cfg(unix)]
//! Real Go lane proof: the frontend wraps Go package functions with
//! `//go:wasmexport` and builds the package with host Go >= 1.24 as a wasip1
//! reactor (`-buildmode=c-shared`). The reactor `_initialize` export runs
//! once during guest init, then exported members are called through the
//! lowered native binary with no Go runtime on PATH.
//!
//! The fixture exercises real Go semantics the source-subset clang path could
//! not run: slices + `sort`, maps, closures, recursion, goroutines/channels
//! and stdlib `strings`.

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
    let dir = std::env::temp_dir().join(format!("press_go_{}_{}_{}", name, std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
}

fn go_binary() -> Option<(String, String)> {
    let mut candidates: Vec<String> = Vec::new();
    for var in ["PRESS_GO", "GO"] {
        if let Ok(v) = std::env::var(var) {
            if !v.trim().is_empty() {
                candidates.push(v);
            }
        }
    }
    if let Ok(root) = std::env::var("GOROOT") {
        candidates.push(format!("{}/bin/go", root.trim_end_matches('/')));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let h = home.to_string_lossy();
        for rel in [
            ".rho/go/toolchain/usr/lib/go-1.26/bin/go",
            ".rho/go/toolchain/usr/lib/go-1.25/bin/go",
            ".rho/go/toolchain/usr/lib/go-1.24/bin/go",
            ".rho/go/toolchain/usr/local/go/bin/go",
            "go/bin/go",
        ] {
            candidates.push(format!("{h}/{rel}"));
        }
    }
    candidates.push("go".to_string());
    for cand in candidates {
        let Ok(out) = Command::new(&cand).arg("version").output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let Some(pos) = text.find("go1.") else {
            continue;
        };
        let minor: u32 = text[pos + 4..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        if minor >= 24 {
            return Some((cand, text.trim().to_string()));
        }
    }
    None
}

fn go_version() -> Option<String> {
    go_binary().map(|(_, v)| v)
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
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn go_reactor_runs_real_language_features_without_go_on_path() {
    let Some(version) = go_version() else {
        eprintln!("skipping: Go >= 1.24 toolchain not available");
        return;
    };
    eprintln!("using {version}");
    let dir = temp_project("go");
    let sandbox = dir.join(".rho/go");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.go"),
        r#"package lib

import (
	"sort"
	"strings"
)

func add(a, b int) int { return a + b }

func mul(a, b float64) float64 { return a * b }

func sumloop(n int) int {
	total := 0
	for i := 0; i <= n; i++ {
		total += i
	}
	return total
}

func fib(n int) int {
	if n < 2 {
		return n
	}
	return fib(n-1) + fib(n-2)
}

func mapsum(n int) int {
	m := map[string]int{"a": 3, "b": 4}
	return m["a"]*m["b"] + n
}

func slicesort(n int) int {
	xs := []int{n, 5, 1, 3}
	sort.Ints(xs)
	return xs[1]
}

func closure(n int) int {
	mk := func(k int) func(int) int {
		return func(x int) int { return x + k }
	}
	return mk(n)(1)
}

func goroutine(n int) int {
	ch := make(chan int, 1)
	go func(v int) { ch <- v * v }(n)
	return <-ch
}

func wordscore(n int) int {
	s := "hello"
	return strings.Count(s, "l") + n
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ go \"true\" )\n\
         print(add(2, 3)@go)\n\
         print(mul(4, 5)@go)\n\
         print(sumloop(10)@go)\n\
         print(fib(10)@go)\n\
         print(mapsum(2)@go)\n\
         print(slicesort(4)@go)\n\
         print(closure(5)@go)\n\
         print(goroutine(6)@go)\n\
         print(wordscore(5)@go)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "Go build failed: {combined}");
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
    assert!(run.status.success(), "Go binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20", "55", "55", "14", "3", "6", "36", "7"],
        "unexpected Go output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn go_external_module_dependency_runs_without_go_on_path() {
    let Some((go, version)) = go_binary() else {
        eprintln!("skipping: Go >= 1.24 toolchain not available");
        return;
    };
    eprintln!("using {version}");
    let dir = temp_project("goext");
    let sandbox = dir.join(".rho/go");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("go.mod"),
        "module pressenv\n\ngo 1.24\n\nrequire github.com/google/uuid v1.6.0\n",
    )
    .unwrap();
    std::fs::write(
        sandbox.join("lib.go"),
        r#"package lib

import (
	"strings"
	"github.com/google/uuid"
)

func codeadd(a, b int) int {
	if uuid.New() != uuid.Nil {
		return a + b + 1
	}
	return a + b
}

func dashcheck(n int) int {
	u := uuid.New().String()
	if strings.Count(u, "-") == 4 {
		return n + 10
	}
	return n
}
"#,
    )
    .unwrap();
    // Fetch the external module through Go's own package manager (the same
    // `go get` path rho uses) into the sandbox module cache. Skip when the
    // module proxy is unreachable so offline runs stay green.
    let download = Command::new(&go)
        .args(["mod", "download"])
        .current_dir(&sandbox)
        .env("GOMODCACHE", sandbox.join("pkg/mod"))
        .env("GOCACHE", dir.join(".gocache"))
        .env("GOFLAGS", "-mod=mod")
        .output();
    let ok = download
        .as_ref()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("skipping: could not download github.com/google/uuid (offline?)");
        return;
    }
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ go \"true\" )\n\
         print(codeadd(2, 3)@go)\n\
         print(dashcheck(5)@go)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "Go external module build failed: {combined}"
    );
    let run = run_without_language_runtime(&dir);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success(),
        "Go external module binary failed: {stderr}"
    );
    assert_eq!(
        output_lines(&run),
        vec!["6", "15"],
        "unexpected Go external module output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
