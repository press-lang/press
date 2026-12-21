//! Hand-declared libc surface (no libc crate, no cc/bindgen — §18.1) plus the
//! small helpers built on it. Portable across Linux and macOS; non-Unix hosts
//! compile the ARC runtime and get error values from plugin/bridge calls.

use std::ffi::{c_char, c_int, c_long, c_void, CStr};

pub(crate) const AF_UNIX: c_int = 1;
pub(crate) const SOCK_STREAM: c_int = 1;
#[cfg(not(target_os = "macos"))]
pub(crate) const SOCK_CLOEXEC: c_int = 0o2000000;
/// macOS has no `SOCK_CLOEXEC`; close-on-exec is set with `fcntl` instead.
#[cfg(target_os = "macos")]
pub(crate) const SOCK_CLOEXEC: c_int = 0;
#[cfg(not(target_os = "macos"))]
pub(crate) const MSG_NOSIGNAL: c_int = 0x4000;
/// macOS has no `MSG_NOSIGNAL`; the runtime ignores SIGPIPE instead.
#[cfg(target_os = "macos")]
pub(crate) const MSG_NOSIGNAL: c_int = 0;
pub(crate) const MSG_WAITALL: c_int = 0x100;
pub(crate) const POLLIN: i16 = 0x001;
pub(crate) const SIGKILL: c_int = 9;
pub(crate) const SIGPIPE: c_int = 13;
pub(crate) const SIG_IGN: usize = 1;
pub(crate) const WNOHANG: c_int = 1;
pub(crate) const EINTR: c_int = 4;
pub(crate) const EAGAIN: c_int = 11;
pub(crate) const F_SETFD: c_int = 2;
pub(crate) const FD_CLOEXEC: c_int = 1;

/// `nfds_t` is `unsigned long` on Linux and `unsigned int` on macOS.
#[cfg(not(target_os = "macos"))]
pub(crate) type Nfds = usize;
#[cfg(target_os = "macos")]
pub(crate) type Nfds = u32;

#[repr(C)]
pub(crate) struct pollfd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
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
    pub(crate) fn poll(fds: *mut pollfd, nfds: Nfds, timeout: c_int) -> c_int;
    pub(crate) fn waitpid(pid: i32, status: *mut c_int, options: c_int) -> i32;
    pub(crate) fn kill(pid: i32, sig: c_int) -> c_int;
    pub(crate) fn usleep(usec: u32) -> c_int;
    pub(crate) fn atexit(f: unsafe extern "C" fn()) -> c_int;
    pub(crate) fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    pub(crate) fn signal(sig: c_int, handler: usize) -> usize;
}

/// `errno` through the standard library, which resolves to `errno` on Linux
/// and to the thread-local error on macOS without a libc-specific symbol.
pub(crate) fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// A process-wide `SIGPIPE` ignore, needed on macOS where `send` has no
/// `MSG_NOSIGNAL` flag and a closed plugin would otherwise kill the host.
pub(crate) fn ignore_sigpipe() {
    #[cfg(unix)]
    unsafe {
        signal(SIGPIPE, SIG_IGN);
    }
}

pub(crate) fn c_str<'a>(p: *const c_char) -> &'a CStr {
    if p.is_null() {
        return CStr::from_bytes_with_nul(b"\0").unwrap();
    }
    unsafe { CStr::from_ptr(p) }
}

/// Milliseconds from a process-local monotonic epoch. Only differences are
/// used, so the epoch does not matter.
pub(crate) fn now_ms() -> f64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_ms_is_monotonic() {
        let a = now_ms();
        let b = now_ms();
        assert!(b >= a);
    }

    #[test]
    fn errno_reads_last_os_error() {
        // Not asserting a value; just that the call is safe and returns an int.
        let _ = errno();
    }
}
