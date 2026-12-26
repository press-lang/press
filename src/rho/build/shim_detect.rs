use super::*;
/// Directories where a distro installs runtime shared objects.
pub(crate) const LIB_DIRS: [&str; 5] = [
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/lib64",
    "/usr/lib",
    "/usr/local/lib",
];

/// Find a linkable shared object starting with `prefix` (`libruby`,
/// `liblua5.4`). An unversioned `.so` dev symlink is preferred; otherwise the
/// newest versioned file is passed to the linker directly, so a missing `-dev`
/// symlink is not fatal.
pub(crate) fn find_shared_library(prefix: &str) -> Option<PathBuf> {
    let mut names: Vec<PathBuf> = Vec::new();
    for dir in LIB_DIRS {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            // Exclude C++ wrapper libraries (e.g. liblua5.4-c++.so) which do
            // not export the C ABI symbols the shim links against.
            if name.starts_with(prefix)
                && name.contains(".so")
                && !name.contains("c++")
                && !name.contains("++")
                && path.is_file()
            {
                names.push(path);
            }
        }
    }
    names.sort();
    names
        .iter()
        .find(|p| p.to_string_lossy().ends_with(".so"))
        .cloned()
        .or_else(|| names.pop())
}

/// Ruby development files: the versioned header directory plus the shared
/// library. Returns `(cflags, ldflags)`.
pub(crate) fn detect_ruby_flags() -> Option<(String, String)> {
    let mut headers: Vec<PathBuf> = Vec::new();
    for root in ["/usr/include", "/usr/local/include"] {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir()
                && name.starts_with("ruby-")
                && (path.join("ruby.h").is_file() || path.join("ruby/ruby.h").is_file())
            {
                headers.push(path);
            }
        }
    }
    headers.sort();
    let header = headers.pop()?;
    let mut cflags = format!("-I{}", header.display());
    // Debian/Ubuntu keep the arch-specific `ruby/config.h` in a multiarch
    // directory (e.g. /usr/include/x86_64-linux-gnu/ruby-3.3.0), not a
    // subdirectory of the header dir. Search a couple of levels deep under
    // the standard include roots for any directory that ships ruby/config.h.
    let mut config_dirs: Vec<PathBuf> = Vec::new();
    for root in ["/usr/include", "/usr/local/include"] {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.join("ruby/config.h").is_file() {
                config_dirs.push(path.clone());
            }
            if let Ok(subentries) = fs::read_dir(&path) {
                for sub in subentries.flatten() {
                    let subpath = sub.path();
                    if subpath.is_dir() && subpath.join("ruby/config.h").is_file() {
                        config_dirs.push(subpath);
                    }
                }
            }
        }
    }
    config_dirs.sort();
    config_dirs.dedup();
    for dir in config_dirs {
        cflags.push_str(&format!(" -I{}", dir.display()));
    }
    // Also cover the legacy layout where config.h lives in a subdir.
    if let Ok(entries) = fs::read_dir(&header) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("ruby/config.h").is_file() {
                cflags.push_str(&format!(" -I{}", path.display()));
            }
        }
    }
    let lib = find_shared_library("libruby")?;
    Some((cflags, lib.display().to_string()))
}

/// Lua development files: the newest installed `lua5.x` header directory and
/// the matching library. Returns `(cflags, ldflags)`.
pub(crate) fn detect_lua_flags() -> Option<(String, String)> {
    let mut headers: Vec<(String, PathBuf)> = Vec::new();
    for root in ["/usr/include", "/usr/local/include"] {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() && name.starts_with("lua5.") && path.join("lua.h").is_file() {
                headers.push((name, path));
            }
        }
    }
    headers.sort();
    let (name, header) = headers.pop()?;
    let lib = find_shared_library(&format!("lib{}", name))?;
    let mut cflags = format!("-I{}", header.display());
    // Debian/Ubuntu may keep a multiarch luaconf include dir.
    for root in [
        "/usr/include/x86_64-linux-gnu",
        "/usr/include/aarch64-linux-gnu",
        "/usr/include/arm-linux-gnueabihf",
        "/usr/local/include",
    ] {
        let p = Path::new(root).join(format!("{}-deb-multiarch.h", name));
        if p.is_file() {
            cflags.push_str(&format!(" -I{}", root));
            break;
        }
    }
    Some((cflags, lib.display().to_string()))
}

