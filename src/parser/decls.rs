use super::*;
pub struct Environment {
    pub variables: std::collections::HashMap<String, Value>,
    pub functions: std::collections::HashMap<String, crate::expr::Function>,
}

/// Parse `import( module_name )` where module_name is alphanumeric, `/`, `_`, `-`, `.`
pub fn parse_import(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    // `import(` is 7 characters; content starts right after the opening paren.
    let r = &i[pos + 7..];
    let paren_end = r.find(')').ok_or("Expected ) after import module name")?;
    let module = r[..paren_end].trim().to_string();
    if module.is_empty() {
        return Err("Expected module name in import()".to_string());
    }
    if !module
        .chars()
        .all(|c| c.is_alphanumeric() || c == '/' || c == '_' || c == '-' || c == '.')
    {
        return Err(format!("invalid module name: {}", module));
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
        return Err("Unbalanced ( in return()".to_string());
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

pub fn parse_def(i: &str, pos: usize, env: &mut Environment) -> Result<(Expr, usize), String> {
    let r = &i[pos + 4..];
    // New syntax: def name(params)(body)
    // Find the first '(' which starts the params
    let paren_start = r.find('(').ok_or("Expected def name(params)")?;
    let header = &r[..paren_start].trim_start();
    let name = header.trim().to_string();
    let params_str = &r[paren_start + 1..];
    let paren_end = params_str.find(')').ok_or("Expected def name(params)")?;
    if paren_end != params_str.len() - 1
        && !params_str[paren_end + 1..].trim_start().starts_with('(')
    {
        // There may be whitespace then '(' for the body
    }
    let params_inner = &params_str[..paren_end];
    let params = if params_inner.trim().is_empty() {
        Vec::new()
    } else {
        params_inner
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    // After the params ')', the body starts with '('
    let after_params = &params_str[paren_end + 1..];
    let body_trimmed = after_params.trim_start();
    let body_ws = after_params.len() - body_trimmed.len();
    if !body_trimmed.starts_with('(') {
        return Err("Expected ( for def body".to_string());
    }
    let body_content = &body_trimmed[1..];
    let mut depth = 1usize;
    let mut close = 0usize;
    for (idx, c) in body_content.char_indices() {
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
        return Err("Unbalanced parens".to_string());
    }
    let body_str = &body_content[..close].trim();
    if body_str.is_empty() {
        return Err("def body must not be empty".to_string());
    }
    let (body, _) = parse_expr(body_str, 0)?;
    let total_end = pos + 4 + paren_start + 1 + paren_end + 1 + body_ws + 1 + close + 1;
    let store = crate::expr::Function {
        name: name.clone(),
        params: params.clone(),
        body: Box::new(body.clone()),
    };
    env.functions.insert(name.clone(), store);
    Ok((Expr::FunctionDef(name, params, Box::new(body)), total_end))
}
