//! JNI, declared by hand (jni.h). All jobject-family types are opaque
//! pointers; jmethodID/jfieldID likewise. jint=i32, jsize=i32, jboolean=u8,
//! jdouble=f64.

use std::ffi::{c_char, c_int, c_void, CStr};

use crate::runtime::Runtime;

// ---------------------------------------------------------------------------
// JNI, declared by hand (jni.h). All jobject-family types are opaque
// pointers; jmethodID/jfieldID likewise. jint=i32, jsize=i32, jboolean=u8,
// jdouble=f64.
// ---------------------------------------------------------------------------

pub(crate) type jint = c_int;
pub(crate) type jsize = c_int;
pub(crate) type jboolean = u8;
pub(crate) type jdouble = f64;

pub(crate) type jobject = *mut c_void;
pub(crate) type jclass = *mut c_void;
pub(crate) type jstring = *mut c_void;
pub(crate) type jthrowable = *mut c_void;
pub(crate) type jmethodID = *mut c_void;

pub(crate) const JNI_OK: jint = 0;
pub(crate) const JNI_EDETACHED: jint = -2;
pub(crate) const JNI_FALSE: jboolean = 0;
pub(crate) const JNI_TRUE: jboolean = 1;
pub(crate) const JNI_VERSION_1_8: jint = 0x0001_0008;

/// `JNIEnv` in C is `const JNINativeInterface_*` — a pointer to the 236-entry
/// vtable. `JavaVM` is `const JNIInvokeInterface_*` — a pointer to the
/// 8-entry invoke vtable. Both are plain arrays of function pointers here.
// `JNINativeInterface_` has 236 members and `JNIInvokeInterface` 8 (jni.h);
// the index constants below select within them.

// JNIEnv vtable indices (struct JNINativeInterface_ field order, JNI spec).
const V_THROW_NEW: usize = 14;
const V_EXCEPTION_OCCURRED: usize = 15;
const V_EXCEPTION_CLEAR: usize = 17;
const V_NEW_GLOBAL_REF: usize = 21;
const V_DELETE_GLOBAL_REF: usize = 22;
const V_DELETE_LOCAL_REF: usize = 23;
const V_IS_INSTANCE_OF: usize = 32;
const V_GET_METHOD_ID: usize = 33;
const V_CALL_OBJECT_METHOD: usize = 34;
const V_CALL_BOOLEAN_METHOD: usize = 37;
const V_CALL_DOUBLE_METHOD: usize = 58;
const V_GET_STATIC_METHOD_ID: usize = 113;
const V_CALL_STATIC_OBJECT_METHOD: usize = 114;
const V_CALL_STATIC_DOUBLE_METHOD: usize = 138;
const V_NEW_STRING_UTF: usize = 167;
const V_GET_STRING_UTF_CHARS: usize = 169;
const V_RELEASE_STRING_UTF_CHARS: usize = 170;
const V_EXCEPTION_CHECK: usize = 228;
const V_FIND_CLASS: usize = 6;

// JNIInvokeInterface indices.
const I_ATTACH_CURRENT_THREAD: usize = 4;
const I_GET_ENV: usize = 6;

#[repr(C)]
pub(crate) struct JavaVMOption {
    pub(crate) option_string: *mut c_char,
    pub(crate) extra_info: *mut c_void,
}

#[repr(C)]
pub(crate) struct JavaVMInitArgs {
    pub(crate) version: jint,
    pub(crate) n_options: jint,
    pub(crate) options: *mut JavaVMOption,
    pub(crate) ignore_unrecognized: jboolean,
}

extern "C" {
    pub(crate) fn JNI_CreateJavaVM(
        pvm: *mut *mut c_void,
        penv: *mut *mut c_void,
        args: *mut JavaVMInitArgs,
    ) -> jint;
}

