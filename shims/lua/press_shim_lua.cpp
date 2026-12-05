// Lua Part 9 backend. One embedded lua_State per process, built with
// -fvisibility=hidden; only press_shim_lua() is exported.
//
// The shim speaks the ABI in runtime/press_shim.h / src/abi.rs. Lua reports
// errors by longjmp, so every call into the guest goes through lua_pcall;
// a guest error becomes a press error value, never a host crash.

#include "../../runtime/press_shim.h"

// Lua's headers do not wrap themselves in `extern "C"`, and this shim is
// compiled as C++ (`g++`), so without this the ABI symbols would be mangled
// (`luaL_newstate()` instead of `luaL_newstate`) and fail to link against
// liblua.
extern "C" {
#include <lua.h>
#include <lauxlib.h>
#include <lualib.h>
}

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>

namespace {

struct Runtime {
  lua_State *state = nullptr;
  bool attempted = false;
  bool ready = false;
};

Runtime &runtime() {
  static Runtime r;
  return r;
}

press_status fail(press_val *out, const char *message, press_status status) {
  const char *text = message ? message : "unknown foreign error";
  // press string payloads live for the process lifetime; copy before the
  // caller's temporary buffer goes away.
  if (out) *out = press_error(strdup(text));
  fprintf(stderr, "press lua shim: %s\n", text);
  return status;
}

press_status from_lua(press_val *out, lua_State *L, int index) {
  index = lua_absindex(L, index);
  switch (lua_type(L, index)) {
    case LUA_TNUMBER:
      if (out) *out = press_number(static_cast<double>(lua_tonumber(L, index)));
      return PRESS_STATUS_OK;
    case LUA_TBOOLEAN:
      if (out)
        *out = press_tagged(lua_toboolean(L, index) ? PRESS_TAG_BOOL_TRUE
                                                    : PRESS_TAG_BOOL_FALSE,
                            0);
      return PRESS_STATUS_OK;
    case LUA_TNIL:
    case LUA_TNONE:
      if (out) *out = press_tagged(PRESS_TAG_NULL, 0);
      return PRESS_STATUS_OK;
    case LUA_TSTRING: {
      size_t len = 0;
      const char *bytes = lua_tolstring(L, index, &len);
      char *copy = static_cast<char *>(malloc(len + 1));
      if (copy == nullptr) return PRESS_STATUS_ERR;
      if (len > 0 && bytes != nullptr) memcpy(copy, bytes, len);
      copy[len] = '\0';
      if (out) *out = press_string(copy);
      return PRESS_STATUS_OK;
    }
    default: {
      // Opaque guest object: a registry reference, addressed by index. Lua
      // owns the value for the process lifetime; `release()` drops the ref.
      lua_pushvalue(L, index);
      int ref = luaL_ref(L, LUA_REGISTRYINDEX);
      if (out) *out = press_tagged(PRESS_TAG_FOREIGN, static_cast<uint64_t>(ref));
      return PRESS_STATUS_OK;
    }
  }
}

// Push one argument value; always pushes exactly one slot.
void push_value(lua_State *L, press_val v) {
  if (press_is_number(v)) {
    lua_pushnumber(L, press_as_number(v));
    return;
  }
  switch (press_tag(v)) {
    case PRESS_TAG_NULL:
      lua_pushnil(L);
      return;
    case PRESS_TAG_BOOL_TRUE:
      lua_pushboolean(L, 1);
      return;
    case PRESS_TAG_BOOL_FALSE:
      lua_pushboolean(L, 0);
      return;
    case PRESS_TAG_STR: {
      const char *s = press_string_ptr(v);
      lua_pushstring(L, s ? s : "");
      return;
    }
    case PRESS_TAG_FOREIGN:
      lua_rawgeti(L, LUA_REGISTRYINDEX, static_cast<lua_Integer>(press_payload(v)));
      return;
    default:
      lua_pushnil(L);
      return;
  }
}

void configure_lua_paths() {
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

  const std::string tree = home + "/lua";
  std::string lua_path;
  std::string lua_cpath;
  for (const char *version : {"5.1", "5.2", "5.3", "5.4"}) {
    if (!lua_path.empty()) lua_path += ";";
    if (!lua_cpath.empty()) lua_cpath += ";";
    lua_path += tree + "/share/lua/" + version + "/?.lua;" + tree +
               "/share/lua/" + version + "/?/init.lua";
    lua_cpath += tree + "/lib/lua/" + version + "/?.so;" + tree +
                 "/lib/lua/" + version + "/loadall.so";
  }
  // A trailing double semicolon keeps Lua's built-in system search paths.
  lua_path += ";;";
  lua_cpath += ";;";
  setenv("LUA_PATH", lua_path.c_str(), 1);
  setenv("LUA_CPATH", lua_cpath.c_str(), 1);
}

press_status ensure_runtime(press_val *out) {
  Runtime &rt = runtime();
  if (rt.ready) return PRESS_STATUS_OK;
  if (rt.attempted) return fail(out, "Lua runtime initialization failed earlier", PRESS_STATUS_ERR);
  rt.attempted = true;

  configure_lua_paths();
  lua_State *L = luaL_newstate();
  if (L == nullptr) return fail(out, "luaL_newstate failed", PRESS_STATUS_ERR);
  luaL_openlibs(L);
  rt.state = L;

  static const char kBootstrap[] =
      "function inc(x) return x + 1 end\n"
      "function add(a, b) return a + b end\n"
      "function concat(a, b) return tostring(a) .. tostring(b) end\n"
      "function raise_error() error('press lua shim: intentional') end\n"
      "function eval_source(src)\n"
      "  local chunk, err = load(src)\n"
      "  if not chunk then error(err) end\n"
      "  return chunk()\n"
      "end\n";

  int top = lua_gettop(L);
  if (luaL_loadstring(L, kBootstrap) != LUA_OK || lua_pcall(L, 0, 0, 0) != LUA_OK) {
    const char *message = lua_tostring(L, -1);
    std::string text = message ? message : "Lua bootstrap failed";
    lua_settop(L, top);
    return fail(out, text.c_str(), PRESS_STATUS_ERR);
  }
  lua_settop(L, top);
  rt.ready = true;
  return PRESS_STATUS_OK;
}

press_status call_entry(const char *entry, const press_val *args, uint32_t argc,
                        press_val *out) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  press_status status = ensure_runtime(out);
  if (status != PRESS_STATUS_OK) return status;

