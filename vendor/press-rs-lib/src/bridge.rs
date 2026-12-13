//! ACP tool dispatch over the MCP bridge (plan §17.5, §17.2).
//!
//! `rho` is the MCP hub: it discovers user-delegated MCP servers and
//! multiplexes their tools into the ACP surface as `mcp:<server>:<tool>`.
//! This module is the transport-agnostic core of that hub: it turns one ACP
//! tool call `{tool, arguments}` into either a native press tool invocation
//! or a delegated MCP call, and it refuses anything the caller's permission
//! policy denies *before* any press or MCP operation runs (§17.6).
//!
//! The bridge itself performs no I/O: native tools run through the
//! [`ToolRunner`] the host supplies (rho's own command dispatch), and MCP
//! servers run through a [`McpBridge`] implementation the host registers.
//! That keeps this crate dependency-free and lets tests drive the whole
//! dispatch with in-memory runners.

use crate::acp::McpBridge;

/// Native ACP tools rho exposes to connected agents (§17.2), in display order.
pub const TOOL_BUILD: &str = "build";
pub const TOOL_HELP: &str = "help";
pub const TOOL_MANAGE_INSTALL: &str = "manage-install";
pub const TOOL_MANAGE_UNINSTALL: &str = "manage-uninstall";
pub const TOOL_PRESS_RS_LIB_CREATE: &str = "@press-rs-lib create";

/// Native tools, in display order. `mcp:*` tools are dynamic per server.
pub const NATIVE_TOOLS: [&str; 5] = [
    TOOL_BUILD,
    TOOL_HELP,
    TOOL_MANAGE_INSTALL,
    TOOL_MANAGE_UNINSTALL,
    TOOL_PRESS_RS_LIB_CREATE,
];

/// Permission decision for one tool call, supplied by the host (rho's
/// `permissions.toml` policy for native tools, the per-MCP tables for
/// delegated tools). `Ok(())` allows the call; `Err(reason)` denies it and
/// the reason is carried into the denial unchanged.
pub trait ToolPermission {
    fn allows(&self, agent: Option<&str>, tool: &str) -> Result<(), String>;
}

/// Runs one native press tool with JSON `arguments` and returns a JSON
/// result. rho implements this by dispatching to its own `build` / `help` /
/// `manage` commands; tests implement it in memory.
pub trait ToolRunner {
    fn run(&mut self, tool: &str, arguments_json: &str) -> Result<String, String>;
}

/// A registered MCP server behind the hub: its name plus the bridge that
/// speaks to it.
pub struct McpServer {
    pub name: String,
    pub bridge: Box<dyn McpBridge>,
}

impl McpServer {
    pub fn new(name: impl Into<String>, bridge: impl McpBridge + 'static) -> Self {
        McpServer {
            name: name.into(),
            bridge: Box::new(bridge),
        }
    }
}

/// One ACP tool call: the tool name, optional JSON arguments, and the agent
/// making the call (`None` for an unidentified caller).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub tool: String,
    pub arguments_json: String,
    pub agent: Option<String>,
}

impl ToolCall {
    pub fn new(tool: impl Into<String>) -> Self {
        ToolCall {
            tool: tool.into(),
            arguments_json: "{}".to_string(),
            agent: None,
        }
    }

    pub fn with_arguments(tool: impl Into<String>, arguments_json: impl Into<String>) -> Self {
        ToolCall {
            tool: tool.into(),
            arguments_json: arguments_json.into(),
            agent: None,
        }
    }

    pub fn as_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }
}

/// Outcome of a dispatched call: a JSON result, or a JSON error carrying the
/// `stage` rho's error contract uses (`permissions`, `capability`,
/// `unknown-tool`, `mcp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchResult {
    Ok {
        tool: String,
        result_json: String,
    },
    Denied {
        tool: String,
        reason: String,
    },
    Error {
        tool: String,
        stage: String,
        message: String,
    },
}

impl DispatchResult {
    /// Render as a single JSON line matching rho's `{ok, ...}` shapes.
    pub fn to_json_line(&self) -> String {
        match self {
            DispatchResult::Ok { tool, result_json } => {
                format!(
                    "{{\"ok\":true,\"tool\":{},\"result\":{}}}",
                    crate::acp::json_string(tool),
                    result_json
                )
            }
            DispatchResult::Denied { tool, reason } => {
                format!(
                    "{{\"ok\":false,\"tool\":{},\"stage\":\"permissions\",\"error\":{}}}",
                    crate::acp::json_string(tool),
                    crate::acp::json_string(reason)
                )
            }
            DispatchResult::Error {
                tool,
                stage,
                message,
            } => format!(
                "{{\"ok\":false,\"tool\":{},\"stage\":{},\"error\":{}}}",
                crate::acp::json_string(tool),
                crate::acp::json_string(stage),
                crate::acp::json_string(message)
            ),
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, DispatchResult::Ok { .. })
    }
}

