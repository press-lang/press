//! JVM backend, in Rust (plan §18.4).
//!
//! Faithful port of `src/backends/jvm` (the deleted C++ shim), which this replaces.
//! One embedded Java VM per process, shared by the `java` and `kotlin`
//! registry entries (both point at `press_shim_java`). Every JNI exception
//! is caught and mapped onto a press error value, never a host crash.
//!
//! JNI is a stable C API: `JNIEnv` is a pointer to the `JNINativeInterface`
//! vtable and `JavaVM` a pointer to `JNIInvokeInterface`. Both are declared
//! by hand in `jni` — no bindgen, no cc (plan §18.1). Vtable indices were
//! generated mechanically from `jni.h` (`struct JNINativeInterface_`,
//! JDK 21 layout; the order is fixed by the JNI spec). `press/tests/
//! shim_test.rs` (jvm cases) is the differential gate. Only
//! `press_shim_java()` is exported.

#![allow(non_camel_case_types, dead_code)]

mod abi;
mod jni;
mod runtime;

use std::ffi::c_char;

pub use abi::{press_status, press_val};
pub use abi::{PRESS_STATUS_ERR, PRESS_STATUS_OK, PRESS_STATUS_THROW};

use abi::*;
use jni::*;
use runtime::*;

// ---------------------------------------------------------------------------
// Exported shim surface (press_shim.h)
// ---------------------------------------------------------------------------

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
    // Process-lifetime VM (Part 5 decision): DestroyJavaVM is deliberately
    // not called. JNI permits one VM per process and teardown at exit is
    // unsafe when other runtimes are linked into the same binary.
}

unsafe extern "C" fn java_inc(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    call_numeric(&mut rt, "inc expects one number", args, argc, out)
}

unsafe extern "C" fn java_add(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    call_numeric(&mut rt, "add expects two numbers", args, argc, out)
}

unsafe extern "C" fn java_concat(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    let status = ensure_runtime_locked(&mut rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }
    if jni_env(&mut rt).is_none() {
        return fail(out, "Java VM is not attached", PRESS_STATUS_ERR);
    }
    let env = env_ptr(&rt);
    if argc != 2 {
        return fail(out, "concat expects two values", PRESS_STATUS_ERR);
    }

    unsafe {
        let a = to_java(&rt, env, *args);
        let b = to_java(&rt, env, *args.add(1));
        let sa = call_static_object_method_obj(env, rt.string_cls, rt.string_valueof, a);
        if exception_check(env) != JNI_FALSE {
            delete_local_ref(env, sa);
            delete_local_ref(env, a);
            delete_local_ref(env, b);
            return report_exception(out, env, &rt);
        }
        let sb = call_static_object_method_obj(env, rt.string_cls, rt.string_valueof, b);
        if exception_check(env) != JNI_FALSE {
            delete_local_ref(env, sa);
            delete_local_ref(env, sb);
            delete_local_ref(env, a);
            delete_local_ref(env, b);
            return report_exception(out, env, &rt);
        }
        let joined = call_object_method_obj(env, sa, rt.string_concat, sb);
        if exception_check(env) != JNI_FALSE {
            delete_local_ref(env, joined);
            delete_local_ref(env, sa);
            delete_local_ref(env, sb);
            delete_local_ref(env, a);
            delete_local_ref(env, b);
            return report_exception(out, env, &rt);
        }
        let status = from_java(&mut rt, out, env, joined);
        delete_local_ref(env, joined);
        delete_local_ref(env, sa);
        delete_local_ref(env, sb);
        delete_local_ref(env, a);
        delete_local_ref(env, b);
        status
    }
}

unsafe extern "C" fn java_raise(_args: *const press_val, _argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    let status = ensure_runtime_locked(&mut rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }
    if jni_env(&mut rt).is_none() {
        return fail(out, "Java VM is not attached", PRESS_STATUS_ERR);
    }
    let env = env_ptr(&rt);
    unsafe {
        throw_new(env, rt.runtime_exception_cls, c"press JVM shim: intentional");
        report_exception(out, env, &rt)
    }
}

unsafe extern "C" fn java_release(args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    if argc == 1 && !args.is_null() {
        let v = unsafe { *args };
        if press_tag(v) == TAG_FOREIGN {
            let index = press_payload(v);
            if index != 0 && index <= rt.handles.len() as u64 {
                let i = (index - 1) as usize;
                if !rt.handles[i].is_null() {
                    if jni_env(&mut rt).is_some() {
                        let env = env_ptr(&rt);
                        unsafe { delete_global_ref(env, rt.handles[i]) };
                    }
                    rt.handles[i] = std::ptr::null_mut();
                }
            }
        }
    }
    unsafe { *out = press_tagged(TAG_NULL, 0) };
    PRESS_STATUS_OK
}

/// # Safety
/// `press_shim_java` is only called once per process by press codegen; the
/// descriptor it returns is process-lifetime.
#[no_mangle]
pub unsafe extern "C" fn press_shim_java() -> *mut press_shim {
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
            entry(b"add\0", java_add),
            entry(b"concat\0", java_concat),
            entry(b"inc\0", java_inc),
            entry(b"raise\0", java_raise),
            entry(b"release\0", java_release),
        ]
    };
    static mut DESCRIPTOR: press_shim = press_shim {
        language: b"java\0".as_ptr() as *const c_char,
        nfns: 5,
        fns: FUNCTIONS.as_ptr(),
        init: Some(shim_init),
        fini: Some(shim_fini),
    };
    &raw mut DESCRIPTOR
}
