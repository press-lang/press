//! Guest ABI helpers shared by the build pipeline.
//!
//! These functions used to live in the native-package host bridge
//! (`src/bridge.rs`). The host bridge is removed: every library is compiled
//! to a WASM guest and lowered through `wasm_lower`. What remains here is
//! source scanning for member names/arities, native-file detection, symbol
//! sanitizing, and the fixed Guest ABI v1 names (see `press.wiki/Guest-ABI.md`).

use std::fs;
use std::path::{Path, PathBuf};

/// Guest ABI v1 import module name.
pub const GUEST_ABI_MODULE: &str = "press";
/// Guest ABI v1 import names (fixed, versioned surface).
pub const GUEST_ABI_IMPORTS: &[&str] = &[
    "press_call",
    "press_callback",
    "press_make_handle",
    "press_release",
    "press_string",
    "press_array",
    "press_object",
    // Process and stdio (#29).
    "press_exec",
    "press_pipe_start",
    "press_pipe_write",
    "press_pipe_read",
    "press_pipe_wait",
    "press_pipe_close",
    // Terminal/TTY (#30).
    "press_term_is_tty",
    "press_term_size",
    "press_term_raw_mode",
    "press_term_write",
    "press_term_poll",
    "press_term_read_key",
    "press_term_mouse",
];

/// Stable callback id for a Press function name (FNV-1a, 64-bit).
///
/// Both the generated host registration and language frontends use this
/// function, so a guest does not need build-specific callback metadata.
pub fn callback_id(name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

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
                    .is_some_and(|n| n.starts_with('.') || n == "toolchain" || n == "target")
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
            if name.starts_with('.')
                || name == "__pycache__"
                || name == "target"
                || name == "toolchain"
            {
                continue;
            }
            if path.is_dir() {
                let rel_norm = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let module_cache_hit = library.contains('/')
                    && (rel_norm.starts_with(&format!("{}@", library))
                        || rel_norm.contains(&format!("/{}@", library)));
                let path_hit = library.contains('/')
                    && (rel_norm == library
                        || rel_norm.ends_with(&format!("/{}", library)));
                let crate_version_hit = wanted.iter().any(|w| {
                    name.strip_prefix(w)
                        .and_then(|rest| rest.strip_prefix('-'))
                        .is_some_and(|rest| {
                            rest.chars().next().is_some_and(|c| c.is_ascii_digit())
                        })
                });
                if wanted.iter().any(|w| w == &name)
                    || module_cache_hit
                    || path_hit
                    || crate_version_hit
                {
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

/// Source file extensions scanned for members in one ecosystem.
fn source_extensions(language: &str) -> &'static [&'static str] {
    match language {
        "python" | "python-binary" | "python-wheel" => &["py"],
        "ruby" => &["rb"],
        "lua" | "lua5" | "lua54" => &["lua"],
        "javascript" => &["js", "mjs", "cjs"],
        "typescript" => &["ts", "tsx", "js"],
        "java" => &["java"],
        "kotlin" => &["kt", "kts", "java"],
        "c" | "cpp" => &["c", "cc", "cpp", "cxx", "h", "hpp"],
        "rust" => &["rs"],
        "go" => &["go"],
        "csharp" => &["cs"],
        "php" => &["php"],
        "swift" => &["swift"],
        _ => &[],
    }
}

/// Every source file that belongs to one library. Handles both a package
/// directory and a single-file module (for example `mylib.py`).
fn library_source_files(language: &str, root: &Path, library: &str) -> Vec<PathBuf> {
    let exts = source_extensions(language);
    if exts.is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let mut files: Vec<PathBuf> = Vec::new();
    for hit in library_roots(root, library, exts) {
        if hit.is_file() {
            if hit
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| exts.contains(&e.to_ascii_lowercase().as_str()))
            {
                files.push(hit);
            }
            continue;
        }
        if !hit.is_dir() {
            continue;
        }
        let mut pending = vec![hit];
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
                        .is_some_and(|n| {
                            n.starts_with('.')
                                || n == "__pycache__"
                                || n == "target"
                                || n == "toolchain"
                        })
                    {
                        continue;
                    }
                    pending.push(path);
                } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    // The C# host loader is written to Program.cs in the
                    // sandbox root; it is not part of any stolen library.
                    if language == "csharp"
                        && path.file_name().and_then(|n| n.to_str()) == Some("Program.cs")
                        && path.parent() == Some(root)
                    {
                        continue;
                    }
                    if language == "go"
                        && path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.ends_with("_test.go"))
                    {
                        continue;
                    }
                    if exts.contains(&ext.to_ascii_lowercase().as_str()) {
                        files.push(path);
                    }
                }
            }
        }
    }
    files.sort();
    files.dedup();
    files
}

