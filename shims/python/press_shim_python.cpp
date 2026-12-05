// Python Part 9 backend. One long-lived `python3` child per process, spoken to
// over a tagged binary protocol on a pair of pipes.
//
// Why a child and not an embedded CPython: the ABI (runtime/press_shim.h) only
// needs the six dispatch functions, and linking `libpython` requires the
// interpreter's development headers at build time. A persistent child keeps
// the same "one runtime per family per process, never a per-call spawn" rule
// (Part 9) while staying buildable on hosts that ship `python3` without
// `Python.h` — the same escape hatch the persistent-worker shim provides for
// runtimes that cannot be embedded.
//
// The bootstrap below implements inc/add/concat/raise/eval/release inside the
// child; every guest exception is caught there and returned as a
// PRESS_STATUS_THROW response, so a Python traceback never becomes a host
// segfault.
//
// Built with -fvisibility=hidden; only press_shim_python() is exported.

#include "../../runtime/press_shim.h"

#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#include <signal.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef __linux__
#include <sys/prctl.h>
#endif

namespace {

// Bootstrap run by the child. It reads requests from stdin and writes
// responses to stdout, both as raw bytes; no other output is allowed on fd 1.
constexpr const char *kBootstrap = R"PY(
import struct
import sys

inp = sys.stdin.buffer
out = sys.stdout.buffer
objects = []


def read_exact(n):
    chunks = []
    while n > 0:
        chunk = inp.read(n)
        if not chunk:
            raise EOFError
        chunks.append(chunk)
        n -= len(chunk)
    return b"".join(chunks)


def read_u32():
    return struct.unpack("<I", read_exact(4))[0]


def read_tagged():
    tag = read_exact(1)[0]
    if tag in (0, 1, 2):
        return None if tag == 0 else (tag == 1)
    if tag == 3:
        return struct.unpack("<d", read_exact(8))[0]
    if tag in (4, 6):
        size = read_u32()
        return read_exact(size).decode("utf-8", "replace")
    if tag == 5:
        index = struct.unpack("<Q", read_exact(8))[0]
        if 0 < index <= len(objects):
            return objects[index - 1]
        return None
    raise ValueError("unknown argument tag %d" % tag)


def tagged_bytes(value, error=False):
    if error:
        data = str(value).encode("utf-8")
        return b"\x06" + struct.pack("<I", len(data)) + data
    if value is None:
        return b"\x00"
    if value is True:
        return b"\x01"
    if value is False:
        return b"\x02"
    if isinstance(value, (int, float)):
        return b"\x03" + struct.pack("<d", float(value))
    if isinstance(value, str):
        data = value.encode("utf-8")
        return b"\x04" + struct.pack("<I", len(data)) + data
    objects.append(value)
    return b"\x05" + struct.pack("<Q", len(objects))


def inc(x):
    return x + 1


def add(a, b):
    return a + b


def concat(a, b):
    return str(a) + str(b)


def py_print(*args):
    # stdout carries the protocol, so log output goes to stderr.
    print(*args, file=sys.stderr, flush=True)
    return None


def raise_intentional():
    raise RuntimeError("press python shim: intentional")


def press_eval(source):
    return eval(source, {})


def release(value):
    # A handle round-trips back to its object, so release drops the first
    # table entry that is that exact object.
    for index, held in enumerate(objects):
        if held is value:
            objects[index] = None
            break
    return None


FUNCTIONS = {
    "inc": inc,
    "add": add,
    "concat": concat,
    "print": py_print,
    "raise": raise_intentional,
    "eval": press_eval,
    "release": release,
}

while True:
    try:
        name_size = read_u32()
    except EOFError:
        break
    name = read_exact(name_size).decode("utf-8", "replace")
    argc = read_u32()
    args = [read_tagged() for _ in range(argc)]
    try:
        function = FUNCTIONS[name]
        result = function(*args)
        status = 0
        error = False
    except KeyError:
        status = 1
        result = "unknown Python function: " + name
        error = True
    except Exception as exc:
        status = 2
        result = "%s: %s" % (type(exc).__name__, exc)
        error = True
    payload = tagged_bytes(result, error)
    out.write(struct.pack("<I", status) + struct.pack("<I", len(payload)) + payload)
    out.flush()
)PY";

