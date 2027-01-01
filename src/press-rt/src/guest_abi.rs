//! Guest ABI v1 host runtime (`press.wiki/Guest-ABI.md`).
//!
//! Every WASM guest that imports the fixed module `press` is bound to the
//! `press_guest_*` symbols below. `wasm_lower` generates a small in-module
//! thunk for each import that passes the guest linear-memory base as the
//! first argument and translates guest memory offsets to host pointers, so
//! these functions run in the native Press binary with no language process
//! and no second translation step.
//!
//! Handles are opaque values with the `TAG_FOREIGN` tag (same tag slot as
//! objects) whose payload is a 1-based index into the guest handle table.
//! Strings, arrays and objects are real ARC blocks owned by Press, so a
//! value returned across the ABI is safe for Press code to retain/release.
//!
//! Callbacks and dynamic dispatch live in runtime tables that the host side
//! fills with `press_guest_register_callback` / `press_guest_register_dispatch`.
//! Both tables are locked only while looking up an entry: the call into the
//! guest/host function runs with no lock held, so re-entrant calls (a guest
//! calling Press code that calls back into the same guest) cannot deadlock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{IsTerminal, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use crate::arc::{arc_alloc, object_table_alloc};
use crate::value::{
    encode, error_value, payload_of, tag_of, TAG_ARRAY, TAG_NULL, TAG_OBJECT, TAG_STR,
};

/// Handle values share the foreign tag slot (6), as documented in Guest ABI v1.
const TAG_FOREIGN: u64 = 6;

type DispatchFn = unsafe extern "C" fn(u64, *const u8, u32, *const u64, u32) -> u64;
type CallbackFn = unsafe extern "C" fn(*const u64, u32) -> u64;

struct HandleEntry {
    value: u64,
    dispatch: usize,
}

#[derive(Clone, Copy)]
struct CallbackEntry {
    fp: usize,
    /// `None` preserves the original registration API (which does not
    /// describe an arity). Generated Press trampolines use `Some(arity)` so
    /// the runtime can reject a mismatched argument count before reading the
    /// argument array.
    arity: Option<u32>,
}

#[derive(Default)]
struct GuestState {
    handles: Vec<Option<HandleEntry>>,
    callbacks: BTreeMap<u64, CallbackEntry>,
}

#[derive(Default)]
struct CapabilityState {
    next_window: u64,
    next_context: u64,
    windows: BTreeSet<u64>,
    contexts: BTreeSet<u64>,
}

fn state() -> &'static Mutex<GuestState> {
    static STATE: OnceLock<Mutex<GuestState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(GuestState::default()))
}

fn lock() -> std::sync::MutexGuard<'static, GuestState> {
    state().lock().unwrap_or_else(|e| e.into_inner())
}

fn capability_state() -> &'static Mutex<CapabilityState> {
    static STATE: OnceLock<Mutex<CapabilityState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(CapabilityState::default()))
}

fn lock_capabilities() -> std::sync::MutexGuard<'static, CapabilityState> {
    capability_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn handle_index(handle: u64) -> Option<usize> {
    if tag_of(handle) != TAG_FOREIGN {
        return None;
    }
    let payload = payload_of(handle) as usize;
    payload.checked_sub(1)
}

fn slice_args<'a>(args: *const u64, argc: u32) -> &'a [u64] {
    if args.is_null() || argc == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(args, argc as usize) }
    }
}

// ---------------------------------------------------------------------------
// Handles
// ---------------------------------------------------------------------------

/// `press_make_handle(value) -> handle`: store a long-lived guest value in
/// the handle table and return its opaque handle.
///
/// # Safety
/// Called from lowered guest code; `value` is any `press_val` bit pattern.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_make_handle(_base: *const u8, value: u64) -> u64 {
    let mut st = lock();
    let index = match st.handles.iter().position(|slot| slot.is_none()) {
        Some(i) => i,
        None => {
            st.handles.push(None);
            st.handles.len() - 1
        }
    };
    st.handles[index] = Some(HandleEntry { value, dispatch: 0 });
    encode(TAG_FOREIGN, (index + 1) as u64)
}

/// `press_release(handle) -> 1 | 0`: remove a handle table entry. Returns 1
/// when the handle was live, 0 when it was invalid or already released.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_release(_base: *const u8, handle: u64) -> u64 {
    let Some(index) = handle_index(handle) else {
        return 0;
    };
    let mut st = lock();
    match st.handles.get_mut(index) {
        Some(slot) if slot.is_some() => {
            *slot = None;
            1
        }
        _ => 0,
    }
}

