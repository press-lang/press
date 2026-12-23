// Swift driver (real SwiftWasm runtime compiled to a wasm32-wasi module)
//
// Included by `press_wasm_frontend.rs`. The installed Swift package sources
// are copied into a temporary SwiftPM executable package, wrapped with
// `@_cdecl` scalar exports, and built with the host Swift 6.1+ toolchain and
// the installed `wasm32-unknown-wasi` Swift SDK (`swift build --swift-sdk`).
// The resulting `.wasm` is lowered through `press::wasm_lower` and linked into
// the native Press binary; no Swift runtime or process runs at run time.
//
// The Swift SDK is the SwiftWasm 6.1 artifact bundle installed by
// `swift sdk install` (see docs/RUNTIME-DIGESTS.md for the pinned URL/hash).
// Without a Swift toolchain or wasm Swift SDK the source-subset clang path is
// used so simple fixtures still build.

fn swift_candidates() -> Vec<String> {
    let mut out = Vec::new();
    for var in ["PRESS_SWIFTC", "SWIFTC"] {
        if let Ok(v) = env::var(var) {
            let v = v.trim();
            if !v.is_empty() && Path::new(v).is_file() {
                out.push(v.to_string());
            }
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let h = home.to_string_lossy();
        for rel in [
            ".rho/swift/toolchain/usr/libexec/swift/bin/swiftc",
            ".rho/swift/toolchain/usr/bin/swiftc",
            ".swiftly/current/usr/bin/swiftc",
            ".local/swift/usr/bin/swiftc",
        ] {
            out.push(format!("{h}/{rel}"));
        }
    }
    for p in [
        "/usr/bin/swiftc",
        "/usr/local/bin/swiftc",
        "/opt/swift/usr/bin/swiftc",
    ] {
        out.push(p.to_string());
    }
    if let Ok(path) = env::var("PATH") {
        for dir in path.split(':') {
            let p = Path::new(dir).join("swiftc");
            if p.is_file() {
                out.push(p.display().to_string());
            }
        }
    }
    out
}

fn find_swiftc() -> Option<String> {
    swift_candidates()
        .into_iter()
        .find(|c| Path::new(c).is_file())
}

fn swift_driver_bin(swiftc: &str) -> Option<String> {
    let dir = Path::new(swiftc).parent()?;
    for name in ["swift", "swift-driver"] {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p.display().to_string());
        }
    }
    // swiftc in `usr/libexec/swift/bin` has sibling `swift`; in `usr/bin`
    // the driver binary may live beside it as well.
    None
}

/// Find an installed `wasm32-unknown-wasi` Swift SDK id (the argument to
/// `swift build --swift-sdk`). `PRESS_SWIFT_SDK` overrides the search.
fn find_swift_wasi_sdk(swift_bin: &str) -> Option<String> {
    if let Ok(v) = env::var("PRESS_SWIFT_SDK") {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    if let Ok(out) = Command::new(swift_bin).args(["sdk", "list"]).output() {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let line = line.trim();
                if line.contains("wasm32-unknown-wasi") {
                    return Some(line.to_string());
                }
            }
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let dir = Path::new(&home).join(".swiftpm/swift-sdks");
        if let Ok(entries) = fs::read_dir(&dir) {
            let mut ids: Vec<String> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if !name.contains("wasm32-unknown-wasi") || !name.ends_with(".artifactbundle") {
                        return None;
                    }
                    name.strip_prefix("swift-wasm-")
                        .and_then(|s| s.strip_suffix(".artifactbundle"))
                        .map(str::to_string)
                })
                .collect();
            ids.sort();
            if let Some(id) = ids.pop() {
                return Some(id);
            }
        }
    }
    None
}

