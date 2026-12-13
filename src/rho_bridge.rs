//! `rho --agent` tool dispatch (plan §17.2, §17.5, §17.6).
//!
//! Three pieces:
//! - `RhoToolRunner`: runs a native ACP tool by invoking this same `rho`
//!   binary, so the agent surface can never drift from the CLI. Arguments
//!   arrive as a JSON object; the runner maps the known keys onto CLI flags.
//! - `FilesystemMcp`: the built-in `fs` MCP server (`read` / `list`), confined
//!   to the working directory supplied at construction. It speaks the
//!   `McpBridge` trait shape locally -- no new dependency.
//! - `dispatch_line`: the JSON-lines entry point. One JSON object per line on
//!   stdin (`{"tool": ..., "arguments": {...}, "agent": ...}`), one JSON
//!   result object per line on stdout. Permission is enforced before any
//!   runner or MCP code executes, via `rho_permissions`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::rho_permissions;

/// Permission policy adapter over `permissions.toml` (plan §17.6). Denials
/// carry rho's JSON-stage wording so the ACP error matches the CLI's.
pub struct RhoPermissions {
    store_root: PathBuf,
}

impl RhoPermissions {
    pub fn new(store_root: PathBuf) -> Self {
        RhoPermissions { store_root }
    }
}

impl press_plugin::bridge::ToolPermission for RhoPermissions {
    fn allows(&self, agent: Option<&str>, tool: &str) -> Result<(), String> {
        rho_permissions::enforce_for_agent(&self.store_root, agent, tool)
    }
}

/// Native-tool runner: invokes this `rho` binary as a subprocess.
pub struct RhoToolRunner {
    /// Path to the running rho executable (`std::env::current_exe`).
    rho: PathBuf,
    /// Working directory for relative project paths in `build` arguments.
    cwd: PathBuf,
}

impl RhoToolRunner {
    pub fn new(rho: PathBuf, cwd: PathBuf) -> Self {
        RhoToolRunner { rho, cwd }
    }
}

impl press_plugin::bridge::ToolRunner for RhoToolRunner {
    fn run(&mut self, tool: &str, arguments_json: &str) -> Result<String, String> {
        let args = parse_arguments(arguments_json)?;
        let argv = tool_argv(tool, &args)?;
        let output = Command::new(&self.rho)
            .args(&argv)
            .current_dir(&self.cwd)
            .output()
            .map_err(|e| format!("cannot run `rho {tool}`: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if output.status.success() {
            if stdout.is_empty() {
                Ok("{\"ok\":true}".to_string())
            } else {
                Ok(stdout)
            }
        } else if !stdout.is_empty() {
            // rho build --json already prints a {ok:false, stage, error}
            // object on stdout/stderr; surface it unchanged.
            Err(first_json_line(&stdout).unwrap_or(stdout))
        } else {
            Err(format!("`rho {tool}` failed: {stderr}"))
        }
    }
}

/// Map one native tool + its JSON arguments onto a `rho` argv.
fn tool_argv(
    tool: &str,
    args: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<String>, String> {
    fn str_arg<'a>(
        args: &'a BTreeMap<String, serde_json::Value>,
        key: &str,
    ) -> Result<Option<&'a str>, String> {
        match args.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(format!("argument `{key}` must be a string")),
        }
    }
    match tool {
        press_plugin::bridge::TOOL_BUILD => {
            let mut argv = vec!["build".to_string(), "--json".to_string()];
            if let Some(path) = str_arg(args, "path")? {
                argv.push(path.to_string());
            }
            Ok(argv)
        }
        press_plugin::bridge::TOOL_HELP => {
            let mut argv = vec!["help".to_string()];
            if let Some(topic) = str_arg(args, "topic")? {
                argv.push(topic.to_string());
            }
            Ok(argv)
        }
        press_plugin::bridge::TOOL_MANAGE_INSTALL => {
            // Install-only (§17.2): the TUI remains the only uninstall path.
            // rho has no non-interactive `manage install` subcommand yet, so
            // this refuses cleanly instead of faking a success.
            Err(
                "`manage install` has no non-interactive CLI yet; use the rho TUI to install plugins"
                    .to_string(),
            )
        }
        press_plugin::bridge::TOOL_MANAGE_UNINSTALL => {
            // Unreachable through dispatch (always denied), kept total.
            Err("uninstall is not available to agents (stage: permissions)".to_string())
        }
        press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE => {
            let Some(name) = str_arg(args, "name")? else {
                return Err("`@press-rs-lib create` requires argument `name`".to_string());
            };
            validate_plugin_name(name)?;
            let lang = str_arg(args, "lang")?.unwrap_or("rust");
            if lang != "rust" {
                return Err(format!(
                    "unsupported plugin language `{lang}` (only `rust` is scaffolded)"
                ));
            }
            let mut argv = vec![
                "--agent".to_string(),
                "@press-rs-lib".to_string(),
                "create".to_string(),
                "--name".to_string(),
                name.to_string(),
                "--lang".to_string(),
                lang.to_string(),
            ];
            if let Some(path) = str_arg(args, "path")? {
                argv.push("--path".to_string());
                argv.push(path.to_string());
            }
            Ok(argv)
        }
        other => Err(format!("unknown ACP tool `{other}`")),
    }
}

