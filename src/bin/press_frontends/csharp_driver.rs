// C# driver (real .NET 10 WASI/Mono runtime compiled to a wasm32-wasi component)
//
// Included by `press_wasm_frontend.rs`. The sandbox's `.cs` sources are copied
// into a temporary .NET executable project, wrapped with a generated C file
// that calls managed `public static` methods through the Mono WASI runtime
// (`initialize_runtime`, `mono_wasm_assembly_load`, `mono_runtime_invoke`, ...),
// and published with the installed .NET 10 WASI workload
// (`dotnet publish -c Release -r wasi-wasm`).
//
// `dotnet publish` emits a WASI preview-2 *component* whose section 1 is the
// core WASI module containing the app, runtime and generated wrappers. This
// driver extracts that core module and returns its bytes so the existing
// `press::wasm_lower` lane can lower it like any other WASI guest. No .NET
// process runs at run time.
//
// Without a .NET WASI toolchain or WASI SDK the legacy source-subset clang
// path is used as a fallback so simple fixtures still build.

fn csharp_dotnet_candidates() -> Vec<String> {
    let mut out = Vec::new();
    for var in ["PRESS_DOTNET", "DOTNET"] {
        if let Ok(v) = env::var(var) {
            let v = v.trim();
            if !v.is_empty() {
                out.push(v.to_string());
            }
        }
    }
    if let Ok(root) = env::var("DOTNET_ROOT") {
        let root = root.trim();
        if !root.is_empty() {
            out.push(Path::new(root).join("dotnet").display().to_string());
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let h = home.to_string_lossy();
        for rel in [
            ".rho/csharp/toolchain/usr/lib/dotnet/dotnet",
            ".dotnet/dotnet",
            ".local/share/dotnet/dotnet",
        ] {
            out.push(format!("{h}/{rel}"));
        }
    }
    for p in [
        "/usr/share/dotnet/dotnet",
        "/usr/lib/dotnet/dotnet",
        "/usr/local/share/dotnet/dotnet",
        "/opt/dotnet/dotnet",
    ] {
        out.push(p.to_string());
    }
    if let Ok(path) = env::var("PATH") {
        for dir in path.split(':') {
            let p = Path::new(dir).join("dotnet");
            if p.is_file() {
                out.push(p.display().to_string());
            }
        }
    }
    out
}

fn find_csharp_dotnet() -> Option<String> {
    csharp_dotnet_candidates()
        .into_iter()
        .find(|c| Path::new(c).is_file())
}

fn csharp_wasi_sdk_ok(path: &Path) -> bool {
    path.is_dir()
        && (path.join("bin/clang").exists()
            || path.join("bin/clang-19").exists()
            || path.join("share/wasi-sysroot").is_dir())
}

fn find_csharp_wasi_sdk() -> Option<String> {
    let mut cands: Vec<String> = Vec::new();
    for var in ["PRESS_WASI_SDK", "WASI_SDK_PATH"] {
        if let Ok(v) = env::var(var) {
            let v = v.trim();
            if !v.is_empty() {
                cands.push(v.to_string());
            }
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let h = home.to_string_lossy();
        for rel in [
            ".rho/csharp/toolchain/wasi-sdk",
            ".rho/csharp/toolchain/wasisdk",
            ".rho/csharp/wasi-sdk",
            ".rho/csharp/wasisdk",
            ".rho/wasi-sdk",
            ".local/share/wasi-sdk",
            "wasi-sdk",
        ] {
            cands.push(format!("{h}/{rel}"));
        }
    }
    for p in [
        "/tmp/wasisdk25",
        "/tmp/wasi-sdk",
        "/opt/wasi-sdk",
        "/usr/local/wasi-sdk",
        "/usr/lib/wasi-sdk",
    ] {
        cands.push(p.to_string());
    }
    cands
        .into_iter()
        .find(|c| csharp_wasi_sdk_ok(Path::new(c)))
}

fn cs_is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn cs_escape_c_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Tokenize enough C# for declaration scanning: comments, preprocessor lines,
/// strings and char literals are skipped so keywords inside them are ignored.
fn cs_tokenize(src: &str) -> Vec<String> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line_start = true;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c == '\n' {
            line_start = true;
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' && line_start {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        line_start = false;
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
        if c == '@' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push("\"\"".to_string());
            continue;
        }
        if c == '"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push("\"\"".to_string());
            continue;
        }
        if c == '\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push("''".to_string());
            continue;
        }
        if c == '_' || c == '$' || c.is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let ch = bytes[i] as char;
                if ch == '_' || ch == '$' || ch.is_ascii_alphanumeric() {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(src[start..i].to_string());
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let ch = bytes[i] as char;
                if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(src[start..i].to_string());
            continue;
        }
        let two = if i + 1 < bytes.len() {
            &src[i..i + 2]
        } else {
            ""
        };
        if matches!(
            two,
            "=>" | "==" | "!=" | "<=" | ">=" | "&&" | "||" | "??" | "?." | "::" | "++" | "--"
                | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^="
        ) {
            out.push(two.to_string());
            i += 2;
            continue;
        }
        // Keep single ASCII punctuation. Non-ASCII chars are rare in syntax.
        let ch = src[i..].chars().next().unwrap();
        out.push(ch.to_string());
        i += ch.len_utf8();
    }
    out
}

