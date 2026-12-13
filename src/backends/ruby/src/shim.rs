//! Exported shim surface (press_shim.h): the `press_fn` ABI types,
//! init/fini hooks, and the `press_shim_*` descriptor export.

use std::ffi::c_char;

use crate::abi::*;
use super::*;


pub type press_fn = unsafe extern "C" fn(*const press_val, u32, *mut press_val) -> press_status;

#[repr(C)]
pub struct press_fn_entry {
    pub name: *const c_char,
    pub fn_: press_fn,
}

// SAFETY: the function table is immutable after construction; the raw
// pointer fields are only read by press codegen through the C ABI.
unsafe impl Sync for press_fn_entry {}

#[repr(C)]
pub struct press_shim {
    pub language: *const c_char,
    pub nfns: u32,
    pub fns: *const press_fn_entry,
    pub init: Option<unsafe extern "C" fn() -> press_status>,
    pub fini: Option<unsafe extern "C" fn()>,
}

unsafe extern "C" fn shim_init() -> press_status {
    let mut rt = lock_runtime();
    ensure_runtime_locked(&mut rt, std::ptr::null_mut())
}

unsafe extern "C" fn shim_fini() {
    // Process-lifetime interpreter (Part 5 decision): ruby_cleanup() runs
    // atexit handlers and is unsafe when other runtimes are linked into the
    // same binary. Individual handles are released through `release()`.
}

macro_rules! entry {
    ($name:literal, $body:expr) => {{
        unsafe extern "C" fn entry_fn(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
            $body(args, argc, out)
        }
        entry_fn
    }};
}

unsafe extern "C" fn ruby_release(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    if !out.is_null() {
        unsafe { *out = press_tagged(TAG_NULL, 0) };
    }
    if argc == 1 && !args.is_null() {
        let v = unsafe { *args };
        if press_tag(v) == TAG_FOREIGN {
            let index = press_payload(v);
            let mut rt = lock_runtime();
            if index != 0 && index <= rt.handles.len() as u64 {
                let i = (index - 1) as usize;
                if !nil_p(*rt.handles[i]) {
                    unsafe { rb_gc_unregister_address(&mut *rt.handles[i]) };
                    *rt.handles[i] = QNIL;
                }
            }
        }
    }
    PRESS_STATUS_OK
}

/// # Safety
/// `press_shim_ruby` is only called once per process by press codegen; the
/// descriptor it returns is process-lifetime.
#[no_mangle]
pub unsafe extern "C" fn press_shim_ruby() -> *mut press_shim {
    static FUNCTIONS: &[press_fn_entry] = {
        // `name` must be NUL-terminated: the generated resolver runs
        // `strcmp` against it, and Rust `&str` literals are pooled without
        // terminators. Take the name from a `b"...\0"` literal instead.
        const fn entry(name: &'static [u8], f: press_fn) -> press_fn_entry {
            press_fn_entry {
                name: name.as_ptr() as *const c_char,
                fn_: f,
            }
        }
        &[
            entry(b"add\0", entry!("add", |a, n, o| { let mut rt = lock_runtime(); call_entry(&mut rt, "add", a, n, o) })),
            entry(b"concat\0", entry!("concat", |a, n, o| { let mut rt = lock_runtime(); call_entry(&mut rt, "concat", a, n, o) })),
            entry(b"eval\0", entry!("eval", |a, n, o| { let mut rt = lock_runtime(); call_entry(&mut rt, "eval_source", a, n, o) })),
            entry(b"inc\0", entry!("inc", |a, n, o| { let mut rt = lock_runtime(); call_entry(&mut rt, "inc", a, n, o) })),
            entry(b"raise\0", entry!("raise", |a, n, o| { let mut rt = lock_runtime(); call_entry(&mut rt, "raise_error", a, n, o) })),
            entry(b"release\0", ruby_release),
        ]
    };
    static mut DESCRIPTOR: press_shim = press_shim {
        language: b"ruby\0".as_ptr() as *const c_char,
        nfns: 6,
        fns: FUNCTIONS.as_ptr(),
        init: Some(shim_init),
        fini: Some(shim_fini),
    };
    &raw mut DESCRIPTOR
}
