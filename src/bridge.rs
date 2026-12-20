//! Native-package host bridge helpers (docs/wasm-every-language-plan.md).
//!
//! A stolen library that contains native files (a Python C extension, a Node
//! addon, a Ruby extension, a JNI library, ...) cannot be lowered to WASM by a
//! script frontend. The build sends it through the host bridge instead: a
//! persistent host process per language runs the real installed package, and
//! short-lived host processes serve calls on spawned threads.
//!
//! The generic loader scripts live inside the `rho` binary and are passed to
//! the host interpreter. They speak a small JSON-lines protocol on stdin and
//! stdout (`{"fn": "...", "args": [...]}` -> `{"ok": ..., "value": ...}`).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// True when `path` looks like a compiled native extension for `language`.
pub fn is_native_extension(language: &str, path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match language {
        "python" | "python-binary" | "python-wheel" => {
            matches!(ext, "so" | "pyd" | "dll" | "dylib")
        }
        "ruby" => matches!(ext, "so" | "bundle" | "dll" | "dylib"),
        "lua" => matches!(ext, "so" | "dll" | "dylib"),
        "javascript" | "typescript" => matches!(ext, "node" | "so" | "dll" | "dylib"),
        "java" | "kotlin" => matches!(ext, "so" | "jnilib" | "dll" | "dylib"),
        "c" | "cpp" | "rust" | "go" | "swift" | "csharp" | "php" => {
            matches!(ext, "so" | "a" | "o" | "dll" | "dylib" | "obj")
        }
        _ => matches!(ext, "so" | "dll" | "dylib"),
    }
}

/// Sorted relative paths of native files under `root` for `language`.
pub fn native_files(language: &str, root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.'))
                {
                    continue;
                }
                pending.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                if is_native_extension(language, &rel) {
                    out.push(rel);
                }
            }
        }
    }
    out.sort();
    out
}

/// The `rho.list` `bridge` spelling for one package.
pub fn bridge_key(language: &str, library: &str) -> String {
    format!("{language}:{library}")
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Directories/files that belong to one library. A package can be a file
/// (`lib.py`), a directory (`lib/__init__.py`) or nested under the
/// ecosystem's package tree. If nothing matches, scan the whole sandbox.
fn library_roots(root: &Path, library: &str, exts: &[&str]) -> Vec<PathBuf> {
    let wanted = [
        library.to_string(),
        library.replace('-', "_"),
        library.replace('_', "-"),
    ];
    let mut hits: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = pending.pop() {
        if depth > 5 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "__pycache__" || name == "target" {
                continue;
            }
            if path.is_dir() {
                if wanted.iter().any(|w| w == &name) {
                    hits.push(path);
                } else {
                    pending.push((path, depth + 1));
                }
            } else if path.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if exts.contains(&ext.as_str()) && wanted.iter().any(|w| w == stem) {
                    hits.push(path);
                }
            }
        }
    }
    hits.sort();
    hits.dedup();
    if hits.is_empty() {
        vec![root.to_path_buf()]
    } else {
        hits
    }
}

