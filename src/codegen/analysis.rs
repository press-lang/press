use super::*;

/// Prefix a parser message with the source line and show that line, so a
/// parse error points at the text that failed.
fn parse_error_at(line_no: usize, source: &str, message: &str) -> String {
    let line = source.trim();
    format!("parse error at line {line_no}: {message}\n  {line_no} | {line}")
}

/// One plugin installed for this build, as codegen needs it: the tag it owns
/// and the functions it declares. The executable path and timeouts are baked
/// separately into the generated plugin-host config by `rho build`.
#[derive(Debug, Clone)]
pub struct PluginTarget {
    pub tag: String,
    pub functions: Vec<String>,
}

/// Whole-program analysis shared by every codegen unit (plan §19.3).
///
/// Computed once, before any unit is lowered: the steal/use rewrite, the
/// function tables, and the representation inference the ABI of each
/// function depends on. It contains no LLVM values, so it can be shared
/// (by reference) across the per-unit threads — each unit lowers its own
/// functions into its own `Context`/`Module` against these tables.
#[derive(Debug, Clone)]
pub struct Analysis {
    /// Top-level `def`s, in source order (partition re-sorts by name).
    pub fn_defs: Vec<(String, Vec<String>, Expr)>,
    /// Tagged Press functions: `(tag, function name)` pairs.
    pub tagged_functions: BTreeSet<(String, String)>,
    /// Untagged (no tag) Press function names.
    pub untagged_functions: BTreeSet<String>,
    /// Top-level body expressions, in source order.
    pub body_lines: Vec<Expr>,
    pub function_bodies: HashMap<String, Expr>,
    pub function_arity: HashMap<String, usize>,
    pub(crate) param_kinds: HashMap<String, Vec<ReprKind>>,
    pub(crate) function_returns: HashMap<String, ReprKind>,
    /// Functions whose parameters and return are all numeric (f64 ABI).
    pub numeric_functions: HashMap<String, bool>,
    /// Canonical language keys declared by `steal()`/`use()` in this module.
    /// Foreign calls into a shim-backed language require an entry here.
    pub stolen_languages: BTreeSet<String>,
    /// True when any body or top-level expression calls `free(...)`. The
    /// owning codegen unit defines `press_arr_free` eagerly then; other
    /// units only declare it (plan §19.3 option A).
    pub uses_free: bool,
    /// True when any body or top-level expression calls `tidy()`. The link
    /// step builds `press_rt` so the `press_gc_tidy` symbol resolves even
    /// without ARC (where the pass is a no-op because nothing is tracked).
    pub uses_tidy: bool,
    /// Sorted, deduplicated `spawn(f, ...)` targets. The owning unit builds
    /// each `press_thread_<f>` trampoline once; other units declare them.
    pub spawn_targets: Vec<String>,
    /// ARC counting mode (§20.2): true (ATOMIC) when any `spawn` is
    /// reachable, false (LOCAL) otherwise. A compile-time constant; the
    /// generated code calls the matching retain/release pair with no
    /// runtime branch. ARC is forced.
    pub arc_atomic: bool,
}

