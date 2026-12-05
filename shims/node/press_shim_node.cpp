// Node/JS Part 9 backend. One embedded Node environment per process, built
// with -fvisibility=hidden; only press_shim_node() is exported.
//
// The shim speaks the ABI in runtime/press_shim.h / src/abi.rs. Every guest
// exception is caught and mapped onto a press error value, never a host crash.

#include "../../runtime/press_shim.h"

#include <node/libplatform/libplatform.h>
#include <node/node.h>
#include <v8.h>

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <string>
#include <vector>

namespace {

struct Runtime {
  std::shared_ptr<node::InitializationResult> init;
  std::unique_ptr<node::CommonEnvironmentSetup> setup;
  v8::Isolate *isolate = nullptr;
  std::vector<v8::Global<v8::Value>> handles;
  bool ready = false;
};

Runtime &runtime() {
  static Runtime r;
  return r;
}

press_val copy_string(const char *s) {
  if (s == nullptr) s = "";
  return press_string(strdup(s));
}

press_val from_v8(v8::Isolate *isolate, v8::Local<v8::Context> ctx,
                  v8::Local<v8::Value> value) {
  if (value.IsEmpty()) return press_tagged(PRESS_TAG_NULL, 0);
  if (value->IsNumber())
    return press_number(value->NumberValue(ctx).FromMaybe(0.0));
  if (value->IsBoolean())
    return press_tagged(value->BooleanValue(isolate) ? PRESS_TAG_BOOL_TRUE
                                                     : PRESS_TAG_BOOL_FALSE,
                        0);
  if (value->IsNull() || value->IsUndefined())
    return press_tagged(PRESS_TAG_NULL, 0);
  if (value->IsString()) {
    v8::String::Utf8Value text(isolate, value);
    return copy_string(*text);
  }
  // Opaque guest object: hand back an index into this shim's handle table.
  uint64_t index = static_cast<uint64_t>(runtime().handles.size()) + 1;
  runtime().handles.emplace_back(isolate, value);
  return press_tagged(PRESS_TAG_FOREIGN, index);
}

v8::Local<v8::Value> to_v8(v8::Isolate *isolate, press_val v) {
  if (press_is_number(v)) return v8::Number::New(isolate, press_as_number(v));
  switch (press_tag(v)) {
    case PRESS_TAG_NULL:
      return v8::Null(isolate);
    case PRESS_TAG_BOOL_TRUE:
      return v8::True(isolate);
    case PRESS_TAG_BOOL_FALSE:
      return v8::False(isolate);
    case PRESS_TAG_STR: {
      const char *s = press_string_ptr(v);
      return v8::String::NewFromUtf8(isolate, s ? s : "").ToLocalChecked();
    }
    case PRESS_TAG_FOREIGN: {
      uint64_t index = press_payload(v);
      if (index != 0 && index <= runtime().handles.size())
        return runtime().handles[index - 1].Get(isolate);
      return v8::Undefined(isolate);
    }
    default:
      return v8::Undefined(isolate);
  }
}

press_status fail(press_val *out, const char *message, press_status status) {
  const char *text = message ? message : "unknown foreign error";
  // press string payloads live for the process lifetime; copy before the
  // caller's temporary std::string (or exception text) goes away.
  if (out) *out = press_error(strdup(text));
  fprintf(stderr, "press node shim: %s\n", text);
  return status;
}

press_status report_exception(press_val *out, v8::Isolate *isolate,
                              v8::Local<v8::Context> ctx,
                              v8::TryCatch &try_catch) {
  v8::Local<v8::Value> exception = try_catch.Exception();
  v8::Local<v8::String> text;
  std::string message = "JavaScript exception";
  if (exception->ToString(ctx).ToLocal(&text)) {
    v8::String::Utf8Value utf8(isolate, text);
    if (*utf8) message = *utf8;
  }
  try_catch.Reset();
  return fail(out, message.c_str(), PRESS_STATUS_THROW);
}

std::string rho_home() {
  if (const char *configured = getenv("PRESS_RHO_HOME")) {
    if (*configured) return configured;
  }
#ifdef PRESS_RHO_HOME_DEFAULT
  if (*PRESS_RHO_HOME_DEFAULT) return PRESS_RHO_HOME_DEFAULT;
#endif
  if (const char *home = getenv("HOME")) {
    if (*home) return std::string(home) + "/.rho";
  }
  return ".rho";
}

void configure_node_path() {
  const std::string home = rho_home();
  std::string path = home + "/javascript/node_modules:" +
                      home + "/typescript/node_modules";
  if (const char *existing = getenv("NODE_PATH")) {
    if (*existing) path += ":" + std::string(existing);
  }
  setenv("NODE_PATH", path.c_str(), 1);
}

press_status ensure_runtime(press_val *out) {
  Runtime &rt = runtime();
  if (rt.ready) return PRESS_STATUS_OK;

  configure_node_path();
  std::vector<std::string> args = {"press"};
  rt.init = node::InitializeOncePerProcess(args);
  if (rt.init->early_return() != 0) {
    std::string message = "Node initialization failed";
    for (const auto &e : rt.init->errors()) {
      message += ": ";
      message += e;
    }
    rt.init.reset();
    return fail(out, message.c_str(), PRESS_STATUS_ERR);
  }

  std::vector<std::string> errors;
  rt.setup = node::CommonEnvironmentSetup::Create(
      rt.init->platform(), &errors, rt.init->args(), rt.init->exec_args());
  if (!rt.setup) {
    std::string message = "Node environment setup failed";
    for (const auto &e : errors) {
      message += ": ";
      message += e;
    }
    rt.setup.reset();
    rt.init.reset();
    return fail(out, message.c_str(), PRESS_STATUS_ERR);
  }
  rt.isolate = rt.setup->isolate();

  // The call implementations look these globals up by name; defining them
  // once here keeps the C side small and makes JS exceptions easy to catch.
  static const char kBootstrap[] =
      "function inc(x) { return x + 1; }"
      "function add(a, b) { return a + b; }"
      "function concat(a, b) { return String(a) + String(b); }"
      "function raise() { throw new Error('press node shim: intentional'); }"
      "function pressEval(src) { return (0, eval)(src); }";
  {
    v8::Locker locker(rt.isolate);
    v8::Isolate::Scope isolate_scope(rt.isolate);
    v8::HandleScope handles(rt.isolate);
    v8::Local<v8::Context> ctx = rt.setup->context();
    v8::Context::Scope context_scope(ctx);
    v8::TryCatch try_catch(rt.isolate);
    v8::Local<v8::String> source =
        v8::String::NewFromUtf8(rt.isolate, kBootstrap).ToLocalChecked();
    v8::Local<v8::Script> script;
    if (!v8::Script::Compile(ctx, source).ToLocal(&script)) {
      return report_exception(out, rt.isolate, ctx, try_catch);
    }
    if (script->Run(ctx).IsEmpty())
      return report_exception(out, rt.isolate, ctx, try_catch);
  }
  rt.ready = true;
  return PRESS_STATUS_OK;
}

press_status call_global(const char *name, const press_val *args, uint32_t argc,
                         press_val *out) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  press_status status = ensure_runtime(out);
  if (status != PRESS_STATUS_OK) return status;

