//! ACP permissions enforcement (plan §17.6, second increment).
//!
//! Stores allow/deny in `$PRESS_RHO_HOME/permissions.toml`. The first
//! increment supported only a global `[tools]` table; this increment adds
//! per-agent and per-MCP tables while keeping that file readable:
//!
//! ```toml
//! [tools]
//! build = "allow"
//! help = "allow"
//! manage-install = "allow"
//! manage-uninstall = "deny"
//! "mcp:fs:read" = "allow"
//!
//! [agents.claude.tools]
//! build = "deny"
//!
//! [mcp.fs.tools]
//! read = "deny"
//!
//! [agents.claude.mcp.fs.tools]
//! read = "allow"
//! ```
//!
//! Resolution order for `is_agent_tool_allowed(root, agent, tool)`:
//!
//! 1. `manage uninstall` is always denied (§17.2 trust boundary).
//! 2. For `mcp:<server>:<name>` with an agent: agent+MCP entry, then MCP
//!    entry, then agent entry for the full `mcp:...` string, then the
//!    global `[tools]` entry.
//! 3. For other tools with an agent: agent entry, then global entry.
//! 4. Without an agent: MCP entry (for `mcp:` tools), then global entry.
//! 5. Missing file or unlisted tool defaults to allow.
//!
//! Malformed lines and unknown sections are ignored; unknown tools default
//! to allow.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub const PERMISSIONS_FILE: &str = "permissions.toml";

/// ACP tools gated by this module.
pub const TOOL_BUILD: &str = "build";
pub const TOOL_HELP: &str = "help";
pub const TOOL_MANAGE_INSTALL: &str = "manage-install";
pub const TOOL_MANAGE_UNINSTALL: &str = "manage-uninstall";

/// ACP tools known to this module, in display order (§17.2). `mcp:*` tools
/// are dynamic per MCP server and are checked individually, not listed.
pub fn known_tools() -> [&'static str; 4] {
    [
        TOOL_BUILD,
        TOOL_HELP,
        TOOL_MANAGE_INSTALL,
        TOOL_MANAGE_UNINSTALL,
    ]
}

fn is_uninstall(tool: &str) -> bool {
    tool == TOOL_MANAGE_UNINSTALL || tool == "manage uninstall" || tool == "manage-uninstall"
}

#[derive(Debug, Default)]
struct Policy {
    global: HashMap<String, bool>,
    /// (agent, tool) -> allowed, from `[agents.<id>.tools]`.
    agents: HashMap<(String, String), bool>,
    /// (server, short) -> allowed, from `[mcp.<server>.tools]`.
    mcp: HashMap<(String, String), bool>,
    /// (agent, server, short) -> allowed.
    agent_mcp: HashMap<(String, String, String), bool>,
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "allow" | "true" | "yes" | "1" => Some(true),
        "deny" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn strip_quotes(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Split `agents.claude.tools`, `mcp.fs.tools`,
/// `agents.claude.mcp.fs.tools`, or `tools` into its parts.
/// Returns `(agent, server)`; `tools` yields `(None, None)`.
fn parse_section(header: &str) -> Option<(Option<String>, Option<String>)> {
    let inner = header.trim();
    let inner = inner.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner == "tools" {
        return Some((None, None));
    }
    let parts: Vec<&str> = inner.split('.').collect();
    match parts.as_slice() {
        ["agents", agent, "tools"] => Some((Some(strip_quotes(agent)), None)),
        ["mcp", server, "tools"] => Some((None, Some(strip_quotes(server)))),
        ["agents", agent, "mcp", server, "tools"] => {
            Some((Some(strip_quotes(agent)), Some(strip_quotes(server))))
        }
        _ => None,
    }
}

/// Split `mcp:<server>:<name>` into `(server, name)`.
/// `mcp:<server>` yields `(server, "*")` (whole-server toggle).
fn split_mcp_tool(tool: &str) -> Option<(String, String)> {
    let rest = tool.strip_prefix("mcp:")?;
    match rest.find(':') {
        Some(i) => Some((rest[..i].to_string(), rest[i + 1..].to_string())),
        None => Some((rest.to_string(), "*".to_string())),
    }
}

fn parse_policy(text: &str) -> Policy {
    let mut policy = Policy::default();
    let mut section: (Option<String>, Option<String>) = (None, None);
    let mut section_known = true;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            match parse_section(line) {
                Some(parts) => {
                    section = parts;
                    section_known = true;
                }
                None => {
                    section_known = false;
                }
            }
            continue;
        }
        if !section_known {
            continue;
        }
        let Some(eq) = line.find('=') else { continue };
        let key = strip_quotes(line[..eq].trim());
        if key.is_empty() {
            continue;
        }
        let mut value = line[eq + 1..].trim();
        if let Some(hash) = value.find('#') {
            value = value[..hash].trim();
        }
        let Some(allowed) = parse_bool(&strip_quotes(value)) else {
            continue;
        };
        match &section {
            (None, None) => {
                policy.global.insert(key, allowed);
            }
            (Some(agent), None) => {
                policy.agents.insert((agent.clone(), key), allowed);
            }
            (None, Some(server)) => {
                policy.mcp.insert((server.clone(), key), allowed);
            }
            (Some(agent), Some(server)) => {
                policy
                    .agent_mcp
                    .insert((agent.clone(), server.clone(), key), allowed);
            }
        }
    }
    policy
}

