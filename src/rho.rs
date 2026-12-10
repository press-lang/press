use press::ecosystem::{LanguageDef, RhoEntry, RhoList};
use press::environment::EnvironmentStore;
use press::rho_scan::{collect_foreign_targets_from_files, collect_steals_from_text};
use rayon::prelude::*;
mod rho_plugin;
mod rho_ui;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static BUILD_COUNTER: AtomicU64 = AtomicU64::new(0);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 {
        dispatch(&args[1..]);
        return;
    }
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        match rho_ui::run_menu() {
            Ok(Some(argv)) => dispatch(&argv),
            Ok(None) => {}
            Err(e) => {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        print_usage();
    }
}

fn dispatch(args: &[String]) {
    match args[0].as_str() {
        "help" | "--help" | "-h" => cmd_help(),
        "build" => cmd_build(),
        "manage" => cmd_manage(&args[1..]),
        other => {
            eprintln!("Unknown command: {other}");
            print_usage();
            std::process::exit(1);
        }
    }
}

fn print_usage() {
    println!("rho - build and manage press projects");
    println!();
    println!("Usage:");
    println!(
        "  rho build           Build the project in the current directory (pressSRC/main.pressl,"
    );
    println!(
        "                      or main.pressl). Scans .pressl files for steal()/use(), writes"
    );
    println!("                      rho.list and pressINDEX/, installs or reuses the language");
    println!(
        "                      libraries in the global store ($HOME/.rho, or $PRESS_RHO_HOME),"
    );
    println!(
        "                      compiles the needed shims/plugins, and links ./press via LLVM."
    );
    println!("  rho help            Show this guide");
    println!("  rho manage          Manage plugins and language environments");
    println!("  rho                 (in a terminal) Choose build, manage, or help from a menu");
    println!();
    println!("Manage:");
    println!(
        "  rho manage                          Open the manager (in a terminal), or list both"
    );
    println!("  rho manage plugins [...]            Plugins: install <dir>, list, inspect <tag> [version],");
    println!("                                      remove <tag> [version], pin <tag> [version], unpin <tag>");
    println!("  rho manage env                        Same, for language environments: with no subcommand");
    println!(
        "                                      it opens the environment manager in a terminal"
    );
    println!("  rho manage env list                   List installed language environments");
    println!("  rho manage env clear <lang>|--all    Remove one (or every) language environment");
    println!("  rho manage env path <lang>            Print a language's environment directory");
    println!();
    println!("Examples:");
    println!("  rho build");
    println!("  rho manage plugins list");
    println!("  rho manage env clear python");
}

/// `rho manage`: the single entry point for plugins and language
/// environments. With no subcommand it opens the interactive manager in a
/// terminal, or lists both plugins and environments otherwise.
fn cmd_manage(args: &[String]) {
    let result: Result<(), String> = match args.first().map(String::as_str) {
        None => {
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                rho_ui::run_manage().map_err(|e| format!("terminal error: {e}"))
            } else {
                list_environments().and_then(|()| rho_plugin::list_installed())
            }
        }
        Some("help" | "--help" | "-h") => {
            print_usage();
            Ok(())
        }
        Some("plugin" | "plugins") => {
            rho_plugin::dispatch(&args[1..], &project_root());
            Ok(())
        }
        Some("env" | "environment" | "environments" | "language" | "languages") => {
            cmd_env_inner(&args[1..])
        }
        Some("sandbox") => {
            cmd_sandbox(&args[1..]);
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown manage command '{other}'; expected plugins or env (run `rho help`)"
        )),
    };
    if let Err(e) = result {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

fn cmd_help() {
    print_usage();
}

fn project_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Scan every `.pressl` file anywhere under the project root for
/// `steal{ lib @ lang ["custom"] }` forms and return a consolidated list.
fn scan_pressl_files(root: &Path) -> Result<Vec<RhoEntry>, String> {
    let press_files = find_pressl_files(root)?;
    let mut entries = Vec::new();
    for path in &press_files {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        let file_entries = collect_steals_from_text(&text)?;
        entries.extend(file_entries);
    }
    Ok(entries)
}

fn find_pressl_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    walk_dir(root, &mut out)?;
    Ok(out)
}

fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let read =
        fs::read_dir(dir).map_err(|e| format!("cannot read dir {}: {}", dir.display(), e))?;
    for entry in read {
        let entry = entry.map_err(|e| format!("dir entry error: {}", e))?;
        let path = entry.path();
        if path.is_dir() {
            walk_dir(&path, out)?;
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(".pressl") {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// Write `pressINDEX/<lang>/<lib>.json` member lists for every steal/use in
/// the project. The file records the binding with an empty member list so
/// the resolver treats that library's members as unknown rather than empty.
/// Hand-curated lists are never overwritten. Called by `rho build`, so
/// there is no separate `rho index` command.
fn write_press_index(root: &Path, entries: &[RhoEntry]) -> Result<(), String> {
    let dir = root.join("pressINDEX");
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create pressINDEX/: {e}"))?;
    let mut seen = std::collections::BTreeSet::new();
    for e in entries {
        if !seen.insert((e.language.clone(), e.library.clone())) {
            continue;
        }
        let lang_dir = dir.join(&e.language);
        fs::create_dir_all(&lang_dir)
            .map_err(|e| format!("failed to create {}: {e}", lang_dir.display()))?;
        let path = lang_dir.join(format!("{}.json", e.library));
        // Never overwrite hand-curated member lists.
        if path.exists() {
            continue;
        }
        let doc = serde_json::json!({
            "library": e.library,
            "language": e.language,
            "members": [],
        });
        let text = serde_json::to_string_pretty(&doc)
            .map_err(|e| format!("failed to serialize index: {e}"))?;
        fs::write(&path, text).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }
    Ok(())
}

fn write_rho_list(root: &Path, entries: &[RhoEntry]) -> Result<RhoList, String> {
    let mut list = RhoList::new();
    for e in entries {
        list.add(e.language.clone(), e.library.clone(), e.command.clone());
    }
    let path = root.join("rho.list");
    let text = serde_json::to_string_pretty(&list)
        .map_err(|e| format!("failed to serialize rho.list: {}", e))?;
    fs::write(&path, text).map_err(|e| format!("failed to write rho.list: {}", e))?;
    Ok(list)
}

/// Package managers probed on the host, in order, with the binary that proves
/// each one is installed.
const PACKAGE_MANAGERS: [(&str, &str); 4] = [
    ("apt", "apt-get"),
    ("dnf", "dnf"),
    ("zypper", "zypper"),
    ("pacman", "pacman"),
];

/// Make sure every language recorded for this project has its host toolchain
/// before any build output starts. A missing toolchain is installed through the
/// host package manager after the user confirms; sudo verifies the password up
/// front so the install itself does not stall on a prompt.
fn ensure_toolchains(root: &Path) -> Result<(), String> {
    let mut languages: Vec<String> = scan_pressl_files(root)?
        .into_iter()
        .map(|e| e.language)
        .collect();
    languages.sort();
    languages.dedup();
    for lang in languages {
        let Ok(def) = press::ecosystem::resolve_language(&lang) else {
            continue;
        };
        let Some(check) = def.tool_check.clone() else {
            continue;
        };
        if !tool_present(&check) {
            install_toolchain(&def, &check)?;
        }
    }
    Ok(())
}

fn install_toolchain(def: &LanguageDef, check: &str) -> Result<(), String> {
    let name = &def.name;
    let Some(manager) = PACKAGE_MANAGERS
        .iter()
        .find(|(_, bin)| command_exists(bin))
        .map(|(manager, _)| *manager)
    else {
        return Err(format!(
            "{} toolchain is missing and no supported package manager was found; \
             install it and run `{}` to verify",
            name, check
        ));
    };
    let Some(packages) = def.toolchain_packages.get(manager) else {
        return Err(format!(
            "{} toolchain is missing and has no {} package; install it and run `{}` to verify",
            name, manager, check
        ));
    };

    let install = match manager {
        "apt" => format!("apt-get update && apt-get install -y {}", packages),
        "dnf" => format!("dnf install -y {}", packages),
        "zypper" => format!("zypper --non-interactive install {}", packages),
        _ => format!("pacman -S --noconfirm --needed {}", packages),
    };
    let command = if is_root() {
        install
    } else {
        format!("sudo -v && sudo sh -c '{}'", install)
    };

    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "{} toolchain is missing; install it with `{}`",
            name, command
        ));
    }
    println!("{} toolchain is missing (`{}` failed).", name, check);
    println!("rho can install it with:\n  {}", command);
    print!("Install now? [Y/n] ");
    std::io::stdout()
        .flush()
        .map_err(|e| format!("failed to write prompt: {}", e))?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| format!("failed to read answer: {}", e))?;
    let answer = answer.trim().to_ascii_lowercase();
    if !(answer.is_empty() || answer == "y" || answer == "yes") {
        return Err(format!(
            "{} toolchain is required; installation declined",
            name
        ));
    }

    let status = Command::new("sh")
        .arg("-c")
        .arg(&command)
        .status()
        .map_err(|e| format!("failed to run `{}`: {}", command, e))?;
    if !status.success() {
        return Err(format!(
            "installing the {} toolchain failed: `{}`",
            name, command
        ));
    }
    if !tool_present(check) {
        return Err(format!(
            "{} toolchain is still missing after installing; run `{}` to verify",
            name, check
        ));
    }
    println!("{} toolchain installed.", name);
    Ok(())
}

fn tool_present(check: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(check)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn command_exists(bin: &str) -> bool {
    tool_present(&format!("command -v {}", bin))
}

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .map(|o| o.stdout == b"0\n")
        .unwrap_or(false)
}

/// True when `--json` was passed or `RHO_JSON` is set to a true value.
fn wants_json(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--json")
        || std::env::var("RHO_JSON").is_ok_and(|value| {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        })
}

fn build_error_json(project: Option<&Path>, stage: Option<&str>, message: &str) -> String {
    serde_json::json!({
        "ok": false,
        "command": "build",
        "project": project.map(|path| path.display().to_string()),
        "stage": stage,
        "error": message,
    })
    .to_string()
}

/// Report a build failure as one JSON object on stderr, so a caller never
/// waits for a prompt, a key press or a screen to be dismissed.
fn fail_build(project: Option<&Path>, stage: Option<&str>, message: &str) -> ! {
    eprintln!("{}", build_error_json(project, stage, message));
    std::process::exit(1);
}