fn swift_version_ok(swiftc: &str) -> bool {
    let Ok(out) = Command::new(swiftc).arg("--version").output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(pos) = text.find("Swift version ") else {
        return false;
    };
    let rest = &text[pos + "Swift version ".len()..];
    let mut parts = rest.split('.');
    let major: u32 = parts
        .next()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let minor: u32 = parts
        .next()
        .map(|s| {
            s.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    major > 6 || (major == 6 && minor >= 1)
}

#[derive(Clone)]
struct SwiftFn {
    name: String,
    params: Vec<(String, String)>,
    ret: Option<String>,
}

fn swift_param_type_ok(t: &str) -> bool {
    matches!(
        t,
        "Int"
            | "Int8"
            | "Int16"
            | "Int32"
            | "Int64"
            | "UInt"
            | "UInt8"
            | "UInt16"
            | "UInt32"
            | "UInt64"
            | "Float"
            | "Double"
            | "Bool"
            | "CInt"
            | "CDouble"
            | "CFloat"
    )
}

fn swift_return_type_ok(t: &str) -> bool {
    swift_param_type_ok(t) || t == "Void" || t == "()"
}

/// Parse top-level `func name(...) -> Type` declarations with scalar params
/// (arity 0-2). Bodies and nested functions are ignored by the line scan.
fn parse_swift_functions(text: &str) -> Vec<SwiftFn> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(pos) = trimmed.find("func ") else {
            continue;
        };
        let rest = &trimmed[pos + 5..];
        let Some(open) = rest.find('(') else {
            continue;
        };
        let mut name = rest[..open].trim().to_string();
        if let Some(lt) = name.find('<') {
            name.truncate(lt);
        }
        if name.is_empty()
            || !name
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            continue;
        }
        let Some(close_rel) = rest[open + 1..].find(')') else {
            continue;
        };
        let close = open + 1 + close_rel;
        let params_src = &rest[open + 1..close];
        let mut params: Vec<(String, String)> = Vec::new();
        let mut ok = true;
        if !params_src.trim().is_empty() {
            for part in split_top_level(params_src, ',') {
                let p = part.trim();
                let Some((left, right)) = p.split_once(':') else {
                    ok = false;
                    break;
                };
                let ty = right.split_whitespace().next().unwrap_or("").trim();
                if !swift_param_type_ok(ty) {
                    ok = false;
                    break;
                }
                let left = left.trim();
                let label = match left.split_whitespace().collect::<Vec<_>>().as_slice() {
                    [single] => *single,
                    [label, _local] => *label,
                    _ => {
                        ok = false;
                        break;
                    }
                };
                params.push((label.to_string(), ty.to_string()));
            }
        }
        if !ok || params.len() > 2 {
            continue;
        }
        let after = rest[close + 1..].trim();
        let ret = if after.starts_with("->") {
            let r = after[2..].split('{').next().unwrap_or("").trim();
            let rty = r.split_whitespace().next().unwrap_or("").trim();
            if !swift_param_type_ok(rty) && rty != "Void" && rty != "()" {
                continue;
            }
            if rty == "Void" || rty == "()" {
                None
            } else {
                Some(rty.to_string())
            }
        } else {
            None
        };
        if seen.insert(name.clone()) {
            out.push(SwiftFn { name, params, ret });
        }
    }
    out
}

fn swift_call_arg(label: &str, ty: &str, idx: usize) -> String {
    let expr = match ty {
        "Bool" => format!("a{idx} != 0"),
        "Double" => format!("Double(a{idx})"),
        "Float" => format!("Float(a{idx})"),
        "Int" | "Int8" | "Int16" | "Int32" | "Int64" | "UInt" | "UInt8" | "UInt16" | "UInt32"
        | "UInt64" | "CInt" => format!("{ty}(a{idx})"),
        "CDouble" => format!("CDouble(a{idx})"),
        "CFloat" => format!("CFloat(a{idx})"),
        _ => format!("{ty}(a{idx})"),
    };
    if label == "_" {
        expr
    } else {
        format!("{label}: {expr}")
    }
}

fn swift_wrappers(member_sigs: &[(String, usize)], fns: &[SwiftFn]) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut exports: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut candidates: Vec<(&SwiftFn, String)> = Vec::new();
    for (member, _arity) in member_sigs {
        let bare = member.rsplit('.').next().unwrap_or(member).trim();
        if bare.is_empty() || !seen.insert(bare.to_string()) {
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
        for (i, (label, ty)) in f.params.iter().enumerate() {
            params.push(format!("_ a{i}: Double"));
            args.push(swift_call_arg(label, ty, i));
        }
        let call = format!("{}({})", f.name, args.join(", "));
        let (ret_ty, body) = match &f.ret {
            None => ("Double", format!("\t_ = {call}\n\treturn 0\n")),
            Some(ty) if ty == "Bool" => ("Double", format!("\treturn ({call}) ? 1 : 0\n")),
            Some(_) => ("Double", format!("\treturn Double({call})\n")),
        };
        out.push_str(&format!(
            "@_cdecl(\"{name}\")\npublic func press_swift_export_{id}({params}) -> {ret_ty} {{\n{body}}}\n\n",
            id = swift_ident(&name),
            params = params.join(", "),
        ));
        exports.push(name);
    }
    // Guest ABI builtins, as in the other runtime drivers.
    let defined: std::collections::HashSet<String> = exports.iter().cloned().collect();
    let user_names: std::collections::HashSet<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    let mut need_raw = false;
    for b in ["inc", "add", "concat", "print", "release"] {
        if defined.contains(b) || user_names.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "@_cdecl(\"inc\")\npublic func press_swift_builtin_inc(_ a0: Double) -> Double {\n\treturn a0 + 1\n}\n\n".to_string(),
            "add" => "@_cdecl(\"add\")\npublic func press_swift_builtin_add(_ a0: Double, _ a1: Double) -> Double {\n\treturn a0 + a1\n}\n\n".to_string(),
            "concat" => {
                need_raw = true;
                "@_cdecl(\"concat\")\npublic func press_swift_builtin_concat(_ a0: Int64, _ a1: Int64) -> Int64 {\n\treturn press_rt_concat_raw(a0, a1)\n}\n\n".to_string()
            }
            "print" => {
                need_raw = true;
                "@_cdecl(\"print\")\npublic func press_swift_builtin_print(_ v: Int64) -> Int64 {\n\treturn press_rt_put_raw(v)\n}\n\n".to_string()
            }
            "release" => "@_cdecl(\"release\")\npublic func press_swift_builtin_release(_ v: Int64) -> Int64 {\n\treturn v\n}\n\n".to_string(),
            _ => continue,
        };
        out.push_str(&body);
        exports.push(b.to_string());
    }
    if need_raw {
        out.insert_str(
            0,
            "@_silgen_name(\"press_rt_put_raw\")\nfunc press_rt_put_raw(_ v: Int64) -> Int64\n\n@_silgen_name(\"press_rt_concat_raw\")\nfunc press_rt_concat_raw(_ a: Int64, _ b: Int64) -> Int64\n\n",
        );
    }
    (out, exports)
}

