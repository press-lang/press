//! AST-based scanner for `steal()` forms in press sources.
//!
//! Shared by the `rho` binary and by tests so that dependency discovery and
//! codegen use the same parser. The old line-based scanner in `rho` accepted
//! only `steal(...)` at the start of a line and could not see nested forms.

use crate::ecosystem::RhoEntry;
use crate::expr::Expr;

/// Parse every statement in `text` with the real press parser and collect the
/// `Expr::Steal` nodes in the resulting AST. Statements are grouped by paren
/// balance, so a `steal()` split across lines is seen as one expression, and
/// comments are skipped before parsing.
pub fn collect_steals_from_text(text: &str) -> Result<Vec<RhoEntry>, String> {
    let mut out = Vec::new();
    for expr in parse_statements(text)? {
        collect_steals(&expr, &mut out);
    }
    Ok(out)
}

fn parse_statements(text: &str) -> Result<Vec<Expr>, String> {
    let mut expressions = Vec::new();
    let mut env = crate::parser::Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    for (line_no, source) in crate::parser::logical_lines_with_starts(text) {
        let (expr, _) = if crate::parser::is_def_start(&source) {
            crate::parser::parse_def(&source, 0, &mut env)
        } else {
            crate::parser::parse_expr(&source, 0)
        }
        .map_err(|e| crate::parser::format_parse_error(line_no, &source, &e))?;
        expressions.push(expr);
    }
    Ok(expressions)
}

/// Walk the parsed AST and collect every `Steal` node, including ones nested
/// inside `def` bodies, `let` bodies, blocks and branches.
fn collect_steals(expr: &Expr, out: &mut Vec<RhoEntry>) {
    match expr {
        Expr::Steal {
            library,
            language,
            command,
            ..
        } => out.push(RhoEntry {
            language: language.clone(),
            library: library.clone(),
            command: command.clone(),
        }),
        Expr::Use { library, language } => out.push(RhoEntry {
            language: language.clone(),
            library: library.clone(),
            command: None,
        }),
        Expr::FunctionDef(_, _, body) => collect_steals(body, out),
        Expr::TaggedFunctionDef { body, .. } => collect_steals(body, out),
        Expr::Let { bindings, body } => {
            for b in bindings {
                if let Some(v) = &b.default {
                    collect_steals(v, out);
                }
            }
            collect_steals(body, out);
        }
        Expr::IfCond(c, t, e) => {
            collect_steals(c, out);
            collect_steals(t, out);
            if let Some(e) = e {
                collect_steals(e, out);
            }
        }
        Expr::Loop { condition, body } => {
            collect_steals(condition, out);
            collect_steals(body, out);
        }
        Expr::Try { body, handler } => {
            collect_steals(body, out);
            collect_steals(handler, out);
        }
        Expr::Block(items) => {
            for it in items {
                collect_steals(it, out);
            }
        }
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                collect_steals(v, out);
            }
        }
        Expr::FunctionCall(_, args) | Expr::ForeignCall { args, .. } => {
            for a in args {
                collect_steals(a, out);
            }
        }
        Expr::Neg(e) | Expr::Return(e) => collect_steals(e, out),
        Expr::BinaryOp { left, right, .. } => {
            collect_steals(left, out);
            collect_steals(right, out);
        }
        Expr::Update { value, .. } => collect_steals(value, out),
        Expr::Import { functions, .. } => {
            for f in functions.values() {
                collect_steals(&f.body, out);
            }
        }
        Expr::TagDef(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_) => {}
    }
}