enum Tag : uint8_t {
  TAG_NULL = 0,
  TAG_BOOL_TRUE = 1,
  TAG_BOOL_FALSE = 2,
  TAG_NUMBER = 3,
  TAG_STR = 4,
  TAG_FOREIGN = 5,
  TAG_ERROR = 6,
};

struct Runtime {
  pid_t child = 0;
  int to_child = -1;
  int from_child = -1;
  bool attempted = false;
  bool ready = false;
};

Runtime &runtime() {
  static Runtime r;
  return r;
}

press_status fail(press_val *out, const char *message, press_status status) {
  const char *text = message ? message : "unknown foreign error";
  if (out) *out = press_error(strdup(text));
  fprintf(stderr, "press python shim: %s\n", text);
  return status;
}

bool write_all(int fd, const void *data, size_t len) {
  const uint8_t *bytes = static_cast<const uint8_t *>(data);
  while (len > 0) {
    ssize_t n = write(fd, bytes, len);
    if (n < 0) {
      if (errno == EINTR) continue;
      return false;
    }
    bytes += n;
    len -= static_cast<size_t>(n);
  }
  return true;
}

bool read_all(int fd, void *data, size_t len) {
  uint8_t *bytes = static_cast<uint8_t *>(data);
  while (len > 0) {
    ssize_t n = read(fd, bytes, len);
    if (n < 0) {
      if (errno == EINTR) continue;
      return false;
    }
    if (n == 0) return false;
    bytes += n;
    len -= static_cast<size_t>(n);
  }
  return true;
}

// ---- serialization -------------------------------------------------------

struct Writer {
  std::vector<uint8_t> bytes;

  void u8(uint8_t v) { bytes.push_back(v); }
  void u32(uint32_t v) { raw(&v, sizeof(v)); }
  void u64(uint64_t v) { raw(&v, sizeof(v)); }
  void f64(double v) { raw(&v, sizeof(v)); }
  void raw(const void *src, size_t n) {
    const uint8_t *p = static_cast<const uint8_t *>(src);
    bytes.insert(bytes.end(), p, p + n);
  }
};

void write_tagged(Writer &w, press_val v) {
  if (press_is_number(v)) {
    w.u8(TAG_NUMBER);
    w.f64(press_as_number(v));
    return;
  }
  switch (press_tag(v)) {
    case PRESS_TAG_NULL:
      w.u8(TAG_NULL);
      break;
    case PRESS_TAG_BOOL_TRUE:
      w.u8(TAG_BOOL_TRUE);
      break;
    case PRESS_TAG_BOOL_FALSE:
      w.u8(TAG_BOOL_FALSE);
      break;
    case PRESS_TAG_STR: {
      const char *s = press_string_ptr(v);
      uint32_t len = s ? static_cast<uint32_t>(strlen(s)) : 0;
      w.u8(TAG_STR);
      w.u32(len);
      if (len > 0) w.raw(s, len);
      break;
    }
    case PRESS_TAG_FOREIGN:
      w.u8(TAG_FOREIGN);
      w.u64(press_payload(v));
      break;
    case PRESS_TAG_ERROR: {
      const char *s = press_string_ptr(v);
      uint32_t len = s ? static_cast<uint32_t>(strlen(s)) : 0;
      w.u8(TAG_ERROR);
      w.u32(len);
      if (len > 0) w.raw(s, len);
      break;
    }
    default:
      w.u8(TAG_NULL);
      break;
  }
}

struct Reader {
  const uint8_t *base;
  size_t len;
  size_t pos = 0;

  bool take(void *dst, size_t n) {
    if (pos + n > len) return false;
    memcpy(dst, base + pos, n);
    pos += n;
    return true;
  }
  bool u8(uint8_t &v) { return take(&v, 1); }
  bool u32(uint32_t &v) { return take(&v, 4); }
  bool u64(uint64_t &v) { return take(&v, 8); }
  bool f64(double &v) { return take(&v, 8); }
};

