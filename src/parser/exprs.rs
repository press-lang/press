use super::*;
pub fn parse_let(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    let r = if i[pos..].starts_with("let ") {
        &i[pos + 4..]
    } else {
        &i[pos + 3..]
    };
    let bs = r.find('(').ok_or("expected `(` after `let`, e.g. `let( x = 1; x )`")?;
    // Find the matching ')' by tracking paren depth. Braces/brackets nest
    // inside expressions (object literals, arrays) and do not close the
    // `let(...)` group.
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
        return Err("missing closing `)` in `let()`".to_string());
    }
    let inner = &after_open[..close];
    let prefix_len = if i[pos..].starts_with("let ") { 4 } else { 3 };
    let mut end = pos + prefix_len + bs + 1 + close + 1;
    // Double-bracket form: `let(bindings)(body)`. The second bracket holds
    // the body, so every segment in the first bracket is a binding.
    let second = skip_ws(i, end);
    let mut second_body: Option<Expr> = None;
    if second < i.len() && i.as_bytes()[second] == b'(' {
        let body_open = &i[second + 1..];
        let mut d = 1usize;
        let mut body_close = None;
        for (idx, c) in body_open.char_indices() {
            match c {
                '(' => d += 1,
                ')' => {
                    d -= 1;
                    if d == 0 {
                        body_close = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(body_close) = body_close else {
            return Err("missing closing `)` in `let(...)(...)`".to_string());
        };
        let body_str = body_open[..body_close].trim();
        let (body_expr, _) = parse_expr(body_str, 0)?;
        second_body = Some(body_expr);
        end = second + 1 + body_close + 1;
    }
    // Split `inner` into top-level segments on `;` and `,`, but only when not
    // inside `()`, `[]`, `{}` or a string, so object/map literals like
    // `{ "a": 1, "b": 2 }` keep their commas.
    let mut segments: Vec<&str> = Vec::new();
    let mut seg_start = 0usize;
    let mut depth: u32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    let chars: Vec<char> = inner.chars().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        let c = chars[idx];
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else {
            match c {
                '"' => in_string = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ';' | ',' if depth == 0 => {
                    segments.push(&inner[seg_start..idx]);
                    seg_start = idx + 1;
                }
                _ => {}
            }
        }
        idx += 1;
    }
    segments.push(&inner[seg_start..]);
    // `let( bindings )` with no body is a statement form: at top level it
    // binds the names for the following statements. Inside other expressions
    // it yields null.
    let (body_expr, binding_segments) = if let Some(body) = second_body {
        (body, &segments[..])
    } else if segments.len() < 2 {
        (Expr::Null, &segments[..])
    } else {
        let body_str = segments.last().unwrap().trim();
        let (body_expr, _) = parse_expr(body_str, 0)?;
        (body_expr, &segments[..segments.len() - 1])
    };
    let mut bindings = Vec::new();
    for seg in binding_segments.iter() {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        // Find the first top-level `=`, so object/map literal values like
        // `{ "a": 1, "b": 2 }` keep their commas.
        let mut depth: u32 = 0;
        let mut in_string = false;
        let mut escaped = false;
        let mut eq_pos: Option<usize> = None;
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
        if let Some(eq_pos) = eq_pos {
            let name = seg[..eq_pos].trim().to_string();
            let default_str = seg[eq_pos + 1..].trim();
            let (default_expr, _) = parse_expr(default_str, 0)?;
            bindings.push(LetBinding {
                name,
                default: Some(default_expr),
            });
        } else {
            let name = seg.to_string();
            bindings.push(LetBinding {
                name,
                default: None,
            });
        }
    }
    Ok((
        Expr::Let {
            bindings,
            body: Box::new(body_expr),
        },
        end,
    ))
}

pub fn parse_expr(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    if i[pos..].starts_with("let")
        && (i.len() == pos + 3
            || i.as_bytes().get(pos + 3) == Some(&b' ')
            || i.as_bytes().get(pos + 3) == Some(&b'('))
    {
        return parse_let(i, pos);
    }
    if i[pos..].starts_with("if")
        && (i.len() == pos + 2
            || i.as_bytes().get(pos + 2) == Some(&b' ')
            || i.as_bytes().get(pos + 2) == Some(&b'('))
    {
        return parse_if(i, pos);
    }
    if i[pos..].starts_with("loop")
        && (i.len() == pos + 4
            || i.as_bytes().get(pos + 4) == Some(&b' ')
            || i.as_bytes().get(pos + 4) == Some(&b'('))
    {
        return parse_loop(i, pos);
    }
    if i[pos..].starts_with("steal(") {
        return parse_steal(i, pos);
    }
    if i[pos..].starts_with("use(") {
        return parse_use(i, pos);
    }
    if i[pos..].starts_with("import(") {
        return parse_import(i, pos);
    }
    if i[pos..].starts_with("return(") {
        return parse_return(i, pos);
    }
    if i[pos..].starts_with("@")
        && (i.len() == pos + 1 || i[pos + 1..].chars().next().is_some_and(char::is_whitespace))
    {
        return Err("unexpected `@ language`: it must follow a call, e.g. `f()@python`".to_string());
    }
    if matches!(i[pos..].chars().next(), Some('t'))
        && (i[pos..].starts_with("try(") || i[pos..].starts_with("try "))
    {
        return parse_try(i, pos);
    }
    if i[pos..].starts_with("update")
        && (i.len() == pos + 6
            || i.as_bytes().get(pos + 6) == Some(&b' ')
            || i.as_bytes().get(pos + 6) == Some(&b'('))
    {
        return parse_update(i, pos);
    }
    let (left, end) = parse_primary(i, pos)?;
    return parse_binop_rhs(i, end, left, 0);
}

/// Parse a single operand: a literal/variable, a parenthesized expression, or
/// a function call. Binary operators are handled by `parse_binop_rhs`.
pub(super) fn parse_primary(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let ws = skip_ws(i, pos);
    if ws < i.len() && i[ws..].starts_with('-') && allows_unary_minus(&i[ws..]) {
        let op_pos = ws;
        let rhs_start = skip_ws(i, op_pos + 1);
        let (operand, operand_end) = parse_primary(i, rhs_start)?;
        return Ok((Expr::Neg(Box::new(operand)), operand_end));
    }
    if i[pos..].starts_with("(") {
        let mut depth = 1usize;
        let mut p = pos + 1;
        while p < i.len() && depth > 0 {
            match i.as_bytes()[p] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            p += 1;
        }
        if depth != 0 {
            return Err("missing closing `)` in this group".to_string());
        }
        // A parenthesised group is a block: `(a, b, c)` runs each element in
        // order and yields the last, so press code can sequence steps inside
        // if/else, loop, let and def bodies.
        let (inner, _) = parse_block(i, pos)?;
        return Ok((inner, p + 1));
    }
    if i[ws..].starts_with('{') {
        return parse_object(i, ws);
    }
    let (first, end) = parse_value(i, pos)?;
    let after = &i[end..].trim_start();
    if after.is_empty() {
        return Ok((first, end));
    }
    if after.starts_with("(") {
        let (call_expr, call_end) = parse_call_after_target(first, end, i)?;
        let rest = &i[call_end..].trim_start();
        if rest.is_empty() {
            return Ok((call_expr, call_end));
        }
        return parse_at_lang_suffix(call_expr, call_end, i);
    }
    Ok((first, end))
}

/// After a call target and its argument list, enforce the standard
/// `func(args)@lang` shape for external calls. If there is no `@lang`,
/// the form is a plain Press function call. If there is an `@lang`,
/// it becomes a foreign call and the language tag is mandatory.
pub(super) fn parse_at_lang_suffix(
    call_expr: Expr,
    call_end: usize,
    i: &str,
) -> Result<(Expr, usize), String> {
    // Allow whitespace between the closing paren and the `@`.
    let rest = &i[call_end..];
    let rest = rest.trim_start();
    if !rest.starts_with('@') {
        return Ok((call_expr, call_end));
    }
    let _at_in_rest = rest.chars().next().unwrap();
    let lang_start = call_end + (i[call_end..].len() - rest.len()) + 1;
    let lang_start = skip_ws(i, lang_start);
    // The language token ends at whitespace, a quote, or the end of the call
    // we are nested in (`f(tuple(1, 2)@python, 3)`).
    let lang_end = i[lang_start..]
        .find(|c: char| c.is_whitespace() || c == '"' || c == ',' || c == ')')
        .map(|offset| lang_start + offset)
        .unwrap_or(i.len());
    let language = i[lang_start..lang_end].trim().to_string();
    if language.is_empty() {
        return Err("expected language name after @ in a foreign call".to_string());
    }
    let total_end = lang_end;
    let expr = match call_expr {
        Expr::FunctionCall(name, args) => Expr::ForeignCall {
            function: name,
            args,
            language,
        },
        _ => return Err("only function calls can be followed by `@language`, e.g. `f()@python`".to_string()),
    };
    Ok((expr, total_end))
}

/// Parse `function_name(args...)` after the call target `function_name`.
pub(super) fn parse_call_after_target(first: Expr, name_end: usize, i: &str) -> Result<(Expr, usize), String> {
    let after = &i[name_end..].trim_start();
    if !after.starts_with("(") {
        return Ok((first, name_end));
    }
    let mut depth = 1usize;
    let mut p = 1;
    while p < after.len() && depth > 0 {
        match after.as_bytes()[p] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        p += 1;
    }
    if depth != 0 {
        return Err("missing closing `)` in the call arguments".to_string());
    }
    let mut args = Vec::new();
    let mut cur = 1;
    let inner = &after[..p];
    let inv_len = inner.len();
    while cur < inv_len {
        let rest = &inner[cur..].trim_start();
        if rest.is_empty() {
            break;
        }
        let base = cur + (inner[cur..].len() - rest.len());
        let (arg, arg_end) = parse_expr(rest, 0)?;
        args.push(arg);
        cur = base + arg_end;
        let tail = &inner[cur..].trim_start();
        if tail.is_empty() {
            break;
        }
        if !tail.starts_with(",") {
            return Err("expected `,` between call arguments".to_string());
        }
        cur += 1;
    }
    let total_end = name_end + p + 1;
    let expr = match &first {
        Expr::Variable(name) => Expr::FunctionCall(name.clone(), args),
        _ => {
            return Err("call target must be a name".to_string());
        }
    };
    Ok((expr, total_end))
}

/// Parse zero or more binary operators, climbing by precedence so that
/// multiplicative binds tighter than additive, which binds tighter than
/// comparison. Operators of equal precedence associate left.
pub(super) fn parse_binop_rhs(
    i: &str,
    mut end: usize,
    mut left: Expr,
    min_prec: u8,
) -> Result<(Expr, usize), String> {
    loop {
        let rest = i[end..].trim_start();
        let (op, op_len) = match parse_operator(rest) {
            Some(o) => o,
            None => break,
        };
        let prec = op.precedence();
        if prec < min_prec {
            break;
        }
        let op_pos = end + (i[end..].len() - rest.len());
        let rhs_start = skip_ws(i, op_pos + op_len);
        let (mut right, mut right_end) = parse_primary(i, rhs_start)?;
        loop {
            let rest2 = i[right_end..].trim_start();
            let (op2, op2_len) = match parse_operator(rest2) {
                Some(o) => o,
                None => break,
            };
            let prec2 = op2.precedence();
            if prec2 < prec + 1 {
                break;
            }
            let op2_pos = right_end + (i[right_end..].len() - rest2.len());
            let rhs_after_op = skip_ws(i, op2_pos + op2_len);
            let (r2, r2end) = parse_primary(i, rhs_after_op)?;
            // A tighter operator keeps its own left operand: `1 > 2 - 1` must
            // read as `1 > (2 - 1)`, not `1 > 1`.
            right = Expr::BinaryOp {
                op: op2,
                left: Box::new(right),
                right: Box::new(r2),
            };
            right_end = r2end;
        }
        left = Expr::BinaryOp {
            op,
            left: Box::new(left),
            right: Box::new(right),
        };
        end = right_end;
    }
    Ok((left, end))
}

/// Parse an optional binary operator at the start of `rest`.
pub(super) fn skip_ws(i: &str, mut p: usize) -> usize {
    while p < i.len() && i[p..].starts_with(char::is_whitespace) {
        p += 1;
    }
    p
}

pub(super) fn allows_unary_minus(rest: &str) -> bool {
    // Treat `-` as unary negation when the next token is a value, a
    // parenthesized expression, a block, or another unary construct (if/loop/let/def/steal).
    // We allow whitespace between the `-` and the operand.
    let rest = rest.trim_start();
    if rest.is_empty() || !rest.starts_with('-') {
        return false;
    }
    // After the `-`, skip whitespace to find the operand's first character.
    let operand_start = rest[1..].trim_start();
    if operand_start.is_empty() {
        return false;
    }
    let first = operand_start.chars().next().unwrap();
    matches!(
        first,
        '(' | '-' | '"' | 't' | 'f' | 'n' | 'i' | 'l' | 's' | 'd' | 'e' | 'c' | 'b' | 'a' | 'r'
    ) || first.is_ascii_digit()
        || first.is_alphabetic()
}

pub(super) fn parse_operator(rest: &str) -> Option<(BinOp, usize)> {
    if rest.starts_with("==") {
        return Some((BinOp::Eq, 2));
    }
    if rest.starts_with("!=") {
        return Some((BinOp::Ne, 2));
    }
    if rest.starts_with("<=") {
        return Some((BinOp::Le, 2));
    }
    if rest.starts_with(">=") {
        return Some((BinOp::Ge, 2));
    }
    match rest.chars().next() {
        Some('+') => Some((BinOp::Add, 1)),
        Some('-') => Some((BinOp::Sub, 1)),
        Some('*') => Some((BinOp::Mul, 1)),
        Some('/') => Some((BinOp::Div, 1)),
        Some('<') => Some((BinOp::Lt, 1)),
        Some('>') => Some((BinOp::Gt, 1)),
        _ => None,
    }
}

/// Parse `{ "k1": v1, "k2": v2, ... }` — an object literal. Keys must be
/// string literals; both maps and structs are represented by the single
/// `Object` value type. An empty `{}` is a valid empty object.
pub(super) fn parse_object(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let mut p = pos + 1; // skip the opening '{'
    let mut pairs: Vec<(String, Box<Expr>)> = Vec::new();
    loop {
        p = skip_ws(i, p);
        if i[p..].starts_with('}') {
            return Ok((Expr::Object(pairs), p + 1));
        }
        if !pairs.is_empty() {
            if !i[p..].starts_with(',') {
                return Err(format!(
                    "expected `,` between object entries or `}}` to close the object literal"
                ));
            }
            p += 1;
            p = skip_ws(i, p);
            if i[p..].starts_with('}') {
                return Ok((Expr::Object(pairs), p + 1)); // trailing comma is allowed
            }
        }
        if !i[p..].starts_with('"') {
            return Err(
                "expected a string key in an object literal, e.g. `{ \"a\": 1 }`".to_string(),
            );
        }
        let (key_expr, end) = parse_str(i, p)?;
        let key = match key_expr {
            Expr::String(s) => s,
            _ => unreachable!(),
        };
        p = skip_ws(i, end);
        if !i[p..].starts_with(':') {
            return Err("expected `:` after an object key, e.g. `{ \"a\": 1 }`".to_string());
        }
        p = skip_ws(i, p + 1);
        let (value, end) = parse_expr(i, p)?;
        p = skip_ws(i, end);
        pairs.push((key, Box::new(value)));
    }
}