/// Register a dispatch handler for a live handle. The handler receives the
/// stored handle value, the (non-NUL-terminated) member name bytes and the
/// arguments array. Returns 1 on success, 0 for an unknown handle or a null
/// function pointer.
///
/// # Safety
/// `fp` must be null or a function with the Guest ABI dispatch signature.
#[no_mangle]
pub unsafe extern "C" fn press_guest_register_dispatch(handle: u64, fp: usize) -> u64 {
    if fp == 0 {
        return 0;
    }
    let Some(index) = handle_index(handle) else {
        return 0;
    };
    let mut st = lock();
    match st.handles.get_mut(index) {
        Some(Some(entry)) => {
            entry.dispatch = fp;
            1
        }
        _ => 0,
    }
}

/// `press_call(handle, name, name_len, args, argc) -> value`: dispatch a call
/// through the handler registered for `handle`.
///
/// # Safety
/// Called from lowered guest code; `name`/`args` point into host memory
/// after the lowerer's guest-pointer translation (or are null).
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_call(
    _base: *const u8,
    handle: u64,
    name: *const u8,
    name_len: u32,
    args: *const u64,
    argc: u32,
) -> u64 {
    let Some(index) = handle_index(handle) else {
        return error_value("press_call: invalid handle");
    };
    let entry = {
        let mut st = lock();
        match st.handles.get_mut(index) {
            Some(Some(entry)) if entry.dispatch != 0 => (entry.value, entry.dispatch),
            _ => (0, 0),
        }
    };
    if entry.1 == 0 {
        return error_value("press_call: handle is released or has no dispatch handler");
    }
    let f: DispatchFn = unsafe { std::mem::transmute(entry.1) };
    unsafe { f(entry.0, name, name_len, args, argc) }
}

// ---------------------------------------------------------------------------
// Callbacks
// ---------------------------------------------------------------------------

/// Register a Press callback under `id`. Returns 1 on success, 0 for a null
/// function pointer.
///
/// # Safety
/// `fp` must be null or a function with the Guest ABI callback signature.
#[no_mangle]
pub unsafe extern "C" fn press_guest_register_callback(id: u64, fp: usize) -> u64 {
    register_callback_typed(id, fp, None)
}

/// Register a callback with an explicit argument count. Generated Press
/// trampolines use this form; the original two-argument API remains available
/// for embedders that perform their own arity checks.
///
/// # Safety
/// `fp` must have the Guest ABI callback signature.
#[no_mangle]
pub unsafe extern "C" fn press_guest_register_callback_typed(
    id: u64,
    fp: usize,
    arity: u32,
) -> u64 {
    register_callback_typed(id, fp, Some(arity))
}

unsafe fn register_callback_typed(id: u64, fp: usize, arity: Option<u32>) -> u64 {
    if fp == 0 {
        return 0;
    }
    let mut st = lock();
    st.callbacks.insert(id, CallbackEntry { fp, arity });
    1
}

/// `press_callback(id, args, argc) -> value`: call the Press function
/// registered under `id`. Re-entrant calls into the same guest are allowed.
///
/// # Safety
/// Called from lowered guest code; `args` points into host memory after the
/// lowerer's guest-pointer translation (or is null).
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_callback(
    _base: *const u8,
    id: u64,
    args: *const u64,
    argc: u32,
) -> u64 {
    let entry = {
        let st = lock();
        st.callbacks.get(&id).copied()
    };
    let Some(entry) = entry else {
        return error_value(&format!(
            "press_callback: no callback registered for id {id}"
        ));
    };
    if entry.fp == 0 {
        return error_value(&format!(
            "press_callback: no callback registered for id {id}"
        ));
    }
    if let Some(expected) = entry.arity {
        if expected != argc {
            return error_value(&format!(
                "press_callback: id {id} expects {expected} arguments, got {argc}"
            ));
        }
    }
    let f: CallbackFn = unsafe { std::mem::transmute(entry.fp) };
    unsafe { f(args, argc) }
}

// ---------------------------------------------------------------------------
// Headless native capability reference backend
// ---------------------------------------------------------------------------

