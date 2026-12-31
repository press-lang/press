#![cfg(unix)]
//! Real CPython lane proof: the frontend embeds source into a CPython 3.13.11
//! guest compiled to wasm32-wasi with a frozen stdlib. Programs exercise
//! language features the source subset could not run (loops, containers,
//! classes, recursion, exceptions, closures, stdlib imports), and the linked
//! native binary runs with no Python runtime on PATH.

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
    let dir = std::env::temp_dir().join(format!(
        "press_python_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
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
fn python_runtime_runs_real_language_features_without_python_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("python");
    let sandbox = dir.join(".rho/python");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.py"),
        r#"def add(a, b):
    return a + b

def mul(a, b):
    return a * b

def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)

def sumloop(n):
    total = 0
    for i in range(1, int(n) + 1):
        total += i
    return total

def caught():
    try:
        raise ValueError("boom")
    except ValueError:
        return 7

def listdict():
    xs = [1, 2, 3, 4]
    d = {"a": 3, "b": 4}
    evens = sum(x for x in xs if x % 2 == 0)
    return evens + d["a"] * d["b"]

def classes():
    class Point:
        def __init__(self, x, y):
            self.x = x
            self.y = y
        def prod(self):
            return self.x * self.y
    return Point(3, 4).prod()

def closure():
    def mk(n):
        def f(x):
            return x + n
        return f
    return mk(5)(37)

def stdlib():
    import math
    import json
    data = json.loads('{"v": 9}')
    return int(math.sqrt(16)) + data["v"]
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ python \"true\" )\n\
         print(add(2, 3)@python)\n\
         print(mul(4, 5)@python)\n\
         print(sumloop(10)@python)\n\
         print(fib(10)@python)\n\
         print(caught()@python)\n\
         print(listdict()@python)\n\
         print(classes()@python)\n\
         print(closure()@python)\n\
         print(stdlib()@python)\n",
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
        vec!["5", "20", "55", "55", "7", "18", "12", "42", "13"],
        "unexpected Python output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn python_native_extension_runs_without_python_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("python-ext");
    let sandbox = dir.join(".rho/python");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("cext.c"),
        r#"#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *cext_add(PyObject *self, PyObject *args) {
    double a, b;
    if (!PyArg_ParseTuple(args, "dd", &a, &b)) return NULL;
    return PyLong_FromDouble(a + b);
}

static PyObject *cext_mul(PyObject *self, PyObject *args) {
    double a, b;
    if (!PyArg_ParseTuple(args, "dd", &a, &b)) return NULL;
    return PyLong_FromDouble(a * b);
}

static PyMethodDef cext_methods[] = {
    {"add", cext_add, METH_VARARGS, "add doubles"},
    {"mul", cext_mul, METH_VARARGS, "multiply doubles"},
    {NULL, NULL, 0, NULL}
};

static struct PyModuleDef cext_module = {
    PyModuleDef_HEAD_INIT, "cext", NULL, -1, cext_methods
};

PyMODINIT_FUNC PyInit_cext(void) {
    return PyModule_Create(&cext_module);
}
"#,
    )
    .unwrap();
    std::fs::write(
        sandbox.join("lib.py"),
        r#"import cext

def add(a, b):
    return cext.add(a, b)

def mul(a, b):
    return cext.mul(a, b)

def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( demo-lib @ python \"true\" )\n\
         print(add(2, 3)@python)\n\
         print(mul(4, 5)@python)\n\
         print(fib(10)@python)\n",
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
        vec!["5", "20", "55"],
        "unexpected Python extension output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