/// Resolve the optional build argument to a project root and, when the user
/// named a main.pressl file, the exact entry point to compile.
fn resolve_project(arg: Option<&str>) -> Result<(PathBuf, Option<PathBuf>), String> {
    let Some(arg) = arg else {
        return Ok((project_root(), None));
    };
    let path = PathBuf::from(arg);
    let metadata = fs::metadata(&path)
        .map_err(|e| format!("cannot read '{}': {}", path.display(), e))?;
    if metadata.is_dir() {
        let mut root = fs::canonicalize(&path).unwrap_or(path);
        // Accept the source directory itself as a project path.
        if root.file_name().and_then(|name| name.to_str()) == Some("pressSRC") {
            if let Some(parent) = root.parent() {
                root = parent.to_path_buf();
            }
        }
        return Ok((root, None));
    }
    if !metadata.is_file() {
        return Err(format!("'{}' is not a file or directory", path.display()));
    }
    if path.extension().and_then(|ext| ext.to_str()) != Some("pressl") {
        return Err(format!("'{}' is not a .pressl file", path.display()));
    }
    let entry = fs::canonicalize(&path).unwrap_or(path);
    let mut root = entry
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    // `pressSRC/main.pressl` belongs to the directory above `pressSRC`.
    if root.file_name().and_then(|name| name.to_str()) == Some("pressSRC") {
        if let Some(parent) = root.parent() {
            root = parent.to_path_buf();
        }
    }
    Ok((root, Some(entry)))
}

fn cmd_build(args: &[String]) {
    let json = wants_json(args) || !std::io::stdout().is_terminal();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("Usage: rho build [<path to main.pressl or project directory>] [--json]");
        return;
    }
    let mut path_arg: Option<&str> = None;
    for arg in args {
        if arg == "--json" {
            continue;
        }
        if arg.starts_with('-') {
            fail_build(None, None, &format!("unknown build option '{}'", arg));
        }
        if path_arg.is_some() {
            fail_build(None, None, "rho build takes at most one path");
        }
        path_arg = Some(arg);
    }
    let (root, entry) = match resolve_project(path_arg) {
        Ok(resolved) => resolved,
        Err(e) => fail_build(None, None, &e),
    };
    if let Err(e) = ensure_toolchains(&root) {
        fail_build(Some(&root), None, &e);
    }
    let (progress, updates) = rho_ui::Progress::new();
    let monitor = progress.clone();
    let build_root = root.clone();
    std::thread::spawn(move || {
        let result = run_build(&progress, &build_root, entry.as_deref());
        progress.finish(result);
    });
    let outcome = if json {
        Some(rho_ui::collect_build(updates))
    } else {
        rho_ui::watch_build(updates, std::io::stdout().is_terminal(), &root)
    };
    match outcome {
        Some(Ok(out)) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "command": "build",
                        "project": root.display().to_string(),
                        "output": out.display().to_string(),
                    })
                );
            } else {
                println!("Build successful: {}", out.display());
            }
        }
        Some(Err(e)) => {
            let stage = monitor.failed_stage();
            fail_build(Some(&root), stage.as_deref(), &e)
        }
        None => {
            eprintln!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "command": "build",
                    "project": root.display().to_string(),
                    "cancelled": true,
                    "error": "build cancelled",
                })
            );
            std::process::exit(130);
        }
    }
}

fn run_build(
    progress: &rho_ui::Progress,
    root: &Path,
    entry: Option<&Path>,
) -> Result<PathBuf, String> {
    let store = EnvironmentStore::from_env();
    fs::create_dir_all(store.root())
        .map_err(|e| format!("failed to create {}: {}", store.root().display(), e))?;

    let list = progress.step("Scan .pressl files", || {
        let entries = scan_pressl_files(&root)?;
        write_press_index(&root, &entries)?;
        write_rho_list(&root, &entries)
    })?;

    if list.languages.is_empty() {
        progress.log("No dependencies recorded. Building press sources directly with LLVM.");
    } else {
        let environments = canonical_environments(&list);
        progress.log(format!(
            "Preparing {} language ecosystem(s) in {}...",
            environments.len(),
            store.root().display()
        ));
        environments.par_iter().try_for_each(|(lang, vec)| {
            progress.step(format!("Prepare {} environment", lang), || {
                install_language_sandbox(progress, &store, lang, vec)
            })
        })?;
    }

    let shims = collect_shims(progress, &list)?;
    let plugins = resolve_plugins(progress, root)?;
    build_with_llvm(progress, root, entry, &shims, &plugins)
}

/// Merge aliases into canonical environment names. For example, `python`,
/// `py` and `py3` all share the single global `python` environment.
fn canonical_environments(list: &RhoList) -> BTreeMap<String, Vec<RhoEntry>> {
    let mut environments: BTreeMap<String, Vec<RhoEntry>> = BTreeMap::new();
    for (language, entries) in &list.languages {
        let canonical = press::ecosystem::resolve_language(language)
            .map(|definition| definition.key)
            .unwrap_or_else(|_| language.clone());
        environments
            .entry(canonical)
            .or_default()
            .extend(entries.clone());
    }
    environments
}

