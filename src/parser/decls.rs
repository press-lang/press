use super::*;
pub struct Environment {
    pub variables: std::collections::HashMap<String, Value>,
    pub functions: std::collections::HashMap<String, crate::expr::Function>,
    /// Tags created by `def(@tag)` in this environment.
    pub tags: std::collections::HashSet<String>,
    /// Functions defined under a tag: `(tag, name) -> Function`.
    pub tagged_functions:
        std::collections::HashMap<(String, String), crate::expr::Function>,
}

/// Parse `import( module_name )` where module_name is alphanumeric, `/`, `_`, `-`, `.`
pub fn parse_import(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    // `import(` is 7 characters; content starts right after the opening paren.
    let r = &i[pos + 7..];
    let paren_end = r
        .find(')')
        .ok_or("missing closing `)` after the import module name")?;
    let module = r[..paren_end].trim().to_string();
    if module.is_empty() {
        return Err("expected a module name inside `import()`, e.g. `import( foo )`".to_string());
    }
    if !module
        .chars()
        .all(|c| c.is_alphanumeric() || c == '/' || c == '_' || c == '-' || c == '.')
    {
        return Err(format!(
            "invalid module name `{module}`; use letters, digits, `_`, `-`, `/`, or `.`"
        ));
    }
    let total_end = pos + 7 + paren_end + 1;
    Ok((
        Expr::Import {
            module,
            functions: HashMap::new(),
        },
        total_end,
    ))
}

