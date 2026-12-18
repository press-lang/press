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
    let mut rt = lock_runtime();
    // Closing stdin gives the bootstrap EOF, its normal exit path.
    rt.to_child = None;
    rt.from_child = None;
    if let Some(mut child) = rt.child.take() {
        let _ = child.wait();
    }
    rt.ready = false;
}

macro_rules! entry {
    ($body:expr) => {{
        unsafe extern "C" fn entry_fn(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
            $body(args, argc, out)
        }
        entry_fn
    }};
}

/// # Safety
/// `press_shim_python` is only called once per process by press codegen;
/// the descriptor it returns is process-lifetime.
#[no_mangle]
pub unsafe extern "C" fn press_shim_python() -> *mut press_shim {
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
            entry(b"add\0", entry!(|a: *const press_val, n: u32, o: *mut press_val| call_entry("add", a, n, o))),
            entry(b"concat\0", entry!(|a: *const press_val, n: u32, o: *mut press_val| call_entry("concat", a, n, o))),
            entry(b"eval\0", entry!(|a: *const press_val, n: u32, o: *mut press_val| call_entry("eval", a, n, o))),
            entry(b"inc\0", entry!(|a: *const press_val, n: u32, o: *mut press_val| call_entry("inc", a, n, o))),
            entry(b"print\0", entry!(|a: *const press_val, n: u32, o: *mut press_val| call_entry("print", a, n, o))),
            entry(b"raise\0", entry!(|a: *const press_val, n: u32, o: *mut press_val| call_entry("raise", a, n, o))),
            entry(b"release\0", entry!(|a: *const press_val, n: u32, o: *mut press_val| call_entry("release", a, n, o))),
        ]
    };
    static mut DESCRIPTOR: press_shim = press_shim {
        language: b"python\0".as_ptr() as *const c_char,
        nfns: 7,
        fns: FUNCTIONS.as_ptr(),
        init: Some(shim_init),
        fini: Some(shim_fini),
    };
    &raw mut DESCRIPTOR
}
