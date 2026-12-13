use super::*;
/// `rho --agent ...`: experimental agent support (ACP first steps). Without
/// the flag these commands do not exist, so default behaviour is unchanged.
pub(super) fn cmd_agent_mode(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("agents") => cmd_agents(&args[1..]),
        Some("tools") => cmd_agent_tools(&args[1..]),
        Some("build") => cmd_agent_build(&args[1..]),
        Some("help") => cmd_agent_help(&args[1..]),
        Some("manage") => cmd_agent_manage(&args[1..]),
        Some("@press-rs-lib") => cmd_agent_press_rs_lib(&args[1..]),
        Some("dispatch") => cmd_agent_dispatch(&args[1..]),
        _ => {
            eprintln!(
                "Error: `rho --agent` supports `agents scan|browse`, `tools check <tool>|list [--as <agent>]`, `build`, `help`, `manage`, and `@press-rs-lib create`"
            );
            std::process::exit(1);
        }
    }
}

/// Parse the optional trailing `--as <agent>` / `--as=<agent>` from an agent
/// tool invocation. Returns `(agent, remaining)`.
pub(super) fn agent_as_flag(args: &[String]) -> (Option<String>, Vec<String>) {
    let mut agent: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--as" {
            match iter.next() {
                Some(value) => agent = Some(value.clone()),
                None => {
                    eprintln!("Usage: ... [--as <agent>]");
                    std::process::exit(1);
                }
            }
        } else if let Some(value) = arg.strip_prefix("--as=") {
            if value.is_empty() {
                eprintln!("Usage: ... [--as=<agent>]");
                std::process::exit(1);
            }
            agent = Some(value.to_string());
        } else {
            rest.push(arg.clone());
        }
    }
    (agent, rest)
}

/// Enforce the permissions policy for one agent tool, exiting non-zero with a
/// JSON `stage: "permissions"` error on denial (plan §17.6). Uninstall is
/// always denied by `rho_permissions`.
pub(super) fn enforce_agent_tool(store_root: &Path, agent: Option<&str>, tool: &str) {
    if let Err(e) = rho_permissions::enforce_for_agent(store_root, agent, tool) {
        eprintln!(
            "{}",
            serde_json::json!({
                "ok": false,
                "tool": tool,
                "agent": agent,
                "stage": "permissions",
                "error": e,
            })
        );
        std::process::exit(1);
    }
}

/// `rho --agent build [<path>] [--as <agent>]`: permission-gated `rho build`
/// with the JSON result contract (plan §17.2).
pub(super) fn cmd_agent_build(args: &[String]) {
    let store = EnvironmentStore::from_env();
    let (agent, rest) = agent_as_flag(args);
    enforce_agent_tool(store.root(), agent.as_deref(), "build");
    // `--json` is forced for the structured agent contract (§17.2); strip any
    // caller-supplied duplicate. `cmd_build` takes args after `build`, so no
    // leading "build" here.
    let rest: Vec<String> = rest.into_iter().filter(|a| a != "--json").collect();
    let mut argv = vec!["--json".to_string()];
    argv.extend(rest);
    cmd_build(&argv);
}

/// `rho --agent dispatch [--path <dir>]`: JSON-lines ACP tool dispatch
/// (plan §17.2/§17.5). Reads one `{"tool":..., "arguments":{...},
/// "agent":...}` object per line from stdin and writes one result object per
/// line to stdout, enforcing `permissions.toml` before any tool runs.
pub(super) fn cmd_agent_dispatch(args: &[String]) {
    let store = EnvironmentStore::from_env();
    let mut path: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--path" {
            match iter.next() {
                Some(value) => path = Some(value.clone()),
                None => {
                    eprintln!("Usage: rho --agent dispatch [--path <dir>]");
                    std::process::exit(1);
                }
            }
        } else if let Some(value) = arg.strip_prefix("--path=") {
            path = Some(value.to_string());
        } else {
            eprintln!("Usage: rho --agent dispatch [--path <dir>]");
            std::process::exit(1);
        }
    }
    let cwd = match &path {
        Some(p) => PathBuf::from(p),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let rho = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rho"));
    let mut hub = rho_bridge::standard_hub(store.root().to_path_buf(), rho, cwd);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    rho_bridge::dispatch_lines(&mut hub, stdin.lock(), &mut out);
}