fn cs_is_modifier(t: &str) -> bool {
    matches!(
        t,
        "public"
            | "private"
            | "protected"
            | "internal"
            | "static"
            | "virtual"
            | "override"
            | "abstract"
            | "sealed"
            | "async"
            | "extern"
            | "unsafe"
            | "new"
            | "partial"
            | "readonly"
            | "const"
            | "volatile"
            | "event"
            | "delegate"
            | "ref"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CsScalar {
    Int8,
    UInt8,
    Int16,
    UInt16,
    Int32,
    UInt32,
    Int64,
    UInt64,
    Float,
    Double,
    Bool,
}

impl CsScalar {
    fn c_type(self) -> &'static str {
        match self {
            CsScalar::Int8 => "int8_t",
            CsScalar::UInt8 => "uint8_t",
            CsScalar::Int16 => "int16_t",
            CsScalar::UInt16 => "uint16_t",
            CsScalar::Int32 => "int32_t",
            CsScalar::UInt32 => "uint32_t",
            CsScalar::Int64 => "int64_t",
            CsScalar::UInt64 => "uint64_t",
            CsScalar::Float => "float",
            CsScalar::Double => "double",
            CsScalar::Bool => "uint8_t",
        }
    }
}

fn cs_scalar_type(t: &str) -> Option<CsScalar> {
    match t.trim() {
        "sbyte" | "SByte" | "System.SByte" => Some(CsScalar::Int8),
        "byte" | "Byte" | "System.Byte" => Some(CsScalar::UInt8),
        "short" | "Int16" | "System.Int16" => Some(CsScalar::Int16),
        "ushort" | "UInt16" | "System.UInt16" => Some(CsScalar::UInt16),
        "int" | "Int32" | "System.Int32" => Some(CsScalar::Int32),
        "uint" | "UInt32" | "System.UInt32" => Some(CsScalar::UInt32),
        "long" | "Int64" | "System.Int64" => Some(CsScalar::Int64),
        "ulong" | "UInt64" | "System.UInt64" => Some(CsScalar::UInt64),
        "float" | "Single" | "System.Single" => Some(CsScalar::Float),
        "double" | "Double" | "System.Double" => Some(CsScalar::Double),
        "bool" | "Boolean" | "System.Boolean" => Some(CsScalar::Bool),
        _ => None,
    }
}

#[derive(Clone)]
struct CsMethod {
    namespace: String,
    class_name: String,
    name: String,
    params: Vec<CsScalar>,
    ret: Option<CsScalar>,
}

fn cs_find_matching(tokens: &[String], open: usize, open_tok: &str, close_tok: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (k, t) in tokens.iter().enumerate().skip(open) {
        if t == open_tok {
            depth += 1;
        } else if t == close_tok {
            depth -= 1;
            if depth == 0 {
                return Some(k);
            }
        }
    }
    None
}

fn cs_join_ns(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

/// Find class/struct declarations with their body token ranges. Top-level and
/// namespace-nested declarations are supported; nested classes are skipped.
fn cs_collect_classes(
    tokens: &[String],
    start: usize,
    end: usize,
    ns_prefix: &str,
    out: &mut Vec<(String, String, usize, usize)>,
) {
    let mut i = start;
    while i < end {
        let t = &tokens[i];
        if t == "[" {
            if let Some(close) = cs_find_matching(tokens, i, "[", "]") {
                i = (close + 1).min(end);
                continue;
            }
            return;
        }
        if t == "namespace" {
            let mut j = i + 1;
            let mut name = String::new();
            while j < end && tokens[j] != "{" && tokens[j] != ";" {
                name.push_str(&tokens[j]);
                j += 1;
            }
            if j < end && tokens[j] == ";" {
                let combined = cs_join_ns(ns_prefix, &name);
                cs_collect_classes(tokens, j + 1, end, &combined, out);
                return;
            }
            if j < end && tokens[j] == "{" {
                if let Some(close) = cs_find_matching(tokens, j, "{", "}") {
                    let combined = cs_join_ns(ns_prefix, &name);
                    cs_collect_classes(tokens, j + 1, close.min(end), &combined, out);
                    i = close + 1;
                    continue;
                }
                return;
            }
            i = j + 1;
            continue;
        }
        if (t == "class" || t == "struct") && i + 1 < end && cs_is_ident(&tokens[i + 1]) {
            let name = tokens[i + 1].clone();
            let mut j = i + 2;
            let mut angle = 0i32;
            while j < end {
                match tokens[j].as_str() {
                    "<" => angle += 1,
                    ">" => {
                        if angle > 0 {
                            angle -= 1;
                        }
                    }
                    "{" if angle == 0 => break,
                    ";" => break,
                    _ => {}
                }
                j += 1;
            }
            if j < end && tokens[j] == "{" {
                if let Some(close) = cs_find_matching(tokens, j, "{", "}") {
                    out.push((
                        ns_prefix.to_string(),
                        name,
                        j + 1,
                        close.min(end),
                    ));
                    i = close + 1;
                    continue;
                }
            }
            i = j + 1;
            continue;
        }
        i += 1;
    }
}

fn cs_skip_to_semi(tokens: &[String], start: usize, end: usize) -> usize {
    let mut depth = 0i32;
    let mut k = start;
    while k < end {
        match tokens[k].as_str() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            ";" if depth == 0 => return k + 1,
            _ => {}
        }
        k += 1;
    }
    end
}

fn cs_parse_param(tokens: &[String]) -> Option<CsScalar> {
    let mut ts: Vec<&str> = tokens.iter().map(|s| s.as_str()).collect();
    while ts.first().copied() == Some("[") {
        let mut depth = 0i32;
        let mut close = None;
        for (k, t) in ts.iter().enumerate() {
            if *t == "[" {
                depth += 1;
            } else if *t == "]" {
                depth -= 1;
                if depth == 0 {
                    close = Some(k);
                    break;
                }
            }
        }
        let c = close?;
        ts.drain(0..=c);
    }
    if let Some(eq) = ts.iter().position(|t| *t == "=") {
        ts.truncate(eq);
    }
    while let Some(first) = ts.first().copied() {
        match first {
            "this" | "params" => {
                ts.remove(0);
            }
            "ref" | "out" | "in" => return None,
            _ => break,
        }
    }
    if ts.is_empty() {
        return None;
    }
    let type_str = if ts.len() == 1 {
        ts[0].to_string()
    } else if cs_is_ident(ts[ts.len() - 1]) {
        ts[..ts.len() - 1].join("")
    } else {
        return None;
    };
    cs_scalar_type(&type_str)
}

fn cs_parse_params(tokens: &[String]) -> Option<Vec<CsScalar>> {
    if tokens.is_empty() {
        return Some(Vec::new());
    }
    let mut parts: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut angle = 0i32;
    let mut brace = 0i32;
    for t in tokens {
        match t.as_str() {
            "(" => paren += 1,
            ")" => paren -= 1,
            "[" => bracket += 1,
            "]" => bracket -= 1,
            "<" => angle += 1,
            ">" => angle -= 1,
            "{" => brace += 1,
            "}" => brace -= 1,
            "," if paren == 0 && bracket == 0 && angle == 0 && brace == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(t.clone());
    }
    if !current.is_empty() {
        parts.push(current);
    }
    let mut out = Vec::new();
    for p in parts {
        out.push(cs_parse_param(&p)?);
    }
    Some(out)
}

fn cs_parse_methods(
    tokens: &[String],
    cstart: usize,
    cend: usize,
    namespace: &str,
    class_name: &str,
    out: &mut Vec<CsMethod>,
) {
    let mut i = cstart;
    while i < cend {
        let t = &tokens[i];
        if t == "[" {
            if let Some(close) = cs_find_matching(tokens, i, "[", "]") {
                i = (close + 1).min(cend);
                continue;
            }
            break;
        }
        if t == ";" {
            i += 1;
            continue;
        }
        if t == "{" {
            if let Some(close) = cs_find_matching(tokens, i, "{", "}") {
                i = (close + 1).min(cend);
                continue;
            }
            break;
        }
        let decl_start = i;
        let mut j = i;
        let mut paren = None;
        while j < cend {
            match tokens[j].as_str() {
                "[" => {
                    if let Some(close) = cs_find_matching(tokens, j, "[", "]") {
                        j = close + 1;
                        continue;
                    }
                    break;
                }
                "(" => {
                    paren = Some(j);
                    break;
                }
                ";" | "{" | "=>" | "=" => break,
                _ => j += 1,
            }
        }
        let Some(p) = paren else {
            if j >= cend {
                break;
            }
            match tokens[j].as_str() {
                "{" => {
                    if let Some(close) = cs_find_matching(tokens, j, "{", "}") {
                        i = (close + 1).min(cend);
                    } else {
                        break;
                    }
                }
                "=>" | "=" => {
                    i = cs_skip_to_semi(tokens, j + 1, cend);
                }
                _ => {
                    i = j + 1;
                }
            }
            continue;
        };
        if p == decl_start {
            i = p + 1;
            continue;
        }
        // Generic method name: `Name<T>(...)`; skip it.
        let generic_name = tokens[p - 1] == ">";
        let name_idx = p - 1;
        let name = tokens[name_idx].clone();
        let header_end = name_idx;
        let mut k = decl_start;
        let mut has_static = false;
        let mut bad_modifier = false;
        while k < header_end {
            let tk = &tokens[k];
            if cs_is_modifier(tk) {
                if tk == "static" {
                    has_static = true;
                }
                if matches!(tk.as_str(), "delegate" | "event") {
                    bad_modifier = true;
                }
                k += 1;
            } else {
                break;
            }
        }
        let ret_src = tokens[k..header_end].join("");
        let mut valid = !generic_name
            && !bad_modifier
            && has_static
            && cs_is_ident(&name)
            && !ret_src.is_empty();
        if valid && ret_src.contains("operator") {
            valid = false;
        }
        let ret = if valid {
            if ret_src == "void" {
                None
            } else if let Some(s) = cs_scalar_type(&ret_src) {
                Some(s)
            } else {
                valid = false;
                None
            }
        } else {
            None
        };
        let close = cs_find_matching(tokens, p, "(", ")");
        let Some(close) = close else { break };
        let close = close.min(cend.saturating_sub(1));
        let params = if valid {
            cs_parse_params(&tokens[p + 1..close])
        } else {
            None
        };
        let Some(params) = params else {
            // Skip the unsupported method body / declaration.
            i = cs_skip_to_semi(tokens, close + 1, cend);
            if close + 1 < cend {
                // Prefer skipping a real block when one follows.
                let mut q = close + 1;
                while q < cend && tokens[q] != "{" && tokens[q] != "=>" && tokens[q] != ";" {
                    q += 1;
                }
                if q < cend && tokens[q] == "{" {
                    if let Some(bc) = cs_find_matching(tokens, q, "{", "}") {
                        i = (bc + 1).min(cend);
                    }
                } else if q < cend && tokens[q] == "=>" {
                    i = cs_skip_to_semi(tokens, q + 1, cend);
                } else if q < cend && tokens[q] == ";" {
                    i = (q + 1).min(cend);
                }
            }
            continue;
        };
        out.push(CsMethod {
            namespace: namespace.to_string(),
            class_name: class_name.to_string(),
            name,
            params,
            ret,
        });
        // Skip method body / expression body / declaration.
        let mut q = close + 1;
        while q < cend && tokens[q] != "{" && tokens[q] != "=>" && tokens[q] != ";" {
            q += 1;
        }
        if q < cend && tokens[q] == "{" {
            if let Some(bc) = cs_find_matching(tokens, q, "{", "}") {
                i = (bc + 1).min(cend);
            } else {
                break;
            }
        } else if q < cend && tokens[q] == "=>" {
            i = cs_skip_to_semi(tokens, q + 1, cend);
        } else if q < cend && tokens[q] == ";" {
            i = q + 1;
        } else {
            i = cend;
        }
    }
}

fn cs_parse_methods_in_source(tokens: &[String]) -> Vec<CsMethod> {
    let mut classes = Vec::new();
    cs_collect_classes(tokens, 0, tokens.len(), "", &mut classes);
    let mut out = Vec::new();
    for (ns, class, start, end) in classes {
        cs_parse_methods(tokens, start, end, &ns, &class, &mut out);
    }
    out
}

fn cs_has_main(tokens: &[String]) -> bool {
    for i in 0..tokens.len() {
        if tokens[i] == "Main" && i + 1 < tokens.len() && tokens[i + 1] == "(" {
            if i > 0 && tokens[i - 1] == "." {
                continue;
            }
            let lo = i.saturating_sub(16);
            if tokens[lo..i].iter().any(|t| t == "static") {
                return true;
            }
        }
    }
    false
}

fn cs_unique_class(tokens: &[String], base: &str) -> String {
    if !tokens.iter().any(|t| t == base) {
        return base.to_string();
    }
    for n in 1..1000 {
        let candidate = format!("{base}{n}");
        if !tokens.iter().any(|t| t == &candidate) {
            return candidate;
        }
    }
    format!("{base}Press")
}

fn cs_method_c_call(m: &CsMethod, cfunc: &str, export_name: &str) -> String {
    let arity = m.params.len();
    let mut params = String::new();
    for i in 0..arity {
        if i > 0 {
            params.push_str(", ");
        }
        params.push_str(&format!("double p{i}"));
    }
    if params.is_empty() {
        params.push_str("void");
    }
    let mut body = String::new();
    body.push_str(&format!(
        "__attribute__((export_name({}))) double {cfunc}({params}) {{\n",
        cs_escape_c_string(export_name)
    ));
    body.push_str(&format!(
        "    MonoMethod *m = press_cs_find({}, {}, {}, {});\n",
        cs_escape_c_string(&m.namespace),
        cs_escape_c_string(&m.class_name),
        cs_escape_c_string(&m.name),
        arity
    ));
    body.push_str("    if (!m) return -999.0;\n");
    for (i, scalar) in m.params.iter().enumerate() {
        let cty = scalar.c_type();
        let line = match scalar {
            CsScalar::Bool => format!("uint8_t v{i} = p{i} != 0.0 ? 1 : 0;"),
            CsScalar::Float => format!("float v{i} = (float)p{i};"),
            CsScalar::Double => format!("double v{i} = p{i};"),
            _ => format!("{cty} v{i} = ({cty})p{i};"),
        };
        body.push_str("    ");
        body.push_str(&line);
        body.push('\n');
    }
    let args_expr = if arity == 0 {
        "0".to_string()
    } else {
        let refs: Vec<String> = (0..arity).map(|i| format!("&v{i}")).collect();
        body.push_str(&format!("    void *args[{arity}] = {{ {} }};\n", refs.join(", ")));
        "args".to_string()
    };
    body.push_str("    MonoObject *exc = 0;\n");
    body.push_str(&format!(
        "    MonoObject *r = mono_runtime_invoke(m, 0, {args_expr}, &exc);\n"
    ));
    match m.ret {
        None => {
            body.push_str("    (void)r;\n");
            body.push_str("    if (exc) return -998.0;\n");
            body.push_str("    return 0.0;\n");
        }
        Some(CsScalar::Bool) => {
            body.push_str("    if (exc || !r) return -998.0;\n");
            body.push_str("    return (*(uint8_t*)mono_object_unbox(r)) ? 1.0 : 0.0;\n");
        }
        Some(CsScalar::Double) => {
            body.push_str("    if (exc || !r) return -998.0;\n");
            body.push_str("    return *(double*)mono_object_unbox(r);\n");
        }
        Some(CsScalar::Float) => {
            body.push_str("    if (exc || !r) return -998.0;\n");
            body.push_str("    return (double)(*(float*)mono_object_unbox(r));\n");
        }
        Some(scalar) => {
            let cty = scalar.c_type();
            body.push_str("    if (exc || !r) return -998.0;\n");
            body.push_str(&format!(
                "    return (double)(*({cty}*)mono_object_unbox(r));\n"
            ));
        }
    }
    body.push_str("}\n\n");
    body
}

fn csharp_wrappers(
    member_sigs: &[(String, usize)],
    methods: &[CsMethod],
    assembly: &str,
) -> (String, Vec<String>) {
    let mut candidates: Vec<(&CsMethod, String)> = Vec::new();
    let mut seen_export = std::collections::HashSet::new();
    if !member_sigs.is_empty() {
        for (member, arity) in member_sigs {
            let bare = member.rsplit('.').next().unwrap_or(member).trim();
            if bare.is_empty() || bare == "dispatch" || !cs_is_ident(bare) {
                continue;
            }
            if !seen_export.insert(bare.to_string()) {
                continue;
            }
            let found = methods
                .iter()
                .find(|m| m.name == bare && m.params.len() == *arity)
                .or_else(|| methods.iter().find(|m| m.name == bare))
                .or_else(|| {
                    methods
                        .iter()
                        .find(|m| m.name.eq_ignore_ascii_case(bare) && m.params.len() == *arity)
                })
                .or_else(|| methods.iter().find(|m| m.name.eq_ignore_ascii_case(bare)));
            if let Some(m) = found {
                candidates.push((m, bare.to_string()));
            }
        }
    }
    if candidates.is_empty() {
        seen_export.clear();
        for m in methods {
            if seen_export.insert(m.name.clone()) {
                candidates.push((m, m.name.clone()));
            }
        }
    }

    let mut out = String::new();
    out.push_str("#include <stdint.h>\n\n");
    out.push_str("typedef struct _MonoObject MonoObject;\n");
    out.push_str("typedef struct _MonoMethod MonoMethod;\n");
    out.push_str("typedef struct _MonoAssembly MonoAssembly;\n");
    out.push_str("typedef struct _MonoClass MonoClass;\n");
    out.push_str("extern int initialize_runtime(void);\n");
    out.push_str("extern MonoAssembly* mono_wasm_assembly_load(const char *name);\n");
    out.push_str(
        "extern MonoClass* mono_wasm_assembly_find_class(MonoAssembly *assembly, const char *ns, const char *name);\n",
    );
    out.push_str("extern MonoMethod* mono_wasm_assembly_find_method(MonoClass *klass, const char *name, int arguments);\n");
    out.push_str("extern MonoObject* mono_runtime_invoke(MonoMethod *method, void *obj, void **params, MonoObject **exc);\n");
    out.push_str("extern void* mono_object_unbox(MonoObject *obj);\n");
    out.push_str("extern int64_t press_rt_put_raw(int64_t);\n");
    out.push_str("extern int64_t press_rt_concat_raw(int64_t, int64_t);\n\n");
    out.push_str("static MonoAssembly *press_cs_asm = 0;\n");
    out.push_str("static int press_cs_inited = 0;\n");
    out.push_str("static MonoAssembly *press_cs_assembly(void) {\n");
    out.push_str("    if (!press_cs_inited) { initialize_runtime(); press_cs_inited = 1; }\n");
    out.push_str(&format!(
        "    if (!press_cs_asm) press_cs_asm = mono_wasm_assembly_load({});\n",
        cs_escape_c_string(&format!("{assembly}.dll"))
    ));
    out.push_str("    return press_cs_asm;\n");
    out.push_str("}\n");
    out.push_str("static MonoMethod *press_cs_find(const char *ns, const char *type, const char *name, int arity) {\n");
    out.push_str("    MonoAssembly *a = press_cs_assembly();\n");
    out.push_str("    if (!a) return 0;\n");
    out.push_str("    MonoClass *c = mono_wasm_assembly_find_class(a, ns, type);\n");
    out.push_str("    if (!c) return 0;\n");
    out.push_str("    return mono_wasm_assembly_find_method(c, name, arity);\n");
    out.push_str("}\n\n");

    let mut exports: Vec<String> = Vec::new();
    for (idx, (m, export_name)) in candidates.iter().enumerate() {
        let cfunc = format!("press_cs_{idx}");
        out.push_str(&cs_method_c_call(m, &cfunc, export_name));
        exports.push(export_name.clone());
    }

    let defined: std::collections::HashSet<String> = exports.iter().cloned().collect();
    let user_names: std::collections::HashSet<&str> =
        methods.iter().map(|m| m.name.as_str()).collect();
    for b in ["inc", "add", "concat", "print", "raise", "release"] {
        if defined.contains(b) || user_names.contains(b) {
            continue;
        }
        let code = match b {
            "inc" => {
                "__attribute__((export_name(\"inc\"))) double press_builtin_inc(double a0) { return a0 + 1.0; }\n\n"
            }
            "add" => {
                "__attribute__((export_name(\"add\"))) double press_builtin_add(double a0, double a1) { return a0 + a1; }\n\n"
            }
            "concat" => {
                "__attribute__((export_name(\"concat\"))) int64_t press_builtin_concat(int64_t a, int64_t b) { return press_rt_concat_raw(a, b); }\n\n"
            }
            "print" => {
                "__attribute__((export_name(\"print\"))) int64_t press_builtin_print(int64_t v) { return press_rt_put_raw(v); }\n\n"
            }
            "raise" => {
                "__attribute__((export_name(\"raise\"))) int64_t press_builtin_raise(int64_t v) { (void)v; __builtin_trap(); return 0; }\n\n"
            }
            "release" => {
                "__attribute__((export_name(\"release\"))) int64_t press_builtin_release(int64_t v) { return v; }\n\n"
            }
            _ => continue,
        };
        out.push_str(code);
        exports.push(b.to_string());
    }
    (out, exports)
}

fn cs_leb_u32(bytes: &[u8], idx: &mut usize) -> Option<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    loop {
        if *idx >= bytes.len() || shift >= 35 {
            return None;
        }
        let b = bytes[*idx];
        *idx += 1;
        result |= ((b & 0x7f) as u32).checked_shl(shift)?;
        if b & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
    }
}

fn cs_wasm_export_names(module: &[u8]) -> Vec<String> {
    if module.len() < 8
        || &module[0..4] != b"\0asm"
        || &module[4..8] != &[1, 0, 0, 0]
    {
        return Vec::new();
    }
    let mut names = Vec::new();
    let mut i = 8usize;
    while i < module.len() {
        let sid = module[i];
        i += 1;
        let Some(sz) = cs_leb_u32(module, &mut i) else {
            return names;
        };
        let sz = sz as usize;
        if i + sz > module.len() {
            return names;
        }
        let body = &module[i..i + sz];
        if sid == 7 {
            let mut k = 0usize;
            let Some(count) = cs_leb_u32(body, &mut k) else {
                return names;
            };
            for _ in 0..count {
                let Some(nlen) = cs_leb_u32(body, &mut k) else {
                    return names;
                };
                let nlen = nlen as usize;
                if k + nlen > body.len() {
                    return names;
                }
                names.push(String::from_utf8_lossy(&body[k..k + nlen]).to_string());
                k += nlen;
                if k >= body.len() {
                    return names;
                }
                k += 1; // kind
                if cs_leb_u32(body, &mut k).is_none() {
                    return names;
                }
            }
        }
        i += sz;
    }
    names
}

/// A `dotnet publish` WASI bundle is a component. Return the core wasm module
/// section (section id 1) that exports the generated wrappers. A plain core
/// module is returned unchanged.
fn cs_extract_core_module(bytes: &[u8], wanted: &[String]) -> Result<Vec<u8>, String> {
    if bytes.len() < 8 || &bytes[0..4] != b"\0asm" {
        return Err("C# publish output is not a WebAssembly binary".to_string());
    }
    if &bytes[4..8] == &[1, 0, 0, 0] {
        return Ok(bytes.to_vec());
    }
    let mut candidates: Vec<Vec<u8>> = Vec::new();
    let mut i = 8usize;
    while i < bytes.len() {
        let sid = bytes[i];
        i += 1;
        let Some(sz) = cs_leb_u32(bytes, &mut i) else {
            break;
        };
        let sz = sz as usize;
        if i + sz > bytes.len() {
            break;
        }
        let payload = &bytes[i..i + sz];
        if sid == 1
            && payload.len() >= 8
            && &payload[0..4] == b"\0asm"
            && &payload[4..8] == &[1, 0, 0, 0]
        {
            candidates.push(payload.to_vec());
        }
        i += sz;
    }
    if candidates.is_empty() {
        return Err(
            "C# publish output component contains no core WebAssembly module section".to_string(),
        );
    }
    let mut best: Option<(usize, usize, Vec<u8>)> = None;
    for cand in candidates {
        let exports = cs_wasm_export_names(&cand);
        let score = wanted
            .iter()
            .filter(|w| exports.iter().any(|e| e == *w))
            .count();
        let size = cand.len();
        let take = match &best {
            None => true,
            Some((best_score, best_size, _)) => {
                score > *best_score || (score == *best_score && size > *best_size)
            }
        };
        if take {
            best = Some((score, size, cand));
        }
    }
    Ok(best.expect("candidate exists").2)
}

fn cs_find_wasm_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("wasm") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn cs_detect_assembly(files: &[(String, Vec<u8>)]) -> String {
    for (rel, data) in files {
        if !rel.to_ascii_lowercase().ends_with(".csproj") {
            continue;
        }
        let text = String::from_utf8_lossy(data);
        for tag in ["<AssemblyName>", "<assemblyname>"] {
            if let Some(pos) = text.find(tag) {
                let rest = &text[pos + tag.len()..];
                if let Some(end) = rest.find('<') {
                    let name = rest[..end].trim();
                    if !name.is_empty()
                        && name
                            .chars()
                            .all(|c| c == '_' || c == '.' || c == '-' || c.is_ascii_alphanumeric())
                        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    {
                        return name.to_string();
                    }
                }
            }
        }
        if let Some(stem) = Path::new(rel).file_stem().and_then(|s| s.to_str()) {
            if cs_is_ident(stem) {
                return stem.to_string();
            }
        }
    }
    "pressguest".to_string()
}

fn cs_project_path_safe(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') {
        return false;
    }
    !rel.split(['/', '\\']).any(|part| {
        part.is_empty()
            || part == "."
            || part == ".."
            || part.starts_with('.')
            || matches!(part, "obj" | "bin" | "target" | "toolchain")
    })
}

