//! Runtime mirror of the C++ shim.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Mutex, MutexGuard};

use crate::abi::*;
use crate::jni::*;

// ---------------------------------------------------------------------------
// Runtime mirror of the C++ shim
// ---------------------------------------------------------------------------

pub(crate) struct Runtime {
    pub vm: Option<JavaVm>,
    pub(crate) env: JniEnvPtr,
    pub(crate) attempted: bool,
    pub(crate) ready: bool,

    // Cached global refs: local refs from `ensure_runtime` die with its
    // frame.
    pub(crate) double_cls: jclass,
    pub(crate) string_cls: jclass,
    pub(crate) number_cls: jclass,
    pub(crate) boolean_cls: jclass,
    pub(crate) throwable_cls: jclass,
    pub(crate) runtime_exception_cls: jclass,

    pub(crate) double_sum: jmethodID,
    pub(crate) double_valueof: jmethodID,
    pub(crate) string_valueof: jmethodID,
    pub(crate) string_concat: jmethodID,
    pub(crate) number_double: jmethodID,
    pub(crate) boolean_valueof: jmethodID,
    pub(crate) boolean_value: jmethodID,
    pub(crate) throwable_tostring: jmethodID,

    /// Opaque Java objects are process-lifetime global refs, addressed by
    /// index; nullptr entries are released slots.
    pub(crate) handles: Vec<jobject>,
}

pub(crate) const NULL_JCLASS: jclass = std::ptr::null_mut();
pub(crate) const NULL_JMETHOD: jmethodID = std::ptr::null_mut();

// SAFETY: one VM per process; `threadsafe = "serialized"` in the registry
// admits `spawn` targets, and every entry point holds the mutex below for
// its whole body so per-thread JNIEnv attachment (in `jni_env`) cannot
// race VM init or the handle vector.
unsafe impl Send for Runtime {}

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    vm: None,
    env: std::ptr::null_mut(),
    attempted: false,
    ready: false,
    double_cls: NULL_JCLASS,
    string_cls: NULL_JCLASS,
    number_cls: NULL_JCLASS,
    boolean_cls: NULL_JCLASS,
    throwable_cls: NULL_JCLASS,
    runtime_exception_cls: NULL_JCLASS,
    double_sum: NULL_JMETHOD,
    double_valueof: NULL_JMETHOD,
    string_valueof: NULL_JMETHOD,
    string_concat: NULL_JMETHOD,
    number_double: NULL_JMETHOD,
    boolean_valueof: NULL_JMETHOD,
    boolean_value: NULL_JMETHOD,
    throwable_tostring: NULL_JMETHOD,
    handles: Vec::new(),
});

pub(crate) fn lock_runtime() -> MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn fail(out: *mut press_val, message: &str, status: press_status) -> press_status {
    eprintln!("press JVM shim: {message}");
    if !out.is_null() {
        unsafe { *out = press_error_value(message) };
    }
    status
}

/// Caller holds the runtime lock. Finds a class and keeps a global ref so
/// the local ref from FindClass does not die with this frame.
pub(crate) unsafe fn global_class(env: JniEnvPtr, name: &CStr) -> jclass {
    let local = find_class(env, name);
    if local.is_null() || exception_check(env) != JNI_FALSE {
        if exception_check(env) != JNI_FALSE {
            exception_clear(env);
        }
        if !local.is_null() {
            delete_local_ref(env, local);
        }
        return std::ptr::null_mut();
    }
    let global = new_global_ref(env, local);
    delete_local_ref(env, local);
    global
}

pub(crate) fn exception_message(env: JniEnvPtr, rt: &Runtime) -> String {
    let error = unsafe { exception_occurred(env) };
    if error.is_null() {
        return "Java exception".to_string();
    }
    unsafe {
        exception_clear(env);
        let mut message = "Java exception".to_string();
        if !rt.throwable_tostring.is_null() {
            let text = call_object_method(env, error, rt.throwable_tostring);
            if !text.is_null() && exception_check(env) == JNI_FALSE {
                let chars = get_string_utf_chars(env, text as jstring);
                if !chars.is_null() {
                    message = CStr::from_ptr(chars).to_string_lossy().into_owned();
                    release_string_utf_chars(env, text as jstring, chars);
                }
                delete_local_ref(env, text);
            }
        }
        if exception_check(env) != JNI_FALSE {
            exception_clear(env);
        }
        delete_local_ref(env, error);
        message
    }
}