/// `rho --agent help [topic] [--as <agent>]`: permission-gated usage text.
pub(super) fn cmd_agent_help(args: &[String]) {
    let store = EnvironmentStore::from_env();
    let (agent, rest) = agent_as_flag(args);
    enforce_agent_tool(store.root(), agent.as_deref(), "help");
    let _ = rest; // `cmd_help` prints the full usage guide.
    cmd_help();
}

/// `rho --agent manage <subcommand> [--as <agent>]`: install-only agent
/// surface (plan §17.2). `install` is permission-checked and then refused
/// cleanly (no non-interactive install CLI exists yet); `uninstall` is
/// always denied by the permissions policy before anything runs.
pub(super) fn cmd_agent_manage(args: &[String]) {
    let store = EnvironmentStore::from_env();
    let (agent, rest) = agent_as_flag(args);
    match rest.first().map(String::as_str) {
        Some("install") => {
            enforce_agent_tool(store.root(), agent.as_deref(), "manage-install");
            eprintln!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "tool": "manage-install",
                    "agent": agent,
                    "stage": "manage",
                    "error": "`manage install` has no non-interactive CLI yet; use the rho TUI to install plugins",
                })
            );
            std::process::exit(1);
        }
        Some("uninstall") => {
            enforce_agent_tool(store.root(), agent.as_deref(), "manage-uninstall");
            // Unreachable: enforce above always denies uninstall.
            std::process::exit(1);
        }
        _ => {
            eprintln!("Usage: rho --agent manage install [--as <agent>]  (uninstall is never available to agents)");
            std::process::exit(1);
        }
    }
}

/// `rho --agent @press-rs-lib create --name <plugin> [--lang rust] [--path <dir>]`:
/// scaffold a press-rs-lib plugin crate (plan §17.3). Creates only.
pub(super) fn cmd_agent_press_rs_lib(args: &[String]) {
    let store = EnvironmentStore::from_env();
    match args.first().map(String::as_str) {
        Some("create") => {
            let (agent, rest) = agent_as_flag(&args[1..]);
            enforce_agent_tool(
                store.root(),
                agent.as_deref(),
                press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
            );
            let mut name: Option<String> = None;
            let mut lang = "rust".to_string();
            let mut path: Option<String> = None;
            let mut iter = rest.iter().peekable();
            while let Some(arg) = iter.next() {
                if arg == "--name" {
                    match iter.next() {
                        Some(value) => name = Some(value.clone()),
                        None => {
                            eprintln!("Usage: rho --agent @press-rs-lib create --name <plugin> [--lang rust] [--path <dir>]");
                            std::process::exit(1);
                        }
                    }
                } else if arg == "--lang" {
                    match iter.next() {
                        Some(value) => lang = value.clone(),
                        None => {
                            eprintln!("Usage: rho --agent @press-rs-lib create --name <plugin> [--lang rust] [--path <dir>]");
                            std::process::exit(1);
                        }
                    }
                } else if arg == "--path" {
                    match iter.next() {
                        Some(value) => path = Some(value.clone()),
                        None => {
                            eprintln!("Usage: rho --agent @press-rs-lib create --name <plugin> [--lang rust] [--path <dir>]");
                            std::process::exit(1);
                        }
                    }
                } else if let Some(value) = arg.strip_prefix("--name=") {
                    name = Some(value.to_string());
                } else if let Some(value) = arg.strip_prefix("--lang=") {
                    lang = value.to_string();
                } else if let Some(value) = arg.strip_prefix("--path=") {
                    path = Some(value.to_string());
                } else {
                    eprintln!("Usage: rho --agent @press-rs-lib create --name <plugin> [--lang rust] [--path <dir>]");
                    std::process::exit(1);
                }
            }
            let Some(name) = name else {
                eprintln!("Usage: rho --agent @press-rs-lib create --name <plugin> [--lang rust] [--path <dir>]");
                std::process::exit(1);
            };
            if lang != "rust" {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "tool": press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
                        "stage": "validate",
                        "error": format!("unsupported plugin language `{lang}` (only `rust` is scaffolded)"),
                    })
                );
                std::process::exit(1);
            }
            let cwd = match &path {
                Some(p) => PathBuf::from(p),
                None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            };
            match rho_bridge::scaffold_plugin(&name, &cwd) {
                Ok(dir) => println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "tool": press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
                        "name": name,
                        "path": dir.display().to_string(),
                    })
                ),
                Err(e) => {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "ok": false,
                            "tool": press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
                            "stage": "scaffold",
                            "error": e,
                        })
                    );
                    std::process::exit(1);
                }
            }
        }
        _ => {
            eprintln!("Usage: rho --agent @press-rs-lib create --name <plugin> [--lang rust] [--path <dir>]");
            std::process::exit(1);
        }
    }
}