fn first_json_line(text: &str) -> Option<String> {
    text.lines()
        .find(|l| l.trim_start().starts_with('{'))
        .map(str::to_string)
}

fn parse_arguments(arguments_json: &str) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let value: serde_json::Value =
        serde_json::from_str(arguments_json).map_err(|e| format!("invalid arguments JSON: {e}"))?;
    match value {
        serde_json::Value::Object(map) => Ok(map.into_iter().collect()),
        serde_json::Value::Null => Ok(BTreeMap::new()),
        _ => Err("arguments must be a JSON object".to_string()),
    }
}

/// Plugin names must be safe directory/file names: the scaffold writes them
/// into paths verbatim.
fn validate_plugin_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(char::is_whitespace)
        || name.contains('"')
    {
        return Err(format!("invalid plugin name `{name}`"));
    }
    Ok(())
}

/// Scaffold a minimal press-rs-lib plugin crate at `<cwd>/<name>` (plan
/// §17.3 step 1). Writes Cargo.toml, `plugin.json`, `src/lib.rs` with one
/// echo function, and a README. Refuses to overwrite an existing directory.
pub fn scaffold_plugin(name: &str, cwd: &Path) -> Result<PathBuf, String> {
    validate_plugin_name(name)?;
    let dir = cwd.join(name);
    if dir.exists() {
        return Err(format!("{} already exists", dir.display()));
    }
    let src = dir.join("src");
    fs::create_dir_all(&src).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tag_pascal = to_pascal_case(name);
    let cargo_toml = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n\n[dependencies]\npress-plugin = {{ path = \"../../press-rs-lib\" }}\n"
    );
    let lib_rs = format!(
        "//! {name} plugin, scaffolded by `rho --agent @press-rs-lib create`.\n\nuse press_plugin::{{Call, PressPlugin, PressResult, Value}};\n\nfn echo(call: &Call<'_>) -> PressResult {{\n    let text = call.str(0).unwrap_or(\"\");\n    Ok(Value::from(format!(\"{{tag_pascal}}: {{text}}\")))\n}}\n\npub fn plugin() -> PressPlugin {{\n    PressPlugin::new(\"{name}\", \"0.1.0\")\n        .executable(\"bin/{name}-plugin\")\n        .function(\"echo\", echo)\n}}\n\nfn main() -> std::io::Result<()> {{\n    press_plugin::cli(plugin)\n}}\n"
    );
    let manifest = serde_json::json!({
        "manifest_version": 1,
        "protocol": 1,
        "tag": name,
        "version": "0.1.0",
        "executable": format!("bin/{name}-plugin"),
        "functions": [{ "name": "echo", "timeout": "default" }],
    });
    let manifest_text = serde_json::to_string_pretty(&manifest).unwrap() + "\n";
    let readme = format!("# {name}\n\nScaffolded by `rho --agent @press-rs-lib create` (plan §17.3).\n\n- Build it with `rho build` from an agent-connected session.\n- `echo(text)` returns `\"{tag_pascal}: <text>\"`.\n");
    for (path, text) in [
        (dir.join("Cargo.toml"), cargo_toml.as_str()),
        (src.join("lib.rs"), lib_rs.as_str()),
        (dir.join("plugin.json"), manifest_text.as_str()),
        (dir.join("README.md"), readme.as_str()),
    ] {
        fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(dir)
}

fn to_pascal_case(name: &str) -> String {
    let mut out = String::new();
    let mut next_upper = true;
    for ch in name.chars() {
        if ch == '-' || ch == '_' || ch == ' ' {
            next_upper = true;
            continue;
        }
        if next_upper {
            out.extend(ch.to_uppercase());
            next_upper = false;
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() {
        "Plugin".to_string()
    } else {
        out
    }
}

/// Built-in `fs` MCP server (plan §17.5): `read` and `list`, confined to one
/// root directory. A path that escapes the root is an error, never a read.
pub struct FilesystemMcp {
    root: PathBuf,
}

impl FilesystemMcp {
    pub fn new(root: PathBuf) -> Self {
        FilesystemMcp { root }
    }

    fn confined(&self, path: &str) -> Result<PathBuf, String> {
        let candidate = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.root.join(path)
        };
        let relative = candidate
            .strip_prefix(&self.root)
            .map_err(|_| format!("path `{path}` escapes the MCP root {}", self.root.display()))?;
        // Reject `..` components that stay textually inside but climb out.
        if relative
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "path `{path}` escapes the MCP root {}",
                self.root.display()
            ));
        }
        Ok(candidate)
    }
}

