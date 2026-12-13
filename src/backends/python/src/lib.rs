//! Python backend, in Rust (plan §18.4).
//!
//! One long-lived `python3` child per process, spoken to over a tagged
//! binary protocol on a pair of pipes, speaking the ABI in
//! `src/press_shim.h` / `src/abi.rs`.
//!
//! Why a child and not an embedded CPython: the ABI only needs the six
//! dispatch functions, and linking `libpython` requires the interpreter's
//! development headers at build time. A persistent child keeps the same
//! "one runtime per family per process, never a per-call spawn" rule (P1)
//! while staying buildable on hosts that ship `python3` without
//! `Python.h`.
//!
//! The bootstrap implemented inside the child provides
//! inc/add/concat/raise/eval/release; every guest exception is caught
//! there and returned as a `PRESS_STATUS_THROW` response, so a Python
//! traceback never becomes a host segfault. Only `press_shim_python()` is
//! exported.
//!
//! Behaviour is a faithful port of `src/backends/python` (the deleted C++ shim),
//! which this replaces (fork/pipe plumbing becomes `std::process`);
//! `press/tests/shim_test.rs` (python cases) is the differential gate.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::c_int;
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

mod abi;
mod shim;

pub use abi::*;
pub use shim::*;

// ---------------------------------------------------------------------------
// Bootstrap run by the child (byte-identical to the C++ shim's). It reads
// requests from stdin and writes responses to stdout, both as raw bytes;
// no other output is allowed on fd 1.
// ---------------------------------------------------------------------------

const BOOTSTRAP: &str = r##"
import struct
import sys

inp = sys.stdin.buffer
out = sys.stdout.buffer
objects = []


def read_exact(n):
    chunks = []
    while n > 0:
        chunk = inp.read(n)
        if not chunk:
            raise EOFError
        chunks.append(chunk)
        n -= len(chunk)
    return b"".join(chunks)


def read_u32():
    return struct.unpack("<I", read_exact(4))[0]


def read_tagged():
    tag = read_exact(1)[0]
    if tag in (0, 1, 2):
        return None if tag == 0 else (tag == 1)
    if tag == 3:
        return struct.unpack("<d", read_exact(8))[0]
    if tag in (4, 6):
        size = read_u32()
        return read_exact(size).decode("utf-8", "replace")
    if tag == 5:
        index = struct.unpack("<Q", read_exact(8))[0]
        if 0 < index <= len(objects):
            return objects[index - 1]
        return None
    raise ValueError("unknown argument tag %d" % tag)


def tagged_bytes(value, error=False):
    if error:
        data = str(value).encode("utf-8")
        return b"\x06" + struct.pack("<I", len(data)) + data
    if value is None:
        return b"\x00"
    if value is True:
        return b"\x01"
    if value is False:
        return b"\x02"
    if isinstance(value, (int, float)):
        return b"\x03" + struct.pack("<d", float(value))
    if isinstance(value, str):
        data = value.encode("utf-8")
        return b"\x04" + struct.pack("<I", len(data)) + data
    objects.append(value)
    return b"\x05" + struct.pack("<Q", len(objects))


def inc(x):
    return x + 1


def add(a, b):
    return a + b


def concat(a, b):
    return str(a) + str(b)


def py_print(*args):
    # stdout carries the protocol, so log output goes to stderr.
    print(*args, file=sys.stderr, flush=True)
    return None


def raise_intentional():
    raise RuntimeError("press python shim: intentional")


def press_eval(source):
    return eval(source, {})


def release(value):
    # A handle round-trips back to its object, so release drops the first
    # table entry that is that exact object.
    for index, held in enumerate(objects):
        if held is value:
            objects[index] = None
            break
    return None


FUNCTIONS = {
    "inc": inc,
    "add": add,
    "concat": concat,
    "print": py_print,
    "raise": raise_intentional,
    "eval": press_eval,
    "release": release,
}

while True:
    try:
        name_size = read_u32()
    except EOFError:
        break
    name = read_exact(name_size).decode("utf-8", "replace")
    argc = read_u32()
    args = [read_tagged() for _ in range(argc)]
    try:
        function = FUNCTIONS[name]
        result = function(*args)
        status = 0
        error = False
    except KeyError:
        status = 1
        result = "unknown Python function: " + name
        error = True
    except Exception as exc:
        status = 2
        result = "%s: %s" % (type(exc).__name__, exc)
        error = True
    payload = tagged_bytes(result, error)
    out.write(struct.pack("<I", status) + struct.pack("<I", len(payload)) + payload)
    out.flush()
"##;

// Wire-protocol tags (distinct from the press_val tags above).
const WIRE_NULL: u8 = 0;
const WIRE_BOOL_TRUE: u8 = 1;
const WIRE_BOOL_FALSE: u8 = 2;
const WIRE_NUMBER: u8 = 3;
const WIRE_STR: u8 = 4;
const WIRE_FOREIGN: u8 = 5;
const WIRE_ERROR: u8 = 6;

