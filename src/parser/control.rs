use super::*;
pub fn parse_block(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    let r = &i[pos..];
    let bs = r.find('(').ok_or("expected `(` to start a block")?;
    // Find the matching ')' by tracking paren depth
    let after_open = &r[bs + 1..];
    let mut depth = 1usize;
    let mut close = 0usize;
    for (idx, c) in after_open.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = idx;
                    break;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err("missing closing `)` in this block".to_string());
    }
    let inner = &after_open[..close];
    let mut elems = Vec::new();
    let mut cur = 0;
    let len = inner.len();
    while cur < len {
        let rest = &inner[cur..].trim_start();
        if rest.is_empty() {
            break;
        }
        // `parse_expr` reports offsets relative to `rest`, so shift them back
        // into `inner` before advancing.
        let base = cur + (inner[cur..].len() - rest.len());
        let (expr, end) = parse_expr(rest, 0)?;
        elems.push(expr);
        cur = base + end;
        let after = &inner[cur..].trim_start();
        if after.is_empty() {
            break;
        }
        if !after.starts_with(",") && !after.starts_with(";") {
            return Err(format!(
                "expected `,` or `;` between expressions, found `{}`",
                after.chars().next().unwrap_or('\0')
            ));
        }
        cur += 1;
    }
    let total_end = pos + bs + 1 + close + 1;
    // `(x)` is just a grouped expression; only real sequences become blocks.
    if elems.len() == 1 {
        return Ok((elems.pop().unwrap(), total_end));
    }
    Ok((Expr::Block(elems), total_end))
}

pub fn parse_loop(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    let r = if i[pos..].starts_with("loop ") {
        &i[pos + 5..]
    } else {
        &i[pos + 4..]
    };
    // The condition is in parens: loop(cond)(body)
    // Find the first '(' which starts the condition
    let cond_start = r
        .find('(')
        .ok_or("expected `(` for the loop condition, e.g. `loop (cond) (body)`")?;
    let after_cond_open = &r[cond_start + 1..];
    // Find matching ')' for the condition
    let mut depth = 1usize;
    let mut cond_close = 0usize;
    for (idx, c) in after_cond_open.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    cond_close = idx;
                    break;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err("missing closing `)` in the loop condition".to_string());
    }
    let cond_str = after_cond_open[..cond_close].trim();
    // Conditions are full expressions: calls (`alive()`), comparisons, blocks.
    let (cond_expr, _) = parse_expr(cond_str, 0)?;
    // The body starts after the condition's closing ')'
    let body_start_in_r = cond_start + 1 + cond_close + 1;
    let body_content = &r[body_start_in_r..];
    // Skip whitespace to find the body's opening '('
    let body_trimmed = body_content.trim_start();
    let ws_len = body_content.len() - body_trimmed.len();
    if !body_trimmed.starts_with('(') {
        return Err("expected `(` to start the loop body, e.g. `loop (cond) (body)`".to_string());
    }
    let body_after_open = &body_trimmed[1..];
    let mut bdepth = 1usize;
    let mut bend = 0usize;
    for (idx, c) in body_after_open.char_indices() {
        match c {
            '(' => bdepth += 1,
            ')' => {
                bdepth -= 1;
                if bdepth == 0 {
                    bend = idx;
                    break;
                }
            }
            _ => {}
        }
    }
    if bdepth != 0 {
        return Err("missing closing `)` in the loop body".to_string());
    }
    let body = body_after_open[..bend].trim();
    // The body is a full expression: a call, a block, if/else, or a nested loop.
    let (body_expr, _) = parse_expr(body, 0)?;
    let offset = if i[pos..].starts_with("loop ") { 5 } else { 4 };
    let total = offset + body_start_in_r + ws_len + 1 + bend + 1;
    Ok((
        Expr::Loop {
            condition: Box::new(cond_expr),
            body: Box::new(body_expr),
        },
        pos + total,
    ))
}

/// Parse one parenthesized expression group: `( expr )`. Returns the inner
/// expression and the number of bytes consumed including the closing paren.
pub(super) fn parse_paren_group(s: &str) -> Result<(Expr, usize), String> {
    if !s.starts_with('(') {
        return Err("expected `(`".to_string());
    }
    let mut depth = 1usize;
    let mut close = 0usize;
    for (idx, c) in s.char_indices().skip(1) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = idx;
                    break;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err("missing closing `)` in this expression group".to_string());
    }
    let inner = s[1..close].trim();
    let (expr, _) = parse_expr(inner, 0)?;
    Ok((expr, close + 1))
}