/// Prepare a canonical language environment in the global store. A library is
/// installed only when its successful installation is not already recorded in
/// that environment.
fn install_language_sandbox(
    progress: &rho_ui::Progress,
    store: &EnvironmentStore,
    environment: &str,
    entries: &[RhoEntry],
) -> Result<(), String> {
    let def = match press::ecosystem::resolve_language(environment) {
        Ok(d) => d,
        Err(e) => {
            progress.log(format!(
                "Warning: skipping unknown language '{}': {}",
                environment, e
            ));
            return Ok(());
        }
    };
    let lang_sandbox = store.language_dir(environment);
    fs::create_dir_all(&lang_sandbox)
        .map_err(|e| format!("failed to create sandbox for {}: {}", environment, e))?;
    // Hold the lock across the check, install and record steps so two builds
    // never install the same package into one environment at once.
    let _install_lock = store.lock_installs(environment)?;

    // Toolchains were already detected and installed by `ensure_toolchains`
    // before the build UI started, so only the libraries are handled here.
    for e in entries {
        install_entry(progress, store, environment, &lang_sandbox, &def, e)?;
    }
    Ok(())
}

fn install_entry(
    progress: &rho_ui::Progress,
    store: &EnvironmentStore,
    environment: &str,
    sandbox: &Path,
    def: &LanguageDef,
    entry: &RhoEntry,
) -> Result<(), String> {
    let lib = &entry.library;
    let lang = &entry.language;
    let automatic_install = def.install_command(lib, sandbox);

    // The recorded command is the installation signature. If the registry's
    // install template changes, the old package is not reused blindly.
    let install_signature = entry
        .command
        .as_deref()
        .or_else(|| automatic_install.as_deref());
    if store.is_installed(environment, lib, install_signature) {
        progress.log(format!(
            "using installed {}@{} from global environment",
            lib, lang
        ));
        return Ok(());
    }

    // Custom command takes precedence over the language's auto install template.
    if let Some(cmd) = &entry.command {
        let command = cmd
            .replace("{lib}", lib)
            .replace("{sandbox}", &sandbox.display().to_string());
        let status = progress
            .run(
                Command::new("sh")
                    .arg("-c")
                    .arg(&command)
                    .current_dir(sandbox),
            )
            .map_err(|io_err| {
                format!(
                    "failed to run custom command for {}@{}: {}",
                    lib, lang, io_err
                )
            })?;
        if !status.success() {
            return Err(format!(
                "custom command failed for {}@{}: {}",
                lib, lang, cmd
            ));
        }
        store.mark_installed(environment, lib, Some(cmd))?;
        progress.log(format!(
            "installed {}@{} into global environment",
            lib, lang
        ));
        return Ok(());
    }

    if let Some(install_cmd) = automatic_install {
        let status = progress
            .run(
                Command::new("sh")
                    .arg("-c")
                    .arg(&install_cmd)
                    .current_dir(sandbox),
            )
            .map_err(|io_err| format!("failed to run install for {}@{}: {}", lib, lang, io_err))?;
        if !status.success() {
            return Err(format!(
                "install command failed for {}@{}: {}",
                lib, lang, install_cmd
            ));
        }
        store.mark_installed(environment, lib, Some(&install_cmd))?;
        progress.log(format!(
            "installed {}@{} into global environment",
            lib, lang
        ));
        return Ok(());
    }

    // No auto install path available. Record-only for manual ecosystems.
    progress.log(format!(
        "recorded {}@{} (no auto install path; install manually into {})",
        lib,
        lang,
        sandbox.display()
    ));
    Ok(())
}

/// Plugin tags this project uses, validated against the store and the project
/// lockfile. Returns the bindings that codegen and the plugin host config are
/// built from. `rho build` installs nothing: an installed plugin the sources use
/// without a pin is an error, and a pin that no longer matches the store is an
/// error, so a build cannot be moved onto a different binary by accident.
fn resolve_plugins(
    progress: &rho_ui::Progress,
    root: &Path,
) -> Result<Vec<press::plugins::PluginBinding>, String> {
    let store = EnvironmentStore::from_env();
    let lock = press::plugins::PluginLock::load(root)?;
    let tags = project_foreign_tags(root)?;
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let (installed, _broken) = press::plugins::list(&store);
    let installed_tags: std::collections::BTreeMap<String, String> = installed
        .iter()
        .map(|plugin| {
            (
                plugin.tag().to_ascii_lowercase(),
                plugin.version().to_string(),
            )
        })
        .collect();
    for tag in &tags {
        let lowered = tag.to_ascii_lowercase();
        if installed_tags.contains_key(&lowered) && lock.pinned(&lowered).is_none() {
            return Err(format!(
                "plugin `{tag}` (version {}) is installed but not pinned in {}; run `rho manage plugins \
                 pin {} {}`",
                installed_tags[&lowered],
                press::plugins::LOCK_FILE,
                tag,
                installed_tags[&lowered]
            ));
        }
    }
    let bindings = press::plugins::bindings_for(&store, &lock, &tags)?;
    for binding in &bindings {
        progress.log(format!(
            "using plugin {} {} ({} functions)",
            binding.tag,
            binding.version,
            binding.functions.len()
        ));
    }
    Ok(bindings)
}

/// Every `@tag` used by an explicit foreign call in this project. Parser-based,
/// so comments and string literals cannot create a dependency.
fn project_foreign_tags(root: &Path) -> Result<Vec<String>, String> {
    let mut texts = Vec::new();
    for path in find_pressl_files(root)? {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        texts.push(text);
    }
    let mut tags: Vec<String> = Vec::new();
    for target in collect_foreign_targets_from_files(texts)? {
        let lowered = target.tag.to_ascii_lowercase();
        if !tags.contains(&lowered) {
            tags.push(lowered);
        }
    }
    Ok(tags)
}