  lua_State *L = runtime().state;
  int top = lua_gettop(L);

  lua_getglobal(L, entry);
  if (!lua_isfunction(L, -1)) {
    lua_settop(L, top);
    std::string text = std::string("not a Lua function: ") + entry;
    return fail(out, text.c_str(), PRESS_STATUS_ERR);
  }
  for (uint32_t i = 0; i < argc; ++i) push_value(L, args[i]);

  if (lua_pcall(L, static_cast<int>(argc), 1, 0) != LUA_OK) {
    const char *message = lua_tostring(L, -1);
    std::string text = message ? message : "Lua error";
    lua_settop(L, top);
    return fail(out, text.c_str(), PRESS_STATUS_THROW);
  }

  status = from_lua(out, L, -1);
  lua_settop(L, top);
  return status;
}

}  // namespace

extern "C" {

press_status press_shim_lua_init(void) { return ensure_runtime(nullptr); }

void press_shim_lua_fini(void) {
  // Process-lifetime interpreter (Part 5 decision): lua_close() is
  // deliberately not called at exit; handles are dropped through `release()`.
}

press_status press_shim_lua_inc(const press_val *args, uint32_t argc,
                                press_val *out) {
  return call_entry("inc", args, argc, out);
}

press_status press_shim_lua_add(const press_val *args, uint32_t argc,
                                press_val *out) {
  return call_entry("add", args, argc, out);
}

press_status press_shim_lua_concat(const press_val *args, uint32_t argc,
                                   press_val *out) {
  return call_entry("concat", args, argc, out);
}

press_status press_shim_lua_raise(const press_val *args, uint32_t argc,
                                  press_val *out) {
  return call_entry("raise_error", args, argc, out);
}

press_status press_shim_lua_eval(const press_val *args, uint32_t argc,
                                 press_val *out) {
  return call_entry("eval_source", args, argc, out);
}

press_status press_shim_lua_release(const press_val *args, uint32_t argc,
                                    press_val *out) {
  if (argc == 1 && press_tag(args[0]) == PRESS_TAG_FOREIGN) {
    uint64_t index = press_payload(args[0]);
    if (index != 0 && runtime().ready)
      luaL_unref(runtime().state, LUA_REGISTRYINDEX, static_cast<int>(index));
  }
  if (out) *out = press_tagged(PRESS_TAG_NULL, 0);
  return PRESS_STATUS_OK;
}

__attribute__((visibility("default"))) press_shim *press_shim_lua(void) {
  static const press_fn_entry functions[] = {
      {"add", press_shim_lua_add},
      {"concat", press_shim_lua_concat},
      {"eval", press_shim_lua_eval},
      {"inc", press_shim_lua_inc},
      {"raise", press_shim_lua_raise},
      {"release", press_shim_lua_release},
  };
  static press_shim descriptor = {
      "lua",
      sizeof(functions) / sizeof(functions[0]),
      functions,
      press_shim_lua_init,
      press_shim_lua_fini,
  };
  return &descriptor;
}

}  // extern "C"
