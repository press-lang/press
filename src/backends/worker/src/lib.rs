//! Persistent-worker backend, in Rust (plan §18.4).
//!
//! Faithful port of `src/backends/worker` (the deleted C++ shim), which this
//! replaces. The shim forks a long-lived worker child and speaks a tagged
//! binary protocol through two shared-memory mailboxes (a depth-1 SPSC slot
//! per direction — see the C++ header comment for why a ring buys nothing
//! under the synchronous ABI).
//!
//! `press/tests/shim_test.rs` (worker cases) is the differential gate. Only
//! `press_shim_worker()` is exported: this crate is a `staticlib` whose
//! other symbols are hidden at link time by `rho`'s shim-object
//! localisation.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_int, c_void, CStr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

mod abi;
mod shim;

pub use abi::*;
pub use shim::*;

// ---------------------------------------------------------------------------
// libc, declared by hand (plan §18.1: no bindgen, no cc). Only what the C++
// shim used: mmap/munmap/fork/waitpid/kill/prctl/getppid/_exit/sched_yield
// and the raw futex syscall.
// ---------------------------------------------------------------------------

type pid_t = i32;

extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn fork() -> pid_t;
    fn waitpid(pid: pid_t, status: *mut c_int, options: c_int) -> pid_t;
    fn kill(pid: pid_t, sig: i32) -> c_int;
    fn prctl(option: c_int, arg2: u64) -> c_int;
    fn getppid() -> pid_t;
    fn _exit(status: c_int) -> !;
    fn sched_yield() -> c_int;
    fn syscall(num: i64, ...) -> i64;
}

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 0x01;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

const SIGTERM: i32 = 15;
const PR_SET_PDEATHSIG: c_int = 1;
const WNOHANG: c_int = 1;

#[cfg(target_arch = "x86_64")]
const SYS_FUTEX: i64 = 202;
#[cfg(target_arch = "aarch64")]
const SYS_FUTEX: i64 = 98;

const FUTEX_WAIT: i32 = 0;
const FUTEX_WAKE: i32 = 1;

// ---------------------------------------------------------------------------
// Shared-memory transport (layout identical to the C++ shim; both sides are
// this same code across fork, so only internal consistency is required).
// ---------------------------------------------------------------------------

/// Bytes per direction. Tests use short strings; 1 MiB leaves headroom for
/// large values while keeping the fallback cheap. Only touched pages fault
/// in.
const SLOT_BYTES: usize = 1 << 20;

#[repr(C)]
struct Shared {
    req_seq: AtomicU32, // parent -> worker; bumped after a request is published
    _pad0: [u8; 60],
    resp_seq: AtomicU32, // worker -> parent; bumped after a response is published
    _pad1: [u8; 60],
    req_len: u32, // valid once req_seq changes; written before the bump
    resp_len: u32, // valid once resp_seq changes; written before the bump
    _pad2: [u8; 56],
    req: [u8; SLOT_BYTES],
    resp: [u8; SLOT_BYTES],
}

// Wire tags inside a slot (distinct from the press_val tags).
const WIRE_NULL: u8 = 0;
const WIRE_BOOL_TRUE: u8 = 1;
const WIRE_BOOL_FALSE: u8 = 2;
const WIRE_NUMBER: u8 = 3;
const WIRE_STR: u8 = 4;
const WIRE_FOREIGN: u8 = 5;
const WIRE_ERROR: u8 = 6;

// ---------------------------------------------------------------------------
// Serialization cursors over a mailbox slot
// ---------------------------------------------------------------------------

struct Writer<'a> {
    base: &'a mut [u8],
    pos: usize,
    ok: bool,
}

impl<'a> Writer<'a> {
    fn new(slot: &'a mut [u8]) -> Self {
        Writer { base: slot, pos: 0, ok: true }
    }
    fn bytes(&mut self, src: &[u8]) {
        if !self.ok || self.pos + src.len() > self.base.len() {
            self.ok = false;
            return;
        }
        self.base[self.pos..self.pos + src.len()].copy_from_slice(src);
        self.pos += src.len();
    }
    fn u8(&mut self, v: u8) {
        self.bytes(&[v]);
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.bytes(&v.to_le_bytes());
    }
}