/// Wasmtime development files: the `wasmtime.h` header and `libwasmtime`
/// shared library. Returns `(cflags, ldflags)`.
pub(crate) fn detect_wasm_flags() -> Option<(String, String)> {
    let mut header: Option<PathBuf> = None;
    for root in ["/usr/include", "/usr/local/include"] {
        let path = Path::new(root).join("wasmtime.h");
        if path.is_file() {
            header = Some(path);
            break;
        }
        let dir = Path::new(root).join("wasmtime");
        if dir.is_dir() && dir.join("wasmtime.h").is_file() {
            header = Some(dir);
            break;
        }
    }
    let header = header?;
    let lib = find_shared_library("libwasmtime")?;
    let cflags = if header.file_name().as_deref() == Some(std::ffi::OsStr::new("wasmtime.h")) {
        format!("-I{}", header.parent().unwrap().display())
    } else {
        format!("-I{}", header.display())
    };
    Some((cflags, lib.display().to_string()))
}

/// Expand `$VAR` / `${VAR}` in shim compiler and linker flags. This lets one
/// registry entry work with any JDK / Ruby / Lua location; a shim with no
/// development files is a build error, not a runtime discovery.
pub(crate) fn expand_env_vars(text: &str) -> Result<String, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if i + 1 < chars.len() && chars[i + 1] == '{' {
            let rest: String = chars[i + 2..].iter().collect();
            let end = rest
                .find('}')
                .ok_or_else(|| "unterminated ${VAR} in shim flags".to_string())?;
            let name = &rest[..end];
            out.push_str(&lookup_shim_var(name)?);
            i += 2 + end + 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        if end == start {
            out.push('$');
            i += 1;
        } else {
            let name: String = chars[start..end].iter().collect();
            out.push_str(&lookup_shim_var(&name)?);
            i = end;
        }
    }
    Ok(out)
}

/// Escape a path for use inside a C++ string literal passed on the compiler
/// command line.
#[allow(dead_code)]
pub(crate) fn cpp_string_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

pub(crate) fn lookup_shim_var(name: &str) -> Result<String, String> {
    if let Ok(value) = std::env::var(name) {
        return Ok(value);
    }
    match name {
        "JAVA_HOME" => {
            if let Some(home) = detect_java_home() {
                return Ok(home.display().to_string());
            }
            Err(format!(
                "shim flags reference ${} but it is not set and no usable JDK was found",
                name
            ))
        }
        "RUBY_CFLAGS" | "RUBY_LDFLAGS" => {
            let (cflags, ldflags) = detect_ruby_flags().ok_or_else(|| {
                format!(
                    "shim flags reference ${} but no Ruby development files were found \
                     (install ruby-dev / ruby-devel)",
                    name
                )
            })?;
            Ok(if name == "RUBY_CFLAGS" {
                cflags
            } else {
                ldflags
            })
        }
        "LUA_CFLAGS" | "LUA_LDFLAGS" => {
            let (cflags, ldflags) = detect_lua_flags().ok_or_else(|| {
                format!(
                    "shim flags reference ${} but no Lua development files were found \
                     (install liblua5.4-dev / lua-devel)",
                    name
                )
            })?;
            Ok(if name == "LUA_CFLAGS" {
                cflags
            } else {
                ldflags
            })
        }
        "WASMTIME_CFLAGS" | "WASMTIME_LDFLAGS" => {
            let (cflags, ldflags) = detect_wasm_flags().ok_or_else(|| {
                format!(
                    "shim flags reference ${} but no Wasmtime development files were found \
                     (install libwasmtime-dev / wasmtime)",
                    name
                )
            })?;
            Ok(if name == "WASMTIME_CFLAGS" {
                cflags
            } else {
                ldflags
            })
        }
        _ => Err(format!("shim flags reference ${} but it is not set", name)),
    }
}
