// PHP driver (real PHP 8.2 embed runtime compiled to wasm32-wasi)
//
// Included by `press_wasm_frontend.rs`. Library sources are embedded in a
// small C glue module that initializes the PHP embed SAPI (`php_embed_init`)
// inside the WASM reactor and evaluates the sources once. Member calls run
// through `zend_eval_stringl` with real PHP values; legacy exceptions
// (`try`/`catch`, `throw`) use the WASM legacy EH lowering. No PHP process
// runs at run time and no host bridge is used.

/// Prebuilt PHP 8.2.6 embed + wasi-libc archive for wasm32-wasi.
/// Provenance, license and build notes live in `src/backends/php/`.
const PHP_RUNTIME_ARCHIVE: &[u8] = include_bytes!("../../backends/php/libpress_php_rt.a");

const PHP_GLUE_HEAD: &str = r#"typedef __SIZE_TYPE__ size_t;
typedef struct { union { long long lval; double dval; void *ptr; } value; unsigned int type_info; unsigned int u2; } zval;
extern int php_embed_init(int argc, char **argv);
extern int zend_eval_stringl(const char *str, size_t str_len, zval *retval_ptr, const char *string_name);
extern double zval_get_double_func(zval *op);
extern void zval_ptr_dtor(zval *zval_ptr);
extern void zend_clear_exception(void);
struct _zend_module_entry;
typedef struct _zend_module_entry zend_module_entry;
extern int zend_startup_module(zend_module_entry *module);
extern int snprintf(char *str, size_t size, const char *format, ...);
static const char press_php_source[] =
"#;

const PHP_GLUE_TAIL: &str = r#";
static int press_php_ready;
static int press_php_register_modules(void) { return 0; }
static int press_php_ensure(void) {
    if (press_php_ready) return press_php_ready == 1 ? 0 : -1;
    press_php_ready = 2;
    char *argv[] = {"press", 0};
    if (php_embed_init(1, argv) != 0) return -1;
    if (press_php_register_modules() != 0) return -1;
    zend_eval_stringl(press_php_source, sizeof(press_php_source) - 1, 0, "press_library");
    zend_clear_exception();
    press_php_ready = 1;
    return 0;
}
static double press_php_call(const char *name, int argc, double a0, double a1) {
    if (press_php_ensure() != 0) return -1.0e9;
    char code[160];
    int n;
    if (argc >= 2) n = snprintf(code, sizeof(code), "%s(%.17g, %.17g)", name, a0, a1);
    else if (argc == 1) n = snprintf(code, sizeof(code), "%s(%.17g)", name, a0);
    else n = snprintf(code, sizeof(code), "%s()", name);
    if (n <= 0 || (size_t)n >= sizeof(code)) return -2.0e9;
    zval retval;
    retval.value.lval = 0; retval.type_info = 1; retval.u2 = 0;
    int rc = zend_eval_stringl(code, (size_t)n, &retval, "press_call");
    zend_clear_exception();
    if (rc != 0) return -3.0e9;
    double out;
    if ((retval.type_info & 0xff) == 5) out = retval.value.dval;
    else if ((retval.type_info & 0xff) == 0) out = -4.0e9;
    else out = zval_get_double_func(&retval);
    zval_ptr_dtor(&retval);
    return out;
}
extern long long press_rt_put_raw(long long);
extern long long press_rt_concat_raw(long long, long long);
__attribute__((export_name("concat"))) long long press_builtin_concat(long long a, long long b) { return press_rt_concat_raw(a, b); }
__attribute__((export_name("raise"))) long long press_builtin_raise(long long v) { (void)v; __builtin_trap(); return 0; }
__attribute__((export_name("release"))) long long press_builtin_release(long long v) { return v; }
"#;