/// Scan installed library sources for likely member names. The build sends
/// the result to the frontend and writes it to `pressINDEX`.
pub fn scan_library_members(language: &str, root: &Path, library: &str) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    let exts: &[&str] = match language {
        "python" | "python-binary" | "python-wheel" => &["py"],
        "ruby" => &["rb"],
        "lua" => &["lua"],
        "javascript" => &["js", "mjs", "cjs"],
        "typescript" => &["ts", "tsx", "js"],
        "java" => &["java"],
        "kotlin" => &["kt", "kts"],
        "c" | "cpp" => &["c", "cc", "cpp", "cxx", "h", "hpp"],
        "rust" => &["rs"],
        "go" => &["go"],
        "csharp" => &["cs"],
        "php" => &["php"],
        "swift" => &["swift"],
        _ => &[],
    };
    if exts.is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let mut pending: Vec<PathBuf> = library_roots(root, library, exts);
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.') || n == "__pycache__")
                {
                    continue;
                }
                pending.push(path);
            } else if path.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !exts.contains(&ext.as_str()) {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                for line in text.lines() {
                    let line = line.trim();
                    let candidate = match language {
                        "python" | "python-binary" | "python-wheel" => line
                            .strip_prefix("def ")
                            .or_else(|| line.strip_prefix("async def "))
                            .and_then(|rest| rest.split('(').next()),
                        "ruby" => line
                            .strip_prefix("def ")
                            .map(|rest| rest.trim_start_matches("self."))
                            .and_then(|rest| rest.split(['(', ' ', ';']).next()),
                        "lua" => line
                            .strip_prefix("function ")
                            .or_else(|| line.strip_prefix("local function "))
                            .and_then(|rest| rest.split('(').next()),
                        "javascript" | "typescript" => line
                            .strip_prefix("export function ")
                            .or_else(|| line.strip_prefix("async function "))
                            .or_else(|| line.strip_prefix("function "))
                            .and_then(|rest| rest.split('(').next()),
                        "java" | "kotlin" | "c" | "cpp" | "csharp" | "swift" => {
                            if !line.contains('(')
                                || line.ends_with(';')
                                || line.starts_with("//")
                                || line.starts_with('#')
                                || line.starts_with("if ")
                                || line.starts_with("for ")
                                || line.starts_with("while ")
                                || line.starts_with("return ")
                                || line.starts_with("switch ")
                            {
                                None
                            } else {
                                let before = line.split('(').next().unwrap_or("");
                                let before = before
                                    .strip_prefix("function ")
                                    .or_else(|| before.strip_prefix("func "))
                                    .unwrap_or(before);
                                before.split_whitespace().last()
                            }
                        }
                        "rust" => line
                            .strip_prefix("pub fn ")
                            .or_else(|| line.strip_prefix("pub async fn "))
                            .or_else(|| line.strip_prefix("fn "))
                            .or_else(|| line.strip_prefix("async fn "))
                            .and_then(|rest| rest.split('(').next()),
                        "go" => line
                            .strip_prefix("func ")
                            .and_then(|rest| rest.split('(').next())
                            .map(|rest| rest.split_whitespace().last().unwrap_or(rest)),
                        "php" => line
                            .strip_prefix("function ")
                            .and_then(|rest| rest.split('(').next()),
                        _ => None,
                    };
                    if let Some(name) = candidate {
                        let name = name.trim();
                        if is_identifier(name)
                            && !matches!(
                                name,
                                "if" | "for" | "while" | "switch" | "catch" | "new"
                            )
                        {
                            names.insert(name.to_string());
                        }
                    }
                }
            }
        }
    }
    if names.is_empty() {
        // Fall back to the package name as a single member so the module
        // still carries the library identity.
        if is_identifier(library) {
            names.insert(library.replace('-', "_"));
        }
    }
    names.into_iter().collect()
}