/// Whether a source program calls `@pressUI` anywhere, including inside
/// function definitions, blocks and branches. Like the steal and foreign-target
/// scans this is parser-based, so comments and string literals cannot make a
/// program look like a UI application.
pub fn source_uses_press_ui(text: &str) -> Result<bool, String> {
    for expr in parse_statements(text)? {
        if contains_press_ui(&expr) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn contains_press_ui(expr: &Expr) -> bool {
    match expr {
        Expr::ForeignCall { language, args, .. } => {
            language.eq_ignore_ascii_case("pressUI") || args.iter().any(contains_press_ui)
        }
        Expr::FunctionDef(_, _, body)
        | Expr::TaggedFunctionDef { body, .. }
        | Expr::Return(body)
        | Expr::Neg(body) => contains_press_ui(body),
        Expr::Let { bindings, body } => {
            bindings
                .iter()
                .any(|b| b.default.as_ref().is_some_and(contains_press_ui))
                || contains_press_ui(body)
        }
        Expr::IfCond(condition, then_branch, else_branch) => {
            contains_press_ui(condition)
                || contains_press_ui(then_branch)
                || else_branch.as_ref().is_some_and(|e| contains_press_ui(e))
        }
        Expr::Loop { condition, body } => contains_press_ui(condition) || contains_press_ui(body),
        Expr::Try { body, handler } => contains_press_ui(body) || contains_press_ui(handler),
        Expr::Block(items) => items.iter().any(contains_press_ui),
        Expr::FunctionCall(_, args) => args.iter().any(contains_press_ui),
        Expr::BinaryOp { left, right, .. } => contains_press_ui(left) || contains_press_ui(right),
        Expr::Update { value, .. } => contains_press_ui(value),
        Expr::Import { functions, .. } => functions.values().any(|f| contains_press_ui(&f.body)),
        Expr::Object(pairs) => pairs.iter().any(|(_, v)| contains_press_ui(v)),
        Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::TagDef(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_) => false,
    }
}

/// One explicit `func(args)@tag` call target found in a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignTarget {
    pub tag: String,
    pub function: String,
}

/// Collect every explicit foreign-call target in a program so `rho` can match
/// `@tag` uses against installed plugins before codegen runs. Like the `steal`
/// scan this is parser-based: it sees targets nested in `def` bodies, blocks and
/// branches, and it does not match comment text.
pub fn collect_foreign_targets_from_text(text: &str) -> Result<Vec<ForeignTarget>, String> {
    let mut out = Vec::new();
    for expr in parse_statements(text)? {
        collect_foreign_targets(&expr, &mut out);
    }
    Ok(out)
}

/// Same, for a whole project: targets from every file, deduplicated while
/// keeping first-seen order so diagnostics are stable.
pub fn collect_foreign_targets_from_files(
    texts: impl IntoIterator<Item = String>,
) -> Result<Vec<ForeignTarget>, String> {
    let mut out = Vec::new();
    for text in texts {
        for target in collect_foreign_targets_from_text(&text)? {
            if !out.contains(&target) {
                out.push(target);
            }
        }
    }
    Ok(out)
}

fn collect_foreign_targets(expr: &Expr, out: &mut Vec<ForeignTarget>) {
    match expr {
        Expr::ForeignCall {
            function,
            language,
            args,
        } => {
            out.push(ForeignTarget {
                tag: language.clone(),
                function: function.clone(),
            });
            for a in args {
                collect_foreign_targets(a, out);
            }
        }
        Expr::FunctionDef(_, _, body) => collect_foreign_targets(body, out),
        Expr::TaggedFunctionDef { body, .. } => collect_foreign_targets(body, out),
        Expr::Let { bindings, body } => {
            for b in bindings {
                if let Some(v) = &b.default {
                    collect_foreign_targets(v, out);
                }
            }
            collect_foreign_targets(body, out);
        }
        Expr::IfCond(c, t, e) => {
            collect_foreign_targets(c, out);
            collect_foreign_targets(t, out);
            if let Some(e) = e {
                collect_foreign_targets(e, out);
            }
        }
        Expr::Loop { condition, body } => {
            collect_foreign_targets(condition, out);
            collect_foreign_targets(body, out);
        }
        Expr::Try { body, handler } => {
            collect_foreign_targets(body, out);
            collect_foreign_targets(handler, out);
        }
        Expr::Block(items) => {
            for it in items {
                collect_foreign_targets(it, out);
            }
        }
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                collect_foreign_targets(v, out);
            }
        }
        Expr::FunctionCall(_, args) => {
            for a in args {
                collect_foreign_targets(a, out);
            }
        }
        Expr::Neg(e) | Expr::Return(e) => collect_foreign_targets(e, out),
        Expr::BinaryOp { left, right, .. } => {
            collect_foreign_targets(left, out);
            collect_foreign_targets(right, out);
        }
        Expr::Update { value, .. } => collect_foreign_targets(value, out),
        Expr::Import { functions, .. } => {
            for f in functions.values() {
                collect_foreign_targets(&f.body, out);
            }
        }
        Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::TagDef(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_) => {}
    }
}