impl Analysis {
    /// Parse and analyse one program's source. This is steps 1-4 of the old
    /// monolithic `compile_entry`, minus any LLVM work.
    pub fn analyze(source: &str) -> Result<Analysis, String> {
        let lines = crate::parser::logical_lines_with_starts(source);
        let mut body_lines: Vec<Expr> = Vec::new();
        let mut fn_defs: Vec<(String, Vec<String>, Expr)> = Vec::new();
        let mut tagged_functions: BTreeSet<(String, String)> = BTreeSet::new();
        let mut untagged_functions: BTreeSet<String> = BTreeSet::new();
        let mut def_env = crate::parser::Environment {
            variables: HashMap::new(),
            functions: HashMap::new(),
            tags: Default::default(),
            tagged_functions: Default::default(),
        };
        for (line_no, line) in &lines {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if crate::parser::is_def_start(line) {
                let (expr, _) = crate::parser::parse_def(line, 0, &mut def_env)
                    .map_err(|e| parse_error_at(*line_no, line, &e))?;
                match expr {
                    Expr::FunctionDef(name, params, body) => {
                        untagged_functions.insert(name.clone());
                        fn_defs.push((name, params, *body));
                    }
                    Expr::TaggedFunctionDef {
                        tag,
                        name,
                        params,
                        body,
                    } => {
                        tagged_functions.insert((tag, name.clone()));
                        fn_defs.push((name, params, *body));
                    }
                    Expr::TagDef(_) => {}
                    _ => {
                        return Err(format!(
                            "parse error at line {line_no}: `def` did not produce a function definition"
                        ));
                    }
                }
            } else {
                let (expr, end) = crate::parser::parse_expr(line, 0)
                    .map_err(|e| parse_error_at(*line_no, line, &e))?;
                let trailing = line[end..].trim();
                if !trailing.is_empty() {
                    return Err(format!(
                        "parse error at line {line_no}: trailing input after expression: `{trailing}`\n  {line_no} | {line}"
                    ));
                }
                body_lines.push(expr);
            }
        }
        // A top-level `let(x = ...)` with no body is a statement binding:
        // wrap the following top-level statements in its scope so `x` is
        // visible to them.
        body_lines = fold_top_level_lets(body_lines);
        // Part 7: resolve the ecosystem once, not per call. Bare `name(args)`
        // calls that name a stolen library member (or alias) are rewritten to
        // explicit `ForeignCall`s here, through the same `resolve` pass the
        // interpreter uses. Explicit `f()@lang` is left untouched.
        let all_exprs: Vec<Expr> = fn_defs
            .iter()
            .map(|(n, p, b)| Expr::FunctionDef(n.clone(), p.clone(), Box::new(b.clone())))
            .chain(body_lines.iter().cloned())
            .collect();
        let scope = crate::resolve::build_scope(&all_exprs, None)
            .map_err(|e| format!("resolve error: {}", e))?;
        let stolen_languages: BTreeSet<String> = scope
            .steals
            .iter()
            .chain(scope.uses.iter())
            .map(|s| crate::resolve::language_key(&s.language))
            .collect();
        if !scope.steals.is_empty() || !scope.uses.is_empty() {
            let mut press = crate::resolve::press_fn_names(&fn_defs);
            for n in crate::resolve::toplevel_bound_names(&body_lines) {
                press.insert(n);
            }
            let mut rewritten_defs = Vec::with_capacity(fn_defs.len());
            for (name, params, body) in fn_defs {
                let wrapped = Expr::FunctionDef(name, params, Box::new(body));
                match crate::resolve::rewrite_expr(wrapped, &scope, &press)
                    .map_err(|e| format!("resolve error: {}", e))?
                {
                    Expr::FunctionDef(n, p, b) => rewritten_defs.push((n, p, *b)),
                    _ => unreachable!(),
                }
            }
            fn_defs = rewritten_defs;
            body_lines = body_lines
                .into_iter()
                .map(|e| crate::resolve::rewrite_expr(e, &scope, &press))
                .collect::<Result<_, _>>()
                .map_err(|e| format!("resolve error: {}", e))?;
        }
        crate::types::check_program(&fn_defs, &body_lines)?;
        let mut function_bodies: HashMap<String, Expr> = HashMap::new();
        let mut function_arity: HashMap<String, usize> = HashMap::new();
        for (name, params, body) in &fn_defs {
            function_bodies.insert(name.clone(), body.clone());
            function_arity.insert(name.clone(), params.len());
        }
        let param_kinds = infer_param_kinds(&fn_defs, &body_lines);
        let mut function_returns: HashMap<String, ReprKind> = HashMap::new();
        for (name, params, body) in &fn_defs {
            let mut env = HashMap::new();
            for (i, pname) in params.iter().enumerate() {
                let kind = param_kinds
                    .get(name)
                    .and_then(|v| v.get(i))
                    .copied()
                    .unwrap_or(ReprKind::Num);
                env.insert(pname.clone(), kind);
            }
            let kind = infer_kind(&function_returns, body, &env, &HashMap::new());
            function_returns.insert(name.clone(), kind);
        }
        for (_, _, body) in &fn_defs {
            validate_press_ui_runs(body, &fn_defs, &function_returns)?;
        }
        for expr in &body_lines {
            validate_press_ui_runs(expr, &fn_defs, &function_returns)?;
        }
        // Numeric ABI per function, exactly as `declare_function` decided it.
        let mut numeric_functions: HashMap<String, bool> = HashMap::new();
        for (name, params, _) in &fn_defs {
            let numeric = function_returns.get(name) == Some(&ReprKind::Num)
                && params.iter().enumerate().all(|(i, _)| {
                    param_kinds
                        .get(name)
                        .and_then(|v| v.get(i))
                        .copied()
                        .unwrap_or(ReprKind::Num)
                        == ReprKind::Num
                });
            numeric_functions.insert(name.clone(), numeric);
        }
        fn calls_named(expr: &Expr, name: &str) -> bool {
            match expr {
                Expr::FunctionCall(n, args) => n == name || args.iter().any(|a| calls_named(a, name)),
                Expr::Number(_)
                | Expr::String(_)
                | Expr::Boolean(_)
                | Expr::Null
                | Expr::Variable(_)
                | Expr::Steal { .. }
                | Expr::Use { .. }
                | Expr::TagDef(_)
                | Expr::Import { .. } => false,
                Expr::Neg(e) | Expr::Return(e) | Expr::Update { value: e, .. } => calls_named(e, name),
                Expr::BinaryOp { left, right, .. } => {
                    calls_named(left, name) || calls_named(right, name)
                }
                Expr::Let { bindings, body } => {
                    bindings
                        .iter()
                        .filter_map(|b| b.default.as_ref())
                        .any(|d| calls_named(d, name))
                        || calls_named(body, name)
                }
                Expr::IfCond(c, t, e) => {
                    calls_named(c, name)
                        || calls_named(t, name)
                        || e.as_ref().is_some_and(|b| calls_named(b, name))
                }
                Expr::Loop { condition, body }
                | Expr::Try {
                    body,
                    handler: condition,
                } => calls_named(condition, name) || calls_named(body, name),
                Expr::ForeignCall { args, .. } => args.iter().any(|a| calls_named(a, name)),
                Expr::Block(exprs) => exprs.iter().any(|e| calls_named(e, name)),
                Expr::Object(pairs) => pairs.iter().any(|(_, v)| calls_named(v, name)),
                Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
                    calls_named(body, name)
                }
            }
        }
        fn collect_spawns(expr: &Expr, out: &mut std::collections::BTreeSet<String>) {
            match expr {
                Expr::FunctionCall(name, args) => {
                    if name == "spawn" {
                        if let Some(Expr::Variable(target)) = args.first() {
                            out.insert(target.clone());
                        }
                    }
                    for a in args {
                        collect_spawns(a, out);
                    }
                }
                Expr::Number(_)
                | Expr::String(_)
                | Expr::Boolean(_)
                | Expr::Null
                | Expr::Variable(_)
                | Expr::Steal { .. }
                | Expr::Use { .. }
                | Expr::TagDef(_)
                | Expr::Import { .. } => {}
                Expr::Neg(e) | Expr::Return(e) | Expr::Update { value: e, .. } => {
                    collect_spawns(e, out)
                }
                Expr::BinaryOp { left, right, .. } => {
                    collect_spawns(left, out);
                    collect_spawns(right, out);
                }
                Expr::Let { bindings, body } => {
                    for b in bindings {
                        if let Some(d) = &b.default {
                            collect_spawns(d, out);
                        }
                    }
                    collect_spawns(body, out);
                }
                Expr::IfCond(c, t, e) => {
                    collect_spawns(c, out);
                    collect_spawns(t, out);
                    if let Some(e) = e {
                        collect_spawns(e, out);
                    }
                }
                Expr::Loop { condition, body }
                | Expr::Try {
                    body,
                    handler: condition,
                } => {
                    collect_spawns(condition, out);
                    collect_spawns(body, out);
                }
                Expr::ForeignCall { args, .. } => {
                    for a in args {
                        collect_spawns(a, out);
                    }
                }
                Expr::Block(exprs) => {
                    for e in exprs {
                        collect_spawns(e, out);
                    }
                }
                Expr::Object(pairs) => {
                    for (_, v) in pairs {
                        collect_spawns(v, out);
                    }
                }
                Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
                    collect_spawns(body, out)
                }
            }
        }
        let mut spawn_set = std::collections::BTreeSet::new();
        for (_, _, b) in &fn_defs {
            collect_spawns(b, &mut spawn_set);
        }
        for e in &body_lines {
            collect_spawns(e, &mut spawn_set);
        }
        let spawn_targets: Vec<String> = spawn_set.into_iter().collect();
        let uses_free =
            fn_defs.iter().any(|(_, _, b)| calls_named(b, "free"))
                || body_lines.iter().any(|e| calls_named(e, "free"));
        let uses_tidy = fn_defs.iter().any(|(_, _, b)| {
            calls_named(b, "tidy") || calls_named(b, "gc")
        }) || body_lines
            .iter()
            .any(|e| calls_named(e, "tidy") || calls_named(e, "gc"));
        let arc_atomic = !spawn_targets.is_empty();
        Ok(Analysis {
            spawn_targets,
            arc_atomic,
            uses_free,
            uses_tidy,
            fn_defs,
            body_lines,
            function_bodies,
            function_arity,
            param_kinds,
            function_returns,
            numeric_functions,
            stolen_languages,
            tagged_functions,
            untagged_functions,
        })
    }
}