pub(crate) fn report_exception(out: *mut press_val, env: JniEnvPtr, rt: &Runtime) -> press_status {
    let message = exception_message(env, rt);
    fail(out, &message, PRESS_STATUS_THROW)
}

/// Caller holds the runtime lock.
pub(crate) fn ensure_runtime_locked(rt: &mut Runtime, out: *mut press_val) -> press_status {
    if rt.ready {
        return PRESS_STATUS_OK;
    }
    if rt.attempted {
        return fail(out, "Java VM initialization failed earlier", PRESS_STATUS_ERR);
    }
    rt.attempted = true;

    // `-Xshare:off`: the JDK's class-data-sharing archive is mapped
    // read-only at a fixed address that a non-`java` launcher cannot always
    // access; without this the VM dies with SIGSEGV inside JIT code on the
    // first FindClass (hs_err: "Mapped file inaccessible during execution").
    let mut option = JavaVMOption {
        option_string: b"-Xshare:off\0".as_ptr() as *mut c_char,
        extra_info: std::ptr::null_mut(),
    };
    let mut args = JavaVMInitArgs {
        version: JNI_VERSION_1_8,
        n_options: 1,
        options: &mut option,
        ignore_unrecognized: JNI_FALSE,
    };
    let mut vm_ptr: *mut c_void = std::ptr::null_mut();
    let mut env: JniEnv = std::ptr::null_mut();
    let rc = unsafe {
        JNI_CreateJavaVM(
            &mut vm_ptr,
            &mut env as *mut JniEnv as *mut *mut c_void,
            &mut args,
        )
    };
    if rc != JNI_OK {
        rt.vm = None;
        rt.env = std::ptr::null_mut();
        return fail(out, "JNI_CreateJavaVM failed", PRESS_STATUS_ERR);
    }
    rt.vm = Some(JavaVm { vm: vm_ptr });
    rt.env = env;

    let envp = env_ptr(rt);
    unsafe {
        rt.double_cls = global_class(envp, c"java/lang/Double");
        rt.string_cls = global_class(envp, c"java/lang/String");
        rt.number_cls = global_class(envp, c"java/lang/Number");
        rt.boolean_cls = global_class(envp, c"java/lang/Boolean");
        rt.throwable_cls = global_class(envp, c"java/lang/Throwable");
        rt.runtime_exception_cls = global_class(envp, c"java/lang/RuntimeException");
    }
    if rt.double_cls.is_null()
        || rt.string_cls.is_null()
        || rt.number_cls.is_null()
        || rt.boolean_cls.is_null()
        || rt.throwable_cls.is_null()
        || rt.runtime_exception_cls.is_null()
    {
        return fail(out, "required JDK classes are unavailable", PRESS_STATUS_ERR);
    }

    unsafe {
        rt.double_sum = get_static_method_id(envp, rt.double_cls, c"sum", c"(DD)D");
        rt.double_valueof = get_static_method_id(envp, rt.double_cls, c"valueOf", c"(D)Ljava/lang/Double;");
        rt.string_valueof =
            get_static_method_id(envp, rt.string_cls, c"valueOf", c"(Ljava/lang/Object;)Ljava/lang/String;");
        rt.string_concat = get_method_id(envp, rt.string_cls, c"concat", c"(Ljava/lang/String;)Ljava/lang/String;");
        rt.number_double = get_method_id(envp, rt.number_cls, c"doubleValue", c"()D");
        rt.boolean_valueof = get_static_method_id(envp, rt.boolean_cls, c"valueOf", c"(Z)Ljava/lang/Boolean;");
        rt.boolean_value = get_method_id(envp, rt.boolean_cls, c"booleanValue", c"()Z");
        rt.throwable_tostring = get_method_id(envp, rt.throwable_cls, c"toString", c"()Ljava/lang/String;");
    }
    if unsafe { exception_check(envp) } != JNI_FALSE {
        let message = exception_message(envp, rt);
        return fail(out, &message, PRESS_STATUS_ERR);
    }
    if rt.double_sum.is_null()
        || rt.double_valueof.is_null()
        || rt.string_valueof.is_null()
        || rt.string_concat.is_null()
        || rt.number_double.is_null()
        || rt.boolean_valueof.is_null()
        || rt.boolean_value.is_null()
        || rt.throwable_tostring.is_null()
    {
        return fail(out, "required JDK methods are unavailable", PRESS_STATUS_ERR);
    }

    rt.ready = true;
    PRESS_STATUS_OK
}