// ---------------------------------------------------------------------------
// Runtime mirror of the C++ shim
// ---------------------------------------------------------------------------

struct Runtime {
    child: Option<Child>,
    to_child: Option<ChildStdin>,
    from_child: Option<ChildStdout>,
    attempted: bool,
    ready: bool,
}

// §3.4 D2 `threadsafe = "serialized"`: one child process over one pair of
// pipes — the protocol has no framing for concurrent requests, so every
// request/response round-trip (and the init/fini churn) holds this lock.
// `spawn` fan-out therefore serializes on the pipe, never interleaves.
static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    child: None,
    to_child: None,
    from_child: None,
    attempted: false,
    ready: false,
});

fn lock_runtime() -> std::sync::MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn fail(out: *mut press_val, message: &str, status: press_status) -> press_status {
    eprintln!("press python shim: {message}");
    if !out.is_null() {
        unsafe { *out = press_error_value(message) };
    }
    status
}

// ---- serialization -------------------------------------------------------

struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn u8(&mut self, v: u8) {
        self.bytes.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }
    fn raw(&mut self, src: &[u8]) {
        self.bytes.extend_from_slice(src);
    }
}

fn c_str_bytes(v: press_val) -> Vec<u8> {
    let s = press_string_ptr(v);
    if s.is_null() {
        return Vec::new();
    }
    unsafe { std::ffi::CStr::from_ptr(s) }.to_bytes().to_vec()
}

fn write_tagged(w: &mut Writer, v: press_val) {
    if press_is_number(v) {
        w.u8(WIRE_NUMBER);
        w.f64(press_as_number(v));
        return;
    }
    match press_tag(v) {
        TAG_NULL => w.u8(WIRE_NULL),
        TAG_BOOL_TRUE => w.u8(WIRE_BOOL_TRUE),
        TAG_BOOL_FALSE => w.u8(WIRE_BOOL_FALSE),
        TAG_STR => {
            let bytes = c_str_bytes(v);
            w.u8(WIRE_STR);
            w.u32(bytes.len() as u32);
            w.raw(&bytes);
        }
        TAG_FOREIGN => {
            w.u8(WIRE_FOREIGN);
            w.u64(press_payload(v));
        }
        TAG_ERROR => {
            let bytes = c_str_bytes(v);
            w.u8(WIRE_ERROR);
            w.u32(bytes.len() as u32);
            w.raw(&bytes);
        }
        _ => w.u8(WIRE_NULL),
    }
}

struct Reader<'a> {
    base: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.base.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|s| u32::from_le_bytes(s.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|s| u64::from_le_bytes(s.try_into().unwrap()))
    }
    fn f64(&mut self) -> Option<f64> {
        self.take(8).map(|s| f64::from_le_bytes(s.try_into().unwrap()))
    }
}

fn read_tagged(r: &mut Reader) -> press_val {
    let null = press_tagged(TAG_NULL, 0);
    let Some(tag) = r.u8() else { return null };
    match tag {
        WIRE_NULL => null,
        WIRE_BOOL_TRUE => press_tagged(TAG_BOOL_TRUE, 0),
        WIRE_BOOL_FALSE => press_tagged(TAG_BOOL_FALSE, 0),
        WIRE_NUMBER => r.f64().map(press_number).unwrap_or(null),
        WIRE_STR | WIRE_ERROR => {
            let Some(len) = r.u32() else { return null };
            let Some(bytes) = r.take(len as usize) else { return null };
            if tag == WIRE_ERROR {
                // `bytes` may carry interior NULs; press strings truncate
                // at the first NUL exactly as the C++ copy did.
                let text = String::from_utf8_lossy(bytes).into_owned();
                press_error_value(&text)
            } else {
                press_string_value(bytes)
            }
        }
        WIRE_FOREIGN => r.u64().map(|i| press_tagged(TAG_FOREIGN, i)).unwrap_or(null),
        _ => null,
    }
}

// ---- interpreter discovery and process lifecycle --------------------------

fn rho_home() -> String {
    if let Ok(configured) = std::env::var("PRESS_RHO_HOME") {
        if !configured.is_empty() {
            return configured;
        }
    }
    // Baked by `rho` into the cargo invocation environment at shim build
    // time (the C++ shim's `-D` define); an explicit runtime
    // `PRESS_RHO_HOME` above still wins.
    if let Some(baked) = option_env!("PRESS_RHO_HOME_DEFAULT") {
        if !baked.is_empty() {
            return baked.to_string();
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return format!("{home}/.rho");
        }
    }
    ".rho".to_string()
}

