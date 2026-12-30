//! Whole-program static type checker for Press.
//!
//! The language has no type annotations, so types are inferred with
//! unification variables. A program is rejected before codegen when an
//! operator, builtin, condition, or function call uses incompatible types.
//! Foreign calls are dynamically typed and produce `Any`, which acts as a
//! wildcard in local checks.

use std::collections::{HashMap, HashSet};

use crate::expr::{BinOp, Expr};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Var,
    Number,
    String,
    Bool,
    Null,
    Array,
    Object,
    Any,
}

#[derive(Clone)]
struct Sig {
    params: Vec<usize>,
    ret: usize,
}

struct TypeStore {
    parent: Vec<usize>,
    kind: Vec<Kind>,
    elem: Vec<usize>,
}

impl TypeStore {
    fn new() -> Self {
        Self {
            parent: Vec::new(),
            kind: Vec::new(),
            elem: Vec::new(),
        }
    }

    fn push(&mut self, kind: Kind, elem: usize) -> usize {
        let id = self.parent.len();
        self.parent.push(id);
        self.kind.push(kind);
        self.elem.push(elem);
        id
    }

    fn fresh_var(&mut self) -> usize {
        self.push(Kind::Var, 0)
    }

    fn make(&mut self, kind: Kind) -> usize {
        self.push(kind, 0)
    }

    fn fresh_array(&mut self) -> usize {
        let e = self.fresh_var();
        self.push(Kind::Array, e)
    }

    fn resolve(&mut self, mut id: usize) -> usize {
        while self.parent[id] != id {
            let next = self.parent[id];
            self.parent[id] = self.parent[next];
            id = next;
        }
        id
    }

    fn describe(&mut self, id: usize) -> String {
        let root = self.resolve(id);
        match self.kind[root] {
            Kind::Var => "unknown".to_string(),
            Kind::Number => "number".to_string(),
            Kind::String => "string".to_string(),
            Kind::Bool => "boolean".to_string(),
            Kind::Null => "null".to_string(),
            Kind::Array => "array".to_string(),
            Kind::Object => "object".to_string(),
            Kind::Any => "any".to_string(),
        }
    }

    fn mismatch(&mut self, expected: &str, found: usize, what: &str) -> String {
        format!(
            "type error: {}: expected {}, found {}",
            what,
            expected,
            self.describe(found)
        )
    }

    fn unify(&mut self, a: usize, b: usize, what: &str) -> Result<usize, String> {
        let ra = self.resolve(a);
        let rb = self.resolve(b);
        if ra == rb {
            return Ok(ra);
        }
        let ka = self.kind[ra];
        let kb = self.kind[rb];
        // `Any` (foreign results and unconstrained values) is a wildcard: it
        // accepts every other type without fixing the other side.
        if ka == Kind::Any {
            return Ok(rb);
        }
        if kb == Kind::Any {
            return Ok(ra);
        }
        match (ka, kb) {
            (Kind::Var, _) => {
                self.parent[ra] = rb;
                Ok(rb)
            }
            (_, Kind::Var) => {
                self.parent[rb] = ra;
                Ok(ra)
            }
            (Kind::Number, Kind::Number)
            | (Kind::String, Kind::String)
            | (Kind::Bool, Kind::Bool)
            | (Kind::Null, Kind::Null)
            | (Kind::Object, Kind::Object) => Ok(ra),
            (Kind::Array, Kind::Array) => {
                let ea = self.elem[ra];
                let eb = self.elem[rb];
                self.unify(ea, eb, what)?;
                Ok(ra)
            }
            _ => {
                let expected = self.describe(ra);
                Err(self.mismatch(&expected, rb, what))
            }
        }
    }
}

enum Coll {
    Array(usize),
    Object,
    Any,
}

struct Checker {
    ts: TypeStore,
    sigs: HashMap<String, Sig>,
    scopes: Vec<HashMap<String, usize>>,
    cur_ret: Option<usize>,
    checked_fns: HashSet<String>,
}