  Runtime &rt = runtime();
  v8::Isolate *isolate = rt.isolate;
  v8::Locker locker(isolate);
  v8::Isolate::Scope isolate_scope(isolate);
  v8::HandleScope handles(isolate);
  v8::Local<v8::Context> ctx = rt.setup->context();
  v8::Context::Scope context_scope(ctx);
  v8::TryCatch try_catch(isolate);

  try {
    v8::Local<v8::Value> lookup;
    v8::Local<v8::String> key =
        v8::String::NewFromUtf8(isolate, name).ToLocalChecked();
    if (!ctx->Global()->Get(ctx, key).ToLocal(&lookup)) {
      return report_exception(out, isolate, ctx, try_catch);
    }
    if (!lookup->IsFunction()) {
      std::string message = std::string("not a JavaScript function: ") + name;
      return fail(out, message.c_str(), PRESS_STATUS_ERR);
    }
    std::vector<v8::Local<v8::Value>> argv;
    argv.reserve(argc);
    for (uint32_t i = 0; i < argc; ++i) argv.push_back(to_v8(isolate, args[i]));
    v8::Local<v8::Value> result;
    if (!v8::Local<v8::Function>::Cast(lookup)
             ->Call(ctx, ctx->Global(), static_cast<int>(argc), argv.data())
             .ToLocal(&result)) {
      return report_exception(out, isolate, ctx, try_catch);
    }
    if (try_catch.HasCaught())
      return report_exception(out, isolate, ctx, try_catch);
    *out = from_v8(isolate, ctx, result);
    return PRESS_STATUS_OK;
  } catch (const std::exception &e) {
    return fail(out, e.what(), PRESS_STATUS_ERR);
  } catch (...) {
    return fail(out, "unknown C++ exception in node shim", PRESS_STATUS_ERR);
  }
}

}  // namespace

extern "C" {

press_status press_shim_node_init(void) { return ensure_runtime(nullptr); }
void press_shim_node_fini(void) {
  // Process-lifetime runtime (Part 5 decision): teardown is deliberately a
  // no-op. Tearing down V8/Node here crashes at exit with the distro libnode;
  // releasing handles explicitly is available through `release()` below.
}

press_status press_shim_node_inc(const press_val *args, uint32_t argc,
                                 press_val *out) {
  return call_global("inc", args, argc, out);
}
press_status press_shim_node_add(const press_val *args, uint32_t argc,
                                 press_val *out) {
  return call_global("add", args, argc, out);
}
press_status press_shim_node_concat(const press_val *args, uint32_t argc,
                                    press_val *out) {
  return call_global("concat", args, argc, out);
}
press_status press_shim_node_raise(const press_val *args, uint32_t argc,
                                   press_val *out) {
  return call_global("raise", args, argc, out);
}
press_status press_shim_node_eval(const press_val *args, uint32_t argc,
                                  press_val *out) {
  return call_global("pressEval", args, argc, out);
}
press_status press_shim_node_release(const press_val *args, uint32_t argc,
                                     press_val *out) {
  if (argc == 1 && press_tag(args[0]) == PRESS_TAG_FOREIGN) {
    uint64_t index = press_payload(args[0]);
    if (index != 0 && index <= runtime().handles.size())
      runtime().handles[index - 1].Reset();
  }
  if (out) *out = press_tagged(PRESS_TAG_NULL, 0);
  return PRESS_STATUS_OK;
}

__attribute__((visibility("default"))) press_shim *press_shim_node(void) {
  static const press_fn_entry functions[] = {
      {"add", press_shim_node_add},
      {"concat", press_shim_node_concat},
      {"eval", press_shim_node_eval},
      {"inc", press_shim_node_inc},
      {"raise", press_shim_node_raise},
      {"release", press_shim_node_release},
  };
  static press_shim descriptor = {
      "javascript",
      sizeof(functions) / sizeof(functions[0]),
      functions,
      press_shim_node_init,
      press_shim_node_fini,
  };
  return &descriptor;
}

}  // extern "C"