press_val read_tagged(Reader &r) {
  uint8_t tag = 0;
  if (!r.u8(tag)) return press_tagged(PRESS_TAG_NULL, 0);
  switch (tag) {
    case TAG_NULL:
      return press_tagged(PRESS_TAG_NULL, 0);
    case TAG_BOOL_TRUE:
      return press_tagged(PRESS_TAG_BOOL_TRUE, 0);
    case TAG_BOOL_FALSE:
      return press_tagged(PRESS_TAG_BOOL_FALSE, 0);
    case TAG_NUMBER: {
      double d = 0;
      r.f64(d);
      return press_number(d);
    }
    case TAG_STR:
    case TAG_ERROR: {
      uint32_t len = 0;
      if (!r.u32(len)) return press_tagged(PRESS_TAG_NULL, 0);
      std::vector<char> buf(len + 1, '\0');
      if (len > 0 && !r.take(buf.data(), len)) return press_tagged(PRESS_TAG_NULL, 0);
      char *copy = static_cast<char *>(malloc(len + 1));
      if (!copy) return press_tagged(PRESS_TAG_NULL, 0);
      memcpy(copy, buf.data(), len + 1);
      return tag == TAG_ERROR ? press_error(copy) : press_string(copy);
    }
    case TAG_FOREIGN: {
      uint64_t index = 0;
      r.u64(index);
      return press_tagged(PRESS_TAG_FOREIGN, index);
    }
    default:
      return press_tagged(PRESS_TAG_NULL, 0);
  }
}

// ---- interpreter discovery and process lifecycle --------------------------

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

void configure_python_path() {
  const std::string home = rho_home();
  std::string paths = home + "/python:" + home + "/python-binary:" +
                      home + "/python-wheel";
  if (const char *existing = getenv("PYTHONPATH")) {
    if (*existing) paths += ":" + std::string(existing);
  }
  setenv("PYTHONPATH", paths.c_str(), 1);
}

std::string find_python() {
  if (const char *env = getenv("PRESS_PYTHON")) {
    if (*env) return env;
  }
  for (const char *candidate : {"python3", "python"}) {
    // Resolve through the shell so PATH lookup matches what a user would run;
    // the result is only used as argv[0] for execv.
    std::string command = std::string("command -v ") + candidate + " 2>/dev/null";
    FILE *pipe = popen(command.c_str(), "r");
    if (!pipe) continue;
    char line[4096];
    std::string path;
    if (fgets(line, sizeof(line), pipe)) {
      path = line;
      while (!path.empty() && (path.back() == '\n' || path.back() == '\r')) path.pop_back();
    }
    pclose(pipe);
    if (!path.empty()) return path;
  }
  return std::string();
}

press_status ensure_runtime(press_val *out) {
  Runtime &rt = runtime();
  if (rt.ready) return PRESS_STATUS_OK;
  if (rt.attempted) {
    return fail(out, "Python runtime initialization failed earlier", PRESS_STATUS_ERR);
  }
  rt.attempted = true;

  configure_python_path();
  std::string python = find_python();
  if (python.empty()) {
    return fail(out, "no python3 interpreter found (set PRESS_PYTHON)", PRESS_STATUS_ERR);
  }

  int to_child[2];
  int from_child[2];
  if (pipe(to_child) != 0) return fail(out, "pipe() failed", PRESS_STATUS_ERR);
  if (pipe(from_child) != 0) {
    close(to_child[0]);
    close(to_child[1]);
    return fail(out, "pipe() failed", PRESS_STATUS_ERR);
  }

  pid_t pid = fork();
  if (pid < 0) {
    close(to_child[0]);
    close(to_child[1]);
    close(from_child[0]);
    close(from_child[1]);
    return fail(out, "fork() failed", PRESS_STATUS_ERR);
  }

  if (pid == 0) {
    dup2(to_child[0], STDIN_FILENO);
    dup2(from_child[1], STDOUT_FILENO);
    close(to_child[0]);
    close(to_child[1]);
    close(from_child[0]);
    close(from_child[1]);
#ifdef __linux__
    // Do not leave an orphan interpreter behind if the press process dies.
    prctl(PR_SET_PDEATHSIG, SIGTERM);
    if (getppid() == 1) _exit(0);
#endif
    execl(python.c_str(), python.c_str(), "-u", "-c", kBootstrap,
          static_cast<char *>(nullptr));
    _exit(127);
  }

  close(to_child[0]);
  close(from_child[1]);
  rt.child = pid;
  rt.to_child = to_child[1];
  rt.from_child = from_child[0];
  rt.ready = true;
  return PRESS_STATUS_OK;
}

