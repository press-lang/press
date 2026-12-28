//! Client for the `press-window` pixel window host process.
//!
//! `press-window` is spawned lazily with its stdin/stdout connected to private
//! pipes. Frames are length-prefixed (`u32` big-endian length + payload). If
//! the host cannot be started (no display, missing binary) every call falls
//! back to headless mode and returns a defined error code without blocking.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Duration;

/// Defined "no window" code returned in headless mode.
pub(crate) const NO_WINDOW: i32 = -2;
const INVALID: i32 = -1;
const MAX_FRAME: usize = 64 * 1024 * 1024;
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

// Commands to the host.
const C_CREATE: u8 = 1;
const C_PRESENT: u8 = 2;
const C_POLL: u8 = 3;
const C_BEGIN_DRAG: u8 = 4;
const C_CLOSE: u8 = 5;
const C_SET_TITLE: u8 = 6;
const C_SET_CURSOR: u8 = 7;
const C_BEGIN_RESIZE: u8 = 8;
const C_SET_CLICK_THROUGH: u8 = 9;
const C_SET_HIT_RECTS: u8 = 10;
const C_SET_IME_ALLOWED: u8 = 11;
const C_SET_IME_AREA: u8 = 12;
const C_GET_TEXT: u8 = 13;
const C_DESTROY: u8 = 14;

const R_OK: u8 = 0x80;
const R_WINDOW: u8 = 0x81;
const R_POLL: u8 = 0x82;
const R_TEXT: u8 = 0x83;

struct Client {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Vec<u8>>,
}

impl Client {
    fn send(&mut self, payload: &[u8]) -> bool {
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        self.stdin.write_all(&frame).is_ok() && self.stdin.flush().is_ok()
    }

