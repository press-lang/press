//! Node/JavaScript backend, in Rust (plan §18.4).
//!
//! One long-lived `node` child per process, spoken to over a tagged binary
//! protocol on a pair of pipes, speaking the ABI in `src/press_shim.h` /
//! `src/abi.rs`.
//!
//! Why a child and not an embedded V8/Node: the ABI only needs the six
//! dispatch functions, and the old shim's `node::`/`v8::` C++ API cannot be
//! declared by hand in Rust (no bindgen, no cc — plan §18.1). A persistent
//! child keeps the same "one runtime per family per process, never a
//! per-call spawn" rule (P1) while staying buildable on hosts that ship a
//! `node` binary without libnode development files.
//!
//! The bootstrap implemented inside the child provides
//! inc/add/concat/raise/eval/release; every guest exception is caught
//! there and returned as a `PRESS_STATUS_THROW` response, so a JavaScript
//! exception never becomes a host segfault. Only `press_shim_node()` is
//! exported.
//!
//! Behaviour is a faithful port of `src/backends/node` (the deleted C++ shim),
//! which this replaces (in-process V8 becomes a `node` child); `press/
//! tests/shim_test.rs` (javascript cases) is the differential gate.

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
// Bootstrap run by the child. It reads requests from stdin and writes
// responses to stdout, both as raw bytes; no other output is allowed on
// fd 1 (stderr stays free for guest logging, matching the C++ shim).
// ---------------------------------------------------------------------------

const BOOTSTRAP: &str = r#"
'use strict';
const fs = require('fs');

const objects = [];

function readExact(n) {
  const buf = Buffer.alloc(n);
  let off = 0;
  while (off < n) {
    const got = fs.readSync(0, buf, off, n - off, null);
    if (got <= 0) throw new Error('EOF');
    off += got;
  }
  return buf;
}

function readU32() {
  return readExact(4).readUInt32LE(0);
}

function readU64() {
  return Number(readExact(8).readBigUInt64LE(0));
}

function readTagged() {
  const tag = readExact(1)[0];
  if (tag === 0) return null;
  if (tag === 1) return true;
  if (tag === 2) return false;
  if (tag === 3) return readExact(8).readDoubleLE(0);
  if (tag === 4 || tag === 6) {
    const n = readU32();
    return readExact(n).toString('utf8');
  }
  if (tag === 5) {
    const index = readU64();
    if (index > 0 && index <= objects.length) return objects[index - 1];
    return null;
  }
  throw new Error('unknown argument tag ' + tag);
}

function u32buf(n) {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n, 0);
  return b;
}

function u64buf(n) {
  const b = Buffer.alloc(8);
  b.writeBigUInt64LE(BigInt(n), 0);
  return b;
}

function taggedBytes(value, error) {
  if (error) {
    const d = Buffer.from(String(value), 'utf8');
    return Buffer.concat([Buffer.from([6]), u32buf(d.length), d]);
  }
  if (value === null || value === undefined) return Buffer.from([0]);
  if (value === true) return Buffer.from([1]);
  if (value === false) return Buffer.from([2]);
  const t = typeof value;
  if (t === 'number') {
    const b = Buffer.alloc(9);
    b[0] = 3;
    b.writeDoubleLE(value, 1);
    return b;
  }
  if (t === 'string') {
    const d = Buffer.from(value, 'utf8');
    return Buffer.concat([Buffer.from([4]), u32buf(d.length), d]);
  }
  objects.push(value);
  return Buffer.concat([Buffer.from([5]), u64buf(objects.length)]);
}

function inc(x) { return x + 1; }
function add(a, b) { return a + b; }
function concat(a, b) { return String(a) + String(b); }
function raise() { throw new Error('press node shim: intentional'); }
function pressEval(src) { return (0, eval)(src); }
function release(value) {
  for (let i = 0; i < objects.length; i++) {
    if (objects[i] === value) { objects[i] = null; break; }
  }
  return null;
}

const FUNCTIONS = {
  'inc': inc,
  'add': add,
  'concat': concat,
  'raise': raise,
  'eval': pressEval,
  'release': release,
};