/// One persistent host process per language started by the shared runtime.
/// The process runs the embedded loader script in `sandbox` and speaks the
/// JSON-lines protocol on stdin/stdout.
pub struct HostBridge {
    language: String,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

pub use crate::bridge_scripts::{bridge_interpreter, loader_script};

impl HostBridge {
    /// Start the persistent host process for one language in `sandbox`.
    pub fn start(language: &str, sandbox: &Path) -> Result<Self, String> {
        let script = loader_script(language);
        if script.is_empty() {
            return Err(format!("bridge: no loader script for {language}"));
        }
        let (program, flags) = bridge_interpreter(language)
            .ok_or_else(|| format!("bridge: no host interpreter for {language}"))?;
        let mut command = Command::new(program);
        command.args(flags).arg(&script).current_dir(sandbox);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        let mut child = command
            .spawn()
            .map_err(|e| format!("bridge: cannot start {program}: {e}"))?;
        let stdin = child.stdin.take().ok_or("bridge: no stdin")?;
        let stdout = child.stdout.take().ok_or("bridge: no stdout")?;
        Ok(Self {
            language: language.to_string(),
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    /// Send one call to the persistent host process and read its reply.
    pub fn call(
        &mut self,
        library: &str,
        function: &str,
        args: &[serde_json::Value],
    ) -> Result<serde_json::Value, String> {
        let request = serde_json::json!({
            "library": library,
            "fn": function,
            "args": args,
        });
        writeln!(self.stdin, "{}", request).map_err(|e| format!("bridge: write failed: {e}"))?;
        self.stdin.flush().map_err(|e| format!("bridge: flush failed: {e}"))?;
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("bridge: read failed: {e}"))?;
        if n == 0 {
            return Err(format!(
                "bridge: host process for {} exited",
                self.language
            ));
        }
        let reply: serde_json::Value = serde_json::from_str(line.trim())
            .map_err(|e| format!("bridge: bad reply: {e}"))?;
        if reply.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(reply.get("value").cloned().unwrap_or(serde_json::Value::Null))
        } else {
            Err(format!(
                "bridge: {}",
                reply
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("host call failed")
            ))
        }
    }

    /// Close the persistent host process.
    pub fn close(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Built-in shim exports present in every guest module.
pub const BUILTIN_EXPORTS: &[&str] = &[
    "inc",
    "add",
    "concat",
    "print",
    "raise",
    "release",
];

/// The deterministic export list the frontend emits for one library:
/// built-ins, scanned members (excluding built-ins), then `dispatch`.
pub fn guest_export_names(members: &[String]) -> Vec<String> {
    let mut out: Vec<String> = BUILTIN_EXPORTS.iter().map(|s| s.to_string()).collect();
    let mut filtered: Vec<String> = members
        .iter()
        .filter(|m| !BUILTIN_EXPORTS.contains(&m.as_str()) && m.as_str() != "dispatch")
        .cloned()
        .collect();
    filtered.sort();
    filtered.dedup();
    out.extend(filtered);
    out.push("dispatch".to_string());
    out
}

/// Sanitize a language/library/member name for an LLVM symbol.
pub fn symbol_part(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The per-library import symbol the guest binds `env.press_bridge_call` to.
pub fn support_symbol(language: &str, library: &str) -> String {
    format!(
        "press_bridge_{}_{}$invoke",
        symbol_part(language),
        symbol_part(library)
    )
}

fn params_arity(params: &str) -> usize {
    let p = params.trim();
    if p.is_empty() {
        return 0;
    }
    let mut depth = 0i32;
    let mut count = 1usize;
    for c in p.chars() {
        match c {
            '(' | '[' | '<' => depth += 1,
            ')' | ']' | '>' => depth -= 1,
            ',' if depth == 0 => count += 1,
            _ => {}
        }
    }
    // Python instance methods: drop a leading `self` / `cls` parameter.
    let first = p
        .split(|c: char| c == ',' || c.is_whitespace() || c == ':')
        .next()
        .unwrap_or("");
    if matches!(first, "self" | "cls" | "$self" | "&self" | "&mut self") && count > 0 {
        count -= 1;
    }
    count
}

/// Scanned member names with their likely argument counts. Fallback is 2
/// (the generic `(press_val, press_val) -> press_val` guest signature).
pub fn scan_library_arities(
    language: &str,
    root: &Path,
    library: &str,
) -> Vec<(String, usize)> {
    let names = scan_library_members(language, root, library);
    let mut arities: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let exts: &[&str] = match language {
        "python" | "python-binary" | "python-wheel" => &["py"],
        "ruby" => &["rb"],
        "lua" => &["lua"],
        "javascript" => &["js", "mjs", "cjs"],
        "typescript" => &["ts", "tsx", "js"],
        "java" | "kotlin" => &["java", "kt", "kts"],
        "c" | "cpp" => &["c", "cc", "cpp", "cxx", "h", "hpp"],
        "rust" => &["rs"],
        "go" => &["go"],
        "csharp" => &["cs"],
        "php" => &["php"],
        "swift" => &["swift"],
        _ => &[],
    };
    if !exts.is_empty() && root.is_dir() {
        let mut pending: Vec<PathBuf> = library_roots(root, library, exts);
        while let Some(dir) = pending.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with('.') || n == "__pycache__" || n == "target")
                    {
                        continue;
                    }
                    pending.push(path);
                } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if !exts.contains(&ext.to_ascii_lowercase().as_str()) {
                        continue;
                    }
                    let Ok(text) = fs::read_to_string(&path) else {
                        continue;
                    };
                    for line in text.lines() {
                        let line = line.trim();
                        let candidate = line
                            .strip_prefix("def ")
                            .or_else(|| line.strip_prefix("async def "))
                            .or_else(|| line.strip_prefix("function "))
                            .or_else(|| line.strip_prefix("export function "))
                            .or_else(|| line.strip_prefix("export async function "))
                            .or_else(|| line.strip_prefix("local function "))
                            .or_else(|| line.strip_prefix("fn "))
                            .or_else(|| line.strip_prefix("pub fn "))
                            .or_else(|| line.strip_prefix("pub async fn "))
                            .or_else(|| line.strip_prefix("async fn "))
                            .or_else(|| line.strip_prefix("func "))
                            .or_else(|| line.strip_prefix("fun "))
                            .or_else(|| line.strip_prefix("public "));
                        let candidate = candidate.or_else(|| {
                            if matches!(
                                language,
                                "c" | "cpp" | "java" | "kotlin" | "csharp" | "swift" | "php"
                            ) && line.contains('(')
                                && !line.ends_with(';')
                                && !line.starts_with("//")
                                && !line.starts_with('#')
                                && !line.starts_with("if ")
                                && !line.starts_with("for ")
                                && !line.starts_with("while ")
                                && !line.starts_with("return ")
                                && !line.starts_with("switch ")
                            {
                                Some(line)
                            } else {
                                None
                            }
                        });
                        let Some(rest) = candidate else { continue };
                        let Some(open) = rest.find('(') else { continue };
                        let before = rest[..open].trim();
                        let name = before
                            .split_whitespace()
                            .last()
                            .unwrap_or("")
                            .trim_start_matches("fn");
                        if !names.iter().any(|n| n == name) {
                            continue;
                        }
                        let after = &rest[open + 1..];
                        let mut depth = 0i32;
                        let mut end = after.len();
                        for (i, c) in after.char_indices() {
                            match c {
                                '(' => depth += 1,
                                ')' => {
                                    if depth == 0 {
                                        end = i;
                                        break;
                                    }
                                    depth -= 1;
                                }
                                _ => {}
                            }
                        }
                        let params = &after[..end];
                        arities.insert(name.to_string(), params_arity(params));
                    }
                }
            }
        }
    }
    names
        .into_iter()
        .map(|name| {
            let arity = arities.get(&name).copied().unwrap_or(2).min(2);
            (name, arity)
        })
        .collect()
}