impl press_plugin::acp::McpBridge for FilesystemMcp {
    fn tools(&self) -> Vec<String> {
        vec!["read".to_string(), "list".to_string()]
    }

    fn call(&mut self, tool: &str, arguments_json: &str) -> Result<String, String> {
        let args = parse_arguments(arguments_json)?;
        let path = match args.get("path") {
            Some(serde_json::Value::String(s)) => s.clone(),
            _ => return Err(format!("MCP tool `{tool}` requires argument `path`")),
        };
        let target = self.confined(&path)?;
        match tool {
            "read" => {
                let text = fs::read_to_string(&target)
                    .map_err(|e| format!("cannot read {}: {e}", target.display()))?;
                Ok(serde_json::json!({ "path": path, "content": text }).to_string())
            }
            "list" => {
                let mut entries: Vec<String> = fs::read_dir(&target)
                    .map_err(|e| format!("cannot list {}: {e}", target.display()))?
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect();
                entries.sort();
                Ok(serde_json::json!({ "path": path, "entries": entries }).to_string())
            }
            other => Err(format!("MCP server `fs` has no tool `{other}`")),
        }
    }
}

/// JSON-lines ACP dispatch loop (plan §17.2): reads one
/// `{"tool": ..., "arguments": {...}, "agent": ...}` object per line from
/// `input`, writes one result object per line to `output`. Blank lines are
/// skipped; EOF ends the loop. Returns the number of calls handled.
pub fn dispatch_lines<R: std::io::BufRead, W: Write>(
    hub: &mut press_plugin::bridge::BridgeHub<RhoPermissions, RhoToolRunner>,
    input: R,
    output: &mut W,
) -> usize {
    let mut handled = 0usize;
    for line in input.lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let result = dispatch_one(hub, line);
        let _ = writeln!(output, "{}", result.to_json_line());
        let _ = output.flush();
        handled += 1;
    }
    handled
}

fn dispatch_one(
    hub: &mut press_plugin::bridge::BridgeHub<RhoPermissions, RhoToolRunner>,
    line: &str,
) -> press_plugin::bridge::DispatchResult {
    use press_plugin::bridge::{DispatchResult, ToolCall};
    let value: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return DispatchResult::Error {
                tool: String::new(),
                stage: "parse".to_string(),
                message: format!("invalid tool-call JSON: {e}"),
            }
        }
    };
    let tool = value
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if tool.is_empty() {
        return DispatchResult::Error {
            tool,
            stage: "parse".to_string(),
            message: "tool call requires a `tool` name".to_string(),
        };
    }
    let arguments_json = value
        .get("arguments")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "{}".to_string());
    let mut call = ToolCall::with_arguments(tool, arguments_json);
    if let Some(agent) = value.get("agent").and_then(|v| v.as_str()) {
        call.agent = Some(agent.to_string());
    }
    hub.dispatch(&call)
}

