// JVM Part 9 backend. One embedded Java VM per process, shared by the Java
// and Kotlin registry entries. Built with -fvisibility=hidden; only
// press_shim_java() is exported.
//
// The shim speaks the ABI in runtime/press_shim.h / src/abi.rs. Every JNI
// exception is caught and mapped onto a press error value, never a host crash.

#include "../../runtime/press_shim.h"

#include <jni.h>

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

namespace {

struct Runtime {
  JavaVM *vm = nullptr;
  JNIEnv *env = nullptr;
  bool attempted = false;
  bool ready = false;

  // Cached global refs: local refs from `ensure_runtime` die with its frame.
  jclass double_cls = nullptr;
  jclass string_cls = nullptr;
  jclass number_cls = nullptr;
  jclass boolean_cls = nullptr;
  jclass throwable_cls = nullptr;
  jclass runtime_exception_cls = nullptr;

  jmethodID double_sum = nullptr;
  jmethodID double_valueof = nullptr;
  jmethodID string_valueof = nullptr;
  jmethodID string_concat = nullptr;
  jmethodID number_double = nullptr;
  jmethodID boolean_valueof = nullptr;
  jmethodID boolean_value = nullptr;
  jmethodID throwable_tostring = nullptr;

  // Opaque Java objects are process-lifetime global refs, addressed by index.
  std::vector<jobject> handles;
};

Runtime &runtime() {
  static Runtime r;
  return r;
}

press_status fail(press_val *out, const char *message, press_status status) {
  const char *text = message ? message : "unknown foreign error";
  // press string payloads live for the process lifetime; copy before the
  // caller's temporary std::string goes away.
  if (out) *out = press_error(strdup(text));
  fprintf(stderr, "press JVM shim: %s\n", text);
  return status;
}

jclass global_class(JNIEnv *env, const char *name) {
  jclass local = env->FindClass(name);
  if (local == nullptr || env->ExceptionCheck()) {
    if (env->ExceptionCheck()) env->ExceptionClear();
    return nullptr;
  }
  jclass global = static_cast<jclass>(env->NewGlobalRef(local));
  env->DeleteLocalRef(local);
  return global;
}

std::string exception_message(JNIEnv *env) {
  jthrowable error = env->ExceptionOccurred();
  if (error == nullptr) return "Java exception";
  env->ExceptionClear();

  std::string message = "Java exception";
  Runtime &rt = runtime();
  if (rt.throwable_tostring != nullptr) {
    jstring text = static_cast<jstring>(env->CallObjectMethod(error, rt.throwable_tostring));
    if (text != nullptr && !env->ExceptionCheck()) {
      const char *chars = env->GetStringUTFChars(text, nullptr);
      if (chars != nullptr) {
        message = chars;
        env->ReleaseStringUTFChars(text, chars);
      }
      env->DeleteLocalRef(text);
    }
  }
  if (env->ExceptionCheck()) env->ExceptionClear();
  env->DeleteLocalRef(error);
  return message;
}

press_status report_exception(press_val *out, JNIEnv *env) {
  std::string message = exception_message(env);
  return fail(out, message.c_str(), PRESS_STATUS_THROW);
}

press_status ensure_runtime(press_val *out) {
  Runtime &rt = runtime();
  if (rt.ready) return PRESS_STATUS_OK;
  if (rt.attempted) return fail(out, "Java VM initialization failed earlier", PRESS_STATUS_ERR);
  rt.attempted = true;

  JavaVMInitArgs args{};
  args.version = JNI_VERSION_1_8;
  args.nOptions = 0;
  args.options = nullptr;
  args.ignoreUnrecognized = JNI_FALSE;
  jint rc = JNI_CreateJavaVM(&rt.vm, reinterpret_cast<void **>(&rt.env), &args);
  if (rc != JNI_OK) {
    rt.vm = nullptr;
    rt.env = nullptr;
    return fail(out, "JNI_CreateJavaVM failed", PRESS_STATUS_ERR);
  }

  JNIEnv *env = rt.env;
  rt.double_cls = global_class(env, "java/lang/Double");
  rt.string_cls = global_class(env, "java/lang/String");
  rt.number_cls = global_class(env, "java/lang/Number");
  rt.boolean_cls = global_class(env, "java/lang/Boolean");
  rt.throwable_cls = global_class(env, "java/lang/Throwable");
  rt.runtime_exception_cls = global_class(env, "java/lang/RuntimeException");
  if (rt.double_cls == nullptr || rt.string_cls == nullptr ||
      rt.number_cls == nullptr || rt.boolean_cls == nullptr ||
      rt.throwable_cls == nullptr || rt.runtime_exception_cls == nullptr) {
    return fail(out, "required JDK classes are unavailable", PRESS_STATUS_ERR);
  }

  rt.double_sum = env->GetStaticMethodID(rt.double_cls, "sum", "(DD)D");
  rt.double_valueof =
      env->GetStaticMethodID(rt.double_cls, "valueOf", "(D)Ljava/lang/Double;");
  rt.string_valueof =
      env->GetStaticMethodID(rt.string_cls, "valueOf", "(Ljava/lang/Object;)Ljava/lang/String;");
  rt.string_concat = env->GetMethodID(rt.string_cls, "concat", "(Ljava/lang/String;)Ljava/lang/String;");
  rt.number_double = env->GetMethodID(rt.number_cls, "doubleValue", "()D");
  rt.boolean_valueof =
      env->GetStaticMethodID(rt.boolean_cls, "valueOf", "(Z)Ljava/lang/Boolean;");
  rt.boolean_value = env->GetMethodID(rt.boolean_cls, "booleanValue", "()Z");
  rt.throwable_tostring = env->GetMethodID(rt.throwable_cls, "toString", "()Ljava/lang/String;");
  if (env->ExceptionCheck()) {
    std::string message = exception_message(env);
    return fail(out, message.c_str(), PRESS_STATUS_ERR);
  }
  if (rt.double_sum == nullptr || rt.double_valueof == nullptr ||
      rt.string_valueof == nullptr || rt.string_concat == nullptr ||
      rt.number_double == nullptr || rt.boolean_valueof == nullptr ||
      rt.boolean_value == nullptr || rt.throwable_tostring == nullptr) {
    return fail(out, "required JDK methods are unavailable", PRESS_STATUS_ERR);
  }

  rt.ready = true;
  return PRESS_STATUS_OK;
}

JNIEnv *jni_env() {
  Runtime &rt = runtime();
  if (rt.vm == nullptr) return nullptr;
  if (rt.vm->GetEnv(reinterpret_cast<void **>(&rt.env), JNI_VERSION_1_8) == JNI_EDETACHED) {
    if (rt.vm->AttachCurrentThread(reinterpret_cast<void **>(&rt.env), nullptr) != JNI_OK)
      return nullptr;
  }
  return rt.env;
}

jobject to_java(JNIEnv *env, press_val v) {
  if (press_is_number(v))
    return env->CallStaticObjectMethod(runtime().double_cls, runtime().double_valueof,
                                       press_as_number(v));
  switch (press_tag(v)) {
    case PRESS_TAG_STR: {
      const char *s = press_string_ptr(v);
      return env->NewStringUTF(s ? s : "");
    }
    case PRESS_TAG_BOOL_TRUE:
      return env->CallStaticObjectMethod(runtime().boolean_cls, runtime().boolean_valueof,
                                         JNI_TRUE);
    case PRESS_TAG_BOOL_FALSE:
      return env->CallStaticObjectMethod(runtime().boolean_cls, runtime().boolean_valueof,
                                         JNI_FALSE);
    default:
      // Maps to Java null for String.valueOf(null).
      return nullptr;
  }
}

press_status from_java(press_val *out, JNIEnv *env, jobject value) {
  if (value == nullptr) {
    if (out) *out = press_tagged(PRESS_TAG_NULL, 0);
    return PRESS_STATUS_OK;
  }
  Runtime &rt = runtime();
  if (env->IsInstanceOf(value, rt.number_cls)) {
    jdouble d = env->CallDoubleMethod(value, rt.number_double);
    if (env->ExceptionCheck()) return report_exception(out, env);
    if (out) *out = press_number(static_cast<double>(d));
    return PRESS_STATUS_OK;
  }
  if (env->IsInstanceOf(value, rt.boolean_cls)) {
    jboolean b = env->CallBooleanMethod(value, rt.boolean_value);
    if (env->ExceptionCheck()) return report_exception(out, env);
    if (out)
      *out = press_tagged(b == JNI_TRUE ? PRESS_TAG_BOOL_TRUE : PRESS_TAG_BOOL_FALSE, 0);
    return PRESS_STATUS_OK;
  }
  if (env->IsInstanceOf(value, rt.string_cls)) {
    const char *chars = env->GetStringUTFChars(static_cast<jstring>(value), nullptr);
    if (chars == nullptr) return report_exception(out, env);
    std::string copy(chars);
    env->ReleaseStringUTFChars(static_cast<jstring>(value), chars);
    if (out) *out = press_string(strdup(copy.c_str()));
    return PRESS_STATUS_OK;
  }

  // Opaque guest object: process-lifetime global ref, addressed by index.
  jobject global = env->NewGlobalRef(value);
  if (global == nullptr) return fail(out, "could not retain Java object", PRESS_STATUS_ERR);
  uint64_t index = static_cast<uint64_t>(rt.handles.size()) + 1;
  rt.handles.push_back(global);
  if (out) *out = press_tagged(PRESS_TAG_FOREIGN, index);
  return PRESS_STATUS_OK;
}

press_status call_numeric(const char *name, const press_val *args, uint32_t argc,
                          press_val *out) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  press_status status = ensure_runtime(out);
  if (status != PRESS_STATUS_OK) return status;
  JNIEnv *env = jni_env();
  if (env == nullptr) return fail(out, "Java VM is not attached", PRESS_STATUS_ERR);

