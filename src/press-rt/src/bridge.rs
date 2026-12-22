//! Native-package host bridge linked into every binary that has a bridged
//! library (docs/wasm-every-language-plan.md). One persistent host process per
//! language serves calls on the main thread; a spawned thread uses a
//! short-lived process of its own.

use crate::bridge_scripts;
use crate::sys::{atexit, c_str};
use crate::value::{
    encode, error_value, is_number, tag_of, press_val, TAG_ARRAY, TAG_BOOL_FALSE, TAG_BOOL_TRUE,
    TAG_NULL, TAG_OBJECT, TAG_STR,
};
use std::collections::HashMap;
use std::ffi::c_char;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

struct HostProcess {
    language: String,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

fn bridges() -> &'static Mutex<HashMap<String, HostProcess>> {
    static MAP: OnceLock<Mutex<HashMap<String, HostProcess>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

static CLEANUP_REGISTERED: AtomicBool = AtomicBool::new(false);

extern "C" fn cleanup() {
    if let Ok(mut map) = bridges().lock() {
        for (_, mut host) in map.drain() {
            let _ = host.child.kill();
            let _ = host.child.wait();
        }
    }
}

fn with_path_prefix(var: &str, dirs: &[String]) -> Option<String> {
    if dirs.is_empty() {
        return None;
    }
    let sep = if cfg!(windows) { ';' } else { ':' };
    let old = std::env::var(var).unwrap_or_default();
    let mut parts = dirs.to_vec();
    for p in old.split(sep) {
        if !p.is_empty() && !parts.iter().any(|x| x == p) {
            parts.push(p.to_string());
        }
    }
    Some(parts.join(&sep.to_string()))
}

/// Add a sandbox-installed toolchain (`<sandbox>/toolchain`) to the host
/// process environment without changing the caller's shell.
fn configure_sandbox_toolchain(command: &mut Command, sandbox: &str) {
    let root = std::path::Path::new(sandbox).join("toolchain");
    if !root.is_dir() {
        return;
    }
    let mut bins: Vec<String> = Vec::new();
    for rel in ["usr/bin", "usr/sbin", "bin", "sbin", "usr/libexec/swift/bin"] {
        let dir = root.join(rel);
        if dir.is_dir() {
            bins.push(dir.display().to_string());
        }
    }
    if let Ok(entries) = std::fs::read_dir(root.join("usr/lib/jvm")) {
        let mut jvms: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        jvms.sort();
        for jvm in &jvms {
            let bin = jvm.join("bin");
            if bin.is_dir() {
                bins.push(bin.display().to_string());
            }
        }
        if let Some(jvm) = jvms.iter().rev().find(|j| j.join("bin/java").is_file()) {
            command.env("JAVA_HOME", jvm);
        }
    }
    if let Some(path) = with_path_prefix("PATH", &bins) {
        command.env("PATH", path);
    }
    let mut libs: Vec<String> = Vec::new();
    for rel in [
        "usr/lib/swift/linux",
        "usr/lib/x86_64-linux-gnu",
        "lib/x86_64-linux-gnu",
        "usr/lib/aarch64-linux-gnu",
        "lib/aarch64-linux-gnu",
        "usr/lib",
        "lib",
    ] {
        let dir = root.join(rel);
        if dir.is_dir() {
            libs.push(dir.display().to_string());
        }
    }
    let sandbox_root = std::path::Path::new(sandbox);
    for rel in [
        "usr/lib/x86_64-linux-gnu",
        "usr/lib/aarch64-linux-gnu",
        "usr/lib",
        "lib",
    ] {
        let dir = sandbox_root.join(rel);
        if dir.is_dir() {
            libs.push(dir.display().to_string());
        }
    }
    if let Some(ld) = with_path_prefix("LD_LIBRARY_PATH", &libs) {
        command.env("LD_LIBRARY_PATH", ld);
    }
    let mut ruby: Vec<String> = Vec::new();
    for rel in [
        "usr/lib/ruby",
        "usr/lib/x86_64-linux-gnu/ruby",
        "usr/lib/aarch64-linux-gnu/ruby",
    ] {
        let dir = root.join(rel);
        if !dir.is_dir() {
            continue;
        }
        ruby.push(dir.display().to_string());
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        children.sort();
        for child in children {
            let is_gems = child
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "gems" || n == "vendor_ruby");
            ruby.push(child.display().to_string());
            if is_gems {
                if let Ok(grand) = std::fs::read_dir(&child) {
                    let mut g: Vec<_> = grand
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .collect();
                    g.sort();
                    ruby.extend(g.into_iter().map(|p| p.display().to_string()));
                }
            }
        }
    }
    if let Some(rubylib) = with_path_prefix("RUBYLIB", &ruby) {
        command.env("RUBYLIB", rubylib);
    }
    if root.join("usr/share/lua/5.4").is_dir() {
        let p = root.display();
        let lua_path = format!(
            "{p}/usr/share/lua/5.4/?.lua;{p}/usr/share/lua/5.4/?/init.lua;{p}/usr/local/share/lua/5.4/?.lua;{p}/usr/local/share/lua/5.4/?/init.lua;;"
        );
        let lua_cpath = format!(
            "{p}/usr/lib/x86_64-linux-gnu/lua/5.4/?.so;{p}/usr/lib/lua/5.4/?.so;{p}/usr/local/lib/lua/5.4/?.so;;"
        );
        command.env("LUA_PATH", lua_path);
        command.env("LUA_CPATH", lua_cpath);
    }
}