function readRequest() {
  let nameSize;
  try {
    nameSize = readU32();
  } catch (e) {
    return null; // EOF: stdin closed, normal exit path.
  }
  const name = readExact(nameSize).toString('utf8');
  const argc = readU32();
  const args = [];
  for (let i = 0; i < argc; i++) args.push(readTagged());
  return { name: name, args: args };
}

while (true) {
  let req;
  try {
    req = readRequest();
  } catch (e) {
    // Malformed request: report and keep the protocol alive.
    const payload = taggedBytes('protocol error: ' + e, true);
    fs.writeSync(1, Buffer.concat([u32buf(1), u32buf(payload.length), payload]));
    continue;
  }
  if (req === null) break;
  let status = 0;
  let error = false;
  let result;
  const fn = FUNCTIONS[req.name];
  if (typeof fn !== 'function') {
    // A missing function is a press-side error (PRESS_STATUS_ERR).
    status = 1;
    result = 'unknown JavaScript function: ' + req.name;
    error = true;
  } else {
    try {
      result = fn.apply(null, req.args);
    } catch (exc) {
      // A guest throw is PRESS_STATUS_THROW.
      status = 2;
      result = String(exc);
      error = true;
    }
  }
  const payload = taggedBytes(result, error);
  fs.writeSync(1, Buffer.concat([u32buf(status), u32buf(payload.length), payload]));
}
"#;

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
    eprintln!("press node shim: {message}");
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

fn configure_node_path() {
    let home = rho_home();
    let mut paths = format!(
        "{home}/javascript/node_modules:{home}/typescript/node_modules"
    );
    if let Ok(existing) = std::env::var("NODE_PATH") {
        if !existing.is_empty() {
            paths.push(':');
            paths.push_str(&existing);
        }
    }
    std::env::set_var("NODE_PATH", paths);
}

fn find_node() -> Option<String> {
    if let Ok(env) = std::env::var("PRESS_NODE") {
        if !env.is_empty() {
            return Some(env);
        }
    }
    let path = std::env::var_os("PATH")?;
    for candidate in ["node", "nodejs"] {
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
        return fail(out, "Node runtime initialization failed earlier", PRESS_STATUS_ERR);
    }
    rt.attempted = true;

    configure_node_path();
    let Some(node) = find_node() else {
        return fail(out, "no node interpreter found (set PRESS_NODE)", PRESS_STATUS_ERR);
    };

    let mut cmd = Command::new(&node);
    cmd.args(["-e", BOOTSTRAP])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // stderr stays inherited: guest logging (console.error) goes there,
    // and stdout is the protocol channel.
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
        Err(_) => return fail(out, "cannot start the Node interpreter", PRESS_STATUS_ERR),
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
        let _ = child.kill();
        return fail(out, "cannot start the Node interpreter", PRESS_STATUS_ERR);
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
            return fail(out, "cannot send request to the Node interpreter", PRESS_STATUS_ERR);
        };
        if stdin.write_all(&w.bytes).is_err() || stdin.flush().is_err() {
            return fail(out, "cannot send request to the Node interpreter", PRESS_STATUS_ERR);
        }
    }

    let mut word = [0u8; 4];
    let Some(stdout) = rt.from_child.as_mut() else {
        return fail(out, "Node interpreter exited", PRESS_STATUS_ERR);
    };
    if !read_exact(stdout, &mut word) {
        return fail(out, "Node interpreter exited", PRESS_STATUS_ERR);
    }
    let resp_status = u32::from_le_bytes(word);
    if !read_exact(stdout, &mut word) {
        return fail(out, "truncated Node response", PRESS_STATUS_ERR);
    }
    let payload_len = u32::from_le_bytes(word) as usize;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 && !read_exact(stdout, &mut payload) {
        return fail(out, "truncated Node response", PRESS_STATUS_ERR);
    }

    let mut reader = Reader { base: &payload, pos: 0 };
    let result = read_tagged(&mut reader);
    if resp_status == PRESS_STATUS_THROW && press_tag(result) == TAG_ERROR {
        let message = press_string_ptr(result);
        if !message.is_null() {
            let text = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy();
            eprintln!("press node shim: {text}");
        }
    }
    unsafe { *out = result };
    resp_status
}
