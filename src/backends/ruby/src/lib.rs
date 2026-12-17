//! Ruby backend, in Rust (plan §18.4).
//!
//! One embedded MRI runtime per process, speaking the ABI in
//! `src/press_shim.h` / `src/abi.rs`. Faithful port of
//! `src/backends/ruby` (the deleted C++ shim), which this replaces.
//!
//! Every Ruby exception is caught with `rb_protect` and mapped onto a press
//! error value, never a host crash. Ruby longjmps out of a raised exception,
//! so every call into the guest goes through `rb_protect`.
//!
//! Ruby's C API is declared by hand (no bindgen, no `cc` — plan §18.1); the
//! guest library is consumed as a C-ABI library and linked through `rho`'s
//! registry `shim_ldflags`. `press/tests/shim_test.rs` (ruby cases) is the
//! differential gate. Only `press_shim_ruby()` is exported.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_int, CStr, CString};
use std::sync::{Mutex, MutexGuard};

mod abi;
mod shim;

pub use abi::*;
pub use shim::*;

// ---------------------------------------------------------------------------
// Ruby C API, declared by hand (ruby.h). VALUE is `unsigned long`, ID is
// `rb_id_t` (`unsigned long`); on the LP64 targets press supports both are
// 64-bit. Only exported symbols are declared — no macros, no inline helpers.
// ---------------------------------------------------------------------------

type VALUE = u64;
type ID = u64;

/// Special constants (include/ruby/internal/special_consts.h, USE_FLONUM).
const QFALSE: VALUE = 0x00;
const QNIL: VALUE = 0x04;
const QTRUE: VALUE = 0x14;
const QUNDEF: VALUE = 0x24;

extern "C" {
    // interpreter lifecycle
    fn ruby_init();
    fn ruby_init_loadpath();

    // evaluation / calls
    fn rb_eval_string_protect(script: *const c_char, state: *mut c_int) -> VALUE;
    fn rb_protect(
        proc: unsafe extern "C" fn(VALUE) -> VALUE,
        data: VALUE,
        state: *mut c_int,
    ) -> VALUE;
    fn rb_funcallv(receiver: VALUE, id: ID, argc: c_int, argv: *const VALUE) -> VALUE;
    fn rb_intern(name: *const c_char) -> ID;
    fn rb_const_get(klass: VALUE, id: ID) -> VALUE;

    // exceptions
    fn rb_errinfo() -> VALUE;
    fn rb_obj_as_string(obj: VALUE) -> VALUE;
    fn rb_set_errinfo(err: VALUE);

    // GC-registered handle slots
    fn rb_gc_register_address(slot: *mut VALUE);
    fn rb_gc_unregister_address(slot: *mut VALUE);

    // value construction / inspection
    fn rb_float_new(d: f64) -> VALUE;
    fn rb_str_new_cstr(s: *const c_char) -> VALUE;
    fn rb_str_new(s: *const c_char, len: i64) -> VALUE;
    fn rb_num2long(val: VALUE) -> i64;
    fn rb_string_value_ptr(v: *mut VALUE) -> *mut c_char;
    fn rb_string_value_cstr(v: *mut VALUE) -> *mut c_char;
    fn rb_num2dbl(num: VALUE) -> f64;
    fn rb_obj_is_kind_of(obj: VALUE, klass: VALUE) -> VALUE;

    // class objects (exported globals)
    static rb_cObject: VALUE;
    static rb_cString: VALUE;
    static rb_cFloat: VALUE;
    static rb_cInteger: VALUE;
    static rb_cRational: VALUE;
}

fn nil_p(v: VALUE) -> bool {
    v == QNIL
}

fn is_kind_of(v: VALUE, klass: VALUE) -> bool {
    unsafe { rb_obj_is_kind_of(v, klass) == QTRUE }
}

// ---------------------------------------------------------------------------
// Runtime mirror of the C++ shim
// ---------------------------------------------------------------------------

struct Runtime {
    module: VALUE,
    attempted: bool,
    ready: bool,
    /// Opaque guest objects are process-lifetime values registered with the
    /// Ruby GC, addressed by index. `Box<VALUE>` keeps each registered slot
    /// at a stable address across `Vec` growth, exactly like the C++
    /// `std::deque` did for `rb_gc_register_address`.
    handles: Vec<Box<VALUE>>,
}