fn start_host(language: &str, sandbox: &str) -> Result<HostProcess, String> {
    let script = bridge_scripts::loader_script(language);
    if script.is_empty() {
        return Err(format!("no loader script for {language}"));
    }
    let (program, flags) = bridge_scripts::bridge_interpreter(language)
        .ok_or_else(|| format!("no host interpreter for {language}"))?;
    let mut command = Command::new(program);
    command.args(flags);
    if language == "csharp" {
        // `dotnet run` builds the sandbox project; put the loader at its
        // Program.cs entry point so package references apply.
        let file = std::path::Path::new(sandbox).join("Program.cs");
        std::fs::write(&file, &script)
            .map_err(|e| format!("cannot write bridge loader script: {e}"))?;
    } else if let Some(ext) = bridge_scripts::bridge_loader_extension(language) {
        let dir = std::env::temp_dir().join(format!("press-bridge-{}-{}", std::process::id(), language));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create bridge loader dir: {e}"))?;
        let name = if ext == "java" { "PressBridge.java".to_string() } else { format!("loader.{ext}") };
        let file = dir.join(name);
        std::fs::write(&file, &script)
            .map_err(|e| format!("cannot write bridge loader script: {e}"))?;
        command.arg(&file);
    } else {
        command.arg(&script);
    }
    configure_sandbox_toolchain(&mut command, sandbox);
    if language == "csharp" {
        command.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1");
        command.env("DOTNET_NOLOGO", "1");
        command.env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1");
        command.env("DOTNET_CLI_HOME", std::path::Path::new(sandbox).join(".dotnet"));
        command.env("NUGET_PACKAGES", std::path::Path::new(sandbox).join("nuget"));
    }
    command
        .current_dir(sandbox)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    let stdin = child.stdin.take().ok_or("host process has no stdin")?;
    let stdout = child.stdout.take().ok_or("host process has no stdout")?;
    Ok(HostProcess {
        language: language.to_string(),
        child,
        stdin,
        stdout: BufReader::new(stdout),
    })
}

fn close_host(mut host: HostProcess) {
    let _ = host.child.kill();
    let _ = host.child.wait();
}