// These entry points implement the capability *ABI* without introducing a
// windowing or GPU dependency into the runtime. They provide deterministic
// headless handles for guests and tests; a platform backend can replace the
// table while keeping the same imported signatures. They are deliberately
// named as capabilities, not as a claim that an OS window or GPU was created.
#[no_mangle]
pub extern "C" fn press_guest_window_create(_base: *const u8, width: i32, height: i32) -> u64 {
    // Use the `press-window` host when it can start; otherwise keep the
    // existing deterministic headless handle behaviour.
    if let Some(id) = crate::window::create(width, height) {
        lock_capabilities().windows.insert(id);
        return id;
    }
    let mut st = lock_capabilities();
    st.next_window = st.next_window.wrapping_add(1).max(1);
    let id = st.next_window;
    st.windows.insert(id);
    id
}

#[no_mangle]
pub extern "C" fn press_guest_window_destroy(_base: *const u8, window: u64) -> i32 {
    let removed = lock_capabilities().windows.remove(&window);
    if removed {
        let code = crate::window::destroy(window);
        // Headless windows have no host process; removing them is success.
        if code == crate::window::NO_WINDOW {
            return 1;
        }
    }
    removed as i32
}

fn window_known(window: u64) -> bool {
    lock_capabilities().windows.contains(&window)
}

#[no_mangle]
pub unsafe extern "C" fn press_guest_window_present(
    _base: *const u8,
    window: u64,
    pixels: *const u8,
    width: i32,
    height: i32,
) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::present(window, pixels, width, height)
}

#[no_mangle]
pub unsafe extern "C" fn press_guest_window_poll(
    _base: *const u8,
    window: u64,
    out: *mut i32,
) -> i32 {
    if !window_known(window) {
        return -1;
    }
    if out.is_null() {
        return -1;
    }
    match crate::window::poll(window) {
        Ok(Some(ev)) => {
            for (i, v) in ev.iter().enumerate() {
                *out.add(i) = *v;
            }
            1
        }
        Ok(None) => 0,
        Err(crate::window::NO_WINDOW) => 0,
        Err(code) => code,
    }
}

#[no_mangle]
pub extern "C" fn press_guest_window_begin_drag(_base: *const u8, window: u64) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::begin_drag(window)
}

#[no_mangle]
pub extern "C" fn press_guest_window_close(_base: *const u8, window: u64) -> i32 {
    if !window_known(window) {
        return -1;
    }
    lock_capabilities().windows.remove(&window);
    let code = crate::window::close(window);
    if code == crate::window::NO_WINDOW {
        return 0;
    }
    code
}

#[no_mangle]
pub unsafe extern "C" fn press_guest_window_set_title(
    _base: *const u8,
    window: u64,
    title: *const u8,
    len: u32,
) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::set_title(window, title, len)
}

#[no_mangle]
pub extern "C" fn press_guest_window_set_cursor(_base: *const u8, window: u64, id: i32) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::set_cursor(window, id)
}

#[no_mangle]
pub extern "C" fn press_guest_window_begin_resize(_base: *const u8, window: u64, edge: i32) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::begin_resize(window, edge)
}

#[no_mangle]
pub extern "C" fn press_guest_window_set_click_through(_base: *const u8, window: u64, on: i32) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::set_click_through(window, on)
}

#[no_mangle]
pub unsafe extern "C" fn press_guest_window_set_hit_rects(
    _base: *const u8,
    window: u64,
    rects: *const i32,
    count: u32,
) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::set_hit_rects(window, rects, count)
}

#[no_mangle]
pub extern "C" fn press_guest_window_set_ime_allowed(_base: *const u8, window: u64, on: i32) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::set_ime_allowed(window, on)
}

#[no_mangle]
pub extern "C" fn press_guest_window_set_ime_area(
    _base: *const u8,
    window: u64,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::set_ime_area(window, x, y, w, h)
}

#[no_mangle]
pub unsafe extern "C" fn press_guest_window_get_text(
    _base: *const u8,
    window: u64,
    out: *mut u8,
    cap: u32,
) -> i32 {
    if !window_known(window) {
        return -1;
    }
    crate::window::get_text(window, out, cap)
}

#[no_mangle]
pub extern "C" fn press_guest_gpu_create_context(_base: *const u8, window: u64) -> u64 {
    let mut st = lock_capabilities();
    if !st.windows.contains(&window) {
        return 0;
    }
    st.next_context = st.next_context.wrapping_add(1).max(1);
    let id = st.next_context;
    st.contexts.insert(id);
    id
}

#[no_mangle]
pub extern "C" fn press_guest_gpu_destroy_context(_base: *const u8, context: u64) -> i32 {
    let mut st = lock_capabilities();
    st.contexts.remove(&context) as i32
}

// ---------------------------------------------------------------------------
// Value builders
// ---------------------------------------------------------------------------