fn build_csharp_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let mut sources: Vec<(&str, &[u8])> = Vec::new();
    let mut source_text = String::new();
    for (rel, data) in files {
        if !rel.to_ascii_lowercase().ends_with(".cs") || is_ignorable(rel) {
            continue;
        }
        if rel.split(['/', '\\']).any(|p| matches!(p, "obj" | "bin")) {
            continue;
        }
        sources.push((rel.as_str(), data.as_slice()));
        source_text.push_str(&String::from_utf8_lossy(data));
        source_text.push('\n');
    }
    let real_files: Vec<&str> = files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .filter(|rel| !is_ignorable(rel))
        .collect();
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

    let tokens = cs_tokenize(&source_text);
    let methods = cs_parse_methods_in_source(&tokens);
    let assembly = cs_detect_assembly(files);
    let (wrapper, exported) = csharp_wrappers(member_sigs, &methods, &assembly);
    let user_exported: Vec<String> = exported.clone();
    let has_user_method = methods.iter().any(|m| {
        user_exported
            .iter()
            .any(|e| e == &m.name || m.name.eq_ignore_ascii_case(e))
    });
    if !has_user_method {
        return Err(format!(
            "C# frontend found no scalar-exportable public static methods in library `{libs}` in {} (requested members: {})",
            sandbox.display(),
            member_sigs
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let Some(dotnet) = find_csharp_dotnet() else {
        return build_script_guest(lang, libs, sandbox, files, &other_user_exports(&methods, member_sigs));
    };
    let Some(wasi_sdk) = find_csharp_wasi_sdk() else {
        return build_script_guest(lang, libs, sandbox, files, &other_user_exports(&methods, member_sigs));
    };

    let dir = temp_dir("csharp-build")?;
    let result = (|| -> Result<Vec<u8>, String> {
        for (rel, data) in &sources {
            if !cs_project_path_safe(rel) {
                continue;
            }
            let dest = dir.join(rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create C# source dir {}: {e}", parent.display()))?;
            }
            fs::write(&dest, data)
                .map_err(|e| format!("cannot copy C# source {rel}: {e}"))?;
        }
        if !cs_has_main(&tokens) {
            let entry = cs_unique_class(&tokens, "PressEntry");
            let main_src = format!(
                "public static class {entry}\n{{\n    public static void Main() {{ }}\n}}\n"
            );
            fs::write(dir.join("PressMain.cs"), main_src)
                .map_err(|e| format!("cannot write generated C# entry point: {e}"))?;
        }
        fs::write(dir.join("wrapper.c"), &wrapper)
            .map_err(|e| format!("cannot write C# wrapper.c: {e}"))?;
        let csproj_name = format!("{assembly}.csproj");
        let csproj_path = dir.join(&csproj_name);
        let csproj = format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n\
             \x20\x20<PropertyGroup>\n\
             \x20\x20\x20\x20<OutputType>Exe</OutputType>\n\
             \x20\x20\x20\x20<TargetFramework>net10.0</TargetFramework>\n\
             \x20\x20\x20\x20<RuntimeIdentifier>wasi-wasm</RuntimeIdentifier>\n\
             \x20\x20\x20\x20<InvariantGlobalization>true</InvariantGlobalization>\n\
             \x20\x20\x20\x20<WasmSingleFileBundle>true</WasmSingleFileBundle>\n\
             \x20\x20\x20\x20<PublishTrimmed>true</PublishTrimmed>\n\
             \x20\x20\x20\x20<AllowUnsafeBlocks>true</AllowUnsafeBlocks>\n\
             \x20\x20\x20\x20<WasmAllowUndefinedSymbols>true</WasmAllowUndefinedSymbols>\n\
             \x20\x20\x20\x20<AssemblyName>{assembly}</AssemblyName>\n\
             \x20\x20\x20\x20<RootNamespace>{assembly}</RootNamespace>\n\
             \x20\x20\x20\x20<Nullable>disable</Nullable>\n\
             \x20\x20\x20\x20<ImplicitUsings>disable</ImplicitUsings>\n\
             \x20\x20</PropertyGroup>\n\
             \x20\x20<ItemGroup>\n\
             \x20\x20\x20\x20<TrimmerRootAssembly Include=\"{assembly}\" />\n\
             \x20\x20\x20\x20<NativeFileReference Include=\"wrapper.c\" />\n\
             \x20\x20\x20\x20<LinkerArg Include=\"-Wl,--allow-undefined\" />\n\
             \x20\x20\x20\x20<LinkerArg Include=\"-Wl,--skip-wit-component\" />\n\
             \x20\x20</ItemGroup>\n\
             </Project>\n"
        );
        fs::write(&csproj_path, csproj)
            .map_err(|e| format!("cannot write {}: {e}", csproj_path.display()))?;

        let mut cmd = Command::new(&dotnet);
        cmd.arg("publish")
            .arg(&csproj_path)
            .arg("-c")
            .arg("Release")
            .arg("-r")
            .arg("wasi-wasm")
            .arg("--nologo");
        cmd.current_dir(&dir);
        cmd.env("WASI_SDK_PATH", &wasi_sdk);
        cmd.env("DOTNET_NOLOGO", "1");
        cmd.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1");
        cmd.env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1");
        if let Some(home) = env::var_os("HOME") {
            cmd.env("DOTNET_CLI_HOME", &home);
        } else {
            cmd.env("DOTNET_CLI_HOME", &dir);
        }
        let dotnet_dir = Path::new(&dotnet)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        if dotnet_dir.join("sdk").is_dir() {
            cmd.env("DOTNET_ROOT", &dotnet_dir);
        } else if env::var_os("DOTNET_ROOT").is_none() {
            cmd.env("DOTNET_ROOT", &dotnet_dir);
        }
        if let Some(path) = env::var_os("PATH") {
            let mut new_path = std::ffi::OsString::from(&dotnet_dir);
            new_path.push(":");
            new_path.push(format!("{}/bin", wasi_sdk.trim_end_matches('/')));
            new_path.push(":");
            new_path.push(&path);
            cmd.env("PATH", new_path);
        }
        let output = cmd
            .output()
            .map_err(|e| format!("failed to start C# build `{dotnet}`: {e}"))?;
        if !output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut msg = String::new();
            msg.push_str(&stderr);
            if !msg.trim().is_empty() && !stdout.trim().is_empty() {
                msg.push('\n');
            }
            msg.push_str(&stdout);
            let msg = msg.trim();
            let clipped: String = if msg.len() > 12000 {
                msg[msg.len() - 12000..].to_string()
            } else {
                msg.to_string()
            };
            return Err(format!("C# wasm build failed: {clipped}"));
        }
        let wasm_files = cs_find_wasm_files(&dir);
        let exact_name = format!("{assembly}.wasm");
        let mut chosen: Option<PathBuf> = wasm_files
            .iter()
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == exact_name)
            })
            .cloned();
        if chosen.is_none() {
            chosen = wasm_files
                .iter()
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n != "dotnet.wasm")
                })
                .max_by_key(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                .cloned();
        }
        let Some(wasm_path) = chosen else {
            return Err(format!(
                "C# wasm build did not produce a .wasm output under {} (found: {})",
                dir.display(),
                wasm_files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        let bytes = fs::read(&wasm_path)
            .map_err(|e| format!("cannot read C# wasm {}: {e}", wasm_path.display()))?;
        cs_extract_core_module(&bytes, &exported)
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

fn other_user_exports(methods: &[CsMethod], member_sigs: &[(String, usize)]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if !member_sigs.is_empty() {
        for (member, _) in member_sigs {
            let bare = member.rsplit('.').next().unwrap_or(member).trim();
            if bare.is_empty() || bare == "dispatch" || !cs_is_ident(bare) {
                continue;
            }
            let found = methods
                .iter()
                .any(|m| m.name == bare || m.name.eq_ignore_ascii_case(bare));
            if found && seen.insert(bare.to_string()) {
                out.push(bare.to_string());
            }
        }
    }
    if out.is_empty() {
        for m in methods {
            if seen.insert(m.name.clone()) {
                out.push(m.name.clone());
            }
        }
    }
    out
}