fn call_host(
    host: &mut HostProcess,
    library: &str,
    function: &str,
    args: &[Json],
) -> Result<Json, String> {
    let mut line = String::from("{\"library\":");
    push_json_string(&mut line, library);
    line.push_str(",\"fn\":");
    push_json_string(&mut line, function);
    line.push_str(",\"args\":[");
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        push_json(&mut line, arg);
    }
    line.push_str("]}");
    writeln!(host.stdin, "{line}").map_err(|e| format!("write failed: {e}"))?;
    host.stdin
        .flush()
        .map_err(|e| format!("flush failed: {e}"))?;
    let mut reply = String::new();
    let n = host
        .stdout
        .read_line(&mut reply)
        .map_err(|e| format!("read failed: {e}"))?;
    if n == 0 {
        return Err(format!("host process for {} exited", host.language));
    }
    let mut parser = Parser {
        bytes: reply.trim().as_bytes(),
        pos: 0,
    };
    let value = parser
        .parse_value()
        .map_err(|e| format!("bad reply: {e}"))?;
    let Json::Object(fields) = value else {
        return Err("bad reply: not an object".to_string());
    };
    let ok = fields
        .iter()
        .find(|(k, _)| k == "ok")
        .map(|(_, v)| matches!(v, Json::Bool(true)))
        .unwrap_or(false);
    if ok {
        Ok(fields
            .iter()
            .find(|(k, _)| k == "value")
            .map(|(_, v)| v.clone())
            .unwrap_or(Json::Null))
    } else {
        let msg = fields
            .iter()
            .find(|(k, _)| k == "error")
            .map(|(_, v)| match v {
                Json::Str(s) => s.clone(),
                _ => "host call failed".to_string(),
            })
            .unwrap_or_else(|| "host call failed".to_string());
        Err(msg)
    }
}

#[derive(Clone, Debug)]
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_json(out: &mut String, value: &Json) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Number(n) => {
            if n.is_finite() {
                out.push_str(&format!("{n}"));
            } else {
                out.push_str("null");
            }
        }
        Json::Str(s) => push_json_string(out, s),
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json(out, item);
            }
            out.push(']');
        }
        Json::Object(fields) => {
            out.push('{');
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_string(out, k);
                out.push(':');
                push_json(out, v);
            }
            out.push('}');
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }
    fn parse_value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err("unexpected end".to_string());
        };
        match b {
            b'"' => self.parse_string().map(Json::Str),
            b'{' => {
                self.pos += 1;
                let mut fields = Vec::new();
                self.skip_ws();
                if self.bytes.get(self.pos) == Some(&b'}') {
                    self.pos += 1;
                    return Ok(Json::Object(fields));
                }
                loop {
                    self.skip_ws();
                    let key = self.parse_string()?;
                    self.skip_ws();
                    if self.bytes.get(self.pos) != Some(&b':') {
                        return Err("expected ':'".to_string());
                    }
                    self.pos += 1;
                    let value = self.parse_value()?;
                    fields.push((key, value));
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err("expected ',' or '}'".to_string()),
                    }
                }
                Ok(Json::Object(fields))
            }
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.bytes.get(self.pos) == Some(&b']') {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                loop {
                    items.push(self.parse_value()?);
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err("expected ',' or ']'".to_string()),
                    }
                }
                Ok(Json::Array(items))
            }
            b't' if self.bytes[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(Json::Bool(true))
            }
            b'f' if self.bytes[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(Json::Bool(false))
            }
            b'n' if self.bytes[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(Json::Null)
            }
            _ => self.parse_number(),
        }
    }
    fn parse_string(&mut self) -> Result<String, String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("expected string".to_string());
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err("bad escape".to_string());
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut code = 0u32;
                            for _ in 0..4 {
                                let Some(&h) = self.bytes.get(self.pos) else {
                                    return Err("bad unicode escape".to_string());
                                };
                                self.pos += 1;
                                let d = (h as char).to_digit(16).ok_or("bad unicode escape")?;
                                code = code * 16 + d;
                            }
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                        _ => return Err("bad escape".to_string()),
                    }
                }
                _ => {
                    // Decode UTF-8 safely by taking the remaining valid prefix.
                    let start = self.pos - 1;
                    let len = utf8_len(b);
                    let end = (start + len).min(self.bytes.len());
                    if let Ok(s) = std::str::from_utf8(&self.bytes[start..end]) {
                        out.push_str(s);
                        self.pos = end;
                    }
                }
            }
        }
        Err("unterminated string".to_string())
    }
    fn parse_number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "bad number".to_string())?;
        text.parse::<f64>()
            .map(Json::Number)
            .map_err(|_| "bad number".to_string())
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