/// `press_string(ptr, len) -> value`: copy `len` guest bytes into a fresh
/// ARC string block (NUL-terminated) and return it as a `press_val`.
///
/// # Safety
/// `ptr` must point to `len` readable bytes (after guest-pointer translation).
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_string(
    _base: *const u8,
    ptr: *const u8,
    len: u32,
) -> u64 {
    let len = len as usize;
    if len > 0 && ptr.is_null() {
        return error_value("press_string: null pointer");
    }
    let out = arc_alloc(len + 1, TAG_STR as u16);
    if out.is_null() {
        return error_value("press_string: out of memory");
    }
    unsafe {
        if len > 0 {
            std::ptr::copy_nonoverlapping(ptr, out, len);
        }
        *out.add(len) = 0;
    }
    encode(TAG_STR, out as u64)
}

/// `press_string_len(value) -> i32`: byte length of a string `press_val`
/// (0 for a non-string, a null payload, or an empty string).
///
/// # Safety
/// Called from lowered guest code with any `press_val` bit pattern.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_string_len(_base: *const u8, value: u64) -> i32 {
    if tag_of(value) != TAG_STR {
        return 0;
    }
    let p = payload_of(value) as *const u8;
    if p.is_null() {
        return 0;
    }
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    len.min(i32::MAX as usize) as i32
}

/// `press_string_read(value, ptr, cap) -> i32`: copy up to `cap` bytes of a
/// string `press_val` into guest memory at `ptr`; returns the bytes copied, or
/// -1 when `value` is not a string with a payload.
///
/// # Safety
/// `ptr` must point to `cap` writable guest bytes (after translation).
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_string_read(
    _base: *const u8,
    value: u64,
    out: *mut u8,
    cap: u32,
) -> i32 {
    if tag_of(value) != TAG_STR {
        return -1;
    }
    let p = payload_of(value) as *const u8;
    if p.is_null() {
        return -1;
    }
    if out.is_null() {
        return 0;
    }
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    let n = len.min(cap as usize);
    if n > 0 {
        std::ptr::copy_nonoverlapping(p, out, n);
    }
    n as i32
}

/// `press_array(len) -> value`: allocate a Press array block of `len`
/// elements initialised to null.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_array(_base: *const u8, len: u32) -> u64 {
    let len = len as usize;
    let payload_bytes = (len + 1) * std::mem::size_of::<u64>();
    let out = arc_alloc(payload_bytes, TAG_ARRAY as u16);
    if out.is_null() {
        return error_value("press_array: out of memory");
    }
    let words = out as *mut u64;
    unsafe {
        *(words as *mut i64) = len as i64;
        let null = encode(TAG_NULL, 0);
        for i in 0..len {
            *words.add(1 + i) = null;
        }
    }
    encode(TAG_ARRAY, out as u64)
}

/// `press_object() -> value`: allocate an empty Press object block
/// (`[count: i64][cap: i64][table: i64]` with a zeroed one-entry table).
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_object(_base: *const u8) -> u64 {
    let out = arc_alloc(3 * std::mem::size_of::<u64>(), TAG_OBJECT as u16);
    if out.is_null() {
        return error_value("press_object: out of memory");
    }
    let table = unsafe { object_table_alloc(1) };
    if table.is_null() {
        return error_value("press_object: out of memory");
    }
    unsafe {
        *table = 0;
        *table.add(1) = 0;
        let words = out as *mut u64;
        *(words as *mut i64) = 0; // count
        *words.add(1) = 1; // cap
        *words.add(2) = table as u64;
    }
    encode(TAG_OBJECT, out as u64)
}

// ---------------------------------------------------------------------------
// Process and stdio API (#29)
// ---------------------------------------------------------------------------

struct ProcessEntry {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Arc<Mutex<VecDeque<u8>>>,
    err: Arc<Mutex<VecDeque<u8>>>,
    exit: Option<i32>,
}

fn processes() -> &'static Mutex<BTreeMap<i64, ProcessEntry>> {
    static PROCESSES: OnceLock<Mutex<BTreeMap<i64, ProcessEntry>>> = OnceLock::new();
    PROCESSES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn next_process_id() -> i64 {
    static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn guest_argv(ptr: *const u8, len: u32) -> Option<Vec<String>> {
    if len == 0 || ptr.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    let mut argv: Vec<String> = bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).to_string())
        .collect();
    if argv.is_empty() {
        return None;
    }
    // A trailing NUL produces an empty last part, already filtered out.
    if argv[0].is_empty() {
        argv.remove(0);
    }
    (!argv.is_empty()).then_some(argv)
}

