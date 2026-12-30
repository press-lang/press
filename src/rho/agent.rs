use super::*;
/// `rho --agent ...`: agent detection support. Without the flag these commands
/// do not exist, so default behaviour is unchanged.
pub(super) fn cmd_agent_mode(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("agents") => cmd_agents(&args[1..]),
        _ => {
            eprintln!("Error: `rho --agent` supports `agents scan|browse`");
            std::process::exit(1);
        }
    }
}

/// `rho --agent agents scan`: detect agents and write `agents.json`.
/// `rho --agent agents browse`: read-only list of the detected agents.
pub(super) fn cmd_agents(args: &[String]) {
    let store = EnvironmentStore::from_env();
    match args.first().map(String::as_str) {
        Some("scan") if args.len() == 1 => {
            let agents = rho_agent::scan_environment();
            match rho_agent::write_index(store.root(), &agents) {
                Ok(path) => {
                    println!("Found {} agent(s); wrote {}", agents.len(), path.display());
                    for agent in &agents {
                        println!("  {}", agent.name);
                    }
                }
                Err(e) => {
                    eprintln!("Error: cannot write agents.json: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("browse") if args.len() == 1 => {
            if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
                eprintln!("Error: `rho --agent agents browse` needs a terminal");
                std::process::exit(1);
            }
            let agents = match rho_agent::read_index(store.root()) {
                Ok(index) => index.agents,
                Err(_) => {
                    let agents = rho_agent::scan_environment();
                    let _ = rho_agent::write_index(store.root(), &agents);
                    agents
                }
            };
            if let Err(e) = rho_ui::run_agent_browser(&agents) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("Usage: rho --agent agents scan | agents browse");
            std::process::exit(1);
        }
    }
}
