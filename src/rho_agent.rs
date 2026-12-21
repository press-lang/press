//! Agent detection for `rho --agent` (ACP first steps). It looks for known
//! coding agents on `PATH` and in their well-known config directories, then
//! records the result as `agents.json` under the store root. Nothing here
//! starts an agent or talks to one.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const AGENTS_FILE: &str = "agents.json";
pub const AGENTS_SCHEMA: u32 = 1;

struct KnownAgent {
    id: &'static str,
    name: &'static str,
    /// Executable names to look for on `PATH`, in preference order.
    binaries: &'static [&'static str],
    /// Config directory relative to the home directory.
    config_dir: &'static str,
}

/// Coding agents that speak both MCP (Model Context Protocol) and ACP (Agent
/// Client Protocol). Agents that support only one of the two are not listed.
/// An agent is detected when one of its binaries is on `PATH` or its config
/// directory exists.
const KNOWN_AGENTS: &[KnownAgent] = &[
    KnownAgent {
        id: "claude",
        name: "Claude Code",
        binaries: &["claude"],
        config_dir: ".claude",
    },
    KnownAgent {
        id: "codex",
        name: "Codex CLI",
        binaries: &["codex"],
        config_dir: ".codex",
    },
    KnownAgent {
        id: "cursor",
        name: "Cursor",
        binaries: &["cursor-agent", "cursor"],
        config_dir: ".cursor",
    },
    KnownAgent {
        id: "cline",
        name: "Cline",
        binaries: &["cline"],
        config_dir: ".cline",
    },
    KnownAgent {
        id: "gemini",
        name: "Gemini CLI",
        binaries: &["gemini"],
        config_dir: ".gemini",
    },
    KnownAgent {
        id: "opencode",
        name: "opencode",
        binaries: &["opencode"],
        config_dir: ".config/opencode",
    },
    KnownAgent {
        id: "qwen",
        name: "Qwen Code",
        binaries: &["qwen"],
        config_dir: ".qwen",
    },
    KnownAgent {
        id: "kilo",
        name: "Kilo Code",
        binaries: &["kilo"],
        config_dir: ".kilo",
    },
    KnownAgent {
        id: "kiro",
        name: "Kiro CLI",
        binaries: &["kiro-cli", "kiro"],
        config_dir: ".kiro",
    },
    KnownAgent {
        id: "copilot",
        name: "GitHub Copilot CLI",
        binaries: &["copilot"],
        config_dir: ".copilot",
    },
    KnownAgent {
        id: "droid",
        name: "Factory Droid",
        binaries: &["droid"],
        config_dir: ".factory",
    },
    KnownAgent {
        id: "kimi",
        name: "Kimi CLI",
        binaries: &["kimi"],
        config_dir: ".kimi-code",
    },
    KnownAgent {
        id: "vibe",
        name: "Mistral Vibe",
        binaries: &["vibe"],
        config_dir: ".vibe",
    },
    KnownAgent {
        id: "crush",
        name: "Crush",
        binaries: &["crush"],
        config_dir: ".config/crush",
    },
    KnownAgent {
        id: "goose",
        name: "Goose",
        binaries: &["goose"],
        config_dir: ".config/goose",
    },
    KnownAgent {
        id: "amp",
        name: "Amp",
        binaries: &["amp"],
        config_dir: ".config/amp",
    },
    KnownAgent {
        id: "auggie",
        name: "Auggie CLI",
        binaries: &["auggie"],
        config_dir: ".augment",
    },
    KnownAgent {
        id: "devin",
        name: "Devin CLI",
        binaries: &["devin"],
        config_dir: ".config/devin",
    },
    KnownAgent {
        id: "grok",
        name: "Grok Build",
        binaries: &["grok"],
        config_dir: ".grok",
    },
    KnownAgent {
        id: "agy",
        name: "Google Antigravity",
        binaries: &["agy"],
        config_dir: ".antigravity",
    },
    KnownAgent {
        id: "junie",
        name: "Junie",
        binaries: &["junie"],
        config_dir: ".junie",
    },
    KnownAgent {
        id: "pi",
        name: "Pi",
        binaries: &["pi"],
        config_dir: ".pi",
    },
    KnownAgent {
        id: "openclaw",
        name: "OpenClaw",
        binaries: &["openclaw"],
        config_dir: ".openclaw",
    },
    KnownAgent {
        id: "nanocoder",
        name: "Nanocoder",
        binaries: &["nanocoder"],
        config_dir: ".config/nanocoder",
    },
    KnownAgent {
        id: "blackbox",
        name: "Blackbox CLI",
        binaries: &["blackbox"],
        config_dir: ".blackbox",
    },
    KnownAgent {
        id: "qoder",
        name: "Qoder CLI",
        binaries: &["qodercli", "qoder"],
        config_dir: ".qoder",
    },
    KnownAgent {
        id: "codebuddy",
        name: "Codebuddy Code",
        binaries: &["codebuddy"],
        config_dir: ".codebuddy",
    },
    KnownAgent {
        id: "trae",
        name: "Trae",
        binaries: &["traecli"],
        config_dir: ".trae",
    },
    KnownAgent {
        id: "iflow",
        name: "iFlow",
        binaries: &["iflow"],
        config_dir: ".iflow",
    },
    KnownAgent {
        id: "stakpak",
        name: "Stakpak",
        binaries: &["stakpak"],
        config_dir: ".stakpak",
    },
    KnownAgent {
        id: "vtcode",
        name: "VT Code",
        binaries: &["vtcode"],
        config_dir: ".vtcode",
    },
    KnownAgent {
        id: "openhands",
        name: "OpenHands",
        binaries: &["openhands"],
        config_dir: ".openhands",
    },
    KnownAgent {
        id: "hermes",
        name: "Hermes Agent",
        binaries: &["hermes"],
        config_dir: ".hermes",
    },
    KnownAgent {
        id: "zeroclaw",
        name: "ZeroClaw",
        binaries: &["zeroclaw"],
        config_dir: ".zeroclaw",
    },
    KnownAgent {
        id: "pool",
        name: "Poolside",
        binaries: &["pool"],
        config_dir: ".poolside",
    },
    KnownAgent {
        id: "cortex",
        name: "Cortex Code",
        binaries: &["cortex"],
        config_dir: ".snowflake",
    },
    KnownAgent {
        id: "autohand",
        name: "Autohand Code",
        binaries: &["autohand"],
        config_dir: ".autohand",
    },
    KnownAgent {
        id: "deepagents",
        name: "DeepAgents",
        binaries: &["deepagents-acp"],
        config_dir: ".deepagents",
    },
    KnownAgent {
        id: "fast-agent",
        name: "fast-agent",
        binaries: &["fast-agent-acp"],
        config_dir: ".fast-agent",
    },
    KnownAgent {
        id: "ante",
        name: "Ante",
        binaries: &["ante"],
        config_dir: ".ante",
    },
    KnownAgent {
        id: "mcode",
        name: "MCode",
        binaries: &["mcode"],
        config_dir: ".mcode",
    },
    KnownAgent {
        id: "octomind",
        name: "Octomind",
        binaries: &["octomind"],
        config_dir: ".octomind",
    },
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEntry {
    pub id: String,
    pub name: String,
    /// Executable found on `PATH`.
    pub executable: Option<PathBuf>,
    /// Existing config directory under the home directory.
    pub config_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIndex {
    pub schema: u32,
    pub agents: Vec<AgentEntry>,
}

/// Find the first executable called `name` in the `PATH`-style list.
pub fn find_executable(name: &str, path_var: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Detect known agents. Only agents with an executable or a config directory
/// are returned, in the order of `KNOWN_AGENTS`.
pub fn scan(path_var: &OsStr, home: &Path) -> Vec<AgentEntry> {
    KNOWN_AGENTS
        .iter()
        .filter_map(|agent| {
            let executable = agent
                .binaries
                .iter()
                .find_map(|binary| find_executable(binary, path_var));
            let config = home.join(agent.config_dir);
            let config_dir = config.is_dir().then_some(config);
            (executable.is_some() || config_dir.is_some()).then(|| AgentEntry {
                id: agent.id.to_string(),
                name: agent.name.to_string(),
                executable,
                config_dir,
            })
        })
        .collect()
}

/// Scan the real `PATH` and the `HOME` directory.
pub fn scan_environment() -> Vec<AgentEntry> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    scan(&path_var, &home)
}

/// Write `agents.json` under `root` through a temporary file, so a reader
/// never sees a half-written index.
pub fn write_index(root: &Path, agents: &[AgentEntry]) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let index = AgentIndex {
        schema: AGENTS_SCHEMA,
        agents: agents.to_vec(),
    };
    let body = serde_json::to_string_pretty(&index)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let path = root.join(AGENTS_FILE);
    let tmp = root.join(format!("{AGENTS_FILE}.tmp"));
    fs::write(&tmp, body + "\n")?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Read `agents.json` from `root`. A missing file is `NotFound`.
pub fn read_index(root: &Path) -> io::Result<AgentIndex> {
    let text = fs::read_to_string(root.join(AGENTS_FILE))?;
    let index: AgentIndex =
        serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if index.schema != AGENTS_SCHEMA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported agents.json schema {}", index.schema),
        ));
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rho-agent-test-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scan_finds_executable_and_config_dir() {
        let base = temp_dir("scan");
        let bin = base.join("bin");
        let home = base.join("home");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        let claude = bin.join("claude");
        fs::write(&claude, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_var = bin.clone().into_os_string();

        let agents = scan(&path_var, &home);
        let ids: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["claude", "codex"]);
        assert_eq!(agents[0].executable.as_deref(), Some(claude.as_path()));
        assert!(agents[0].config_dir.is_none());
        assert!(agents[1].executable.is_none());
        assert_eq!(
            agents[1].config_dir.as_deref(),
            Some(home.join(".codex").as_path())
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn non_executable_file_is_ignored() {
        let base = temp_dir("noexec");
        fs::write(base.join("gemini"), "data").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(base.join("gemini"), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let found = find_executable("gemini", &base.clone().into_os_string());
        assert!(found.is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn known_agents_cover_mcp_and_acp_agents() {
        // Only agents that support both MCP and ACP are listed.
        let ids: Vec<&str> = KNOWN_AGENTS.iter().map(|a| a.id).collect();
        for want in [
            "claude", "codex", "cursor", "cline", "gemini", "opencode", "qwen", "kilo", "kiro",
            "copilot", "droid", "kimi", "vibe", "crush", "goose", "amp", "auggie", "devin", "grok",
            "agy", "junie", "pi", "openclaw", "nanocoder", "blackbox", "qoder", "codebuddy", "trae",
            "iflow", "stakpak", "vtcode", "openhands", "hermes", "zeroclaw", "pool", "cortex",
            "autohand", "deepagents", "fast-agent", "ante", "mcode", "octomind",
        ] {
            assert!(
                ids.contains(&want),
                "missing MCP+ACP agent `{want}` in KNOWN_AGENTS"
            );
        }
        assert_eq!(KNOWN_AGENTS.len(), 42);
        for unwanted in ["aider", "corust"] {
            assert!(
                !ids.contains(&unwanted),
                "agent `{unwanted}` does not support both MCP and ACP"
            );
        }
    }

    #[test]
    fn scan_uses_the_first_binary_found() {
        let base = temp_dir("altbin");
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let path_var = base.clone().into_os_string();
        for (name, id) in [("cursor-agent", "cursor"), ("kiro-cli", "kiro")] {
            let file = base.join(name);
            fs::write(&file, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let agents = scan(&path_var, &home);
            let entry = agents.iter().find(|a| a.id == id).unwrap();
            assert_eq!(entry.executable.as_deref(), Some(file.as_path()));
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn index_round_trips_and_rejects_unknown_schema() {
        let root = temp_dir("index");
        let agents = vec![AgentEntry {
            id: "cline".into(),
            name: "Cline".into(),
            executable: Some(PathBuf::from("/usr/bin/cline")),
            config_dir: None,
        }];
        let path = write_index(&root, &agents).unwrap();
        assert!(path.ends_with(AGENTS_FILE));
        assert!(!root.join(format!("{AGENTS_FILE}.tmp")).exists());
        assert_eq!(read_index(&root).unwrap().agents, agents);

        fs::write(root.join(AGENTS_FILE), r#"{"schema":99,"agents":[]}"#).unwrap();
        assert_eq!(
            read_index(&root).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let _ = fs::remove_dir_all(&root);
    }
}