/// Parse one source line into `(member name, parameter list)` when it looks
/// like a function definition in the given language.
fn member_signature(language: &str, line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let rest: &str = match language {
        "python" | "python-binary" | "python-wheel" => line
            .strip_prefix("def ")
            .or_else(|| line.strip_prefix("async def "))?,
        "ruby" => line
            .strip_prefix("def ")
            .map(|r| r.trim_start_matches("self."))?,
        "lua" | "lua5" | "lua54" => line
            .strip_prefix("local function ")
            .or_else(|| line.strip_prefix("function "))?,
        "javascript" | "typescript" => {
            if let Some(rest) = line
                .strip_prefix("export async function ")
                .or_else(|| line.strip_prefix("export function "))
                .or_else(|| line.strip_prefix("async function "))
                .or_else(|| line.strip_prefix("function "))
            {
                rest
            } else {
                // `const mul = (a, b) => a * b` / `export const mul = ...`
                let decl = line
                    .strip_prefix("export const ")
                    .or_else(|| line.strip_prefix("export let "))
                    .or_else(|| line.strip_prefix("export var "))
                    .or_else(|| line.strip_prefix("const "))
                    .or_else(|| line.strip_prefix("let "))
                    .or_else(|| line.strip_prefix("var "))?;
                let eq = decl.find('=')?;
                let name = decl[..eq].trim();
                let rhs = decl[eq + 1..].trim_start();
                if !rhs.starts_with('(') && !rhs.starts_with("async (") {
                    return None;
                }
                let open = rhs.find('(')?;
                &rhs[open..]
            }
        }
        "rust" => line
            .strip_prefix("pub async fn ")
            .or_else(|| line.strip_prefix("pub fn "))
            .or_else(|| line.strip_prefix("async fn "))
            .or_else(|| line.strip_prefix("fn "))?,
        "go" => line.strip_prefix("func ")?,
        "php" => {
            let mut rest = line;
            loop {
                let next = rest
                    .strip_prefix("public ")
                    .or_else(|| rest.strip_prefix("protected "))
                    .or_else(|| rest.strip_prefix("private "))
                    .or_else(|| rest.strip_prefix("static "))
                    .or_else(|| rest.strip_prefix("final "))
                    .or_else(|| rest.strip_prefix("abstract "));
                match next {
                    Some(stripped) => rest = stripped.trim_start(),
                    None => break,
                }
            }
            rest.strip_prefix("function ")?
        }
        "java" | "kotlin" | "c" | "cpp" | "csharp" | "swift" => {
            let allow_prototype = language == "c" || language == "cpp";
            if !line.contains('(')
                || (!allow_prototype && line.ends_with(';') && !line.contains("=>"))
                || line.starts_with("//")
                || line.starts_with('#')
                || line.starts_with("if ")
                || line.starts_with("for ")
                || line.starts_with("while ")
                || line.starts_with("return ")
                || line.starts_with("switch ")
            {
                return None;
            }
            let before = line.split('(').next().unwrap_or("").trim();
            let before = before
                .strip_prefix("function ")
                .or_else(|| before.strip_prefix("func "))
                .unwrap_or(before);
            let after_func = before
                .find("func ")
                .map(|idx| &before[idx + 5..])
                .unwrap_or(before);
            let name = after_func
                .split_whitespace()
                .last()
                .unwrap_or(before)
                .trim_start_matches("fn");
            let name = name.split('<').next().unwrap_or(name);
            let open = line.find('(')?;
            let after = &line[open + 1..];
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
            return Some((name.to_string(), after[..end].to_string()));
        }
        _ => return None,
    };
    let open = rest.find('(')?;
    let before = rest[..open].trim();
    let raw_name = if language == "ruby" {
        before.split([' ', ';']).next().unwrap_or("")
    } else {
        before.split_whitespace().last().unwrap_or(before)
    };
    // Drop a module/table/receiver qualifier (`M.greet`, `T.method`) so the
    // scanned member is the callable name the bridge loader looks up.
    let name = raw_name.rsplit('.').next().unwrap_or(raw_name);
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
    Some((name.to_string(), after[..end].to_string()))
}

/// Scan installed library sources for likely member names. The build sends
/// the result to the frontend and writes it to `pressINDEX`.
pub fn scan_library_members(language: &str, root: &Path, library: &str) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for path in library_source_files(language, root, library) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            if let Some((name, _)) = member_signature(language, line) {
                let name = name.trim();
                if is_identifier(name)
                    && !matches!(name, "if" | "for" | "while" | "switch" | "catch" | "new")
                {
                    names.insert(name.to_string());
                }
            }
        }
    }
    names.into_iter().collect()
}

/// One persistent host process per language started by the shared runtime.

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

fn params_arity(params: &str) -> usize {
    let p = params.trim();
    if p.is_empty() || p == "void" {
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
    for path in library_source_files(language, root, library) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let Some((name, params)) = member_signature(language, line) else {
                continue;
            };
            if !names.iter().any(|n| n == &name) {
                continue;
            }
            arities.insert(name, params_arity(&params));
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

