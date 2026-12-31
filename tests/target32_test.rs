//! 32-bit target gate: `PRESS_TARGET=i686-unknown-linux-gnu` makes `rho build`
//! emit and link an i686 executable from a 64-bit host. Skipped when the
//! 32-bit Rust standard library or i386 CRT/libc are not installed.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn rust_target_installed(target: &str) -> bool {
    let Ok(out) = Command::new("rustc")
        .args(["--print", "target-libdir", "--target", target])
        .output()
    else {
        return false;
    };
    out.status.success() && Path::new(String::from_utf8_lossy(&out.stdout).trim()).is_dir()
}

/// A 32-bit linker input exists: crt1.o and libc.so, either in the standard
/// i386 locations, in gcc-multilib's `32` directory, or under PRESS_SYSROOT.
fn i386_crt_available() -> bool {
    let mut roots: Vec<PathBuf> = vec![
        PathBuf::from("/usr/lib/i386-linux-gnu"),
        PathBuf::from("/lib/i386-linux-gnu"),
        PathBuf::from("/usr/lib32"),
        PathBuf::from("/lib32"),
    ];
    if let Ok(sysroot) = std::env::var("PRESS_SYSROOT") {
        let base = PathBuf::from(sysroot);
        roots.push(base.join("usr/lib/i386-linux-gnu"));
        roots.push(base.join("usr/lib32"));
        roots.push(base.join("lib32"));
    }
    for root in roots {
        if root.join("crt1.o").is_file() && root.join("libc.so").is_file() {
            return true;
        }
    }
    // Debian/Ubuntu gcc-multilib keeps crt1.o in /usr/lib32; if crtbegin.o or
    // libgcc.a are the only missing pieces the link fails clearly instead of
    // skipping, so check the whole set via the gcc 32-bit directory.
    let gcc = Path::new("/usr/lib/gcc/x86_64-linux-gnu");
    if let Ok(entries) = std::fs::read_dir(gcc) {
        for entry in entries.flatten() {
            let dir = entry.path().join("32");
            if dir.join("crtbegin.o").is_file() && dir.join("libgcc.a").is_file() {
                return true;
            }
        }
    }
    false
}

fn temp_project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "press_target32_{}_{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).expect("create project dir");
    dir
}

#[test]
fn builds_and_runs_a_32_bit_program() {
    let target = "i686-unknown-linux-gnu";
    if !rust_target_installed(target) {
        eprintln!("skipping: rust std for {target} is not installed (rustup target add {target})");
        return;
    }
    if !i386_crt_available() {
        eprintln!("skipping: i386 CRT/libc files not found (install gcc-multilib and libc6-dev-i386)");
        return;
    }
    let dir = temp_project("build");
    let program = "def (mksum(n, acc))(let(a = arr(4); set(a, 0, n) + acc))\n\
def (spin(n, acc))(if(n < 1)(acc)else(spin(n - 1, mksum(n, acc))))\n\
spin(2000, 0)\n";
    std::fs::write(dir.join("pressSRC/main.pressl"), program).expect("write main.pressl");

    let home = dir.join("rho-home");
    let output = Command::new(env!("CARGO_BIN_EXE_rho"))
        .args(["build", dir.to_str().unwrap(), "--keep-intermediates"])
        .env("PRESS_TARGET", target)
        .env("PRESS_RHO_HOME", &home)
        .output()
        .expect("run rho build");
    assert!(
        output.status.success(),
        "rho build failed for {target}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let bin = dir.join("press");
    let bytes = std::fs::read(&bin).expect("read built binary");
    assert_eq!(&bytes[..4], b"\x7fELF", "not an ELF executable");
    assert_eq!(bytes[4], 1, "expected ELFCLASS32 (32-bit) executable");
    let ir = std::fs::read_to_string(dir.join("press.ll")).expect("read press.ll");
    assert!(
        ir.contains("target triple = \"i686-unknown-linux-gnu\""),
        "IR must target i686; first lines:\n{}",
        ir.lines().take(5).collect::<Vec<_>>().join("\n")
    );

    let run = Command::new(&bin).output().expect("run built binary");
    assert!(
        run.status.success(),
        "32-bit binary failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