/// Fetch one vtable entry as a typed function pointer. The vtable is a
/// `*const` array of `*mut c_void` function pointers; index constants above
/// were generated from jni.h.
macro_rules! jni_fn {
    ($vt:expr, $idx:expr, $ty:ty) => {{
        let slot = unsafe { *($vt as *const *mut c_void).add($idx) };
        unsafe { std::mem::transmute::<*mut c_void, $ty>(slot) }
    }};
}

/// `JNIEnv` value: pointer to the `JNINativeInterface_` vtable struct (what
/// `penv`/`GetEnv` receive). JNI functions take `JNIEnv *` — a pointer to
/// this value — so call sites pass `env_ptr(rt)`, never the value itself.
pub(crate) type JniEnv = *mut c_void;
pub(crate) type JniEnvPtr = *mut c_void; // == JNIEnv*

/// `JNIEnv*` for JNI calls. `JNI_CreateJavaVM`/`GetEnv`/`AttachCurrentThread`
/// write a `JNIEnv*` through `penv` (pointer to the `JNIEnv`, which is itself
/// a pointer to the vtable struct), and every JNI function takes exactly
/// that `JNIEnv*` as its first argument — the stored value is passed
/// directly, with no extra indirection.
pub(crate) fn env_ptr(rt: &Runtime) -> JniEnvPtr {
    rt.env
}

pub(crate) unsafe fn env_vt(envp: JniEnvPtr) -> *const *mut c_void {
    // *envp : JNIEnv (= *const JNINativeInterface_) -> vtable base.
    *(envp as *const *mut c_void) as *const *mut c_void
}

pub(crate) unsafe fn find_class(env: JniEnvPtr, name: &CStr) -> jclass {
    let f: unsafe extern "C" fn(JniEnv, *const c_char) -> jclass =
        jni_fn!(env_vt(env), V_FIND_CLASS, _);
    f(env, name.as_ptr())
}

pub(crate) unsafe fn exception_check(env: JniEnvPtr) -> jboolean {
    let f: unsafe extern "C" fn(JniEnv) -> jboolean =
        jni_fn!(env_vt(env), V_EXCEPTION_CHECK, _);
    f(env)
}

pub(crate) unsafe fn exception_clear(env: JniEnvPtr) {
    let f: unsafe extern "C" fn(JniEnv) = jni_fn!(env_vt(env), V_EXCEPTION_CLEAR, _);
    f(env)
}

pub(crate) unsafe fn exception_occurred(env: JniEnvPtr) -> jthrowable {
    let f: unsafe extern "C" fn(JniEnv) -> jthrowable =
        jni_fn!(env_vt(env), V_EXCEPTION_OCCURRED, _);
    f(env)
}

pub(crate) unsafe fn delete_local_ref(env: JniEnvPtr, obj: jobject) {
    if !obj.is_null() {
        let f: unsafe extern "C" fn(JniEnv, jobject) =
            jni_fn!(env_vt(env), V_DELETE_LOCAL_REF, _);
        f(env, obj);
    }
}

pub(crate) unsafe fn new_global_ref(env: JniEnvPtr, obj: jobject) -> jobject {
    let f: unsafe extern "C" fn(JniEnv, jobject) -> jobject =
        jni_fn!(env_vt(env), V_NEW_GLOBAL_REF, _);
    f(env, obj)
}

pub(crate) unsafe fn delete_global_ref(env: JniEnvPtr, obj: jobject) {
    if !obj.is_null() {
        let f: unsafe extern "C" fn(JniEnv, jobject) =
            jni_fn!(env_vt(env), V_DELETE_GLOBAL_REF, _);
        f(env, obj);
    }
}

pub(crate) unsafe fn is_instance_of(env: JniEnvPtr, obj: jobject, cls: jclass) -> jboolean {
    let f: unsafe extern "C" fn(JniEnv, jobject, jclass) -> jboolean =
        jni_fn!(env_vt(env), V_IS_INSTANCE_OF, _);
    f(env, obj, cls)
}