    fn recv(&self) -> Result<Vec<u8>, ()> {
        match self.rx.recv_timeout(REPLY_TIMEOUT) {
            Ok(frame) => Ok(frame),
            Err(_) => Err(()),
        }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn client_slot() -> &'static Mutex<Option<Client>> {
    static SLOT: OnceLock<Mutex<Option<Client>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn lock() -> MutexGuard<'static, Option<Client>> {
    client_slot().lock().unwrap_or_else(|e| e.into_inner())
}

/// Footer marker `rho build` appends after the embedded `press-window` host:
/// the host bytes, then `PRESSWIN`, then the host size as `u64` LE.
const EMBED_MAGIC: &[u8; 8] = b"PRESSWIN";

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Extract an embedded `press-window` host from this executable to a cache
/// file in the temp directory and return its path.
///
/// The host footer is normally at the end of the file, but a plugin-build
/// executable appends its manifest after it. Search backwards for the magic
/// so the host is found in either layout.
fn embedded_host() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = std::fs::read(&exe).ok()?;
    let pos = contents
        .windows(EMBED_MAGIC.len())
        .rposition(|w| w == EMBED_MAGIC)?;
    if pos + 16 > contents.len() {
        return None;
    }
    let size = u64::from_le_bytes(contents[pos + 8..pos + 16].try_into().ok()?);
    if size == 0 || size > pos as u64 {
        return None;
    }
    let start = pos - size as usize;
    let bytes = &contents[start..pos];
    let hash = fnv1a64(bytes);
    let dir = std::env::temp_dir();
    let path = dir.join(format!("press-window-{hash:016x}"));
    if path.is_file() {
        return Some(path);
    }
    let tmp = dir.join(format!("press-window-{hash:016x}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    if std::fs::rename(&tmp, &path).is_ok() {
        return Some(path);
    }
    let _ = std::fs::remove_file(&tmp);
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

fn host_executable() -> PathBuf {
    for key in ["PRESS_WINDOW", "PRESS_WINDOW_EXE"] {
        if let Some(v) = std::env::var_os(key) {
            if !v.is_empty() {
                return PathBuf::from(v);
            }
        }
    }
    if let Some(embedded) = embedded_host() {
        return embedded;
    }
    let name = if cfg!(windows) {
        "press-window.exe"
    } else {
        "press-window"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join(name),
                dir.join("press/target/release").join(name),
                dir.join("../press/target/release").join(name),
                dir.join("../../target/release").join(name),
            ];
            for candidate in candidates {
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from(name)
}

fn spawn_reader(mut stdout: std::process::ChildStdout) -> Receiver<Vec<u8>> {
    let (tx, rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = channel();
    thread::spawn(move || loop {
        let mut header = [0u8; 4];
        if stdout.read_exact(&mut header).is_err() {
            break;
        }
        let len = u32::from_be_bytes(header) as usize;
        if len == 0 || len > MAX_FRAME {
            break;
        }
        let mut payload = vec![0u8; len];
        if stdout.read_exact(&mut payload).is_err() {
            break;
        }
        if tx.send(payload).is_err() {
            break;
        }
    });
    rx
}

fn start_client() -> Option<Client> {
    let exe = host_executable();
    let mut command = Command::new(&exe);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn().ok()?;
    let stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let rx = spawn_reader(stdout);
    Some(Client { child, stdin, rx })
}

fn get_i32(p: &[u8], pos: &mut usize) -> Option<i32> {
    if *pos + 4 > p.len() {
        return None;
    }
    let v = u32::from_be_bytes([p[*pos], p[*pos + 1], p[*pos + 2], p[*pos + 3]]);
    *pos += 4;
    Some(v as i32)
}

fn put_i32(v: &mut Vec<u8>, x: i32) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn put_u64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_be_bytes());
}

/// Send one command and wait for the generic `R_OK` reply.
fn request_ok(f: impl FnOnce(&mut Vec<u8>)) -> i32 {
    let mut slot = lock();
    let Some(client) = slot.as_mut() else {
        return NO_WINDOW;
    };
    let mut frame = Vec::new();
    f(&mut frame);
    if !client.send(&frame) {
        client.stop();
        *slot = None;
        return NO_WINDOW;
    }
    let Ok(reply) = client.recv() else {
        client.stop();
        *slot = None;
        return NO_WINDOW;
    };
    let mut pos = 1usize;
    if reply.first().copied() != Some(R_OK) {
        return INVALID;
    }
    get_i32(&reply, &mut pos).unwrap_or(INVALID)
}

/// Create a window. Returns `Some(window_id)` when the host accepted it, or
/// `None` when no host is available (headless fallback).
pub(crate) fn create(width: i32, height: i32) -> Option<u64> {
    let mut slot = lock();
    if slot.is_none() {
        *slot = start_client();
    }
    let client = slot.as_mut()?;
    let mut frame = vec![C_CREATE];
    put_i32(&mut frame, width);
    put_i32(&mut frame, height);
    if !client.send(&frame) {
        client.stop();
        *slot = None;
        return None;
    }
    let reply = match client.recv() {
        Ok(r) => r,
        Err(_) => {
            client.stop();
            *slot = None;
            return None;
        }
    };
    let mut pos = 1usize;
    if reply.first().copied() != Some(R_WINDOW) {
        return None;
    }
    let code = get_i32(&reply, &mut pos)?;
    if code != 0 {
        return None;
    }
    if pos + 8 > reply.len() {
        return None;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&reply[pos..pos + 8]);
    let win = i64::from_be_bytes(b);
    if win > 0 {
        Some(win as u64)
    } else {
        None
    }
}

pub(crate) fn present(win: u64, ptr: *const u8, width: i32, height: i32) -> i32 {
    if width <= 0 || height <= 0 || width > 16384 || height > 16384 || ptr.is_null() {
        return INVALID;
    }
    let len = match (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
    {
        Some(n) if n > 0 && n <= MAX_FRAME => n,
        _ => return INVALID,
    };
    let pixels = unsafe { std::slice::from_raw_parts(ptr, len) };
    request_ok(|frame| {
        frame.push(C_PRESENT);
        put_u64(frame, win);
        put_i32(frame, width);
        put_i32(frame, height);
        frame.extend_from_slice(pixels);
    })
}

/// Poll one event. `Ok(None)` = no event, `Ok(Some([kind,a,b,c,d]))` = event,
/// `Err(-2)` = headless, `Err(-1)` = invalid window.
pub(crate) fn poll(win: u64) -> Result<Option<[i32; 5]>, i32> {
    let mut slot = lock();
    let Some(client) = slot.as_mut() else {
        return Err(NO_WINDOW);
    };
    let mut frame = vec![C_POLL];
    put_u64(&mut frame, win);
    if !client.send(&frame) {
        client.stop();
        *slot = None;
        return Err(NO_WINDOW);
    }
    let reply = match client.recv() {
        Ok(r) => r,
        Err(_) => {
            client.stop();
            *slot = None;
            return Err(NO_WINDOW);
        }
    };
    let mut pos = 1usize;
    if reply.first().copied() != Some(R_POLL) {
        return Err(INVALID);
    }
    let code = get_i32(&reply, &mut pos).ok_or(INVALID)?;
    if code < 0 {
        return Err(code);
    }
    let found = get_i32(&reply, &mut pos).ok_or(INVALID)?;
    let mut ev = [0i32; 5];
    for slot in &mut ev {
        *slot = get_i32(&reply, &mut pos).ok_or(INVALID)?;
    }
    if found != 0 {
        Ok(Some(ev))
    } else {
        Ok(None)
    }
}

pub(crate) fn begin_drag(win: u64) -> i32 {
    request_ok(|frame| {
        frame.push(C_BEGIN_DRAG);
        put_u64(frame, win);
    })
}

pub(crate) fn close(win: u64) -> i32 {
    let code = request_ok(|frame| {
        frame.push(C_CLOSE);
        put_u64(frame, win);
    });
    if code >= 0 {
        stop_client();
    }
    code
}

pub(crate) fn destroy(win: u64) -> i32 {
    let code = request_ok(|frame| {
        frame.push(C_DESTROY);
        put_u64(frame, win);
    });
    if code >= 0 {
        stop_client();
    }
    code
}

fn stop_client() {
    let mut slot = lock();
    if let Some(mut client) = slot.take() {
        client.stop();
    }
}

pub(crate) fn set_title(win: u64, ptr: *const u8, len: u32) -> i32 {
    if len > 0 && ptr.is_null() {
        return INVALID;
    }
    if len as usize > 65536 {
        return INVALID;
    }
    let bytes: Vec<u8> = if len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec()
    };
    request_ok(|frame| {
        frame.push(C_SET_TITLE);
        put_u64(frame, win);
        put_u32(frame, len);
        frame.extend_from_slice(&bytes);
    })
}

pub(crate) fn set_cursor(win: u64, id: i32) -> i32 {
    request_ok(|frame| {
        frame.push(C_SET_CURSOR);
        put_u64(frame, win);
        put_i32(frame, id);
    })
}

pub(crate) fn begin_resize(win: u64, edge: i32) -> i32 {
    request_ok(|frame| {
        frame.push(C_BEGIN_RESIZE);
        put_u64(frame, win);
        put_i32(frame, edge);
    })
}

pub(crate) fn set_click_through(win: u64, on: i32) -> i32 {
    request_ok(|frame| {
        frame.push(C_SET_CLICK_THROUGH);
        put_u64(frame, win);
        put_i32(frame, on);
    })
}

pub(crate) fn set_hit_rects(win: u64, ptr: *const i32, count: u32) -> i32 {
    if count > 0 && ptr.is_null() {
        return INVALID;
    }
    if count as usize > 4096 {
        return INVALID;
    }
    let rects: Vec<i32> = if count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(ptr, count as usize * 4) }.to_vec()
    };
    request_ok(|frame| {
        frame.push(C_SET_HIT_RECTS);
        put_u64(frame, win);
        put_u32(frame, count);
        for v in rects {
            put_i32(frame, v);
        }
    })
}