fn scan_php_functions(src: &str) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in src.lines() {
        let mut line = raw.trim();
        loop {
            let next = line
                .strip_prefix("public ")
                .or_else(|| line.strip_prefix("protected "))
                .or_else(|| line.strip_prefix("private "))
                .or_else(|| line.strip_prefix("static "))
                .or_else(|| line.strip_prefix("final "))
                .or_else(|| line.strip_prefix("abstract "));
            match next {
                Some(rest) => line = rest.trim_start(),
                None => break,
            }
        }
        let Some(rest) = line.strip_prefix("function ") else {
            continue;
        };
        let rest = rest.trim_start();
        let name_len = rest
            .char_indices()
            .take_while(|(_, c)| *c == '_' || c.is_ascii_alphanumeric())
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if name_len == 0 {
            continue;
        }
        let name = &rest[..name_len];
        let after = rest[name_len..].trim_start();
        if !after.starts_with('(') {
            continue;
        }
        let Some(end) = after.find(')') else { continue };
        let inner = &after[1..end];
        let mut arity = 0usize;
        let mut depth = 0i32;
        let mut has_token = false;
        for c in inner.chars() {
            match c {
                '(' | '[' | '{' => {
                    depth += 1;
                    has_token = true;
                }
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    if has_token {
                        arity += 1;
                    }
                    has_token = false;
                }
                c if !c.is_whitespace() => has_token = true,
                _ => {}
            }
        }
        if has_token {
            arity += 1;
        }
        if seen.insert(name.to_string()) {
            out.push((name.to_string(), arity.min(2)));
        }
    }
    out
}

/// Find `<name>_module_entry` declarations in PHP extension C sources.
fn scan_php_extension_modules(src: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in src.lines() {
        let line = line.trim();
        let Some(pos) = line.find("zend_module_entry") else {
            continue;
        };
        if line[..pos].contains("extern ") || line[..pos].contains("typedef ") {
            continue;
        }
        let rest = line[pos + "zend_module_entry".len()..].trim_start();
        let name_len = rest
            .char_indices()
            .take_while(|(_, c)| *c == '_' || c.is_ascii_alphanumeric())
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if name_len == 0 {
            continue;
        }
        let ident = &rest[..name_len];
        if let Some(m) = ident.strip_suffix("_module_entry") {
            if !m.is_empty() && !out.iter().any(|x| x == m) {
                out.push(m.to_string());
            }
        }
    }
    out
}