/// Shims needed by the languages present in `rho.list`, deduplicated by
/// exported getter symbol. Aliases (`js`, `node`) map to the same shim.
fn collect_shims(
    progress: &rho_ui::Progress,
    list: &RhoList,
) -> Result<Vec<(String, LanguageDef)>, String> {
    let mut seen = HashSet::new();
    let mut shims = Vec::new();
    for lang in list.languages.keys() {
        let def = press::ecosystem::resolve_language(lang)?;
        let Some(file) = def.shim.as_deref() else {
            continue;
        };
        let Some(getter) = press::abi::shim_symbol_for(file) else {
            continue;
        };
        if def.shim_src.is_none() {
            progress.log(format!(
                "Warning: language '{}' declares shim {} but no shim_src; its foreign calls will report an error",
                def.key, getter
            ));
            continue;
        }
        if seen.insert(getter.clone()) {
            shims.push((getter, def));
        }
    }
    Ok(shims)
}

/// Registry paths are relative to the press checkout, not to the project
/// being built. Walk up from the executable and the cwd to find them.
fn locate_shim_source(root: &Path, relative: &str) -> Option<PathBuf> {
    let rel = Path::new(relative);
    let mut bases = vec![root.to_path_buf()];
    if let Ok(cwd) = std::env::current_dir() {
        bases.extend(cwd.ancestors().take(5).map(Path::to_path_buf));
    }
    if let Ok(exe) = std::env::current_exe() {
        bases.extend(exe.ancestors().take(5).map(Path::to_path_buf));
    }
    bases
        .into_iter()
        .map(|base| base.join(rel))
        .find(|path| path.is_file())
}

/// A JDK that can embed a JVM: JNI headers plus the `libjvm` server library.
fn valid_java_home(path: &Path) -> bool {
    path.join("include/jni.h").is_file() && path.join("lib/server/libjvm.so").is_file()
}

/// Find a usable JDK when `JAVA_HOME` is not exported. Distro JDKs live under
/// `/usr/lib/jvm`; IDE-bundled runtimes (used in CI here) live under `/opt`.
fn detect_java_home() -> Option<PathBuf> {
    if let Ok(out) = Command::new("sh")
        .arg("-c")
        .arg("command -v javac")
        .output()
    {
        let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if path.is_file() {
            if let Ok(canonical) = fs::canonicalize(path) {
                if let Some(home) = canonical.parent().and_then(Path::parent) {
                    if valid_java_home(home) {
                        return Some(home.to_path_buf());
                    }
                }
            }
        }
    }

    let mut candidates = Vec::new();
    for dir in [Path::new("/usr/lib/jvm"), Path::new("/opt")] {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    candidates.push(path.clone());
                    candidates.push(path.join("jbr"));
                }
            }
        }
    }
    // Prefer the newest-looking path when several runtimes are installed.
    candidates.sort();
    candidates.reverse();
    candidates.into_iter().find(|p| valid_java_home(p))
}