pub(crate) unsafe fn get_method_id(env: JniEnvPtr, cls: jclass, name: &CStr, sig: &CStr) -> jmethodID {
    let f: unsafe extern "C" fn(JniEnv, jclass, *const c_char, *const c_char) -> jmethodID =
        jni_fn!(env_vt(env), V_GET_METHOD_ID, _);
    f(env, cls, name.as_ptr(), sig.as_ptr())
}

pub(crate) unsafe fn get_static_method_id(env: JniEnvPtr, cls: jclass, name: &CStr, sig: &CStr) -> jmethodID {
    let f: unsafe extern "C" fn(JniEnv, jclass, *const c_char, *const c_char) -> jmethodID =
        jni_fn!(env_vt(env), V_GET_STATIC_METHOD_ID, _);
    f(env, cls, name.as_ptr(), sig.as_ptr())
}

pub(crate) unsafe fn call_static_object_method(env: JniEnvPtr, cls: jclass, mid: jmethodID, arg: jdouble) -> jobject {
    // JNI Call*Method signatures put every method argument in `...`;
    // declaring the double as a named parameter would misplace it outside
    // the callee's va_list (SysV AL/register-save crash in JITed Java).
    let f: unsafe extern "C" fn(JniEnv, jclass, jmethodID, ...) -> jobject =
        jni_fn!(env_vt(env), V_CALL_STATIC_OBJECT_METHOD, _);
    f(env, cls, mid, arg)
}

pub(crate) unsafe fn call_static_object_method_int(env: JniEnvPtr, cls: jclass, mid: jmethodID, arg: c_int) -> jobject {
    // Variadic JNI call: jboolean (unsigned char) promotes to jint in
    // varargs, so the Z overload is called with a c_int, never a jdouble.
    let f: unsafe extern "C" fn(JniEnv, jclass, jmethodID, ...) -> jobject =
        jni_fn!(env_vt(env), V_CALL_STATIC_OBJECT_METHOD, _);
    f(env, cls, mid, arg)
}

pub(crate) unsafe fn call_static_object_method_obj(env: JniEnvPtr, cls: jclass, mid: jmethodID, arg: jobject) -> jobject {
    let f: unsafe extern "C" fn(JniEnv, jclass, jmethodID, ...) -> jobject =
        jni_fn!(env_vt(env), V_CALL_STATIC_OBJECT_METHOD, _);
    f(env, cls, mid, arg)
}

pub(crate) unsafe fn call_static_double_method(env: JniEnvPtr, cls: jclass, mid: jmethodID, a: jdouble, b: jdouble) -> jdouble {
    let f: unsafe extern "C" fn(JniEnv, jclass, jmethodID, ...) -> jdouble =
        jni_fn!(env_vt(env), V_CALL_STATIC_DOUBLE_METHOD, _);
    f(env, cls, mid, a, b)
}

// All JNI Call*Method functions are C-variadic; for no-arg methods they are
// still invoked through a variadic signature with zero trailing arguments.
pub(crate) unsafe fn call_object_method(env: JniEnvPtr, obj: jobject, mid: jmethodID) -> jobject {
    let f: unsafe extern "C" fn(JniEnv, jobject, jmethodID, ...) -> jobject =
        jni_fn!(env_vt(env), V_CALL_OBJECT_METHOD, _);
    f(env, obj, mid)
}

pub(crate) unsafe fn call_object_method_obj(env: JniEnvPtr, obj: jobject, mid: jmethodID, arg: jobject) -> jobject {
    let f: unsafe extern "C" fn(JniEnv, jobject, jmethodID, ...) -> jobject =
        jni_fn!(env_vt(env), V_CALL_OBJECT_METHOD, _);
    f(env, obj, mid, arg)
}

pub(crate) unsafe fn call_double_method(env: JniEnvPtr, obj: jobject, mid: jmethodID) -> jdouble {
    let f: unsafe extern "C" fn(JniEnv, jobject, jmethodID, ...) -> jdouble =
        jni_fn!(env_vt(env), V_CALL_DOUBLE_METHOD, _);
    f(env, obj, mid)
}

