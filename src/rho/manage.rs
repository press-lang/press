use super::*;
/// Interactive `manage` flow, reachable only from the no-argument menu.
/// Verifies the system (sudo) password, then opens the TUI chooser for
/// plugins and language environments.
pub(super) fn cmd_manage() {
    // Require the system password up front, the way toolchain installs do.
    if let Err(e) = require_system_password("manage") {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
    if let Err(e) = rho_ui::run_manage() {
        eprintln!("Error: terminal error: {e}");
        std::process::exit(1);
    }
}
