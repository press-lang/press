//! Lua Part 9 backend, in Rust (plan §18.4, spike D).
//!
//! One embedded `lua_State` per process, speaking the ABI in
//! `src/press_shim.h` / `src/abi.rs`. Lua's C API is declared by hand
//! (no bindgen, no `cc` — plan §18.1); the guest library is consumed as a
//! C-ABI library and linked through `rho`'s registry `shim_ldflags`.
//!
//! Lua reports errors by longjmp, so every call into the guest goes through
//! `lua_pcall`; a guest error becomes a press error value, never a host crash.
//! Only `press_shim_lua()` is exported: this crate is a `staticlib` whose
//! other symbols are hidden at link time by `rho`'s shim-object localisation
//! (the same `-fvisibility=hidden` contract the C++ shim used).
//!
//! Behaviour is a faithful port of `src/backends/lua` (the deleted C++ shim), which this
//! replaces; `press/tests/shim_test.rs` (lua cases) is the differential gate.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::sync::OnceLock;

mod abi;
mod shim;

pub use abi::*;
pub use shim::*;

// ---------------------------------------------------------------------------
// Lua C API, declared by hand (lua.h / lauxlib.h / lualib.h, Lua 5.4)
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct lua_State {
    _private: [u8; 0],
}

pub type lua_CFunction = Option<unsafe extern "C" fn(*mut lua_State) -> c_int>;

const LUA_OK: c_int = 0;
const LUA_TNONE: c_int = -1;
const LUA_TNIL: c_int = 0;
const LUA_TBOOLEAN: c_int = 1;
const LUA_TNUMBER: c_int = 3;
const LUA_TSTRING: c_int = 4;
const LUA_TFUNCTION: c_int = 6;
/// `LUA_REGISTRYINDEX` = `(-LUAI_MAXSTACK - 1000)`; LUAI_MAXSTACK is
/// 1,000,000 in the default `luaconf.h` build and 15000 with `LUA_32BITS`
/// off-path builds — but every Lua 5.4 build this shim links against
/// (system liblua5.4) uses the same default, and `luaL_ref` treats the
/// registry index symbolically only through this constant. Match the C
/// shim, which used the header's macro.
const LUA_REGISTRYINDEX: c_int = -1_000_000 - 1000;

