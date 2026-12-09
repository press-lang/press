//! Plugin management commands: install, list, inspect, remove, pin, unpin.
//!
//! Third-party plugin code is installed only from the interactive manager
//! (`rho manage plugins` in a terminal, or the menu). The scriptable `rho manage plugins install`
//! reports exactly what would run and writes nothing; it refuses `--yes`, so
//! installation cannot be automated.
//!
//! Everything stateful here is in `press::plugins`; this module only turns
//! arguments into store calls and store results into terminal output.

use std::io::IsTerminal;
use std::path::PathBuf;

use press::environment::EnvironmentStore;
use press::plugins::{self, PluginLock, PluginManifest};

pub fn usage() -> String {
    "usage: rho manage plugins <command> [args]

Commands:
  rho manage plugins                 (in a terminal)
      Open the plugin manager: find, review and install plugins, or remove them.
  rho manage plugins install <dir|plugin.json>
      Show what installing a local plugin would run. Nothing is written and no
      plugin code runs. Installation itself happens only in the manager.
  rho manage plugins list
      List installed plugins with their versions and exports.
  rho manage plugins inspect <tag> [version]
      Show one plugin's manifest and how it compares to the project pin.
  rho manage plugins remove <tag> [version]
      Remove one installed version, or every version of a tag.
  rho manage plugins pin <tag> [version]
      Record the version this project's builds must use (press-plugins.json).
  rho manage plugins unpin <tag>
      Drop a project pin."
        .to_string()
}

