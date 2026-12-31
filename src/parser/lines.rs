
/// Split source into complete logical expressions. Most press expressions fit
/// on one line, while definitions and UI views may span several lines. Parentheses
/// inside strings and comments do not affect the balance.
pub fn logical_lines(source: &str) -> Vec<String> {
    logical_lines_with_starts(source)
        .into_iter()
        .map(|(_, line)| line)
        .collect()
}

/// Like [`logical_lines`], but keeps the 1-based line number where each
/// logical expression starts so parse errors can name the source location.
pub fn logical_lines_with_starts(source: &str) -> Vec<(usize, String)> {
    let mut logical = Vec::new();
    let mut pending: Option<(usize, String)> = None;
    let mut depth = 0i32;

    for (index, raw_line) in source.lines().enumerate() {
        let line_no = index + 1;
        let line = strip_line_comment(raw_line).trim();
        if let Some((start, current)) = pending.as_mut() {
            // Blank lines and comment-only lines inside a continued expression
            // are ignored, so comments can appear anywhere in a function body.
            if line.is_empty() {
                continue;
            }
            current.push('\n');
            current.push_str(line);
            depth += paren_delta(line);
            if depth <= 0 {
                logical.push((*start, pending.take().expect("pending definition exists").1));
                depth = 0;
            }
            continue;
        }

        if line.is_empty() {
            continue;
        }
        let line_depth = paren_delta(line);
        if line_depth > 0 {
            pending = Some((line_no, line.to_string()));
            depth = line_depth;
        } else {
            logical.push((line_no, line.to_string()));
        }
    }

    if let Some((start, remaining)) = pending {
        logical.push((start, remaining));
    }
    logical
}

/// Turn a bare parser message into a located error: the line number is
/// followed by the source text, so the mistake is easy to find.
pub fn format_parse_error(line_no: usize, source: &str, message: &str) -> String {
    let mut out = format!("parse error at line {line_no}: {message}");
    for (offset, text) in source.lines().enumerate() {
        out.push_str(&format!("\n  {} | {}", line_no + offset, text.trim()));
    }
    out
}

/// Remove a `#` comment from one source line, keeping `#` inside quoted
/// strings. Returns the part of the line before the comment.
pub fn strip_line_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, byte) in line.bytes().enumerate() {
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
            b'#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Replace every `#` comment with spaces so byte offsets stay unchanged.
/// Comments inside quoted strings are kept. Used by direct parser entry points
/// so comments are accepted wherever whitespace or a newline is accepted.
pub fn sanitize_comments(source: &str) -> std::borrow::Cow<'_, str> {
    if !source.contains('#') {
        return std::borrow::Cow::Borrowed(source);
    }
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let mut in_string = false;
    let mut escaped = false;
    let mut in_comment = false;
    for (idx, byte) in bytes.iter().copied().enumerate() {
        if in_comment {
            if byte == b'\n' || byte == b'\r' {
                in_comment = false;
            } else {
                out[idx] = b' ';
            }
            continue;
        }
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
            b'#' => {
                out[idx] = b' ';
                in_comment = true;
            }
            _ => {}
        }
    }
    match String::from_utf8(out) {
        Ok(text) => std::borrow::Cow::Owned(text),
        Err(_) => std::borrow::Cow::Borrowed(source),
    }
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

