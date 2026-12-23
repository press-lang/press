// Java / Kotlin -> WebAssembly driver (real JVM bytecode via TeaVM)
//
// Sources in the sandbox are compiled to Java 8 bytecode (`javac` for Java,
// `kotlinc -jvm-target 1.8` for Kotlin), wrapped with `@Export` scalar
// functions plus the Guest ABI helpers, and translated to a core WASI
// module by the TeaVM 0.10.0 CLI (`-t wasm-wasi`). The result is lowered by
// `wasm_lower` and linked into the native Press binary; no JVM or host
// process runs at run time.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JvmTy {
    I32,
    I64,
    F32,
    F64,
    Bool,
}

impl JvmTy {
    fn java(self) -> &'static str {
        match self {
            JvmTy::I32 => "int",
            JvmTy::I64 => "long",
            JvmTy::F32 => "float",
            JvmTy::F64 => "double",
            JvmTy::Bool => "boolean",
        }
    }
}

#[derive(Clone, Debug)]
struct JvmMethod {
    package: String,
    owner: String,
    name: String,
    ret: JvmTy,
    params: Vec<JvmTy>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Ident,
    Punct,
    Literal,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    text: String,
}

fn jvm_tokenize(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if c == '"' || c == '\'' {
            let q = c;
            i += 1;
            while i < bytes.len() {
                let b = bytes[i] as char;
                i += 1;
                if b == '\\' {
                    i += 1;
                } else if b == q {
                    break;
                }
            }
            out.push(Tok { kind: TokKind::Literal, text: "\"\"".to_string() });
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let b = bytes[i] as char;
                if b.is_ascii_alphanumeric() || b == '_' || b == '$' {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(Tok { kind: TokKind::Ident, text: src[start..i].to_string() });
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let b = bytes[i] as char;
                if b.is_ascii_alphanumeric() || b == '_' || b == '.' {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(Tok { kind: TokKind::Literal, text: src[start..i].to_string() });
            continue;
        }
        out.push(Tok { kind: TokKind::Punct, text: c.to_string() });
        i += 1;
    }
    out
}

fn jvm_map_ty(s: &str) -> Option<JvmTy> {
    match s.trim() {
        "int" | "Int" | "short" | "byte" | "char" => Some(JvmTy::I32),
        "long" | "Long" => Some(JvmTy::I64),
        "float" | "Float" => Some(JvmTy::F32),
        "double" | "Double" => Some(JvmTy::F64),
        "boolean" | "Boolean" => Some(JvmTy::Bool),
        _ => None,
    }
}

fn jvm_source_package(src: &str) -> String {
    for line in src.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("package ") {
            let name = rest.split(';').next().unwrap_or("").trim();
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
                return name.to_string();
            }
        }
    }
    String::new()
}

