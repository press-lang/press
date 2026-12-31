#![cfg(unix)]
//! Real Lua lane proof: the frontend embeds source into a Lua 5.4.7 guest
//! compiled to wasm32-wasi. Programs exercise language features the source
//! subset could not run (loops, tables/closures, recursion, pcall error
//! handling through setjmp/longjmp), and the linked native binary runs with
//! no Lua runtime on PATH.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Shared build cache so test builds reuse frontend output and lowered shims.
fn test_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PRESS_TEST_CACHE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("press-test-cache")
}

fn temp_project(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "press_lua_{}_{}_{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pressSRC")).unwrap();
    dir
}

fn has_clang() -> bool {
    ["clang-21", "clang-20", "clang-19", "clang"]
        .iter()
        .any(|c| {
            Command::new(c)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
}

fn build(dir: &Path) -> std::process::Output {
    let rho = env!("CARGO_BIN_EXE_rho");
    let bin_dir = Path::new(rho).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new(rho)
        .args(["build", "--json", "--keep-intermediates"])
        .current_dir(dir)
        .env("PATH", path)
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .env("PRESS_RHO_CACHE", test_cache_dir())
        .output()
        .unwrap()
}

fn run_without_language_runtime(dir: &Path) -> std::process::Output {
    Command::new(dir.join("press"))
        .env("PATH", "/nonexistent")
        .env("PRESS_RHO_HOME", dir.join(".rho"))
        .output()
        .expect("run built binary")
}

fn output_lines(out: &std::process::Output) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn lua_runtime_runs_real_language_features_without_lua_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("lua");
    let sandbox = dir.join(".rho/lua");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(
        sandbox.join("lib.lua"),
        r#"function add(a, b)
  return a + b
end
function mul(a, b)
  return a * b
end
local function helper(n)
  if n <= 1 then return 1 end
  return n * helper(n - 1)
end
function fact(n)
  return helper(n)
end
function sumloop(n)
  local t = 0
  for i = 1, n do t = t + i end
  return t
end
function caught()
  local ok, err = pcall(function() error("boom") end)
  if ok then return 0 end
  return 7
end
function tableprod()
  local t = { x = 3, y = 4 }
  return t.x * t.y
end
function fib(n)
  if n < 2 then return n end
  return fib(n - 1) + fib(n - 2)
end
function closure()
  local function mk(n)
    return function(x) return x + n end
  end
  local f = mk(5)
  return f(37)
end
function strlen()
  local s = "abc"
  return #s
end
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( lib @ lua \"true\" )\n\
         print(add(2, 3)@lua)\n\
         print(mul(4, 5)@lua)\n\
         print(sumloop(10)@lua)\n\
         print(fact(6)@lua)\n\
         print(caught()@lua)\n\
         print(tableprod()@lua)\n\
         print(fib(10)@lua)\n\
         print(closure()@lua)\n\
         print(strlen()@lua)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "build failed: {combined}");
    let ll = std::fs::read_to_string(dir.join("press.ll")).unwrap_or_default();
    assert!(
        !ll.contains("press_bridge"),
        "host bridge still referenced in IR"
    );
    assert!(
        !ll.contains("press_rt_bridge_call"),
        "host bridge call still referenced in IR"
    );
    let run = run_without_language_runtime(&dir);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20", "55", "720", "7", "12", "55", "42", "3"],
        "unexpected Lua output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lua_native_rock_runs_without_lua_on_path() {
    if !has_clang() {
        eprintln!("skipping: no clang compiler available");
        return;
    }
    let dir = temp_project("lua-ext");
    let rock = dir.join(".rho/lua");
    std::fs::create_dir_all(rock.join("share/lua/5.4")).unwrap();
    std::fs::create_dir_all(rock.join("src")).unwrap();
    std::fs::write(
        rock.join("share/lua/5.4/demo_lib.lua"),
        r#"local cext = require("cext")
function add(a, b)
  return a + b
end
function mul(a, b)
  return cext.mul(a, b)
end
"#,
    )
    .unwrap();
    std::fs::write(
        rock.join("src/cext.c"),
        r#"#include <lua.h>
#include <lauxlib.h>

static int cext_mul(lua_State *L) {
  lua_Number a = luaL_checknumber(L, 1);
  lua_Number b = luaL_checknumber(L, 2);
  lua_pushnumber(L, a * b);
  return 1;
}

static const luaL_Reg cext_funcs[] = {
  {"mul", cext_mul},
  {NULL, NULL}
};

int luaopen_cext(lua_State *L) {
  luaL_newlib(L, cext_funcs);
  return 1;
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pressSRC/main.pressl"),
        "steal( demo-lib @ lua \"true\" )\n\
         print(add(2, 3)@lua)\n\
         print(mul(4, 5)@lua)\n",
    )
    .unwrap();
    let out = build(&dir);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "build failed: {combined}");
    let run = run_without_language_runtime(&dir);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "binary failed: {stderr}");
    assert_eq!(
        output_lines(&run),
        vec!["5", "20"],
        "unexpected Lua extension output (stderr: {stderr})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