/// Build the standard hub: rho's permissions, rho's own binary as the native
/// runner, and the built-in `fs` MCP server rooted at `cwd`.
pub fn standard_hub(
    store_root: PathBuf,
    rho: PathBuf,
    cwd: PathBuf,
) -> press_plugin::bridge::BridgeHub<RhoPermissions, RhoToolRunner> {
    use press_plugin::bridge::{BridgeHub, McpServer};
    let mut hub = BridgeHub::new(
        RhoPermissions::new(store_root),
        RhoToolRunner::new(rho, cwd.clone()),
    );
    hub.register_mcp(McpServer::new("fs", FilesystemMcp::new(cwd)));
    hub
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_argv_maps_build_help_and_create() {
        let build = tool_argv(
            press_plugin::bridge::TOOL_BUILD,
            &parse_arguments("{\"path\":\".\"}").unwrap(),
        )
        .unwrap();
        assert_eq!(build, vec!["build", "--json", "."]);

        let help = tool_argv(
            press_plugin::bridge::TOOL_HELP,
            &parse_arguments("{}").unwrap(),
        )
        .unwrap();
        assert_eq!(help, vec!["help"]);

        let create = tool_argv(
            press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
            &parse_arguments("{\"name\":\"demo\"}").unwrap(),
        )
        .unwrap();
        assert!(create.iter().any(|a| a == "create"));
        assert!(create.iter().any(|a| a == "demo"));
    }

    #[test]
    fn tool_argv_rejects_bad_create_arguments() {
        // Missing name.
        let err = tool_argv(
            press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
            &parse_arguments("{}").unwrap(),
        )
        .unwrap_err();
        assert!(err.contains("name"), "{err}");
        // Path traversal in the name.
        let err = tool_argv(
            press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
            &parse_arguments("{\"name\":\"../evil\"}").unwrap(),
        )
        .unwrap_err();
        assert!(err.contains("invalid plugin name"), "{err}");
        // Non-rust language.
        let err = tool_argv(
            press_plugin::bridge::TOOL_PRESS_RS_LIB_CREATE,
            &parse_arguments("{\"name\":\"demo\",\"lang\":\"go\"}").unwrap(),
        )
        .unwrap_err();
        assert!(err.contains("unsupported"), "{err}");
    }

    #[test]
    fn scaffold_writes_a_plugin_crate_and_refuses_overwrite() {
        let dir = std::env::temp_dir().join(format!("rho-bridge-scaffold-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let made = scaffold_plugin("my-demo", &dir).unwrap();
        assert!(made.join("Cargo.toml").exists());
        assert!(made.join("src/lib.rs").exists());
        let manifest = fs::read_to_string(made.join("plugin.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(parsed["tag"], "my-demo");
        assert_eq!(parsed["protocol"], 1);
        // Second scaffold of the same name refuses.
        assert!(scaffold_plugin("my-demo", &dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filesystem_mcp_confines_paths_to_root() {
        let dir = std::env::temp_dir().join(format!("rho-bridge-fs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hello.txt"), "hi").unwrap();
        let mut fs_mcp = FilesystemMcp::new(dir.clone());
        let out =
            press_plugin::acp::McpBridge::call(&mut fs_mcp, "read", "{\"path\":\"hello.txt\"}")
                .unwrap();
        assert!(out.contains("\"content\":\"hi\""), "{out}");
        // Escape attempts are errors, not reads.
        assert!(press_plugin::acp::McpBridge::call(
            &mut fs_mcp,
            "read",
            "{\"path\":\"../hello.txt\"}",
        )
        .is_err());
        assert!(press_plugin::acp::McpBridge::call(
            &mut fs_mcp,
            "read",
            "{\"path\":\"/etc/hostname\"}",
        )
        .is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_lines_enforces_permissions_before_running() {
        // Deny `help` globally; a help call must be Denied and the (bogus)
        // runner must never be invoked -- proven by the runner pointing at a
        // nonexistent binary yet the result still being a permissions Denied.
        let dir = std::env::temp_dir().join(format!("rho-bridge-perm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("permissions.toml"), "[tools]\nhelp = \"deny\"\n").unwrap();
        let mut hub = standard_hub(
            dir.clone(),
            PathBuf::from("/nonexistent/rho-binary"),
            dir.clone(),
        );
        let input = "{\"tool\":\"help\"}\n{\"tool\":\"manage uninstall\"}\nnot json\n";
        let mut out: Vec<u8> = Vec::new();
        let handled = dispatch_lines(&mut hub, input.as_bytes(), &mut out);
        assert_eq!(handled, 3);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].contains("\"stage\":\"permissions\""),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("\"stage\":\"permissions\""),
            "{}",
            lines[1]
        );
        assert!(lines[2].contains("\"stage\":\"parse\""), "{}", lines[2]);
        let _ = fs::remove_dir_all(&dir);
    }
}