impl Checker {
    fn new(fn_defs: &[(String, Vec<String>, Expr)]) -> Result<Self, String> {
        let mut ck = Self {
            ts: TypeStore::new(),
            sigs: HashMap::new(),
            scopes: Vec::new(),
            cur_ret: None,
            checked_fns: HashSet::new(),
        };
        for (name, params, _) in fn_defs {
            if ck.sigs.contains_key(name) {
                continue;
            }
            let mut ptypes = Vec::with_capacity(params.len());
            for _ in params {
                ptypes.push(ck.ts.fresh_var());
            }
            let ret = ck.ts.fresh_var();
            ck.sigs.insert(name.clone(), Sig { params: ptypes, ret });
        }
        Ok(ck)
    }

    fn const_ty(&mut self, kind: Kind) -> usize {
        self.ts.make(kind)
    }

    fn any_ty(&mut self) -> usize {
        self.ts.make(Kind::Any)
    }

    fn lookup_var(&self, name: &str) -> Option<usize> {
        for scope in self.scopes.iter().rev() {
            if let Some(t) = scope.get(name) {
                return Some(*t);
            }
        }
        None
    }

    fn require_num(&mut self, t: usize, what: &str) -> Result<(), String> {
        let n = self.const_ty(Kind::Number);
        self.ts.unify(n, t, what)?;
        Ok(())
    }

    fn require_string(&mut self, t: usize, what: &str) -> Result<(), String> {
        let s = self.const_ty(Kind::String);
        self.ts.unify(s, t, what)?;
        Ok(())
    }

    fn require_condition(&mut self, t: usize, what: &str) -> Result<(), String> {
        let root = self.ts.resolve(t);
        match self.ts.kind[root] {
            Kind::Number | Kind::Bool | Kind::Any | Kind::Var => Ok(()),
            _ => Err(format!(
                "type error: {}: expected number or boolean, found {}",
                what,
                self.ts.describe(root)
            )),
        }
    }

    fn collection(&mut self, t: usize, what: &str) -> Result<Coll, String> {
        let root = self.ts.resolve(t);
        match self.ts.kind[root] {
            Kind::Array => Ok(Coll::Array(self.ts.elem[root])),
            Kind::Object => Ok(Coll::Object),
            Kind::Any => Ok(Coll::Any),
            Kind::Var => {
                let arr = self.ts.fresh_array();
                self.ts.unify(arr, root, what)?;
                let r = self.ts.resolve(arr);
                Ok(Coll::Array(self.ts.elem[r]))
            }
            _ => Err(self.ts.mismatch("array or object", root, what)),
        }
    }

    fn join(&mut self, a: usize, b: usize, what: &str) -> Result<usize, String> {
        let ra = self.ts.resolve(a);
        let rb = self.ts.resolve(b);
        if ra == rb {
            return Ok(ra);
        }
        let ka = self.ts.kind[ra];
        let kb = self.ts.kind[rb];
        if ka == Kind::Any {
            return Ok(rb);
        }
        if kb == Kind::Any {
            return Ok(ra);
        }
        if self.ts.unify(ra, rb, what).is_ok() {
            Ok(self.ts.resolve(ra))
        } else {
            // Press allows dynamically mixed branches (for example an `if`
            // that returns a number in one arm and a string in the other).
            // The merged value is dynamic rather than a compile error.
            Ok(self.ts.make(Kind::Any))
        }
    }

    fn call_sig(&mut self, name: &str, args: Vec<usize>, what: &str) -> Result<usize, String> {
        let sig = match self.sigs.get(name) {
            Some(s) => s.clone(),
            None => return Ok(self.any_ty()),
        };
        if args.len() != sig.params.len() {
            return Err(format!(
                "type error: {}: function `{}` expects {} argument(s), found {}",
                what,
                name,
                sig.params.len(),
                args.len()
            ));
        }
        for (i, (p, a)) in sig.params.iter().zip(args.iter()).enumerate() {
            self.ts
                .unify(*p, *a, &format!("argument {} of `{}`", i + 1, name))?;
        }
        Ok(sig.ret)
    }