struct Reader<'a> {
    base: &'a [u8],
    len: usize,
    pos: usize,
    ok: bool,
}

impl<'a> Reader<'a> {
    fn new(slot: &'a [u8], len: usize) -> Self {
        Reader { base: slot, len, pos: 0, ok: true }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if !self.ok || self.pos + n > self.len {
            self.ok = false;
            return None;
        }
        let s = &self.base[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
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

fn c_str_bytes(v: press_val) -> Vec<u8> {
    let s = press_string_ptr(v);
    if s.is_null() {
        return Vec::new();
    }
    unsafe { CStr::from_ptr(s) }.to_bytes().to_vec()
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
            w.bytes(&bytes);
        }
        TAG_FOREIGN => {
            w.u8(WIRE_FOREIGN);
            w.u64(press_payload(v));
        }
        TAG_ERROR => {
            // Errors only travel worker -> parent, but accept them here too so
            // the codec stays symmetric.
            let bytes = c_str_bytes(v);
            w.u8(WIRE_ERROR);
            w.u32(bytes.len() as u32);
            w.bytes(&bytes);
        }
        _ => w.u8(WIRE_NULL),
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
                press_error_value(&String::from_utf8_lossy(bytes))
            } else {
                press_string_value(bytes)
            }
        }
        WIRE_FOREIGN => r.u64().map(|i| press_tagged(TAG_FOREIGN, i)).unwrap_or(null),
        _ => null,
    }
}

// ---------------------------------------------------------------------------
// Sequence waits: spin briefly, then futex sleep
// ---------------------------------------------------------------------------

#[inline]
fn spin_pause() {
    std::hint::spin_loop();
}

// The region is MAP_SHARED and the peer is a different process, so these
// must be process-shared futexes: FUTEX_*_PRIVATE would hash the address
// against the caller's own mm and no wake would ever cross the fork.
#[cfg(target_os = "linux")]
fn futex_wait(seq: &AtomicU32, last: u32) {
    unsafe {
        syscall(
            SYS_FUTEX,
            seq as *const AtomicU32 as *const u32,
            FUTEX_WAIT,
            last as i32,
            std::ptr::null::<c_void>(),
            std::ptr::null::<c_void>(),
            0i32,
        );
    }
}