fn build_php_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let exts = script_exts(lang);
    let mut sources: Vec<PathBuf> = Vec::new();
    for (rel, _) in files {
        let path = sandbox.join(rel);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exts.contains(&ext.as_str()) {
            sources.push(path);
        }
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    let ext_sources: Vec<&(String, Vec<u8>)> = files
        .iter()
        .filter(|(rel, _)| {
            let ext = Path::new(rel)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(ext.as_str(), "c" | "cc" | "cpp" | "cxx")
        })
        .collect();
    if sources.is_empty() && ext_sources.is_empty() {
        if !real_files.is_empty() {
            let native: Vec<&str> = real_files
                .iter()
                .copied()
                .filter(|rel| guest_abi::is_native_extension(lang, rel))
                .collect();
            if !native.is_empty() {
                return Err(format!(
                    "native package for {lang} has no source to compile to WASM (native files: {}); install the source package or a WASM build",
                    native.join(", ")
                ));
            }
            return Err(format!(
                "no {lang} source files found in {} (files: {})",
                sandbox.display(),
                real_files.join(", ")
            ));
        }
        return Ok(minimal_module());
    }
    let mut php_source = String::new();
    for src in &sources {
        let Ok(text) = fs::read_to_string(src) else {
            continue;
        };
        let stripped = text
            .replace("<?php", "")
            .replace("<?=", "")
            .replace("<?", "")
            .replace("?>", "");
        php_source.push_str(&stripped);
        php_source.push('\n');
    }
    if php_source.trim().is_empty() && ext_sources.is_empty() {
        return Err(format!(
            "language `{lang}` frontend found no PHP source in library `{libs}` in {}",
            sandbox.display()
        ));
    }
    let ext_modules: Vec<String> = if ext_sources.is_empty() {
        Vec::new()
    } else {
        let mut combined = String::new();
        for (_, data) in &ext_sources {
            combined.push_str(&String::from_utf8_lossy(data));
            combined.push('\n');
        }
        let modules = scan_php_extension_modules(&combined);
        if modules.is_empty() {
            return Err(format!(
                "native C/C++ sources for PHP library `{libs}` define no `<name>_module_entry` zend_module_entry (files: {}); declare the extension module entry so it can be registered statically",
                ext_sources
                    .iter()
                    .map(|(rel, _)| rel.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        modules
    };
    let mut members: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (name, arity) in member_sigs {
        let bare = name.rsplit('.').next().unwrap_or(name).trim();
        if bare.is_empty()
            || bare == "dispatch"
            || !bare
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !bare.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            continue;
        }
        members
            .entry(bare.to_string())
            .or_insert_with(|| (*arity).min(2));
    }
    let declared_fns = scan_php_functions(&php_source);
    let declared: std::collections::HashSet<String> =
        declared_fns.iter().map(|(n, _)| n.clone()).collect();
    for (name, arity) in &declared_fns {
        members.entry(name.clone()).or_insert(*arity);
    }

    let builtin_names = ["inc", "add", "concat", "print", "raise", "release"];
    let mut exports: Vec<(String, String)> = Vec::new();
    let mut seen_exports = std::collections::HashSet::new();
    let mut member_idx = 0usize;
    for (name, arity) in &members {
        let builtin = builtin_names.contains(&name.as_str());
        if builtin && !declared.contains(name) {
            continue;
        }
        if !seen_exports.insert(name.clone()) {
            continue;
        }
        let cname = format!("press_member_{member_idx}");
        member_idx += 1;
        let (params, args) = match *arity {
            0 => ("void".to_string(), "0, 0.0, 0.0".to_string()),
            1 => ("double a0".to_string(), "1, a0, 0.0".to_string()),
            _ => ("double a0, double a1".to_string(), "2, a0, a1".to_string()),
        };
        let body = format!(
            "__attribute__((export_name({q}))) double {cname}({params}) {{ return press_php_call({qn}, {args}); }}\n",
            q = format!("\"{name}\""),
            qn = format!("\"{name}\""),
        );
        exports.push((name.clone(), body));
    }
    for b in builtin_names {
        if seen_exports.contains(b) || declared.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "__attribute__((export_name(\"inc\"))) double press_builtin_inc(double a) { return a + 1.0; }\n".to_string(),
            "add" => "__attribute__((export_name(\"add\"))) double press_builtin_add(double a, double b) { return a + b; }\n".to_string(),
            "print" => "__attribute__((export_name(\"print\"))) long long press_builtin_print(long long v) { return press_rt_put_raw(v); }\n".to_string(),
            "concat" | "raise" | "release" => continue,
            _ => String::new(),
        };
        if !body.is_empty() {
            seen_exports.insert(b.to_string());
            exports.push((b.to_string(), body));
        }
    }

    let mut glue = String::new();
    glue.push_str(PHP_GLUE_HEAD);
    glue.push_str(&c_string_literal(&php_source));
    let mut tail = PHP_GLUE_TAIL.to_string();
    if !ext_modules.is_empty() {
        let mut reg = String::new();
        for m in &ext_modules {
            reg.push_str(&format!("extern zend_module_entry {m}_module_entry;\n"));
        }
        reg.push_str("static int press_php_register_modules(void) {\n");
        for m in &ext_modules {
            reg.push_str(&format!(
                "    if (zend_startup_module(&{m}_module_entry) != 0) return -8;\n"
            ));
        }
        reg.push_str("    return 0;\n}\n");
        tail = tail.replacen(
            "static int press_php_register_modules(void) { return 0; }\n",
            &reg,
            1,
        );
    }
    glue.push_str(&tail);
    for (_, body) in &exports {
        glue.push_str(body);
    }

    let clang = find_clang("c")?;
    let dir = temp_dir("php-build")?;
    let archive_path = dir.join("libpress_php_rt.a");
    let glue_path = dir.join("press_php_glue.c");
    let out_wasm = dir.join("guest.wasm");
    fs::write(&archive_path, PHP_RUNTIME_ARCHIVE)
        .map_err(|e| format!("cannot write PHP runtime archive: {e}"))?;
    fs::write(&glue_path, &glue).map_err(|e| format!("cannot write PHP glue: {e}"))?;
    let include_dir = dir.join("include");
    let sysroot_dir = dir.join("sysroot");
    let ext_objects: Vec<PathBuf> = if ext_sources.is_empty() {
        Vec::new()
    } else {
        fs::create_dir_all(&include_dir)
            .map_err(|e| format!("cannot create PHP header dir: {e}"))?;
        fs::create_dir_all(sysroot_dir.join("include"))
            .map_err(|e| format!("cannot create PHP sysroot dir: {e}"))?;
        for (rel, bytes) in php_headers::PHP_HEADERS {
            let path = include_dir.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create PHP header subdir: {e}"))?;
            }
            fs::write(&path, bytes)
                .map_err(|e| format!("cannot write PHP header {}: {e}", path.display()))?;
        }
        for (rel, bytes) in php_headers::WASI_HEADERS {
            let path = sysroot_dir.join("include").join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create WASI header subdir: {e}"))?;
            }
            fs::write(&path, bytes)
                .map_err(|e| format!("cannot write WASI header {}: {e}", path.display()))?;
        }
        let mut objects = Vec::new();
        for (i, (rel, _)) in ext_sources.iter().enumerate() {
            let src = sandbox.join(rel);
            let obj = dir.join(format!("ext_{i}.o"));
            let mut ccmd = Command::new(&clang);
            ccmd.arg("--target=wasm32-wasi")
                .arg("-O2")
                .arg("-c")
                .arg("-fno-common")
                .arg("-fvisibility=hidden")
                .arg(format!("--sysroot={}", sysroot_dir.display()))
                .arg(format!("-I{}", include_dir.join("main").display()))
                .arg(format!("-I{}", include_dir.join("Zend").display()))
                .arg(format!("-I{}", include_dir.join("TSRM").display()))
                .arg(format!("-I{}", include_dir.display()))
                .arg(format!("-I{}", include_dir.join("sapi/embed").display()))
                .arg(format!("-I{}", include_dir.join("ext").display()))
                .arg(format!("-I{}", include_dir.join("ext/standard").display()))
                .arg(format!("-I{}", sysroot_dir.join("include").display()))
                .arg(format!("-I{}", sandbox.display()))
                .arg("-D_WASI_EMULATED_GETPID")
                .arg("-D_WASI_EMULATED_SIGNAL")
                .arg("-D_WASI_EMULATED_PROCESS_CLOCKS")
                .arg("-D_POSIX_SOURCE=1")
                .arg("-D_GNU_SOURCE=1")
                .arg("-DHAVE_FORK=0")
                .arg("-DWASM_WASI")
                .arg("-DZEND_ENABLE_STATIC_TSRMLS_CACHE=1")
                .arg("-mllvm")
                .arg("-wasm-enable-sjlj");
            if let Some(parent) = src.parent() {
                ccmd.arg(format!("-I{}", parent.display()));
            }
            ccmd.arg(&src).arg("-o").arg(&obj);
            let cout = ccmd
                .output()
                .map_err(|e| format!("failed to start {}: {e}", clang))?;
            if !cout.status.success() {
                let stderr = String::from_utf8_lossy(&cout.stderr).trim().to_string();
                let _ = fs::remove_dir_all(&dir);
                return Err(format!(
                    "{lang} PHP native extension {rel} failed to compile with {clang}: {stderr}"
                ));
            }
            objects.push(obj);
        }
        objects
    };
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=wasm32-wasi");
    cmd.arg("-O2");
    cmd.arg("-mexec-model=reactor");
    cmd.arg("-nostdlib");
    cmd.arg("-mllvm");
    cmd.arg("-wasm-enable-sjlj");
    cmd.arg("-Wl,--no-entry");
    cmd.arg("-Wl,--allow-undefined");
    cmd.arg("-Wl,-z,stack-size=1048576");
    cmd.arg(&glue_path);
    for obj in &ext_objects {
        cmd.arg(obj);
    }
    cmd.arg(&archive_path);
    cmd.arg("-o").arg(&out_wasm);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start {}: {e}", clang))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!(
            "{lang} PHP wasm build failed with {}: {}",
            clang, stderr
        ));
    }
    let bytes =
        fs::read(&out_wasm).map_err(|e| format!("cannot read compiled {lang} wasm: {e}"))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}
