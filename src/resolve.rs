//! One shared foreign-name resolver (Part 7).
//!
//! `steal( lib @ lang [as alias] )` and `use( lib @ lang )` are *bindings*,
//! resolved once per module — not once per call. Both codegen and the
//! interpreter build the same [`Scope`] from the same AST and resolve bare
//! `name(args)` calls through it, so they cannot drift.
//!
//! Resolution order, first match wins:
//! 1. a press name in scope (def'd function, builtin, or bound variable),
//! 2. a local `as` alias,
//! 3. the head of a `steal(...)` library (`steal( numpy @ python )` binds
//!    `numpy.*`: members of the stolen library are callable bare),
//! 4. a member of a `use(...)`,
//! 5. otherwise: compile error listing candidates as "did you mean", never
//!    a guess.
//!
//! Ambiguity (two steals both able to serve a bare name) is a compile error,
//! not a precedence rule. An explicit `name(args)@lang` suffix always wins
//! over inference and is left untouched by the rewrite.

use crate::expr::Expr;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Canonical, case-folded key for a language tag (`py` -> `python`).
/// Unknown custom tags keep their lowercased spelling.
pub fn language_key(language: &str) -> String {
    crate::ecosystem::resolve_language(language)
        .map(|def| def.key.to_ascii_lowercase())
        .unwrap_or_else(|_| language.to_ascii_lowercase())
}

/// Where a resolved name points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub library: String,
    pub language: String,
}

/// One `steal()` binding in a module.
#[derive(Debug, Clone)]
pub struct StealBinding {
    pub library: String,
    pub language: String,
    pub alias: Option<String>,
}

/// The resolved ecosystem of one module: every steal, use, and (when index
/// data exists) known member list.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub steals: Vec<StealBinding>,
    pub uses: Vec<StealBinding>,
    /// `language -> library -> members`, from `pressINDEX/<lang>/<lib>.json`
    /// when present. Missing files simply mean "members unknown".
    pub members: HashMap<(String, String), Vec<String>>,
}

/// Builtins are always press-scope names, never foreign.
/// Native press builtins, lowered by codegen itself (see `compile_expr`'s
/// builtin dispatch). They must never resolve to a stolen library member:
/// with a steal in scope and no index data, `resolve_call` would otherwise
/// bind e.g. `spawn(...)` to the library, which cannot even compile (its
/// first argument is a function name, not a value). Keep this list in sync
/// with codegen's builtin dispatch.
const BUILTINS: [&str; 17] = [
    "arr", "len", "get", "set", "free", "tidy", "gc", "band", "bor", "bxor", "bnot", "shl", "shr",
    "hash", "spawn", "join", "host_callback",
];

/// Native press builtins, in declaration order. Public so agent-facing
/// documentation stays in sync with codegen's builtin dispatch.
pub fn builtin_names() -> &'static [&'static str] {
    &BUILTINS
}

/// Collect every `Steal`/`Use` node in `exprs` (including ones nested in
/// `def`/`let`/`if`/`loop`/block bodies) and build the module [`Scope`].
/// `index_dir` is the optional `pressINDEX` root; absent files are ignored.
pub fn build_scope(exprs: &[Expr], index_dir: Option<&std::path::Path>) -> Result<Scope, String> {
    let mut scope = Scope::default();
    for e in exprs {
        collect_bindings(e, &mut scope);
    }
    // `steal(*AUTO*)` / `steal(*AUTO* @ lang)` expands to the modules used by
    // calls in this module.
    let auto = crate::auto_steal::scan_auto(exprs);
    if auto.present {
        for (language, modules) in &auto.modules {
            for module in modules.keys() {
                if !scope.steals.iter().any(|s| {
                    language_key(&s.language) == language_key(language) && s.library == *module
                }) {
                    scope.steals.push(StealBinding {
                        library: module.clone(),
                        language: language.clone(),
                        alias: None,
                    });
                }
            }
        }
    }
    // Duplicate aliases are a compile error: they can never resolve.
    let mut seen_aliases = BTreeSet::new();
    for s in scope.steals.iter().chain(scope.uses.iter()) {
        if let Some(a) = &s.alias {
            if !seen_aliases.insert(a.clone()) {
                return Err(format!("duplicate alias `{}`", a));
            }
        }
    }
    if let Some(dir) = index_dir {
        for s in scope.steals.iter().chain(scope.uses.iter()) {
            let path = dir.join(&s.language).join(format!("{}.json", s.library));
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(m) = v.get("members").and_then(|m| m.as_array()) {
                        let names: Vec<String> = m
                            .iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect();
                        scope
                            .members
                            .insert((s.language.clone(), s.library.clone()), names);
                    }
                }
            }
        }
    }
    Ok(scope)
}