impl Policy {
    fn global(&self, tool: &str) -> Option<bool> {
        self.global.get(tool).copied()
    }
}

/// Whether `tool` may run. Missing file or unlisted tool defaults to allow,
/// except uninstall which is always denied. Test helper only.
#[cfg(test)]
pub fn is_tool_allowed(store_root: &Path, tool: &str) -> bool {
    is_agent_tool_allowed(store_root, None, tool)
}

/// Whether `tool` may run for `agent` (`None` = no agent context).
pub fn is_agent_tool_allowed(store_root: &Path, agent: Option<&str>, tool: &str) -> bool {
    if is_uninstall(tool) {
        return false;
    }
    let Ok(text) = fs::read_to_string(store_root.join(PERMISSIONS_FILE)) else {
        return true;
    };
    let policy = parse_policy(&text);
    if let Some(agent) = agent {
        if let Some((server, short)) = split_mcp_tool(tool) {
            if let Some(v) = policy
                .agent_mcp
                .get(&(agent.to_string(), server.clone(), short.clone()))
                .copied()
            {
                return v;
            }
            if short != "*" {
                if let Some(v) = policy
                    .agent_mcp
                    .get(&(agent.to_string(), server.clone(), "*".to_string()))
                    .copied()
                {
                    return v;
                }
            }
            if let Some(v) = policy.mcp.get(&(server.clone(), short.clone())).copied() {
                return v;
            }
            if short != "*" {
                if let Some(v) = policy.mcp.get(&(server.clone(), "*".to_string())).copied() {
                    return v;
                }
            }
            if let Some(v) = policy
                .agents
                .get(&(agent.to_string(), tool.to_string()))
                .copied()
            {
                return v;
            }
            return policy.global(tool).unwrap_or(true);
        }
        if let Some(v) = policy
            .agents
            .get(&(agent.to_string(), tool.to_string()))
            .copied()
        {
            return v;
        }
        return policy.global(tool).unwrap_or(true);
    }
    if let Some((server, short)) = split_mcp_tool(tool) {
        if let Some(v) = policy.mcp.get(&(server.clone(), short.clone())).copied() {
            return v;
        }
        if short != "*" {
            if let Some(v) = policy.mcp.get(&(server, "*".to_string())).copied() {
                return v;
            }
        }
    }
    policy.global(tool).unwrap_or(true)
}

