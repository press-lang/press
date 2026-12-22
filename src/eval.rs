use crate::expr::{BinOp, Expr, Value};
use crate::parser::Environment;
use crate::value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Interpreter-side foreign-library resolution is no longer the integration
/// point. The compiled binary routes `func(args)@lang` through
/// `press_foreign` (and `steal{}` through `press_steal`) in
/// `src/codegen.rs`. This module only keeps a small parse-time registry
/// shape so the AST still compiles; it is not used by the runtime.
#[derive(Debug, Clone, Default)]
pub struct ForeignRegistry {
    #[allow(dead_code)]
    pub libraries: Vec<(String, String)>,
}

pub struct Interp {
    pub env: Environment,
    #[allow(dead_code)]
    pub foreign: ForeignRegistry,
    /// Module scope built by `crate::resolve::build_scope`, shared with
    /// codegen so both resolve bare foreign calls identically.
    pub scope: crate::resolve::Scope,
    /// Stack of module paths currently being imported, for cycle detection.
    pub import_stack: Vec<String>,
    /// When set, the current function call should return this value immediately.
    pub return_value: Option<Value>,
    /// Heap cells created by this interpreter, tracked so unreachable
    /// reference cycles can be reclaimed automatically (§20.6). The runtime
    /// runs this on its own; `tidy()` runs the same mark-and-sweep pass on
    /// demand. Only the current interpreter's variables, the pending return
    /// value, the last top-level result and the current result are roots.
    pub heap_arrays: Vec<std::rc::Weak<std::cell::RefCell<Vec<Value>>>>,
    pub heap_objects: Vec<std::rc::Weak<std::cell::RefCell<Vec<(String, Value)>>>>,
    /// Allocations since the last automatic cycle reclaim.
    pub heap_allocs: usize,
    /// Values owned by enclosing frames, captured when a callee is entered.
    /// A callee's tidy() must not collect objects still referenced by its
    /// callers, so each frame carries the root values of its callers.
    pub roots: Vec<Value>,
    /// Last top-level result, kept as a root so it survives an automatic
    /// reclaim triggered by the next evaluation.
    pub last_result: Option<Value>,
    /// Recursive `eval` nesting depth; the reclaim runs only at depth 0.
    pub eval_depth: usize,
}

impl Interp {
    pub fn new() -> Self {
        Interp {
            env: Environment {
                variables: HashMap::new(),
                functions: HashMap::new(),
                tags: Default::default(),
                tagged_functions: Default::default(),
            },
            foreign: ForeignRegistry::default(),
            scope: crate::resolve::Scope::default(),
            import_stack: Vec::new(),
            return_value: None,
            heap_arrays: Vec::new(),
            heap_objects: Vec::new(),
            heap_allocs: 0,
            roots: Vec::new(),
            last_result: None,
            eval_depth: 0,
        }
    }

    /// Install the module scope for bare-call resolution. Codegen runs the
    /// same `build_scope` + `resolve_call` logic as a rewrite pass.
    pub fn set_scope(&mut self, scope: crate::resolve::Scope) {
        self.scope = scope;
    }

    fn track_array(&mut self, cell: &std::rc::Rc<std::cell::RefCell<Vec<Value>>>) {
        self.heap_arrays.push(std::rc::Rc::downgrade(cell));
        self.heap_allocs += 1;
    }

    fn track_object(&mut self, cell: &std::rc::Rc<std::cell::RefCell<Vec<(String, Value)>>>) {
        self.heap_objects.push(std::rc::Rc::downgrade(cell));
        self.heap_allocs += 1;
    }

    /// Deep copy a value. Press has no aliasing: every binding, assignment,
    /// argument, return and stored element owns an independent copy.
    fn deep_copy(&mut self, v: &Value) -> Value {
        let mut memo: HashMap<*const (), Value> = HashMap::new();
        self.deep_copy_rec(v, &mut memo)
    }