/// Emit one support object per bridged library. The guest imports
/// `env.press_bridge_call`; this object binds that import to
/// [`support_symbol`], which maps a member index to its name and calls the
/// linked runtime's `press_rt_bridge_call`.
pub fn emit_bridge_support_object(
    path: &Path,
    language: &str,
    library: &str,
    sandbox: &Path,
    members: &[(String, usize)],
) -> Result<(), String> {
    use inkwell::context::Context;
    use inkwell::values::{BasicMetadataValueEnum, BasicValueEnum};
    use inkwell::AddressSpace;

    let ctx = Context::create();
    let module = ctx.create_module(&format!("press-bridge-{language}-{library}"));
    let builder = ctx.create_builder();
    let i32t = ctx.i32_type();
    let i64t = ctx.i64_type();
    let i8p = ctx.ptr_type(AddressSpace::default());
    let i64p = i64t.ptr_type(AddressSpace::default());

    let bridge_ty = i64t.fn_type(
        &[
            i8p.into(),
            i8p.into(),
            i8p.into(),
            i8p.into(),
            i32t.into(),
            i64p.into(),
        ],
        false,
    );
    let bridge_fn = module.add_function("press_rt_bridge_call", bridge_ty, None);

    let invoke_ty = i64t.fn_type(&[i32t.into(), i64t.into(), i64t.into()], false);
    let invoke = module.add_function(&support_symbol(language, library), invoke_ty, None);
    invoke
        .as_global_value()
        .set_visibility(inkwell::GlobalVisibility::Hidden);

    let gstr = |name: &str, value: &str| -> inkwell::values::GlobalValue {
        let mut bytes: Vec<u8> = value.as_bytes().to_vec();
        bytes.push(0);
        let vals: Vec<_> = bytes.iter().map(|b| ctx.i8_type().const_int(*b as u64, false)).collect();
        let g = module.add_global(ctx.i8_type().array_type(bytes.len() as u32), None, name);
        g.set_initializer(&ctx.i8_type().const_array(&vals));
        g.set_constant(true);
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        g.set_linkage(inkwell::module::Linkage::Internal);
        g
    };
    let lang_g = gstr("bridge_lang", language);
    let lib_g = gstr("bridge_lib", library);
    let sandbox_g = gstr("bridge_sandbox", &sandbox.display().to_string());
    let empty_g = gstr("bridge_empty", "");
    let fn_globals: Vec<inkwell::values::GlobalValue> = members
        .iter()
        .enumerate()
        .map(|(i, (name, _))| gstr(&format!("bridge_fn_{i}"), name))
        .collect();

    let entry = ctx.append_basic_block(invoke, "entry");
    builder.position_at_end(entry);
    let fn_id = invoke.get_nth_param(0).unwrap().into_int_value();
    let a = invoke.get_nth_param(1).unwrap().into_int_value();
    let b = invoke.get_nth_param(2).unwrap().into_int_value();
    let args_ty = i64t.array_type(2);
    let args = builder.build_alloca(args_ty, "bridge_args").unwrap();
    let zero = i64t.const_int(0, false);
    let one = i64t.const_int(1, false);
    let a_ptr = unsafe { builder.build_gep(i64t, args, &[zero.into()], "a_ptr") }.unwrap();
    let b_ptr = unsafe { builder.build_gep(i64t, args, &[one.into()], "b_ptr") }.unwrap();
    builder.build_store(a_ptr, a).unwrap();
    builder.build_store(b_ptr, b).unwrap();

    let mut name_ptr: inkwell::values::PointerValue = if fn_globals.is_empty() {
        empty_g.as_pointer_value()
    } else {
        fn_globals[0].as_pointer_value()
    };
    let mut arity = i32t.const_int(members.first().map(|m| m.1).unwrap_or(0) as u64, false);
    for (i, (_, count)) in members.iter().enumerate().skip(1) {
        let eq = builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                fn_id,
                i32t.const_int(i as u64, false),
                "fn_eq",
            )
            .unwrap();
        let cand = fn_globals[i].as_pointer_value();
        name_ptr = builder
            .build_select(eq, cand, name_ptr, "fn_sel")
            .unwrap()
            .into_pointer_value();
        arity = builder
            .build_select(
                eq,
                i32t.const_int(*count as u64, false),
                arity,
                "arity_sel",
            )
            .unwrap()
            .into_int_value();
    }
    let call = builder
        .build_call(
            bridge_fn,
            &[
                BasicMetadataValueEnum::PointerValue(lang_g.as_pointer_value()),
                BasicMetadataValueEnum::PointerValue(lib_g.as_pointer_value()),
                BasicMetadataValueEnum::PointerValue(name_ptr),
                BasicMetadataValueEnum::PointerValue(sandbox_g.as_pointer_value()),
                BasicMetadataValueEnum::IntValue(arity),
                BasicMetadataValueEnum::PointerValue(args),
            ],
            "bridge_call",
        )
        .map_err(|e| format!("bridge support call failed: {e}"))?;
    let ret: BasicValueEnum = call.try_as_basic_value().basic().unwrap();
    builder
        .build_return(Some(&ret))
        .map_err(|e| format!("bridge support return failed: {e}"))?;
    crate::emit::write_object(&module, path)
        .map_err(|e| format!("bridge support object emission failed: {e}"))
}

