//! Plugin processes: the callback table, process spawn/handshake, and the
//! call loop that services callbacks while waiting for a result.

use std::ffi::{c_char, c_int, CStr, CString};
use std::ptr;

use crate::sys::{
    c_str, close, errno, execl, fork, kill, now_ms, poll, pollfd, socketpair, usleep, waitpid,
    _exit, dup2, AF_UNIX, EINTR, POLLIN, SIGKILL, SOCK_CLOEXEC, SOCK_STREAM, WNOHANG,
};
#[cfg(target_os = "macos")]
use crate::sys::{fcntl, FD_CLOEXEC, F_SETFD};
use crate::value::{error_value, press_val, tagged_error};
use crate::wire::{
    read_frame, write_all, write_frame, Buf, Cursor, M_CALLBACK, M_CALLBACK_RESULT, M_HELLO,
    M_HELLO_REPLY, M_RESULT, M_SHUTDOWN, PROTOCOL_VERSION,
};
use crate::PressPluginDesc;

const MAX_PLUGINS: usize = 16;
const MAX_CALLBACKS: usize = 256;
const MAX_PENDING: usize = 16;
const SHUTDOWN_MS: f64 = 2000.0;
const HELLO_MS: c_int = 10_000;

// ---------------------------------------------------------------------------
// Host callbacks (zero-argument Press functions, by name)
// ---------------------------------------------------------------------------

struct Callback {
    name: *const c_char,
    f: unsafe extern "C" fn() -> press_val,
}

// SAFETY: name/fn are process-lifetime pointers handed over by generated
// code; the table is only mutated by serialized host calls.
unsafe impl Sync for Callback {}

static mut CALLBACKS: Vec<Callback> = Vec::new();

/// # Safety
/// Called by generated code (serialized); `name`/`f` must outlive the program.
#[no_mangle]
pub unsafe extern "C" fn press_plugin_register_callback(
    name: *const c_char,
    f: Option<unsafe extern "C" fn() -> press_val>,
) {
    if name.is_null() || f.is_none() {
        return;
    }
    let callbacks = unsafe { &mut *ptr::addr_of_mut!(CALLBACKS) };
    for cb in callbacks.iter() {
        if unsafe { CStr::from_ptr(cb.name) } == unsafe { CStr::from_ptr(name) } {
            return; // first definition wins, as for a duplicate def
        }
    }
    if callbacks.len() >= MAX_CALLBACKS {
        return;
    }
    callbacks.push(Callback { name, f: f.unwrap() });
}

pub(crate) fn run_callback(name: &str) -> press_val {
    let callbacks = unsafe { &*ptr::addr_of!(CALLBACKS) };
    for cb in callbacks {
        if c_str(cb.name).to_string_lossy() == name {
            return unsafe { (cb.f)() };
        }
    }
    error_value(&format!(
        "no callable Press function `{name}`: a plugin callback must be a zero-argument def"
    ))
}

// ---------------------------------------------------------------------------
// Plugin processes
// ---------------------------------------------------------------------------

pub(crate) struct Plugin {
    pub desc: *const PressPluginDesc,
    pub fd: c_int,
    pub pid: i32,
    pub live: bool,
    pending_ids: [u64; MAX_PENDING],
    pending_values: [press_val; MAX_PENDING],
    pub n_pending: usize,
}

impl Plugin {
    fn new(desc: *const PressPluginDesc) -> Self {
        Plugin {
            desc,
            fd: -1,
            pid: -1,
            live: false,
            pending_ids: [0; MAX_PENDING],
            pending_values: [0; MAX_PENDING],
            n_pending: 0,
        }
    }
    pub(crate) fn tag(&self) -> String {
        c_str(unsafe { (*self.desc).tag }).to_string_lossy().into_owned()
    }
    /// Close the connection, ask for shutdown, leave no zombie. The slot
    /// stays usable: the next call starts a fresh process.
    pub(crate) fn stop(&mut self) {
        if self.fd >= 0 {
            let _ = write_frame(self.fd, &[M_SHUTDOWN]);
            unsafe { close(self.fd) };
            self.fd = -1;
        }
        if self.pid > 0 {
            let deadline = now_ms() + SHUTDOWN_MS;
            let mut reaped = false;
            loop {
                let mut status = 0;
                let r = unsafe { waitpid(self.pid, &mut status, WNOHANG) };
                if r == self.pid || r < 0 {
                    reaped = true;
                    break;
                }
                if now_ms() >= deadline {
                    break;
                }
                unsafe { usleep(2000) };
            }
            if !reaped {
                unsafe { kill(self.pid, SIGKILL) };
                let mut status = 0;
                unsafe { waitpid(self.pid, &mut status, 0) };
            }
            self.pid = -1;
        }
        self.live = false;
        self.n_pending = 0;
    }
}

