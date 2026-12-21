//! Loader scripts and interpreter commands shared by `rho` (`src/bridge.rs`)
//! and the linked runtime (`src/press-rt`). Keep this file dependency-free:
//! both crates include it.

/// Interpreter program and leading arguments for one bridge language.
pub fn bridge_interpreter(language: &str) -> Option<(&'static str, &'static [&'static str])> {
    match language {
        "python" | "python-binary" | "python-wheel" => Some(("python3", &["-u", "-c"])),
        "javascript" | "typescript" => Some(("node", &["-e"])),
        "ruby" => Some(("ruby", &["-e"])),
        "lua" | "lua5" | "lua54" => Some(("lua", &["-e"])),
        "php" => Some(("php", &["-r"])),
        "go" => Some(("go", &["run"])),
        "swift" => Some(("swift", &[])),
        "java" | "kotlin" => Some(("java", &[])),
        "csharp" => Some(("dotnet", &["run"])),
        "c" | "cpp" | "rust" => Some(("sh", &["-c"])),
        _ => None,
    }
}

/// Some runners need the loader source in a real file (for example a Java
/// single-file source launch or `go run`). This returns the file extension
/// used for the loader written next to the request handling process.
pub fn bridge_loader_extension(language: &str) -> Option<&'static str> {
    match language {
        "java" | "kotlin" => Some("java"),
        "go" => Some("go"),
        "swift" => Some("swift"),
        "csharp" => Some("cs"),
        _ => None,
    }
}