/// On a spawned thread, a bridge call uses a separate short-lived host
/// process instead of the shared persistent process.
pub fn bridge_call_on_spawned_thread(
    language: &str,
    library: &str,
    sandbox: &Path,
    function: &str,
    args: &[serde_json::Value],
) -> Result<serde_json::Value, String> {
    let mut bridge = HostBridge::start(language, sandbox)?;
    let result = bridge.call(library, function, args);
    bridge.close();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_extensions_are_language_specific() {
        assert!(is_native_extension("python", "pkg/_speedups.so"));
        assert!(is_native_extension("python", "pkg/mod.pyd"));
        assert!(is_native_extension("javascript", "node_modules/x/addon.node"));
        assert!(!is_native_extension("python", "pkg/__init__.py"));
        assert!(!is_native_extension("lua", "mod.lua"));
    }

    #[test]
    fn loader_scripts_are_embedded_for_script_languages() {
        for lang in ["python", "javascript", "typescript", "ruby", "lua"] {
            assert!(
                !loader_script(lang).is_empty(),
                "{lang} has no embedded loader script"
            );
        }
    }

    #[test]
    fn bridge_key_is_language_colon_library() {
        assert_eq!(bridge_key("python", "requests"), "python:requests");
    }

    #[test]
    fn python_host_bridge_round_trips_and_spawns_short_lived_process() {
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "press_bridge_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("demo.py"),
            "def add(a, b):\n    return a + b\n",
        )
        .unwrap();
        let mut bridge = HostBridge::start("python", &root).expect("start host bridge");
        let value = bridge
            .call("demo", "add", &[serde_json::json!(2), serde_json::json!(3)])
            .expect("call bridge");
        assert_eq!(value, serde_json::json!(5));
        bridge.close();
        let spawned = bridge_call_on_spawned_thread(
            "python",
            "demo",
            &root,
            "add",
            &[serde_json::json!(4), serde_json::json!(6)],
        )
        .expect("short-lived bridge call");
        assert_eq!(spawned, serde_json::json!(10));
        let _ = fs::remove_dir_all(&root);
    }
}