/// Parse `try(body)(handler)`. The handler is evaluated only when the body
/// produces an error value, with `err` bound to the message.
pub fn parse_try(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    let (r, keyword_len) = if i[pos..].starts_with("try ") {
        (&i[pos + 4..], 4)
    } else {
        (&i[pos + 3..], 3)
    };
    let trimmed = r.trim_start();
    let ws = r.len() - trimmed.len();
    let (body, consumed) = parse_paren_group(trimmed)?;
    let rest = &trimmed[consumed..];
    let handler_trimmed = rest.trim_start();
    let ws2 = rest.len() - handler_trimmed.len();
    let (handler, consumed2) = parse_paren_group(handler_trimmed)?;
    Ok((
        Expr::Try {
            body: Box::new(body),
            handler: Box::new(handler),
        },
        pos + keyword_len + ws + consumed + ws2 + consumed2,
    ))
}

pub fn parse_if(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    let r = if i[pos..].starts_with("if ") {
        &i[pos + 3..]
    } else {
        &i[pos + 2..]
    };
    let keyword_len = if i[pos..].starts_with("if ") { 3 } else { 2 };
    // Condition is in parens: if(cond)(then) else (else)
    let cond_open = r
        .find('(')
        .ok_or("expected `(` for the if condition, e.g. `if (cond) (then)else(else)`")?;
    let after_cond_open = &r[cond_open + 1..];
    let mut d = 1usize;
    let mut cond_close = 0usize;
    for (idx, c) in after_cond_open.char_indices() {
        match c {
            '(' => d += 1,
            ')' => {
                d -= 1;
                if d == 0 {
                    cond_close = idx;
                    break;
                }
            }
            _ => {}
        }
    }
    if d != 0 {
        return Err("missing closing `)` in the if condition".to_string());
    }
    let c = after_cond_open[..cond_close].trim();
    // Conditions are full expressions: `if(a < b)`, `if(alive())`, `if((x, y))`.
    let (cexpr, _) = parse_expr(c, 0)?;
    // Track absolute position in `r` after the condition's ')'
    let mut rpos = cond_open + 1 + cond_close + 1;
    // Skip whitespace to find the then-branch's '('
    while rpos < r.len() && r[rpos..].starts_with(char::is_whitespace) {
        rpos += 1;
    }
    if rpos >= r.len() || !r[rpos..].starts_with('(') {
        return Err("expected `(` to start the then branch, e.g. `if (cond) (then)else(else)`".to_string());
    }
    rpos += 1; // skip '('
    let then_content = &r[rpos..];
    let mut td = 1usize;
    let mut then_close = 0usize;
    for (idx, c) in then_content.char_indices() {
        match c {
            '(' => td += 1,
            ')' => {
                td -= 1;
                if td == 0 {
                    then_close = idx;
                    break;
                }
            }
            _ => {}
        }
    }
    if td != 0 {
        return Err("missing closing `)` in the then branch".to_string());
    }
    let tb = then_content[..then_close].trim();
    let (tbody_expr, _) = parse_expr(tb, 0)?;
    rpos += then_close + 1; // skip past ')'
                            // Whitespace is allowed between the then branch and
                            // `else`: both `)else(` and `) else (` are accepted.
    while rpos < r.len() && r[rpos..].starts_with(char::is_whitespace) {
        rpos += 1;
    }
    let eb = if r[rpos..].starts_with("else") {
        rpos += 4; // skip 'else'
                   // Skip whitespace to find '('
        while rpos < r.len() && r[rpos..].starts_with(char::is_whitespace) {
            rpos += 1;
        }
        if rpos >= r.len() || !r[rpos..].starts_with('(') {
            return Err("expected `(` after `else`, e.g. `if (cond) (then)else(else)`".to_string());
        }
        rpos += 1; // skip '('
        let else_content = &r[rpos..];
        let mut ed = 1usize;
        let mut else_close = 0usize;
        for (idx, c) in else_content.char_indices() {
            match c {
                '(' => ed += 1,
                ')' => {
                    ed -= 1;
                    if ed == 0 {
                        else_close = idx;
                        break;
                    }
                }
                _ => {}
            }
        }
        if ed != 0 {
            return Err("missing closing `)` in the else branch".to_string());
        }
        let fbody = else_content[..else_close].trim();
        let (fbody_expr, _) = parse_expr(fbody, 0)?;
        rpos += else_close + 1; // skip past ')'
        Some(Box::new(fbody_expr))
    } else {
        None
    };
    Ok((
        Expr::IfCond(Box::new(cexpr), Box::new(tbody_expr), eb),
        pos + keyword_len + rpos,
    ))
}

