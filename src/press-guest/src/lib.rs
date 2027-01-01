//! Safe Rust wrappers over the `press:window` guest imports.
//!
//! Targets `wasm32-unknown-unknown` only and has no dependencies. The host
//! side is `press-rt` + the `press-window` process (see
//! `press.wiki/Guest-ABI.md`).

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
compile_error!("press-guest targets wasm32-unknown-unknown only");

/// Error code: the call succeeded.
pub const OK: i32 = 0;
/// Error code: no window host is running (headless mode).
pub const NO_WINDOW: i32 = -2;

// Event kinds.
pub const EVENT_KEY_DOWN: i32 = 1;
pub const EVENT_KEY_UP: i32 = 2;
pub const EVENT_MOUSE_MOVE: i32 = 3;
pub const EVENT_MOUSE_DOWN: i32 = 4;
pub const EVENT_MOUSE_UP: i32 = 5;
pub const EVENT_CLOSE: i32 = 6;
pub const EVENT_RESIZE: i32 = 7;
pub const EVENT_TEXT_COMMIT: i32 = 8;

// Modifier bits.
pub const MOD_SHIFT: i32 = 1;
pub const MOD_CTRL: i32 = 2;
pub const MOD_ALT: i32 = 4;
pub const MOD_SUPER: i32 = 8;

// Special key codes (ASCII letters/digits use their uppercase ASCII value).
pub const KEY_ESCAPE: i32 = 256;
pub const KEY_ENTER: i32 = 257;
pub const KEY_TAB: i32 = 258;
pub const KEY_BACKSPACE: i32 = 259;
pub const KEY_DELETE: i32 = 260;
pub const KEY_INSERT: i32 = 261;
pub const KEY_HOME: i32 = 262;
pub const KEY_END: i32 = 263;
pub const KEY_PAGE_UP: i32 = 264;
pub const KEY_PAGE_DOWN: i32 = 265;
pub const KEY_LEFT: i32 = 266;
pub const KEY_RIGHT: i32 = 267;
pub const KEY_UP: i32 = 268;
pub const KEY_DOWN: i32 = 269;
pub const KEY_F1: i32 = 270;
pub const KEY_F12: i32 = 281;

// Resize edge bits.
pub const EDGE_TOP: i32 = 1;
pub const EDGE_BOTTOM: i32 = 2;
pub const EDGE_LEFT: i32 = 4;
pub const EDGE_RIGHT: i32 = 8;

// Cursor ids.
pub const CURSOR_DEFAULT: i32 = 0;
pub const CURSOR_POINTER: i32 = 1;
pub const CURSOR_TEXT: i32 = 2;
pub const CURSOR_CROSSHAIR: i32 = 3;
pub const CURSOR_MOVE: i32 = 4;
pub const CURSOR_RESIZE_NW: i32 = 5;
pub const CURSOR_RESIZE_NE: i32 = 6;
pub const CURSOR_RESIZE_SW: i32 = 7;
pub const CURSOR_RESIZE_SE: i32 = 8;
pub const CURSOR_RESIZE_VERTICAL: i32 = 9;
pub const CURSOR_RESIZE_HORIZONTAL: i32 = 10;

#[link(wasm_import_module = "press:window")]
extern "C" {
    fn create(width: i32, height: i32) -> i64;
    fn destroy(win: i64) -> i32;
    fn present(win: i64, ptr: i32, w: i32, h: i32) -> i32;
    fn poll(win: i64, out: i32) -> i32;
    fn begin_drag(win: i64) -> i32;
    fn close(win: i64) -> i32;
    fn set_title(win: i64, ptr: i32, len: i32) -> i32;
    fn set_cursor(win: i64, id: i32) -> i32;
    fn begin_resize(win: i64, edge: i32) -> i32;
    fn set_click_through(win: i64, on: i32) -> i32;
    fn set_hit_rects(win: i64, ptr: i32, count: i32) -> i32;
    fn set_ime_allowed(win: i64, on: i32) -> i32;
    fn set_ime_area(win: i64, x: i32, y: i32, w: i32, h: i32) -> i32;
    fn get_text(win: i64, ptr: i32, cap: i32) -> i32;
}

/// One window event returned by [`Window::poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub kind: i32,
    pub a: i32,
    pub b: i32,
    pub c: i32,
    pub d: i32,
}

impl Event {
    /// Key code for key events (kinds 1 and 2).
    pub fn key(&self) -> i32 {
        self.a
    }
    /// Physical pixel coordinates for mouse move/down/up.
    pub fn point(&self) -> (i32, i32) {
        match self.kind {
            EVENT_MOUSE_MOVE => (self.a, self.b),
            EVENT_MOUSE_DOWN | EVENT_MOUSE_UP => (self.b, self.c),
            _ => (0, 0),
        }
    }
    /// Modifier bits for input events.
    pub fn mods(&self) -> i32 {
        match self.kind {
            EVENT_MOUSE_DOWN | EVENT_MOUSE_UP => self.d,
            EVENT_KEY_DOWN | EVENT_KEY_UP | EVENT_MOUSE_MOVE => self.c,
            _ => 0,
        }
    }
}