    fn check_builtin(
        &mut self,
        name: &str,
        args: &[Expr],
        arg_tys: Vec<usize>,
    ) -> Result<Option<usize>, String> {
        let arity = |want: usize| -> Result<(), String> {
            if arg_tys.len() != want {
                Err(format!(
                    "type error: `{}` expects {} argument(s), found {}",
                    name,
                    want,
                    arg_tys.len()
                ))
            } else {
                Ok(())
            }
        };
        let result = match name {
            "arr" => {
                arity(1)?;
                self.require_num(arg_tys[0], "argument of `arr`")?;
                self.ts.fresh_array()
            }
            "len" => {
                arity(1)?;
                // `len` accepts arrays, objects and strings; an unconstrained
                // variable stays free so one helper can serve multiple kinds.
                let root = self.ts.resolve(arg_tys[0]);
                match self.ts.kind[root] {
                    Kind::Array | Kind::Object | Kind::String | Kind::Any | Kind::Var => {}
                    _ => {
                        return Err(self.ts.mismatch(
                            "array, object, or string",
                            root,
                            "argument of `len`",
                        ));
                    }
                }
                self.const_ty(Kind::Number)
            }
            "get" => {
                arity(2)?;
                match self.collection(arg_tys[0], "first argument of `get`")? {
                    Coll::Array(elem) => {
                        self.require_num(arg_tys[1], "key of `get` on an array")?;
                        elem
                    }
                    Coll::Object => {
                        self.require_string(arg_tys[1], "key of `get` on an object")?;
                        self.ts.fresh_var()
                    }
                    Coll::Any => self.ts.fresh_var(),
                }
            }
            "set" => {
                arity(3)?;
                match self.collection(arg_tys[0], "first argument of `set`")? {
                    Coll::Array(elem) => {
                        self.require_num(arg_tys[1], "key of `set` on an array")?;
                        self.ts
                            .unify(elem, arg_tys[2], "value stored in an array")?;
                    }
                    Coll::Object => {
                        self.require_string(arg_tys[1], "key of `set` on an object")?;
                    }
                    Coll::Any => {}
                }
                arg_tys[2]
            }
            "free" => {
                arity(1)?;
                self.any_ty()
            }
            "band" | "bor" | "bxor" | "shl" | "shr" => {
                arity(2)?;
                self.require_num(arg_tys[0], &format!("first argument of `{}`", name))?;
                self.require_num(arg_tys[1], &format!("second argument of `{}`", name))?;
                self.const_ty(Kind::Number)
            }
            "bnot" => {
                arity(1)?;
                self.require_num(arg_tys[0], "argument of `bnot`")?;
                self.const_ty(Kind::Number)
            }
            "hash" => {
                arity(1)?;
                self.const_ty(Kind::Number)
            }
            "spawn" => {
                if arg_tys.is_empty() {
                    return Err(
                        "type error: `spawn` expects a function name as its first argument"
                            .to_string(),
                    );
                }
                if let Some(Expr::Variable(target)) = args.first() {
                    if let Some(sig) = self.sigs.get(target).cloned() {
                        let given = arg_tys.len() - 1;
                        if sig.params.len() != given {
                            return Err(format!(
                                "type error: `spawn` target `{}` takes {} argument(s), got {}",
                                target,
                                sig.params.len(),
                                given
                            ));
                        }
                        for (i, (p, a)) in sig.params.iter().zip(arg_tys.iter().skip(1)).enumerate() {
                            self.ts.unify(
                                *p,
                                *a,
                                &format!("argument {} passed to `{}` by `spawn`", i + 1, target),
                            )?;
                        }
                    }
                }
                self.any_ty()
            }
            "join" => {
                arity(1)?;
                self.any_ty()
            }
            "host_callback" => {
                arity(1)?;
                self.require_string(arg_tys[0], "argument of `host_callback`")?;
                self.any_ty()
            }
            "sqrt" | "abs" | "floor" | "ceil" => {
                arity(1)?;
                self.require_num(arg_tys[0], &format!("argument of `{}`", name))?;
                self.const_ty(Kind::Number)
            }
            "min" | "max" => {
                arity(2)?;
                self.require_num(arg_tys[0], &format!("first argument of `{}`", name))?;
                self.require_num(arg_tys[1], &format!("second argument of `{}`", name))?;
                self.const_ty(Kind::Number)
            }
            "str_concat" => {
                arity(2)?;
                self.require_string(arg_tys[0], "first argument of `str_concat`")?;
                self.require_string(arg_tys[1], "second argument of `str_concat`")?;
                self.const_ty(Kind::String)
            }
            "str_upper" | "str_lower" | "str_trim" => {
                arity(1)?;
                self.require_string(arg_tys[0], &format!("argument of `{}`", name))?;
                self.const_ty(Kind::String)
            }
            "str_contains" | "str_starts" | "str_ends" => {
                arity(2)?;
                self.require_string(arg_tys[0], &format!("first argument of `{}`", name))?;
                self.require_string(arg_tys[1], &format!("second argument of `{}`", name))?;
                self.const_ty(Kind::Bool)
            }
            "str_substr" => {
                arity(3)?;
                self.require_string(arg_tys[0], "first argument of `str_substr`")?;
                self.require_num(arg_tys[1], "second argument of `str_substr`")?;
                self.require_num(arg_tys[2], "third argument of `str_substr`")?;
                self.const_ty(Kind::String)
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    fn check_expr(&mut self, expr: &Expr) -> Result<usize, String> {
        match expr {
            Expr::Number(_) => Ok(self.const_ty(Kind::Number)),
            Expr::String(_) => Ok(self.const_ty(Kind::String)),
            Expr::Boolean(_) => Ok(self.const_ty(Kind::Bool)),
            Expr::Null => Ok(self.const_ty(Kind::Null)),
            Expr::Object(_) => Ok(self.const_ty(Kind::Object)),
            Expr::Variable(name) => match self.lookup_var(name) {
                Some(t) => Ok(t),
                None => Err(format!("type error: unknown variable `{}`", name)),
            },
            Expr::Neg(e) => {
                let t = self.check_expr(e)?;
                self.require_num(t, "operand of unary `-`")?;
                Ok(self.const_ty(Kind::Number))
            }
            Expr::Let { bindings, body } => {
                self.scopes.push(HashMap::new());
                for b in bindings {
                    let t = match &b.default {
                        Some(d) => self.check_expr(d)?,
                        None => self.const_ty(Kind::Null),
                    };
                    self.scopes
                        .last_mut()
                        .expect("scope")
                        .insert(b.name.clone(), t);
                }
                let t = self.check_expr(body)?;
                self.scopes.pop();
                Ok(t)
            }
            Expr::FunctionDef(_, _, _) | Expr::TaggedFunctionDef { .. } | Expr::TagDef(_) => {
                Ok(self.const_ty(Kind::Null))
            }
            Expr::FunctionCall(name, args) => {
                if name == "spawn" {
                    if args.is_empty() {
                        return Err(
                            "type error: `spawn` expects a function name as its first argument"
                                .to_string(),
                        );
                    }
                    // The first argument names a Press function, not a value.
                    let mut arg_tys = vec![self.any_ty()];
                    for a in args.iter().skip(1) {
                        arg_tys.push(self.check_expr(a)?);
                    }
                    self.check_builtin(name, args, arg_tys)?;
                    return Ok(self.any_ty());
                }
                let mut arg_tys = Vec::with_capacity(args.len());
                for a in args {
                    arg_tys.push(self.check_expr(a)?);
                }
                if let Some(t) = self.check_builtin(name, args, arg_tys.clone())? {
                    return Ok(t);
                }
                self.call_sig(name, arg_tys, &format!("call to `{}`", name))
            }
            Expr::IfCond(cond, then_b, else_b) => {
                let ct = self.check_expr(cond)?;
                self.require_condition(ct, "`if` condition")?;
                let tt = self.check_expr(then_b)?;
                match else_b {
                    Some(e) => {
                        let et = self.check_expr(e)?;
                        self.join(tt, et, "branches of `if`")
                    }
                    None => Ok(tt),
                }
            }
            Expr::Try { body, handler } => {
                let bt = self.check_expr(body)?;
                self.scopes.push(HashMap::new());
                let err_t = self.const_ty(Kind::String);
                self.scopes
                    .last_mut()
                    .expect("scope")
                    .insert("err".to_string(), err_t);
                let ht = self.check_expr(handler)?;
                self.scopes.pop();
                self.join(bt, ht, "branches of `try`")
            }
            Expr::ForeignCall {
                function,
                args,
                language: _,
            } => {
                let mut arg_tys = Vec::with_capacity(args.len());
                for a in args {
                    arg_tys.push(self.check_expr(a)?);
                }
                // A tagged Press function call (`f(x)@tag`) shares this AST
                // shape with foreign calls. If a Press function has this name,
                // type it like a normal call.
                if self.sigs.contains_key(function) {
                    self.call_sig(function, arg_tys, &format!("call to `{}`", function))
                } else {
                    Ok(self.any_ty())
                }
            }
            Expr::Steal { .. } | Expr::Use { .. } | Expr::Import { .. } => {
                Ok(self.const_ty(Kind::Null))
            }
            Expr::Loop { condition, body } => {
                let ct = self.check_expr(condition)?;
                self.require_condition(ct, "`loop` condition")?;
                self.check_expr(body)?;
                Ok(self.any_ty())
            }
            Expr::Block(exprs) => {
                let mut last = self.const_ty(Kind::Null);
                for e in exprs {
                    last = self.check_expr(e)?;
                }
                Ok(last)
            }
            Expr::BinaryOp { op, left, right } => {
                let lt = self.check_expr(left)?;
                let rt = self.check_expr(right)?;
                let what = format!("operands of `{}`", op.symbol());
                self.require_num(lt, &format!("{} (left)", what))?;
                self.require_num(rt, &format!("{} (right)", what))?;
                match op {
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        Ok(self.const_ty(Kind::Bool))
                    }
                    _ => Ok(self.const_ty(Kind::Number)),
                }
            }
            Expr::Update { name, value } => {
                let vt = self.check_expr(value)?;
                if let Some(old) = self.lookup_var(name) {
                    self.ts
                        .unify(old, vt, &format!("assignment to variable `{}`", name))?;
                } else if let Some(root_scope) = self.scopes.first_mut() {
                    root_scope.insert(name.clone(), vt);
                }
                Ok(vt)
            }
            Expr::Return(e) => {
                let t = self.check_expr(e)?;
                if let Some(ret) = self.cur_ret {
                    self.ts.unify(ret, t, "return value")?;
                }
                Ok(self.any_ty())
            }
        }
    }

    fn check_function(
        &mut self,
        name: &str,
        params: &[String],
        body: &Expr,
    ) -> Result<(), String> {
        if !self.checked_fns.insert(name.to_string()) {
            return Ok(());
        }
        let sig = match self.sigs.get(name) {
            Some(s) => s.clone(),
            None => return Ok(()),
        };
        let mut scope = HashMap::new();
        for (i, p) in params.iter().enumerate() {
            let ty = sig.params.get(i).copied().unwrap_or_else(|| self.ts.fresh_var());
            scope.insert(p.clone(), ty);
        }
        let saved_scopes = std::mem::replace(&mut self.scopes, vec![scope]);
        let saved_ret = self.cur_ret.replace(sig.ret);
        let result = (|| -> Result<(), String> {
            let body_ty = self.check_expr(body)?;
            self.ts
                .unify(sig.ret, body_ty, &format!("return value of `{}`", name))?;
            Ok(())
        })();
        self.scopes = saved_scopes;
        self.cur_ret = saved_ret;
        result
    }
}

/// Check one REPL input against `fn_defs`. Names in `known_vars` are already
/// bound in the REPL and are treated as dynamic (`Any`).
pub fn check_input(
    fn_defs: &[(String, Vec<String>, Expr)],
    known_vars: &[String],
    expr: &Expr,
) -> Result<(), String> {
    let mut ck = Checker::new(fn_defs)?;
    for (name, params, body) in fn_defs {
        ck.check_function(name, params, body)?;
    }
    ck.scopes = vec![known_vars
        .iter()
        .map(|name| (name.clone(), ck.ts.make(Kind::Any)))
        .collect()];
    ck.cur_ret = None;
    ck.check_expr(expr)?;
    Ok(())
}

/// Check `fn_defs` and top-level `body_lines` for static type errors.
pub fn check_program(
    fn_defs: &[(String, Vec<String>, Expr)],
    body_lines: &[Expr],
) -> Result<(), String> {
    let mut ck = Checker::new(fn_defs)?;
    for (name, params, body) in fn_defs {
        ck.check_function(name, params, body)?;
    }
    ck.scopes = vec![HashMap::new()];
    ck.cur_ret = None;
    for expr in body_lines {
        ck.check_expr(expr)?;
    }
    Ok(())
}