/// Enforce the policy, returning the JSON-stage error on denial. Test helper only.
#[cfg(test)]
pub fn enforce(store_root: &Path, tool: &str) -> Result<(), String> {
    enforce_for_agent(store_root, None, tool)
}

/// Enforce the policy for `agent`, returning the JSON-stage error on denial.
pub fn enforce_for_agent(store_root: &Path, agent: Option<&str>, tool: &str) -> Result<(), String> {
    if is_agent_tool_allowed(store_root, agent, tool) {
        Ok(())
    } else {
        match agent {
            Some(agent) => Err(format!(
                "permission denied for agent `{agent}` tool `{tool}` (stage: permissions)"
            )),
            None => Err(format!(
                "permission denied for tool `{tool}` (stage: permissions)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rho-permissions-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_allows_except_uninstall() {
        let root = tmp_root("missing");
        assert!(is_tool_allowed(&root, TOOL_BUILD));
        assert!(is_tool_allowed(&root, "mcp:fs:read"));
        assert!(!is_tool_allowed(&root, TOOL_MANAGE_UNINSTALL));
        assert!(!is_tool_allowed(&root, "manage uninstall"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_deny_blocks_and_allow_permits() {
        let root = tmp_root("explicit");
        fs::write(
            root.join(PERMISSIONS_FILE),
            "[tools]\nbuild = \"deny\"\nhelp = \"allow\"\n",
        )
        .unwrap();
        assert!(!is_tool_allowed(&root, TOOL_BUILD));
        assert!(is_tool_allowed(&root, TOOL_HELP));
        assert!(enforce(&root, TOOL_BUILD).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_cannot_be_allowed() {
        let root = tmp_root("uninstall");
        fs::write(
            root.join(PERMISSIONS_FILE),
            "[tools]\nmanage-uninstall = \"allow\"\n",
        )
        .unwrap();
        assert!(!is_tool_allowed(&root, TOOL_MANAGE_UNINSTALL));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn malformed_lines_are_ignored() {
        let root = tmp_root("malformed");
        fs::write(
            root.join(PERMISSIONS_FILE),
            "[tools]\nthis is not kv\nbuild = \"deny\" # comment\n",
        )
        .unwrap();
        assert!(!is_tool_allowed(&root, TOOL_BUILD));
        assert!(is_tool_allowed(&root, TOOL_HELP));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn per_agent_overrides_global() {
        let root = tmp_root("agent");
        fs::write(
            root.join(PERMISSIONS_FILE),
            "[tools]\nbuild = \"allow\"\n\n[agents.claude.tools]\nbuild = \"deny\"\n",
        )
        .unwrap();
        assert!(is_agent_tool_allowed(&root, None, TOOL_BUILD));
        assert!(!is_agent_tool_allowed(&root, Some("claude"), TOOL_BUILD));
        assert!(is_agent_tool_allowed(&root, Some("codex"), TOOL_BUILD));
        assert!(enforce_for_agent(&root, Some("claude"), TOOL_BUILD).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn per_mcp_and_agent_mcp_resolution() {
        let root = tmp_root("mcp");
        fs::write(
            root.join(PERMISSIONS_FILE),
            "[tools]\n\"mcp:fs:read\" = \"allow\"\n\n[mcp.fs.tools]\nread = \"deny\"\n\n[agents.claude.mcp.fs.tools]\nread = \"allow\"\n",
        )
        .unwrap();
        // No agent: MCP table beats the global mcp: string.
        assert!(!is_agent_tool_allowed(&root, None, "mcp:fs:read"));
        // Other agent inherits the MCP deny.
        assert!(!is_agent_tool_allowed(&root, Some("codex"), "mcp:fs:read"));
        // Listed agent+MCP allow wins.
        assert!(is_agent_tool_allowed(&root, Some("claude"), "mcp:fs:read"));
        // Unlisted MCP tool still defaults to allow.
        assert!(is_agent_tool_allowed(&root, None, "mcp:fs:write"));
        let _ = fs::remove_dir_all(&root);
    }
}