pub(crate) static mut PLUGINS: Vec<Plugin> = Vec::new();
pub(crate) static mut NEXT_CALL_ID: u64 = 1;

/// Stops every running plugin. Calling it again (e.g. explicitly at exit)
/// is harmless — stopped slots stay stopped.
pub(crate) unsafe extern "C" fn press_plugin_shutdown_all() {
    let plugins = unsafe { &mut *ptr::addr_of_mut!(PLUGINS) };
    for p in plugins.iter_mut() {
        if p.fd >= 0 || p.pid > 0 {
            p.stop();
        }
    }
}

pub(crate) fn lookup_or_open(desc: *const PressPluginDesc) -> Option<*mut Plugin> {
    let plugins = unsafe { &mut *ptr::addr_of_mut!(PLUGINS) };
    for p in plugins.iter_mut() {
        if ptr::eq(p.desc, desc) {
            return Some(p);
        }
    }
    if plugins.len() >= MAX_PLUGINS {
        return None;
    }
    plugins.push(Plugin::new(desc));
    plugins.last_mut().map(|p| p as *mut Plugin)
}

/// Idle deadline override, matching `PRESS_PLUGIN_TIMEOUT_MS`. A function
/// declared "none" (0) keeps no deadline whatever the environment says.
fn effective_idle(idle_ms: u64) -> u64 {
    if idle_ms == 0 {
        return 0;
    }
    if let Ok(v) = std::env::var("PRESS_PLUGIN_TIMEOUT_MS") {
        if let Ok(n) = v.parse::<u64>() {
            if n > 0 {
                return n;
            }
        }
    }
    idle_ms
}

