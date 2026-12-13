use super::*;
/// Split source into complete logical expressions. Most press expressions fit
/// on one line, while definitions and UI views may span several lines. Parentheses
/// inside strings and comments do not affect the balance.
pub fn logical_lines(source: &str) -> Vec<String> {
    let mut logical = Vec::new();
    let mut pending: Option<String> = None;
    let mut depth = 0i32;

    for raw_line in source.lines() {
        let line = raw_line.trim();
        if let Some(current) = pending.as_mut() {
            current.push('\n');
            current.push_str(line);
            depth += paren_delta(line);
            if depth <= 0 {
                logical.push(pending.take().expect("pending definition exists"));
                depth = 0;
            }
            continue;
        }

        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line_depth = paren_delta(line);
        if line_depth > 0 {
            pending = Some(line.to_string());
            depth = line_depth;
        } else {
            logical.push(line.to_string());
        }
    }

    if let Some(remaining) = pending {
        logical.push(remaining);
    }
    logical
}

/// Parentheses opened minus closed on one line, ignoring quoted text and
/// comments. This is deliberately lexical rather than a full parser because it
/// only decides where a logical expression ends.
pub(super) fn paren_delta(line: &str) -> i32 {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for byte in line.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'#' => break,
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
    }
    depth
}