/// Parse `return( expr )`
pub fn parse_return(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    // `return(` is 7 characters; content starts right after the opening paren.
    let r = &i[pos + 7..];
    let mut depth = 1usize;
    let mut p = 0;
    while p < r.len() && depth > 0 {
        match r.as_bytes()[p] {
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
        return Err("missing closing `)` in `return()`".to_string());
    }
    let inner = &r[..p];
    let inner_trimmed = inner.trim();
    if inner_trimmed.is_empty() {
        return Err("return() requires an expression".to_string());
    }
    let (expr, _) = parse_expr(inner_trimmed, 0)?;
    let total_end = pos + 7 + p + 1;
    Ok((Expr::Return(Box::new(expr)), total_end))
}

/// True when a logical line starts a function definition (`def ...` or
/// `def(...)`).
pub fn is_def_start(source: &str) -> bool {
    source.starts_with("def ") || source.starts_with("def(")
}

/// Find the `)` that matches the `(` at `open`, skipping quoted strings.
fn find_matching_paren(s: &str, open: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate().skip(open) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse a tag name for `def(@tag)`.
fn parse_tag_name(sig: &str) -> Result<String, String> {
    let tag = sig.trim().trim_start_matches('@').trim();
    if tag.is_empty() {
        return Err("expected a tag name after `@`, e.g. `def(@mytag)`".to_string());
    }
    if tag.contains('@')
        || tag.contains('(')
        || tag.contains(')')
        || tag.contains('"')
        || tag.chars().any(char::is_whitespace)
    {
        return Err(format!("invalid tag name `{tag}`; use one name without spaces"));
    }
    Ok(tag.to_string())
}

/// Parse the signature inside `def ( ... )`: `name`, `name(params)`,
/// optionally followed by `@tag`.
fn parse_signature(sig: &str) -> Result<(String, Vec<String>, Option<String>), String> {
    let sig = sig.trim();
    if sig.is_empty() {
        return Err("expected a function name in the def signature".to_string());
    }
    let (core, tag) = match sig.rfind('@') {
        Some(at) => {
            let tag = parse_tag_name(&sig[at + 1..])?;
            (sig[..at].trim(), Some(tag))
        }
        None => (sig, None),
    };
    let (name, params_inner) = if let Some(open) = core.find('(') {
        if !core.ends_with(')') {
            return Err(
                "missing closing `)` after the def parameters, e.g. `def (f(x))( body )`"
                    .to_string(),
            );
        }
        let name = core[..open].trim();
        if core[open + 1..core.len() - 1].contains(')') {
            return Err("unexpected `)` in the def parameters".to_string());
        }
        (name, &core[open + 1..core.len() - 1])
    } else {
        (core, "")
    };
    if name.is_empty() {
        return Err("expected a function name in the def signature".to_string());
    }
    let params = if params_inner.trim().is_empty() {
        Vec::new()
    } else {
        params_inner
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    Ok((name.to_string(), params, tag))
}

pub fn parse_def(i: &str, pos: usize, env: &mut Environment) -> Result<(Expr, usize), String> {
    let cleaned = sanitize_comments(i);
    let i = cleaned.as_ref();
    let rest = &i[pos..];
    if !rest.starts_with("def") {
        return Err("expected `def` at the start of a function definition".to_string());
    }
    let bytes = i.as_bytes();
    let mut p = pos + 3;
    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    if p >= bytes.len() {
        return Err("expected a function signature after `def`, e.g. `def (f(x))( body )`".to_string());
    }
    if bytes[p] == b'(' {
        let sig_close = find_matching_paren(i, p).ok_or(
            "missing closing `)` after the def signature, e.g. `def (f(x))( body )`",
        )?;
        let sig_inner = i[p + 1..sig_close].trim();
        if sig_inner.starts_with('@') {
            // `def(@tag)` creates a tag and has no body.
            let tag = parse_tag_name(sig_inner)?;
            env.tags.insert(tag.clone());
            return Ok((Expr::TagDef(tag), sig_close + 1));
        }
        // `def(name, param1, param2)(body)` is the function-call form;
        // `def (name(param1, param2))(body)` is accepted as well.
        let (name, params, tag) = if sig_inner.contains('(') {
            parse_signature(sig_inner)?
        } else {
            let mut parts = sig_inner.split(',').map(|s| s.trim().to_string());
            let name = parts.next().unwrap_or_default();
            if name.is_empty() {
                return Err("expected a function name in `def(name, params)(body)`".to_string());
            }
            let params: Vec<String> = parts.filter(|s| !s.is_empty()).collect();
            (name, params, None)
        };
        p = sig_close + 1;
        return finish_def(i, p, name, params, tag, env);
    }
    Err("expected `(` after `def`, e.g. `def (f(x))( body )` or `def(@tag)`".to_string())
}

fn finish_def(
    i: &str,
    mut p: usize,
    name: String,
    params: Vec<String>,
    tag: Option<String>,
    env: &mut Environment,
) -> Result<(Expr, usize), String> {
    let bytes = i.as_bytes();
    if let Some(tag) = &tag {
        if !env.tags.contains(tag) {
            return Err(format!(
                "tag `{}` is not created; add `def(@{})` before defining a function under it",
                tag, tag
            ));
        }
    }
    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    if p >= bytes.len() || bytes[p] != b'(' {
        return Err("expected `(` to start the def body, e.g. `def (f(x))( body )`".to_string());
    }
    let body_close = find_matching_paren(i, p)
        .ok_or("missing closing `)` in the def body".to_string())?;
    let body_str = i[p + 1..body_close].trim();
    if body_str.is_empty() {
        return Err("def body must not be empty".to_string());
    }
    let (body, _) = parse_expr(body_str, 0)?;
    let total_end = body_close + 1;
    let store = crate::expr::Function {
        name: name.clone(),
        params: params.clone(),
        body: Box::new(body.clone()),
    };
    if let Some(tag) = tag {
        env.tagged_functions
            .insert((tag.clone(), name.clone()), store);
        return Ok((
            Expr::TaggedFunctionDef {
                tag,
                name,
                params,
                body: Box::new(body),
            },
            total_end,
        ));
    }
    env.functions.insert(name.clone(), store);
    Ok((Expr::FunctionDef(name, params, Box::new(body)), total_end))
}

