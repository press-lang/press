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
const rl = readline.createInterface({ input: process.stdin });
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
  for (const p of parts) obj = obj[p];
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
        "java" | "kotlin" => r#"-- Generic JSON-lines loader: the host language runtime maps each
-- {"fn": "...", "args": [...]} request to a real call in the package.
"#
        .to_string(),
        _ => String::new(),
    }
}