/// Start the plugin process and complete HELLO. `Err(v)` = Press error value.
pub(crate) fn start(pp: *mut Plugin) -> Result<(), press_val> {
    // SAFETY: pp points into the serialized PLUGINS table; no other thread
    // touches it while we hold this call (§3.4).
    let pp = unsafe { &mut *pp };
    let tag = pp.tag();
    let mut sv = [0 as c_int; 2];
    if unsafe { socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } != 0 {
        return Err(tagged_error(Some(&tag), "socketpair failed"));
    }
    // macOS has no SOCK_CLOEXEC; set close-on-exec on both ends by hand so a
    // plugin's child does not inherit other plugins' sockets.
    #[cfg(target_os = "macos")]
    for fd in sv {
        unsafe {
            fcntl(fd, F_SETFD, FD_CLOEXEC);
        }
    }
    // Flush the host's stdio so the child does not inherit buffered output.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let pid = unsafe { fork() };
    if pid < 0 {
        unsafe {
            close(sv[0]);
            close(sv[1]);
        }
        return Err(tagged_error(Some(&tag), "fork failed"));
    }
    if pid == 0 {
        // Child: the socket becomes stdin and stdout (dup2 clears
        // close-on-exec, so it survives exec). stderr stays inherited.
        let fd = sv[1];
        unsafe {
            if dup2(fd, 0) < 0 {
                _exit(127);
            }
            if dup2(fd, 1) < 0 {
                _exit(127);
            }
            if fd > 1 {
                close(fd);
            }
            close(sv[0]);
            let exe = (*pp.desc).exe;
            let argv0 = (*pp.desc).tag;
            execl(exe, argv0, ptr::null::<c_char>());
            // execl returned: report on inherited stderr and exit.
            let msg = CString::new(format!(
                "plugin {}: cannot start {}: {}\n",
                c_str(argv0).to_string_lossy(),
                c_str(exe).to_string_lossy(),
                std::io::Error::last_os_error()
            ))
            .unwrap_or_else(|_| CString::new("plugin: cannot start\n").unwrap());
            let _ = write_all(2, msg.as_bytes_with_nul());
            _exit(127);
        }
    }
    unsafe { close(sv[1]) };
    pp.fd = sv[0];
    pp.pid = pid;
    pp.live = false;
    pp.n_pending = 0;

    let hello = [M_HELLO, (PROTOCOL_VERSION >> 8) as u8, PROTOCOL_VERSION as u8];
    if !write_frame(pp.fd, &hello) {
        pp.stop();
        return Err(tagged_error(Some(&tag), "could not greet the plugin process"));
    }
    let mut pfd = pollfd { fd: pp.fd, events: POLLIN, revents: 0 };
    let ready = unsafe { poll(&mut pfd, 1, HELLO_MS) };
    if ready == 0 {
        pp.stop();
        return Err(tagged_error(
            Some(&tag),
            &format!("did not answer HELLO within {} ms", HELLO_MS),
        ));
    }
    let (frame, payload) = read_frame(pp.fd);
    if frame == 0 {
        pp.stop();
        return Err(tagged_error(Some(&tag), "the plugin process closed the connection"));
    }
    if frame < 0 {
        pp.stop();
        return Err(tagged_error(Some(&tag), "sent a frame the protocol cannot parse"));
    }
    let mut cur = Cursor::new(&payload);
    let desc = unsafe { &*pp.desc };
    let kind = cur.get_u8();
    let result: Result<(), press_val> = (|| {
        if kind != Some(M_HELLO_REPLY) {
            return Err(tagged_error(Some(&tag), "unexpected first message from the plugin"));
        }
        let protocol = cur.get_u16().ok_or_else(|| {
            tagged_error(Some(&tag), cur.err.unwrap_or("malformed HELLO_REPLY"))
        })?;
        let ptag = cur.get_text(128).ok_or_else(|| {
            tagged_error(Some(&tag), cur.err.unwrap_or("malformed HELLO_REPLY"))
        })?;
        let version = cur.get_text(128).ok_or_else(|| {
            tagged_error(Some(&tag), cur.err.unwrap_or("malformed HELLO_REPLY"))
        })?;
        if protocol != PROTOCOL_VERSION {
            return Err(tagged_error(
                Some(&tag),
                &format!("speaks protocol {protocol}, this host speaks {PROTOCOL_VERSION}"),
            ));
        }
        if !ptag.eq_ignore_ascii_case(&c_str(desc.tag).to_string_lossy()) {
            return Err(tagged_error(Some(&tag), &format!("reported the tag `{ptag}`")));
        }
        if !desc.version.is_null()
            && version != c_str(desc.version).to_string_lossy().as_ref()
        {
            return Err(tagged_error(
                Some(&tag),
                &format!(
                    "reported version `{version}`, the project pinned `{}`",
                    c_str(desc.version).to_string_lossy()
                ),
            ));
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            pp.live = true;
            Ok(())
        }
        Err(v) => {
            pp.stop();
            Err(if v != 0 { v } else { tagged_error(Some(&tag), "rejected the plugin handshake") })
        }
    }
}

/// Wait for the result of `want`, servicing callbacks that arrive first.
/// Results for other calls are cached so a nested call cannot steal the
/// outer call's answer.
pub(crate) fn wait_for(pp: *mut Plugin, want: u64, idle_ms_in: u64) -> press_val {
    let idle_ms = effective_idle(idle_ms_in);
    let tag = unsafe { (*pp).tag() };
    let mut deadline = if idle_ms != 0 { now_ms() + idle_ms as f64 } else { 0.0 };
    loop {
        // Cached result for this call?
        {
            let p = unsafe { &mut *pp };
            for i in 0..p.n_pending {
                if p.pending_ids[i] == want {
                    let v = p.pending_values[i];
                    let last = p.n_pending - 1;
                    p.pending_ids[i] = p.pending_ids[last];
                    p.pending_values[i] = p.pending_values[last];
                    p.n_pending -= 1;
                    return v;
                }
            }
        }
        let fd = unsafe { (*pp).fd };
        let mut timeout: c_int = 1000;
        if idle_ms != 0 {
            let left = deadline - now_ms();
            if left <= 0.0 {
                unsafe { (*pp).stop() };
                return tagged_error(
                    Some(&tag),
                    &format!("did not answer within {idle_ms} ms; the process was stopped"),
                );
            }
            timeout = if left > 2000.0 { 2000 } else { left as c_int };
        }
        let mut pfd = pollfd { fd, events: POLLIN, revents: 0 };
        let ready = unsafe { poll(&mut pfd, 1, timeout) };
        if ready < 0 {
            if errno() == EINTR {
                continue;
            }
            unsafe { (*pp).stop() };
            return tagged_error(Some(&tag), "the plugin connection failed");
        }
        if ready == 0 {
            if idle_ms == 0 {
                continue; // no deadline: keep waiting for the event loop
            }
            unsafe { (*pp).stop() };
            return tagged_error(
                Some(&tag),
                &format!("stopped responding within {idle_ms} ms; the process was stopped"),
            );
        }
        let (frame, payload) = read_frame(fd);
        if frame == 0 {
            unsafe { (*pp).stop() };
            return tagged_error(
                Some(&tag),
                "the plugin process exited; the next call starts a new one",
            );
        }
        if frame < 0 {
            unsafe { (*pp).stop() };
            return tagged_error(
                Some(&tag),
                "sent a frame the protocol cannot parse; the process was stopped and the next call starts a new one",
            );
        }
        if idle_ms != 0 {
            deadline = now_ms() + idle_ms as f64; // any frame resets the deadline
        }

        let mut cur = Cursor::new(&payload);
        let mut failure: Option<&'static str> = None;
        let mut have_result = false;
        let mut result_id = 0u64;
        let mut result_value: press_val = 0;
        match cur.get_u8() {
            None => failure = Some("malformed frame from plugin"),
            Some(M_RESULT) => match (cur.get_u64(), cur.get_value()) {
                (Some(id), Some(v)) => {
                    result_id = id;
                    result_value = v;
                    have_result = true;
                }
                _ => failure = Some(cur.err.unwrap_or("malformed result frame")),
            },
            Some(M_CALLBACK) => match (cur.get_u64(), cur.get_text(256)) {
                (Some(id), Some(name)) => {
                    // The callback may return something that cannot cross
                    // the protocol (an array, say). Report that to the
                    // plugin as an error value instead of tearing down the
                    // session.
                    let cb = run_callback(&name);
                    let mut reply = Buf::new();
                    reply.put_u8(M_CALLBACK_RESULT);
                    reply.put_u64(id);
                    if !reply.put_value(cb) {
                        let why = reply.err.unwrap_or("unsupported");
                        let msg = error_value(&format!(
                            "plugin {tag}: Press callback `{name}` returned a value that cannot cross the protocol ({why})"
                        ));
                        reply = Buf::new();
                        reply.put_u8(M_CALLBACK_RESULT);
                        reply.put_u64(id);
                        reply.put_value(msg);
                        if reply.err.is_some() {
                            failure = Some("callback result could not be encoded");
                        }
                    }
                    if failure.is_none() && !write_frame(fd, &reply.data) {
                        failure = Some("could not answer the plugin callback");
                    }
                }
                _ => failure = Some(cur.err.unwrap_or("malformed callback frame")),
            },
            Some(M_HELLO_REPLY) => {
                // Nothing expects a second HELLO_REPLY; ignore it rather
                // than treating a chatty plugin as fatal.
            }
            Some(_) => failure = Some("unexpected message type from plugin"),
        }
        if let Some(f) = failure {
            unsafe { (*pp).stop() };
            return tagged_error(Some(&tag), f);
        }
        if have_result {
            if result_id == want {
                return result_value;
            }
            let p = unsafe { &mut *pp };
            if p.n_pending < MAX_PENDING {
                p.pending_ids[p.n_pending] = result_id;
                p.pending_values[p.n_pending] = result_value;
                p.n_pending += 1;
            }
            // Overflow is dropped: the plugin's own deadline will surface it.
        }
    }
}
