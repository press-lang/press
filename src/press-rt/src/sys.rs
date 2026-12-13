//! Hand-declared libc surface (no libc crate, no cc/bindgen — §18.1) plus the
//! small helpers built on it.

use std::ffi::{c_char, c_int, c_void, CStr};

pub(crate) const AF_UNIX: c_int = 1;
pub(crate) const SOCK_STREAM: c_int = 1;
pub(crate) const SOCK_CLOEXEC: c_int = 0o2000000;
pub(crate) const MSG_NOSIGNAL: c_int = 0x4000;
pub(crate) const MSG_WAITALL: c_int = 0x100;
pub(crate) const POLLIN: i16 = 0x001;
pub(crate) const SIGKILL: c_int = 9;
pub(crate) const CLOCK_MONOTONIC: c_int = 1;
pub(crate) const WNOHANG: c_int = 1;
pub(crate) const EINTR: c_int = 4;
pub(crate) const EAGAIN: c_int = 11;

#[repr(C)]
pub(crate) struct pollfd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

#[repr(C)]
pub(crate) struct timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

extern "C" {
    pub(crate) fn socketpair(domain: c_int, ty: c_int, protocol: c_int, sv: *mut c_int) -> c_int;
    pub(crate) fn fork() -> i32;
    pub(crate) fn _exit(status: c_int) -> !;
    pub(crate) fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    pub(crate) fn close(fd: c_int) -> c_int;
    pub(crate) fn execl(path: *const c_char, arg0: *const c_char, ...) -> c_int;
    pub(crate) fn send(fd: c_int, buf: *const c_void, len: usize, flags: c_int) -> isize;
    pub(crate) fn recv(fd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    pub(crate) fn poll(fds: *mut pollfd, nfds: u64, timeout: c_int) -> c_int;
    pub(crate) fn waitpid(pid: i32, status: *mut c_int, options: c_int) -> i32;
    pub(crate) fn kill(pid: i32, sig: c_int) -> c_int;
    pub(crate) fn usleep(usec: u32) -> c_int;
    pub(crate) fn clock_gettime(clk: c_int, ts: *mut timespec) -> c_int;
    pub(crate) fn atexit(f: unsafe extern "C" fn()) -> c_int;
    fn __errno_location() -> *mut c_int;
}

pub(crate) fn errno() -> c_int {
    unsafe { *__errno_location() }
}

pub(crate) fn c_str<'a>(p: *const c_char) -> &'a CStr {
    if p.is_null() {
        return CStr::from_bytes_with_nul(b"\0").unwrap();
    }
    unsafe { CStr::from_ptr(p) }
}

pub(crate) fn now_ms() -> f64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1e6
}
