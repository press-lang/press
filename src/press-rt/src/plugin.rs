//! Plugin processes: the callback table, process spawn/handshake, and the
//! call loop that services callbacks while waiting for a result.
//!
//! The host side uses plain std pipes (`std::process`): one persistent child
//! per plugin tag, frames written to its stdin, and a reader thread that
//! forwards each frame from its stdout over a channel with a timeout. This is
//! the same code on Unix and Windows.

use std::ffi::{c_char, CStr};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use crate::sys::{c_str, now_ms};
use crate::value::{error_value, press_val, tagged_error};
use crate::wire::{
    Buf, Cursor, MAX_FRAME, M_CALLBACK, M_CALLBACK_RESULT, M_HELLO, M_HELLO_REPLY, M_RESULT,
    M_SHUTDOWN, PROTOCOL_VERSION,
};
use crate::PressPluginDesc;

const MAX_PLUGINS: usize = 16;
const MAX_CALLBACKS: usize = 256;
const MAX_PENDING: usize = 16;
const SHUTDOWN_MS: f64 = 2000.0;
const HELLO_MS: u64 = 10_000;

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
// Frame IO over std pipes
// ---------------------------------------------------------------------------

fn frame_bytes(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn write_frame_to(stdin: &mut ChildStdin, payload: &[u8]) -> bool {
    let data = frame_bytes(payload);
    stdin.write_all(&data).is_ok() && stdin.flush().is_ok()
}

/// Reader thread: split the child's stdout into length-prefixed frames.
/// Ends (dropping the sender) when the child closes its stdout or sends a
/// malformed frame length.
fn spawn_reader(mut stdout: std::process::ChildStdout) -> Receiver<Vec<u8>> {
    let (tx, rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = channel();
    thread::spawn(move || loop {
        let mut header = [0u8; 4];
        if stdout.read_exact(&mut header).is_err() {
            break;
        }
        let n = u32::from_be_bytes(header) as usize;
        if n == 0 || n > MAX_FRAME {
            // Send an empty frame as a malformed marker.
            let _ = tx.send(Vec::new());
            break;
        }
        let mut payload = vec![0u8; n];
        if stdout.read_exact(&mut payload).is_err() {
            break;
        }
        if tx.send(payload).is_err() {
            break;
        }
    });
    rx
}

// ---------------------------------------------------------------------------
// Plugin processes
// ---------------------------------------------------------------------------

pub(crate) struct Plugin {
    pub desc: *const PressPluginDesc,
    stdin: Option<ChildStdin>,
    rx: Option<Receiver<Vec<u8>>>,
    child: Option<Child>,
    pub live: bool,
    pending_ids: [u64; MAX_PENDING],
    pending_values: [press_val; MAX_PENDING],
    pub n_pending: usize,
}

impl Plugin {
    fn new(desc: *const PressPluginDesc) -> Self {
        Plugin {
            desc,
            stdin: None,
            rx: None,
            child: None,
            live: false,
            pending_ids: [0; MAX_PENDING],
            pending_values: [0; MAX_PENDING],
            n_pending: 0,
        }
    }
    pub(crate) fn tag(&self) -> String {
        c_str(unsafe { (*self.desc).tag }).to_string_lossy().into_owned()
    }
    /// True while a plugin process is attached.
    pub(crate) fn running(&self) -> bool {
        self.child.is_some()
    }
    /// Send one frame to the plugin process.
    pub(crate) fn send(&mut self, payload: &[u8]) -> bool {
        match self.stdin.as_mut() {
            Some(stdin) => write_frame_to(stdin, payload),
            None => false,
        }
    }
    /// Ask the plugin to shut down and wait briefly, then kill it. The slot
    /// stays usable: the next call starts a fresh process.
    pub(crate) fn stop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = write_frame_to(&mut stdin, &[M_SHUTDOWN]);
            drop(stdin);
        }
        self.rx = None;
        if let Some(mut child) = self.child.take() {
            let deadline = now_ms() + SHUTDOWN_MS;
            let mut exited = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
                if now_ms() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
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
        if p.running() {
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
    let exe = c_str(unsafe { (*pp.desc).exe })
        .to_string_lossy()
        .into_owned();
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let mut command = Command::new(&exe);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Err(tagged_error(
                Some(&tag),
                &format!("cannot start {exe}: {e}"),
            ))
        }
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(tagged_error(Some(&tag), "cannot attach to plugin pipes"));
    };
    let rx = spawn_reader(stdout);
    pp.stdin = Some(stdin);
    pp.rx = Some(rx);
    pp.child = Some(child);
    pp.live = false;
    pp.n_pending = 0;

    let hello = [M_HELLO, (PROTOCOL_VERSION >> 8) as u8, PROTOCOL_VERSION as u8];
    if !pp.send(&hello) {
        pp.stop();
        return Err(tagged_error(Some(&tag), "could not greet the plugin process"));
    }
    let payload = match pp.rx.as_ref() {
        Some(rx) => match rx.recv_timeout(Duration::from_millis(HELLO_MS)) {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => {
                pp.stop();
                return Err(tagged_error(
                    Some(&tag),
                    &format!("did not answer HELLO within {} ms", HELLO_MS),
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                pp.stop();
                return Err(tagged_error(
                    Some(&tag),
                    "the plugin process closed the connection",
                ));
            }
        },
        None => {
            pp.stop();
            return Err(tagged_error(Some(&tag), "plugin pipes are not open"));
        }
    };
    if payload.is_empty() {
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
        let timeout_ms: u64 = if idle_ms == 0 {
            1000
        } else {
            let left = deadline - now_ms();
            if left <= 0.0 {
                unsafe { (*pp).stop() };
                return tagged_error(
                    Some(&tag),
                    &format!("did not answer within {idle_ms} ms; the process was stopped"),
                );
            }
            if left > 2000.0 {
                2000
            } else {
                left as u64
            }
        };
        let received = {
            let p = unsafe { &mut *pp };
            match p.rx.as_ref() {
                Some(rx) => rx.recv_timeout(Duration::from_millis(timeout_ms)),
                None => {
                    p.stop();
                    return tagged_error(Some(&tag), "the plugin connection failed");
                }
            }
        };
        let payload = match received {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => {
                if idle_ms == 0 {
                    continue; // no deadline: keep waiting for the event loop
                }
                unsafe { (*pp).stop() };
                return tagged_error(
                    Some(&tag),
                    &format!("stopped responding within {idle_ms} ms; the process was stopped"),
                );
            }
            Err(RecvTimeoutError::Disconnected) => {
                unsafe { (*pp).stop() };
                return tagged_error(
                    Some(&tag),
                    "the plugin process exited; the next call starts a new one",
                );
            }
        };
        if payload.is_empty() {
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
                    if failure.is_none() && !unsafe { (*pp).send(&reply.data) } {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::value::is_number;
    use crate::wire::{Buf, M_CALL};
    use crate::PressPluginFn;
    use std::ffi::CString;
    use std::process::Command as PCommand;

    #[test]
    fn fixture_roundtrip_over_pipes() {
        // The fixture needs python3 and the executable bit.
        let fixture = format!(
            "{}/../../tests/fixtures/plugin_fixture.py",
            env!("CARGO_MANIFEST_DIR")
        );
        if PCommand::new("python3").arg("--version").output().is_err() {
            return;
        }
        let ok = PCommand::new("chmod")
            .arg("+x")
            .arg(&fixture)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let tag = CString::new("calc").unwrap();
        let version = CString::new("0.0.0").unwrap();
        let exe = CString::new(fixture).unwrap();
        let fname = CString::new("plus").unwrap();
        let fns = [PressPluginFn {
            name: fname.as_ptr(),
            idle_ms: 5000,
        }];
        let desc = PressPluginDesc {
            tag: tag.as_ptr(),
            version: version.as_ptr(),
            exe: exe.as_ptr(),
            fns: fns.as_ptr(),
            n_fns: 1,
            _pad: 0,
        };
        let pp = lookup_or_open(&desc).expect("plugin slot");
        let started = start(pp);
        assert!(started.is_ok(), "start failed: {:?}", started.err());
        let mut frame = Buf::new();
        frame.put_u8(M_CALL);
        frame.put_u64(7);
        frame.put_string(b"plus");
        frame.put_u32(2);
        frame.put_value(2.0f64.to_bits());
        frame.put_value(3.0f64.to_bits());
        assert!(unsafe { (*pp).send(&frame.data) }, "send failed");
        let v = wait_for(pp, 7, 5000);
        unsafe { (*pp).stop() };
        assert!(is_number(v), "expected a number, got {v:#x}");
        assert_eq!(f64::from_bits(v), 5.0);
    }
}