fn collect_bindings(expr: &Expr, scope: &mut Scope) {
    match expr {
        Expr::Steal {
            library,
            language,
            alias,
            ..
        } => {
            if !crate::auto_steal::is_auto_library(library) {
                scope.steals.push(StealBinding {
                    library: library.clone(),
                    language: language.clone(),
                    alias: alias.clone(),
                });
            }
        }
        Expr::Use { library, language } => scope.uses.push(StealBinding {
            library: library.clone(),
            language: language.clone(),
            alias: None,
        }),
        Expr::FunctionDef(_, _, body) | Expr::TaggedFunctionDef { body, .. } => {
            collect_bindings(body, scope)
        }
        Expr::TagDef(_) => {}
        Expr::Let { bindings, body } => {
            for b in bindings {
                if let Some(v) = &b.default {
                    collect_bindings(v, scope);
                }
            }
            collect_bindings(body, scope);
        }
        Expr::IfCond(c, t, e) => {
            collect_bindings(c, scope);
            collect_bindings(t, scope);
            if let Some(e) = e {
                collect_bindings(e, scope);
            }
        }
        Expr::Loop { condition, body } => {
            collect_bindings(condition, scope);
            collect_bindings(body, scope);
        }
        Expr::Try { body, handler } => {
            collect_bindings(body, scope);
            collect_bindings(handler, scope);
        }
        Expr::Block(items) => {
            for it in items {
                collect_bindings(it, scope);
            }
        }
        Expr::FunctionCall(_, args) | Expr::ForeignCall { args, .. } => {
            for a in args {
                collect_bindings(a, scope);
            }
        }
        Expr::Neg(e) | Expr::Return(e) => collect_bindings(e, scope),
        Expr::BinaryOp { left, right, .. } => {
            collect_bindings(left, scope);
            collect_bindings(right, scope);
        }
        Expr::Update { value, .. } => collect_bindings(value, scope),
        Expr::Import { functions, .. } => {
            for f in functions.values() {
                collect_bindings(&f.body, scope);
            }
        }
        Expr::Object(pairs) => {
            for (_, v) in pairs {
                collect_bindings(v, scope);
            }
        }
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_)
        | Expr::TagDef(_) => {}
    }
}

/// Resolve one bare call name against the scope.
///
/// `press_names` holds every name that is definitely press: def'd functions,
/// builtins, and bound variables. Returns `Ok(None)` when the name is press
/// (leave the call alone) or `Ok(Some(target))` for a foreign target.
/// `Err` is an ambiguity/unknown error with "did you mean" candidates.
pub fn resolve_call(
    name: &str,
    scope: &Scope,
    press_names: &BTreeSet<String>,
) -> Result<Option<Target>, String> {
    // 1. press names in scope win over everything.
    if press_names.contains(name) || BUILTINS.contains(&name) {
        return Ok(None);
    }
    // 2. a local `as` alias.
    for s in scope.steals.iter().chain(scope.uses.iter()) {
        if s.alias.as_deref() == Some(name) {
            return Ok(Some(Target {
                library: s.library.clone(),
                language: s.language.clone(),
            }));
        }
    }
    // Calls can name their module directly: `fmt.Println`, `math.sqrt`, and
    // `fs.readFileSync` bind to the matching stolen module for that language.
    let matches = |s: &&StealBinding| {
        crate::auto_steal::module_for_call_in_language(&s.language, name).is_some_and(
            |(module, _)| {
                module == s.library
                    || s.library.rsplit('/').next() == Some(module.as_str())
            },
        )
    };
    let steal_hits: Vec<&StealBinding> = scope.steals.iter().filter(matches).collect();
    if steal_hits.len() == 1 {
        return Ok(Some(Target {
            library: steal_hits[0].library.clone(),
            language: steal_hits[0].language.clone(),
        }));
    }
    if steal_hits.len() > 1 {
        return Err(ambiguity_error(name, &steal_hits));
    }
    let use_hits: Vec<&StealBinding> = scope.uses.iter().filter(matches).collect();
    if use_hits.len() == 1 {
        return Ok(Some(Target {
            library: use_hits[0].library.clone(),
            language: use_hits[0].language.clone(),
        }));
    }
    if use_hits.len() > 1 {
        return Err(ambiguity_error(name, &use_hits));
    }
    // 3+4. steal heads and use members. A library serves a bare name when the
    // name is a known member (index data) or, when no steal in the module has
    // index data at all, when the name is not press (single-ecosystem modules
    // like Pong: one steal binds `lib.*`).
    let any_indexed = scope.steals.iter().chain(scope.uses.iter()).any(|s| {
        scope
            .members
            .get(&(s.language.clone(), s.library.clone()))
            .is_some_and(|members| !members.is_empty())
    });
    let mut candidates: Vec<(&StealBinding, u8)> = Vec::new();
    for s in &scope.steals {
        if member_hit(scope, s, name, any_indexed) {
            candidates.push((s, 0));
        }
    }
    for u in &scope.uses {
        if member_hit(scope, u, name, any_indexed) {
            candidates.push((u, 1));
        }
    }
    match candidates.len() {
        0 => Err(unknown_error(name, scope)),
        1 => Ok(Some(Target {
            library: candidates[0].0.library.clone(),
            language: candidates[0].0.language.clone(),
        })),
        _ => {
            // Steal heads outrank use members; ambiguity within one rank errors.
            let best_rank = candidates.iter().map(|(_, r)| *r).min().unwrap();
            let best: Vec<_> = candidates.iter().filter(|(_, r)| *r == best_rank).collect();
            if best.len() == 1 {
                return Ok(Some(Target {
                    library: best[0].0.library.clone(),
                    language: best[0].0.language.clone(),
                }));
            }
            Err(ambiguity_error(
                name,
                &best.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            ))
        }
    }
}

