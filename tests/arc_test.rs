//! ARC gate (plan §20.6): with `--arc`, heap programs are bounded and agree
//! with flag-off output; flag-off IR carries no ARC calls (the pre-ARC
//! compiler is byte-identical when the flag is off).
//!
//! The test drives the real `rho build` the way `reproducibility_test` does:
//! no shims, no plugins. Lua/plugin boundaries are covered by `shim_test`
//! and the press_rt unit tests; this file covers native arrays, literals,
//! and the ATOMIC selection for `spawn` programs.

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_project(name: &str, program: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("press_arc_{}_{}_{}", name, std::process::id(), n));
    let src = dir.join("pressSRC");
    std::fs::create_dir_all(&src).expect("create project dir");
    std::fs::write(src.join("main.pressl"), program).expect("write main.pressl");
    dir
}

fn build(dir: &Path, arc: bool) -> String {
    let rho = env!("CARGO_BIN_EXE_rho");
    let mut args = vec!["build".to_string(), dir.to_str().unwrap().to_string()];
    if arc {
        args.push("--arc".to_string());
    }
    let output = Command::new(rho)
        .args(&args)
        .output()
        .expect("run rho build");
    assert!(
        output.status.success(),
        "rho build{} failed: {}\n{}",
        if arc { " --arc" } else { "" },
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let bin = dir.join("press");
    let run = Command::new(&bin).output().expect("run built binary");
    assert!(
        run.status.success(),
        "binary failed (arc={}): {}",
        arc,
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8_lossy(&run.stdout).trim().to_string()
}

fn ir(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("press.ll")).expect("read press.ll")
}

/// The loop fixture: 200k array blocks, one per iteration. Correct result in
/// both modes is the sum 1..=200000.
const LOOP_PROGRAM: &str = "def mksum(n, acc)(let(a = arr(4); set(a, 0, n) + acc))\n\
def spin(n, acc)(if(n < 1)(acc)else(spin(n - 1, mksum(n, acc))))\n\
spin(200000, 0)\n";

#[test]
fn arc_and_flag_off_agree_on_array_loop() {
    let dir = temp_project("loop", LOOP_PROGRAM);
    let off = build(&dir, false);
    let on = build(&dir, true);
    assert_eq!(off, "Number(2.00001e+10)", "flag-off sum");
    assert_eq!(on, off, "--arc must not change results");

    // Flag off: no ARC allocation calls in the emitted IR. (Declarations of
    // the press_rt entry points are harmless; calls are the behaviour.)
    let dir_off = temp_project("loop_off", LOOP_PROGRAM);
    build(&dir_off, false);
    assert!(
        !ir(&dir_off).contains("call ptr @press_arc_alloc"),
        "flag-off IR must not call press_arc_alloc"
    );
    // Flag on: headered allocation is used.
    let dir_on = temp_project("loop_on", LOOP_PROGRAM);
    build(&dir_on, true);
    assert!(
        ir(&dir_on).contains("call ptr @press_arc_alloc"),
        "--arc IR must allocate through press_arc_alloc"
    );
}

/// String literals under `--arc` carry immortal headers: a literal bound,
/// used, and released at scope exit must not corrupt the program. The gate
/// is cross-mode agreement plus a clean exit (the absolute `len` value is a
/// pre-existing quirk of the numeric `len` builtin on strings).
#[test]
fn arc_string_literals_survive_loop() {
    let program = "def pick(s)(if(len(s) < 1)(s)else(s))\n\
def spin(n)(if(n < 1)(0)else(let(s = \"abcd\"; len(pick(s)) + spin(n - 1))))\n\
spin(1000)\n";
    let dir = temp_project("strlit", program);
    let off = build(&dir, false);
    let on = build(&dir, true);
    assert_eq!(on, off, "string literals must agree across modes");
}

/// `spawn` reachability selects ATOMIC counting (§20.2): the IR references
/// the atomic pair and results agree with flag-off.
#[test]
fn arc_spawn_selects_atomic() {
    let program = "def worker(n)(let(a = arr(8); set(a, 0, n); get(a, 0) + n))\n\
def spin(n, acc)(if(n < 1)(acc)else(spin(n - 1, acc + join(spawn(worker, n)))))\n\
spin(200, 0)\n";
    let dir = temp_project("spawn", program);
    let off = build(&dir, false);
    let on = build(&dir, true);
    assert_eq!(on, off, "spawn results must agree across modes");
    assert!(
        ir(&dir).contains("@press_retain_atomic") || ir(&dir).contains("@press_release_atomic"),
        "ATOMIC pair must be referenced for a spawn program"
    );
}

/// `--debug` (§20.4/§20.5): the flag needs `--arc`, poisons freed blocks and
/// prints one exit-time leak line per live block. A cyclic array leaks by
/// design (D11), so it is the fixture that must produce the report.
#[test]
fn arc_debug_reports_leaks() {
    let rho = env!("CARGO_BIN_EXE_rho");

    // --debug alone is refused with a named reason.
    let dir = temp_project("debug_no_arc", "1\n");
    let out = Command::new(rho)
        .args(["build", dir.to_str().unwrap(), "--debug"])
        .output()
        .expect("run rho build");
    assert!(!out.status.success(), "--debug without --arc must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--debug requires --arc"),
        "expected a named reason, got: {stderr}"
    );

    // A cyclic array: the slot retains the array, so even the escaping let
    // value leaves a live block behind and the report must name it.
    let leaking = "def mk(n)(let(a = arr(1); set(a, 0, a); a))\nmk(3)\n";
    let dir = temp_project("debug_leak", leaking);
    let out = Command::new(rho)
        .args(["build", dir.to_str().unwrap(), "--arc", "--debug"])
        .output()
        .expect("run rho build");
    assert!(
        out.status.success(),
        "--arc --debug build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = Command::new(dir.join("press"))
        .output()
        .expect("run built binary");
    assert!(run.status.success(), "the program itself must still succeed");
    let stdout = String::from_utf8_lossy(&run.stdout).trim().to_string();
    assert!(
        stdout.starts_with("Array(len 1"),
        "the escaped array must still be intact, got: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("press arc leak check"),
        "leak report missing for a cyclic array; stderr: {stderr}"
    );
    assert!(
        stderr.contains("kind=array"),
        "the report must name the block kind; stderr: {stderr}"
    );
}

/// A balanced `--arc --debug` program frees everything, so the report stays
/// silent: the diagnostic must not cry wolf.
#[test]
fn arc_debug_clean_program_is_quiet() {
    let program = "def mksum(n, acc)(let(a = arr(4); set(a, 0, n) + acc))\n\
def spin(n, acc)(if(n < 1)(acc)else(spin(n - 1, mksum(n, acc))))\n\
spin(2000, 0)\n";
    let dir = temp_project("debug_clean", program);
    let output = Command::new(env!("CARGO_BIN_EXE_rho"))
        .args(["build", dir.to_str().unwrap(), "--arc", "--debug"])
        .output()
        .expect("run rho build");
    assert!(
        output.status.success(),
        "debug build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = Command::new(dir.join("press"))
        .output()
        .expect("run built binary");
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "Number(2.001e+06)");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stderr.contains("press arc leak check"),
        "a balanced program must report no leaks; stderr: {stderr}"
    );
}