/// The hub: native runner, permission policy, and registered MCP servers.
pub struct BridgeHub<P: ToolPermission, R: ToolRunner> {
    permissions: P,
    runner: R,
    servers: Vec<McpServer>,
}

impl<P: ToolPermission, R: ToolRunner> BridgeHub<P, R> {
    pub fn new(permissions: P, runner: R) -> Self {
        BridgeHub {
            permissions,
            runner,
            servers: Vec::new(),
        }
    }

    /// Register one MCP server reachable as `mcp:<name>:<tool>`.
    pub fn register_mcp(&mut self, server: McpServer) {
        self.servers.push(server);
    }

    /// Every tool this hub advertises: the native set, then each registered
    /// MCP server's tools as `mcp:<server>:<tool>`.
    pub fn advertised_tools(&self) -> Vec<String> {
        let mut tools: Vec<String> = NATIVE_TOOLS.iter().map(|t| t.to_string()).collect();
        for server in &self.servers {
            for name in server.bridge.tools() {
                tools.push(format!("mcp:{}:{}", server.name, name));
            }
        }
        tools
    }

    /// Dispatch one call. Permission is checked first; a denied call never
    /// reaches the runner or an MCP server.
    pub fn dispatch(&mut self, call: &ToolCall) -> DispatchResult {
        let tool = call.tool.as_str();
        if let Err(reason) = self.permissions.allows(call.agent.as_deref(), tool) {
            return DispatchResult::Denied {
                tool: tool.to_string(),
                reason,
            };
        }
        match split_mcp_tool(tool) {
            Some((server_name, short)) => self.dispatch_mcp(tool, server_name, short, call),
            None => {
                if !NATIVE_TOOLS.contains(&tool) {
                    return DispatchResult::Error {
                        tool: tool.to_string(),
                        stage: "unknown-tool".to_string(),
                        message: format!("unknown ACP tool `{tool}`"),
                    };
                }
                match self.runner.run(tool, &call.arguments_json) {
                    Ok(result_json) => DispatchResult::Ok {
                        tool: tool.to_string(),
                        result_json,
                    },
                    Err(message) => DispatchResult::Error {
                        tool: tool.to_string(),
                        stage: "tool".to_string(),
                        message,
                    },
                }
            }
        }
    }

    fn dispatch_mcp(
        &mut self,
        tool: &str,
        server_name: &str,
        short: &str,
        call: &ToolCall,
    ) -> DispatchResult {
        let Some(server) = self.servers.iter_mut().find(|s| s.name == server_name) else {
            return DispatchResult::Error {
                tool: tool.to_string(),
                stage: "mcp".to_string(),
                message: format!("no MCP server `{server_name}` is registered with rho"),
            };
        };
        if !server.bridge.tools().iter().any(|t| t == short) {
            return DispatchResult::Error {
                tool: tool.to_string(),
                stage: "mcp".to_string(),
                message: format!("MCP server `{server_name}` has no tool `{short}`"),
            };
        }
        match server.bridge.call(short, &call.arguments_json) {
            Ok(result_json) => DispatchResult::Ok {
                tool: tool.to_string(),
                result_json,
            },
            Err(message) => DispatchResult::Error {
                tool: tool.to_string(),
                stage: "mcp".to_string(),
                message,
            },
        }
    }
}