fn spawn_process(argv: &[String]) -> Result<i64, String> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start `{}`: {e}", argv[0]))?;
    let out_buf = Arc::new(Mutex::new(VecDeque::new()));
    let err_buf = Arc::new(Mutex::new(VecDeque::new()));
    let stdin = child.stdin.take();
    if let Some(mut stdout) = child.stdout.take() {
        let out = Arc::clone(&out_buf);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = out.lock() {
                    guard.extend(&chunk[..n]);
                }
            }
        });
    }
    if let Some(mut stderr) = child.stderr.take() {
        let err = Arc::clone(&err_buf);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = err.lock() {
                    guard.extend(&chunk[..n]);
                }
            }
        });
    }
    let id = next_process_id();
    processes().lock().unwrap_or_else(|e| e.into_inner()).insert(
        id,
        ProcessEntry {
            child,
            stdin,
            out: out_buf,
            err: err_buf,
            exit: None,
        },
    );
    Ok(id)
}

fn drain_buffer(buf: &Arc<Mutex<VecDeque<u8>>>, out: *mut u8, cap: u32) -> i32 {
    if out.is_null() || cap == 0 {
        return 0;
    }
    let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
    let n = guard.len().min(cap as usize);
    for (i, byte) in guard.drain(..n).enumerate() {
        unsafe { *out.add(i) = byte };
    }
    n as i32
}

/// `press_exec(args_ptr, args_len, out_ptr, out_cap, err_ptr, err_cap) -> i64`:
/// run one command to completion. `args` is a NUL-separated argv list in
/// guest memory. Returns the exit code (>= 0), or a negative value on error:
/// -1 = cannot start the process, -2 = invalid argv.
///
/// # Safety
/// Called from lowered guest code with translated guest pointers.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_exec(
    _base: *const u8,
    args_ptr: *const u8,
    args_len: u32,
    out_ptr: *mut u8,
    out_cap: u32,
    err_ptr: *mut u8,
    err_cap: u32,
) -> i64 {
    let Some(argv) = guest_argv(args_ptr, args_len) else {
        return -2;
    };
    let id = match spawn_process(&argv) {
        Ok(id) => id,
        Err(_) => return -1,
    };
    let status = {
        let mut map = processes().lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(&id) else {
            return -1;
        };
        entry.stdin.take();
        let code = entry
            .child
            .wait()
            .ok()
            .and_then(|status| status.code())
            .unwrap_or(-1);
        entry.exit = Some(code);
        let _ = drain_buffer(&entry.out, out_ptr, out_cap);
        let _ = drain_buffer(&entry.err, err_ptr, err_cap);
        code
    };
    let _ = processes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    status as i64
}

/// `press_pipe_start(args_ptr, args_len) -> i64`: start a process with pipes.
/// `args` is a NUL-separated argv list. Returns a handle (>= 1), or 0 on error.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_pipe_start(
    _base: *const u8,
    args_ptr: *const u8,
    args_len: u32,
) -> i64 {
    let Some(argv) = guest_argv(args_ptr, args_len) else {
        return 0;
    };
    spawn_process(&argv).unwrap_or(0)
}

/// `press_pipe_write(handle, ptr, len) -> i32`: write bytes to the child's
/// stdin. Returns the byte count, or -1 for a bad handle or write error.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_pipe_write(
    _base: *const u8,
    handle: i64,
    ptr: *const u8,
    len: u32,
) -> i32 {
    if ptr.is_null() || len == 0 {
        return 0;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    let mut map = processes().lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = map.get_mut(&handle) else {
        return -1;
    };
    let Some(stdin) = entry.stdin.as_mut() else {
        return -1;
    };
    match stdin.write_all(bytes).and_then(|_| stdin.flush()) {
        Ok(()) => len.min(i32::MAX as u32) as i32,
        Err(_) => -1,
    }
}

/// `press_pipe_read(handle, stream, ptr, cap) -> i32`: read buffered bytes from
/// `stream` (`1` stdout, `2` stderr). Returns the byte count, 0 when no bytes
/// are ready, or -1 for a bad handle.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_pipe_read(
    _base: *const u8,
    handle: i64,
    stream: i32,
    out: *mut u8,
    cap: u32,
) -> i32 {
    let map = processes().lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = map.get(&handle) else {
        return -1;
    };
    let buf = if stream == 2 { &entry.err } else { &entry.out };
    drain_buffer(buf, out, cap)
}