/// §20.3 rule 1 regression: a `let` binding that is the body's result moves
/// its reference to the caller. Releasing it at scope exit freed a value that
/// escapes — invisible in a normal build (the bytes are still there) and
/// obvious under `--debug` poisoning, which writes 0xDD over the payload.
#[test]
fn arc_debug_escaping_let_value_is_not_freed() {
    let dir = temp_project("debug_escape", "let(a = arr(2); set(a, 0, 7); a)\n");
    let output = Command::new(env!("CARGO_BIN_EXE_rho"))
        .args(["build", dir.to_str().unwrap(), "--arc", "--debug"])
        .output()
        .expect("run rho build");
    assert!(
        output.status.success(),
        "debug build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = Command::new(dir.join("press"))
        .output()
        .expect("run built binary");
    assert!(run.status.success());
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        "Array(len 2)",
        "the escaped array must not be poisoned before it is printed"
    );
}

/// Bounded growth (§20.6): peak RSS of the loop fixture at N and at 10x N
/// must not scale with N under `--arc`. Skipped when `/usr/bin/time` is
/// unavailable (CI hosts vary); the equality tests above still gate
/// correctness.
#[test]
fn arc_loop_rss_is_bounded() {
    let time_bin = Path::new("/usr/bin/time");
    if !time_bin.exists() {
        return;
    }
    let rss_kb = |n: u32| -> u64 {
        let program = format!(
            "def mksum(n, acc)(let(a = arr(4); set(a, 0, n) + acc))\n\
def spin(n, acc)(if(n < 1)(acc)else(spin(n - 1, mksum(n, acc))))\n\
spin({}, 0)\n",
            n
        );
        let dir = temp_project("rss", &program);
        build(&dir, true);
        let out = Command::new(time_bin)
            .args(["-f", "%M", dir.join("press").to_str().unwrap()])
            .output()
            .expect("run /usr/bin/time");
        String::from_utf8_lossy(&out.stderr)
            .trim()
            .parse()
            .expect("parse RSS from /usr/bin/time")
    };
    let small = rss_kb(50_000);
    let large = rss_kb(500_000);
    // 10x iterations must not cost 10x memory; allow generous allocator slop.
    assert!(
        large < small * 2 + 4096,
        "RSS grew with iterations: {small} KB @50k vs {large} KB @500k"
    );
}