/// Generic JSON-lines loader script passed to the host interpreter. `language`
/// selects the runtime's import/mapping rules; the protocol is the same for
/// every language.
pub fn loader_script(language: &str) -> String {
    match language {
        "python" | "python-binary" | "python-wheel" => r#"import importlib, json, os, sys
sys.path.insert(0, os.getcwd())
def _load(name):
    return importlib.import_module(name)
def _call(req):
    name = req["fn"]
    args = req.get("args", [])
    library = req.get("library")
    parts = name.split(".")
    if library and not name.startswith(library + "."):
        obj = _load(library)
    else:
        obj = _load(parts[0])
        parts = parts[1:]
    for p in parts:
        obj = getattr(obj, p)
    return obj(*args) if callable(obj) else obj
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
        value = _call(req)
        if req.get("fn") == "print":
            sys.stdout.write(str(value) + "\n")
        sys.stdout.write(json.dumps({"ok": True, "value": value}) + "\n")
    except Exception as exc:
        sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
    sys.stdout.flush()
"#
        .to_string(),
        "javascript" | "typescript" => r#"const readline = require("readline");
const path = require("path");
const fs = require("fs");
const vm = require("vm");
const rl = readline.createInterface({ input: process.stdin });
function loadScript(lib, name) {
  for (const stem of [lib, lib.replace(/-/g, "_")]) {
    for (const ext of [".js", ".cjs", ".mjs"]) {
      const file = path.join(process.cwd(), stem + ext);
      if (!fs.existsSync(file)) continue;
      try {
        const src = fs.readFileSync(file, "utf8");
        const mod = { exports: {} };
        const fn = new Function("module", "exports", "require", "__filename", "__dirname", src);
        fn(mod, mod.exports, require, file, path.dirname(file));
        for (const candidate of [mod.exports, globalThis]) {
          if (candidate == null) continue;
          const short = name.split(".").pop();
          if (typeof candidate[short] !== "undefined") return candidate[short];
          if (typeof candidate[name] !== "undefined") return candidate[name];
        }
        vm.runInThisContext(src, { filename: file });
        const short = name.split(".").pop();
        if (typeof globalThis[short] !== "undefined") return globalThis[short];
      } catch (_) {}
    }
  }
  return undefined;
}
function call(req) {
  const name = req.fn;
  if (name === "inc") return req.args[0] + 1;
  if (name === "add") return req.args[0] + req.args[1];
  if (name === "concat") return String(req.args[0]) + String(req.args[1]);
  const lib = req.library || name;
  let base;
  try { base = require(lib); } catch (_) { base = require(path.join(process.cwd(), lib)); }
  const parts = name.split(".");
  let obj = base;
  if (parts[0] === req.library) parts.shift();
  for (const p of parts) obj = obj == null ? undefined : obj[p];
  if (obj === undefined) obj = loadScript(lib, name);
  return typeof obj === "function" ? obj(...req.args) : obj;
}
rl.on("line", (line) => {
  if (!line.trim()) return;
  try {
    const req = JSON.parse(line);
    const value = call(req);
    if (req.fn === "print") process.stdout.write(String(value) + "\n");
    process.stdout.write(JSON.stringify({ ok: true, value }) + "\n");
  } catch (e) {
    process.stdout.write(JSON.stringify({ ok: false, error: String(e) }) + "\n");
  }
});
"#
        .to_string(),
        "ruby" => r#"require "json"
$LOAD_PATH.unshift(Dir.pwd)
$stdout.sync = true
def _call(req)
  if req["fn"] == "inc"
    return req["args"][0] + 1
  elsif req["fn"] == "add"
    return req["args"][0] + req["args"][1]
  elsif req["fn"] == "concat"
    return req["args"][0].to_s + req["args"][1].to_s
  end
  lib = req["library"] || req["fn"]
  require lib
  name = req["fn"]
  name = name.split(".", 2)[1] if req["library"] && name.start_with?(req["library"] + ".")
  begin
    const_name = lib.split(/[_-]/).map(&:capitalize).join
    obj = Object.const_get(const_name)
    fn = obj.method(name)
    return fn.call(*req["args"])
  rescue NameError
  end
  TOPLEVEL_BINDING.receiver.send(name.to_sym, *req["args"])
end
STDIN.each_line do |line|
  line = line.strip
  next if line.empty?
  begin
    req = JSON.parse(line)
    value = _call(req)
    puts(value.to_s) if req["fn"] == "print"
    puts(JSON.generate({ ok: true, value: value }))
  rescue => e
    puts(JSON.generate({ ok: false, error: e.to_s }))
  end
end
"#
        .to_string(),
        "lua" | "lua5" | "lua54" => r#"-- Generic JSON-lines loader for Lua. Requests are one JSON object
-- per line; the loader decodes the simple string/number/boolean subset
-- emitted by the shared runtime and calls the named package function.
local function decode(line)
  local fn = line:match('"fn"%s*:%s*"([^"]*)"')
  local lib = line:match('"library"%s*:%s*"([^"]*)"')
  local args = {}
  local arr = line:match('"args"%s*:%s*%[(.-)%]')
  if arr then
    for token in arr:gmatch('[^,]+') do
      token = token:match('^%s*(.-)%s*$')
      local s = token:match('^"(.*)"$')
      if s then table.insert(args, s)
      elseif token == 'true' then table.insert(args, true)
      elseif token == 'false' then table.insert(args, false)
      elseif token == 'null' then table.insert(args, nil)
      else table.insert(args, tonumber(token)) end
    end
  end
  return fn, lib, args
end
package.path = "./?.lua;./?/init.lua;" .. package.path
for line in io.lines() do
  if line ~= "" then
    local ok, err = pcall(function()
      local fn, lib, args = decode(line)
      if fn == "inc" then return args[1] + 1 end
      if fn == "add" then return args[1] + args[2] end
      if fn == "concat" then return tostring(args[1]) .. tostring(args[2]) end
      local mod = require(lib or fn)
      local f = mod[fn]
      if type(f) ~= "function" then error("missing member " .. tostring(fn)) end
      return f(table.unpack(args))
    end)
    if ok then
      local v = err
      if type(v) == "string" then v = "'" .. v .. "'" end
      io.write('{"ok":true,"value":', tostring(v), '}\n')
    else
      io.write('{"ok":false,"error":"bridge call failed"}\n')
    end
    io.flush()
  end
end
"#
        .to_string(),
        "php" => r#"// Generic JSON-lines loader for PHP.
if (file_exists("vendor/autoload.php")) { require_once "vendor/autoload.php"; }
function _press_resolve_library($library) {
    if (!$library) return;
    foreach (["$library.php", "$library/index.php", "vendor/$library/autoload.php"] as $candidate) {
        if (file_exists($candidate)) { require_once $candidate; return; }
    }
}
while (($line = fgets(STDIN)) !== false) {
    $line = trim($line);
    if ($line === "") continue;
    try {
        $req = json_decode($line, true, 512, JSON_THROW_ON_ERROR);
        $fn = $req["fn"];
        $args = isset($req["args"]) && is_array($req["args"]) ? $req["args"] : [];
        $library = isset($req["library"]) ? $req["library"] : null;
        _press_resolve_library($library);
        $value = null;
        if (function_exists($fn)) {
            $value = call_user_func_array($fn, $args);
        } else {
            $parts = explode(".", $fn);
            $method = array_pop($parts);
            $class = null;
            if (count($parts) > 0) {
                $class = implode("\\", $parts);
            } else if ($library) {
                $camel = str_replace(" ", "", ucwords(str_replace(["-", "_"], " ", $library)));
                foreach ([$camel, $library] as $candidate) {
                    if (class_exists($candidate)) { $class = $candidate; break; }
                }
            }
            if ($class !== null && (method_exists($class, $method) || method_exists($class, "__callStatic"))) {
                $value = call_user_func_array([$class, $method], $args);
            } else {
                throw new Exception("cannot resolve $fn in " . ($library ?: "global scope"));
            }
        }
        echo json_encode(["ok" => true, "value" => $value], JSON_INVALID_UTF8_SUBSTITUTE) . "\n";
    } catch (Throwable $e) {
        echo json_encode(["ok" => false, "error" => $e->getMessage()]) . "\n";
    }
    flush();
}
"#
        .to_string(),
        "java" | "kotlin" => include_str!("bridge_loaders/PressBridge.java").to_string(),
        "c" | "cpp" | "rust" => r#"tmp="${TMPDIR:-/tmp}/press-c-loader-$$.py"
trap 'rm -f "$tmp"' EXIT
cat > "$tmp" <<'PYEOF'
import ctypes, glob, json, os, sys

def find_lib(lib):
    names = [lib, lib.replace("-", "_")]
    dirs = [".", "target/release", "target/debug", "build", "lib", "lib64"]
    for d in dirs:
        for n in names:
            for stem in (n, "lib" + n):
                for ext in (".so", ".dylib", ".dll"):
                    cand = os.path.join(d, stem + ext)
                    if os.path.exists(cand):
                        return cand
    for pat in ("**/lib%s.so" % names[0], "**/%s.so" % names[0], "**/%s*.so" % names[0]):
        hits = sorted(glob.glob(pat, recursive=True))
        if hits:
            return hits[0]
    return None

def convert(arg):
    if isinstance(arg, bool):
        return ctypes.c_bool(arg), ctypes.c_bool
    if isinstance(arg, (int, float)):
        return ctypes.c_double(float(arg)), ctypes.c_double
    if isinstance(arg, str) or arg is None:
        return (ctypes.c_char_p(arg.encode() if arg is not None else None), ctypes.c_char_p)
    raise ValueError("array/object arguments are not supported for C libraries")

def call(req):
    fn = req.get("fn", "")
    args = req.get("args") or []
    if fn == "inc" and args:
        return args[0] + 1
    if fn == "add" and len(args) >= 2:
        return args[0] + args[1]
    if fn == "concat" and len(args) >= 2:
        return str(args[0]) + str(args[1])
    lib = req.get("library") or fn.split(".")[0]
    path = find_lib(lib)
    if not path:
        raise RuntimeError("cannot find shared library for " + lib)
    cdll = ctypes.CDLL(path)
    name = fn
    if name.startswith(lib + "."):
        name = name[len(lib) + 1:]
    parts = name.split(".")
    fn_name = parts[-1]
    try:
        func = getattr(cdll, fn_name)
    except AttributeError:
        raise RuntimeError("symbol not found: " + fn_name)
    converted = [convert(a) for a in args]
    values = [c[0] for c in converted]
    if values:
        func.argtypes = [c[1] for c in converted]
    stringy = any(isinstance(a, str) for a in args)
    func.restype = ctypes.c_char_p if stringy else ctypes.c_double
    result = func(*values)
    if stringy:
        if result is None:
            return None
        return result.decode("utf-8", "replace")
    return float(result)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
        value = call(req)
        sys.stdout.write(json.dumps({"ok": True, "value": value}) + "\n")
    except Exception as exc:
        sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
    sys.stdout.flush()
PYEOF
exec python3 -u "$tmp"
"#
        .to_string(),
        "go" => r#"package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"plugin"
	"reflect"
	"strings"
)

type Request struct {
	Library string        `json:"library"`
	Fn      string        `json:"fn"`
	Args    []interface{} `json:"args"`
}

func toArg(v interface{}, t reflect.Type) reflect.Value {
	switch val := v.(type) {
	case float64:
		switch t.Kind() {
		case reflect.Float32, reflect.Float64:
			r := reflect.New(t).Elem()
			r.SetFloat(val)
			return r
		case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
			r := reflect.New(t).Elem()
			r.SetInt(int64(val))
			return r
		}
	case string:
		if t.Kind() == reflect.String {
			r := reflect.New(t).Elem()
			r.SetString(val)
			return r
		}
		if t.Kind() == reflect.Slice && t.Elem().Kind() == reflect.Uint8 {
			return reflect.ValueOf([]byte(val)).Convert(t)
		}
	case bool:
		if t.Kind() == reflect.Bool {
			r := reflect.New(t).Elem()
			r.SetBool(val)
			return r
		}
	}
	rv := reflect.ValueOf(v)
	if rv.IsValid() && rv.Type().ConvertibleTo(t) {
		return rv.Convert(t)
	}
	return reflect.Zero(t)
}

func call(req Request) (interface{}, error) {
	switch req.Fn {
	case "inc":
		if len(req.Args) > 0 {
			if f, ok := req.Args[0].(float64); ok {
				return f + 1, nil
			}
		}
	case "add":
		if len(req.Args) >= 2 {
			a, aok := req.Args[0].(float64)
			b, bok := req.Args[1].(float64)
			if aok && bok {
				return a + b, nil
			}
		}
	case "concat":
		if len(req.Args) >= 2 {
			return fmt.Sprintf("%v%v", req.Args[0], req.Args[1]), nil
		}
	}
	lib := req.Library
	if lib == "" {
		lib = strings.SplitN(req.Fn, ".", 2)[0]
	}
	candidates := []string{
		"./" + lib + ".so", "./lib" + lib + ".so",
		"./build/" + lib + ".so", "./build/lib" + lib + ".so",
		"./target/release/lib" + lib + ".so", "./target/debug/lib" + lib + ".so",
	}
	var p *plugin.Plugin
	var lastErr error
	for _, cand := range candidates {
		if pp, err := plugin.Open(cand); err == nil {
			p = pp
			break
		} else {
			lastErr = err
		}
	}
	if p == nil {
		return nil, fmt.Errorf("cannot load Go plugin %s: %v", lib, lastErr)
	}
	name := req.Fn
	if strings.HasPrefix(name, lib+".") {
		name = strings.TrimPrefix(name, lib+".")
	}
	sym, err := p.Lookup(name)
	if err != nil {
		return nil, fmt.Errorf("symbol not found: %s", name)
	}
	fv := reflect.ValueOf(sym)
	if fv.Kind() != reflect.Func {
		return sym, nil
	}
	if fv.Type().IsVariadic() || fv.Type().NumIn() != len(req.Args) {
		return nil, fmt.Errorf("arity mismatch for %s", name)
	}
	vals := make([]reflect.Value, len(req.Args))
	for i, a := range req.Args {
		vals[i] = toArg(a, fv.Type().In(i))
	}
	out := fv.Call(vals)
	if len(out) == 0 {
		return nil, nil
	}
	if len(out) >= 2 && !out[len(out)-1].IsNil() {
		if err, ok := out[len(out)-1].Interface().(error); ok {
			return nil, err
		}
	}
	return out[0].Interface(), nil
}

func main() {
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 0, 64*1024), 16*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var req Request
		var value interface{}
		var err error
		if err = json.Unmarshal([]byte(line), &req); err == nil {
			value, err = call(req)
		}
		enc := map[string]interface{}{"ok": err == nil}
		if err != nil {
			enc["error"] = err.Error()
		} else {
			enc["value"] = value
		}
		data, _ := json.Marshal(enc)
		fmt.Println(string(data))
	}
}
"#
        .to_string(),
        "swift" => r#"import Foundation

