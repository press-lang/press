use std::fmt;

use crate::protocol::PROTOCOL_VERSION;

/// A Press value as seen by a plugin. Arrays, foreign handles and cells have no
/// wire form: the host refuses to send them and reports a Press error.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    /// A Press error value. Returning one from a function reports a Press error.
    Error(String),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}

impl From<f64> for Value {
    fn from(n: f64) -> Self {
        Value::Number(n)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::String(s.to_string())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::String(s)
    }
}

/// A plugin-side failure. It becomes a Press error value at the call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    message: String,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::new(s)
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::new(s)
    }
}

pub type PressResult = Result<Value, Error>;

/// How long the host waits for one call of a function before it treats the
/// plugin as hung. See `PROTOCOL.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeout {
    /// Killed after the host's idle deadline (10 s unless `PRESS_PLUGIN_TIMEOUT_MS`
    /// says otherwise). The deadline resets on every frame, so a plugin that is
    /// talking to the host is never cut off.
    Default,
    /// No deadline. For functions that block for the lifetime of a program, such
    /// as a UI event loop.
    None,
}

impl Timeout {
    /// The manifest spelling of this timeout.
    pub fn as_str(self) -> &'static str {
        match self {
            Timeout::Default => "default",
            Timeout::None => "none",
        }
    }

    pub fn parse(value: &str) -> Option<Timeout> {
        match value {
            "default" => Some(Timeout::Default),
            "none" => Some(Timeout::None),
            _ => None,
        }
    }
}

/// One exported function as it appears in a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSpec {
    pub name: String,
    pub timeout: Timeout,
}

/// The declarative half of a plugin: what `rho plugin install` validates and
/// what `rho build` pins. Produced from the same builder that serves calls, so
/// the manifest and the binary agree by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub tag: String,
    pub version: String,
    pub executable: String,
    pub functions: Vec<FunctionSpec>,
}

impl Manifest {
    /// JSON text of the manifest, in the layout `PROTOCOL.md` describes.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n");
        out.push_str("  \"manifest_version\": 1,\n");
        out.push_str(&format!("  \"protocol\": {},\n", PROTOCOL_VERSION));
        out.push_str(&format!("  \"tag\": \"{}\",\n", escape(&self.tag)));
        out.push_str(&format!("  \"version\": \"{}\",\n", escape(&self.version)));
        out.push_str(&format!(
            "  \"executable\": \"{}\",\n",
            escape(&self.executable)
        ));
        out.push_str("  \"functions\": [\n");
        for (i, f) in self.functions.iter().enumerate() {
            out.push_str(&format!(
                "    {{ \"name\": \"{}\", \"timeout\": \"{}\" }}{}\n",
                escape(&f.name),
                f.timeout.as_str(),
                if i + 1 == self.functions.len() {
                    ""
                } else {
                    ","
                }
            ));
        }
        out.push_str("  ]\n}\n");
        out
    }
}

fn escape(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}
