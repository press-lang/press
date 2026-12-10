//! Plugin installation, pinning and run-time dispatch (plan phases 3 and 4).
//!
//! Tests that only touch the store run everywhere. Tests that build and run a
//! Press program need `llc` and `gcc`, so they skip with a note when the
//! toolchain is absent, exactly like `tests/shim_test.rs`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use press::environment::EnvironmentStore;
use press::plugins;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/plugin_fixture.py"
);

/// Every function name the fixtures can answer, with its manifest timeout.
const ALL_FUNCTIONS: &[(&str, &str)] = &[
    ("echo", "default"),
    ("plus", "default"),
    ("notnull", "default"),
    ("fail", "default"),
    ("ask_host", "default"),
    ("frames", "default"),
    ("reentrant", "default"),
    ("never", "default"),
    ("dies", "default"),
    ("nonsense", "default"),
    ("wrong_kind", "default"),
    ("silent", "default"),
];

// ---------------------------------------------------------------------------
// Scratch space
// ---------------------------------------------------------------------------

fn scratch(name: &str) -> PathBuf {
    let unique = format!(
        "press_plugin_test_{}_{}_{}",
        std::process::id(),
        name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    fs::create_dir_all(&dir).expect("create scratch directory");
    dir
}

/// A `--help`-style helper: the rho binary under test.
fn rho_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rho"))
}