// SAFETY: one MRI runtime per process; `threadsafe = "none"` in the registry
// keeps `spawn` targets reaching this shim a compile error, and every entry
// point below still holds the mutex so a stray caller serializes instead of
// racing the interpreter.
unsafe impl Send for Runtime {}

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    module: QNIL,
    attempted: false,
    ready: false,
    handles: Vec::new(),
});

fn lock_runtime() -> MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn fail(out: *mut press_val, message: &str, status: press_status) -> press_status {
    eprintln!("press ruby shim: {message}");
    if !out.is_null() {
        unsafe { *out = press_error_value(message) };
    }
    status
}

fn to_ruby(rt: &Runtime, v: press_val) -> VALUE {
    if press_is_number(v) {
        return unsafe { rb_float_new(press_as_number(v)) };
    }
    match press_tag(v) {
        TAG_NULL => QNIL,
        TAG_BOOL_TRUE => QTRUE,
        TAG_BOOL_FALSE => QFALSE,
        TAG_STR => {
            let s = press_string_ptr(v);
            let c = if s.is_null() {
                CString::new("").unwrap()
            } else {
                unsafe { CStr::from_ptr(s) }.to_owned()
            };
            unsafe { rb_str_new_cstr(c.as_ptr()) }
        }
        TAG_FOREIGN => {
            let index = press_payload(v);
            if index != 0 && index <= rt.handles.len() as u64 {
                if let Some(slot) = rt.handles.get((index - 1) as usize) {
                    return **slot;
                }
            }
            QNIL
        }
        _ => QNIL,
    }
}

fn from_ruby(rt: &mut Runtime, out: *mut press_val, value: VALUE) -> press_status {
    if nil_p(value) {
        if !out.is_null() {
            unsafe { *out = press_tagged(TAG_NULL, 0) };
        }
        return PRESS_STATUS_OK;
    }
    // Numbers: Float, Integer (covers Fixnum+Bignum) and Rational — the same
    // set the C++ shim tested with rb_type_p + NUM2DBL.
    let numeric = is_kind_of(value, unsafe { rb_cFloat })
        || is_kind_of(value, unsafe { rb_cInteger })
        || is_kind_of(value, unsafe { rb_cRational });
    if numeric {
        if !out.is_null() {
            unsafe { *out = press_number(rb_num2dbl(value)) };
        }
        return PRESS_STATUS_OK;
    }
    if value == QTRUE {
        if !out.is_null() {
            unsafe { *out = press_tagged(TAG_BOOL_TRUE, 0) };
        }
        return PRESS_STATUS_OK;
    }
    if value == QFALSE {
        if !out.is_null() {
            unsafe { *out = press_tagged(TAG_BOOL_FALSE, 0) };
        }
        return PRESS_STATUS_OK;
    }
    if is_kind_of(value, unsafe { rb_cString }) {
        let mut v = value;
        let ptr = unsafe { rb_string_value_ptr(&mut v) };
        if ptr.is_null() {
            return PRESS_STATUS_ERR;
        }
        // `rb_str_bytesize` is not a stable exported symbol across Ruby
        // versions (static in several releases), so ask the object itself via
        // the exported `bytesize` method instead.
        let bytesize_id = unsafe { rb_intern(b"bytesize\0".as_ptr() as *const c_char) };
        let len_val = unsafe { rb_funcallv(v, bytesize_id, 0, std::ptr::null()) };
        let len = unsafe { rb_num2long(len_val) };
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len.max(0) as usize) };
        if !out.is_null() {
            unsafe { *out = press_string_value(bytes) };
        }
        return PRESS_STATUS_OK;
    }

    // Opaque guest object: process-lifetime handle, GC-registered.
    let mut slot = Box::new(value);
    unsafe { rb_gc_register_address(&mut *slot) };
    rt.handles.push(slot);
    if !out.is_null() {
        unsafe { *out = press_tagged(TAG_FOREIGN, rt.handles.len() as u64) };
    }
    PRESS_STATUS_OK
}

// rb_errinfo() must be read inside a protected region: #to_s can raise again
// when the exception object is a BasicObject or has a broken to_s.
unsafe extern "C" fn errinfo_to_string(_: VALUE) -> VALUE {
    let error = unsafe { rb_errinfo() };
    if nil_p(error) {
        return unsafe { rb_str_new_cstr(b"Ruby exception\0".as_ptr() as *const c_char) };
    }
    unsafe { rb_obj_as_string(error) }
}