    fn deep_copy_rec(
        &mut self,
        v: &Value,
        memo: &mut HashMap<*const (), Value>,
    ) -> Value {
        match v {
            Value::Array(rc) => {
                let key = std::rc::Rc::as_ptr(rc) as *const ();
                if let Some(done) = memo.get(&key) {
                    return done.clone();
                }
                let copy = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                self.track_array(&copy);
                memo.insert(key, Value::Array(copy.clone()));
                let items: Vec<Value> = rc.borrow().iter().cloned().collect();
                let copied: Vec<Value> =
                    items.iter().map(|x| self.deep_copy_rec(x, memo)).collect();
                *copy.borrow_mut() = copied;
                Value::Array(copy)
            }
            Value::Object(rc) => {
                let key = std::rc::Rc::as_ptr(rc) as *const ();
                if let Some(done) = memo.get(&key) {
                    return done.clone();
                }
                let copy = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                self.track_object(&copy);
                memo.insert(key, Value::Object(copy.clone()));
                let items: Vec<(String, Value)> = rc.borrow().iter().cloned().collect();
                let copied: Vec<(String, Value)> = items
                    .iter()
                    .map(|(k, x)| (k.clone(), self.deep_copy_rec(x, memo)))
                    .collect();
                *copy.borrow_mut() = copied;
                Value::Object(copy)
            }
            Value::Number(_) | Value::String(_) | Value::Boolean(_) | Value::Null => v.clone(),
        }
    }

    /// Mark every heap cell reachable from `v`, pushing nested values onto
    /// `stack`. `marked` holds the identity of every visited cell.
    fn mark_value(
        marked: &mut HashSet<*const ()>,
        stack: &mut Vec<Value>,
        v: Value,
    ) {
        match v {
            Value::Array(cell) => {
                let ptr = std::rc::Rc::as_ptr(&cell) as *const std::cell::RefCell<Vec<Value>>;
                if marked.insert(ptr as *const ()) {
                    let borrow = cell.borrow();
                    for elem in borrow.iter() {
                        stack.push(elem.clone());
                    }
                }
            }
            Value::Object(cell) => {
                let ptr =
                    std::rc::Rc::as_ptr(&cell) as *const std::cell::RefCell<Vec<(String, Value)>>;
                if marked.insert(ptr as *const ()) {
                    let borrow = cell.borrow();
                    for (_, elem) in borrow.iter() {
                        stack.push(elem.clone());
                    }
                }
            }
            Value::Number(_)
            | Value::String(_)
            | Value::Boolean(_)
            | Value::Null => {}
        }
    }

    /// Automatic cycle reclaim threshold (allocated cells since the last
    /// pass). Runs without any user call: a long-running program cannot pile
    /// up unreachable object/array cycles forever.
    const RECLAIM_INTERVAL: usize = 1024;

    /// Mark from `roots`, then sweep: every tracked cell not reachable from
    /// the roots has its contents dropped, which breaks reference cycles and
    /// frees the cells once their strong references fall to zero. Marking is
    /// iterative (explicit worklist), so the pass is non-recursive and
    /// terminates on cycles; a cycle with no external root is unreachable and
    /// is swept.
    fn mark_and_sweep(&mut self, roots: &[Value]) {
        let mut marked: HashSet<*const ()> = HashSet::new();
        let mut stack: Vec<Value> = roots.to_vec();
        while let Some(v) = stack.pop() {
            Self::mark_value(&mut marked, &mut stack, v);
        }
        let contains = |marked: &HashSet<*const ()>, cell: &std::rc::Rc<std::cell::RefCell<Vec<Value>>>| {
            let ptr = std::rc::Rc::as_ptr(cell) as *const ();
            marked.contains(&ptr)
        };
        let contains_obj = |marked: &HashSet<*const ()>,
                            cell: &std::rc::Rc<std::cell::RefCell<Vec<(String, Value)>>>| {
            let ptr = std::rc::Rc::as_ptr(cell) as *const ();
            marked.contains(&ptr)
        };
        self.heap_arrays.retain(|w| {
            match w.upgrade() {
                Some(cell) => {
                    if contains(&marked, &cell) {
                        true
                    } else {
                        cell.borrow_mut().clear();
                        false
                    }
                }
                None => false,
            }
        });
        self.heap_objects.retain(|w| {
            match w.upgrade() {
                Some(cell) => {
                    if contains_obj(&marked, &cell) {
                        true
                    } else {
                        cell.borrow_mut().clear();
                        false
                    }
                }
                None => false,
            }
        });
        self.heap_allocs = 0;
    }

    /// Mark from the current frame plus the pending return value, the last
    /// top-level result, and `keep`, then sweep. Used by the automatic
    /// reclaim, which only runs where the root set is complete.
    fn reclaim_cycles(&mut self, keep: &[Value]) {
        let mut roots: Vec<Value> = self.env.variables.values().cloned().collect();
        if let Some(rv) = &self.return_value {
            roots.push(rv.clone());
        }
        if let Some(prev) = &self.last_result {
            roots.push(prev.clone());
        }
        roots.extend(keep.iter().cloned());
        self.mark_and_sweep(&roots);
    }