fn press_to_json(value: press_val) -> Json {
    if is_number(value) {
        let f = f64::from_bits(value);
        if f.is_finite() {
            Json::Number(f)
        } else {
            Json::Null
        }
    } else {
        match tag_of(value) {
            TAG_BOOL_TRUE => Json::Bool(true),
            TAG_BOOL_FALSE => Json::Bool(false),
            TAG_NULL => Json::Null,
            TAG_STR => {
                let bits = value & crate::value::PAYLOAD_MASK;
                let ptr = bits as usize as *const c_char;
                if ptr.is_null() {
                    Json::Str(String::new())
                } else {
                    Json::Str(unsafe { c_str(ptr) }.to_string_lossy().into_owned())
                }
            }
            TAG_ARRAY => {
                let bits = value & crate::value::PAYLOAD_MASK;
                let ptr = bits as usize as *const u64;
                if ptr.is_null() {
                    return Json::Array(Vec::new());
                }
                let len = unsafe { *(ptr as *const i64) };
                let mut items = Vec::new();
                if len > 0 {
                    for i in 0..len as usize {
                        let elem = unsafe { *ptr.add(1 + i) };
                        items.push(press_to_json(elem));
                    }
                }
                Json::Array(items)
            }
            TAG_OBJECT => {
                let bits = value & crate::value::PAYLOAD_MASK;
                let ptr = bits as usize as *const u64;
                if ptr.is_null() {
                    return Json::Object(Vec::new());
                }
                let count = unsafe { *(ptr as *const i64) };
                let table = unsafe { *ptr.add(2) } as *const u64;
                let mut fields = Vec::new();
                if count > 0 && !table.is_null() {
                    for i in 0..count as usize {
                        let key = unsafe { *table.add(2 * i) };
                        let val = unsafe { *table.add(2 * i + 1) };
                        let key_str = if tag_of(key) == TAG_STR {
                            let kp = (key & crate::value::PAYLOAD_MASK) as usize as *const c_char;
                            if kp.is_null() {
                                String::new()
                            } else {
                                unsafe { c_str(kp) }.to_string_lossy().into_owned()
                            }
                        } else {
                            String::new()
                        };
                        fields.push((key_str, press_to_json(val)));
                    }
                }
                Json::Object(fields)
            }
            _ => Json::Null,
        }
    }
}

/// Copy a string into an ARC block (kind TAG_STR) so generated code can
/// release values nested in arrays and objects safely.
fn arc_string(s: &str) -> press_val {
    let bytes = s.as_bytes();
    let payload = crate::arc::arc_alloc(bytes.len() + 1, TAG_STR as u16);
    if payload.is_null() {
        return encode(TAG_NULL, 0);
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), payload, bytes.len());
        *payload.add(bytes.len()) = 0;
    }
    encode(TAG_STR, payload as u64)
}

fn json_to_press(value: &Json) -> press_val {
    json_to_press_at(value, true)
}