pub(crate) fn set_ime_allowed(win: u64, on: i32) -> i32 {
    request_ok(|frame| {
        frame.push(C_SET_IME_ALLOWED);
        put_u64(frame, win);
        put_i32(frame, on);
    })
}

pub(crate) fn set_ime_area(win: u64, x: i32, y: i32, w: i32, h: i32) -> i32 {
    request_ok(|frame| {
        frame.push(C_SET_IME_AREA);
        put_u64(frame, win);
        put_i32(frame, x);
        put_i32(frame, y);
        put_i32(frame, w);
        put_i32(frame, h);
    })
}

pub(crate) fn get_text(win: u64, ptr: *mut u8, cap: u32) -> i32 {
    if cap > 0 && ptr.is_null() {
        return INVALID;
    }
    let mut slot = lock();
    let Some(client) = slot.as_mut() else {
        return NO_WINDOW;
    };
    let mut frame = vec![C_GET_TEXT];
    put_u64(&mut frame, win);
    if !client.send(&frame) {
        client.stop();
        *slot = None;
        return NO_WINDOW;
    }
    let reply = match client.recv() {
        Ok(r) => r,
        Err(_) => {
            client.stop();
            *slot = None;
            return NO_WINDOW;
        }
    };
    let mut pos = 1usize;
    if reply.first().copied() != Some(R_TEXT) {
        return INVALID;
    }
    let code = match get_i32(&reply, &mut pos) {
        Some(c) => c,
        None => return INVALID,
    };
    if code < 0 {
        return code;
    }
    let len = match get_i32(&reply, &mut pos) {
        Some(n) if n >= 0 => n as usize,
        _ => return INVALID,
    };
    if pos + len > reply.len() {
        return INVALID;
    }
    let copy_len = len.min(cap as usize);
    if copy_len > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(reply[pos..].as_ptr(), ptr, copy_len);
        }
    }
    copy_len as i32
}
