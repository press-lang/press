//! ACP (Agent Client Protocol) and MCP bridge scaffold. It defines the
//! JSON-RPC 2.0 messages a client sends and receives over stdio, plus the
//! mapping from an MCP tool call to a Press plugin function. It does not start
//! agents or run a transport. The crate has no dependencies, so JSON is
//! written by hand here and only for the envelope shapes used by this module.

/// JSON-RPC methods of the ACP subset this scaffold targets.
pub const METHOD_INITIALIZE: &str = "initialize";
pub const METHOD_SESSION_NEW: &str = "session/new";
pub const METHOD_SESSION_PROMPT: &str = "session/prompt";
pub const METHOD_SESSION_UPDATE: &str = "session/update";

/// ACP protocol version this scaffold was written against.
pub const ACP_PROTOCOL_VERSION: u32 = 1;

/// Escape `text` as a JSON string literal, including the surrounding quotes.
pub fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A JSON-RPC request or notification. `params_json` must already be valid JSON.
/// Notifications have `id == None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub id: Option<u64>,
    pub method: String,
    pub params_json: String,
}

impl Request {
    /// One line of newline-delimited JSON-RPC (ACP stdio framing).
    pub fn to_line(&self) -> String {
        let mut line = String::from("{\"jsonrpc\":\"2.0\"");
        if let Some(id) = self.id {
            line.push_str(&format!(",\"id\":{id}"));
        }
        line.push_str(&format!(
            ",\"method\":{},\"params\":{}}}",
            json_string(&self.method),
            self.params_json
        ));
        line
    }
}

/// `initialize` request advertising protocol version 1 and no client
/// capabilities yet.
pub fn initialize_request(id: u64) -> Request {
    Request {
        id: Some(id),
        method: METHOD_INITIALIZE.to_string(),
        params_json: format!("{{\"protocolVersion\":{ACP_PROTOCOL_VERSION}}}"),
    }
}

/// `session/new` request for working directory `cwd`.
pub fn session_new_request(id: u64, cwd: &str) -> Request {
    Request {
        id: Some(id),
        method: METHOD_SESSION_NEW.to_string(),
        params_json: format!("{{\"cwd\":{},\"mcpServers\":[]}}", json_string(cwd)),
    }
}

/// `session/prompt` request sending one text block to `session_id`.
pub fn session_prompt_request(id: u64, session_id: &str, text: &str) -> Request {
    Request {
        id: Some(id),
        method: METHOD_SESSION_PROMPT.to_string(),
        params_json: format!(
            "{{\"sessionId\":{},\"prompt\":[{{\"type\":\"text\",\"text\":{}}}]}}",
            json_string(session_id),
            json_string(text)
        ),
    }
}

/// Maps an MCP tool call onto a Press plugin function. A real bridge would
/// implement this on top of the plugin protocol in [`crate::protocol`].
pub trait McpBridge {
    /// Names of the MCP tools this bridge exposes.
    fn tools(&self) -> Vec<String>;
    /// Run `tool` with JSON `arguments` and return a JSON result.
    fn call(&mut self, tool: &str, arguments_json: &str) -> Result<String, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_string_escapes_controls_and_quotes() {
        assert_eq!(json_string("a\"b\\c\n\u{1}"), "\"a\\\"b\\\\c\\n\\u0001\"");
    }

    #[test]
    fn initialize_line_is_jsonrpc_with_id_and_version() {
        assert_eq!(
            initialize_request(1).to_line(),
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}"
        );
    }

    #[test]
    fn notification_has_no_id() {
        let note = Request {
            id: None,
            method: METHOD_SESSION_UPDATE.to_string(),
            params_json: "{}".to_string(),
        };
        assert_eq!(
            note.to_line(),
            "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{}}"
        );
    }

    #[test]
    fn prompt_text_is_escaped() {
        let line = session_prompt_request(3, "s1", "say \"hi\"\n").to_line();
        assert!(line.contains("\"text\":\"say \\\"hi\\\"\\n\""));
        assert!(line.contains("\"sessionId\":\"s1\""));
    }
}
