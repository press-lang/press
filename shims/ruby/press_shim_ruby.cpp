// Ruby Part 9 backend. One embedded MRI runtime per process, built with
// -fvisibility=hidden; only press_shim_ruby() is exported.
//
// The shim speaks the ABI in runtime/press_shim.h / src/abi.rs. Every Ruby
// exception is caught with rb_protect and mapped onto a press error value,
// never a host crash. Ruby longjmps out of a raised exception, so every call
// into the guest goes through rb_protect.

#include "../../runtime/press_shim.h"

#include <ruby.h>

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <string>
#include <vector>

namespace {

struct Runtime {
  VALUE module = Qnil;
  bool attempted = false;
  bool ready = false;
  // Opaque guest objects are process-lifetime values registered with the Ruby
  // GC, addressed by index. std::deque keeps element addresses stable across
  // push_back so rb_gc_register_address() stays valid.
  std::deque<VALUE> handles;
};

Runtime &runtime() {
  static Runtime r;
  return r;
}

VALUE to_ruby(press_val v) {
  if (press_is_number(v)) return rb_float_new(press_as_number(v));
  switch (press_tag(v)) {
    case PRESS_TAG_NULL:
      return Qnil;
    case PRESS_TAG_BOOL_TRUE:
      return Qtrue;
    case PRESS_TAG_BOOL_FALSE:
      return Qfalse;
    case PRESS_TAG_STR: {
      const char *s = press_string_ptr(v);
      return rb_str_new_cstr(s ? s : "");
    }
    case PRESS_TAG_FOREIGN: {
      uint64_t index = press_payload(v);
      Runtime &rt = runtime();
      if (index != 0 && index <= rt.handles.size()) return rt.handles[index - 1];
      return Qnil;
    }
    default:
      return Qnil;
  }
}

press_status from_ruby(press_val *out, VALUE value) {
  if (NIL_P(value)) {
    if (out) *out = press_tagged(PRESS_TAG_NULL, 0);
    return PRESS_STATUS_OK;
  }
  if (rb_type_p(value, T_FLOAT) || rb_type_p(value, T_FIXNUM) ||
      rb_type_p(value, T_BIGNUM) || rb_type_p(value, T_RATIONAL)) {
    if (out) *out = press_number(NUM2DBL(value));
    return PRESS_STATUS_OK;
  }
  if (rb_type_p(value, T_TRUE)) {
    if (out) *out = press_tagged(PRESS_TAG_BOOL_TRUE, 0);
    return PRESS_STATUS_OK;
  }
  if (rb_type_p(value, T_FALSE)) {
    if (out) *out = press_tagged(PRESS_TAG_BOOL_FALSE, 0);
    return PRESS_STATUS_OK;
  }
  if (rb_type_p(value, T_STRING)) {
    const char *bytes = RSTRING_PTR(value);
    long len = RSTRING_LEN(value);
    char *copy = static_cast<char *>(malloc(static_cast<size_t>(len) + 1));
    if (copy == nullptr) return PRESS_STATUS_ERR;
    if (len > 0 && bytes != nullptr) memcpy(copy, bytes, static_cast<size_t>(len));
    copy[static_cast<size_t>(len)] = '\0';
    if (out) *out = press_string(copy);
    return PRESS_STATUS_OK;
  }

  // Opaque guest object: process-lifetime handle, GC-registered.
  Runtime &rt = runtime();
  rt.handles.push_back(value);
  VALUE *slot = &rt.handles.back();
  rb_gc_register_address(slot);
  if (out) *out = press_tagged(PRESS_TAG_FOREIGN, rt.handles.size());
  return PRESS_STATUS_OK;
}

press_status fail(press_val *out, const char *message, press_status status) {
  const char *text = message ? message : "unknown foreign error";
  // press string payloads live for the process lifetime; copy before the
  // caller's temporary std::string goes away.
  if (out) *out = press_error(strdup(text));
  fprintf(stderr, "press ruby shim: %s\n", text);
  return status;
}

// rb_errinfo() must be read inside a protected region: #to_s can raise again
// when the exception object is a BasicObject or has a broken to_s.
VALUE errinfo_to_string(VALUE) {
  VALUE error = rb_errinfo();
  if (NIL_P(error)) return rb_str_new_cstr("Ruby exception");
  return rb_obj_as_string(error);
}

press_status report_exception(press_val *out) {
  int state = 0;
  VALUE message = rb_protect(errinfo_to_string, Qnil, &state);
  std::string text = "Ruby exception";
  if (state == 0 && !NIL_P(message)) text = StringValueCStr(message);
  rb_set_errinfo(Qnil);
  return fail(out, text.c_str(), PRESS_STATUS_THROW);
}

void configure_gem_paths() {
  std::string home;
  if (const char *configured = getenv("PRESS_RHO_HOME")) {
    if (*configured) home = configured;
  }
#ifdef PRESS_RHO_HOME_DEFAULT
  if (home.empty()) home = PRESS_RHO_HOME_DEFAULT;
#endif
  if (home.empty()) {
    if (const char *user_home = getenv("HOME")) {
      if (*user_home) home = std::string(user_home) + "/.rho";
    }
  }
  if (home.empty()) home = ".rho";

  const std::string gems = home + "/ruby";
  setenv("GEM_HOME", gems.c_str(), 1);
  std::string gem_path = gems;
  if (const char *existing = getenv("GEM_PATH")) {
    if (*existing) gem_path += ":" + std::string(existing);
  }
  setenv("GEM_PATH", gem_path.c_str(), 1);
}

press_status ensure_runtime(press_val *out) {
  Runtime &rt = runtime();
  if (rt.ready) return PRESS_STATUS_OK;
  if (rt.attempted) return fail(out, "Ruby runtime initialization failed earlier", PRESS_STATUS_ERR);
  rt.attempted = true;

  configure_gem_paths();

  // ruby_init() is the documented embedding entry point; it returns with the
  // interpreter ready and no script loaded. ruby_init_loadpath() makes the
  // guest's require path match a normal Ruby process.
  ruby_init();
  ruby_init_loadpath();

  static const char kBootstrap[] =
      "module PressShim\n"
      "  module_function\n"
      "  def inc(x); x + 1; end\n"
      "  def add(a, b); a + b; end\n"
      "  def concat(a, b); String(a) + String(b); end\n"
      "  def raise_error; raise 'press ruby shim: intentional'; end\n"
      "  def eval_source(src); eval(src); end\n"
      "end\n";

  int state = 0;
  rb_eval_string_protect(kBootstrap, &state);
  if (state != 0) return report_exception(out);

  rt.module = rb_const_get(rb_cObject, rb_intern("PressShim"));
  if (NIL_P(rt.module)) return fail(out, "PressShim bootstrap module is missing", PRESS_STATUS_ERR);
  rt.ready = true;
  return PRESS_STATUS_OK;
}

struct CallArgs {
  VALUE receiver;
  ID id;
  int argc;
  VALUE *argv;
};

VALUE call_body(VALUE data) {
  CallArgs *call = reinterpret_cast<CallArgs *>(data);
  return rb_funcallv(call->receiver, call->id, call->argc, call->argv);
}

press_status call_entry(const char *entry, const press_val *args, uint32_t argc,
                        press_val *out) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  press_status status = ensure_runtime(out);
  if (status != PRESS_STATUS_OK) return status;