pub(crate) unsafe fn call_boolean_method(env: JniEnvPtr, obj: jobject, mid: jmethodID) -> jboolean {
    let f: unsafe extern "C" fn(JniEnv, jobject, jmethodID, ...) -> jboolean =
        jni_fn!(env_vt(env), V_CALL_BOOLEAN_METHOD, _);
    f(env, obj, mid)
}

pub(crate) unsafe fn new_string_utf(env: JniEnvPtr, s: &CStr) -> jstring {
    let f: unsafe extern "C" fn(JniEnv, *const c_char) -> jstring =
        jni_fn!(env_vt(env), V_NEW_STRING_UTF, _);
    f(env, s.as_ptr())
}

pub(crate) unsafe fn get_string_utf_chars(env: JniEnvPtr, s: jstring) -> *const c_char {
    let f: unsafe extern "C" fn(JniEnv, jstring, *mut jboolean) -> *const c_char =
        jni_fn!(env_vt(env), V_GET_STRING_UTF_CHARS, _);
    f(env, s, std::ptr::null_mut())
}

pub(crate) unsafe fn release_string_utf_chars(env: JniEnvPtr, s: jstring, chars: *const c_char) {
    let f: unsafe extern "C" fn(JniEnv, jstring, *const c_char) =
        jni_fn!(env_vt(env), V_RELEASE_STRING_UTF_CHARS, _);
    f(env, s, chars)
}

pub(crate) unsafe fn throw_new(env: JniEnvPtr, cls: jclass, msg: &CStr) -> jint {
    let f: unsafe extern "C" fn(JniEnv, jclass, *const c_char) -> jint =
        jni_fn!(env_vt(env), V_THROW_NEW, _);
    f(env, cls, msg.as_ptr())
}

// ---------------------------------------------------------------------------
// JavaVM handle: `JavaVM*` is a pointer to a `JavaVM` (which is itself a
// pointer to the invoke vtable). Two dereferences reach the vtable.
// ---------------------------------------------------------------------------

pub(crate) struct JavaVm {
    /// `JavaVM*` as returned by JNI_CreateJavaVM.
    pub(crate) vm: *mut c_void,
}

impl JavaVm {
    /// Invoke vtable: `*vm` is `JavaVM` = pointer to JNIInvokeInterface.
    pub(crate) unsafe fn invoke_vt(&self) -> *const *mut c_void {
        // vm : JavaVM*  →  *vm : JavaVM (= *const JNIInvokeInterface)
        *(self.vm as *const *mut c_void) as *const *mut c_void
    }

    /// GetEnv: index 6 of JNIInvokeInterface. Returns JNI_OK when attached.
    pub(crate) unsafe fn get_env(&self, env_out: &mut JniEnv) -> jint {
        let vt = self.invoke_vt();
        let f: unsafe extern "C" fn(*mut c_void, *mut *mut c_void, jint) -> jint =
            std::mem::transmute(*vt.add(I_GET_ENV));
        f(self.vm, env_out as *mut JniEnv as *mut *mut c_void, JNI_VERSION_1_8)
    }

    /// AttachCurrentThread: index 4. penv receives a JNIEnv on success.
    pub(crate) unsafe fn attach(&self, env_out: &mut JniEnv) -> jint {
        let vt = self.invoke_vt();
        let f: unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut c_void) -> jint =
            std::mem::transmute(*vt.add(I_ATTACH_CURRENT_THREAD));
        f(self.vm, env_out as *mut JniEnv as *mut *mut c_void, std::ptr::null_mut())
    }
}

// SAFETY: the JavaVM pointer is used only through JNI calls, which are safe
// to make from any thread once attached; `Runtime` lives behind the mutex.
unsafe impl Send for JavaVm {}

