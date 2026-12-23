//! AST-based scanner for `steal()` forms in press sources.
//!
//! Shared by the `rho` binary and by tests so that dependency discovery and
//! codegen use the same parser. The old line-based scanner in `rho` accepted
//! only `steal(...)` at the start of a line and could not see nested forms.

use crate::auto_steal::{is_auto_library, scan_auto};
use crate::ecosystem::RhoEntry;
use crate::expr::Expr;

/// Parse every statement in `text` with the real press parser and collect the
/// `Expr::Steal` nodes in the resulting AST. Statements are grouped by paren
/// balance, so a `steal()` split across lines is seen as one expression, and
/// comments are skipped before parsing.
///
/// `steal(*AUTO*)` and `steal(*AUTO* @ language)` are expanded here: calls in
/// the same source decide which modules become normal steals.
pub fn collect_steals_from_text(text: &str) -> Result<Vec<RhoEntry>, String> {
    let exprs = parse_statements(text)?;
    let mut out = Vec::new();
    for expr in &exprs {
        collect_steals(expr, &mut out);
    }
    let auto = scan_auto(&exprs);
    if auto.present {
        for (language, modules) in &auto.modules {
            for module in modules.keys() {
                if !out
                    .iter()
                    .any(|e| e.language == *language && e.library == *module)
                {
                    out.push(RhoEntry {
                        language: language.clone(),
                        library: module.clone(),
                        command: None,
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Return `(language, module, call spelling, arity)` tuples inferred from auto
/// steals in `text`. `rho` uses these to write `pressINDEX` member lists.
pub fn collect_auto_members_from_text(
    text: &str,
) -> Result<Vec<(String, String, String, usize)>, String> {
    let exprs = parse_statements(text)?;
    let auto = scan_auto(&exprs);
    if !auto.present {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (language, modules) in auto.modules {
        for (module, members) in modules {
            for (member, arity) in members {
                out.push((language.clone(), module.clone(), member, arity));
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Return every call spelling and argument count found in `text`, including
/// explicit `@lang` foreign calls. `rho build` uses this to register the call
/// spellings in a library's bridge descriptor.
pub fn collect_call_spellings_from_text(text: &str) -> Result<Vec<(String, usize)>, String> {
    let exprs = parse_statements(text)?;
    let mut out = Vec::new();
    for expr in &exprs {
        collect_call_spellings(expr, &mut out);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn collect_call_spellings(expr: &Expr, out: &mut Vec<(String, usize)>) {
    match expr {
        Expr::FunctionCall(name, args) => {
            out.push((name.clone(), args.len().min(2)));
            for a in args {
                collect_call_spellings(a, out);
            }
        }
        Expr::ForeignCall { function, args, .. } => {
            out.push((function.clone(), args.len().min(2)));
            for a in args {
                collect_call_spellings(a, out);
            }
        }
        Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
            collect_call_spellings(body, out)
        }
        Expr::Let { bindings, body } => {
            for b in bindings {
                if let Some(v) = &b.default {
                    collect_call_spellings(v, out);
                }
            }
            collect_call_spellings(body, out);
        }
        Expr::IfCond(c, t, e) => {
            collect_call_spellings(c, out);
            collect_call_spellings(t, out);
            if let Some(e) = e {
                collect_call_spellings(e, out);
            }
        }
        Expr::Loop { condition, body } => {
            collect_call_spellings(condition, out);
            collect_call_spellings(body, out);
        }
        Expr::Try { body, handler } => {
            collect_call_spellings(body, out);
            collect_call_spellings(handler, out);
        }
        Expr::Block(items) => {
            for item in items {
                collect_call_spellings(item, out);
            }
        }
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                collect_call_spellings(v, out);
            }
        }
        Expr::Neg(e) | Expr::Return(e) | Expr::Update { value: e, .. } => {
            collect_call_spellings(e, out)
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_call_spellings(left, out);
            collect_call_spellings(right, out);
        }
        Expr::Import { functions, .. } => {
            for f in functions.values() {
                collect_call_spellings(&f.body, out);
            }
        }
        Expr::Use { .. }
        | Expr::Steal { .. }
        | Expr::TagDef(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_) => {}
    }
}

/// Go-only compatibility wrapper for `collect_auto_members_from_text`.
pub fn collect_auto_go_members_from_text(text: &str) -> Result<Vec<(String, String)>, String> {
    Ok(collect_auto_members_from_text(text)?
        .into_iter()
        .filter(|(language, _, _, _)| crate::auto_steal::canonical_language(language) == "go")
        .map(|(_, module, member, _)| (module, member))
        .collect())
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
        } => {
            if !is_auto_library(library) {
                out.push(RhoEntry {
                    language: language.clone(),
                    library: library.clone(),
                    command: command.clone(),
                });
            }
        }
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

const GUEST_BUILTINS: [&str; 7] = ["inc", "add", "concat", "print", "raise", "release", "dispatch"];

/// True when `text` has a non-builtin member call for `language`. Legacy
/// helper name: the host bridge is removed, so compiled programs lower every
/// library through the WASM lane. Guest-local builtins (`add`, `inc`,
/// `print`, ...) are excluded.
pub fn source_needs_bridge_for_language(text: &str, language: &str) -> Result<bool, String> {
    let exprs = parse_statements(text)?;
    let canonical = crate::auto_steal::canonical_language(language);
    let mut has_auto = false;
    for expr in &exprs {
        if has_auto_marker(expr, &canonical) {
            has_auto = true;
            break;
        }
    }
    let mut needs = false;
    for expr in &exprs {
        walk_bridge_need(expr, language, &canonical, has_auto, &mut needs);
        if needs {
            break;
        }
    }
    Ok(needs)
}

fn has_auto_marker(expr: &Expr, canonical: &str) -> bool {
    match expr {
        Expr::Steal {
            library, language, ..
        } => {
            is_auto_library(library)
                && crate::auto_steal::canonical_language(language) == canonical
        }
        Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
            has_auto_marker(body, canonical)
        }
        Expr::Let { bindings, body } => {
            bindings
                .iter()
                .filter_map(|b| b.default.as_ref())
                .any(|v| has_auto_marker(v, canonical))
                || has_auto_marker(body, canonical)
        }
        Expr::IfCond(c, t, e) => {
            has_auto_marker(c, canonical)
                || has_auto_marker(t, canonical)
                || e.as_ref().is_some_and(|x| has_auto_marker(x, canonical))
        }
        Expr::Loop { condition, body } => {
            has_auto_marker(condition, canonical) || has_auto_marker(body, canonical)
        }
        Expr::Try { body, handler } => {
            has_auto_marker(body, canonical) || has_auto_marker(handler, canonical)
        }
        Expr::Block(items) => items.iter().any(|i| has_auto_marker(i, canonical)),
        Expr::Object(pairs) => pairs.iter().any(|(_, v)| has_auto_marker(v, canonical)),
        Expr::FunctionCall(_, args) | Expr::ForeignCall { args, .. } => {
            args.iter().any(|a| has_auto_marker(a, canonical))
        }
        Expr::Neg(e) | Expr::Return(e) | Expr::Update { value: e, .. } => {
            has_auto_marker(e, canonical)
        }
        Expr::BinaryOp { left, right, .. } => {
            has_auto_marker(left, canonical) || has_auto_marker(right, canonical)
        }
        Expr::Import { functions, .. } => functions
            .values()
            .any(|f| has_auto_marker(&f.body, canonical)),
        Expr::Use { .. }
        | Expr::TagDef(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_) => false,
    }
}

fn walk_bridge_need(
    expr: &Expr,
    language: &str,
    canonical: &str,
    has_auto: bool,
    needs: &mut bool,
) {
    if *needs {
        return;
    }
    match expr {
        Expr::ForeignCall {
            function,
            language: call_language,
            args,
        } => {
            if crate::auto_steal::canonical_language(call_language) == canonical
                && !GUEST_BUILTINS.contains(&function.as_str())
            {
                *needs = true;
                return;
            }
            for a in args {
                walk_bridge_need(a, language, canonical, has_auto, needs);
            }
        }
        Expr::FunctionCall(name, args) => {
            if !GUEST_BUILTINS.contains(&name.as_str())
                && (name.contains('.')
                    || (has_auto
                        && crate::auto_steal::module_for_call_in_language(language, name)
                            .is_some()))
            {
                *needs = true;
                return;
            }
            for a in args {
                walk_bridge_need(a, language, canonical, has_auto, needs);
            }
        }
        Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
            walk_bridge_need(body, language, canonical, has_auto, needs)
        }
        Expr::Let { bindings, body } => {
            for b in bindings {
                if let Some(v) = &b.default {
                    walk_bridge_need(v, language, canonical, has_auto, needs);
                }
            }
            walk_bridge_need(body, language, canonical, has_auto, needs);
        }
        Expr::IfCond(c, t, e) => {
            walk_bridge_need(c, language, canonical, has_auto, needs);
            walk_bridge_need(t, language, canonical, has_auto, needs);
            if let Some(e) = e {
                walk_bridge_need(e, language, canonical, has_auto, needs);
            }
        }
        Expr::Loop { condition, body } => {
            walk_bridge_need(condition, language, canonical, has_auto, needs);
            walk_bridge_need(body, language, canonical, has_auto, needs);
        }
        Expr::Try { body, handler } => {
            walk_bridge_need(body, language, canonical, has_auto, needs);
            walk_bridge_need(handler, language, canonical, has_auto, needs);
        }
        Expr::Block(items) => {
            for item in items {
                walk_bridge_need(item, language, canonical, has_auto, needs);
            }
        }
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                walk_bridge_need(v, language, canonical, has_auto, needs);
            }
        }
        Expr::Neg(e) | Expr::Return(e) | Expr::Update { value: e, .. } => {
            walk_bridge_need(e, language, canonical, has_auto, needs)
        }
        Expr::BinaryOp { left, right, .. } => {
            walk_bridge_need(left, language, canonical, has_auto, needs);
            walk_bridge_need(right, language, canonical, has_auto, needs);
        }
        Expr::Import { functions, .. } => {
            for f in functions.values() {
                walk_bridge_need(&f.body, language, canonical, has_auto, needs);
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