  Runtime &rt = runtime();
  ID id = rb_intern(entry);

  // Argument conversion runs before the protected call: these are all
  // non-raising constructors (a number, a string, a literal, a handle).
  std::vector<VALUE> argv;
  argv.reserve(argc);
  for (uint32_t i = 0; i < argc; ++i) argv.push_back(to_ruby(args[i]));

  CallArgs call{rt.module, id, static_cast<int>(argv.size()), argv.data()};
  int state = 0;
  VALUE result = rb_protect(call_body, reinterpret_cast<VALUE>(&call), &state);
  if (state != 0) return report_exception(out);
  return from_ruby(out, result);
}

}  // namespace

extern "C" {

press_status press_shim_ruby_init(void) { return ensure_runtime(nullptr); }

void press_shim_ruby_fini(void) {
  // Process-lifetime interpreter (Part 5 decision): ruby_cleanup() runs
  // atexit handlers and is unsafe when other runtimes are linked into the
  // same binary. Individual handles are released through `release()`.
}

press_status press_shim_ruby_inc(const press_val *args, uint32_t argc,
                                 press_val *out) {
  return call_entry("inc", args, argc, out);
}

press_status press_shim_ruby_add(const press_val *args, uint32_t argc,
                                 press_val *out) {
  return call_entry("add", args, argc, out);
}

press_status press_shim_ruby_concat(const press_val *args, uint32_t argc,
                                    press_val *out) {
  return call_entry("concat", args, argc, out);
}

press_status press_shim_ruby_raise(const press_val *args, uint32_t argc,
                                   press_val *out) {
  return call_entry("raise_error", args, argc, out);
}

press_status press_shim_ruby_eval(const press_val *args, uint32_t argc,
                                  press_val *out) {
  return call_entry("eval_source", args, argc, out);
}

press_status press_shim_ruby_release(const press_val *args, uint32_t argc,
                                     press_val *out) {
  if (argc == 1 && press_tag(args[0]) == PRESS_TAG_FOREIGN) {
    uint64_t index = press_payload(args[0]);
    Runtime &rt = runtime();
    if (index != 0 && index <= rt.handles.size() && !NIL_P(rt.handles[index - 1])) {
      rb_gc_unregister_address(&rt.handles[index - 1]);
      rt.handles[index - 1] = Qnil;
    }
  }
  if (out) *out = press_tagged(PRESS_TAG_NULL, 0);
  return PRESS_STATUS_OK;
}

__attribute__((visibility("default"))) press_shim *press_shim_ruby(void) {
  static const press_fn_entry functions[] = {
      {"add", press_shim_ruby_add},
      {"concat", press_shim_ruby_concat},
      {"eval", press_shim_ruby_eval},
      {"inc", press_shim_ruby_inc},
      {"raise", press_shim_ruby_raise},
      {"release", press_shim_ruby_release},
  };
  static press_shim descriptor = {
      "ruby",
      sizeof(functions) / sizeof(functions[0]),
      functions,
      press_shim_ruby_init,
      press_shim_ruby_fini,
  };
  return &descriptor;
}

}  // extern "C"