/// Representation of an expression: numeric, boolean, or boxed press_val.
/// Mirrors the old `Codegen::infer_kind`.
pub(crate) fn infer_kind(
    function_returns: &HashMap<String, ReprKind>,
    expr: &Expr,
    env: &HashMap<String, ReprKind>,
    mutable_slots: &HashMap<String, ()>,
) -> ReprKind {
    match expr {
        Expr::Number(_) | Expr::Neg(_) => ReprKind::Num,
        Expr::Boolean(_) => ReprKind::Bool,
        Expr::String(_)
        | Expr::Null
        | Expr::Object(_)
        | Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::Import { .. }
        | Expr::Loop { .. }
        | Expr::ForeignCall { .. }
        | Expr::TagDef(_)
        | Expr::FunctionDef(..)
        | Expr::TaggedFunctionDef { .. } => ReprKind::Boxed,
        Expr::Variable(name) => {
            if mutable_slots.contains_key(name) {
                ReprKind::Boxed
            } else {
                env.get(name).copied().unwrap_or(ReprKind::Boxed)
            }
        }
        Expr::BinaryOp { op, .. } => {
            if Codegen::comparison_op(op).is_some() {
                ReprKind::Bool
            } else {
                ReprKind::Num
            }
        }
        Expr::FunctionCall(name, _) => match name.as_str() {
            "len" => ReprKind::Num,
            "arr" | "get" | "set" | "free" | "tidy" | "gc" | "spawn" | "join" | "host_callback" => {
                ReprKind::Boxed
            }
            _ => function_returns.get(name).copied().unwrap_or(ReprKind::Num),
        },
        Expr::Let { bindings, body } => {
            let mut inner = env.clone();
            for b in bindings {
                let kind = b
                    .default
                    .as_ref()
                    .map(|d| infer_kind(function_returns, d, &inner, mutable_slots))
                    .unwrap_or(ReprKind::Boxed);
                inner.insert(b.name.clone(), kind);
            }
            infer_kind(function_returns, body, &inner, mutable_slots)
        }
        Expr::Try { body, handler } => Codegen::join_kinds(
            infer_kind(function_returns, body, env, mutable_slots),
            infer_kind(function_returns, handler, env, mutable_slots),
        ),
        Expr::IfCond(_, then_b, else_b) => {
            let t = infer_kind(function_returns, then_b, env, mutable_slots);
            let e = else_b
                .as_ref()
                .map(|b| infer_kind(function_returns, b, env, mutable_slots))
                .unwrap_or(ReprKind::Boxed);
            Codegen::join_kinds(t, e)
        }
        Expr::Block(exprs) => exprs
            .last()
            .map(|e| infer_kind(function_returns, e, env, mutable_slots))
            .unwrap_or(ReprKind::Boxed),
        Expr::Update { value, .. } | Expr::Return(value) => {
            infer_kind(function_returns, value, env, mutable_slots)
        }
    }
}