/// Attach the calling thread if needed; returns the thread's JNIEnv.
pub(crate) fn jni_env(rt: &mut Runtime) -> Option<JniEnv> {
    let vm = rt.vm.as_ref()?;
    let mut env = rt.env;
    let rc = unsafe { vm.get_env(&mut env) };
    if rc == JNI_EDETACHED {
        if unsafe { vm.attach(&mut env) } != JNI_OK {
            return None;
        }
    }
    rt.env = env;
    Some(env)
}

pub(crate) unsafe fn to_java(rt: &Runtime, env: JniEnvPtr, v: press_val) -> jobject {
    if press_is_number(v) {
        return call_static_object_method(env, rt.double_cls, rt.double_valueof, press_as_number(v));
    }
    match press_tag(v) {
        TAG_STR => {
            let s = press_string_ptr(v);
            let c = if s.is_null() {
                CString::new("").unwrap()
            } else {
                unsafe { CStr::from_ptr(s) }.to_owned()
            };
            new_string_utf(env, &c)
        }
        TAG_BOOL_TRUE => call_static_object_method_int(env, rt.boolean_cls, rt.boolean_valueof, JNI_TRUE as c_int),
        TAG_BOOL_FALSE => call_static_object_method_int(env, rt.boolean_cls, rt.boolean_valueof, JNI_FALSE as c_int),
        _ => std::ptr::null_mut(),
    }
}

pub(crate) fn from_java(rt: &mut Runtime, out: *mut press_val, env: JniEnvPtr, value: jobject) -> press_status {
    if value.is_null() {
        if !out.is_null() {
            unsafe { *out = press_tagged(TAG_NULL, 0) };
        }
        return PRESS_STATUS_OK;
    }
    unsafe {
        if is_instance_of(env, value, rt.number_cls) != JNI_FALSE {
            let d = call_double_method(env, value, rt.number_double);
            if exception_check(env) != JNI_FALSE {
                return report_exception(out, env, rt);
            }
            if !out.is_null() {
                *out = press_number(d);
            }
            return PRESS_STATUS_OK;
        }
        if is_instance_of(env, value, rt.boolean_cls) != JNI_FALSE {
            let b = call_boolean_method(env, value, rt.boolean_value);
            if exception_check(env) != JNI_FALSE {
                return report_exception(out, env, rt);
            }
            if !out.is_null() {
                *out = press_tagged(if b == JNI_TRUE { TAG_BOOL_TRUE } else { TAG_BOOL_FALSE }, 0);
            }
            return PRESS_STATUS_OK;
        }
        if is_instance_of(env, value, rt.string_cls) != JNI_FALSE {
            let chars = get_string_utf_chars(env, value as jstring);
            if chars.is_null() {
                return report_exception(out, env, rt);
            }
            let copy = CStr::from_ptr(chars).to_string_lossy().into_owned();
            release_string_utf_chars(env, value as jstring, chars);
            if !out.is_null() {
                *out = press_string_value(copy.as_bytes());
            }
            return PRESS_STATUS_OK;
        }

        // Opaque guest object: process-lifetime global ref, addressed by index.
        let global = new_global_ref(env, value);
        if global.is_null() {
            return fail(out, "could not retain Java object", PRESS_STATUS_ERR);
        }
        rt.handles.push(global);
        if !out.is_null() {
            *out = press_tagged(TAG_FOREIGN, rt.handles.len() as u64);
        }
        PRESS_STATUS_OK
    }
}

pub(crate) fn call_numeric(rt: &mut Runtime, name: &str, args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    let status = ensure_runtime_locked(rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }
    if jni_env(rt).is_none() {
        return fail(out, "Java VM is not attached", PRESS_STATUS_ERR);
    }
    let env = env_ptr(rt);

    // inc/add are `Double::sum`-shaped: one arg means x+1, two means a+b —
    // implemented as sum(a, b) with b=1.0 for the unary case, matching the
    // C++ shim's (a,b) selection exactly.
    let (x, y) = unsafe {
        if argc == 1 && press_is_number(*args) {
            (press_as_number(*args), 1.0)
        } else if argc == 2
            && press_is_number(*args)
            && press_is_number(*args.add(1))
        {
            (press_as_number(*args), press_as_number(*args.add(1)))
        } else {
            return fail(out, name, PRESS_STATUS_ERR);
        }
    };
    let result = unsafe {
        call_static_double_method(env, rt.double_cls, rt.double_sum, x, y)
    };
    if unsafe { exception_check(env) } != JNI_FALSE {
        return report_exception(out, env, rt);
    }
    unsafe { *out = press_number(result) };
    PRESS_STATUS_OK
}