fn jvm_kotlin_facade(file_stem: &str) -> String {
    let mut chars = file_stem.chars();
    let Some(first) = chars.next() else {
        return "FileKt".to_string();
    };
    let mut out = String::new();
    out.extend(first.to_uppercase());
    for c in chars {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out.push_str("Kt");
    out
}

fn jvm_parse_params(toks: &[Tok], kotlin: bool) -> Option<Vec<JvmTy>> {
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut part: Vec<&Tok> = Vec::new();
    let mut parts: Vec<Vec<&Tok>> = Vec::new();
    for t in toks {
        if t.kind == TokKind::Punct {
            match t.text.as_str() {
                "<" | "(" | "[" => depth += 1,
                ">" | ")" | "]" => depth -= 1,
                "," if depth == 0 => {
                    parts.push(std::mem::take(&mut part));
                    continue;
                }
                _ => {}
            }
        }
        part.push(t);
    }
    if !part.is_empty() || !parts.is_empty() {
        parts.push(part);
    }
    for p in parts {
        if p.is_empty() {
            continue;
        }
        if kotlin {
            // name : Type
            let colon = p.iter().position(|t| t.text == ":")?;
            let ty = p.get(colon + 1)?.text.as_str();
            params.push(jvm_map_ty(ty)?);
        } else {
            // [final] Type name
            let mut idents: Vec<&str> = p
                .iter()
                .filter(|t| t.kind == TokKind::Ident)
                .map(|t| t.text.as_str())
                .filter(|s| !matches!(*s, "final" | "vararg"))
                .collect();
            if idents.is_empty() {
                return None;
            }
            let ty = idents.remove(0);
            // Reject arrays / generics in ABI.
            if p.iter().any(|t| t.text == "[" || t.text == ".") {
                return None;
            }
            params.push(jvm_map_ty(ty)?);
        }
    }
    Some(params)
}

fn jvm_find_matching(toks: &[Tok], open: usize, l: &str, r: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().skip(open) {
        if t.text == l {
            depth += 1;
        } else if t.text == r {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn jvm_parse_java(src: &str) -> Vec<JvmMethod> {
    let pkg = jvm_source_package(src);
    let toks = jvm_tokenize(src);
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut pending_class: Option<String> = None;
    let mut classes: Vec<(String, usize)> = Vec::new();
    let mut stmt_start = 0usize;
    let mut i = 0usize;
    while i < toks.len() {
        let t = &toks[i];
        if matches!(t.text.as_str(), "class" | "record" | "interface" | "enum")
            && i + 1 < toks.len()
            && toks[i + 1].kind == TokKind::Ident
        {
            pending_class = Some(toks[i + 1].text.clone());
            i += 2;
            continue;
        }
        if t.text == "{" {
            depth += 1;
            if let Some(name) = pending_class.take() {
                classes.push((name, depth));
            }
            stmt_start = i + 1;
            i += 1;
            continue;
        }
        if t.text == "}" {
            if depth > 0 {
                depth -= 1;
            }
            while classes.last().map(|(_, d)| *d > depth).unwrap_or(false) {
                classes.pop();
            }
            stmt_start = i + 1;
            i += 1;
            continue;
        }
        if t.text == ";" {
            stmt_start = i + 1;
            i += 1;
            continue;
        }
        let class_depth = classes.last().map(|(_, d)| *d);
        if t.text == "(" && class_depth == Some(depth) {
            let Some(close) = jvm_find_matching(&toks, i, "(", ")") else {
                i += 1;
                continue;
            };
            // Valid method declaration: after `)` comes `{`, `;`, or `throws`.
            let mut after = close + 1;
            let mut is_decl = false;
            if after < toks.len() {
                if matches!(toks[after].text.as_str(), "{" | ";") {
                    is_decl = true;
                } else if toks[after].text == "throws" {
                    is_decl = true;
                }
            }
            if is_decl {
                let pre = &toks[stmt_start..i];
                let mut is_static = false;
                let mut sig: Vec<&Tok> = Vec::new();
                let mut j = 0;
                while j < pre.len() {
                    if pre[j].text == "@" {
                        j += 1;
                        if j < pre.len() {
                            j += 1;
                        }
                        continue;
                    }
                    if pre[j].kind == TokKind::Ident
                        && matches!(
                            pre[j].text.as_str(),
                            "public" | "private" | "protected" | "static" | "final"
                                | "synchronized" | "abstract" | "native" | "default"
                                | "strictfp" | "transient" | "volatile"
                        )
                    {
                        if pre[j].text == "static" {
                            is_static = true;
                        }
                        j += 1;
                        continue;
                    }
                    sig.push(&pre[j]);
                    j += 1;
                }
                // Need at least return type + name, no arrays/generics in ABI.
                if is_static
                    && sig.len() >= 2
                    && sig.iter().all(|t| t.kind == TokKind::Ident)
                    && sig.last().map(|t| t.kind == TokKind::Ident).unwrap_or(false)
                {
                    let name = sig.last().unwrap().text.clone();
                    let ret_s = sig[sig.len() - 2].text.clone();
                    let param_toks = &toks[i + 1..close];
                    if let (Some(ret), Some(params)) =
                        (jvm_map_ty(&ret_s), jvm_parse_params(param_toks, false))
                    {
                        if let Some((owner, _)) = classes.last() {
                            out.push(JvmMethod {
                                package: pkg.clone(),
                                owner: owner.clone(),
                                name,
                                ret,
                                params,
                            });
                        }
                    }
                }
                // Skip ahead past `)` only; body braces will update depth.
                let _ = &mut after;
                stmt_start = close + 1;
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn jvm_parse_kotlin(src: &str, file_stem: &str) -> Vec<JvmMethod> {
    let pkg = jvm_source_package(src);
    let facade = jvm_kotlin_facade(file_stem);
    let toks = jvm_tokenize(src);
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < toks.len() {
        if toks[i].text == "{" {
            depth += 1;
            i += 1;
            continue;
        }
        if toks[i].text == "}" {
            depth = depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if depth == 0 && toks[i].text == "fun" {
            let mut j = i + 1;
            if j < toks.len() && toks[j].text == "<" {
                if let Some(end) = jvm_find_matching(&toks, j, "<", ">") {
                    j = end + 1;
                }
            }
            if j + 1 >= toks.len() || toks[j].kind != TokKind::Ident {
                i += 1;
                continue;
            }
            let name = toks[j].text.clone();
            j += 1;
            // Skip extension receiver function name if present (`X.foo`).
            if j < toks.len() && toks[j].text == "(" {
                let Some(close) = jvm_find_matching(&toks, j, "(", ")") else {
                    i += 1;
                    continue;
                };
                let params = match jvm_parse_params(&toks[j + 1..close], true) {
                    Some(p) => p,
                    None => {
                        i = close + 1;
                        continue;
                    }
                };
                let mut k = close + 1;
                if k < toks.len() && toks[k].text == ":" {
                    k += 1;
                    // skip nullable/generic return annotation tokens until `{` or `=`
                    let s = toks.get(k).map(|t| t.text.as_str()).unwrap_or("");
                    if let Some(ret) = jvm_map_ty(s) {
                        out.push(JvmMethod {
                            package: pkg.clone(),
                            owner: facade.clone(),
                            name,
                            ret,
                            params,
                        });
                    }
                    while k < toks.len() && toks[k].text != "{" && toks[k].text != "=" {
                        k += 1;
                    }
                }
                i = k.max(close + 1);
                continue;
            }
        }
        i += 1;
    }
    out
}

fn jvm_find_exe(names: &[&str], env_vars: &[&str], subpaths: &[&str]) -> Option<String> {
    for v in env_vars {
        if let Ok(p) = env::var(v) {
            let p = p.trim();
            if !p.is_empty() && Path::new(p).is_file() {
                return Some(p.to_string());
            }
        }
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for n in names {
                let p = dir.join(n);
                if p.is_file() {
                    return Some(p.display().to_string());
                }
            }
        }
    }
    if let Some(home) = env::var_os("HOME") {
        for rel in subpaths {
            let p = Path::new(&home).join(rel);
            if p.is_file() {
                return Some(p.display().to_string());
            }
        }
    }
    for p in subpaths {
        if p.starts_with('/') && Path::new(p).is_file() {
            return Some((*p).to_string());
        }
    }
    None
}

fn jvm_find_java_for_teavm() -> Option<String> {
    if let Ok(p) = env::var("PRESS_TEAVM_JAVA").or_else(|_| env::var("TEAVM_JAVA")) {
        if Path::new(p.trim()).is_file() {
            return Some(p.trim().to_string());
        }
    }
    let candidates = [
        ".rho/kotlin/toolchain/usr/lib/jvm/java-17-openjdk-amd64/bin/java",
        ".rho/kotlin/toolchain/usr/lib/jvm/java-21-openjdk-amd64/bin/java",
        ".rho/java/toolchain/usr/lib/jvm/java-17-openjdk-amd64/bin/java",
        ".rho/java/toolchain/usr/lib/jvm/java-21-openjdk-amd64/bin/java",
    ];
    if let Some(home) = env::var_os("HOME") {
        for rel in candidates {
            let p = Path::new(&home).join(rel);
            if p.is_file() {
                return Some(p.display().to_string());
            }
        }
    }
    for p in [
        "/usr/lib/jvm/java-17-openjdk-amd64/bin/java",
        "/usr/lib/jvm/java-21-openjdk-amd64/bin/java",
    ] {
        if Path::new(p).is_file() {
            return Some(p.to_string());
        }
    }
    None
}

fn jvm_find_teavm_cp() -> Option<String> {
    for var in ["PRESS_TEAVM_CP", "TEAVM_CP"] {
        if let Ok(v) = env::var(var) {
            let v = v.trim();
            if !v.is_empty() && v.split(':').any(|p| Path::new(p).is_file()) {
                return Some(v.to_string());
            }
        }
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(home) = env::var("HOME") {
        dirs.push(PathBuf::from(&home).join(".rho/java/toolchain/teavm/jars"));
        dirs.push(PathBuf::from(&home).join(".rho/java/toolchain/teavm"));
        dirs.push(PathBuf::from(&home).join(".rho/java/teavm/jars"));
        dirs.push(PathBuf::from(&home).join(".rho/java/teavm"));
    }
    dirs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/backends/java/teavm"));
    dirs.push(PathBuf::from("/tmp/teavm/jars"));
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let mut jars: Vec<PathBuf> = fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jar"))
            .collect();
        jars.sort();
        if jars.is_empty() {
            continue;
        }
        let joined = jars
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(":");
        // Require the CLI and interop jars in the directory.
        if joined.contains("teavm-cli") && joined.contains("teavm-interop") {
            return Some(joined);
        }
    }
    None
}

fn jvm_sandbox_jars(sandbox: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let dirs = [sandbox.to_path_buf(), sandbox.join("jars"), sandbox.join("lib")];
    for dir in dirs {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|e| e.to_str()) == Some("jar") {
                out.push(p.display().to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn jvm_build_wrapper(lang: &str, methods: &[JvmMethod], kotlin_classpath: &[String]) -> (String, String, String) {
    // wrapper_package is shared if every method lives in the same package.
    let single_pkg = methods
        .first()
        .map(|m| m.package.clone())
        .filter(|p| !p.is_empty() || methods.iter().all(|m| &m.package == p));
    let wrapper_pkg = if let Some(p) = single_pkg {
        if methods.iter().all(|m| m.package == p) { p } else { String::new() }
    } else {
        String::new()
    };
    let mut src = String::new();
    if !wrapper_pkg.is_empty() {
        src.push_str(&format!("package {wrapper_pkg};\n"));
    }
    src.push_str("import org.teavm.interop.Export;\nimport org.teavm.interop.Import;\n");
    src.push_str("public class PressWrap {\n");
    let mut exports: Vec<String> = Vec::new();
    let user_names: std::collections::HashSet<String> =
        methods.iter().map(|m| m.name.clone()).collect();
    let mut need_raw = false;
    let mut need_concat = false;
    for (idx, m) in methods.iter().enumerate() {
        if !exports.contains(&m.name) {
            exports.push(m.name.clone());
        }
        let call_target = if m.package.is_empty() || m.package == wrapper_pkg {
            m.owner.clone()
        } else {
            format!("{}.{}", m.package, m.owner)
        };
        let args: Vec<String> = (0..m.params.len()).map(|i| format!("a{i}")).collect();
        let params: Vec<String> = m
            .params
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{} a{i}", t.java()))
            .collect();
        src.push_str(&format!(
            "  @Export(name=\"{}\") public static {} press_e_{}({}) {{ return {}.{}({}); }}\n",
            m.name,
            m.ret.java(),
            idx,
            params.join(", "),
            call_target,
            m.name,
            args.join(", ")
        ));
    }
    let builtin_specs: Vec<(&str, Vec<(&str, &str)>, &str, String)> = vec![
        ("print", vec![("long", "v")], "long", "return press_rt_put_raw(v);".to_string()),
        ("concat", vec![("long", "a"), ("long", "b")], "long", "return press_rt_concat_raw(a, b);".to_string()),
        ("raise", vec![("long", "v")], "long", "return v;".to_string()),
        ("release", vec![("long", "v")], "long", "return v;".to_string()),
        ("inc", vec![("double", "v")], "double", "return v + 1.0;".to_string()),
        ("add", vec![("double", "a"), ("double", "b")], "double", "return a + b;".to_string()),
    ];
    for (name, params, ret, body) in builtin_specs {
        if user_names.contains(name) || exports.iter().any(|e| e == name) {
            continue;
        }
        if name == "print" {
            need_raw = true;
        }
        if name == "concat" {
            need_raw = true;
            need_concat = true;
        }
        let ps: Vec<String> = params.iter().map(|(t, n)| format!("{t} {n}")).collect();
        src.push_str(&format!(
            "  @Export(name=\"{}\") public static {} press_builtin_{}({}) {{ {} }}\n",
            name,
            ret,
            name,
            ps.join(", "),
            body
        ));
        exports.push(name.to_string());
    }
    if need_raw {
        src.push_str("  @Import(name=\"press_rt_put_raw\", module=\"env\") private static native long press_rt_put_raw(long v);\n");
    }
    if need_concat {
        src.push_str("  @Import(name=\"press_rt_concat_raw\", module=\"env\") private static native long press_rt_concat_raw(long a, long b);\n");
    }
    src.push_str("}\n");
    let main_class = if wrapper_pkg.is_empty() {
        "PressWrap".to_string()
    } else {
        format!("{}.PressWrap", wrapper_pkg)
    };
    let _ = lang;
    (src, main_class, kotlin_classpath.join(":"))
}

fn jvm_collect_sources(
    lang: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
) -> (Vec<PathBuf>, Vec<(String, String)>) {
    let mut paths = Vec::new();
    let mut texts = Vec::new();
    let exts: &[&str] = if lang == "kotlin" { &["kt", "kts"] } else { &["java"] };
    for (rel, data) in files {
        if is_ignorable(rel) {
            continue;
        }
        let ext = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !exts.contains(&ext.as_str()) {
            continue;
        }
        let p = sandbox.join(rel);
        if p.is_file() {
            let text = String::from_utf8_lossy(data).to_string();
            paths.push(p);
            texts.push((rel.clone(), text));
        }
    }
    (paths, texts)
}

fn jvm_run(cmd: &mut Command, what: &str) -> Result<std::process::Output, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("failed to start {what}: {e}"))?;
    Ok(out)
}

fn build_jvm_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    _member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
    let (sources, texts) = jvm_collect_sources(lang, sandbox, files);
    if sources.is_empty() {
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
    let mut methods: Vec<JvmMethod> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (rel, text) in &texts {
        let parsed = if lang == "kotlin" {
            let stem = Path::new(rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            jvm_parse_kotlin(text, stem)
        } else {
            jvm_parse_java(text)
        };
        for m in parsed {
            if seen.insert(m.name.clone()) {
                methods.push(m);
            }
        }
    }
    if methods.is_empty() {
        return Err(format!(
            "language `{lang}` frontend found no scalar-exportable static/top-level functions in library `{libs}` in {} (files: {})",
            sandbox.display(),
            real_files.join(", ")
        ));
    }
    let Some(cp) = jvm_find_teavm_cp() else {
        return Err(
            "Java/Kotlin WASM frontend needs TeaVM 0.10.0 jars (set PRESS_TEAVM_CP or install them under ~/.rho/java/toolchain/teavm/jars)".to_string(),
        );
    };
    let Some(java17) = jvm_find_java_for_teavm() else {
        return Err(
            "Java/Kotlin WASM frontend needs a Java 17/21 runtime to run TeaVM (set PRESS_TEAVM_JAVA)".to_string(),
        );
    };
    let javac = jvm_find_exe(
        &["javac"],
        &["PRESS_JAVAC"],
        &[
            ".rho/java/toolchain/usr/lib/jvm/java-25-openjdk-amd64/bin/javac",
            ".rho/java/toolchain/usr/lib/jvm/java-21-openjdk-amd64/bin/javac",
            ".rho/java/toolchain/usr/lib/jvm/java-17-openjdk-amd64/bin/javac",
            "/usr/bin/javac",
        ],
    )
    .ok_or_else(|| "Java WASM frontend needs javac (set PRESS_JAVAC)".to_string())?;
    let sandbox_jars = jvm_sandbox_jars(sandbox);
    let dir = temp_dir(&format!("{lang}-wasm"))?;
    let classes = dir.join("classes");
    fs::create_dir_all(&classes).map_err(|e| format!("cannot create build classes dir: {e}"))?;
    let interop_jar = cp
        .split(':')
        .find(|p| p.contains("teavm-interop"))
        .map(str::to_string)
        .unwrap_or_default();
    let kotlin_stdlib = jvm_find_exe(
        &[],
        &["PRESS_KOTLIN_STDLIB"],
        &[
            ".rho/kotlin/toolchain/usr/share/java/kotlin-stdlib-1.3.31.jar",
            ".rho/kotlin/toolchain/usr/share/java/kotlin-stdlib.jar",
            ".rho/kotlin/toolchain/usr/lib/kotlin-stdlib-1.3.31.jar",
        ],
    );
    if lang == "kotlin" {
        let kotlinc = jvm_find_exe(
            &["kotlinc"],
            &["PRESS_KOTLINC"],
            &[
                ".rho/kotlin/toolchain/usr/bin/kotlinc",
                ".rho/kotlin/toolchain/usr/share/kotlin/kotlinc/bin/kotlinc",
                "/usr/bin/kotlinc",
            ],
        )
        .ok_or_else(|| "Kotlin WASM frontend needs kotlinc (set PRESS_KOTLINC)".to_string())?;
        // Kotlin 1.3.31 is happiest on a modern JRE (Java 17/21 security
        // configuration on some packaged installs is incomplete); prefer 25
        // from the installed Kotlin toolchain, else any available runtime.
        let kotlin_java = jvm_find_exe(
            &["java"],
            &[],
            &[
                ".rho/kotlin/toolchain/usr/lib/jvm/java-25-openjdk-amd64/bin/java",
                ".rho/java/toolchain/usr/lib/jvm/java-25-openjdk-amd64/bin/java",
                "/usr/bin/java",
            ],
        );
        let mut cmd = Command::new(&kotlinc);
        cmd.arg("-jvm-target").arg("1.8");
        for p in &sources {
            cmd.arg(p);
        }
        cmd.arg("-d").arg(&classes);
        if let Some(j) = kotlin_java {
            if let Some(home) = Path::new(&j).parent().and_then(|b| b.parent()) {
                cmd.env("JAVA_HOME", home);
            }
        }
        // kotlinc invokes java from PATH; make its JAVA_HOME/bin visible.
        if let Some(home) = cmd.get_envs().find_map(|(k, v)| {
            if k == "JAVA_HOME" { v.map(|p| p.to_os_string()) } else { None }
        }) {
            let bin = PathBuf::from(home).join("bin");
            let old = env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{old}", bin.display()));
        }
        let out = jvm_run(&mut cmd, &kotlinc)?;
        if !out.status.success() {
            let msg = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            );
            let _ = fs::remove_dir_all(&dir);
            return Err(format!("Kotlin compile failed: {}", msg.trim()));
        }
    }
    let (wrapper_src, main_class, _) = jvm_build_wrapper(lang, &methods, &[]);
    let wrapper_path = dir.join("PressWrap.java");
    fs::write(&wrapper_path, &wrapper_src)
        .map_err(|e| format!("cannot write Java wrapper: {e}"))?;
    // Compile wrapper (and Java user sources; Kotlin classes already built).
    // A `public class Lib` must be compiled from a file named `Lib.java`;
    // copy public user sources into the temp dir under their class name.
    let mut compile_sources: Vec<PathBuf> = Vec::new();
    if lang == "java" {
        for (idx, p) in sources.iter().enumerate() {
            let text = &texts[idx].1;
            let mut target = p.clone();
            if let Some(rel) = text.lines().find_map(|l| {
                let t = l.trim();
                let rest = t
                    .strip_prefix("public class ")
                    .or_else(|| t.strip_prefix("public final class "))
                    .or_else(|| t.strip_prefix("public abstract class "))?;
                let name = rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
                if name.is_empty() { None } else { Some(name.to_string()) }
            }) {
                let copy_dir = dir.join("user-src");
                let _ = fs::create_dir_all(&copy_dir);
                let dest = copy_dir.join(format!("{rel}.java"));
                fs::write(&dest, text).map_err(|e| format!("cannot stage Java source: {e}"))?;
                target = dest;
            }
            compile_sources.push(target);
        }
    }
    let mut jcmd = Command::new(&javac);
    jcmd.arg("--release").arg("8");
    let mut compile_classpath: Vec<String> = Vec::new();
    if !interop_jar.is_empty() {
        compile_classpath.push(interop_jar.clone());
    }
    if lang == "kotlin" {
        compile_classpath.push(classes.display().to_string());
        if let Some(std) = &kotlin_stdlib {
            compile_classpath.push(std.clone());
        }
    } else {
        for p in &compile_sources {
            jcmd.arg(p);
        }
    }
    compile_classpath.extend(sandbox_jars.iter().cloned());
    if !compile_classpath.is_empty() {
        jcmd.arg("-cp").arg(compile_classpath.join(":"));
    }
    jcmd.arg("-d").arg(&classes).arg(&wrapper_path);
    let out = jvm_run(&mut jcmd, &javac)?;
    if !out.status.success() {
        let msg = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("{lang} compile failed: {}", msg.trim()));
    }
    // TeaVM classpath entries are passed as separate `-p` options.
    let mut tea_entries: Vec<String> = vec![classes.display().to_string()];
    if let Some(std) = &kotlin_stdlib {
        tea_entries.push(std.clone());
    }
    tea_entries.extend(sandbox_jars.iter().cloned());
    let out_dir = dir.join("out");
    fs::create_dir_all(&out_dir).map_err(|e| format!("cannot create TeaVM out dir: {e}"))?;
    let wasm_path = out_dir.join("lib.wasm");
    let mut tcmd = Command::new(&java17);
    tcmd.arg("-cp").arg(&cp).arg("org.teavm.cli.TeaVMRunner")
        .arg("-t").arg("wasm-wasi")
        .arg("-d").arg(&out_dir)
        .arg("-f").arg("lib.wasm")
        .arg("-O").arg("2")
        .arg(&main_class);
    for entry in &tea_entries {
        tcmd.arg("-p").arg(entry);
    }
    let out = jvm_run(&mut tcmd, "TeaVM")?;
    if !out.status.success() {
        let msg = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("TeaVM wasm-wasi compile failed: {}", msg.trim()));
    }
    let bytes = fs::read(&wasm_path).map_err(|e| {
        let _ = fs::remove_dir_all(&dir);
        format!("TeaVM did not produce {}: {e}", wasm_path.display())
    })?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}