/// `press_pipe_wait(handle) -> i32`: wait for the process to exit and return
/// its exit code, or -1 for a bad handle or signal death.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_pipe_wait(_base: *const u8, handle: i64) -> i32 {
    let mut map = processes().lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = map.get_mut(&handle) else {
        return -1;
    };
    if let Some(code) = entry.exit {
        return code;
    }
    entry.stdin.take();
    let code = entry
        .child
        .wait()
        .ok()
        .and_then(|status| status.code())
        .unwrap_or(-1);
    entry.exit = Some(code);
    code
}

/// `press_pipe_close(handle) -> i32`: stop the process if it still runs and
/// free its handle. Returns 1 when released, 0 for an unknown handle.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_pipe_close(_base: *const u8, handle: i64) -> i32 {
    let mut map = processes().lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut entry) = map.remove(&handle) else {
        return 0;
    };
    if entry.exit.is_none() {
        entry.stdin.take();
        let _ = entry.child.kill();
        let _ = entry.child.wait();
    }
    1
}

// ---------------------------------------------------------------------------
// Terminal/TTY API (#30)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[cfg(unix)]
fn stdin_ready(timeout_ms: i32) -> bool {
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    }
    let mut fd = PollFd {
        fd: 0,
        events: 1, // POLLIN
        revents: 0,
    };
    let rc = unsafe { poll(&mut fd, 1, timeout_ms.max(0)) };
    rc > 0 && (fd.revents & 1) != 0
}

#[cfg(not(unix))]
fn stdin_ready(_timeout_ms: i32) -> bool {
    false
}

fn run_stty(args: &[&str]) -> bool {
    #[cfg(unix)]
    {
        Command::new("stty")
            .args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        false
    }
}

/// `press_term_is_tty() -> i32`: 1 when stdin and stdout are a terminal.
#[no_mangle]
pub extern "C" fn press_guest_press_term_is_tty(_base: *const u8) -> i32 {
    i32::from(std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
}

/// `press_term_size(out_ptr) -> i32`: write `[cols: i32, rows: i32]` into
/// guest memory. Returns 1 when a size was written, 0 when there is no TTY.
///
/// # Safety
/// Called from lowered guest code; `out` points to 8 writable guest bytes.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_term_size(_base: *const u8, out: *mut i32) -> i32 {
    if out.is_null() {
        return 0;
    }
    #[cfg(unix)]
    {
        if let Ok(output) = Command::new("stty").arg("size").output() {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                let mut parts = text.split_whitespace();
                if let (Some(rows), Some(cols)) = (
                    parts.next().and_then(|v| v.parse::<i32>().ok()),
                    parts.next().and_then(|v| v.parse::<i32>().ok()),
                ) {
                    unsafe {
                        *out = cols;
                        *out.add(1) = rows;
                    }
                    return 1;
                }
            }
        }
    }
    let cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(80);
    let rows = std::env::var("LINES")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(24);
    unsafe {
        *out = cols;
        *out.add(1) = rows;
    }
    0
}

/// `press_term_raw_mode(on) -> i32`: turn raw terminal mode on (1) or off (0).
/// Returns 0 on success, -1 on error or when stdin is not a terminal.
#[no_mangle]
pub extern "C" fn press_guest_press_term_raw_mode(_base: *const u8, on: i32) -> i32 {
    if !std::io::stdin().is_terminal() {
        return -1;
    }
    let args: &[&str] = if on != 0 {
        &["-echo", "-icanon", "min", "1", "time", "0"]
    } else {
        &["echo", "icanon", "min", "1", "time", "0"]
    };
    if run_stty(args) {
        0
    } else {
        -1
    }
}