fn member_hit(scope: &Scope, s: &StealBinding, name: &str, any_indexed: bool) -> bool {
    let last = name.rsplit('.').next().unwrap_or(name);
    match scope.members.get(&(s.language.clone(), s.library.clone())) {
        Some(members) if !members.is_empty() => {
            members.iter().any(|m| m == name || m == last)
        }
        _ => !any_indexed,
    }
}

fn heads_and_aliases(scope: &Scope) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in scope.steals.iter().chain(scope.uses.iter()) {
        out.push(format!("{}@{}", s.library, s.language));
        if let Some(a) = &s.alias {
            out.push(format!("{} (alias)", a));
        }
    }
    out.sort();
    out.dedup();
    out
}

fn unknown_error(name: &str, scope: &Scope) -> String {
    let cands = heads_and_aliases(scope);
    if cands.is_empty() {
        format!(
            "unknown function `{}`: no steal() in scope; add e.g. steal( lib @ lang )",
            name
        )
    } else {
        format!(
            "unknown function `{}`: did you mean one of {}? (explicit `{}()@lang` overrides inference)",
            name,
            cands.join(", "),
            name
        )
    }
}

fn ambiguity_error(name: &str, claimants: &[&StealBinding]) -> String {
    let mut who: Vec<String> = claimants
        .iter()
        .map(|s| format!("{}@{}", s.library, s.language))
        .collect();
    who.sort();
    who.dedup();
    format!(
        "ambiguous `{}`: claimed by {}; add `as` aliases or call explicitly as `{}()@lang`",
        name,
        who.join(" and "),
        name
    )
}