/// Walk call sites once to decide which parameters are known-numeric.
/// A parameter used only with numeric arguments can enter as a raw f64.
fn infer_param_kinds(
    fn_defs: &[(String, Vec<String>, Expr)],
    body_lines: &[Expr],
) -> HashMap<String, Vec<ReprKind>> {
    let mut kinds: HashMap<String, Vec<ReprKind>> = HashMap::new();
    for (_name, params, body) in fn_defs {
        let mut env = HashMap::new();
        for p in params {
            env.insert(p.clone(), ReprKind::Num);
        }
        visit_calls(body, &mut env, &mut kinds);
    }
    let mut env = HashMap::new();
    for expr in body_lines {
        visit_calls(expr, &mut env, &mut kinds);
    }
    kinds
}

/// Helper used by `infer_param_kinds` for nested expressions.
fn visit_calls(
    expr: &Expr,
    env: &mut HashMap<String, ReprKind>,
    kinds: &mut HashMap<String, Vec<ReprKind>>,
) {
    match expr {
        Expr::FunctionCall(name, args) => {
            for a in args {
                visit_calls(a, env, kinds);
            }
            // Native array builtins are not user functions; don't pollute param inference.
            if matches!(
                name.as_str(),
                "arr"
                    | "len"
                    | "get"
                    | "set"
                    | "free"
                    | "tidy"
                    | "gc"
                    | "band"
                    | "bor"
                    | "bxor"
                    | "bnot"
                    | "shl"
                    | "shr"
                    | "hash"
                    | "spawn"
                    | "join"
                    | "host_callback"
            ) {
                return;
            }
            let arg_kinds: Vec<_> = args
                .iter()
                .map(|a| infer_kind(&HashMap::new(), a, env, &HashMap::new()))
                .collect();
            let slot = kinds.entry(name.clone()).or_default();
            for (i, kind) in arg_kinds.into_iter().enumerate() {
                if slot.len() <= i {
                    slot.resize(i + 1, ReprKind::Num);
                }
                if slot[i] != kind {
                    slot[i] = ReprKind::Boxed;
                }
            }
        }
        Expr::Let { bindings, body } => {
            let mut inner = env.clone();
            for b in bindings {
                let kind = b
                    .default
                    .as_ref()
                    .map(|d| infer_kind(&HashMap::new(), d, &inner, &HashMap::new()))
                    .unwrap_or(ReprKind::Boxed);
                inner.insert(b.name.clone(), kind);
            }
            visit_calls(body, &mut inner, kinds);
        }
        Expr::Neg(e) | Expr::Return(e) => visit_calls(e, env, kinds),
        Expr::BinaryOp { left, right, .. } => {
            visit_calls(left, env, kinds);
            visit_calls(right, env, kinds);
        }
        Expr::IfCond(c, t, e) => {
            visit_calls(c, env, kinds);
            visit_calls(t, env, kinds);
            if let Some(e) = e {
                visit_calls(e, env, kinds);
            }
        }
        Expr::Loop { condition, body } => {
            visit_calls(condition, env, kinds);
            visit_calls(body, env, kinds);
        }
        Expr::Try { body, handler } => {
            visit_calls(body, env, kinds);
            let mut inner = env.clone();
            inner.insert("err".to_string(), ReprKind::Boxed);
            visit_calls(handler, &mut inner, kinds);
        }
        Expr::Block(exprs) => {
            for e in exprs {
                visit_calls(e, env, kinds);
            }
        }
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                visit_calls(v, env, kinds);
            }
        }
        Expr::Update { value, .. } => visit_calls(value, env, kinds),
        Expr::FunctionDef(_, params, body) | Expr::TaggedFunctionDef { params, body, .. } => {
            let mut inner = env.clone();
            for p in params {
                inner.insert(p.clone(), ReprKind::Num);
            }
            visit_calls(body, &mut inner, kinds);
        }
        Expr::ForeignCall { args, .. } => {
            for a in args {
                visit_calls(a, env, kinds);
            }
        }
        Expr::Variable(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::TagDef(_)
        | Expr::Import { .. } => {}
    }
}

/// Fold top-level bodyless `let(...)` statements so each one scopes the
/// statements that follow it. `let(x = 10)` followed by `if(...)` becomes
/// `let(x = 10; if(...))`.
fn fold_top_level_lets(lines: Vec<Expr>) -> Vec<Expr> {
    let mut out = Vec::new();
    let mut iter = lines.into_iter();
    while let Some(expr) = iter.next() {
        if let Expr::Let { bindings, body } = expr {
            if matches!(*body, Expr::Null) {
                let rest: Vec<Expr> = iter.collect();
                let body = if rest.is_empty() {
                    Expr::Null
                } else {
                    let mut rest = fold_top_level_lets(rest);
                    if rest.len() == 1 {
                        rest.pop().unwrap()
                    } else {
                        Expr::Block(rest)
                    }
                };
                out.push(Expr::Let {
                    bindings,
                    body: Box::new(body),
                });
                return out;
            }
            out.push(Expr::Let {
                bindings,
                body,
            });
        } else {
            out.push(expr);
        }
    }
    out
}