extern "C" {
    fn luaL_newstate() -> *mut lua_State;
    fn luaL_openlibs(L: *mut lua_State);
    fn lua_gettop(L: *mut lua_State) -> c_int;
    fn lua_settop(L: *mut lua_State, idx: c_int);
    fn lua_absindex(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_type(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_tonumberx(L: *mut lua_State, idx: c_int, isnum: *mut c_int) -> c_double;
    fn lua_toboolean(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_tolstring(L: *mut lua_State, idx: c_int, len: *mut usize) -> *const c_char;
    fn lua_pushnil(L: *mut lua_State);
    fn lua_pushboolean(L: *mut lua_State, b: c_int);
    fn lua_pushnumber(L: *mut lua_State, n: c_double);
    fn lua_pushlstring(L: *mut lua_State, s: *const c_char, len: usize);
    fn lua_pushvalue(L: *mut lua_State, idx: c_int);
    fn lua_getglobal(L: *mut lua_State, name: *const c_char) -> c_int;
    fn lua_rawgeti(L: *mut lua_State, idx: c_int, n: i64) -> c_int;
    fn lua_pcallk(
        L: *mut lua_State,
        nargs: c_int,
        nresults: c_int,
        errfunc: c_int,
        ctx: usize,
        k: lua_CFunction,
    ) -> c_int;
    fn luaL_ref(L: *mut lua_State, t: c_int) -> c_int;
    fn luaL_unref(L: *mut lua_State, t: c_int, ref_: c_int);
    fn luaL_loadstring(L: *mut lua_State, s: *const c_char) -> c_int;
}

/// `lua_pcall` is a macro over `lua_pcallk` in Lua 5.4 headers.
unsafe fn lua_pcall(L: *mut lua_State, nargs: c_int, nresults: c_int, errfunc: c_int) -> c_int {
    unsafe { lua_pcallk(L, nargs, nresults, errfunc, 0, None) }
}

// ---------------------------------------------------------------------------
// Runtime mirror of the C++ shim
// ---------------------------------------------------------------------------

struct Runtime {
    state: *mut lua_State,
    attempted: bool,
    ready: bool,
}

// SAFETY: the single `lua_State` is only ever touched by the thread that
// calls into the shim (press calls are synchronous and serialized per
// §3.4 `threadsafe = "serialized"`); `OnceLock` just hands out the one
// process-lifetime slot without a lock in the hot path.
unsafe impl Send for Runtime {}
unsafe impl Sync for Runtime {}

static RUNTIME: OnceLock<std::sync::Mutex<Runtime>> = OnceLock::new();

fn runtime() -> &'static std::sync::Mutex<Runtime> {
    RUNTIME.get_or_init(|| {
        std::sync::Mutex::new(Runtime {
            state: std::ptr::null_mut(),
            attempted: false,
            ready: false,
        })
    })
}

fn fail(out: *mut press_val, message: &str, status: press_status) -> press_status {
    eprintln!("press lua shim: {message}");
    if !out.is_null() {
        unsafe { *out = press_error_value(message) };
    }
    status
}

fn from_lua(out: *mut press_val, l: *mut lua_State, index: c_int) -> press_status {
    let index = unsafe { lua_absindex(l, index) };
    match unsafe { lua_type(l, index) } {
        LUA_TNUMBER => {
            if !out.is_null() {
                // `lua_tonumber` is a macro over `lua_tonumberx` (lua.h).
                unsafe { *out = press_number(lua_tonumberx(l, index, std::ptr::null_mut())) };
            }
            PRESS_STATUS_OK
        }
        LUA_TBOOLEAN => {
            if !out.is_null() {
                let tag = if unsafe { lua_toboolean(l, index) } != 0 {
                    TAG_BOOL_TRUE
                } else {
                    TAG_BOOL_FALSE
                };
                unsafe { *out = press_tagged(tag, 0) };
            }
            PRESS_STATUS_OK
        }
        LUA_TNIL | LUA_TNONE => {
            if !out.is_null() {
                unsafe { *out = press_tagged(TAG_NULL, 0) };
            }
            PRESS_STATUS_OK
        }
        LUA_TSTRING => {
            let mut len: usize = 0;
            let bytes = unsafe { lua_tolstring(l, index, &mut len) };
            if bytes.is_null() {
                return PRESS_STATUS_ERR;
            }
            // press strings own their bytes for the process lifetime.
            let copy = unsafe { std::slice::from_raw_parts(bytes as *const u8, len) }.to_vec();
            let c = CString::new(copy).unwrap_or_default();
            if !out.is_null() {
                unsafe { *out = press_string_value(c.into_raw()) };
            }
            PRESS_STATUS_OK
        }
        _ => {
            // Opaque guest object: a registry reference, addressed by index.
            unsafe { lua_pushvalue(l, index) };
            let refr = unsafe { luaL_ref(l, LUA_REGISTRYINDEX) };
            if !out.is_null() {
                unsafe { *out = press_tagged(TAG_FOREIGN, refr as u64) };
            }
            PRESS_STATUS_OK
        }
    }
}

/// Push one argument value; always pushes exactly one slot.
fn push_value(l: *mut lua_State, v: press_val) {
    if press_is_number(v) {
        unsafe { lua_pushnumber(l, press_as_number(v)) };
        return;
    }
    match press_tag(v) {
        TAG_NULL => unsafe { lua_pushnil(l) },
        TAG_BOOL_TRUE => unsafe { lua_pushboolean(l, 1) },
        TAG_BOOL_FALSE => unsafe { lua_pushboolean(l, 0) },
        TAG_STR => {
            let s = press_string_ptr(v);
            if s.is_null() {
                unsafe { lua_pushlstring(l, b"\0".as_ptr() as *const c_char, 0) };
            } else {
                let len = unsafe { CStr::from_ptr(s) }.to_bytes().len();
                unsafe { lua_pushlstring(l, s, len) };
            }
        }
        TAG_FOREIGN => {
            unsafe { lua_rawgeti(l, LUA_REGISTRYINDEX, press_payload(v) as i64) };
        }
        _ => unsafe { lua_pushnil(l) },
    }
}

fn configure_lua_paths() {
    fn env_nonempty(key: &str) -> Option<String> {
        std::env::var(key).ok().filter(|v| !v.is_empty())
    }
    let mut home = env_nonempty("PRESS_RHO_HOME");
    if home.is_none() {
        // Compile-time default baked by `rho` into the cargo invocation
        // environment (`option_env!` reads it at *this* crate's compile
        // time), exactly as the C++ shim's `-D` define did. An explicit
        // runtime `PRESS_RHO_HOME` above still wins.
        if let Some(baked) = option_env!("PRESS_RHO_HOME_DEFAULT") {
            if !baked.is_empty() {
                home = Some(baked.to_string());
            }
        }
    }
    if home.is_none() {
        home = env_nonempty("HOME").map(|h| format!("{h}/.rho"));
    }
    let home = home.unwrap_or_else(|| ".rho".to_string());

    let tree = format!("{home}/lua");
    let mut lua_path = String::new();
    let mut lua_cpath = String::new();
    for version in ["5.1", "5.2", "5.3", "5.4"] {
        if !lua_path.is_empty() {
            lua_path.push(';');
        }
        if !lua_cpath.is_empty() {
            lua_cpath.push(';');
        }
        lua_path.push_str(&format!(
            "{tree}/share/lua/{version}/?.lua;{tree}/share/lua/{version}/?/init.lua"
        ));
        lua_cpath.push_str(&format!(
            "{tree}/lib/lua/{version}/?.so;{tree}/lib/lua/{version}/loadall.so"
        ));
    }
    lua_path.push_str(";;");
    lua_cpath.push_str(";;");
    // SAFETY: setenv before any Lua state exists; single-threaded here.
    unsafe {
        set_env_c("LUA_PATH", &lua_path);
        set_env_c("LUA_CPATH", &lua_cpath);
    }
}

unsafe fn set_env_c(key: &str, value: &str) {
    let k = CString::new(key).unwrap();
    let v = CString::new(value).unwrap();
    unsafe { libc_setenv(k.as_ptr(), v.as_ptr(), 1) };
}

extern "C" {
    #[link_name = "setenv"]
    fn libc_setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int;
}

const BOOTSTRAP: &str = "\
function inc(x) return x + 1 end
function add(a, b) return a + b end
function concat(a, b) return tostring(a) .. tostring(b) end
function raise_error() error('press lua shim: intentional') end
function eval_source(src)
  local chunk, err = load(src)
  if not chunk then error(err) end
  return chunk()
end
";

/// # Safety invariant
/// Caller holds the runtime lock; `state` is set before `ready`.
fn ensure_runtime_locked(rt: &mut Runtime, out: *mut press_val) -> press_status {
    if rt.ready {
        return PRESS_STATUS_OK;
    }
    if rt.attempted {
        return fail(out, "Lua runtime initialization failed earlier", PRESS_STATUS_ERR);
    }
    rt.attempted = true;

    configure_lua_paths();
    let l = unsafe { luaL_newstate() };
    if l.is_null() {
        return fail(out, "luaL_newstate failed", PRESS_STATUS_ERR);
    }
    unsafe { luaL_openlibs(l) };
    rt.state = l;

    let top = unsafe { lua_gettop(l) };
    let bootstrap = CString::new(BOOTSTRAP).unwrap();
    let loaded = unsafe { luaL_loadstring(l, bootstrap.as_ptr()) };
    if loaded != LUA_OK || unsafe { lua_pcall(l, 0, 0, 0) } != LUA_OK {
        let message = lua_tostring(l, -1);
        let text = message.unwrap_or_else(|| "Lua bootstrap failed".to_string());
        unsafe { lua_settop(l, top) };
        return fail(out, &text, PRESS_STATUS_ERR);
    }
    unsafe { lua_settop(l, top) };
    rt.ready = true;
    PRESS_STATUS_OK
}

fn lua_tostring(l: *mut lua_State, index: c_int) -> Option<String> {
    let ptr = unsafe { lua_tolstring(l, index, std::ptr::null_mut()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
    }
}

fn call_entry(entry: &str, args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored } else { out };

    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    let status = ensure_runtime_locked(&mut rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }
    let l = rt.state;
    let top = unsafe { lua_gettop(l) };

    let entry_c = CString::new(entry).unwrap_or_default();
    // lua_getglobal is used (not lua_getfield on globals) for parity with
    // the C++ shim; it returns the type pushed.
    let ty = unsafe { lua_getglobal(l, entry_c.as_ptr()) };
    if ty != LUA_TFUNCTION {
        unsafe { lua_settop(l, top) };
        let text = format!("not a Lua function: {entry}");
        return fail(out, &text, PRESS_STATUS_ERR);
    }
    for i in 0..argc as usize {
        let v = if args.is_null() { press_tagged(TAG_NULL, 0) } else { unsafe { *args.add(i) } };
        push_value(l, v);
    }

    if unsafe { lua_pcall(l, argc as c_int, 1, 0) } != LUA_OK {
        let text = lua_tostring(l, -1).unwrap_or_else(|| "Lua error".to_string());
        unsafe { lua_settop(l, top) };
        return fail(out, &text, PRESS_STATUS_THROW);
    }
    let status = from_lua(out, l, -1);
    unsafe { lua_settop(l, top) };
    status
}