/// Dispatch one `rho manage plugins ...` invocation. `project_root` is passed in rather
/// than discovered here so the pin lives where the build lives.
pub fn dispatch(args: &[String], project_root: &std::path::Path) {
    let store = EnvironmentStore::from_env();
    let result = match args.first().map(String::as_str) {
        Some("install") => install(&store, &args[1..]),
        Some("list") | Some("ls") => list(&store),
        Some("inspect") => inspect(&store, project_root, &args[1..]),
        Some("remove") | Some("uninstall") => remove(&store, &args[1..]),
        Some("pin") => pin(&store, project_root, &args[1..]),
        Some("unpin") => unpin(project_root, &args[1..]),
        Some("help") => {
            println!("{}", usage());
            Ok(())
        }
        Some(other) => Err(format!("unknown plugin command '{other}'\n\n{}", usage())),
        None if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() => {
            crate::rho_ui::run_plugin_manager().map_err(|e| format!("terminal error: {}", e))
        }
        None => Err(usage()),
    };
    if let Err(e) = result {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

/// Flag/positional parse shared by the subcommands.
struct Parsed {
    positional: Vec<String>,
    yes: bool,
    force: bool,
}

fn parse(args: &[String]) -> Parsed {
    let mut out = Parsed {
        positional: Vec::new(),
        yes: false,
        force: false,
    };
    for a in args {
        match a.as_str() {
            "--yes" | "-y" => out.yes = true,
            "--force" => out.force = true,
            other => out.positional.push(other.to_string()),
        }
    }
    out
}

fn install(store: &EnvironmentStore, args: &[String]) -> Result<(), String> {
    let parsed = parse(args);
    if parsed.yes || parsed.force {
        return Err(
            "plugins cannot be installed from the command line; run `rho manage plugins` in a terminal, \
             find the plugin there and confirm the install"
                .to_string(),
        );
    }
    let source = parsed
        .positional
        .first()
        .map(PathBuf::from)
        .ok_or("rho manage plugins install needs a directory or plugin.json path")?;
    let plan = plugins::plan_install(store, &source)?;
    // The trust decision, spelled out before any plugin code runs.
    print!("{}", plugins::describe_install(&plan));
    Ok(())
}

/// The pin command to suggest after an install, when this project has a lock or
/// sources that a pin would affect.
pub fn pin_hint(
    plugin: &plugins::InstalledPlugin,
    project_root: &std::path::Path,
) -> Option<String> {
    let has_lock = project_root.join(plugins::LOCK_FILE).is_file();
    let has_sources = std::fs::read_dir(project_root)
        .map(|entries| {
            entries.flatten().any(|e| {
                e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x == "pressl")
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    (has_lock || has_sources).then(|| {
        format!(
            "pin it for this project with: rho manage plugins pin {} {}",
            plugin.tag(),
            plugin.version()
        )
    })
}

pub fn list_installed() -> Result<(), String> {
    list(&EnvironmentStore::from_env())
}

fn list(store: &EnvironmentStore) -> Result<(), String> {
    let (installed, broken) = plugins::list(store);
    println!("Installed plugins: {}", store.plugins_dir().display());
    if installed.is_empty() && broken.is_empty() {
        println!("  (none installed)");
        return Ok(());
    }
    let mut current: Option<&str> = None;
    for plugin in &installed {
        if current != Some(plugin.tag()) {
            current = Some(plugin.tag());
            println!("  {}", plugin.tag());
        }
        println!(
            "    {:<16} {}",
            plugin.version(),
            plugin
                .manifest
                .functions
                .iter()
                .map(|f| format!("{}[{}]", f.name, f.timeout))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    for note in &broken {
        println!("  ! {}", note);
    }
    Ok(())
}

fn inspect(
    store: &EnvironmentStore,
    project_root: &std::path::Path,
    args: &[String],
) -> Result<(), String> {
    let parsed = parse(args);
    let tag = parsed
        .positional
        .first()
        .ok_or("rho manage plugins inspect needs a tag")?;
    let version = parsed.positional.get(1).map(String::as_str);
    let plugin = plugins::find(store, tag, version)?;
    print_manifest(&plugin.manifest);
    println!("directory  : {}", plugin.dir.display());
    println!("executable : {}", plugin.exe.display());
    println!("sha256     : {}", plugin.sha256);
    let lock = PluginLock::load(project_root)?;
    match lock.pinned(plugin.tag()) {
        Some(pin) if pin.version == plugin.version() => println!(
            "project pin: {} {}",
            pin.version,
            if pin.sha256.is_empty() {
                String::new()
            } else if pin.sha256 == plugin.sha256 {
                "(digest matches)".to_string()
            } else {
                format!("(DIGEST MISMATCH: pinned {})", pin.sha256)
            }
        ),
        Some(pin) => println!(
            "project pin: {} (this is version {})",
            pin.version,
            plugin.version()
        ),
        None => println!("project pin: none"),
    }
    Ok(())
}

fn print_manifest(manifest: &PluginManifest) {
    println!("tag        : {}", manifest.tag);
    println!("version    : {}", manifest.version);
    println!("protocol   : {}", manifest.protocol);
    println!("executable : {}", manifest.executable);
    println!(
        "functions  : {}",
        manifest
            .functions
            .iter()
            .map(|f| format!("{}[{}]", f.name, f.timeout))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(cmd) = &manifest.build_command {
        println!("build step : {cmd}");
    }
}

fn remove(store: &EnvironmentStore, args: &[String]) -> Result<(), String> {
    let parsed = parse(args);
    let tag = parsed
        .positional
        .first()
        .ok_or("rho manage plugins remove needs a tag")?;
    let version = parsed.positional.get(1).map(String::as_str);
    let removed = plugins::remove(store, tag, version)?;
    for dir in &removed {
        println!("removed {}", dir.display());
    }
    Ok(())
}

fn pin(
    store: &EnvironmentStore,
    project_root: &std::path::Path,
    args: &[String],
) -> Result<(), String> {
    let parsed = parse(args);
    let tag = parsed
        .positional
        .first()
        .ok_or("rho manage plugins pin needs a tag")?;
    let version = parsed.positional.get(1).map(String::as_str);
    let mut lock = PluginLock::load(project_root)?;
    let pin = lock.pin(store, tag, version, None)?;
    let path = lock.save(project_root)?;
    println!(
        "pinned plugin {} to version {} in {}",
        tag,
        pin.version,
        path.display()
    );
    println!("digest: {}", pin.sha256);
    Ok(())
}

fn unpin(project_root: &std::path::Path, args: &[String]) -> Result<(), String> {
    let parsed = parse(args);
    let tag = parsed
        .positional
        .first()
        .ok_or("rho manage plugins unpin needs a tag")?;
    let mut lock = PluginLock::load(project_root)?;
    if !lock.unpin(tag) {
        return Err(format!("plugin {} is not pinned in this project", tag));
    }
    let path = lock.save(project_root)?;
    println!("removed pin for plugin {} from {}", tag, path.display());
    Ok(())
}
