pub mod abi;
pub mod auto_steal;
pub mod guest_abi;
pub mod codegen;
pub mod ecosystem;
pub mod emit;
pub mod environment;
pub mod eval;
pub mod expr;
pub mod linker;
pub mod parser;
pub mod plugins;
pub mod resolve;
pub mod rho_scan;
pub mod runtime;
pub mod sha256;
pub mod types;
pub mod value;
pub mod wasm_compilers;
pub mod window_demo;
pub mod wasm_lower;
pub mod wasm_runtime;

pub use codegen::Codegen;
pub use eval::{ForeignRegistry, Interp};
pub use expr::{expr_to_string, BinOp, Environment, Expr, Function, LetBinding, Value};
pub use parser::{
    parse_block, parse_def, parse_expr, parse_if, parse_import, parse_let, parse_loop, parse_num,
    parse_return, parse_steal, parse_str, parse_update, parse_use, parse_value,
};

/// Build a `std::process::Command` that runs one registry command line
/// (`builtin_check`, install templates, frontend commands).
///
/// Unix runs the line through `sh -c`. Windows cannot: it runs a simple
/// command line directly (an argv-style split that understands single and
/// double quotes) and falls back to `cmd /C` only when shell syntax is
/// present.
pub fn shell_command(command: &str) -> std::process::Command {
    #[cfg(not(windows))]
    {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
    #[cfg(windows)]
    {
        match split_simple_command(command) {
            Some(parts) if !parts.is_empty() => {
                let mut cmd = std::process::Command::new(&parts[0]);
                cmd.args(&parts[1..]);
                cmd
            }
            _ => {
                let mut cmd = std::process::Command::new("cmd");
                cmd.arg("/C").arg(command);
                cmd
            }
        }
    }
}

/// Split a command line with no shell operators into words, honouring
/// single and double quotes. Returns `None` when the line uses shell syntax
/// (`|`, `&`, `;`, `<`, `>`, `$`, backticks, parentheses, braces, newlines).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn split_simple_command(command: &str) -> Option<Vec<String>> {
    let shell_chars = ['|', '&', ';', '<', '>', '$', '`', '(', ')', '{', '}', '\n', '\r'];
    if command.chars().any(|c| shell_chars.contains(&c)) {
        return None;
    }
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                // Single-quoted text; a doubled '' is a literal quote.
                loop {
                    match chars.next() {
                        Some('\'') => {
                            if chars.peek() == Some(&'\'') {
                                chars.next();
                                cur.push('\'');
                            } else {
                                break;
                            }
                        }
                        Some(ch) => cur.push(ch),
                        None => return None,
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => {
                            if let Some(&next) = chars.peek() {
                                if next == '"' || next == '\\' {
                                    chars.next();
                                    cur.push(next);
                                } else {
                                    cur.push('\\');
                                }
                            } else {
                                return None;
                            }
                        }
                        Some(ch) => cur.push(ch),
                        None => return None,
                    }
                }
            }
            other => {
                in_word = true;
                cur.push(other);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    // Leading `NAME=value` assignments are shell syntax.
    if words.first().is_some_and(|w| w.contains('=') && !w.starts_with('-')) {
        return None;
    }
    Some(words)
}