/// Directories where a distro installs runtime shared objects.
const LIB_DIRS: [&str; 5] = [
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
fn find_shared_library(prefix: &str) -> Option<PathBuf> {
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
fn detect_ruby_flags() -> Option<(String, String)> {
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
fn detect_lua_flags() -> Option<(String, String)> {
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
fn detect_wasm_flags() -> Option<(String, String)> {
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
fn expand_env_vars(text: &str) -> Result<String, String> {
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
fn cpp_string_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn lookup_shim_var(name: &str) -> Result<String, String> {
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

/// Compile one shim to a localized object file. Only its getter stays global;
/// everything else is hidden and localized so two shims cannot collide.
/// Compile the plugin host runtime plus a generated table of the plugins this
/// build pinned. Two objects come back because the generated half is per
/// project while the runtime half only changes when press changes.
///
/// The generated file is the sole place plugin identity crosses into the
/// produced binary: tag, pinned version, absolute executable path, exported
/// functions and their idle deadlines. Nothing is searched for at run time.
fn build_plugin_host(
    progress: &rho_ui::Progress,
    root: &Path,
    plugins: &[press::plugins::PluginBinding],
) -> Result<Vec<PathBuf>, String> {
    let runtime_source = locate_plugin_runtime_source(root).ok_or_else(|| {
        "plugin host runtime source (runtime/press_plugin_host.c) not found near the press          checkout"
            .to_string()
    })?;
    let store = EnvironmentStore::from_env();
    let out_dir = store.plugins_dir().join(".host");
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;

    let generated = generate_plugin_table(root, plugins)?;

    let include_dir = runtime_source
        .parent()
        .ok_or_else(|| "plugin runtime source has no parent directory".to_string())?
        .to_path_buf();
    let mut objects = Vec::new();
    objects.push(compile_plugin_object(
        progress,
        &out_dir,
        "press_plugin_host",
        &runtime_source,
        &include_dir,
    )?);
    objects.push(compile_plugin_object(
        progress,
        &out_dir,
        "press_plugins_table",
        &generated,
        &include_dir,
    )?);
    Ok(objects)
}

/// Compile one C source into the plugin object cache, keyed by content so a
/// rebuild with different pinned plugins cannot reuse the wrong object.
fn compile_plugin_object(
    progress: &rho_ui::Progress,
    out_dir: &Path,
    stem: &str,
    source: &Path,
    include_dir: &Path,
) -> Result<PathBuf, String> {
    let digest = press::plugins::sha256_file(source)?;
    let short: String = digest.chars().take(16).collect();
    let object = out_dir.join(format!("{}.{}.o", stem, short));
    if object.is_file() {
        return Ok(object);
    }
    let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = out_dir.join(format!(".{}.{}.{}.o", stem, std::process::id(), counter));
    let status = progress
        .run(
            Command::new("gcc")
                .args(["-O2", "-std=gnu11", "-Wall", "-c"])
                .arg("-I")
                .arg(include_dir)
                .arg(source)
                .arg("-o")
                .arg(&temporary),
        )
        .map_err(|e| format!("gcc invocation failed for {}: {}", stem, e))?;
    if !status.success() {
        let _ = fs::remove_file(&temporary);
        return Err(format!("plugin host object {} failed to compile", stem));
    }
    fs::rename(&temporary, &object)
        .map_err(|e| format!("failed to publish {}: {}", object.display(), e))?;
    Ok(object)
}

/// Write `press_plugins_gen.c` next to the other generated build files.
fn generate_plugin_table(
    root: &Path,
    plugins: &[press::plugins::PluginBinding],
) -> Result<PathBuf, String> {
    let path = root.join("press_plugins_gen.c");
    let mut text = String::new();
    text.push_str("/* Generated by `rho build`. Do not edit. */\n");
    text.push_str("#include \"press_plugin_host.h\"\n\n");
    for (index, binding) in plugins.iter().enumerate() {
        text.push_str(&format!(
            "static const struct press_plugin_fn press_plugin_fns_{}[] = {{\n",
            index
        ));
        for (name, idle_ms) in &binding.functions {
            text.push_str(&format!(
                "    {{ {}, {}ULL }},\n",
                c_string_literal(name),
                idle_ms
            ));
        }
        text.push_str("    { 0, 0 }\n};\n\n");
    }
    text.push_str("const struct press_plugin_desc press_plugins[] = {\n");
    for (index, binding) in plugins.iter().enumerate() {
        text.push_str(&format!(
            "    {{ {}, {}, {}, press_plugin_fns_{}, {}u }},\n",
            c_string_literal(&binding.tag),
            c_string_literal(&binding.version),
            c_string_literal(&binding.exe.display().to_string()),
            index,
            binding.functions.len()
        ));
    }
    text.push_str("};\n");
    text.push_str(&format!(
        "const uint32_t press_plugin_count = {}u;\n",
        plugins.len()
    ));
    fs::write(&path, &text).map_err(|e| format!("failed to write {}: {}", path.display(), e))?;
    Ok(path)
}

/// C string literal with the usual escapes. Paths come from the store, which a
/// user controls, so quotes and backslashes must not break out of the literal.
fn c_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
/// Find `runtime/press_plugin_host.c`, using the same search as shim sources.
fn locate_plugin_runtime_source(root: &Path) -> Option<PathBuf> {
    let relative = Path::new("runtime").join("press_plugin_host.c");
    locate_shim_source(root, &relative.to_string_lossy().replace('\\', "/"))
        .or_else(|| locate_shim_source(root, "runtime/press_plugin_host.c"))
}

fn build_shim(
    progress: &rho_ui::Progress,
    root: &Path,
    getter: &str,
    def: &LanguageDef,
) -> Result<PathBuf, String> {
    let relative = def.shim_src.as_deref().ok_or_else(|| {
        format!(
            "language '{}' declares shim {} but no shim_src",
            def.key, getter
        )
    })?;
    let source = locate_shim_source(root, relative).ok_or_else(|| {
        format!(
            "shim source {} not found (looked near {} and the press checkout)",
            relative,
            root.display()
        )
    })?;
    let store = EnvironmentStore::from_env();
    let out_dir = store.shims_dir();
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;
    let object = out_dir.join(format!("{}.o", getter));
    // Concurrent projects may need the same shim. Compile into a unique file
    // and publish it atomically so one build can never observe a half-written
    // object from another build.
    let counter = BUILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = out_dir.join(format!(".{}.{}.{}.o", getter, std::process::id(), counter));

    let cxx = def
        .shim_cxxflags
        .as_deref()
        .unwrap_or("-std=c++17 -O2 -fPIC -fvisibility=hidden");
    let cxx = expand_env_vars(cxx)?;
    // Bake the active store into the shim so a binary still finds its packages
    // when it runs without PRESS_RHO_HOME set. An explicit environment value
    // at runtime still wins.
    let baked_root = fs::canonicalize(store.root()).unwrap_or_else(|_| store.root().to_path_buf());
    let default_home = format!(
        "-DPRESS_RHO_HOME_DEFAULT=\"{}\"",
        cpp_string_literal(&baked_root.display().to_string())
    );
    let status = progress
        .run(
            Command::new("g++")
                .args(cxx.split_whitespace())
                .arg(default_home)
                .arg("-c")
                .arg(&source)
                .arg("-o")
                .arg(&temporary),
        )
        .map_err(|e| format!("g++ invocation failed for {}: {}", getter, e))?;
    if !status.success() {
        let _ = fs::remove_file(&temporary);
        return Err(format!("shim {} failed to compile", getter));
    }

    // Localize hidden symbols when the binutils tool is present; the getter
    // keeps default visibility so the weak reference in the IR resolves.
    if let Ok(status) = progress.run(
        Command::new("objcopy")
            .arg("--localize-hidden")
            .arg(&temporary),
    ) {
        if !status.success() {
            let _ = fs::remove_file(&temporary);
            return Err(format!("objcopy --localize-hidden failed for {}", getter));
        }
    }
    fs::rename(&temporary, &object).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("failed to publish shim {}: {}", getter, e)
    })?;
    progress.log(format!("built shim {} -> {}", getter, object.display()));
    Ok(object)
}

fn build_with_llvm(
    progress: &rho_ui::Progress,
    root: &Path,
    entry: Option<&Path>,
    shims: &[(String, LanguageDef)],
    plugins: &[press::plugins::PluginBinding],
) -> Result<PathBuf, String> {
    // Use the entry point the caller named, or find a single one:
    // pressSRC/main.pressl, otherwise main.pressl.
    let named = entry.map(Path::to_path_buf);
    let candidates = [root.join("pressSRC/main.pressl"), root.join("main.pressl")];
    let entry = match &named {
        Some(path) => path.clone(),
        None => candidates.iter().find(|p| p.exists()).cloned().ok_or_else(|| {
            "no entry point found (expected pressSRC/main.pressl or main.pressl)".to_string()
        })?,
    };

    let source = std::fs::read_to_string(&entry)
        .map_err(|e| format!("failed to read {}: {}", entry.display(), e))?;

    let ll = root.join("press.ll");
    progress.step("Generate LLVM IR", || {
        // Compile the press source to LLVM IR using the press codegen backend.
        let ctx = inkwell::context::Context::create();
        let mut cg = press::codegen::Codegen::new(&ctx);
        if !plugins.is_empty() {
            // Calls with a pinned plugin tag dispatch through the plugin host
            // runtime instead of the weak-shim table, and undeclared exports are
            // rejected at build time.
            cg.set_plugins(
                plugins
                    .iter()
                    .map(|binding| press::codegen::PluginTarget {
                        tag: binding.tag.clone(),
                        functions: binding
                            .functions
                            .iter()
                            .map(|(name, _)| name.clone())
                            .collect(),
                    })
                    .collect(),
            );
        }
        cg.compile_entry(&source)
            .map_err(|e| format!("codegen error: {}", e))?;
        cg.module()
            .print_to_file(&ll)
            .map_err(|e| format!("failed to write press.ll: {}", e))
    })?;

    let o = root.join("press.o");
    let out = root.join("press");

    // `llc` defaults to the static relocation model, while gcc/clang on Linux
    // produce PIE executables by default; linking the two fails with
    // "relocation R_X86_64_32 ... can not be used when making a PIE object".
    // Linux therefore links with `-no-pie` below, which works with the static
    // model. `-filetype=obj` produces a native object file directly, skipping
    // the intermediate assembly step (Part 10 build graph).
    progress.step("Compile LLVM IR to object (llc)", || {
        let llc = progress
            .run(Command::new("llc").args([
                "-O2",
                "-relocation-model=static",
                "-filetype=obj",
                ll.to_str().unwrap(),
                "-o",
                o.to_str().unwrap(),
            ]))
            .map_err(|e| format!("llc invocation failed (is llc on PATH?): {}", e))?;
        if !llc.success() {
            return Err("LLVM IR -> object failed (llc not found)".to_string());
        }
        Ok(())
    })?;

    let mut objects = Vec::new();
    objects.push(o.clone());
    let mut ldflags = Vec::new();
    for (getter, def) in shims {
        let object = progress.step(format!("Build shim {}", getter), || {
            build_shim(progress, root, getter, def)
        })?;
        objects.push(object);
        if let Some(flags) = &def.shim_ldflags {
            let flags = expand_env_vars(flags)?;
            ldflags.extend(flags.split_whitespace().map(str::to_string));
        }
    }

    // Plugin host runtime: one object for the runtime and one generated from
    // the pinned installs, so the produced binary carries the exact plugin
    // versions the project agreed to.
    if !plugins.is_empty() {
        let objects_new = progress.step(
            format!("Build plugin host ({} plugin(s))", plugins.len()),
            || build_plugin_host(progress, root, plugins),
        )?;
        objects.extend(objects_new);
    }

    // Some distros build gcc with PIE enabled by default; `-no-pie` keeps the
    // link working on both PIE-default and non-PIE-default toolchains.
    let link_args = vec!["-O2", "-pthread", "-no-pie"];
    progress.step("Link executable (gcc)", || {
        let gcc = progress
            .run(
                Command::new("gcc")
                    .args(&objects)
                    .arg("-o")
                    .arg(out.to_str().unwrap())
                    .args(&link_args)
                    .args(&ldflags)
                    .args(&ldflags),
            )
            .map_err(|e| format!("linker invocation failed (is gcc/cc on PATH?): {}", e))?;
        if !gcc.success() {
            return Err("assembly -> executable failed (gcc not found or link failed)".to_string());
        }
        Ok(())
    })?;

    Ok(out)
}

fn cmd_sandbox(args: &[String]) {
    if args.is_empty() {
        eprintln!("Usage: rho manage env path <language>");
        std::process::exit(1);
    }
    let lang = &args[0];
    let def = match press::ecosystem::resolve_language(lang) {
        Ok(definition) => definition,
        Err(error) => {
            eprintln!("Error: {}", error);
            std::process::exit(1);
        }
    };
    let store = EnvironmentStore::from_env();
    println!("{}", store.language_dir(&def.key).display());
}

fn cmd_env_inner(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        None => {
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                rho_ui::run_environment_manager().map_err(|e| format!("terminal error: {e}"))
            } else {
                list_environments()
            }
        }
        Some("list") if args.len() == 1 => list_environments(),
        Some("clear") => clear_environment(&args[1..]),
        Some("path") => {
            let lang = args.get(1).ok_or("usage: rho manage env path <language>")?;
            let def = press::ecosystem::resolve_language(lang)?;
            let store = EnvironmentStore::from_env();
            println!("{}", store.language_dir(&def.key).display());
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown env command '{other}'; expected list, clear, or path"
        )),
    }
}

fn list_environments() -> Result<(), String> {
    let store = EnvironmentStore::from_env();
    let environments = store.environments();
    println!("Global language environments: {}", store.root().display());
    if environments.is_empty() {
        println!("  (none installed)");
        return Ok(());
    }
    for environment in environments {
        println!(
            "  {:<18} {:>10}  {}",
            environment.name,
            format_size(environment.size),
            if environment.libraries.is_empty() {
                "(no recorded libraries)".to_string()
            } else {
                environment.libraries.join(", ")
            }
        );
    }
    Ok(())
}

fn clear_environment(args: &[String]) -> Result<(), String> {
    let store = EnvironmentStore::from_env();
    match args {
        [flag] if flag == "--all" => {
            store.clear_all()?;
            println!("Removed all language environments");
            Ok(())
        }
        [language] => {
            let def = press::ecosystem::resolve_language(language)?;
            store.clear_language(&def.key)?;
            println!("Removed language environment: {}", def.key);
            Ok(())
        }
        _ => Err("usage: rho manage env clear <language> | rho manage env clear --all".to_string()),
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use press::environment::EnvironmentStore;

    #[test]
    fn build_error_json_has_machine_readable_fields() {
        let text = build_error_json(Some(Path::new("/tmp/p")), Some("Link executable"), "boom");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(value["ok"], serde_json::json!(false));
        assert_eq!(value["command"], "build");
        assert_eq!(value["project"], "/tmp/p");
        assert_eq!(value["stage"], "Link executable");
        assert_eq!(value["error"], "boom");
    }

    #[test]
    fn build_accepts_a_main_pressl_path_or_a_project_directory() {
        let root = std::env::temp_dir().join(format!(
            "press_rho_entry_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("pressSRC")).expect("create project");
        fs::write(root.join("pressSRC/main.pressl"), "1\n").expect("write main.pressl");

        let entry = root.join("pressSRC/main.pressl");
        let (entry_root, resolved_entry) =
            resolve_project(Some(entry.to_str().unwrap())).expect("resolve main.pressl path");
        assert_eq!(entry_root, root.canonicalize().unwrap());
        assert_eq!(
            resolved_entry,
            Some(entry.canonicalize().unwrap()),
            "the named file is the entry point"
        );

        let (dir_root, dir_entry) =
            resolve_project(Some(root.to_str().unwrap())).expect("resolve project directory");
        assert_eq!(dir_root, root.canonicalize().unwrap());
        assert!(dir_entry.is_none(), "a directory lets the build find its entry");

        fs::remove_dir_all(root).expect("remove test project");
    }

    #[test]
    fn language_aliases_share_one_global_environment() {
        let mut list = RhoList::new();
        list.add("python".to_string(), "requests".to_string(), None);
        list.add("py".to_string(), "pygame".to_string(), None);
        let environments = canonical_environments(&list);
        assert_eq!(environments.len(), 1);
        assert_eq!(environments.get("python").map(Vec::len), Some(2));
    }

    #[test]
    fn installed_library_is_reused_in_the_global_environment() {
        let root = std::env::temp_dir().join(format!(
            "press_rho_environment_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EnvironmentStore::new(&root);
        let sandbox = store.language_dir("demo");
        fs::create_dir_all(&sandbox).expect("create sandbox");
        let def = press::ecosystem::resolve_language("demo").expect("resolve demo");
        let entry = RhoEntry {
            language: "demo".to_string(),
            library: "example".to_string(),
            command: Some("printf install >> {sandbox}/installs.log".to_string()),
        };
        let (progress, updates) = rho_ui::Progress::new();

        install_entry(&progress, &store, "demo", &sandbox, &def, &entry)
            .expect("first installation");
        install_entry(&progress, &store, "demo", &sandbox, &def, &entry)
            .expect("reuse installation");

        let installs = fs::read_to_string(sandbox.join("installs.log")).expect("read install log");
        assert_eq!(installs.lines().count(), 1, "{installs}");
        drop(progress);
        let logs: Vec<String> = updates
            .into_iter()
            .filter_map(|update| match update {
                rho_ui::Update::Log(line) => Some(line),
                _ => None,
            })
            .collect();
        assert!(logs
            .iter()
            .any(|line| line.contains("installed example@demo")));
        assert!(logs
            .iter()
            .any(|line| line.contains("using installed example@demo")));

        fs::remove_dir_all(root).expect("remove test store");
    }
}
