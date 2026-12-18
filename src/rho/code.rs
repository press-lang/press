use super::*;
use crate::rho_dictionary;
use crate::rho_ui::PromptRequest;

/// `rho code [<prompt>]`: write Press code with a coding agent, giving it the
/// Press dictionary (language reference plus installed plugins). In a terminal
/// with no prompt argument, a ratatui screen takes the prompt and lets the
/// user pick the agent. The dictionary is written to
/// `<project>/press-dictionary.md` and the agent starts with the composed
/// prompt naming that file.
pub(super) fn cmd_code(args: &[String]) {
    let inline_prompt = args.join(" ").trim().to_string();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let store = EnvironmentStore::from_env();
    let agents = rho_dictionary::supported_agents();
    if agents.is_empty() {
        eprintln!(
            "Error: no supported coding agent found on PATH (run `rho --agent agents scan` to see detected agents)"
        );
        std::process::exit(1);
    }

    let request = if inline_prompt.is_empty() {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            eprintln!("Usage: rho code [<prompt>]  (run without a prompt in a terminal for the prompt screen)");
            std::process::exit(1);
        }
        let dictionary = rho_dictionary::press_dictionary(&store);
        match rho_ui::run_agent_prompt(&cwd, &dictionary, &agents) {
            Ok(Some(request)) => request,
            Ok(None) => return,
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
    } else {
        let wanted = std::env::var("RHO_AGENT").ok();
        let agent = wanted
            .as_deref()
            .and_then(|id| agents.iter().find(|a| a.id == id))
            .unwrap_or(&agents[0]);
        PromptRequest {
            prompt: inline_prompt,
            agent_id: agent.id.clone(),
        }
    };

    if let Err(e) = rho_dictionary::write_dictionary(&store, &cwd) {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
    let agent = agents
        .iter()
        .find(|a| a.id == request.agent_id)
        .unwrap_or(&agents[0]);
    let prompt = rho_dictionary::build_agent_prompt(&request.prompt, rho_dictionary::DICTIONARY_FILE);
    let Some(argv) = rho_dictionary::agent_prompt_args(&agent.id, &prompt) else {
        eprintln!("Error: unsupported coding agent `{}`", agent.id);
        std::process::exit(1);
    };
    eprintln!(
        "Press dictionary written to {}; starting {}",
        cwd.join(rho_dictionary::DICTIONARY_FILE).display(),
        agent.name
    );
    match Command::new(&agent.executable)
        .args(&argv)
        .current_dir(&cwd)
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("Error: cannot run {}: {e}", agent.executable.display());
            std::process::exit(1);
        }
    }
}