    /// Run the automatic cycle reclaim when the allocation threshold has
    /// been reached. Called only at top-level evaluation boundaries, where
    /// the root set is complete.
    fn maybe_reclaim(&mut self, keep: &[Value]) {
        if self.heap_allocs >= Self::RECLAIM_INTERVAL {
            self.reclaim_cycles(keep);
        }
    }

    fn call_function(&mut self, f: crate::expr::Function, args: &[Expr]) -> Result<Value, String> {
        if args.len() != f.params.len() {
            return Err(format!(
                "Expected {} args, got {}",
                f.params.len(),
                args.len()
            ));
        }
        let mut fi = Interp::new();
        // Carry the caller's live values as roots so a tidy() inside the
        // callee cannot collect objects its callers still reference.
        fi.roots = self
            .env
            .variables
            .values()
            .chain(self.roots.iter())
            .cloned()
            .collect();
        fi.import_stack = self.import_stack.clone();
        fi.scope = self.scope.clone();
        fi.env.functions = self.env.functions.clone();
        fi.env.tags = self.env.tags.clone();
        fi.env.tagged_functions = self.env.tagged_functions.clone();
        for (p, a) in f.params.iter().zip(args.iter()) {
            let v = self.eval(a)?;
            let v = self.deep_copy(&v);
            fi.env.variables.insert(p.clone(), v);
        }
        let result = fi.eval_box(&f.body)?;
        let raw = if let Some(ret_val) = fi.return_value.take() {
            ret_val
        } else {
            result
        };
        // Heap cells allocated inside the callee stay tracked by the caller,
        // so cycles formed in a function body are reclaimed automatically.
        self.heap_arrays.append(&mut fi.heap_arrays);
        self.heap_objects.append(&mut fi.heap_objects);
        self.heap_allocs += fi.heap_allocs;
        Ok(self.deep_copy(&raw))
    }

    /// Resolve a bare call name through the shared scope. `None` means press
    /// (a def'd function); `Some` is the foreign target (stubbed to Null).
    fn resolve_foreign(&self, name: &str) -> Option<crate::resolve::Target> {
        if self.env.functions.contains_key(name) {
            return None;
        }
        let press: std::collections::BTreeSet<String> =
            self.env.functions.keys().cloned().collect();
        crate::resolve::resolve_call(name, &self.scope, &press).ok()?
    }

    /// Evaluate one expression. At the top level of an embedding (after the
    /// recursive evaluation unwinds) the automatic cycle reclaim may run;
    /// the result stays rooted while it does.
    pub fn eval(&mut self, ex: &Expr) -> Result<Value, String> {
        self.eval_depth += 1;
        let result = self.eval_inner(ex);
        self.eval_depth -= 1;
        if self.eval_depth == 0 {
            match &result {
                Ok(v) => {
                    self.maybe_reclaim(std::slice::from_ref(v));
                    self.last_result = Some(v.clone());
                }
                Err(_) => self.maybe_reclaim(&[]),
            }
        }
        result
    }

