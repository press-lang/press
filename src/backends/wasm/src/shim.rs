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
    let mut ignored = press_tagged(TAG_NULL, 0);
    ensure_runtime_locked(&mut rt, &mut ignored)
}

unsafe extern "C" fn shim_fini() {
    // Process-lifetime engine (Part 5 decision): no teardown.
}

unsafe extern "C" fn wasm_inc(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    call_export("inc", args, argc, out)
}

unsafe extern "C" fn wasm_add(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    call_export("add", args, argc, out)
}

unsafe extern "C" fn wasm_concat(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    if argc != 2 {
        return fail(out, "concat() takes 2 args", PRESS_STATUS_ERR);
    }
    if press_tag(unsafe { *args }) != TAG_STR || press_tag(unsafe { *args.add(1) }) != TAG_STR {
        return fail(out, "concat() expects strings", PRESS_STATUS_ERR);
    }
    let a = unsafe { CStr::from_ptr(press_string_ptr(*args)) };
    let b = unsafe { CStr::from_ptr(press_string_ptr(*args.add(1))) };
    let joined = [a.to_bytes(), b.to_bytes()].concat();
    if !out.is_null() {
        unsafe { *out = press_string_value(&joined) };
    }
    PRESS_STATUS_OK
}

unsafe extern "C" fn wasm_raise(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    call_export("raise", args, argc, out)
}

unsafe extern "C" fn wasm_eval(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    call_export("eval", args, argc, out)
}

unsafe extern "C" fn wasm_release(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    if argc == 1 && !args.is_null() {
        let v = unsafe { *args };
        if press_tag(v) == TAG_FOREIGN {
            let index = press_payload(v);
            if index != 0 && index <= rt.handles.len() as u64 {
                rt.handles[(index - 1) as usize] = Val::I32(0);
            }
        }
    }
    unsafe { *out = press_tagged(TAG_NULL, 0) };
    PRESS_STATUS_OK
}

/// # Safety
/// `press_shim_wasm` is only called once per process by press codegen; the
/// descriptor it returns is process-lifetime.
#[no_mangle]
pub unsafe extern "C" fn press_shim_wasm() -> *mut press_shim {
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
            entry(b"add\0", wasm_add),
            entry(b"concat\0", wasm_concat),
            entry(b"eval\0", wasm_eval),
            entry(b"inc\0", wasm_inc),
            entry(b"raise\0", wasm_raise),
            entry(b"release\0", wasm_release),
        ]
    };
    static mut DESCRIPTOR: press_shim = press_shim {
        language: b"wasm\0".as_ptr() as *const c_char,
        nfns: 6,
        fns: FUNCTIONS.as_ptr(),
        init: Some(shim_init),
        fini: Some(shim_fini),
    };
    &raw mut DESCRIPTOR
}
