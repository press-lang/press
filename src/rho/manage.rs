use super::*;
/// `rho manage`: interactive TUI only. It requires a terminal and verifies
/// the system (sudo) password before opening. There are no non-interactive
/// subcommands; plugins and environments are managed inside the TUI.
pub(super) fn cmd_manage(args: &[String]) {
    if !args.is_empty() {
        eprintln!("Error: `rho manage` takes no arguments; it is an interactive TUI");
        std::process::exit(1);
    }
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