    fn eval_inner(&mut self, ex: &Expr) -> Result<Value, String> {
        match ex {
            Expr::Number(n) => Ok(Value::Number(*n)),
            Expr::String(s) => Ok(Value::String(s.clone())),
            Expr::Boolean(b) => Ok(Value::Boolean(*b)),
            Expr::Null => Ok(Value::Null),
            Expr::Object(pairs) => {
                let mut fields = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    let value = self.eval(v)?;
                    fields.push((k.clone(), self.deep_copy(&value)));
                }
                let obj = std::rc::Rc::new(std::cell::RefCell::new(fields));
                self.track_object(&obj);
                Ok(Value::Object(obj))
            }
            Expr::Variable(n) => self
                .env
                .variables
                .get(n)
                .cloned()
                .ok_or_else(|| format!("Unknown: {}", n)),
            Expr::FunctionCall(n, args) => {
                if matches!(n.as_str(), "spawn" | "join") {
                    return self.eval_thread_builtin(n, args);
                }
                if matches!(n.as_str(), "arr" | "len" | "get" | "set" | "free") {
                    return self.eval_array_builtin(n, args);
                }
                if matches!(n.as_str(), "tidy" | "gc") {
                    return self.eval_gc_builtin(args);
                }
                if matches!(
                    n.as_str(),
                    "band" | "bor" | "bxor" | "bnot" | "shl" | "shr" | "hash"
                ) {
                    return self.eval_int_builtin(n, args);
                }
                if let Some(f) = self.env.functions.get(n) {
                    self.call_function(f.clone(), args)
                } else if let Some((tag, _)) = self
                    .env
                    .tagged_functions
                    .keys()
                    .find(|(_, name)| name == n)
                {
                    Err(format!(
                        "`{}` is defined under `@{}`; call it as `{}(...)@{}`",
                        n, tag, n, tag
                    ))
                } else if let Some(target) = self.resolve_foreign(n) {
                    // Bare call resolved through the shared module scope to a
                    // foreign target: load the library through the host bridge.
                    self.eval_foreign_call(
                        &target.language,
                        n,
                        args,
                        Some(target.library.as_str()),
                    )
                } else {
                    Err(format!("unknown function: {}", n))
                }
            }
            Expr::IfCond(c, tb, fb) => {
                let cv = self.eval(c)?;
                if Self::is_truthy(&cv) {
                    self.eval(tb)
                } else if let Some(fb) = fb {
                    self.eval(fb)
                } else {
                    Ok(Value::Null)
                }
            }
            Expr::Try { body, handler } => match self.eval(body) {
                Ok(v) => Ok(v),
                Err(msg) => {
                    let prev = self
                        .env
                        .variables
                        .insert("err".to_string(), Value::String(msg));
                    let result = self.eval(handler);
                    match prev {
                        Some(v) => {
                            self.env.variables.insert("err".to_string(), v);
                        }
                        None => {
                            self.env.variables.remove("err");
                        }
                    }
                    result
                }
            },
            Expr::Steal {
                library,
                language,
                alias,
                ..
            } => {
                if !crate::auto_steal::is_auto_library(library)
                    && !self.scope.steals.iter().any(|s| {
                        s.library == *library
                            && crate::resolve::language_key(&s.language)
                                == crate::resolve::language_key(language)
                    })
                {
                    self.scope.steals.push(crate::resolve::StealBinding {
                        library: library.clone(),
                        language: language.clone(),
                        alias: alias.clone(),
                    });
                }
                Ok(Value::Null)
            }
            Expr::Use { library, language } => {
                if !self.scope.uses.iter().any(|s| {
                    s.library == *library
                        && crate::resolve::language_key(&s.language)
                            == crate::resolve::language_key(language)
                }) {
                    self.scope.uses.push(crate::resolve::StealBinding {
                        library: library.clone(),
                        language: language.clone(),
                        alias: None,
                    });
                }
                Ok(Value::Null)
            }
            Expr::TagDef(_) => Ok(Value::Null),
            Expr::TaggedFunctionDef { .. } => Ok(Value::Null),
            Expr::ForeignCall {
                function,
                args,
                language,
            } => {
                if let Some(f) = self
                    .env
                    .tagged_functions
                    .get(&(language.clone(), function.clone()))
                {
                    self.call_function(f.clone(), args)
                } else if self.env.functions.contains_key(function) {
                    Err(format!(
                        "`{}` has no tag; call it without `@{}`",
                        function, language
                    ))
                } else {
                    self.eval_foreign_call(language, function, args, None)
                }
            }
            Expr::Loop { condition, body } => {
                loop {
                    let cond_val = self.eval(condition)?;
                    if !Self::is_truthy(&cond_val) {
                        break;
                    }
                    self.eval(body)?;
                }
                Ok(Value::Null)
            }
            Expr::Let { bindings, body } => {
                let mut saved = Vec::new();
                for b in bindings {
                    let existing = self.env.variables.insert(b.name.clone(), Value::Null);
                    saved.push((b.name.clone(), existing));
                }
                for b in bindings.iter() {
                    let v = if let Some(expr) = &b.default {
                        self.eval(expr)?
                    } else {
                        Value::Null
                    };
                    let v = self.deep_copy(&v);
                    self.env.variables.insert(b.name.clone(), v);
                }
                let result = self.eval(body);
                for (name, previous) in saved {
                    match previous {
                        Some(prev) => {
                            self.env.variables.insert(name, prev);
                        }
                        None => {
                            self.env.variables.remove(&name);
                        }
                    }
                }
                result
            }
            Expr::FunctionDef(_, _, _) => Ok(Value::Null),
            Expr::Neg(e) => {
                let v = self.eval(e)?;
                Ok(Value::Number(-to_f64(&v)))
            }
            Expr::Update { name, value } => {
                let v = self.eval(value)?;
                let v = self.deep_copy(&v);
                self.env.variables.insert(name.clone(), v.clone());
                Ok(v)
            }
            Expr::Block(block) => {
                let mut last = Value::Null;
                for expr in block {
                    last = self.eval(expr)?;
                }
                Ok(last)
            }
            Expr::BinaryOp { op, left, right } => {
                let lv = self.eval(left)?;
                let rv = self.eval(right)?;
                Ok(match op {
                    BinOp::Add => Value::Number(to_f64(&lv) + to_f64(&rv)),
                    BinOp::Sub => Value::Number(to_f64(&lv) - to_f64(&rv)),
                    BinOp::Mul => Value::Number(to_f64(&lv) * to_f64(&rv)),
                    BinOp::Div => Value::Number(to_f64(&lv) / to_f64(&rv)),
                    BinOp::Eq => Value::Boolean(to_f64(&lv) == to_f64(&rv)),
                    BinOp::Ne => Value::Boolean(to_f64(&lv) != to_f64(&rv)),
                    BinOp::Lt => Value::Boolean(to_f64(&lv) < to_f64(&rv)),
                    BinOp::Le => Value::Boolean(to_f64(&lv) <= to_f64(&rv)),
                    BinOp::Gt => Value::Boolean(to_f64(&lv) > to_f64(&rv)),
                    BinOp::Ge => Value::Boolean(to_f64(&lv) >= to_f64(&rv)),
                })
            }
            Expr::Import { module, .. } => {
                let module_path = resolve_module_path(module)?;
                let canonical = module_path
                    .canonicalize()
                    .unwrap_or(module_path.clone())
                    .to_string_lossy()
                    .to_string();
                if self.import_stack.contains(&canonical) {
                    return Err(format!(
                        "circular import detected: {} -> {}",
                        self.import_stack.join(" -> "),
                        canonical
                    ));
                }
                self.import_stack.push(canonical);
                let source = std::fs::read_to_string(&module_path)
                    .map_err(|e| format!("failed to read module '{}': {}", module, e))?;
                let mut imported_env = Environment {
                    variables: HashMap::new(),
                    functions: HashMap::new(),
                    tags: Default::default(),
                    tagged_functions: Default::default(),
                };
                // Parse all lines from the imported module
                let lines: Vec<&str> = source.lines().collect();
                for line in &lines {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    if crate::parser::is_def_start(line) {
                        crate::parser::parse_def(line, 0, &mut imported_env).map_err(|e| {
                            format!("parse error in imported def '{}': {}", module, e)
                        })?;
                    } else {
                        let (expr, end) = crate::parser::parse_expr(line, 0)
                            .map_err(|e| format!("parse error in imported '{}': {}", module, e))?;
                        if !line[end..].trim().is_empty() {
                            return Err(format!("trailing input in imported module '{}'", module));
                        }
                        // Evaluate top-level expressions in the imported env
                        let mut temp_interp = Interp {
                            env: imported_env,
                            foreign: ForeignRegistry::default(),
                            scope: self.scope.clone(),
                            import_stack: self.import_stack.clone(),
                            return_value: None,
                            heap_arrays: Vec::new(),
                            heap_objects: Vec::new(),
                            heap_allocs: 0,
                            roots: Vec::new(),
                            last_result: None,
                            eval_depth: 0,
                        };
                        temp_interp.eval(&expr)?;
                        imported_env = temp_interp.env;
                    }
                }
                // Merge imported functions and tags into current env
                for (name, func) in imported_env.functions {
                    self.env.functions.entry(name).or_insert(func);
                }
                for tag in imported_env.tags {
                    self.env.tags.insert(tag);
                }
                for (key, func) in imported_env.tagged_functions {
                    self.env.tagged_functions.entry(key).or_insert(func);
                }
                self.import_stack.pop();
                Ok(Value::Null)
            }
            Expr::Return(e) => {
                let v = self.eval(e)?;
                self.return_value = Some(v);
                Ok(Value::Null)
            }
        }
    }

    pub fn eval_box(&mut self, body: &Expr) -> Result<Value, String> {
        self.eval(body)
    }

    /// Manual, non-recursive mark-and-sweep: one pass from the current frame's
    /// variables plus the captured caller roots, then sweep. `tidy()` performs
    /// exactly one such pass and returns Null.
    fn eval_gc_builtin(&mut self, args: &[Expr]) -> Result<Value, String> {
        if !args.is_empty() {
            return Err("tidy()/gc() takes no arguments".to_string());
        }
        let mut roots: Vec<Value> = self.env.variables.values().cloned().collect();
        roots.extend(self.roots.iter().cloned());
        if let Some(rv) = &self.return_value {
            roots.push(rv.clone());
        }
        if let Some(prev) = &self.last_result {
            roots.push(prev.clone());
        }
        self.mark_and_sweep(&roots);
        Ok(Value::Null)
    }

    fn eval_array_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Value, String> {
        match name {
            "arr" => {
                if args.len() != 1 {
                    return Err(format!("arr() takes 1 arg, got {}", args.len()));
                }
                let n = to_f64(&self.eval(&args[0])?) as i64;
                let n = n.max(0) as usize;
                let a = std::rc::Rc::new(std::cell::RefCell::new(vec![Value::Number(0.0); n]));
                self.track_array(&a);
                Ok(Value::Array(a))
            }
            "len" => {
                if args.len() != 1 {
                    return Err(format!("len() takes 1 arg, got {}", args.len()));
                }
                match self.eval(&args[0])? {
                    Value::Array(a) => Ok(Value::Number(a.borrow().len() as f64)),
                    Value::String(s) => Ok(Value::Number(s.len() as f64)),
                    Value::Object(o) => Ok(Value::Number(o.borrow().len() as f64)),
                    _ => Err("len() expects an array, object, or string".to_string()),
                }
            }
            "get" => {
                if args.len() != 2 {
                    return Err(format!("get() takes 2 args, got {}", args.len()));
                }
                let arr = self.eval(&args[0])?;
                let idx = to_f64(&self.eval(&args[1])?) as i64;
                match arr {
                    Value::Array(a) => {
                        let a = a.borrow();
                        if idx < 0 || idx as usize >= a.len() {
                            Ok(Value::Null)
                        } else {
                            Ok(a[idx as usize].clone())
                        }
                    }
                    Value::Object(o) => {
                        let o = o.borrow();
                        let key = match self.eval(&args[1])? {
                            Value::String(s) => s,
                            _ => return Ok(Value::Null),
                        };
                        match o.iter().find(|(k, _)| k == &key) {
                            Some((_, v)) => Ok(v.clone()),
                            None => Ok(Value::Null),
                        }
                    }
                    _ => Err("get() expects an array or object".to_string()),
                }
            }
            "free" => {
                if args.len() != 1 {
                    return Err(format!("free() takes 1 arg, got {}", args.len()));
                }
                match self.eval(&args[0])? {
                    Value::Array(a) => a.borrow_mut().clear(),
                    Value::Object(o) => o.borrow_mut().clear(),
                    _ => {}
                }
                Ok(Value::Null)
            }
            "set" => {
                if args.len() != 3 {
                    return Err(format!("set() takes 3 args, got {}", args.len()));
                }
                let target = self.eval(&args[0])?;
                let val = self.eval(&args[2])?;
                let val = self.deep_copy(&val);
                match target {
                    Value::Array(a) => {
                        let idx = to_f64(&self.eval(&args[1])?) as i64;
                        let mut a = a.borrow_mut();
                        if idx < 0 || idx as usize >= a.len() {
                            return Err("set() index out of bounds".to_string());
                        }
                        a[idx as usize] = val.clone();
                        Ok(val)
                    }
                    Value::Object(o) => {
                        let key = match self.eval(&args[1])? {
                            Value::String(s) => s,
                            _ => return Err("set() key on an object must be a string".to_string()),
                        };
                        let mut o = o.borrow_mut();
                        match o.iter().position(|(k, _)| k == &key) {
                            Some(i) => o[i] = (key, val.clone()),
                            None => o.push((key, val.clone())),
                        }
                        Ok(val)
                    }
                    _ => Err("set() expects an array or object".to_string()),
                }
            }
            _ => unreachable!(),
        }
    }

    /// Call a foreign function through the host bridge: load the stolen
    /// library in its own language runtime (python3, node, ruby, ...) and
    /// return the converted result. `library_hint` comes from the module
    /// resolver; without it, the stolen libraries for `language` are tried.
    fn eval_foreign_call(
        &mut self,
        language: &str,
        function: &str,
        args: &[Expr],
        library_hint: Option<&str>,
    ) -> Result<Value, String> {
        // Split `mod.member` so a module-qualified call names both parts.
        let (hint, fn_name) = match function.rsplit_once('.') {
            Some((module, member)) if library_hint.is_none() => (Some(module.to_string()), member),
            _ => (library_hint.map(str::to_string), function),
        };
        // `print` is a guest builtin in every language lane: write the value
        // to stdout like a compiled program does.
        if fn_name == "print" {
            let mut parts = Vec::new();
            for a in args {
                let v = self.eval(a)?;
                parts.push(display_value(&v));
            }
            println!("{}", parts.join(" "));
            return Ok(Value::Null);
        }
        let mut json_args = Vec::with_capacity(args.len());
        for a in args {
            let v = self.eval(a)?;
            json_args.push(value_to_json(&v));
        }
        let canonical = crate::ecosystem::resolve_language(language)
            .map(|d| d.key.to_ascii_lowercase())
            .unwrap_or_else(|_| language.to_ascii_lowercase());
        let mut libraries: Vec<String> = Vec::new();
        if let Some(lib) = hint {
            libraries.push(lib);
        } else {
            let key = crate::resolve::language_key(language);
            for s in self.scope.steals.iter().chain(self.scope.uses.iter()) {
                if crate::resolve::language_key(&s.language) == key
                    && !libraries.contains(&s.library)
                {
                    libraries.push(s.library.clone());
                }
            }
        }
        if libraries.is_empty() {
            return Err(format!(
                "foreign call `{}()@{}` requires a steal first: add `steal( lib @ {} )` before use",
                function, language, language
            ));
        }
        let sandbox = crate::environment::EnvironmentStore::from_env().language_dir(&canonical);
        std::fs::create_dir_all(&sandbox)
            .map_err(|e| format!("cannot create sandbox {}: {e}", sandbox.display()))?;
        let bridge_key = format!("{}|{}", canonical, sandbox.display());
        let mut last_err = String::new();
        for library in &libraries {
            let reply = {
                let mut map = foreign_bridges()
                    .lock()
                    .map_err(|_| "bridge lock poisoned".to_string())?;
                if !map.contains_key(&bridge_key) {
                    let host = crate::bridge::HostBridge::start(&canonical, &sandbox)?;
                    map.insert(bridge_key.clone(), host);
                }
                let host = map.get_mut(&bridge_key).unwrap();
                host.call(library, fn_name, &json_args)
            };
            match reply {
                Ok(value) => return Ok(self.json_to_value(&value)),
                Err(e) => {
                    last_err = e;
                    // One library is the common case: report its error.
                    if libraries.len() == 1 {
                        break;
                    }
                }
            }
        }
        Err(last_err)
    }

    fn json_to_value(&mut self, value: &serde_json::Value) -> Value {
        match value {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Boolean(*b),
            serde_json::Value::Number(n) => Value::Number(n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => Value::String(s.clone()),
            serde_json::Value::Array(items) => {
                let cell = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                self.track_array(&cell);
                let values: Vec<Value> = items.iter().map(|i| self.json_to_value(i)).collect();
                *cell.borrow_mut() = values;
                Value::Array(cell)
            }
            serde_json::Value::Object(map) => {
                let cell =
                    std::rc::Rc::new(std::cell::RefCell::new(Vec::<(String, Value)>::new()));
                self.track_object(&cell);
                let fields: Vec<(String, Value)> = map
                    .iter()
                    .map(|(k, v)| (k.clone(), self.json_to_value(v)))
                    .collect();
                *cell.borrow_mut() = fields;
                Value::Object(cell)
            }
        }
    }

    /// The interpreter has no scheduler, so `spawn` runs the target inline
    /// and returns its result; `join` returns that result. Ordering and
    /// results match a joined thread for deterministic programs; only actual
    /// overlap is missing.
    fn eval_thread_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Value, String> {
        match name {
            "spawn" => {
                if args.is_empty() {
                    return Err("spawn() expects a press function name as its first argument".into());
                }
                let fname = match &args[0] {
                    Expr::Variable(n) => n.clone(),
                    _ => {
                        return Err(
                            "spawn() expects a press function name as its first argument".into(),
                        )
                    }
                };
                let f = self
                    .env
                    .functions
                    .get(&fname)
                    .cloned()
                    .ok_or_else(|| format!("spawn(): unknown function `{}`", fname))?;
                let given = args.len() - 1;
                if f.params.len() != given {
                    return Err(format!(
                        "spawn(): target `{}` takes {} argument(s), got {}",
                        fname,
                        f.params.len(),
                        given
                    ));
                }
                let call = Expr::FunctionCall(fname, args[1..].to_vec());
                self.eval(&call)
            }
            "join" => {
                if args.len() != 1 {
                    return Err(format!("join() takes 1 arg, got {}", args.len()));
                }
                // With inline spawns the handle is the target's result.
                self.eval(&args[0])
            }
            _ => unreachable!(),
        }
    }

    fn eval_int_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Value, String> {
        let arity = match name {
            "bnot" | "hash" => 1,
            _ => 2,
        };
        if args.len() != arity {
            return Err(format!(
                "{}() takes {} arg(s), got {}",
                name,
                arity,
                args.len()
            ));
        }
        if name == "hash" {
            let v = self.eval(&args[0])?;
            return Ok(Value::Number(hash_value(&v)));
        }
        let a = to_f64(&self.eval(&args[0])?) as i64;
        let result = match name {
            "bnot" => !a,
            "band" | "bor" | "bxor" | "shl" | "shr" => {
                let b = to_f64(&self.eval(&args[1])?) as i64;
                match name {
                    "band" => a & b,
                    "bor" => a | b,
                    "bxor" => a ^ b,
                    "shl" => a.wrapping_shl((b & 63) as u32),
                    "shr" => a >> (b & 63),
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        };
        Ok(Value::Number(result as f64))
    }

    pub fn is_truthy(v: &Value) -> bool {
        match v {
            Value::Null => false,
            Value::Boolean(b) => *b,
            Value::Number(n) => *n != 0.0,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.borrow().is_empty(),
            Value::Object(o) => !o.borrow().is_empty(),
        }
    }
}

/// Persistent host-bridge processes, one per language and sandbox, shared
/// across interpreters and closed when the process exits.
fn foreign_bridges(
) -> &'static std::sync::Mutex<HashMap<String, crate::bridge::HostBridge>> {
    static BRIDGES: std::sync::OnceLock<std::sync::Mutex<HashMap<String, crate::bridge::HostBridge>>> =
        std::sync::OnceLock::new();
    BRIDGES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Convert an interpreter value to the JSON the host bridge speaks.
fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Boolean(b) => serde_json::Value::Bool(*b),
        Value::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Array(a) => serde_json::Value::Array(a.borrow().iter().map(value_to_json).collect()),
        Value::Object(o) => {
            let mut map = serde_json::Map::new();
            for (k, v) in o.borrow().iter() {
                map.insert(k.clone(), value_to_json(v));
            }
            serde_json::Value::Object(map)
        }
    }
}