  jdouble a = 0.0;
  jdouble b = 0.0;
  if (argc == 1 && press_is_number(args[0])) {
    b = 1.0;
    a = press_as_number(args[0]);
  } else if (argc == 2 && press_is_number(args[0]) && press_is_number(args[1])) {
    a = press_as_number(args[0]);
    b = press_as_number(args[1]);
  } else {
    return fail(out, name, PRESS_STATUS_ERR);
  }

  Runtime &rt = runtime();
  jdouble result = env->CallStaticDoubleMethod(rt.double_cls, rt.double_sum, a, b);
  if (env->ExceptionCheck()) return report_exception(out, env);
  *out = press_number(static_cast<double>(result));
  return PRESS_STATUS_OK;
}

}  // namespace

extern "C" {

press_status press_shim_java_init(void) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  return ensure_runtime(&ignored);
}

void press_shim_java_fini(void) {
  // Process-lifetime VM (Part 5 decision): DestroyJavaVM is deliberately not
  // called. JNI permits one VM per process and teardown at exit is unsafe when
  // other runtimes are linked into the same binary.
}

press_status press_shim_java_inc(const press_val *args, uint32_t argc, press_val *out) {
  return call_numeric("inc expects one number", args, argc, out);
}

press_status press_shim_java_add(const press_val *args, uint32_t argc, press_val *out) {
  return call_numeric("add expects two numbers", args, argc, out);
}

