use super::*;
/// return representations are known. Dynamic names remain a runtime lookup.
pub(super) fn validate_press_ui_runs(
    expr: &Expr,
    definitions: &[(String, Vec<String>, Expr)],
    returns: &HashMap<String, ReprKind>,
) -> Result<(), String> {
    if let Expr::ForeignCall {
        function,
        args,
        language,
    } = expr
    {
        if language.eq_ignore_ascii_case("pressUI") && function == "run" {
            if args.len() > 1 {
                return Err("pressUI run() accepts zero arguments or one view name".to_string());
            }
            if let Some(Expr::String(view)) = args.first() {
                let Some((_, params, _)) = definitions.iter().find(|(name, _, _)| name == view)
                else {
                    return Err(format!("pressUI view `{}` is not defined", view));
                };
                if !params.is_empty() {
                    return Err(format!("pressUI view `{}` must take zero arguments", view));
                }
                if returns.get(view) == Some(&ReprKind::Num) {
                    return Err(format!(
                        "pressUI view `{}` must contain at least one UI call (numeric-only functions use a different ABI)",
                        view
                    ));
                }
            }
        }
    }

    match expr {
        Expr::FunctionDef(_, _, body)
        | Expr::TaggedFunctionDef { body, .. }
        | Expr::Return(body)
        | Expr::Neg(body) => validate_press_ui_runs(body, definitions, returns),
        Expr::Let { bindings, body } => {
            for binding in bindings {
                if let Some(default) = &binding.default {
                    validate_press_ui_runs(default, definitions, returns)?;
                }
            }
            validate_press_ui_runs(body, definitions, returns)
        }
        Expr::IfCond(condition, then_branch, else_branch) => {
            validate_press_ui_runs(condition, definitions, returns)?;
            validate_press_ui_runs(then_branch, definitions, returns)?;
            if let Some(else_branch) = else_branch {
                validate_press_ui_runs(else_branch, definitions, returns)?;
            }
            Ok(())
        }
        Expr::Loop { condition, body } => {
            validate_press_ui_runs(condition, definitions, returns)?;
            validate_press_ui_runs(body, definitions, returns)
        }
        Expr::Try { body, handler } => {
            validate_press_ui_runs(body, definitions, returns)?;
            validate_press_ui_runs(handler, definitions, returns)
        }
        Expr::Block(items) => {
            for item in items {
                validate_press_ui_runs(item, definitions, returns)?;
            }
            Ok(())
        }
        Expr::FunctionCall(_, args) | Expr::ForeignCall { args, .. } => {
            for arg in args {
                validate_press_ui_runs(arg, definitions, returns)?;
            }
            Ok(())
        }
        Expr::BinaryOp { left, right, .. } => {
            validate_press_ui_runs(left, definitions, returns)?;
            validate_press_ui_runs(right, definitions, returns)
        }
        Expr::Update { value, .. } => validate_press_ui_runs(value, definitions, returns),
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                validate_press_ui_runs(v, definitions, returns)?;
            }
            Ok(())
        }
        Expr::Import { functions, .. } => {
            for function in functions.values() {
                validate_press_ui_runs(&function.body, definitions, returns)?;
            }
            Ok(())
        }
        Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::TagDef(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_) => Ok(()),
    }
}

/// Language of the first foreign call reached by `expr`, directly or through
/// a press function. Thread targets use this so the `spawn` rejection names
/// the blocking shim and its `threadsafe` class (plan §3.4).
pub(super) fn expr_first_foreign(
    expr: &Expr,
    bodies: &HashMap<String, Expr>,
    seen: &mut BTreeSet<String>,
) -> Option<String> {
    match expr {
        Expr::ForeignCall { language, .. } => Some(language.clone()),
        Expr::FunctionCall(name, args) => {
            if let Some(body) = bodies.get(name) {
                if seen.insert(name.clone()) {
                    if let Some(lang) = expr_first_foreign(body, bodies, seen) {
                        return Some(lang);
                    }
                }
            }
            args.iter()
                .find_map(|a| expr_first_foreign(a, bodies, seen))
        }
                    Expr::Update { value, .. } | Expr::Neg(value) | Expr::Return(value) => {

            expr_first_foreign(value, bodies, seen)
        }
        Expr::Let { bindings, body } => bindings
            .iter()
            .filter_map(|b| b.default.as_ref())
            .find_map(|d| expr_first_foreign(d, bodies, seen))
            .or_else(|| expr_first_foreign(body, bodies, seen)),
        Expr::IfCond(c, t, e) => expr_first_foreign(c, bodies, seen)
            .or_else(|| expr_first_foreign(t, bodies, seen))
            .or_else(|| e.as_ref().and_then(|e| expr_first_foreign(e, bodies, seen))),
        Expr::Loop { condition, body } => expr_first_foreign(condition, bodies, seen)
            .or_else(|| expr_first_foreign(body, bodies, seen)),
        Expr::Try { body, handler } => expr_first_foreign(body, bodies, seen)
            .or_else(|| expr_first_foreign(handler, bodies, seen)),
        Expr::Block(exprs) => exprs
            .iter()
            .find_map(|e| expr_first_foreign(e, bodies, seen)),
        Expr::BinaryOp { left, right, .. } => expr_first_foreign(left, bodies, seen)
            .or_else(|| expr_first_foreign(right, bodies, seen)),
        Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
            expr_first_foreign(body, bodies, seen)
        }
        Expr::Import { functions, .. } => functions
            .values()
            .find_map(|f| expr_first_foreign(&f.body, bodies, seen)),
        Expr::Object(pairs) => pairs
            .iter()
            .find_map(|(_, v)| expr_first_foreign(v, bodies, seen)),
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_)
        | Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::TagDef(_) => None,
    }
}

/// Collect every name assigned by `update` in an expression tree. A loop
/// needs this before compiling its condition: each name gets one slot that
/// the condition and body both read and write.
pub(super) fn collect_updates(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Update { name, value } => {
            out.insert(name.clone());
            collect_updates(value, out);
        }
        Expr::Let { bindings, body } => {
            for b in bindings {
                if let Some(d) = &b.default {
                    collect_updates(d, out);
                }
            }
            collect_updates(body, out);
        }
        Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
            collect_updates(body, out)
        }
        Expr::FunctionCall(_, args) => {
            for a in args {
                collect_updates(a, out);
            }
        }
        Expr::ForeignCall { args, .. } => {
            for a in args {
                collect_updates(a, out);
            }
        }
        Expr::IfCond(c, t, e) => {
            collect_updates(c, out);
            collect_updates(t, out);
            if let Some(e) = e {
                collect_updates(e, out);
            }
        }
        Expr::Loop { condition, body } => {
            collect_updates(condition, out);
            collect_updates(body, out);
        }
        Expr::Try { body, handler } => {
            collect_updates(body, out);
            collect_updates(handler, out);
        }
        Expr::Block(exprs) => {
            for e in exprs {
                collect_updates(e, out);
            }
        }
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                collect_updates(v, out);
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_updates(left, out);
            collect_updates(right, out);
        }
        Expr::Neg(e) | Expr::Return(e) => collect_updates(e, out),
        Expr::Import { functions, .. } => {
            for f in functions.values() {
                collect_updates(&f.body, out);
            }
        }
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_)
        | Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::TagDef(_) => {}
    }
}