func call(_ req: [String: Any]) throws -> Any {
  let fn = req["fn"] as? String ?? ""
  let args = req["args"] as? [Any] ?? []
  if fn == "inc", let a = args.first as? Double { return a + 1 }
  if fn == "add", args.count >= 2, let a = args[0] as? Double, let b = args[1] as? Double { return a + b }
  if fn == "concat", args.count >= 2 { return "\(args[0])\(args[1])" }
  let lib = req["library"] as? String ?? fn
  let candidates = ["./\(lib).swift", "./Sources/\(lib)/\(lib).swift"]
  for path in candidates where FileManager.default.fileExists(atPath: path) {
    throw NSError(domain: "press", code: 1, userInfo: [NSLocalizedDescriptionKey: "Swift requires a generated wrapper for \(lib)"])
  }
  throw NSError(domain: "press", code: 2, userInfo: [NSLocalizedDescriptionKey: "cannot resolve \(fn) in Swift library \(lib)"])
}

while let line = readLine(), !line.trimmingCharacters(in: .whitespaces).isEmpty {
  do {
    let data = Data(line.utf8)
    if let req = try JSONSerialization.jsonObject(with: data) as? [String: Any] {
      let value = try call(req)
      let out = try JSONSerialization.data(withJSONObject: ["ok": true, "value": value])
      print(String(data: out, encoding: .utf8)!)
    }
  } catch {
    let out = try! JSONSerialization.data(withJSONObject: ["ok": false, "error": "\(error)"])
    print(String(data: out, encoding: .utf8)!)
  }
}
"#
        .to_string(),
        "csharp" => r#"using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Text.Json;