fn json_to_press_at(value: &Json, top: bool) -> press_val {
    match value {
        Json::Null => encode(TAG_NULL, 0),
        Json::Bool(true) => encode(TAG_BOOL_TRUE, 0),
        Json::Bool(false) => encode(TAG_BOOL_FALSE, 0),
        Json::Number(n) => n.to_bits(),
        Json::Str(s) => {
            if top {
                // Top-level strings are copied into a press ARC block by the
                // generated foreign-call wrapper, so a plain C string is fine.
                let mut bytes = s.as_bytes().to_vec();
                bytes.push(0);
                let leaked = Box::leak(bytes.into_boxed_slice());
                encode(TAG_STR, leaked.as_ptr() as u64)
            } else {
                arc_string(s)
            }
        }
        Json::Array(items) => {
            let payload = crate::arc::arc_alloc((1 + items.len()) * 8, TAG_ARRAY as u16);
            if payload.is_null() {
                return encode(TAG_NULL, 0);
            }
            let slots = payload as *mut u64;
            unsafe {
                *slots = items.len() as u64;
                for (i, item) in items.iter().enumerate() {
                    *slots.add(1 + i) = json_to_press_at(item, false);
                }
            }
            encode(TAG_ARRAY, payload as u64)
        }
        Json::Object(fields) => {
            let payload = crate::arc::arc_alloc(crate::arc::OBJECT_HEADER_WORDS * 8, TAG_OBJECT as u16);
            if payload.is_null() {
                return encode(TAG_NULL, 0);
            }
            let table = unsafe { crate::arc::object_table_alloc(fields.len()) };
            if table.is_null() {
                return encode(TAG_NULL, 0);
            }
            let slots = payload as *mut u64;
            unsafe {
                *slots = fields.len() as u64;
                *slots.add(1) = fields.len() as u64;
                *slots.add(2) = table as u64;
                for (i, (key, val)) in fields.iter().enumerate() {
                    *table.add(2 * i) = arc_string(key);
                    *table.add(2 * i + 1) = json_to_press_at(val, false);
                }
            }
            encode(TAG_OBJECT, payload as u64)
        }
    }
}

extern "C" {
    #[cfg(target_os = "linux")]
    fn gettid() -> i32;
    #[cfg(target_os = "macos")]
    fn pthread_main_np() -> i32;
}

/// The initial thread uses one persistent host process; spawned threads get a
/// short-lived host process per call.
fn is_main_thread() -> bool {
    #[cfg(target_os = "linux")]
    {
        unsafe { gettid() as u32 == std::process::id() }
    }
    #[cfg(target_os = "macos")]
    {
        unsafe { pthread_main_np() != 0 }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        true
    }
}

/// Call one member in a host package. `args` holds up to two press values.
/// The first call on the main thread starts one persistent host process for
/// the language; a spawned thread gets a short-lived process per call.
///
/// # Safety
/// All strings must be valid NUL-terminated C strings; `args` must hold
/// `argc` press values.
#[no_mangle]
pub unsafe extern "C" fn press_rt_bridge_call(
    language: *const c_char,
    library: *const c_char,
    function: *const c_char,
    sandbox: *const c_char,
    argc: u32,
    args: *const press_val,
) -> press_val {
    let language = unsafe { c_str(language) }.to_string_lossy().into_owned();
    let library = unsafe { c_str(library) }.to_string_lossy().into_owned();
    let function = unsafe { c_str(function) }.to_string_lossy().into_owned();
    let sandbox = unsafe { c_str(sandbox) }.to_string_lossy().into_owned();
    if function.is_empty() {
        return error_value("bridge call has no member name");
    }
    let mut jargs = Vec::new();
    for i in 0..(argc as usize).min(2) {
        let value = if args.is_null() {
            0
        } else {
            unsafe { *args.add(i) }
        };
        jargs.push(press_to_json(value));
    }
    if !CLEANUP_REGISTERED.swap(true, Ordering::SeqCst) {
        crate::sys::ignore_sigpipe();
        unsafe { atexit(cleanup) };
    }
    let is_main = is_main_thread();
    let result = if is_main {
        let mut map = bridges().lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&language) {
            match start_host(&language, &sandbox) {
                Ok(host) => {
                    map.insert(language.clone(), host);
                }
                Err(e) => {
                    return error_value(&format!("bridge {language}: {e}"));
                }
            }
        }
        let host = map.get_mut(&language).unwrap();
        let outcome = call_host(host, &library, &function, &jargs);
        if outcome.is_err() {
            if let Some(mut dead) = map.remove(&language) {
                close_host(dead);
            }
        }
        outcome
    } else {
        match start_host(&language, &sandbox) {
            Ok(mut host) => {
                let outcome = call_host(&mut host, &library, &function, &jargs);
                close_host(host);
                outcome
            }
            Err(e) => Err(e),
        }
    };
    match result {
        Ok(value) => json_to_press(&value),
        Err(e) => error_value(&format!("bridge {language}: {e}")),
    }
}