press_status press_shim_java_concat(const press_val *args, uint32_t argc, press_val *out) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  press_status status = ensure_runtime(out);
  if (status != PRESS_STATUS_OK) return status;
  JNIEnv *env = jni_env();
  if (env == nullptr) return fail(out, "Java VM is not attached", PRESS_STATUS_ERR);
  if (argc != 2) return fail(out, "concat expects two values", PRESS_STATUS_ERR);

  Runtime &rt = runtime();
  jobject a = to_java(env, args[0]);
  jobject b = to_java(env, args[1]);
  jstring sa = static_cast<jstring>(
      env->CallStaticObjectMethod(rt.string_cls, rt.string_valueof, a));
  if (env->ExceptionCheck()) {
    if (sa) env->DeleteLocalRef(sa);
    if (a) env->DeleteLocalRef(a);
    if (b) env->DeleteLocalRef(b);
    return report_exception(out, env);
  }
  jstring sb = static_cast<jstring>(
      env->CallStaticObjectMethod(rt.string_cls, rt.string_valueof, b));
  if (env->ExceptionCheck()) {
    if (sa) env->DeleteLocalRef(sa);
    if (sb) env->DeleteLocalRef(sb);
    if (a) env->DeleteLocalRef(a);
    if (b) env->DeleteLocalRef(b);
    return report_exception(out, env);
  }
  jstring joined = static_cast<jstring>(env->CallObjectMethod(sa, rt.string_concat, sb));
  if (env->ExceptionCheck()) {
    if (joined) env->DeleteLocalRef(joined);
    if (sa) env->DeleteLocalRef(sa);
    if (sb) env->DeleteLocalRef(sb);
    if (a) env->DeleteLocalRef(a);
    if (b) env->DeleteLocalRef(b);
    return report_exception(out, env);
  }
  status = from_java(out, env, joined);
  if (joined) env->DeleteLocalRef(joined);
  if (sa) env->DeleteLocalRef(sa);
  if (sb) env->DeleteLocalRef(sb);
  if (a) env->DeleteLocalRef(a);
  if (b) env->DeleteLocalRef(b);
  return status;
}

press_status press_shim_java_raise(const press_val *args, uint32_t argc, press_val *out) {
  (void)args;
  (void)argc;
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  press_status status = ensure_runtime(out);
  if (status != PRESS_STATUS_OK) return status;
  JNIEnv *env = jni_env();
  if (env == nullptr) return fail(out, "Java VM is not attached", PRESS_STATUS_ERR);
  env->ThrowNew(runtime().runtime_exception_cls, "press JVM shim: intentional");
  return report_exception(out, env);
}

press_status press_shim_java_release(const press_val *args, uint32_t argc, press_val *out) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  if (argc == 1 && press_tag(args[0]) == PRESS_TAG_FOREIGN) {
    uint64_t index = press_payload(args[0]);
    Runtime &rt = runtime();
    if (index != 0 && index <= rt.handles.size() && rt.handles[index - 1] != nullptr) {
      if (JNIEnv *env = jni_env()) env->DeleteGlobalRef(rt.handles[index - 1]);
      rt.handles[index - 1] = nullptr;
    }
  }
  *out = press_tagged(PRESS_TAG_NULL, 0);
  return PRESS_STATUS_OK;
}

__attribute__((visibility("default"))) press_shim *press_shim_java(void) {
  static const press_fn_entry functions[] = {
      {"add", press_shim_java_add},
      {"concat", press_shim_java_concat},
      {"inc", press_shim_java_inc},
      {"raise", press_shim_java_raise},
      {"release", press_shim_java_release},
  };
  static press_shim descriptor = {
      "java",
      sizeof(functions) / sizeof(functions[0]),
      functions,
      press_shim_java_init,
      press_shim_java_fini,
  };
  return &descriptor;
}

}  // extern "C"
