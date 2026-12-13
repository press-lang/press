use super::*;
/// Package managers probed on the host, in order, with the binary that proves
/// each one is installed.
pub(super) const PACKAGE_MANAGERS: [(&str, &str); 4] = [
    ("apt", "apt-get"),
    ("dnf", "dnf"),
    ("zypper", "zypper"),
    ("pacman", "pacman"),
];

/// Make sure every language recorded for this project has its host toolchain
/// before any build output starts. A missing toolchain is installed through the
/// host package manager after the user confirms; sudo verifies the password up
/// front so the install itself does not stall on a prompt.
pub(super) fn ensure_toolchains(root: &Path) -> Result<(), String> {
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
        // A shim whose flags resolve through a detected home (the JVM shim
        // via ${JAVA_HOME}) does not need the tool binary on PATH - the
        // headers and library it links are already there. Only demand the
        // PATH check when no such home was found.
        if def
            .shim_ldflags
            .as_deref()
            .is_some_and(|flags| flags.contains("${JAVA_HOME}"))
            && detect_java_home().is_some()
        {
            continue;
        }
        if !tool_present(&check) {
            install_toolchain(&def, &check)?;
        }
    }
    Ok(())
}

pub(super) fn install_toolchain(def: &LanguageDef, check: &str) -> Result<(), String> {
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

pub(super) fn tool_present(check: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(check)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub(super) fn command_exists(bin: &str) -> bool {
    tool_present(&format!("command -v {}", bin))
}

pub(super) fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .map(|o| o.stdout == b"0\n")
        .unwrap_or(false)
}
