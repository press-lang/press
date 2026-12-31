use super::*;
pub fn parse_num(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let bytes = i.as_bytes();
    let mut end = pos;
    if bytes.get(end) == Some(&b'-') {
        end += 1;
    }
    let mut digits = 0usize;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
        digits += 1;
    }
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return Err("expected a number".to_string());
    }
    // Scientific notation: 6.674e-11, 1e308, 2E+3.
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let exp_start = end;
        end += 1;
        if matches!(bytes.get(end), Some(b'+' | b'-')) {
            end += 1;
        }
        let exp_digits_start = end;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == exp_digits_start {
            // `e` did not start an exponent after all (e.g. an identifier).
            end = exp_start;
        }
    }
    let n: f64 = i[pos..end]
        .parse()
        .map_err(|_| format!("invalid number `{}`", &i[pos..end]))?;
    Ok((Expr::Number(n), end))
}

pub fn parse_str(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let bytes = i.as_bytes();
    if pos >= bytes.len() || bytes[pos] != b'"' {
        return Err("expected a string in double quotes".to_string());
    }
    let mut cursor = pos + 1;
    let mut result = String::new();
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'"' => return Ok((Expr::String(result), cursor + 1)),
            b'\\' => {
                cursor += 1;
                let Some(escaped) = i[cursor..].chars().next() else {
                    return Err(
                        "string ends with a lone backslash; write `\\\\` for a literal backslash"
                            .to_string(),
                    );
                };
                match escaped {
                    'n' => result.push('\n'),
                    't' => result.push('\t'),
                    '\\' => result.push('\\'),
                    '"' => result.push('\"'),
                    _ => result.push(escaped),
                }
                cursor += escaped.len_utf8();
            }
            _ => {
                // `cursor` is a byte offset, so advance by the encoded width.
                // Advancing by one byte here used to split UTF-8 characters.
                let character = i[cursor..].chars().next().ok_or("Bad UTF-8 in string")?;
                result.push(character);
                cursor += character.len_utf8();
            }
        }
    }
    Err("unterminated string: add the closing `\"`".to_string())
}

pub(super) fn parse_bool(i: &str, pos: usize, exp: &str) -> Result<(Expr, usize), String> {
    if i[pos..].starts_with(exp) {
        Ok((Expr::Boolean(exp == "true"), pos + exp.len()))
    } else {
        Err(format!("Expected '{}'", exp))
    }
}

pub fn parse_value(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    if let Ok(p) = parse_num(i, pos) {
        return Ok(p);
    }
    if let Ok(p) = parse_str(i, pos) {
        return Ok(p);
    }
    if i[pos..].starts_with("true") {
        return parse_bool(i, pos, "true");
    }
    if i[pos..].starts_with("false") {
        return parse_bool(i, pos, "false");
    }
    if i[pos..].starts_with("null") {
        return Ok((Expr::Null, pos + 4));
    }
    // Numeric negation is handled directly by `parse_num` (e.g. "-3"). If we
    // reach here with a leading '-', the operand is not a plain number, so
    // negation of arbitrary expressions is unsupported.
    // Names may be dotted (`pygame.draw.rect`); the whole spelling is kept and
    // resolved by the codegen backend, which treats a bound head as a receiver.
    let mut end = pos;
    while end < i.len() {
        let c = match i[end..].chars().next() {
            Some(c) => c,
            None => break,
        };
        if c.is_alphanumeric() || c == '_' {
            end += c.len_utf8();
            continue;
        }
        if c == '.'
            && i[end + 1..]
                .chars()
                .next()
                .is_some_and(|n| n.is_alphanumeric() || n == '_')
        {
            end += 1;
            continue;
        }
        break;
    }
    if end > pos {
        return Ok((Expr::Variable(i[pos..end].to_string()), end));
    }
    let found = match i[pos..].chars().next() {
        Some(c) => format!("found `{c}`"),
        None => "reached end of input".to_string(),
    };
    Err(format!(
        "expected a value (number, string, name, or `(`), {found}"
    ))
}

/// Parse `update(name = expr)` or `update(a = 1, b = 2)`.
/// The old unbracketed `update name = expr` form is rejected.
pub fn parse_update(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    let after_keyword = pos + 6;
    let open = skip_ws(i, after_keyword);
    if !i[open..].starts_with('(') {
        return Err(
            "update needs parentheses, e.g. `update(x = 1)`".to_string(),
        );
    }
    let after_open = &i[open + 1..];
    let mut depth = 1usize;
    let mut close = None;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, c) in after_open.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else {
        return Err("missing closing `)` in `update()`".to_string());
    };
    let inner = &after_open[..close];
    let mut segments: Vec<&str> = Vec::new();
    let mut seg_start = 0usize;
    let mut depth = 0u32;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, c) in inner.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' | ';' if depth == 0 => {
                segments.push(&inner[seg_start..idx]);
                seg_start = idx + 1;
            }
            _ => {}
        }
    }
    segments.push(&inner[seg_start..]);
    let mut updates = Vec::new();
    for seg in segments {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let mut depth = 0u32;
        let mut in_string = false;
        let mut escaped = false;
        let mut eq_pos = None;
        for (i, c) in seg.char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_string = false;
                }
                continue;
            }
            match c {
                '"' => in_string = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                '=' if depth == 0 => {
                    eq_pos = Some(i);
                    break;
                }
                _ => {}
            }
        }
        let Some(eq_pos) = eq_pos else {
            return Err("expected `name = value` inside `update()`, e.g. `update(x = 1)`".to_string());
        };
        let name = seg[..eq_pos].trim().to_string();
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(format!("invalid variable name `{name}` in `update()`"));
        }
        let value_str = seg[eq_pos + 1..].trim();
        if value_str.is_empty() {
            return Err(format!("missing value for `{name}` in `update()`"));
        }
        let (value, _) = parse_expr(value_str, 0)?;
        updates.push(Expr::Update {
            name,
            value: Box::new(value),
        });
    }
    if updates.is_empty() {
        return Err("expected `name = value` inside `update()`, e.g. `update(x = 1)`".to_string());
    }
    let expr = if updates.len() == 1 {
        updates.pop().unwrap()
    } else {
        Expr::Block(updates)
    };
    let end = open + 1 + close + 1;
    Ok((expr, end))
}