/// A Press window handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    id: i64,
}

impl Window {
    /// Create a transparent frameless window. Returns `None` when the host
    /// rejected it (for example, no window id was returned).
    pub fn create(width: u32, height: u32) -> Option<Self> {
        let id = unsafe { create(width as i32, height as i32) };
        if id > 0 {
            Some(Window { id })
        } else {
            None
        }
    }

    /// Guest-visible window id.
    pub fn id(&self) -> i64 {
        self.id
    }

    /// Show one RGBA8 frame. Blocks until presented.
    pub fn present(&self, pixels: &[u8], width: u32, height: u32) -> i32 {
        let need = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4));
        if need != Some(pixels.len()) {
            return -1;
        }
        unsafe { present(self.id, pixels.as_ptr() as i32, width as i32, height as i32) }
    }

    /// Read one event. Returns `None` when no event is queued.
    pub fn poll(&self) -> Option<Event> {
        let mut out = [0i32; 5];
        let rc = self.poll_code(&mut out);
        if rc == 1 {
            Some(Event {
                kind: out[0],
                a: out[1],
                b: out[2],
                c: out[3],
                d: out[4],
            })
        } else {
            None
        }
    }

    /// Raw poll: writes 5 `i32`s into `out` and returns 1 (event), 0 (no
    /// event) or a negative error code.
    pub fn poll_code(&self, out: &mut [i32; 5]) -> i32 {
        unsafe { poll(self.id, out.as_mut_ptr() as i32) }
    }

    /// Start a host window drag until the mouse is released.
    pub fn begin_drag(&self) -> i32 {
        unsafe { begin_drag(self.id) }
    }

    /// Close the window and end the host process.
    pub fn close(&self) -> i32 {
        unsafe { close(self.id) }
    }

    /// Destroy the window handle.
    pub fn destroy(self) -> i32 {
        unsafe { destroy(self.id) }
    }

    /// Set the window title (UTF-8).
    pub fn set_title(&self, title: &str) -> i32 {
        let bytes = title.as_bytes();
        unsafe { set_title(self.id, bytes.as_ptr() as i32, bytes.len() as i32) }
    }

    /// Set the cursor icon from the fixed cursor id table.
    pub fn set_cursor(&self, id: i32) -> i32 {
        unsafe { set_cursor(self.id, id) }
    }

    /// Begin an interactive resize from an edge bitmask.
    pub fn begin_resize(&self, edge: i32) -> i32 {
        unsafe { begin_resize(self.id, edge) }
    }

    /// Toggle whole-window click-through.
    pub fn set_click_through(&self, on: bool) -> i32 {
        unsafe { set_click_through(self.id, i32::from(on)) }
    }

    /// Set click-through hit rectangles (physical pixels, `x,y,w,h`).
    pub fn set_hit_rects(&self, rects: &[[i32; 4]]) -> i32 {
        unsafe {
            set_hit_rects(
                self.id,
                rects.as_ptr() as i32,
                rects.len() as i32,
            )
        }
    }

    /// Enable text input (IME).
    pub fn set_ime_allowed(&self, on: bool) -> i32 {
        unsafe { set_ime_allowed(self.id, i32::from(on)) }
    }

    /// Tell the OS where to show the input panel (physical pixels).
    pub fn set_ime_area(&self, x: i32, y: i32, w: i32, h: i32) -> i32 {
        unsafe { set_ime_area(self.id, x, y, w, h) }
    }

    /// Copy committed UTF-8 text bytes after `EVENT_TEXT_COMMIT` into `buf`.
    /// Returns the number of bytes copied (at most `buf.len()`).
    pub fn get_text(&self, buf: &mut [u8]) -> i32 {
        unsafe { get_text(self.id, buf.as_mut_ptr() as i32, buf.len() as i32) }
    }
}

// ---------------------------------------------------------------------------
// Process and stdio API (Guest ABI v1 module `press`)
// ---------------------------------------------------------------------------