fn swift_ident(s: &str) -> String {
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

fn build_swift_guest(
    lang: &str,
    libs: &str,
    sandbox: &Path,
    files: &[(String, Vec<u8>)],
    member_sigs: &[(String, usize)],
) -> Result<Vec<u8>, String> {
    let mut sources: Vec<PathBuf> = Vec::new();
    let mut source_text = String::new();
    for (rel, data) in files {
        if !rel.ends_with(".swift") {
            continue;
        }
        let path = sandbox.join(rel);
        sources.push(path);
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
    let fns = parse_swift_functions(&source_text);
    let (wrapper, exported) = swift_wrappers(member_sigs, &fns);
    if exported.is_empty() {
        return Err(format!(
            "Swift frontend found no scalar-exportable functions in library `{libs}` in {} (requested members: {})",
            sandbox.display(),
            member_sigs
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let Some(swiftc) = find_swiftc().filter(|c| swift_version_ok(c)) else {
        let member_names: Vec<String> = exported;
        return build_script_guest(lang, libs, sandbox, files, &member_names);
    };
    let Some(swift_bin) = swift_driver_bin(&swiftc) else {
        let member_names: Vec<String> = exported;
        return build_script_guest(lang, libs, sandbox, files, &member_names);
    };
    let Some(sdk) = find_swift_wasi_sdk(&swift_bin) else {
        let member_names: Vec<String> = exported;
        return build_script_guest(lang, libs, sandbox, files, &member_names);
    };
    let dir = temp_dir("swift-build")?;
    let src_dir = dir.join("Sources/lib");
    fs::create_dir_all(&src_dir).map_err(|e| format!("cannot create Swift build dir: {e}"))?;
    // Copy all Swift sources from the sandbox, preserving relative paths.
    for (rel, _) in files {
        if !rel.ends_with(".swift") {
            continue;
        }
        let src = sandbox.join(rel);
        if !src.is_file() {
            continue;
        }
        let dest = src_dir.join(rel.replace('/', "_"));
        if let Err(e) = fs::copy(&src, &dest) {
            return Err(format!("cannot copy Swift source {rel}: {e}"));
        }
    }
    fs::write(src_dir.join("press_guest_swift.swift"), &wrapper)
        .map_err(|e| format!("cannot write Swift wrapper: {e}"))?;
    fs::write(
        dir.join("Package.swift"),
        "// swift-tools-version:5.9\nimport PackageDescription\nlet package = Package(\n  name: \"lib\",\n  products: [.executable(name: \"lib\", targets: [\"lib\"])],\n  targets: [.executableTarget(name: \"lib\", path: \"Sources/lib\")]\n)\n",
    )
    .map_err(|e| format!("cannot write Package.swift: {e}"))?;
    let mut cmd = Command::new(&swift_bin);
    cmd.arg("build")
        .arg("--swift-sdk")
        .arg(&sdk)
        .arg("-c")
        .arg("release")
        .arg("--disable-sandbox")
        .arg("-Xlinker")
        .arg("--no-entry")
        .arg("-Xlinker")
        .arg("--allow-undefined")
        .arg("-Xlinker")
        .arg("-z,stack-size=1048576");
    for name in &exported {
        cmd.arg("-Xlinker").arg(format!("--export={name}"));
    }
    cmd.current_dir(&dir);
    cmd.env("SWIFT_BACKTRACE", "enable=no");
    // Keep package/cache writes inside the temporary build directory.
    cmd.env("HOME", &dir);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to start Swift build `{swift_bin}`: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Swift wasm build failed: {stderr}{stdout}"));
    }
    let wasm_path = dir.join(".build/wasm32-unknown-wasi/release/lib.wasm");
    let bytes = match fs::read(&wasm_path) {
        Ok(b) => b,
        Err(e) => {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!(
                "Swift wasm build did not produce {}: {e}",
                wasm_path.display()
            ));
        }
    };
    let _ = fs::remove_dir_all(&dir);
    Ok(bytes)
}
