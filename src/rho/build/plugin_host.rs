use super::*;
/// Compile the plugin host runtime plus a generated table of the plugins this
/// build pinned. Two objects come back because the generated half is per
/// project while the runtime half only changes when press changes.
///
/// The generated file is the sole place plugin identity crosses into the
/// produced binary: tag, pinned version, absolute executable path, exported
/// functions and their idle deadlines. Nothing is searched for at run time.
pub(crate) fn build_plugin_host(
    progress: &rho_ui::Progress,
    root: &Path,
    plugins: &[press::plugins::PluginBinding],
    features: &[&str],
) -> Result<Vec<PathBuf>, String> {
    // The plugin host is a Rust crate (`press_rt`, plan §18.4) — no C, no
    // gcc. `rho` generates the pinned-plugin table as Rust source, then
    // cargo-builds the crate with the table baked in through
    // PRESS_PLUGINS_GEN_RS (see src/press-rt/build.rs). The resulting
    // archive is cached by content (crate sources + generated table), so a
    // rebuild with different pins cannot reuse the wrong one.
    let crate_dir = locate_shim_dir(root, "src/press-rt").ok_or_else(|| {
        "plugin host crate (src/press-rt) not found near the press checkout".to_string()
    })?;
    let store = EnvironmentStore::from_env();
    let out_dir = store.plugins_dir().join(".host");
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;

    let generated = generate_plugin_table(root, plugins)?;
    let crate_sources = [
        crate_dir.join("Cargo.toml"),
        crate_dir.join("build.rs"),
        crate_dir.join("src/lib.rs"),
        crate_dir.join("src/arc.rs"),
        crate_dir.join("src/bridge.rs"),
        crate_dir.join("src/plugin.rs"),
        crate_dir.join("src/plugin_server.rs"),
        crate_dir.join("src/sys.rs"),
        crate_dir.join("src/value.rs"),
        crate_dir.join("src/wire.rs"),
        crate_dir.join("../bridge_scripts.rs"),
        crate_dir.join("../bridge_loaders/PressBridge.java"),
        crate_dir.join("empty_plugins_gen.rs"),
    ];
    let mut digest_input = Vec::new();
    for src in &crate_sources {
        digest_input.extend_from_slice(&format!("{}\0", src.display()).into_bytes());
        digest_input.extend_from_slice(
            &fs::read(src).map_err(|e| format!("cannot read {}: {}", src.display(), e))?,
        );
        digest_input.push(0);
    }
    digest_input.extend_from_slice(
        &fs::read(&generated).map_err(|e| format!("cannot read {}: {}", generated.display(), e))?,
    );
    // The feature set (§20.4/§20.5 debug poisoning + leak report) changes the
    // archive, so it is part of the content key: a --debug archive is never
    // reused by a normal build, or the other way round.
    digest_input.extend_from_slice(format!("features={}\0", features.join(",")).as_bytes());
    let target = cargo_target_triple();
    digest_input.extend_from_slice(
        format!("target={}\0", target.as_deref().unwrap_or_default()).as_bytes(),
    );
    let digest = sha256_of_parts(&[&digest_input])?;
    let short: String = digest.chars().take(16).collect();
    let object = out_dir.join(format!("press_rt.{}.o", short));
    if object.is_file() {
        progress.log(format!("plugin host up to date: {}", object.display()));
        return Ok(vec![object]);
    }

    // Cargo-build into a private target dir (one invocation per build; the
    // content digest above keeps the cache honest — plan §19.2 L2).
    let target_dir = out_dir.join(format!(".cargo-rt-{}", std::process::id()));
    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(crate_dir.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .env("PRESS_PLUGINS_GEN_RS", &generated);
    if let Some(triple) = &target {
        cmd.arg("--target").arg(triple);
    }
    if !features.is_empty() {
        cmd.arg("--features").arg(features.join(","));
    }
    let status = progress
        .run(&mut cmd)
        .map_err(|e| format!("cargo invocation failed for press_rt: {}", e))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&target_dir);
        return Err("plugin host (press_rt) failed to compile".to_string());
    }
    let release_dir = cargo_release_dir(&target_dir, target.as_deref());
    let archive = ["libpress_rt.a", "press_rt.lib"]
        .iter()
        .map(|name| release_dir.join(name))
        .find(|path| path.is_file());
    let Some(archive) = archive else {
        let _ = fs::remove_dir_all(&target_dir);
        return Err(format!(
            "cargo built no press_rt archive in {}",
            release_dir.display()
        ));
    };
    let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = out_dir.join(format!(".press_rt.{}.{}.o", std::process::id(), counter));
    fs::copy(&archive, &temporary).map_err(|e| format!("failed to stage plugin host: {}", e))?;
    let _ = fs::remove_dir_all(&target_dir);
    fs::rename(&temporary, &object)
        .map_err(|e| format!("failed to publish {}: {}", object.display(), e))?;
    Ok(vec![object])
}

/// Write `press_plugins_gen.rs` next to the other generated build files.
/// The table is Rust now: `press_rt` is a Rust crate (§18.4) and the
/// generated statics carry the exact `press_plugins` / `press_plugin_count`
/// names its code reads.
pub(crate) fn generate_plugin_table(
    root: &Path,
    plugins: &[press::plugins::PluginBinding],
) -> Result<PathBuf, String> {
    let path = root.join("press_plugins_gen.rs");
    let mut text = String::new();
    text.push_str("// Generated by `rho build`. Do not edit.\n\n");
    for (index, binding) in plugins.iter().enumerate() {
        text.push_str(&format!(
            "static PRESS_PLUGIN_FNS_{}: [PressPluginFn; {}] = [\n",
            index,
            binding.functions.len()
        ));
        for (name, idle_ms) in &binding.functions {
            text.push_str(&format!(
                "    PressPluginFn {{ name: {} as *const u8 as *const c_char, idle_ms: {} }},\n",
                rust_byte_string(name),
                idle_ms
            ));
        }
        text.push_str("];\n\n");
    }
    text.push_str(&format!(
        "#[no_mangle]\npub static press_plugins: [PressPluginDesc; {}] = [\n",
        plugins.len()
    ));
    for (index, binding) in plugins.iter().enumerate() {
        text.push_str(&format!(
            concat!(
                "    PressPluginDesc {{ tag: {} as *const u8 as *const c_char, ",
                "version: {} as *const u8 as *const c_char, ",
                "exe: {} as *const u8 as *const c_char, ",
                "fns: PRESS_PLUGIN_FNS_{}.as_ptr(), n_fns: {} as u32, _pad: 0 }},\n"
            ),
            rust_byte_string(&binding.tag),
            rust_byte_string(&binding.version),
            rust_byte_string(&binding.exe.display().to_string()),
            index,
            binding.functions.len()
        ));
    }
    text.push_str("];\n\n");
    text.push_str(&format!(
        "#[no_mangle]\npub static press_plugin_count: u32 = {};\n",
        plugins.len()
    ));
    fs::write(&path, &text).map_err(|e| format!("failed to write {}: {}", path.display(), e))?;
    Ok(path)
}

/// A NUL-terminated Rust byte-string literal (`b"lua\0"`). Paths and names
/// come from the store/manifests, which a user controls, so quotes and
/// backslashes must not break out of the literal.
pub(crate) fn rust_byte_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 3);
    out.push_str("b\"");
    for b in value.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\x{:02x}", b)),
        }
    }
    out.push_str("\\0\"");
    out
}