/// `press_term_write(ptr, len) -> i32`: write bytes to the terminal.
///
/// # Safety
/// Called from lowered guest code.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_term_write(
    _base: *const u8,
    ptr: *const u8,
    len: u32,
) -> i32 {
    if ptr.is_null() || len == 0 {
        return 0;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    let mut stdout = std::io::stdout();
    match stdout.write_all(bytes).and_then(|_| stdout.flush()) {
        Ok(()) => len.min(i32::MAX as u32) as i32,
        Err(_) => -1,
    }
}

/// `press_term_poll(timeout_ms) -> i32`: 1 when a byte is ready on stdin,
/// 0 on timeout.
#[no_mangle]
pub extern "C" fn press_guest_press_term_poll(_base: *const u8, timeout_ms: i32) -> i32 {
    i32::from(stdin_ready(timeout_ms))
}

/// `press_term_read_key(ptr, cap, timeout_ms) -> i32`: read one key event.
/// Writes the UTF-8 bytes (or a raw escape sequence) into `ptr` and returns
/// the byte count. Returns 0 on timeout, -1 on error or EOF.
///
/// # Safety
/// Called from lowered guest code; `ptr` points to `cap` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn press_guest_press_term_read_key(
    _base: *const u8,
    ptr: *mut u8,
    cap: u32,
    timeout_ms: i32,
) -> i32 {
    if ptr.is_null() || cap == 0 {
        return -1;
    }
    if !stdin_ready(timeout_ms) {
        return 0;
    }
    let mut stdin = std::io::stdin();
    let mut first = [0u8; 1];
    match stdin.read(&mut first) {
        Ok(0) | Err(_) => return -1,
        Ok(_) => {}
    }
    let mut bytes = vec![first[0]];
    // Escape sequence: take any bytes that follow without waiting long.
    if first[0] == 0x1b {
        while bytes.len() < cap as usize && stdin_ready(20) {
            let mut more = [0u8; 1];
            match stdin.read(&mut more) {
                Ok(1) => bytes.push(more[0]),
                _ => break,
            }
        }
    } else if first[0] >= 0xc0 {
        // UTF-8 lead byte: read the continuation bytes.
        let expected = if first[0] >= 0xf0 {
            4
        } else if first[0] >= 0xe0 {
            3
        } else {
            2
        };
        while bytes.len() < expected && bytes.len() < cap as usize && stdin_ready(50) {
            let mut more = [0u8; 1];
            match stdin.read(&mut more) {
                Ok(1) => bytes.push(more[0]),
                _ => break,
            }
        }
    }
    let n = bytes.len().min(cap as usize);
    for (i, byte) in bytes.iter().take(n).enumerate() {
        unsafe { *ptr.add(i) = *byte };
    }
    n as i32
}