/// Split `mcp:<server>:<name>` into `(server, name)`; anything else is a
/// native tool and yields `None`.
pub fn split_mcp_tool(tool: &str) -> Option<(&str, &str)> {
    let rest = tool.strip_prefix("mcp:")?;
    let colon = rest.find(':')?;
    Some((&rest[..colon], &rest[colon + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AllowAll;
    impl ToolPermission for AllowAll {
        fn allows(&self, _agent: Option<&str>, _tool: &str) -> Result<(), String> {
            Ok(())
        }
    }

    struct DenyBuild;
    impl ToolPermission for DenyBuild {
        fn allows(&self, agent: Option<&str>, tool: &str) -> Result<(), String> {
            if tool == TOOL_BUILD {
                let who = agent.unwrap_or("?");
                Err(format!(
                    "permission denied for agent `{who}` tool `{tool}` (stage: permissions)"
                ))
            } else {
                Ok(())
            }
        }
    }

    struct EchoRunner {
        calls: Vec<(String, String)>,
    }
    impl ToolRunner for EchoRunner {
        fn run(&mut self, tool: &str, arguments_json: &str) -> Result<String, String> {
            self.calls
                .push((tool.to_string(), arguments_json.to_string()));
            Ok(format!(
                "{{\"ran\":{},\"args\":{}}}",
                crate::acp::json_string(tool),
                arguments_json
            ))
        }
    }

    struct FakeFs;
    impl McpBridge for FakeFs {
        fn tools(&self) -> Vec<String> {
            vec!["read".to_string(), "list".to_string()]
        }
        fn call(&mut self, tool: &str, arguments_json: &str) -> Result<String, String> {
            if tool == "read" {
                Ok(format!(
                    "{{\"path\":\"/etc/hostname\",\"args\":{arguments_json}}}"
                ))
            } else {
                Err(format!("no such MCP tool `{tool}`"))
            }
        }
    }

    #[test]
    fn native_tool_dispatches_to_runner() {
        let mut hub = BridgeHub::new(AllowAll, EchoRunner { calls: Vec::new() });
        let out = hub.dispatch(&ToolCall::with_arguments("build", "{\"path\":\".\"}"));
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(hub.runner.calls.len(), 1);
        assert_eq!(hub.runner.calls[0].0, "build");
        let line = out.to_json_line();
        assert!(line.contains("\"ok\":true"), "{line}");
        assert!(line.contains("\"tool\":\"build\""), "{line}");
    }

    #[test]
    fn denied_tool_never_reaches_runner() {
        let mut hub = BridgeHub::new(DenyBuild, EchoRunner { calls: Vec::new() });
        let out = hub.dispatch(&ToolCall::new("build").as_agent("claude"));
        match &out {
            DispatchResult::Denied { tool, reason } => {
                assert_eq!(tool, "build");
                assert!(reason.contains("permissions"), "{reason}");
            }
            other => panic!("expected Denied, got {other:?}"),
        }
        assert!(hub.runner.calls.is_empty(), "denied call must not run");
        assert!(out.to_json_line().contains("\"stage\":\"permissions\""));
    }

    #[test]
    fn mcp_tool_routes_to_registered_server() {
        let mut hub = BridgeHub::new(AllowAll, EchoRunner { calls: Vec::new() });
        hub.register_mcp(McpServer::new("fs", FakeFs));
        let out = hub.dispatch(&ToolCall::with_arguments(
            "mcp:fs:read",
            "{\"path\":\"/etc/hostname\"}",
        ));
        assert!(out.is_ok(), "{out:?}");
        assert!(hub.advertised_tools().contains(&"mcp:fs:read".to_string()));
        assert!(hub.advertised_tools().contains(&"mcp:fs:list".to_string()));
    }

    #[test]
    fn unknown_mcp_server_and_tool_are_errors() {
        let mut hub = BridgeHub::new(AllowAll, EchoRunner { calls: Vec::new() });
        hub.register_mcp(McpServer::new("fs", FakeFs));
        let missing_server = hub.dispatch(&ToolCall::new("mcp:db:query"));
        assert!(matches!(
            missing_server,
            DispatchResult::Error { ref stage, .. } if stage == "mcp"
        ));
        let missing_tool = hub.dispatch(&ToolCall::new("mcp:fs:delete"));
        assert!(matches!(
            missing_tool,
            DispatchResult::Error { ref stage, .. } if stage == "mcp"
        ));
    }

    #[test]
    fn unknown_native_tool_is_an_error() {
        let mut hub = BridgeHub::new(AllowAll, EchoRunner { calls: Vec::new() });
        let out = hub.dispatch(&ToolCall::new("frobnicate"));
        assert!(matches!(
            out,
            DispatchResult::Error { ref stage, .. } if stage == "unknown-tool"
        ));
    }

    #[test]
    fn split_mcp_tool_parses_server_and_name() {
        assert_eq!(split_mcp_tool("mcp:fs:read"), Some(("fs", "read")));
        assert_eq!(split_mcp_tool("build"), None);
        assert_eq!(split_mcp_tool("mcp:fs"), None);
    }
}