fn report_exception(out: *mut press_val) -> press_status {
    let mut state: c_int = 0;
    let message = unsafe { rb_protect(errinfo_to_string, QNIL, &mut state) };
    let mut text = "Ruby exception".to_string();
    if state == 0 && !nil_p(message) {
        let mut m = message;
        let ptr = unsafe { rb_string_value_cstr(&mut m) };
        if !ptr.is_null() {
            text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        }
    }
    unsafe { rb_set_errinfo(QNIL) };
    fail(out, &text, PRESS_STATUS_THROW)
}

fn configure_gem_paths() {
    let mut home = std::env::var("PRESS_RHO_HOME").unwrap_or_default();
    if home.is_empty() {
        // Compile-time default baked by `rho` into the cargo invocation
        // environment; an explicit runtime `PRESS_RHO_HOME` above still wins.
        if let Some(baked) = option_env!("PRESS_RHO_HOME_DEFAULT") {
            if !baked.is_empty() {
                home = baked.to_string();
            }
        }
    }
    if home.is_empty() {
        if let Ok(user_home) = std::env::var("HOME") {
            if !user_home.is_empty() {
                home = format!("{user_home}/.rho");
            }
        }
    }
    if home.is_empty() {
        home = ".rho".to_string();
    }

    let gems = format!("{home}/ruby");
    std::env::set_var("GEM_HOME", &gems);
    let mut gem_path = gems;
    if let Ok(existing) = std::env::var("GEM_PATH") {
        if !existing.is_empty() {
            gem_path.push(':');
            gem_path.push_str(&existing);
        }
    }
    std::env::set_var("GEM_PATH", gem_path);
}

fn ensure_runtime_locked(rt: &mut Runtime, out: *mut press_val) -> press_status {
    if rt.ready {
        return PRESS_STATUS_OK;
    }
    if rt.attempted {
        return fail(out, "Ruby runtime initialization failed earlier", PRESS_STATUS_ERR);
    }
    rt.attempted = true;

    configure_gem_paths();

    // ruby_init() is the documented embedding entry point; it returns with
    // the interpreter ready and no script loaded. ruby_init_loadpath()
    // makes the guest's require path match a normal Ruby process.
    unsafe {
        ruby_init();
        ruby_init_loadpath();
    }

    const BOOTSTRAP: &[u8] = b"\
module PressShim
  module_function
  def inc(x); x + 1; end
  def add(a, b); a + b; end
  def concat(a, b); String(a) + String(b); end
  def raise_error; raise 'press ruby shim: intentional'; end
  def eval_source(src); eval(src); end
end
\0";

    let mut state: c_int = 0;
    let _ = unsafe { rb_eval_string_protect(BOOTSTRAP.as_ptr() as *const c_char, &mut state) };
    if state != 0 {
        return report_exception(out);
    }

    let module = unsafe {
        rb_const_get(rb_cObject, rb_intern(b"PressShim\0".as_ptr() as *const c_char))
    };
    if nil_p(module) {
        return fail(out, "PressShim bootstrap module is missing", PRESS_STATUS_ERR);
    }
    rt.module = module;
    rt.ready = true;
    PRESS_STATUS_OK
}

struct CallArgs {
    receiver: VALUE,
    id: ID,
    argc: c_int,
    argv: *const VALUE,
}

unsafe extern "C" fn call_body(data: VALUE) -> VALUE {
    let call = unsafe { &*(data as *const CallArgs) };
    unsafe { rb_funcallv(call.receiver, call.id, call.argc, call.argv) }
}

fn call_entry(rt: &mut Runtime, entry: &str, args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    let status = ensure_runtime_locked(rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }

    let entry_c = CString::new(entry).unwrap_or_default();
    let id = unsafe { rb_intern(entry_c.as_ptr()) };

    // Argument conversion runs before the protected call: these are all
    // non-raising constructors (a number, a string, a literal, a handle).
    let mut argv: Vec<VALUE> = Vec::with_capacity(argc as usize);
    for i in 0..argc as usize {
        let v = if args.is_null() { press_tagged(TAG_NULL, 0) } else { unsafe { *args.add(i) } };
        argv.push(to_ruby(rt, v));
    }

    let call = CallArgs {
        receiver: rt.module,
        id,
        argc: argv.len() as c_int,
        argv: argv.as_ptr(),
    };
    let mut state: c_int = 0;
    let result = unsafe {
        rb_protect(call_body, &call as *const CallArgs as VALUE, &mut state)
    };
    if state != 0 {
        return report_exception(out);
    }
    from_ruby(rt, out, result)
}