/// `press_term_mouse(on) -> i32`: enable (1) or disable (0) SGR mouse
/// reporting on the terminal. Returns 0 on success, -1 on write error.
#[no_mangle]
pub extern "C" fn press_guest_press_term_mouse(_base: *const u8, on: i32) -> i32 {
    let seq: &[u8] = if on != 0 {
        b"\x1b[?1000h\x1b[?1006h"
    } else {
        b"\x1b[?1006l\x1b[?1000l"
    };
    let mut stdout = std::io::stdout();
    match stdout.write_all(seq).and_then(|_| stdout.flush()) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn echo_first_callback(args: *const u64, argc: u32) -> u64 {
        let args = unsafe { slice_args(args, argc) };
        args.first().copied().unwrap_or(0)
    }

    unsafe extern "C" fn dispatch_echo(
        value: u64,
        name: *const u8,
        name_len: u32,
        _args: *const u64,
        _argc: u32,
    ) -> u64 {
        let name = if name.is_null() {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(name, name_len as usize) }
        };
        if name == b"get" {
            value
        } else {
            error_value("dispatch_echo: unknown member")
        }
    }

    #[cfg(unix)]
    #[test]
    fn exec_captures_stdout_stderr_and_status() {
        unsafe {
            let args = b"/bin/sh\0-c\0printf out; printf err >&2\0";
            let mut out = [0u8; 16];
            let mut err = [0u8; 16];
            let code = press_guest_press_exec(
                std::ptr::null(),
                args.as_ptr(),
                args.len() as u32,
                out.as_mut_ptr(),
                out.len() as u32,
                err.as_mut_ptr(),
                err.len() as u32,
            );
            assert_eq!(code, 0);
            assert_eq!(&out[..3], b"out");
            assert_eq!(&err[..3], b"err");

            let ok = b"/bin/true\0";
            let code = press_guest_press_exec(
                std::ptr::null(),
                ok.as_ptr(),
                ok.len() as u32,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
            );
            assert_eq!(code, 0);
            let bad = press_guest_press_pipe_start(std::ptr::null(), std::ptr::null(), 0);
            assert_eq!(bad, 0);
        }
    }

    #[test]
    fn string_array_object_values_have_press_layouts() {
        unsafe {
            let s = press_guest_press_string(std::ptr::null(), b"hello".as_ptr(), 5);
            assert_eq!(tag_of(s), TAG_STR);
            let p = payload_of(s) as *const u8;
            let bytes = std::slice::from_raw_parts(p, 6);
            assert_eq!(bytes, b"hello\0");

            let a = press_guest_press_array(std::ptr::null(), 2);
            assert_eq!(tag_of(a), TAG_ARRAY);
            let words = payload_of(a) as *const u64;
            assert_eq!(*words as i64, 2);
            assert_eq!(*words.add(1), encode(TAG_NULL, 0));

            let o = press_guest_press_object(std::ptr::null());
            assert_eq!(tag_of(o), TAG_OBJECT);
            let words = payload_of(o) as *const u64;
            assert_eq!(*words as i64, 0);
            assert!(*words.add(1) >= 1);
            assert_ne!(*words.add(2), 0);
        }
    }

    #[test]
    fn handles_are_foreign_values_and_release_once() {
        unsafe {
            let h = press_guest_press_make_handle(std::ptr::null(), 42.0f64.to_bits());
            assert_eq!(tag_of(h), TAG_FOREIGN);
            assert_eq!(payload_of(h), 1);
            assert_eq!(press_guest_press_release(std::ptr::null(), h), 1);
            assert_eq!(press_guest_press_release(std::ptr::null(), h), 0);
            assert_eq!(
                press_guest_press_release(std::ptr::null(), 0.0f64.to_bits()),
                0
            );
            // The slot is reused by the next handle.
            let h2 = press_guest_press_make_handle(std::ptr::null(), 0.0f64.to_bits());
            assert_eq!(payload_of(h2), 1);
            assert_eq!(press_guest_press_release(std::ptr::null(), h2), 1);
        }
    }

    #[test]
    fn callbacks_are_registered_and_reentrant_lookup_does_not_deadlock() {
        unsafe {
            assert_eq!(press_guest_register_callback(3, 0), 0);
            assert_eq!(
                press_guest_register_callback(3, echo_first_callback as usize),
                1
            );
            let args = [1.0f64.to_bits(), 2.0f64.to_bits(), 4.0f64.to_bits()];
            let got = press_guest_press_callback(std::ptr::null(), 3, args.as_ptr(), 3);
            assert_eq!(got, 1.0f64.to_bits());
            let missing = press_guest_press_callback(std::ptr::null(), 99, std::ptr::null(), 0);
            assert_eq!(tag_of(missing), 0); // TAG_ERROR
        }
    }

    #[test]
    fn press_call_dispatches_through_the_registered_handler() {
        unsafe {
            let value = 9.0f64.to_bits();
            let h = press_guest_press_make_handle(std::ptr::null(), value);
            assert_eq!(press_guest_register_dispatch(h, 0), 0);
            assert_eq!(press_guest_register_dispatch(h, dispatch_echo as usize), 1);
            let got = press_guest_press_call(
                std::ptr::null(),
                h,
                b"get".as_ptr(),
                3,
                std::ptr::null(),
                0,
            );
            assert_eq!(got, value);
            let bad = press_guest_press_call(
                std::ptr::null(),
                h,
                b"nope".as_ptr(),
                4,
                std::ptr::null(),
                0,
            );
            assert_eq!(tag_of(bad), 0); // TAG_ERROR
            assert_eq!(press_guest_press_release(std::ptr::null(), h), 1);
            let released = press_guest_press_call(
                std::ptr::null(),
                h,
                b"get".as_ptr(),
                3,
                std::ptr::null(),
                0,
            );
            assert_eq!(tag_of(released), 0);
        }
    }

    #[test]
    fn typed_callbacks_check_arity_and_capabilities_have_lifecycles() {
        unsafe {
            assert_eq!(
                press_guest_register_callback_typed(41, echo_first_callback as usize, 2),
                1
            );
            let args = [7.0f64.to_bits(), 8.0f64.to_bits()];
            let bad = press_guest_press_callback(std::ptr::null(), 41, args.as_ptr(), 1);
            assert_eq!(tag_of(bad), 0);
            let good = press_guest_press_callback(std::ptr::null(), 41, args.as_ptr(), 2);
            assert_eq!(good, args[0]);

            let window = press_guest_window_create(std::ptr::null(), 640, 480);
            assert_ne!(window, 0);
            let context = press_guest_gpu_create_context(std::ptr::null(), window);
            assert_ne!(context, 0);
            assert_eq!(press_guest_gpu_destroy_context(std::ptr::null(), context), 1);
            assert_eq!(press_guest_window_destroy(std::ptr::null(), window), 1);
            assert_eq!(press_guest_gpu_destroy_context(std::ptr::null(), context), 0);
            assert_eq!(press_guest_window_destroy(std::ptr::null(), window), 0);
            assert_eq!(press_guest_gpu_create_context(std::ptr::null(), window), 0);
        }
    }
}
