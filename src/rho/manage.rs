use super::*;
/// `rho manage`: interactive TUI only. It requires a terminal and verifies
/// the system (sudo) password before opening. There are no non-interactive
/// subcommands; plugins and environments are managed inside the TUI.
pub(super) fn cmd_manage(_args: &[String]) {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        eprintln!("Error: `rho manage` is interactive only and needs a terminal");
        std::process::exit(1);
    }
    // Require the system password up front, the way toolchain installs do.
    if !is_root() {
        let status = Command::new("sudo")
            .arg("-v")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => {
                eprintln!("Error: `rho manage` requires the system password");
                std::process::exit(1);
            }
        }
    }
    if let Err(e) = rho_ui::run_manage() {
        eprintln!("Error: terminal error: {e}");
        std::process::exit(1);
    }
}

pub(super) fn cmd_sandbox(args: &[String]) {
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

pub(super) fn cmd_env_inner(args: &[String]) -> Result<(), String> {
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

pub(super) fn list_environments() -> Result<(), String> {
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

pub(super) fn clear_environment(args: &[String]) -> Result<(), String> {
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

pub(super) fn format_size(bytes: u64) -> String {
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