#[link(wasm_import_module = "press")]
extern "C" {
    fn press_exec(
        args_ptr: i32,
        args_len: i32,
        out_ptr: i32,
        out_cap: i32,
        err_ptr: i32,
        err_cap: i32,
    ) -> i64;
    fn press_pipe_start(args_ptr: i32, args_len: i32) -> i64;
    fn press_pipe_write(handle: i64, ptr: i32, len: i32) -> i32;
    fn press_pipe_read(handle: i64, stream: i32, ptr: i32, cap: i32) -> i32;
    fn press_pipe_wait(handle: i64) -> i32;
    fn press_pipe_close(handle: i64) -> i32;
    fn press_term_is_tty() -> i32;
    fn press_term_size(out_ptr: i32) -> i32;
    fn press_term_raw_mode(on: i32) -> i32;
    fn press_term_write(ptr: i32, len: i32) -> i32;
    fn press_term_poll(timeout_ms: i32) -> i32;
    fn press_term_read_key(ptr: i32, cap: i32, timeout_ms: i32) -> i32;
    fn press_term_mouse(on: i32) -> i32;
}

/// Build the NUL-separated argv bytes the process API expects.
fn encode_argv(argv: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for arg in argv {
        bytes.extend_from_slice(arg.as_bytes());
        bytes.push(0);
    }
    bytes
}

/// Run one command and wait for it. Returns the exit code (or a negative
/// value on error: -1 cannot start, -2 invalid argv). `out` and `err` receive
/// up to their length of stdout and stderr.
pub fn exec(argv: &[&str], out: &mut [u8], err: &mut [u8]) -> i64 {
    let args = encode_argv(argv);
    unsafe {
        press_exec(
            args.as_ptr() as i32,
            args.len() as i32,
            out.as_mut_ptr() as i32,
            out.len() as i32,
            err.as_mut_ptr() as i32,
            err.len() as i32,
        )
    }
}

/// A child process with stdin/stdout/stderr pipes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process {
    handle: i64,
}

impl Process {
    /// Start a process. Returns `None` when the command cannot start.
    pub fn start(argv: &[&str]) -> Option<Self> {
        let args = encode_argv(argv);
        let handle = unsafe { press_pipe_start(args.as_ptr() as i32, args.len() as i32) };
        (handle > 0).then_some(Process { handle })
    }

    /// Write bytes to the child's stdin. Returns bytes written or -1.
    pub fn write(&self, bytes: &[u8]) -> i32 {
        unsafe { press_pipe_write(self.handle, bytes.as_ptr() as i32, bytes.len() as i32) }
    }

    /// Read ready bytes from stdout (`stream = 1`) or stderr (`stream = 2`).
    /// Returns bytes read, 0 when none are ready, or -1 for a bad handle.
    pub fn read(&self, stream: i32, buf: &mut [u8]) -> i32 {
        unsafe {
            press_pipe_read(
                self.handle,
                stream,
                buf.as_mut_ptr() as i32,
                buf.len() as i32,
            )
        }
    }

    /// Wait for the process and return its exit code (-1 on error).
    pub fn wait(&self) -> i32 {
        unsafe { press_pipe_wait(self.handle) }
    }

    /// Stop the process if it still runs and free the handle.
    pub fn close(&self) -> i32 {
        unsafe { press_pipe_close(self.handle) }
    }
}

// ---------------------------------------------------------------------------
// Terminal/TTY API (Guest ABI v1 module `press`)
// ---------------------------------------------------------------------------

/// True when stdin and stdout are a terminal.
pub fn terminal_is_tty() -> bool {
    unsafe { press_term_is_tty() != 0 }
}

/// Terminal size as `(columns, rows)`. Returns `None` when there is no TTY.
pub fn terminal_size() -> Option<(i32, i32)> {
    let mut out = [0i32; 2];
    let rc = unsafe { press_term_size(out.as_mut_ptr() as i32) };
    (rc == 1).then_some((out[0], out[1]))
}

/// Turn raw mode on or off. Returns 0 on success, -1 on error.
pub fn terminal_raw_mode(on: bool) -> i32 {
    unsafe { press_term_raw_mode(i32::from(on)) }
}

/// Write bytes to the terminal.
pub fn terminal_write(bytes: &[u8]) -> i32 {
    unsafe { press_term_write(bytes.as_ptr() as i32, bytes.len() as i32) }
}

/// 1 when a key byte is ready, 0 on timeout.
pub fn terminal_poll(timeout_ms: i32) -> bool {
    unsafe { press_term_poll(timeout_ms) != 0 }
}

/// Read one key event (UTF-8 bytes or a raw escape sequence). Returns the
/// byte count, 0 on timeout, or -1 on EOF/error.
pub fn terminal_read_key(buf: &mut [u8], timeout_ms: i32) -> i32 {
    unsafe {
        press_term_read_key(
            buf.as_mut_ptr() as i32,
            buf.len() as i32,
            timeout_ms,
        )
    }
}

/// Enable or disable SGR mouse reporting. Returns 0 on success.
pub fn terminal_mouse(on: bool) -> i32 {
    unsafe { press_term_mouse(i32::from(on)) }
}