#[cfg(target_os = "linux")]
fn futex_wake(seq: &AtomicU32) {
    unsafe {
        syscall(
            SYS_FUTEX,
            seq as *const AtomicU32 as *const u32,
            FUTEX_WAKE,
            1,
            0,
            0,
            0,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn futex_wait(_: &AtomicU32, _: u32) {
    unsafe {
        sched_yield();
    }
}

#[cfg(not(target_os = "linux"))]
fn futex_wake(_: &AtomicU32) {}

/// Returns true when `seq` changed. When `peer` is non-zero (parent waiting
/// on the worker), returns false if the peer process died, so a dead worker
/// is an error instead of an infinite hang.
fn wait_seq(
    shared: *mut Shared,
    seq: impl for<'a> Fn(&'a Shared) -> &'a AtomicU32,
    last: u32,
    mut peer: Option<&mut pid_t>,
) -> bool {
    unsafe {
        let word = seq(&*shared);
        for _ in 0..8192 {
            if word.load(Ordering::Acquire) != last {
                return true;
            }
            spin_pause();
        }
        loop {
            if word.load(Ordering::Acquire) != last {
                return true;
            }
            if let Some(p) = peer.as_deref_mut() {
                if *p != 0 {
                    let mut status: c_int = 0;
                    let done = waitpid(*p, &mut status, WNOHANG);
                    if done == *p {
                        return false;
                    }
                }
            }
            futex_wait(word, last);
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime mirror of the C++ shim
// ---------------------------------------------------------------------------

struct Runtime {
    shared: *mut Shared,
    worker_pid: pid_t,
    attempted: bool,
    ready: bool,
    last_resp: u32,
}

// SAFETY: `shared` points into a MAP_SHARED region created by this process;
// it is written before fork and then only touched through the atomic seq
// words and the single-slot protocol below. `Runtime` itself lives behind
// the process-wide `Mutex` below.
unsafe impl Send for Runtime {}

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    shared: std::ptr::null_mut(),
    worker_pid: 0,
    attempted: false,
    ready: false,
    last_resp: 0,
});

fn lock_runtime() -> MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn fail(out: *mut press_val, message: &str, status: press_status) -> press_status {
    eprintln!("press worker shim: {message}");
    if !out.is_null() {
        unsafe { *out = press_error_value(message) };
    }
    status
}

// ---- worker child ---------------------------------------------------------

/// Runs in the forked child. Must not touch `RUNTIME` (its mutex was held
/// by the forking thread) — everything it needs arrives through `shared`.
fn worker_loop(shared: *mut Shared) {
    let mut last_req = 0u32;
    unsafe {
        loop {
            if !wait_seq(shared, |s| &s.req_seq, last_req, None) {
                _exit(0);
            }
            last_req = (*shared).req_seq.load(Ordering::Acquire);

            let req_len = (*shared).req_len as usize;

            let req_slot: &[u8] = std::slice::from_raw_parts((*shared).req.as_ptr(), req_len.min(SLOT_BYTES));
            let mut r = Reader::new(req_slot, req_len.min(SLOT_BYTES));
            let Some(name_len) = r.u32() else { _exit(0) };
            let Some(name_bytes) = r.take(name_len as usize) else { _exit(0) };
            let name = String::from_utf8_lossy(name_bytes).into_owned();
            let Some(argc) = r.u32() else { _exit(0) };

            let mut args = Vec::with_capacity(argc as usize);
            for _ in 0..argc {
                args.push(read_tagged(&mut r));
            }

            let mut status = PRESS_STATUS_OK;
            let mut result = press_tagged(TAG_NULL, 0);

            match name.as_str() {
                "inc" => {
                    if argc != 1 {
                        status = PRESS_STATUS_ERR;
                    } else {
                        let x = press_as_number(args[0]);
                        result = press_number(x + 1.0);
                    }
                }
                "add" => {
                    if argc != 2 {
                        status = PRESS_STATUS_ERR;
                    } else {
                        result = press_number(press_as_number(args[0]) + press_as_number(args[1]));
                    }
                }
                "concat" => {
                    if argc != 2 {
                        status = PRESS_STATUS_ERR;
                    } else {
                        // snprintf("%s%s") into a 512-byte buffer: the guest
                        // sees at most the first 511 bytes of the join.
                        let mut joined = c_str_bytes(args[0]);
                        joined.extend_from_slice(&c_str_bytes(args[1]));
                        joined.truncate(511);
                        result = press_string_value(&joined);
                    }
                }
                "raise" => {
                    status = PRESS_STATUS_THROW;
                    result = press_error_value("press worker shim: intentional");
                    eprintln!("press worker shim: intentional");
                }
                "eval" => {
                    result = press_tagged(TAG_NULL, 0);
                }
                _ => {
                    status = PRESS_STATUS_ERR;
                }
            }

            let resp_slot: &mut [u8] = std::slice::from_raw_parts_mut((*shared).resp.as_mut_ptr(), SLOT_BYTES);
            let mut w = Writer::new(resp_slot);
            w.u32(status);
            write_tagged(&mut w, result);
            if !w.ok {
                continue; // response slot too small; parent sees no bump
            }
            (*shared).resp_len = w.pos as u32;
            let next = (*shared).resp_seq.load(Ordering::Relaxed).wrapping_add(1);
            (*shared).resp_seq.store(next, Ordering::Release);
            futex_wake(&(*shared).resp_seq);
        }
    }
}

// ---- parent shim side ------------------------------------------------------

fn ensure_runtime_locked(rt: &mut Runtime, out: *mut press_val) -> press_status {
    if rt.ready {
        return PRESS_STATUS_OK;
    }
    if rt.attempted {
        return fail(out, "Worker runtime initialization failed earlier", PRESS_STATUS_ERR);
    }
    rt.attempted = true;

    let size = std::mem::size_of::<Shared>();
    let region = unsafe {
        mmap(
            std::ptr::null_mut(),
            size,
            PROT_READ | PROT_WRITE,
            MAP_SHARED | MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if region == MAP_FAILED {
        return fail(out, "mmap() for worker channel failed", PRESS_STATUS_ERR);
    }
    let shared = region as *mut Shared;
    unsafe {
        (*shared).req_seq.store(0, Ordering::Relaxed);
        (*shared).resp_seq.store(0, Ordering::Relaxed);
        (*shared).req_len = 0;
        (*shared).resp_len = 0;
    }

    let pid = unsafe { fork() };
    if pid < 0 {
        unsafe {
            munmap(region, size);
        }
        return fail(out, "fork() failed", PRESS_STATUS_ERR);
    }

    if pid == 0 {
        // Child: never returns. Do not touch RUNTIME or any parent-side lock.
        #[cfg(target_os = "linux")]
        unsafe {
            // If the parent exits without fini (e.g. crashes), do not orphan
            // a spinning worker: take a death signal, and re-check the parent
            // after setting it in case the parent died between fork and prctl.
            prctl(PR_SET_PDEATHSIG, SIGTERM as u64);
            if getppid() == 1 {
                _exit(0);
            }
        }
        worker_loop(shared);
        unsafe { _exit(0) };
    }

    rt.shared = shared;
    rt.worker_pid = pid;
    rt.last_resp = 0;
    rt.ready = true;
    PRESS_STATUS_OK
}

fn call_worker(name: &str, args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    let status = ensure_runtime_locked(&mut rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }
    let shared = rt.shared;

    unsafe {
        let req_slot: &mut [u8] = std::slice::from_raw_parts_mut((*shared).req.as_mut_ptr(), SLOT_BYTES);
        let mut w = Writer::new(req_slot);
        w.u32(name.len() as u32);
        w.bytes(name.as_bytes());
        w.u32(argc);
        for i in 0..argc as usize {
            let v = if args.is_null() { press_tagged(TAG_NULL, 0) } else { *args.add(i) };
            write_tagged(&mut w, v);
        }
        if !w.ok {
            return fail(out, "worker request exceeds channel capacity", PRESS_STATUS_ERR);
        }
        (*shared).req_len = w.pos as u32;
        let next_req = (*shared).req_seq.load(Ordering::Relaxed).wrapping_add(1);
        (*shared).req_seq.store(next_req, Ordering::Release);
        futex_wake(&(*shared).req_seq);

        let mut peer = rt.worker_pid;
        if !wait_seq(shared, |s| &s.resp_seq, rt.last_resp, Some(&mut peer)) {
            return fail(out, "worker process exited", PRESS_STATUS_ERR);
        }
        rt.last_resp = (*shared).resp_seq.load(Ordering::Acquire);

        let resp_len = (*shared).resp_len as usize;
        let resp_slot: &[u8] = std::slice::from_raw_parts((*shared).resp.as_ptr(), resp_len.min(SLOT_BYTES));
        let mut r = Reader::new(resp_slot, resp_len.min(SLOT_BYTES));
        let Some(resp_status) = r.u32() else {
            return fail(out, "worker response truncated", PRESS_STATUS_ERR);
        };
        let result = read_tagged(&mut r);
        if resp_status == PRESS_STATUS_THROW && press_tag(result) == TAG_ERROR {
            let message = press_string_ptr(result);
            if !message.is_null() {
                let text = CStr::from_ptr(message).to_string_lossy();
                eprintln!("press worker shim: {text}");
            }
        }
        *out = result;
        resp_status
    }
}