fn configure_python_path() {
    let home = rho_home();
    let mut paths = format!("{home}/python:{home}/python-binary:{home}/python-wheel");
    if let Ok(existing) = std::env::var("PYTHONPATH") {
        if !existing.is_empty() {
            paths.push(':');
            paths.push_str(&existing);
        }
    }
    std::env::set_var("PYTHONPATH", paths);
}

fn find_python() -> Option<String> {
    if let Ok(env) = std::env::var("PRESS_PYTHON") {
        if !env.is_empty() {
            return Some(env);
        }
    }
    let path = std::env::var_os("PATH")?;
    for candidate in ["python3", "python"] {
        for dir in std::env::split_paths(&path) {
            let full = dir.join(candidate);
            let executable = std::fs::metadata(&full)
                .map(|m| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        m.permissions().mode() & 0o111 != 0
                    }
                    #[cfg(not(unix))]
                    {
                        true
                    }
                })
                .unwrap_or(false);
            if executable {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
extern "C" {
    // PR_SET_PDEATHSIG = 1; SIGTERM = 15.
    #[link_name = "prctl"]
    fn libc_prctl(option: c_int, arg2: u64) -> c_int;
    #[link_name = "getppid"]
    fn libc_getppid() -> c_int;
}

fn ensure_runtime_locked(rt: &mut Runtime, out: *mut press_val) -> press_status {
    if rt.ready {
        return PRESS_STATUS_OK;
    }
    if rt.attempted {
        return fail(out, "Python runtime initialization failed earlier", PRESS_STATUS_ERR);
    }
    rt.attempted = true;

    configure_python_path();
    let Some(python) = find_python() else {
        return fail(out, "no python3 interpreter found (set PRESS_PYTHON)", PRESS_STATUS_ERR);
    };

    let mut cmd = Command::new(&python);
    cmd.args(["-u", "-c", BOOTSTRAP])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // stderr stays inherited: the bootstrap logs `py_print` there, and
    // stdout is the protocol channel.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // Do not leave an orphan interpreter behind if the press process
        // dies, matching the C++ shim's prctl(PR_SET_PDEATHSIG).
        unsafe {
            cmd.pre_exec(|| {
                libc_prctl(1, 15);
                if libc_getppid() == 1 {
                    std::process::exit(0);
                }
                Ok(())
            });
        }
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return fail(out, "cannot start the Python interpreter", PRESS_STATUS_ERR),
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
        let _ = child.kill();
        return fail(out, "cannot start the Python interpreter", PRESS_STATUS_ERR);
    };
    rt.to_child = Some(stdin);
    rt.from_child = Some(stdout);
    rt.child = Some(child);
    rt.ready = true;
    PRESS_STATUS_OK
}

fn read_exact(stdout: &mut ChildStdout, buf: &mut [u8]) -> bool {
    stdout.read_exact(buf).is_ok()
}

fn call_entry(name: &str, args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };

    let mut rt = lock_runtime();
    let status = ensure_runtime_locked(&mut rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }

    let mut w = Writer { bytes: Vec::new() };
    w.u32(name.len() as u32);
    w.raw(name.as_bytes());
    w.u32(argc);
    for i in 0..argc as usize {
        let v = if args.is_null() { press_tagged(TAG_NULL, 0) } else { unsafe { *args.add(i) } };
        write_tagged(&mut w, v);
    }

    {
        let Some(stdin) = rt.to_child.as_mut() else {
            return fail(out, "cannot send request to the Python interpreter", PRESS_STATUS_ERR);
        };
        if stdin.write_all(&w.bytes).is_err() || stdin.flush().is_err() {
            return fail(out, "cannot send request to the Python interpreter", PRESS_STATUS_ERR);
        }
    }

    let mut word = [0u8; 4];
    let Some(stdout) = rt.from_child.as_mut() else {
        return fail(out, "Python interpreter exited", PRESS_STATUS_ERR);
    };
    if !read_exact(stdout, &mut word) {
        return fail(out, "Python interpreter exited", PRESS_STATUS_ERR);
    }
    let resp_status = u32::from_le_bytes(word);
    if !read_exact(stdout, &mut word) {
        return fail(out, "truncated Python response", PRESS_STATUS_ERR);
    }
    let payload_len = u32::from_le_bytes(word) as usize;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 && !read_exact(stdout, &mut payload) {
        return fail(out, "truncated Python response", PRESS_STATUS_ERR);
    }

    let mut reader = Reader { base: &payload, pos: 0 };
    let result = read_tagged(&mut reader);
    if resp_status == PRESS_STATUS_THROW && press_tag(result) == TAG_ERROR {
        let message = press_string_ptr(result);
        if !message.is_null() {
            let text = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy();
            eprintln!("press python shim: {text}");
        }
    }
    unsafe { *out = result };
    resp_status
}