/// Rewrite every bare `FunctionCall` in `expr` that resolves to foreign into
/// an explicit `ForeignCall`. Press calls, existing `ForeignCall`s (explicit
/// `@lang` overrides), and nested positions are handled recursively.
pub fn rewrite_expr(
    expr: Expr,
    scope: &Scope,
    press_names: &BTreeSet<String>,
) -> Result<Expr, String> {
    match expr {
        Expr::FunctionCall(name, args) => {
            let args: Result<Vec<Expr>, String> = args
                .into_iter()
                .map(|a| rewrite_expr(a, scope, press_names))
                .collect();
            let args = args?;
            match resolve_call(&name, scope, press_names)? {
                Some(t) => Ok(Expr::ForeignCall {
                    function: name,
                    args,
                    language: t.language,
                }),
                None => Ok(Expr::FunctionCall(name, args)),
            }
        }
        Expr::Block(items) => Ok(Expr::Block(
            items
                .into_iter()
                .map(|e| rewrite_expr(e, scope, press_names))
                .collect::<Result<_, _>>()?,
        )),
        Expr::Let { bindings, body } => {
            let bindings = bindings
                .into_iter()
                .map(|mut b| {
                    b.default = b
                        .default
                        .map(|d| rewrite_expr(d, scope, press_names))
                        .transpose()?;
                    Ok(b)
                })
                .collect::<Result<_, String>>()?;
            Ok(Expr::Let {
                bindings,
                body: Box::new(rewrite_expr(*body, scope, press_names)?),
            })
        }
        Expr::IfCond(c, t, e) => Ok(Expr::IfCond(
            Box::new(rewrite_expr(*c, scope, press_names)?),
            Box::new(rewrite_expr(*t, scope, press_names)?),
            e.map(|x| rewrite_expr(*x, scope, press_names).map(Box::new))
                .transpose()?,
        )),
        Expr::Loop { condition, body } => Ok(Expr::Loop {
            condition: Box::new(rewrite_expr(*condition, scope, press_names)?),
            body: Box::new(rewrite_expr(*body, scope, press_names)?),
        }),
        Expr::Try { body, handler } => {
            let mut inner = press_names.clone();
            inner.insert("err".to_string());
            Ok(Expr::Try {
                body: Box::new(rewrite_expr(*body, scope, press_names)?),
                handler: Box::new(rewrite_expr(*handler, scope, &inner)?),
            })
        }
        Expr::FunctionDef(n, p, b) => {
            let mut inner = press_names.clone();
            for param in &p {
                inner.insert(param.clone());
            }
            Ok(Expr::FunctionDef(
                n,
                p,
                Box::new(rewrite_expr(*b, scope, &inner)?),
            ))
        }
        Expr::TaggedFunctionDef {
            tag,
            name,
            params,
            body,
        } => {
            let mut inner = press_names.clone();
            for param in &params {
                inner.insert(param.clone());
            }
            Ok(Expr::TaggedFunctionDef {
                tag,
                name,
                params,
                body: Box::new(rewrite_expr(*body, scope, &inner)?),
            })
        }
        Expr::TagDef(tag) => Ok(Expr::TagDef(tag)),
        Expr::Neg(e) => Ok(Expr::Neg(Box::new(rewrite_expr(*e, scope, press_names)?))),
        Expr::Update { name, value } => Ok(Expr::Update {
            name,
            value: Box::new(rewrite_expr(*value, scope, press_names)?),
        }),
        Expr::Return(e) => Ok(Expr::Return(Box::new(rewrite_expr(
            *e,
            scope,
            press_names,
        )?))),
        Expr::BinaryOp { op, left, right } => Ok(Expr::BinaryOp {
            op,
            left: Box::new(rewrite_expr(*left, scope, press_names)?),
            right: Box::new(rewrite_expr(*right, scope, press_names)?),
        }),
        Expr::ForeignCall {
            function,
            args,
            language,
        } => {
            let args = args
                .into_iter()
                .map(|a| rewrite_expr(a, scope, press_names))
                .collect::<Result<_, _>>()?;
            Ok(Expr::ForeignCall {
                function,
                args,
                language,
            })
        }
        other => Ok(other),
    }
}

/// Convenience: press names for a module = def'd functions + builtins are
/// handled by [`resolve_call`]; this collects the def'd function names.
pub fn press_fn_names(fn_defs: &[(String, Vec<String>, Expr)]) -> BTreeSet<String> {
    fn_defs.iter().map(|(n, _, _)| n.clone()).collect()
}

/// Top-level bound names (`let`/`update` at statement level) also shadow.
pub fn toplevel_bound_names(body_lines: &[Expr]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for e in body_lines {
        match e {
            Expr::Let { bindings, .. } => {
                for b in bindings {
                    out.insert(b.name.clone());
                }
            }
            Expr::Update { name, .. } => {
                out.insert(name.clone());
            }
            _ => {}
        }
    }
    out
}

/// Map form of a scope for the interpreter: alias/head -> target.
pub fn binding_map(scope: &Scope) -> BTreeMap<String, Target> {
    let mut map = BTreeMap::new();
    for s in scope.steals.iter().chain(scope.uses.iter()) {
        map.insert(
            s.library.clone(),
            Target {
                library: s.library.clone(),
                language: s.language.clone(),
            },
        );
        if let Some(a) = &s.alias {
            map.insert(
                a.clone(),
                Target {
                    library: s.library.clone(),
                    language: s.language.clone(),
                },
            );
        }
    }
    map
}
