// Go driver (real Go runtime compiled to a wasm32-wasip1 reactor)
//
// Included by `press_wasm_frontend.rs`. The installed Go package sources are
// copied into a temporary module, wrapped with `//go:wasmexport` scalar
// functions, and built with host Go >= 1.24 as a wasip1 reactor
// (`-buildmode=c-shared`). The paper I3 `_initialize` export is called once
// from the lowered guest init (see `wasm_lower.rs` gen_init), then exported
// members are called directly from Press code with no Go process at run time.
//
// If no Go >= 1.24 toolchain is available, the driver falls back to the
// source-subset clang path so simple fixtures still build.

fn go_candidates() -> Vec<String> {
    let mut out = Vec::new();
    for var in ["PRESS_GO", "GO"] {
        if let Ok(v) = env::var(var) {
            let v = v.trim();
            if !v.is_empty() && Path::new(v).is_file() {
                out.push(v.to_string());
            }
        }
    }
    if let Ok(root) = env::var("GOROOT") {
        let p = Path::new(root.trim_end_matches('/')).join("bin").join("go");
        if p.is_file() {
            out.push(p.display().to_string());
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let h = home.to_string_lossy();
        for rel in [
            ".rho/go/toolchain/usr/lib/go-1.26/bin/go",
            ".rho/go/toolchain/usr/lib/go-1.25/bin/go",
            ".rho/go/toolchain/usr/lib/go-1.24/bin/go",
            ".rho/go/toolchain/usr/local/go/bin/go",
            "go/bin/go",
            ".local/go/bin/go",
        ] {
            out.push(format!("{h}/{rel}"));
        }
    }
    for v in ["1.26", "1.25", "1.24"] {
        out.push(format!("/usr/lib/go-{v}/bin/go"));
        out.push(format!("/usr/local/go{v}/bin/go"));
    }
    out.push("/usr/local/go/bin/go".to_string());
    out.push("/usr/bin/go".to_string());
    out
}

fn find_go() -> Option<String> {
    for c in go_candidates() {
        if Path::new(&c).is_file() {
            return Some(c);
        }
    }
    if let Ok(path) = env::var("PATH") {
        for dir in path.split(':') {
            let p = Path::new(dir).join("go");
            if p.is_file() {
                return Some(p.display().to_string());
            }
        }
    }
    None
}

/// Go 1.24 is the first release with `//go:wasmexport` and wasip1 reactors
/// (`-buildmode=c-shared`).
fn go_version_ok(go: &str) -> bool {
    let Ok(out) = Command::new(go).arg("version").output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(pos) = text.find("go1.") else {
        return false;
    };
    let minor: u32 = text[pos + 4..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0);
    minor >= 24
}

/// `Some(is_bool)` for Go scalar types that can cross the numeric ABI.
fn go_scalar_kind(t: &str) -> Option<bool> {
    match t {
        "int" | "int8" | "int16" | "int32" | "int64" | "uint" | "uint8" | "uint16" | "uint32"
        | "uint64" | "uintptr" | "byte" | "rune" | "float32" | "float64" => Some(false),
        "bool" => Some(true),
        _ => None,
    }
}

#[derive(Clone)]
struct GoFn {
    name: String,
    params: Vec<String>,
    ret: Option<String>,
}

fn parse_go_param_types(src: &str) -> Option<Vec<String>> {
    let src = src.trim();
    if src.is_empty() {
        return Some(Vec::new());
    }
    let parts = split_top_level(src, ',');
    let mut types: Vec<String> = Vec::new();
    let mut pending: Option<String> = None;
    for part in parts.iter().rev() {
        let p = part.trim();
        if p.is_empty() {
            return None;
        }
        let tokens: Vec<&str> = p.split_whitespace().collect();
        let ty = if tokens.len() >= 2 {
            let t = tokens[tokens.len() - 1].to_string();
            pending = Some(t.clone());
            t
        } else {
            pending.clone()?
        };
        if ty.starts_with("...") {
            return None;
        }
        types.push(ty);
    }
    types.reverse();
    if types.iter().any(|t| go_scalar_kind(t).is_none()) {
        return None;
    }
    Some(types)
}

fn parse_go_result_type(src: &str) -> Option<Option<String>> {
    let s = src.trim();
    if s.is_empty() {
        return Some(None);
    }
    let inner = if s.starts_with('(') {
        let close = s.find(')')?;
        &s[1..close]
    } else {
        s
    };
    let inner = inner.trim();
    if inner.is_empty() {
        return Some(None);
    }
    let parts = split_top_level(inner, ',');
    if parts.len() != 1 {
        return None;
    }
    let tokens: Vec<&str> = parts[0].trim().split_whitespace().collect();
    let ty = tokens.last()?.to_string();
    if go_scalar_kind(&ty).is_none() {
        return None;
    }
    Some(Some(ty))
}

fn parse_go_functions(text: &str) -> Vec<GoFn> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find("func ") {
        let start = pos + rel;
        let line_start = text[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
        if !text[line_start..start].trim().is_empty() {
            pos = start + 5;
            continue;
        }
        let mut i = start + 5;
        while i < text.len() && text.as_bytes()[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < text.len() && text.as_bytes()[i] == b'(' {
            // Method with receiver: not a package-level function.
            pos = i;
            continue;
        }
        let name_start = i;
        while i < text.len() {
            let c = text.as_bytes()[i];
            if c == b'_' || c.is_ascii_alphanumeric() {
                i += 1;
            } else {
                break;
            }
        }
        let name = text[name_start..i].to_string();
        while i < text.len() && text.as_bytes()[i].is_ascii_whitespace() {
            i += 1;
        }
        if name.is_empty() || i >= text.len() || text.as_bytes()[i] != b'(' {
            pos = start + 5;
            continue;
        }
        let open = i;
        let mut depth = 0i32;
        let mut close = None;
        for (k, c) in text[open..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(open + k);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else { break };
        let after = &text[close + 1..];
        let end = after
            .find('{')
            .or_else(|| after.find('\n'))
            .unwrap_or(after.len());
        let ret_src = after[..end].trim();
        pos = close + 1;
        if name == "main" || name == "init" || !seen.insert(name.clone()) {
            continue;
        }
        let Some(params) = parse_go_param_types(&text[open + 1..close]) else {
            continue;
        };
        if params.len() > 2 {
            continue;
        }
        let Some(ret) = parse_go_result_type(ret_src) else {
            continue;
        };
        out.push(GoFn { name, params, ret });
    }
    out
}

fn go_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '_' || c.is_ascii_alphanumeric() {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Generate `//go:wasmexport` wrappers with `float64` parameters/results for
/// the requested members (or all parsed functions when no members were
/// requested).
fn go_wrapper_source(members: &[(String, usize)], fns: &[GoFn]) -> (String, Vec<String>) {
    let mut out = String::from("package main\n\n");
    let mut exported = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut candidates: Vec<(&GoFn, String)> = Vec::new();
    for (member, _arity) in members {
        let bare = member.rsplit('.').next().unwrap_or(member).trim();
        if bare.is_empty()
            || !bare.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
            || !seen.insert(bare.to_string())
        {
            continue;
        }
        if let Some(f) = fns.iter().find(|f| f.name == bare) {
            candidates.push((f, bare.to_string()));
        }
    }
    if candidates.is_empty() {
        for f in fns {
            if seen.insert(f.name.clone()) {
                candidates.push((f, f.name.clone()));
            }
        }
    }
    for (f, name) in candidates {
        let mut params = Vec::new();
        let mut args = Vec::new();
        for (i, ty) in f.params.iter().enumerate() {
            params.push(format!("a{i} float64"));
            if go_scalar_kind(ty) == Some(true) {
                args.push(format!("a{i} != 0"));
            } else {
                args.push(format!("{ty}(a{i})"));
            }
        }
        let params_src = params.join(", ");
        let args_src = args.join(", ");
        let body = match &f.ret {
            None => format!("\t{name}({args_src})\n\treturn 0\n"),
            Some(ty) if go_scalar_kind(ty) == Some(true) => {
                format!("\tif {name}({args_src}) {{\n\t\treturn 1\n\t}}\n\treturn 0\n")
            }
            Some(_) => format!("\treturn float64({name}({args_src}))\n"),
        };
        let go_name = format!("press_wasm_export_{}", go_ident(&name));
        out.push_str(&format!(
            "//go:wasmexport {name}\nfunc {go_name}({params_src}) float64 {{\n{body}}}\n\n"
        ));
        exported.push(name);
    }
    // Guest ABI builtins, as in the other runtime drivers: `print` and
    // `concat` forward the raw press_val to the host runtime helpers; `inc`
    // is a numeric helper. Only add them when the library does not define
    // them itself, so exports never collide.
    let defined: std::collections::HashSet<String> = exported.iter().cloned().collect();
    let builtin_names = ["inc", "add", "concat", "print", "raise", "release"];
    let user_names: std::collections::HashSet<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    let mut need_raw = false;
    for b in builtin_names {
        if defined.contains(b) || user_names.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => {
"//go:wasmexport inc\nfunc press_wasm_export_inc(a0 float64) float64 {\n\treturn a0 + 1\n}\n\n".to_string()
            }
            "add" => "//go:wasmexport add\nfunc press_wasm_export_add(a0 float64, a1 float64) float64 {\n\treturn a0 + a1\n}\n\n".to_string(),
            "concat" => {
                need_raw = true;
                "//go:wasmexport concat\nfunc press_wasm_export_concat(a0 int64, a1 int64) int64 {\n\treturn press_rt_concat_raw(a0, a1)\n}\n\n".to_string()
            }
            "print" => {
                need_raw = true;
                "//go:wasmexport print\nfunc press_wasm_export_print(v int64) int64 {\n\treturn press_rt_put_raw(v)\n}\n\n".to_string()
            }
            "release" => "//go:wasmexport release\nfunc press_wasm_export_release(v int64) int64 {\n\treturn v\n}\n\n".to_string(),
            _ => continue,
        };
        out.push_str(&body);
        exported.push(b.to_string());
    }
    if need_raw {
        let header = "package main\n\n";
        out.insert_str(
            header.len(),
            "//go:wasmimport env press_rt_put_raw\nfunc press_rt_put_raw(v int64) int64\n\n//go:wasmimport env press_rt_concat_raw\nfunc press_rt_concat_raw(a int64, b int64) int64\n\n",
        );
    }
    (out, exported)
}

fn go_package_sources(files: &[(String, Vec<u8>)], libs: &str) -> Vec<(String, String)> {
    let mut groups: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for (rel, data) in files {
        if !rel.ends_with(".go") || rel.ends_with("_test.go") {
            continue;
        }
        let text = String::from_utf8_lossy(data).to_string();
        match rel.rsplit_once('/') {
            Some((dir, file)) => groups
                .entry(dir.to_string())
                .or_default()
                .push((file.to_string(), text)),
            None => groups
                .entry(String::new())
                .or_default()
                .push((rel.clone(), text)),
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let wanted = libs.split_whitespace().last().unwrap_or(libs);
    let wanted = wanted.rsplit('/').next().unwrap_or(wanted);
    let wanted = wanted
        .split('@')
        .next()
        .unwrap_or(wanted)
        .to_ascii_lowercase()
        .replace('-', "_");
    let mut best: Option<(i32, String)> = None;
    for dir in groups.keys() {
        let last = dir.rsplit('/').next().unwrap_or(dir);
        let last_norm = last
            .split('@')
            .next()
            .unwrap_or(last)
            .to_ascii_lowercase()
            .replace('-', "_");
        let mut score = 0i32;
        if last_norm == wanted {
            score += 10;
        } else if !wanted.is_empty() && last_norm.starts_with(&wanted) {
            score += 5;
        }
        if dir.is_empty() {
            // The sandbox root is the package under test; prefer it over a
            // downloaded module cache entry unless the library name matches
            // that entry.
            score += 6;
        }
        if dir.contains("pkg/mod") {
            score += 2;
        }
        let better = match &best {
            None => true,
            Some((s, d)) => score > *s || (score == *s && dir < d),
        };
        if better {
            best = Some((score, dir.clone()));
        }
    }
    let dir = best.map(|(_, d)| d).unwrap_or_default();
    groups.remove(&dir).unwrap_or_default()
}

fn rewrite_go_package_clause(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut done = false;
    for line in text.lines() {
        if !done && line.trim_start().starts_with("package ") {
            out.push_str("package main\n");
            done = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        out.insert_str(0, "package main\n");
    }
    out
}

fn rewrite_go_replace_line(line: &str, sandbox: &Path) -> String {
    // `replace old => ./local/path [version]`: make relative local paths
    // absolute so the temp build directory resolves them from the sandbox.
    let Some((left, right)) = line.split_once("=>") else {
        return line.to_string();
    };
    let right_trim = right.trim();
    if !(right_trim.starts_with("./") || right_trim.starts_with("../")) {
        return line.to_string();
    }
    let (path_part, version_part) = match right_trim.split_once(' ') {
        Some((p, v)) => (p, Some(v)),
        None => (right_trim, None),
    };
    let abs = sandbox.join(path_part);
    let abs = fs::canonicalize(&abs).unwrap_or(abs);
    match version_part {
        Some(v) => format!("{} => {} {}", left.trim_end(), abs.display(), v.trim()),
        None => format!("{} => {}", left.trim_end(), abs.display()),
    }
}

fn build_go_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let sources = go_package_sources(files, libs);
    if sources.is_empty() {
        let real_files: Vec<&str> = files
            .iter()
            .map(|(rel, _)| rel.as_str())
            .filter(|rel| !is_ignorable(rel))
            .collect();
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
    let Some(go) = find_go().filter(|g| go_version_ok(g)) else {
        // Host Go >= 1.24 is not available: keep the source-subset clang
        // frontend so simple fixtures still build without the Go toolchain.
        let member_names: Vec<String> = member_sigs.iter().map(|(n, _)| n.clone()).collect();
        return build_script_guest(lang, libs, sandbox, files, &member_names);
    };
    let mut combined = String::new();
    for (_, text) in &sources {
        combined.push_str(text);
        combined.push('\n');
    }
    let fns = parse_go_functions(&combined);
    let (wrapper, exported) = go_wrapper_source(member_sigs, &fns);
    if exported.is_empty() {
        return Err(format!(
            "Go frontend found no scalar-exportable functions in library `{libs}` in {} (requested members: {})",
            sandbox.display(),
            member_sigs
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let dir = temp_dir("go-build")?;
    let pkg_dir = dir.join("src");
    fs::create_dir_all(&pkg_dir).map_err(|e| format!("cannot create Go build dir: {e}"))?;
    for (name, text) in &sources {
        let rewritten = rewrite_go_package_clause(text);
        fs::write(pkg_dir.join(name), rewritten)
            .map_err(|e| format!("cannot write Go source {name}: {e}"))?;
    }
    let has_main = combined
        .lines()
        .any(|l| l.trim_start().starts_with("func main("));
    let mut wrapper_src = wrapper;
    if !has_main {
        // In a wasip1 c-shared reactor, _initialize runs the Go scheduler loop
        // until all goroutines block. An empty main returns at once, so the
        // runtime calls proc_exit(0) and the host never reaches the exports.
        // A main blocked forever lets init return with the scheduler idle.
        wrapper_src.push_str("func main() { select {} }\n");
    }
    fs::write(pkg_dir.join("press_guest_go.go"), wrapper_src)
        .map_err(|e| format!("cannot write Go wrapper: {e}"))?;
    // Reuse module requirements installed by the Go package manager in the
    // sandbox (rho runs `go get` there). Keep the module cache so external
    // module dependencies resolve without a second download.
    let sandbox_gomod = sandbox.join("go.mod");
    let gomod_text = match fs::read_to_string(&sandbox_gomod) {
        Ok(text) if text.contains("require") => {
            let mut out = String::new();
            let mut module_replaced = false;
            for line in text.lines() {
                let trimmed = line.trim_start();
                if !module_replaced && trimmed.starts_with("module ") {
                    out.push_str("module pressguest\n");
                    module_replaced = true;
                } else if trimmed.starts_with("replace ") {
                    // Keep replace directives, but resolve relative local paths
                    // against the sandbox so they still work from the temp dir.
                    out.push_str(&rewrite_go_replace_line(line, sandbox));
                    out.push('\n');
                } else {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            if !module_replaced {
                out.insert_str(0, "module pressguest\n");
            }
            out
        }
        _ => "module pressguest\n\ngo 1.24\n".to_string(),
    };
    fs::write(pkg_dir.join("go.mod"), gomod_text)
        .map_err(|e| format!("cannot write go.mod: {e}"))?;
    if let Ok(sum) = fs::read(sandbox.join("go.sum")) {
        let _ = fs::write(pkg_dir.join("go.sum"), sum);
    }
    let sandbox_modcache = sandbox.join("pkg/mod");
    let out_wasm = dir.join("guest.wasm");
    let mut cmd = Command::new(&go);
    cmd.arg("build")
        .arg("-buildmode=c-shared")
        .arg("-buildvcs=false")
        .arg("-trimpath")
        .arg("-o")
        .arg(&out_wasm)
        .arg(".");
    cmd.current_dir(&pkg_dir);
    cmd.env("GOOS", "wasip1");
    cmd.env("GOARCH", "wasm");
    cmd.env("CGO_ENABLED", "0");
    cmd.env("GOTOOLCHAIN", "local");
    cmd.env("GOWORK", "off");
    cmd.env("GOFLAGS", "-mod=mod");
    cmd.env("GOCACHE", dir.join("gocache"));
    cmd.env("GOPATH", dir.join("gopath"));
    if sandbox_modcache.is_dir() {
        cmd.env("GOMODCACHE", &sandbox_modcache);
    } else {
        cmd.env("GOMODCACHE", dir.join("gomodcache"));
    }
    cmd.env("GOSUMDB", "off");
    cmd.env("HOME", &dir);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start Go compiler `{go}`: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Go wasm build failed: {stderr}"));
    }
    let bytes = fs::read(&out_wasm).map_err(|e| format!("cannot read Go wasm artifact: {e}"))?;
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}