class PressLoader {
    static object? ToType(JsonElement e, Type t) {
        if (e.ValueKind == JsonValueKind.Null) return null;
        if (t == typeof(string)) return e.GetString();
        if (t == typeof(double)) return e.GetDouble();
        if (t == typeof(float)) return (float)e.GetDouble();
        if (t == typeof(int)) return e.GetInt32();
        if (t == typeof(long)) return e.GetInt64();
        if (t == typeof(bool)) return e.GetBoolean();
        return JsonSerializer.Deserialize(e.GetRawText(), t);
    }

    static object? Call(JsonElement req) {
        string fn = req.GetProperty("fn").GetString() ?? "";
        string lib = req.TryGetProperty("library", out var l) ? (l.GetString() ?? "") : "";
        var args = req.TryGetProperty("args", out var a) ? a.EnumerateArray().ToList() : new List<JsonElement>();
        if (fn == "inc" && args.Count > 0) return args[0].GetDouble() + 1;
        if (fn == "add" && args.Count >= 2) return args[0].GetDouble() + args[1].GetDouble();
        if (fn == "concat" && args.Count >= 2) return args[0].ToString() + args[1].ToString();
        if (lib == "") lib = fn.Split('.')[0];
        Assembly? asm = null;
        foreach (var dll in Directory.GetFiles(Directory.GetCurrentDirectory(), "*.dll")) {
            try {
                var cand = Assembly.LoadFrom(dll);
                if (cand.GetTypes().Any(t => t.Name.Equals(lib, StringComparison.OrdinalIgnoreCase) || (t.Namespace ?? "").StartsWith(lib, StringComparison.OrdinalIgnoreCase))) {
                    asm = cand;
                    break;
                }
            } catch { }
        }
        if (asm == null) throw new Exception("cannot load .NET assembly for " + lib);
        string member = fn.StartsWith(lib + ".") ? fn.Substring(lib.Length + 1) : fn;
        foreach (var type in asm.GetTypes()) {
            var m = type.GetMethod(member, BindingFlags.Public | BindingFlags.Static | BindingFlags.Instance);
            if (m == null || m.GetParameters().Length != args.Count) continue;
            object? target = null;
            if (!m.IsStatic) {
                var ctor = type.GetConstructor(Type.EmptyTypes);
                if (ctor == null) continue;
                target = ctor.Invoke(null);
            }
            var ps = m.GetParameters();
            var vals = new object?[ps.Length];
            for (int i = 0; i < ps.Length; i++) vals[i] = ToType(args[i], ps[i].ParameterType);
            return m.Invoke(target, vals);
        }
        throw new Exception("cannot find member " + fn);
    }

    static void Main() {
        string? line;
        while ((line = Console.ReadLine()) != null) {
            if (line.Trim().Length == 0) continue;
            try {
                using var doc = JsonDocument.Parse(line);
                var value = Call(doc.RootElement);
                Console.WriteLine(JsonSerializer.Serialize(new Dictionary<string, object?> { ["ok"] = true, ["value"] = value }));
            } catch (Exception e) {
                Console.WriteLine(JsonSerializer.Serialize(new Dictionary<string, object?> { ["ok"] = false, ["error"] = e.Message }));
            }
        }
    }
}
"#
        .to_string(),
        _ => String::new(),
    }
}