/// Text form of a value for `print(...)@lang`.
fn display_value(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Number(n) => {
            if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{}", *n as i64)
            } else {
                format!("{}", n)
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(a) => {
            let items: Vec<String> = a.borrow().iter().map(display_value).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(o) => {
            let fields: Vec<String> = o
                .borrow()
                .iter()
                .map(|(k, v)| format!("\"{}\": {}", k, display_value(v)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

/// FNV-1a over a 64-bit value, same shape as the codegen `press_hash`.
fn hash_u64(mut h: u64, bits: u64) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01B3;
    for i in 0..8 {
        h ^= (bits >> (i * 8)) & 0xFF;
        h = h.wrapping_mul(PRIME);
    }
    h
}

fn hash_value(v: &Value) -> f64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const MASK53: u64 = 0x001F_FFFF_FFFF_FFFF;
    let h = match v {
        Value::String(s) => s.as_bytes().iter().fold(OFFSET, |h, b| {
            (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01B3)
        }),
        Value::Number(n) => hash_u64(OFFSET, n.to_bits()),
        Value::Boolean(b) => hash_u64(
            OFFSET,
            if *b {
                value::encode(value::TAG_BOOL_TRUE, 0)
            } else {
                value::encode(value::TAG_BOOL_FALSE, 0)
            },
        ),
        Value::Null => hash_u64(OFFSET, value::encode(value::TAG_NULL, 0)),
        Value::Array(a) => hash_u64(OFFSET, a.borrow().len() as u64),
        Value::Object(o) => hash_u64(OFFSET, o.borrow().len() as u64),
    };
    (h & MASK53) as f64
}

fn to_f64(v: &Value) -> f64 {
    match v {
        Value::Number(n) => *n,
        Value::Boolean(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Null => 0.0,
        Value::String(_) => 0.0,
        Value::Array(a) => a.borrow().len() as f64,
        Value::Object(o) => o.borrow().len() as f64,
    }
}

impl Default for Interp {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolve a module name to a file path relative to the project root.
/// `import( utils )` → `utils.pressl`
/// `import( std/math )` → `std/math.pressl`
fn resolve_module_path(module: &str) -> Result<PathBuf, String> {
    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let path = project_root.join(format!("{}.pressl", module));
    if !path.exists() {
        return Err(format!(
            "module '{}' not found at {}",
            module,
            path.display()
        ));
    }
    Ok(path)
}