press_status call_python(const char *name, const press_val *args, uint32_t argc,
                         press_val *out) {
  press_val ignored = press_tagged(PRESS_TAG_NULL, 0);
  if (out == nullptr) out = &ignored;
  press_status status = ensure_runtime(out);
  if (status != PRESS_STATUS_OK) return status;

  Runtime &rt = runtime();
  Writer w;
  uint32_t name_len = static_cast<uint32_t>(strlen(name));
  w.u32(name_len);
  w.raw(name, name_len);
  w.u32(argc);
  for (uint32_t i = 0; i < argc; ++i) write_tagged(w, args[i]);

  if (!write_all(rt.to_child, w.bytes.data(), w.bytes.size())) {
    return fail(out, "cannot send request to the Python interpreter", PRESS_STATUS_ERR);
  }

  uint32_t resp_status = 0;
  if (!read_all(rt.from_child, &resp_status, sizeof(resp_status))) {
    return fail(out, "Python interpreter exited", PRESS_STATUS_ERR);
  }
  uint32_t payload_len = 0;
  if (!read_all(rt.from_child, &payload_len, sizeof(payload_len))) {
    return fail(out, "truncated Python response", PRESS_STATUS_ERR);
  }
  std::vector<uint8_t> payload(payload_len);
  if (payload_len > 0 &&
      !read_all(rt.from_child, payload.data(), payload.size())) {
    return fail(out, "truncated Python response", PRESS_STATUS_ERR);
  }

  Reader r{payload.data(), payload.size()};
  press_val result = read_tagged(r);
  if (resp_status == PRESS_STATUS_THROW &&
      press_tag(result) == PRESS_TAG_ERROR) {
    const char *message = press_string_ptr(result);
    if (message) fprintf(stderr, "press python shim: %s\n", message);
  }
  *out = result;
  return static_cast<press_status>(resp_status);
}

}  // namespace

extern "C" {

press_status press_shim_python_init(void) { return ensure_runtime(nullptr); }

void press_shim_python_fini(void) {
  Runtime &rt = runtime();
  if (rt.to_child >= 0) close(rt.to_child);
  if (rt.from_child >= 0) close(rt.from_child);
  rt.to_child = -1;
  rt.from_child = -1;
  if (rt.child != 0) {
    kill(rt.child, SIGTERM);
    int status = 0;
    waitpid(rt.child, &status, 0);
    rt.child = 0;
  }
  rt.ready = false;
}

press_status press_shim_python_inc(const press_val *args, uint32_t argc,
                                   press_val *out) {
  return call_python("inc", args, argc, out);
}
press_status press_shim_python_add(const press_val *args, uint32_t argc,
                                   press_val *out) {
  return call_python("add", args, argc, out);
}
press_status press_shim_python_concat(const press_val *args, uint32_t argc,
                                      press_val *out) {
  return call_python("concat", args, argc, out);
}
press_status press_shim_python_raise(const press_val *args, uint32_t argc,
                                     press_val *out) {
  return call_python("raise", args, argc, out);
}
press_status press_shim_python_eval(const press_val *args, uint32_t argc,
                                    press_val *out) {
  return call_python("eval", args, argc, out);
}
press_status press_shim_python_release(const press_val *args, uint32_t argc,
                                       press_val *out) {
  return call_python("release", args, argc, out);
}

__attribute__((visibility("default"))) press_shim *press_shim_python(void) {
  static const press_fn_entry functions[] = {
      {"add", press_shim_python_add},
      {"concat", press_shim_python_concat},
      {"eval", press_shim_python_eval},
      {"inc", press_shim_python_inc},
      {"raise", press_shim_python_raise},
      {"release", press_shim_python_release},
  };
  static press_shim descriptor = {
      "python",
      sizeof(functions) / sizeof(functions[0]),
      functions,
      press_shim_python_init,
      press_shim_python_fini,
  };
  return &descriptor;
}

}  // extern "C"
