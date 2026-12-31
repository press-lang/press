#![cfg(unix)]
//! Reproducibility gate (plan §21.2).
//!
//! Same inputs must give the same bytes: one fixture is built from two
//! different directories, and the emitted objects must be identical. This is
//! the test that backs the `SOURCE_DATE_EPOCH`/no-absolute-path claims, and it
//! only started passing once object emission moved in-process (§18.2 stage 4).
//!
//! The test drives the real `rho build`, so it also covers the whole pipeline
//! (scan → codegen → emit → link) with no shims and no plugins.

use std::path::{Path, PathBuf};
use std::process::Command;

/// One small program: numbers, a native array, and a string — no foreign calls
/// and no plugins, so the build needs only the press pipeline itself.
const PROGRAM: &str = "def (twice(n))(n + n)\nlet(a = arr(4); twice(set(a, 0, 7) + get(a, 0)))\n";

fn temp_project(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("press_repro_{}_{}_{}", name, std::process::id(), n));
    let src = dir.join("pressSRC");
    std::fs::create_dir_all(&src).expect("create project dir");
    std::fs::write(src.join("main.pressl"), PROGRAM).expect("write main.pressl");
    dir
}

fn build(dir: &Path) -> PathBuf {
    let rho = env!("CARGO_BIN_EXE_rho");
    let output = Command::new(rho)
        .args(["build", dir.to_str().unwrap(), "--json", "--keep-intermediates"])
        .output()
        .expect("failed to run rho build");
    assert!(
        output.status.success(),
        "rho build failed for {}:\n{}{}",
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    dir.join("press.o")
}

#[test]
fn same_source_in_two_directories_emits_identical_objects() {
    let a = temp_project("a");
    let b = temp_project("b");
    let object_a = build(&a);
    let object_b = build(&b);

    let bytes_a = std::fs::read(&object_a).expect("press.o missing (first build)");
    let bytes_b = std::fs::read(&object_b).expect("press.o missing (second build)");
    assert!(!bytes_a.is_empty(), "empty object file");
    assert!(
        bytes_a == bytes_b,
        "objects differ: {} bytes vs {} bytes",
        bytes_a.len(),
        bytes_b.len()
    );

    // The linked programs must also behave the same.
    let run_a = Command::new(a.join("press")).output().expect("run a");
    let run_b = Command::new(b.join("press")).output().expect("run b");
    assert_eq!(run_a.stdout, run_b.stdout, "program output differs");
    assert!(run_a.status.success(), "program failed to run");

    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

/// §19.3/§19.5 determinism gate: with a fixed `--codegen-units`, the objects
/// are byte-identical for `--jobs 1` and `--jobs 4` — the partition never
/// depends on the thread count. The fixture forces cross-unit calls (a
/// numeric-ABI chain) plus a `free()` and a `spawn`, so the linked program
/// also proves the per-unit objects link together correctly.
#[test]
fn parallel_codegen_objects_are_job_count_invariant() {
    const MULTI: &str = "def (add1(x))(x + 1)\n\
        def (twice(n))(add1(n) + add1(n))\n\
        def (releaser())(free(arr(4)))\n\
        def (worker(n))(n + 100)\n\
        def (spawner())(join(spawn(worker, 5)))\n\
        releaser()\n\
        spawner()\n\
        twice(20)\n";
    fn project(name: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("press_par_{}_{}_{}", name, std::process::id(), n));
        let src = dir.join("pressSRC");
        std::fs::create_dir_all(&src).expect("create project dir");
        std::fs::write(src.join("main.pressl"), MULTI).expect("write main.pressl");
        dir
    }
    fn build_units(dir: &Path, jobs: usize) -> Vec<(String, Vec<u8>)> {
        let rho = env!("CARGO_BIN_EXE_rho");
        let output = Command::new(rho)
            .args([
                "build",
                dir.to_str().unwrap(),
                "--json",
                "--keep-intermediates",
                "--codegen-units",
                "4",
                "--jobs",
                &jobs.to_string(),
            ])
            .output()
            .expect("failed to run rho build");
        assert!(
            output.status.success(),
            "rho build (jobs={}) failed for {}:\n{}{}",
            jobs,
            dir.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let mut objects = Vec::new();
        for i in 0..4 {
            let p = dir.join(format!("press_unit_{}.o", i));
            if p.exists() {
                objects.push((format!("press_unit_{}.o", i), std::fs::read(&p).unwrap()));
            }
        }
        assert!(!objects.is_empty(), "no unit objects emitted");
        objects
    }

    let a = project("jobs1");
    let objects_1 = build_units(&a, 1);
    let run_a = Command::new(a.join("press"))
        .output()
        .expect("run jobs=1 program");
    assert!(run_a.status.success(), "jobs=1 program failed to run");
    assert_eq!(
        String::from_utf8_lossy(&run_a.stdout).trim(),
        "",
        "parallel-codegen program must produce no output"
    );

    let b = project("jobs4");
    let objects_4 = build_units(&b, 4);
    assert_eq!(
        objects_1, objects_4,
        "unit objects differ between --jobs 1 and --jobs 4"
    );

    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}