/// Run rho for one store. Every test isolates `PRESS_RHO_HOME` so plugin
/// installs cannot leak into the developer's real store.
fn rho(store: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(rho_binary());
    cmd.args(args).current_dir(cwd).env("PRESS_RHO_HOME", store);
    apply_path(&mut cmd);
    cmd.output().expect("run rho")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn combined(out: &Output) -> String {
    format!("{}{}", stdout(out), stderr(out))
}

fn ok(store: &Path, cwd: &Path, args: &[&str]) -> String {
    let out = rho(store, cwd, args);
    assert!(
        out.status.success(),
        "rho {:?} failed:\n{}",
        args,
        combined(&out)
    );
    combined(&out)
}

// ---------------------------------------------------------------------------
// Toolchain gate for the tests that actually build a program
// ---------------------------------------------------------------------------

fn locate(program: &str) -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for dir in ["/usr/bin", "/usr/lib/llvm-21/bin"] {
        let candidate = Path::new(dir).join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn toolchain_available() -> bool {
    locate("llc").is_some() && locate("gcc").is_some()
}

/// `llc` is frequently installed but not on `PATH`; add the usual places so a
/// build works the same way `tests/shim_test.rs` makes it work.
fn apply_path(cmd: &mut Command) {
    let mut path = std::env::var("PATH").unwrap_or_default();
    for program in ["llc", "gcc"] {
        if let Some(found) = locate(program) {
            if let Some(parent) = found.parent() {
                let parent = parent.display().to_string();
                if !path.split(':').any(|entry| entry == parent) {
                    path = format!("{parent}:{path}");
                }
            }
        }
    }
    cmd.env("PATH", path);
}

fn skip_if_no_toolchain(what: &str) -> bool {
    if toolchain_available() {
        return false;
    }
    eprintln!("skipping {what}: llc or gcc not available");
    true
}

// ---------------------------------------------------------------------------
// Building plugin sources and projects
// ---------------------------------------------------------------------------

/// Write a plugin directory: a `plugin.json` plus an executable wrapper around
/// the shared python fixture. `extra_env` lines go into the wrapper so a test
/// can force a handshake mismatch or a slow reply.
fn plugin_source(
    dir: &Path,
    tag: &str,
    version: &str,
    functions: &[(&str, &str)],
    extra_env: &[(&str, &str)],
) {
    let _ = extra_env;
    fs::create_dir_all(dir.join("bin")).expect("create bin");
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!("export PP_TAG={tag}\n"));
    script.push_str(&format!("export PP_VERSION={version}\n"));
    for (key, value) in extra_env {
        script.push_str(&format!("export {key}={value}\n"));
    }
    script.push_str(&format!("exec python3 '{FIXTURE}' \"$@\"\n"));
    let exe = dir.join("bin").join(format!("{tag}-plugin"));
    write_executable(&exe, &script);

    let manifest = manifest_json(
        tag,
        version,
        &format!("bin/{}-plugin", tag),
        functions,
        None,
    );
    fs::write(dir.join("plugin.json"), manifest).expect("write plugin.json");
}

fn manifest_json(
    tag: &str,
    version: &str,
    executable: &str,
    functions: &[(&str, &str)],
    build_command: Option<&str>,
) -> String {
    let fns: Vec<String> = functions
        .iter()
        .map(|(name, timeout)| format!("{{\"name\": \"{name}\", \"timeout\": \"{timeout}\"}}"))
        .collect();
    let build = match build_command {
        Some(cmd) => format!(", \"build_command\": {}", json_string(cmd)),
        None => String::new(),
    };
    format!(
        "{{\"manifest_version\": 1, \"protocol\": 1, \"tag\": {tag}, \"version\": {version}, \
         \"executable\": {executable}, \"functions\": [{}]{build}}}",
        fns.join(", "),
        tag = json_string(tag),
        version = json_string(version),
        executable = json_string(executable),
    )
}

fn json_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn write_executable(path: &Path, text: &str) {
    let mut file = fs::File::create(path).expect("create executable");
    file.write_all(text.as_bytes()).expect("write executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).unwrap().permissions().mode() | 0o111;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// A project directory with one entry point and a pin for `tag`.
fn project(name: &str, source: &str) -> PathBuf {
    let dir = scratch(name);
    let src = dir.join("pressSRC");
    fs::create_dir_all(&src).expect("create pressSRC");
    fs::write(src.join("main.pressl"), source).expect("write main.pressl");
    dir
}

/// Installation is only offered by the interactive manager, which reviews the
/// plan and then calls the same library function with trust. Tests stand in for
/// that step by calling the library directly; the CLI itself must refuse `--yes`.
fn lib_install(
    store: &Path,
    source: &Path,
    force: bool,
) -> Result<plugins::InstalledPlugin, String> {
    plugins::install(&EnvironmentStore::new(store), source, true, force)
}

fn install(store: &Path, source: &Path) -> String {
    let plugin =
        lib_install(store, source, false).unwrap_or_else(|e| panic!("install failed:\n{e}"));
    format!("installed plugin {} {}", plugin.tag(), plugin.version())
}

/// The text of an install outcome, whether it succeeded or was refused.
fn outcome(result: &Result<String, String>) -> String {
    match result {
        Ok(text) | Err(text) => text.clone(),
    }
}

/// Install `tag` once per store. Tests that build several programs against the
/// same store reuse the install instead of fighting the duplicate-version rule.
fn ensure_installed(store: &Path, tag: &str, functions: &[(&str, &str)]) {
    let marker = store.join("plugins").join(tag);
    if marker.is_dir() {
        return;
    }
    let source = scratch(&format!("installed-{tag}"));
    plugin_source(&source, tag, "1.0.0", functions, &[]);
    install(store, &source);
}

fn pin(store: &Path, project_dir: &Path, tag: &str, version: &str) -> String {
    ok(
        store,
        project_dir,
        &["manage", "plugins", "pin", tag, version],
    )
}

fn build(store: &Path, project_dir: &Path) -> Output {
    let mut cmd = Command::new(rho_binary());
    cmd.arg("build")
        .current_dir(project_dir)
        .env("PRESS_RHO_HOME", store);
    apply_path(&mut cmd);
    cmd.output().expect("run rho build")
}

fn run_build(store: &Path, project_dir: &Path) -> String {
    let out = build(store, project_dir);
    assert!(
        out.status.success(),
        "rho build failed:\n{}",
        combined(&out)
    );
    combined(&out)
}

/// Run the compiled program with the same store the build used.
fn run_program(store: &Path, project_dir: &Path, env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(project_dir.join("press"));
    cmd.current_dir(project_dir).env("PRESS_RHO_HOME", store);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().expect("run press program")
}

// ---------------------------------------------------------------------------
// Store: install, list, inspect, remove
// ---------------------------------------------------------------------------

#[test]
fn install_reports_without_running_anything_until_yes() {
    let store = scratch("trust-report");
    let source = scratch("trust-report-src");
    plugin_source(&source, "calc", "1.0.0", &[("plus", "default")], &[]);

    let report = rho(
        &store,
        &source,
        &[
            "manage",
            "plugins",
            "install",
            &source.display().to_string(),
        ],
    );
    let text = combined(&report);
    assert!(report.status.success(), "dry run should succeed:\n{text}");
    assert!(text.contains("calc"), "missing tag:\n{text}");
    assert!(text.contains("1.0.0"), "missing version:\n{text}");
    assert!(
        text.contains(&source.join("bin").join("calc-plugin").display().to_string()),
        "missing executable path:\n{text}"
    );
    assert!(
        text.contains("sha256") && text.matches(char::is_alphanumeric).count() > 0,
        "missing digest:\n{text}"
    );
    assert!(
        text.contains("rho manage plugins"),
        "no pointer to the manager:\n{text}"
    );
    assert!(
        !store.join("plugins").join("calc").exists(),
        "a dry run must not install"
    );

    // The CLI cannot install, even when asked to.
    let refused = rho(
        &store,
        &source,
        &[
            "manage",
            "plugins",
            "install",
            &source.display().to_string(),
            "--yes",
        ],
    );
    assert!(!refused.status.success(), "the CLI must refuse --yes");
    assert!(
        combined(&refused).contains("cannot be installed from the command line"),
        "{}",
        combined(&refused)
    );
    assert!(
        !store.join("plugins").join("calc").exists(),
        "a refused install must not install"
    );
}

#[test]
fn install_then_list_inspect_and_remove_round_trip() {
    let store = scratch("lifecycle");
    let source = scratch("lifecycle-src");
    plugin_source(
        &source,
        "calc",
        "1.0.0",
        &[("plus", "default"), ("ask_host", "none")],
        &[],
    );

    let installed = install(&store, &source);
    assert!(
        installed.contains("installed plugin calc 1.0.0"),
        "{installed}"
    );
    assert!(store
        .join("plugins")
        .join("calc")
        .join("1.0.0")
        .join("plugin.json")
        .is_file());
    assert!(store
        .join("plugins")
        .join("calc")
        .join("1.0.0")
        .join("bin")
        .join("calc-plugin")
        .is_file());

    let listed = ok(&store, &source, &["manage", "plugins", "list"]);
    assert!(listed.contains("calc"), "{listed}");
    assert!(listed.contains("1.0.0"), "{listed}");
    assert!(listed.contains("plus[default]"), "{listed}");
    assert!(listed.contains("ask_host[none]"), "{listed}");

    let inspected = ok(&store, &source, &["manage", "plugins", "inspect", "calc"]);
    assert!(inspected.contains("tag        : calc"), "{inspected}");
    assert!(inspected.contains("protocol   : 1"), "{inspected}");
    assert!(inspected.contains("sha256     :"), "{inspected}");
    assert!(inspected.contains("project pin: none"), "{inspected}");

    // Installing the same version again must be an explicit replacement.
    let again = lib_install(&store, &source, false);
    let text = again.as_ref().err().cloned().unwrap_or_default();
    assert!(again.is_err(), "duplicate install must be refused");
    assert!(
        text.contains("rho manage plugins"),
        "duplicate install must say how to replace it:\n{text}"
    );
    let forced = lib_install(&store, &source, true).expect("replacement install");
    assert_eq!(forced.version(), "1.0.0");

    let removed = ok(&store, &source, &["manage", "plugins", "remove", "calc"]);
    assert!(removed.contains("removed"), "{removed}");
    assert!(
        !store.join("plugins").join("calc").exists(),
        "removing a plugin must clear its tag directory"
    );
    let empty = ok(&store, &source, &["manage", "plugins", "list"]);
    assert!(empty.contains("(none installed)"), "{empty}");
}

#[test]
fn several_versions_coexist_and_the_project_chooses_one() {
    let store = scratch("versions");
    for version in ["1.0.0", "2.0.0"] {
        let source = scratch(&format!("versions-{version}-src"));
        plugin_source(&source, "calc", version, &[("plus", "default")], &[]);
        install(&store, &source);
    }
    let listed = ok(&store, &store, &["manage", "plugins", "list"]);
    assert!(
        listed.contains("1.0.0") && listed.contains("2.0.0"),
        "{listed}"
    );

    // Without a pin, an ambiguous tag is an error that names what to do.
    let project = project("versions", "plus(1, 2)@calc\n");
    let ambiguous = rho(&store, &project, &["manage", "plugins", "pin", "calc"]);
    assert!(!ambiguous.status.success());
    assert!(
        combined(&ambiguous).contains("several installed versions"),
        "{}",
        combined(&ambiguous)
    );
    pin(&store, &project, "calc", "2.0.0");
    let text = fs::read_to_string(project.join("press-plugins.json")).unwrap();
    assert!(text.contains("\"2.0.0\""), "{text}");
}

#[test]
fn a_plugin_is_not_a_language_environment() {
    let store = scratch("env-isolation");
    let source = scratch("env-isolation-src");
    plugin_source(&source, "calc", "1.0.0", &[("plus", "default")], &[]);
    install(&store, &source);

    let listed = ok(&store, &store, &["manage", "env", "list"]);
    assert!(
        !listed.contains("\n  calc"),
        "a plugin tag must not appear as a language environment:\n{listed}"
    );
    assert!(listed.contains("(none installed)"), "{listed}");

    // Clearing environments must leave plugins alone.
    ok(&store, &store, &["manage", "env", "clear", "--all"]);
    assert!(store
        .join("plugins")
        .join("calc")
        .join("1.0.0")
        .join("plugin.json")
        .is_file());
}

// ---------------------------------------------------------------------------
// Manifest validation and tag collisions
// ---------------------------------------------------------------------------

/// Install and return the refusal or success text, for tests that expect failure.
fn install_raw(store: &Path, source: &Path) -> Result<String, String> {
    lib_install(store, source, false)
        .map(|p| format!("installed plugin {} {}", p.tag(), p.version()))
}

#[test]
fn malformed_manifests_are_rejected_before_anything_runs() {
    let store = scratch("bad-manifest");
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "unknown-field",
            manifest_json("calc", "1", "bin/calc-plugin", &[("plus", "default")], None)
                .replace('}', ", \"sells_your_data\": true}"),
            "unknown field",
        ),
        (
            "bad-protocol",
            manifest_json("calc", "1", "bin/calc-plugin", &[("plus", "default")], None)
                .replace("\"protocol\": 1", "\"protocol\": 2"),
            "protocol 2 is not supported",
        ),
        (
            "bad-manifest-version",
            manifest_json("calc", "1", "bin/calc-plugin", &[("plus", "default")], None)
                .replace("\"manifest_version\": 1", "\"manifest_version\": 3"),
            "manifest_version 3",
        ),
        (
            "no-functions",
            manifest_json("calc", "1", "bin/calc-plugin", &[], None),
            "declares no functions",
        ),
        (
            "bad-timeout",
            manifest_json("calc", "1", "bin/calc-plugin", &[("plus", "forever")], None),
            "expected \"default\" or \"none\"",
        ),
        (
            "duplicate-function",
            manifest_json(
                "calc",
                "1",
                "bin/calc-plugin",
                &[("plus", "default"), ("plus", "default")],
                None,
            ),
            "declared twice",
        ),
        (
            "bad-function-name",
            manifest_json(
                "calc",
                "1",
                "bin/calc-plugin",
                &[("plus two", "default")],
                None,
            ),
            "may only contain letters, digits and underscores",
        ),
        (
            "escaping-executable",
            manifest_json("calc", "1", "bin/calc-plugin", &[("plus", "default")], None)
                .replace("bin/calc-plugin", "../evil"),
            "bin/<name>",
        ),
        (
            "absolute-executable",
            manifest_json("calc", "1", "bin/calc-plugin", &[("plus", "default")], None)
                .replace("bin/calc-plugin", "/usr/bin/false"),
            "relative",
        ),
        (
            "dot-version",
            manifest_json(
                "calc",
                "../escape",
                "bin/calc-plugin",
                &[("plus", "default")],
                None,
            ),
            "must not start with a dot",
        ),
        (
            "path-in-version",
            manifest_json(
                "calc",
                "1.0/2",
                "bin/calc-plugin",
                &[("plus", "default")],
                None,
            ),
            "may only contain letters, digits, dots",
        ),
        ("truncated", "{\"tag\": \"calc\"".to_string(), "malformed"),
    ];
    for (name, text, expect) in cases {
        let source = scratch(&format!("bad-manifest-{name}"));
        fs::create_dir_all(source.join("bin")).unwrap();
        write_executable(
            &source.join("bin").join("calc-plugin"),
            "#!/bin/sh\nexit 0\n",
        );
        fs::write(source.join("plugin.json"), text).unwrap();
        let out = install_raw(&store, &source);
        assert!(out.is_err(), "{name} should not install");
        assert!(
            outcome(&out).contains(expect),
            "{name}: expected {expect:?} in {}",
            outcome(&out)
        );
        assert!(
            !store.join("plugins").join("calc").exists(),
            "{name} must not leave a partial install"
        );
    }
}

#[test]
fn conflicting_tags_are_rejected() {
    let store = scratch("conflicts");
    // An ecosystem name and one of its aliases.
    for tag in ["python", "py", "javascript", "js", "c"] {
        let source = scratch(&format!("conflicts-{tag}"));
        plugin_source(&source, tag, "1.0.0", &[("plus", "default")], &[]);
        let out = install_raw(&store, &source);
        assert!(out.is_err(), "{tag} must not be a plugin tag");
        assert!(
            outcome(&out).contains("collides with"),
            "{tag}: {}",
            outcome(&out)
        );
    }
    // Language keywords, builtins and store directory names.
    for tag in [
        "use", "steal", "arr", "len", "get", "set", "true", "false", "null", "plugins", "shims",
        "rho", "press",
    ] {
        let source = scratch(&format!("conflicts-reserved-{tag}"));
        plugin_source(&source, tag, "1.0.0", &[("plus", "default")], &[]);
        let out = install_raw(&store, &source);
        assert!(out.is_err(), "{tag} is reserved");
        assert!(
            outcome(&out).contains("reserved"),
            "{tag}: {}",
            outcome(&out)
        );
    }
    // Case-insensitive collision against a plugin already installed.
    let first = scratch("conflicts-calc");
    plugin_source(&first, "calc", "1.0.0", &[("plus", "default")], &[]);
    install(&store, &first);
    let other = scratch("conflicts-calc-upper");
    plugin_source(&other, "CALC", "1.0.0", &[("plus", "default")], &[]);
    let out = install_raw(&store, &other);
    assert!(out.is_err());
    assert!(
        outcome(&out).contains("capitalization"),
        "capitalization collision: {}",
        outcome(&out)
    );
}

#[test]
fn the_install_handshake_rejects_binaries_that_disagree_with_the_manifest() {
    let store = scratch("handshake");
    let cases: Vec<(&str, Vec<(&str, &str)>, &str)> = vec![
        // The executable reports a different tag than plugin.json.
        (
            "wrong-tag",
            vec![("PP_TAG", "other")],
            "reported tag `other`",
        ),
        // The executable reports a different version.
        (
            "wrong-version",
            vec![("PP_VERSION", "9.9.9")],
            "reported version 9.9.9",
        ),
        // The executable claims another protocol version.
        (
            "wrong-protocol",
            vec![("PP_BAD_PROTOCOL", "1")],
            "speaks protocol",
        ),
    ];
    for (name, env, expect) in cases {
        let source = scratch(&format!("handshake-{name}"));
        plugin_source(
            &source,
            "calc",
            "1.0.0",
            &[("plus", "default")],
            &env.iter().map(|(k, v)| (*k, *v)).collect::<Vec<_>>(),
        );
        let out = install_raw(&store, &source);
        assert!(out.is_err(), "{name} must not install");
        assert!(
            outcome(&out).contains(expect),
            "{name}: expected {expect:?} in {}",
            outcome(&out)
        );
        assert!(
            !store.join("plugins").join("calc").exists(),
            "{name} must not publish a plugin that failed validation"
        );
    }
}

/// The install handshake validates identity (tag, version, protocol). A binary
/// that greets correctly and then refuses to serve calls is not something the
/// manifest can lie about, so it installs and the failure surfaces at the call
/// site instead - as an error, never a hang.
#[test]
fn a_plugin_that_quits_after_greeting_reports_at_call_time() {
    if skip_if_no_toolchain("post-hello failure") {
        return;
    }
    let store = scratch("quits-after-hello");
    let source = scratch("quits-after-hello-src");
    plugin_source(
        &source,
        "calc",
        "1.0.0",
        &[("plus", "default")],
        &[("PP_EXIT_AFTER_HELLO", "1")],
    );
    install(&store, &source);
    let dir = project("quits-after-hello", "plus(1, 2)@calc\n");
    pin(&store, &dir, "calc", "1.0.0");
    run_build(&store, &dir);
    let run = run_program(&store, &dir, &[]);
    let text = stdout(&run);
    assert!(
        text.starts_with("Error(\"plugin calc:"),
        "expected a plugin error, got {text:?} (stderr {})",
        stderr(&run)
    );
    assert!(
        run.status.success(),
        "a plugin that quits must not take the program down with it"
    );
}

#[test]
fn install_can_build_the_payload_from_the_manifest() {
    if skip_if_no_toolchain("manifest build step") {
        return;
    }
    let store = scratch("build-step");
    let source = scratch("build-step-src");
    fs::create_dir_all(source.join("bin")).unwrap();
    // The build step creates the executable; without it, install fails.
    // The build step creates the payload on a single line: JSON strings may not
    // contain raw newlines, so nothing here may break the line.
    let script = format!(
        "printf '#!/bin/sh\\nexport PP_TAG=buildy\\nexport PP_VERSION=1.0.0\\nexec python3 \"%s\" \"$@\"\\n' '{FIXTURE}' > bin/buildy-plugin && chmod +x bin/buildy-plugin"
    );
    fs::write(
        source.join("plugin.json"),
        manifest_json(
            "buildy",
            "1.0.0",
            "bin/buildy-plugin",
            &[("plus", "default")],
            Some(script.trim()),
        ),
    )
    .unwrap();
    // No payload yet: the review report says it still has to build.
    let report = rho(
        &store,
        &source,
        &[
            "manage",
            "plugins",
            "install",
            &source.display().to_string(),
        ],
    );
    assert!(
        report.status.success(),
        "dry run of a build-step install failed:\n{}",
        combined(&report)
    );
    assert!(
        combined(&report).contains("build step"),
        "{}",
        combined(&report)
    );
    let installed = install(&store, &source);
    assert!(
        installed.contains("installed plugin buildy 1.0.0"),
        "{installed}"
    );
}

// ---------------------------------------------------------------------------
// Dispatch: a built program calling a plugin
// ---------------------------------------------------------------------------

fn calc_project(name: &str, store: &Path, source: &str) -> PathBuf {
    let project = project(name, source);
    ensure_installed(store, "calc", ALL_FUNCTIONS);
    pin(store, &project, "calc", "1.0.0");
    project
}

#[test]
fn a_pinned_plugin_answers_calls_over_the_protocol() {
    if skip_if_no_toolchain("protocol dispatch") {
        return;
    }
    let store = scratch("dispatch");
    let dir = calc_project("dispatch", &store, "plus(20, 22)@calc\n");
    let log = run_build(&store, &dir);
    assert!(log.contains("using plugin calc 1.0.0"), "{log}");
    let run = run_program(&store, &dir, &[]);
    assert_eq!(
        stdout(&run).trim(),
        "Number(42)",
        "stderr: {}",
        stderr(&run)
    );
    // The generated config is visible next to the other build products.
    let generated = fs::read_to_string(dir.join("press_plugins_gen.c")).unwrap();
    assert!(generated.contains("\"calc\""), "{generated}");
    assert!(
        generated.contains(&dir.display().to_string())
            || generated.contains("plugins/calc/1.0.0/bin/calc-plugin"),
        "the pinned executable path must be baked in:\n{generated}"
    );
}

#[test]
fn every_value_kind_crosses_the_protocol() {
    if skip_if_no_toolchain("value kinds") {
        return;
    }
    let store = scratch("values");
    for (source, expected) in [
        ("echo(\"hi\")@calc\n", "String(\"echo:hi\")"),
        ("plus(2, 3)@calc\n", "Number(5)"),
        ("notnull(null)@calc\n", "Boolean(false)"),
        ("notnull(1)@calc\n", "Boolean(true)"),
        ("fail()@calc\n", "Error(\"fixture deliberately failed\")"),
    ] {
        let dir = calc_project(&format!("values-{}", hex(source)), &store, source);
        run_build(&store, &dir);
        let run = run_program(&store, &dir, &[]);
        assert_eq!(stdout(&run).trim(), expected, "source: {source}");
    }
}

#[test]
fn a_callback_uses_a_press_function_of_the_program() {
    if skip_if_no_toolchain("host callbacks") {
        return;
    }
    let store = scratch("callback");
    // The plugin calls back into `view`, which itself calls the plugin again:
    // a nested CALL must be answered while the callback is still pending.
    let dir = calc_project(
        "callback",
        &store,
        "def view() ( echo(\"from the view\")@calc )\nask_host(\"view\")@calc\n",
    );
    run_build(&store, &dir);
    let run = run_program(&store, &dir, &[]);
    assert_eq!(
        stdout(&run).trim(),
        "String(\"host said echo:from the view\")",
        "stderr: {}",
        stderr(&run)
    );
}

#[test]
fn several_callbacks_run_in_one_call() {
    if skip_if_no_toolchain("callback loops") {
        return;
    }
    let store = scratch("loop");
    let dir = calc_project(
        "loop",
        &store,
        "def view() ( plus(1, 1)@calc )\nframes(5)@calc\n",
    );
    run_build(&store, &dir);
    let run = run_program(&store, &dir, &[]);
    assert_eq!(stdout(&run).trim(), "Number(5)", "stderr: {}", stderr(&run));
}

#[test]
fn plugin_failures_become_press_errors_and_the_next_call_restarts() {
    if skip_if_no_toolchain("failure handling") {
        return;
    }
    let store = scratch("failures");
    for (name, source) in [
        // The process exits in the middle of a call.
        ("crash", "dies()@calc\n"),
        // A frame the protocol cannot parse.
        ("garbage", "nonsense()@calc\n"),
        // A value kind that is not representable.
        ("bad-kind", "wrong_kind()@calc\n"),
        // The plugin closes without answering.
        ("hang-up", "silent()@calc\n"),
    ] {
        let dir = calc_project(&format!("failures-{name}"), &store, source);
        run_build(&store, &dir);
        let run = run_program(&store, &dir, &[]);
        let text = stdout(&run);
        assert!(
            text.starts_with("Error(\"plugin calc:"),
            "{name}: expected a plugin error, got {text:?} (stderr {})",
            stderr(&run)
        );
        assert!(
            run.status.success(),
            "{name}: a plugin failure must not kill the program"
        );
    }
}

#[test]
fn a_hung_plugin_hits_the_deadline_and_the_next_call_works() {
    if skip_if_no_toolchain("idle timeout") {
        return;
    }
    let store = scratch("timeout");
    // Press prints only the final value, so the hung call gets its own program.
    let hung = calc_project("timeout-hung", &store, "never()@calc\n");
    run_build(&store, &hung);
    let run = run_program(&store, &hung, &[("PRESS_PLUGIN_TIMEOUT_MS", "400")]);
    let text = stdout(&run);
    assert!(
        text.contains("plugin calc:") && text.contains("within 400 ms"),
        "expected a timeout error, got {text:?} (stderr {})",
        stderr(&run)
    );
    assert!(
        run.status.success(),
        "a hung plugin must not kill the program"
    );

    // A call that follows a dead plugin gets a freshly started process.
    let restarted = calc_project(
        "timeout-restart",
        &store,
        "def first() ( never()@calc )\nlet(a = first(); plus(40, 2)@calc)\n",
    );
    run_build(&store, &restarted);
    let run = run_program(&store, &restarted, &[("PRESS_PLUGIN_TIMEOUT_MS", "400")]);
    assert_eq!(
        stdout(&run).trim(),
        "Number(42)",
        "the restarted plugin must answer the next call (stderr {})",
        stderr(&run)
    );
}

#[test]
fn values_that_cannot_cross_are_reported_before_calling_the_plugin() {
    if skip_if_no_toolchain("unsupported arguments") {
        return;
    }
    let store = scratch("unsupported");
    let dir = calc_project(
        "unsupported",
        &store,
        "def probe() ( echo(arr(2))@calc )\nprobe()\n",
    );
    run_build(&store, &dir);
    let run = run_program(&store, &dir, &[]);
    assert!(
        stdout(&run).contains("only numbers, strings, booleans and null"),
        "{} (stderr {})",
        stdout(&run),
        stderr(&run)
    );
}

// ---------------------------------------------------------------------------
// Missing and undeclared plugins
// ---------------------------------------------------------------------------

#[test]
fn an_undeclared_export_is_a_build_error() {
    if skip_if_no_toolchain("export validation") {
        return;
    }
    let store = scratch("undeclared");
    let dir = project("undeclared", "nope()@calc\n");
    let plugin = scratch("undeclared-plugin");
    plugin_source(&plugin, "calc", "1.0.0", &[("plus", "default")], &[]);
    install(&store, &plugin);
    pin(&store, &dir, "calc", "1.0.0");

    let out = build(&store, &dir);
    assert!(!out.status.success());
    let text = combined(&out);
    assert!(
        text.contains("does not export `nope`"),
        "expected export validation, got {text}"
    );
    assert!(
        text.contains("plus"),
        "the error should name what is declared: {text}"
    );
}

#[test]
fn an_installed_plugin_used_without_a_pin_is_a_build_error() {
    if skip_if_no_toolchain("pin requirement") {
        return;
    }
    let store = scratch("unpinned");
    let plugin = scratch("unpinned-plugin");
    plugin_source(&plugin, "calc", "1.0.0", &[("plus", "default")], &[]);
    install(&store, &plugin);
    let dir = project("unpinned", "plus(1, 2)@calc\n");

    let out = build(&store, &dir);
    assert!(
        !out.status.success(),
        "unpinned plugin use must fail the build"
    );
    let text = combined(&out);
    assert!(text.contains("not pinned"), "{text}");
    assert!(text.contains("rho manage plugins pin calc"), "{text}");
}

#[test]
fn a_pin_that_does_not_match_the_store_is_a_build_error() {
    if skip_if_no_toolchain("pin validation") {
        return;
    }
    let store = scratch("bad-pin");
    let dir = project("bad-pin", "plus(1, 2)@calc\n");
    // A pin for a plugin that was never installed.
    fs::write(
        dir.join("press-plugins.json"),
        "{\"plugins\":{\"calc\":{\"version\":\"7.7.7\",\"sha256\":\"\"}}}",
    )
    .unwrap();
    let out = build(&store, &dir);
    assert!(!out.status.success());
    assert!(
        combined(&out).contains("not installed"),
        "{}",
        combined(&out)
    );

    // Now install it and corrupt the recorded digest.
    let plugin = scratch("bad-pin-plugin");
    plugin_source(&plugin, "calc", "1.0.0", &[("plus", "default")], &[]);
    install(&store, &plugin);
    fs::write(
        dir.join("press-plugins.json"),
        "{\"plugins\":{\"calc\":{\"version\":\"1.0.0\",\"sha256\":\"00\"}}}",
    )
    .unwrap();
    let out = build(&store, &dir);
    assert!(!out.status.success());
    let text = combined(&out);
    assert!(text.contains("does not match"), "{text}");
    assert!(text.contains("rho manage plugins pin calc 1.0.0"), "{text}");

    // A correct pin builds.
    pin(&store, &dir, "calc", "1.0.0");
    run_build(&store, &dir);
    assert_eq!(stdout(&run_program(&store, &dir, &[])).trim(), "Number(3)");
}

#[test]
fn a_program_with_no_plugin_calls_is_unaffected() {
    if skip_if_no_toolchain("non-plugin projects") {
        return;
    }
    let store = scratch("no-plugins");
    let dir = project("no-plugins", "def double(n) ( n + n )\ndouble(21)\n");
    run_build(&store, &dir);
    assert_eq!(stdout(&run_program(&store, &dir, &[])).trim(), "Number(42)");
    assert!(
        !dir.join("press_plugins_gen.c").exists(),
        "no plugin config should be generated"
    );
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

#[test]
fn foreign_targets_come_from_the_parser_not_the_text() {
    let targets = press::rho_scan::collect_foreign_targets_from_text(
        "# nope()@calc\ndef f()( plus(1, 2)@calc )\nf()\n",
    )
    .unwrap();
    assert_eq!(
        targets,
        vec![press::rho_scan::ForeignTarget {
            tag: "calc".into(),
            function: "plus".into(),
        }]
    );
    // A tag inside a string literal is not a dependency either.
    assert!(
        press::rho_scan::collect_foreign_targets_from_text("\"plus(1,2)@calc\"\n")
            .unwrap()
            .is_empty()
    );
}

fn hex(text: &str) -> String {
    let mut out = String::new();
    for b in text.as_bytes().iter().take(12) {
        out.push_str(&format!("{b:02x}"));
    }
    out
}