/// `rho --agent tools check <tool> [--as <agent>]` / `tools list [--as <agent>]`:
/// enforce and inspect `permissions.toml` (§17.6). Prints JSON; denied `check`
/// tools exit non-zero with `stage: "permissions"`; `list` always exits zero
/// with one `{tool, allowed}` entry per known ACP tool (§17.2).
/// `--as` selects the per-agent policy (`enforce_for_agent`); without it the
/// global policy applies. Accepted forms: `--as <agent>` and `--as=<agent>`.
pub(super) fn cmd_agent_tools(args: &[String]) {
    let store = EnvironmentStore::from_env();
    match args.first().map(String::as_str) {
        Some("check") => {
            let mut tool: Option<&str> = None;
            let mut agent: Option<&str> = None;
            let mut iter = args[1..].iter().peekable();
            while let Some(arg) = iter.next() {
                if arg == "--as" {
                    match iter.next() {
                        Some(value) => agent = Some(value.as_str()),
                        None => {
                            eprintln!("Usage: rho --agent tools check <tool> [--as <agent>]");
                            std::process::exit(1);
                        }
                    }
                } else if let Some(value) = arg.strip_prefix("--as=") {
                    if value.is_empty() {
                        eprintln!("Usage: rho --agent tools check <tool> [--as <agent>]");
                        std::process::exit(1);
                    }
                    agent = Some(value);
                } else if tool.is_none() {
                    tool = Some(arg.as_str());
                } else {
                    eprintln!("Usage: rho --agent tools check <tool> [--as <agent>]");
                    std::process::exit(1);
                }
            }
            let Some(tool) = tool else {
                eprintln!("Usage: rho --agent tools check <tool> [--as <agent>]");
                std::process::exit(1);
            };
            match rho_permissions::enforce_for_agent(store.root(), agent, tool) {
                Ok(()) => println!(
                    "{}",
                    serde_json::json!({"ok": true, "tool": tool, "agent": agent})
                ),
                Err(e) => {
                    eprintln!(
                        "{}",
                        serde_json::json!({"ok": false, "tool": tool, "agent": agent, "stage": "permissions", "error": e})
                    );
                    std::process::exit(1);
                }
            }
        }
        Some("list") => {
            let mut agent: Option<&str> = None;
            let mut iter = args[1..].iter();
            while let Some(arg) = iter.next() {
                if arg == "--as" {
                    match iter.next() {
                        Some(value) => agent = Some(value.as_str()),
                        None => {
                            eprintln!("Usage: rho --agent tools list [--as <agent>]");
                            std::process::exit(1);
                        }
                    }
                } else if let Some(value) = arg.strip_prefix("--as=") {
                    if value.is_empty() {
                        eprintln!("Usage: rho --agent tools list [--as <agent>]");
                        std::process::exit(1);
                    }
                    agent = Some(value);
                } else {
                    eprintln!("Usage: rho --agent tools list [--as <agent>]");
                    std::process::exit(1);
                }
            }
            let tools: Vec<serde_json::Value> = rho_permissions::known_tools()
                .into_iter()
                .map(|tool| {
                    serde_json::json!({
                        "tool": tool,
                        "allowed":
                            rho_permissions::is_agent_tool_allowed(store.root(), agent, tool),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({"ok": true, "agent": agent, "tools": tools})
            );
        }
        _ => {
            eprintln!(
                "Usage: rho --agent tools check <tool> [--as <agent>] | rho --agent tools list [--as <agent>]"
            );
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

