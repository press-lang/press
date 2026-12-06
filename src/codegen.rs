use crate::expr::{BinOp, Expr};
use crate::value;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::{Linkage, Module};
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum, FloatType, IntType, PointerType};
use inkwell::basic_block::BasicBlock;
use inkwell::values::{
    BasicValue, BasicValueEnum, FloatValue, FunctionValue, GlobalValue,
    CallSiteValue, IntValue, PointerValue, StructValue, ValueKind,
};
use inkwell::AddressSpace;
use inkwell::FloatPredicate;
use inkwell::IntPredicate;
use std::collections::{BTreeSet, HashMap};

/// A press value is one `i64`: an inline f64 when the quiet-NaN bits are clear,
/// otherwise a tag in bits 48..51 plus a 48-bit payload. See `src/value.rs`.
/// No heap object is allocated for numbers, booleans or null.
/// One plugin installed for this build, as codegen needs it: the tag it owns
/// and the functions it declares. The executable path and timeouts are baked
/// separately into the generated plugin-host config by `rho build`.
#[derive(Debug, Clone)]
pub struct PluginTarget {
    pub tag: String,
    pub functions: Vec<String>,
}

pub struct Codegen<'ctx> {
    ctx: &'ctx Context,
    module: Module<'ctx>,
    builder: Builder<'ctx>,
    i32: IntType<'ctx>,
    i64: IntType<'ctx>,
    i8: IntType<'ctx>,
    i8_ptr: PointerType<'ctx>,
    f64: FloatType<'ctx>,
    i1: IntType<'ctx>,
    printf: FunctionValue<'ctx>,
    strcmp_fn: FunctionValue<'ctx>,
    press_retain: FunctionValue<'ctx>,
    press_release: FunctionValue<'ctx>,
    press_print: FunctionValue<'ctx>,
    press_truthy: FunctionValue<'ctx>,
    press_steal: FunctionValue<'ctx>,
    press_foreign: FunctionValue<'ctx>,
    press_foreign_count: FunctionValue<'ctx>,
    /// Plugin dispatch (protocol v1, see `press-rs-lib/PROTOCOL.md`). Calls
    /// whose tag is an installed plugin go through the plugin host runtime
    /// rather than the weak-shim table.
    press_plugin_call: FunctionValue<'ctx>,
    press_plugin_register: FunctionValue<'ctx>,
    /// Installed plugin tags for the project being compiled, keyed by
    /// lowercased tag because dispatch folds case.
    plugins: HashMap<String, PluginTarget>,
    /// Set once a call lowers to the plugin runtime, so the link step knows the
    /// plugin host object is required.
    uses_plugins: bool,
    /// Known function names in declaration order: candidates for plugin
    /// callbacks, which v1 restricts to zero-argument functions.
    declared_functions: Vec<String>,
    /// Compile-time table of `{language, getter}` shim bindings. Getter
    /// declarations are `extern_weak`, so binaries with no shim linked simply
    /// see null entries.
    shim_table: GlobalValue<'ctx>,
    shim_resolve: FunctionValue<'ctx>,
    foreign_calls: GlobalValue<'ctx>,
    malloc_fn: FunctionValue<'ctx>,
    calloc_fn: FunctionValue<'ctx>,
    free_fn: FunctionValue<'ctx>,
    press_arr_free: FunctionValue<'ctx>,
    press_arr_alloc: FunctionValue<'ctx>,
    press_arr_len: FunctionValue<'ctx>,
    press_arr_get: FunctionValue<'ctx>,
    press_arr_set: FunctionValue<'ctx>,
    /// `hash(value) -> number`: FNV-1a over string bytes or the value's bits.
    press_hash: FunctionValue<'ctx>,
    pthread_create: FunctionValue<'ctx>,
    pthread_join: FunctionValue<'ctx>,
    /// One trampoline per spawned press function, created on first `spawn`.
    thread_thunks: HashMap<String, FunctionValue<'ctx>>,
    /// Bodies of the top-level functions, used to reject thread targets that
    /// would touch a process-global shim from a second thread.
    function_bodies: HashMap<String, Expr>,
    function_arity: HashMap<String, usize>,
    /// Per-callsite cache for resolved foreign functions (Part 6, step 1):
    /// maps `language#function` to a private global holding the last-seen
    /// dispatch key. Codegen threads it through `press_foreign` so repeated
    /// calls skip repeated string work once the runtime memoizes them.
    foreign_cache: HashMap<String, GlobalValue<'ctx>>,
    strings: HashMap<String, GlobalValue<'ctx>>,
    functions: HashMap<String, FunctionValue<'ctx>>,
    /// Static representation of a binding. Numeric values stay as raw `f64`
    /// registers until they must cross an ABI boundary; everything else is a
    /// boxed `press_val`.
    named_values: HashMap<String, Repr<'ctx>>,
    /// Entry-block slots for names assigned by `update`. `update` is mutable
    /// state, so reads and writes go through memory; otherwise a loop header
    /// would keep using the SSA value from before the loop and never see the
    /// body's assignment.
    mutable_slots: HashMap<String, PointerValue<'ctx>>,
    /// Entry block of the function being compiled. Slot allocas go here so
    /// they execute once per function call, not once per loop iteration.
    entry_block: Option<BasicBlock<'ctx>>,
    /// Kinds inferred from call sites, so known-numeric parameters can skip
    /// tag checks on entry.
    param_kinds: HashMap<String, Vec<ReprKind>>,
    /// Kind of each function's return value, inferred before declaration.
    function_returns: HashMap<String, ReprKind>,
    /// Functions whose parameters and return are all numeric use an f64 ABI.
    numeric_functions: HashMap<String, bool>,
    /// Function currently being compiled, for `return` lowering.
    current_fn: Option<String>,
    /// Stack of module paths currently being imported, for cycle detection.
    import_stack: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReprKind {
    Num,
    Bool,
    Boxed,
}

/// A press value in the compiler's internal representation.
#[derive(Clone, Copy)]
enum Repr<'ctx> {
    /// Unboxed f64; needs no tag bits or refcount.
    Num(FloatValue<'ctx>),
    /// Unboxed i1 condition/boolean value; boxed only if it escapes.
    Bool(IntValue<'ctx>),
    /// Canonical press_val whose tag is known from the expression.
    Boxed(IntValue<'ctx>),
    /// press_val that came from a presumed-numeric parameter or call result;
    /// bitcasting it to f64 is effectively free.
    Candidate(IntValue<'ctx>),
}

/// Convenience for calls that are known to return a basic value.
trait CallValueExt<'ctx> {
    fn basic(self) -> BasicValueEnum<'ctx>;
}

impl<'ctx> CallValueExt<'ctx> for CallSiteValue<'ctx> {
    fn basic(self) -> BasicValueEnum<'ctx> {
        match self.try_as_basic_value() {
            ValueKind::Basic(v) => v,
            ValueKind::Instruction(_) => unreachable!("call returned an instruction value"),
        }
    }
}

impl Repr<'_> {
    fn kind(&self) -> ReprKind {
        match self {
            Repr::Num(_) | Repr::Candidate(_) => ReprKind::Num,
            Repr::Bool(_) => ReprKind::Bool,
            Repr::Boxed(_) => ReprKind::Boxed,
        }
    }
}

impl<'ctx> Codegen<'ctx> {
    pub fn new(ctx: &'ctx Context) -> Self {
        let module = ctx.create_module("press");
        let builder = ctx.create_builder();
        let i32 = ctx.i32_type();
        let i64 = ctx.i64_type();
        let i8 = ctx.i8_type();
        let i8_ptr = ctx.ptr_type(AddressSpace::default());
        let f64 = ctx.f64_type();
        let void = ctx.void_type();
        let i1 = ctx.bool_type();

        let printf_ty = i32.fn_type(&[i8_ptr.into()], true);
        let printf = module.add_function("printf", printf_ty, None);
        let strcmp_ty = i32.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let strcmp_fn = module.add_function("strcmp", strcmp_ty, None);

        // Value ABI: every runtime entry point speaks press_val (i64).
        let retain_ty = i64.fn_type(&[i64.into()], false);
        let press_retain = module.add_function("press_retain", retain_ty, None);
        let release_ty = void.fn_type(&[i64.into()], false);
        let press_release = module.add_function("press_release", release_ty, None);
        let print_ty = void.fn_type(&[i64.into()], false);
        let press_print = module.add_function("press_print", print_ty, None);
        let truthy_ty = i1.fn_type(&[i64.into()], false);
        let press_truthy = module.add_function("press_truthy", truthy_ty, None);
        let steal_ty = i64.fn_type(
            &[i8_ptr.into(), i8_ptr.into(), i8_ptr.into(), i64.into()],
            false,
        );
        let press_steal = module.add_function("press_steal", steal_ty, None);
        // Part 6, step 1: one exported symbol, plus a per-callsite cache slot
        // (i64*) so repeat calls skip repeated resolution work. The slot holds
        // 0 until first resolution, then a non-zero cookie (later: the shim fn).
        let cache_slot_ty = i64.ptr_type(AddressSpace::default());
        let foreign_ty = i64.fn_type(
            &[
                i8_ptr.into(),
                i8_ptr.into(),
                i8_ptr.into(),
                i64.into(),
                cache_slot_ty.into(),
            ],
            false,
        );
        let press_foreign = module.add_function("press_foreign", foreign_ty, None);
        // Plugin host runtime: `press_plugin_call(tag, fn, args, argc)` and
        // `press_plugin_register_callback(name, fn)`. Declared unconditionally;
        // unreferenced, they cost nothing and never need the plugin object.
        let plugin_call_ty = i64.fn_type(
            &[i8_ptr.into(), i8_ptr.into(), i8_ptr.into(), i32.into()],
            false,
        );
        let press_plugin_call = module.add_function("press_plugin_call", plugin_call_ty, None);
        let plugin_register_ty = void.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let press_plugin_register =
            module.add_function("press_plugin_register_callback", plugin_register_ty, None);
        // Bridge-call counter (Part 4 acceptance): tallies press_foreign calls.
        let calls_global = module.add_global(i64, None, "press_foreign_calls");
        calls_global.set_initializer(&i64.const_int(0, false));
        let count_ty = i64.fn_type(&[], false);
        let press_foreign_count = module.add_function("press_foreign_count", count_ty, None);
        // Heap helpers for native arrays (Part 4). Layout: [len:i64][data: press_val * len].
        let malloc_ty = i8_ptr.fn_type(&[i64.into()], false);
        let malloc_fn = module.add_function("malloc", malloc_ty, None);
        let calloc_ty = i8_ptr.fn_type(&[i64.into(), i64.into()], false);
        let calloc_fn = module.add_function("calloc", calloc_ty, None);
        let free_ty = void.fn_type(&[i8_ptr.into()], false);
        let free_fn = module.add_function("free", free_ty, None);
        let arr_free_ty = i64.fn_type(&[i64.into()], false);
        let press_arr_free = module.add_function("press_arr_free", arr_free_ty, None);
        let arr_alloc_ty = i64.fn_type(&[i64.into()], false);
        let press_arr_alloc = module.add_function("press_arr_alloc", arr_alloc_ty, None);
        let arr_len_ty = i64.fn_type(&[i64.into()], false);
        let press_arr_len = module.add_function("press_arr_len", arr_len_ty, None);
        let arr_get_ty = i64.fn_type(&[i64.into(), i64.into()], false);
        let press_arr_get = module.add_function("press_arr_get", arr_get_ty, None);
        let arr_set_ty = i64.fn_type(&[i64.into(), i64.into(), i64.into()], false);
        let press_arr_set = module.add_function("press_arr_set", arr_set_ty, None);
        let hash_ty = f64.fn_type(&[i64.into()], false);
        let press_hash = module.add_function("press_hash", hash_ty, None);
        // POSIX threads; `-pthread` is passed at link time.
        let pthread_create_ty = i32.fn_type(
            &[i8_ptr.into(), i8_ptr.into(), i8_ptr.into(), i8_ptr.into()],
            false,
        );
        let pthread_create = module.add_function("pthread_create", pthread_create_ty, None);
        let pthread_join_ty = i32.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let pthread_join = module.add_function("pthread_join", pthread_join_ty, None);

        // Part 6 step 2: bake the registry's shim bindings into this module.
        // Each getter is extern_weak, so linking no shim object is valid.
        let specs = crate::abi::shim_specs();
        let entry_ty = ctx.struct_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let getter_ty = i8_ptr.fn_type(&[], false);
        let mut getters: HashMap<String, FunctionValue<'ctx>> = HashMap::new();
        for spec in &specs {
            if !getters.contains_key(&spec.getter) {
                let getter = module.add_function(&spec.getter, getter_ty, None);
                getter.set_linkage(Linkage::ExternalWeak);
                getters.insert(spec.getter.clone(), getter);
            }
        }
        let mut shim_entries: Vec<StructValue<'ctx>> = Vec::new();
        for (i, spec) in specs.iter().enumerate() {
            let lang = module.add_global(i8.array_type(spec.language.len() as u32 + 1), None, &format!("shim_lang_{i}"));
            let bytes: Vec<IntValue<'ctx>> = spec
                .language
                .as_bytes()
                .iter()
                .chain(std::iter::once(&0))
                .map(|b| i8.const_int(*b as u64, false))
                .collect();
            lang.set_initializer(&i8.const_array(&bytes));
            lang.set_constant(true);
            let getter = getters[&spec.getter].as_global_value().as_pointer_value();
            shim_entries.push(
                entry_ty.const_named_struct(&[lang.as_pointer_value().into(), getter.into()]),
            );
        }
        while shim_entries.len() < specs.len().max(1) {
            shim_entries.push(entry_ty.const_zero());
        }
        let table_ty = entry_ty.array_type(specs.len().max(1) as u32);
        let shim_table = module.add_global(table_ty, None, "press_shim_table");
        shim_table.set_initializer(&entry_ty.const_array(&shim_entries));
        shim_table.set_linkage(Linkage::Private);
        shim_table.set_constant(true);
        let resolver_ty = i8_ptr.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let shim_resolve = module.add_function("press_shim_resolve", resolver_ty, None);
        shim_resolve.set_linkage(Linkage::Private);

        let mut cg = Codegen {
            ctx,
            module,
            builder,
            i32,
            i64,
            i8,
            i8_ptr,
            f64,
            i1,
            printf,
            strcmp_fn,
            press_retain,
            press_release,
            press_print,
            press_truthy,
            press_steal,
            press_foreign,
            press_foreign_count,
            press_plugin_call,
            press_plugin_register,
            uses_plugins: false,
            declared_functions: Vec::new(),
            plugins: HashMap::new(),
            shim_table,
            shim_resolve,
            foreign_calls: calls_global,
            malloc_fn,
            calloc_fn,
            free_fn,
            press_arr_free,
            pthread_create,
            pthread_join,
            thread_thunks: HashMap::new(),
            function_bodies: HashMap::new(),
            function_arity: HashMap::new(),
            press_arr_alloc,
            press_arr_len,
            press_arr_get,
            press_arr_set,
            press_hash,
            foreign_cache: HashMap::new(),
            strings: HashMap::new(),
            functions: HashMap::new(),
            named_values: HashMap::new(),
            mutable_slots: HashMap::new(),
            entry_block: None,
            param_kinds: HashMap::new(),
            function_returns: HashMap::new(),
            numeric_functions: HashMap::new(),
            current_fn: None,
            import_stack: Vec::new(),
        };
        cg.build_press_retain_body();
        cg.build_press_release_body();
        cg.build_press_print_body();
        cg.build_press_hash_body();
        cg.build_press_truthy_body();
        cg.build_press_steal_body();
        cg.build_press_shim_resolve_body(specs.len());
        cg.build_press_foreign_body();
        cg.build_press_foreign_count_body();
        cg.build_press_arr_alloc_body();
        cg.build_press_arr_len_body();
        cg.build_press_arr_get_body();
        cg.build_press_arr_set_body();
        cg
    }

    pub fn module(&self) -> &Module<'ctx> {
        &self.module
    }

    // ---- Static representation inference ----------------------------------

    fn join_kinds(a: ReprKind, b: ReprKind) -> ReprKind {
        if a == b {
            a
        } else {
            ReprKind::Boxed
        }
    }

    fn infer_kind(
        &self,
        expr: &Expr,
        env: &HashMap<String, ReprKind>,
    ) -> ReprKind {
        match expr {
            Expr::Number(_) | Expr::Neg(_) => ReprKind::Num,
            Expr::Boolean(_) => ReprKind::Bool,
            Expr::String(_) | Expr::Null | Expr::Steal { .. } | Expr::Use { .. }
            | Expr::Import { .. }
            | Expr::Loop { .. } | Expr::ForeignCall { .. }
            | Expr::FunctionDef(..) => ReprKind::Boxed,
            Expr::Variable(name) => {
                if self.mutable_slots.contains_key(name) {
                    ReprKind::Boxed
                } else {
                    env.get(name).copied().unwrap_or(ReprKind::Boxed)
                }
            }
            Expr::BinaryOp { op, .. } => {
                if Self::comparison_op(op).is_some() {
                    ReprKind::Bool
                } else {
                    ReprKind::Num
                }
            }
            Expr::FunctionCall(name, _) => match name.as_str() {
                "len" => ReprKind::Num,
                "arr" | "get" | "set" | "free" | "spawn" | "join" => ReprKind::Boxed,
                _ => self
                    .function_returns
                    .get(name)
                    .copied()
                    .unwrap_or(ReprKind::Num),
            },
            Expr::Let { bindings, body } => {
                let mut inner = env.clone();
                for b in bindings {
                    let kind = b
                        .default
                        .as_ref()
                        .map(|d| self.infer_kind(d, &inner))
                        .unwrap_or(ReprKind::Boxed);
                    inner.insert(b.name.clone(), kind);
                }
                self.infer_kind(body, &inner)
            }
            Expr::Try { body, handler } => {
                Self::join_kinds(self.infer_kind(body, env), self.infer_kind(handler, env))
            }
            Expr::IfCond(_, then_b, else_b) => {
                let t = self.infer_kind(then_b, env);
                let e = else_b
                    .as_ref()
                    .map(|b| self.infer_kind(b, env))
                    .unwrap_or(ReprKind::Boxed);
                Self::join_kinds(t, e)
            }
            Expr::Block(exprs) => exprs
                .last()
                .map(|e| self.infer_kind(e, env))
                .unwrap_or(ReprKind::Boxed),
            Expr::Update { value, .. } | Expr::Return(value) => self.infer_kind(value, env),
        }
    }

    /// Walk call sites once to decide which parameters are known-numeric.
    /// A parameter used only with numeric arguments can enter as a raw f64.
    fn infer_param_kinds(
        &self,
        fn_defs: &[(String, Vec<String>, Expr)],
        body_lines: &[Expr],
    ) -> HashMap<String, Vec<ReprKind>> {
        let mut kinds: HashMap<String, Vec<ReprKind>> = HashMap::new();
        for (_name, params, body) in fn_defs {
            let mut env = HashMap::new();
            for p in params {
                env.insert(p.clone(), ReprKind::Num);
            }
            self.visit_calls(body, &mut env, &mut kinds);
        }
        let mut env = HashMap::new();
        for expr in body_lines {
            self.visit_calls(expr, &mut env, &mut kinds);
        }
        kinds
    }

    /// Helper used by `infer_param_kinds` for nested expressions.
    fn visit_calls(
        &self,
        expr: &Expr,
        env: &mut HashMap<String, ReprKind>,
        kinds: &mut HashMap<String, Vec<ReprKind>>,
    ) {
        match expr {
            Expr::FunctionCall(name, args) => {
                for a in args {
                    self.visit_calls(a, env, kinds);
                }
                // Native array builtins are not user functions; don't pollute param inference.
                if matches!(
                    name.as_str(),
                    "arr" | "len" | "get" | "set" | "free" | "band" | "bor" | "bxor"
                        | "bnot" | "shl" | "shr" | "hash" | "spawn" | "join"
                ) {
                    return;
                }
                let arg_kinds: Vec<_> = args.iter().map(|a| self.infer_kind(a, env)).collect();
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
                        .map(|d| self.infer_kind(d, &inner))
                        .unwrap_or(ReprKind::Boxed);
                    inner.insert(b.name.clone(), kind);
                }
                self.visit_calls(body, &mut inner, kinds);
            }
            Expr::Neg(e) | Expr::Return(e) => self.visit_calls(e, env, kinds),
            Expr::BinaryOp { left, right, .. } => {
                self.visit_calls(left, env, kinds);
                self.visit_calls(right, env, kinds);
            }
            Expr::IfCond(c, t, e) => {
                self.visit_calls(c, env, kinds);
                self.visit_calls(t, env, kinds);
                if let Some(e) = e {
                    self.visit_calls(e, env, kinds);
                }
            }
            Expr::Loop { condition, body } => {
                self.visit_calls(condition, env, kinds);
                self.visit_calls(body, env, kinds);
            }
            Expr::Try { body, handler } => {
                self.visit_calls(body, env, kinds);
                let mut inner = env.clone();
                inner.insert("err".to_string(), ReprKind::Boxed);
                self.visit_calls(handler, &mut inner, kinds);
            }
            Expr::Block(exprs) => {
                for e in exprs {
                    self.visit_calls(e, env, kinds);
                }
            }
            Expr::Update { value, .. } => self.visit_calls(value, env, kinds),
            Expr::FunctionDef(_, params, body) => {
                let mut inner = env.clone();
                for p in params {
                    inner.insert(p.clone(), ReprKind::Num);
                }
                self.visit_calls(body, &mut inner, kinds);
            }
            Expr::ForeignCall { args, .. } => {
                for a in args {
                    self.visit_calls(a, env, kinds);
                }
            }
            Expr::Variable(_) | Expr::Number(_) | Expr::String(_) | Expr::Boolean(_)
            | Expr::Null | Expr::Steal { .. } | Expr::Use { .. } | Expr::Import { .. } => {}
        }
    }

    // ---- Value encoding helpers -------------------------------------------

    /// Constant press_val for a tag with a constant integer payload.
    fn tag_const(&self, tag: u64, payload: u64) -> IntValue<'ctx> {
        self.i64.const_int(value::encode(tag, payload), false)
    }

    /// Constant for the 4-bit tag field used by the runtime switch.
    fn tag_bits_const(&self, tag: u64) -> IntValue<'ctx> {
        self.i64.const_int(((tag + 8) & 0x000F) as u64, false)
    }

    /// Extract the inline f64 from a press_val. The caller must have checked
    /// `is_number` when the value may be tagged.
    fn val_to_float(&self, v: IntValue<'ctx>) -> FloatValue<'ctx> {
        let f = self.builder.build_bit_cast(v, self.f64, "num").unwrap();
        match f {
            BasicValueEnum::FloatValue(f) => f,
            _ => unreachable!(),
        }
    }

    /// Bit pattern of an unboxed number. Arithmetic keeps values as `f64`
    /// until they escape, so no per-operation tag check is needed here.
    fn num_bits(&self, fv: FloatValue<'ctx>) -> IntValue<'ctx> {
        match self.builder.build_bit_cast(fv, self.i64, "num_bits").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        }
    }

    /// Convert an internal representation to the f64 used by arithmetic.
    /// A number press_val already holds the f64 bits, so a bitcast recovers
    /// it exactly; tagged values bitcast to some NaN, which propagates as
    /// NaN through arithmetic. Runtime callers (e.g. `get()` on a numeric
    //  array) therefore stay numeric without a tag check on this path.
    fn as_num(&self, r: Repr<'ctx>) -> FloatValue<'ctx> {
        match r {
            Repr::Num(f) => f,
            Repr::Candidate(v) | Repr::Boxed(v) => self.val_to_float(v),
            Repr::Bool(c) => {
                let f = self.builder.build_unsigned_int_to_float(c, self.f64, "bool_num").unwrap();
                f
            }
        }
    }

    /// The single coercion point where an unboxed value becomes a `press_val`.
    fn as_boxed(&self, r: Repr<'ctx>) -> IntValue<'ctx> {
        match r {
            Repr::Num(f) => self.num_bits(f),
            Repr::Bool(c) => self.bool_val(c),
            Repr::Boxed(v) | Repr::Candidate(v) => v,
        }
    }

    /// Coerce a representation to an i1 boolean value.
    fn as_bool(&self, r: Repr<'ctx>) -> IntValue<'ctx> {
        match r {
            Repr::Bool(c) => c,
            Repr::Num(f) => self
                .builder
                .build_float_compare(FloatPredicate::UNE, f, self.f64.const_float(0.0), "bool")
                .unwrap(),
            Repr::Candidate(v) => self.as_bool(Repr::Num(self.val_to_float(v))),
            Repr::Boxed(v) => self.call_truthy(v),
        }
    }

    /// Lower a condition to i1 without boxing when the value is already
    /// numeric or boolean.
    fn as_cond(&self, r: Repr<'ctx>) -> IntValue<'ctx> {
        match r {
            Repr::Bool(c) => c,
            Repr::Num(f) => self
                .builder
                .build_float_compare(FloatPredicate::UNE, f, self.f64.const_float(0.0), "num_truthy")
                .unwrap(),
            Repr::Candidate(v) => self.as_cond(Repr::Num(self.val_to_float(v))),
            Repr::Boxed(v) => self.call_truthy(v),
        }
    }

    /// Tag an integer payload (already ptrtoint'd, if a pointer).
    fn val_tagged(&self, tag: u64, payload: IntValue<'ctx>) -> IntValue<'ctx> {
        let masked = self
            .builder
            .build_and(payload, self.i64.const_int(value::PAYLOAD_MASK, false), "payload")
            .unwrap();
        self.builder
            .build_or(masked, self.tag_const(tag, 0), "tagged")
            .unwrap()
    }

    /// String literal: the bytes live in a read-only global; the payload is
    /// the low 48 bits of its address.
    fn val_string(&mut self, s: &str) -> IntValue<'ctx> {
        let p = self.string_ptr(s);
        let bits = self.builder.build_ptr_to_int(p, self.i64, "str_bits").unwrap();
        self.val_tagged(value::TAG_STR, bits)
    }

    /// `(v & NAN_MASK) != NAN_MASK` — one AND and one compare.
    fn is_number(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        let masked = self
            .builder
            .build_and(v, self.i64.const_int(value::NAN_MASK, false), "isnum_mask")
            .unwrap();
        self.builder
            .build_int_compare(
                IntPredicate::NE,
                masked,
                self.i64.const_int(value::NAN_MASK, false),
                "is_number",
            )
            .unwrap()
    }

    fn tag_bits(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        let shifted = self
            .builder
            .build_right_shift(v, self.i64.const_int(48, false), false, "tag_shift")
            .unwrap();
        self.builder
            .build_and(shifted, self.i64.const_int(0x000F, false), "tag_bits")
            .unwrap()
    }

    fn is_tag(&self, v: IntValue<'ctx>, tag: u64) -> IntValue<'ctx> {
        let tagged = self
            .builder
            .build_not(self.is_number(v), "tagged")
            .unwrap();
        let tag_eq = self
            .builder
            .build_int_compare(IntPredicate::EQ, self.tag_bits(v), self.tag_bits_const(tag), "tag_eq")
            .unwrap();
        self.builder.build_and(tagged, tag_eq, "is_tag").unwrap()
    }

    fn payload(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        self.builder
            .build_and(v, self.i64.const_int(value::PAYLOAD_MASK, false), "payload")
            .unwrap()
    }

    fn payload_ptr(&self, v: IntValue<'ctx>) -> PointerValue<'ctx> {
        self.builder
            .build_int_to_ptr(self.payload(v), self.i8_ptr, "payload_ptr")
            .unwrap()
    }

    fn bool_val(&self, cmp: IntValue<'ctx>) -> IntValue<'ctx> {
        let result = self
            .builder
            .build_select(
                cmp,
                self.tag_const(value::TAG_BOOL_TRUE, 0),
                self.tag_const(value::TAG_BOOL_FALSE, 0),
                "bool_val",
            )
            .unwrap();
        match result {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        }
    }

    fn string_ptr(&mut self, s: &str) -> PointerValue<'ctx> {
        if let Some(g) = self.strings.get(s) {
            return g.as_pointer_value();
        }
        let g = self
            .builder
            .build_global_string_ptr(s, &format!("str_{}", self.strings.len()))
            .expect("build_global_string_ptr failed");
        self.strings.insert(s.to_string(), g);
        g.as_pointer_value()
    }

    // ---- Compilation -------------------------------------------------------

    pub fn compile_entry(&mut self, source: &str) -> Result<(), String> {
        let lines = crate::parser::logical_lines(source);
        let mut body_lines: Vec<Expr> = Vec::new();
        let mut fn_defs: Vec<(String, Vec<String>, Expr)> = Vec::new();
        for line in &lines {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with("def ") {
                let mut env = crate::parser::Environment {
                    variables: HashMap::new(),
                    functions: HashMap::new(),
                };
                let (expr, _) = crate::parser::parse_def(line, 0, &mut env)
                    .map_err(|e| format!("parse error in def: {}", e))?;
                if let Expr::FunctionDef(name, params, body) = expr {
                    fn_defs.push((name, params, *body));
                } else {
                    return Err("expected FunctionDef".into());
                }
            } else {
                let (expr, end) = crate::parser::parse_expr(line, 0)
                    .map_err(|e| format!("parse error: {}", e))?;
                if !line[end..].trim().is_empty() {
                    return Err("trailing input after expression".into());
                }
                body_lines.push(expr);
            }
        }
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
        for (name, params, body) in &fn_defs {
            self.function_bodies.insert(name.clone(), body.clone());
            self.function_arity.insert(name.clone(), params.len());
        }
        self.param_kinds = self.infer_param_kinds(&fn_defs, &body_lines);
        for (name, params, body) in &fn_defs {
            let mut env = HashMap::new();
            for (i, p) in params.iter().enumerate() {
                let kind = self
                    .param_kinds
                    .get(name)
                    .and_then(|v| v.get(i))
                    .copied()
                    .unwrap_or(ReprKind::Num);
                env.insert(p.clone(), kind);
            }
            let kind = self.infer_kind(body, &env);
            self.function_returns.insert(name.clone(), kind);
        }
        for (_, _, body) in &fn_defs {
            validate_press_ui_runs(body, &fn_defs, &self.function_returns)?;
        }
        for expr in &body_lines {
            validate_press_ui_runs(expr, &fn_defs, &self.function_returns)?;
        }
        for (name, params, _) in &fn_defs {
            self.declare_function(name, params)?;
        }
        // Only synthesize a C entry point when the user did not define `main`.
        if self.functions.get("main").is_none() {
            let ft = self.i32.fn_type(&[], false);
            let fv = self.module.add_function("main", ft, None);
            self.functions.insert("main".to_string(), fv);
        }
        let main = self.functions.get("main").unwrap().clone();
        let main_entry = self.ctx.append_basic_block(main.clone(), "entry");
        self.builder.position_at_end(main_entry);
        self.entry_block = Some(main_entry);
        // Callback names must be in the host table before any call can ask the
        // plugin to invoke one, so this runs ahead of the program body.
        if !self.plugins.is_empty() {
            self.register_plugin_callbacks();
        }
        // Function bodies are emitted serially: inkwell's Context/Module are
        // not Sync, so per-function codegen cannot share them across threads.
        for (name, params, body) in &fn_defs {
            self.compile_function_body(name, params, body)?;
        }
        self.builder.position_at_end(main_entry);
        if !body_lines.is_empty() {
            // The program's final value is its only implicit output; all other
            // output comes from stolen languages.
            let mut last = None;
            for expr in body_lines.iter() {
                last = Some(self.compile_expr(expr)?);
            }
            let last = last.unwrap();
            let v = self.as_boxed(last);
            self.call_press_print(v);
        }
        let mainexit = self.ctx.append_basic_block(main.clone(), "mainexit");
        self.builder.build_unconditional_branch(mainexit).unwrap();
        self.builder.position_at_end(mainexit);
        self.builder
            .build_return(Some(&self.i32.const_int(0, false).as_basic_value_enum()))
            .ok();
        self.entry_block = None;
        Ok(())
    }

    fn declare_function(
        &mut self,
        name: &str,
        params: &[String],
    ) -> Result<FunctionValue<'ctx>, String> {
        if let Some(fv) = self.functions.get(name) {
            if fv.count_basic_blocks() > 0 {
                return Err(format!("duplicate definition of function `{}`", name));
            }
            return Ok(fv.clone());
        }
        // Internal numeric functions use an unboxed f64 ABI; everything else
        // keeps the uniform press_val (i64) ABI used at foreign boundaries.
        let numeric = self.function_returns.get(name) == Some(&ReprKind::Num)
            && params.iter().enumerate().all(|(i, _)| {
                self.param_kinds
                    .get(name)
                    .and_then(|v| v.get(i))
                    .copied()
                    .unwrap_or(ReprKind::Num)
                    == ReprKind::Num
            });
        self.numeric_functions.insert(name.to_string(), numeric);
        if !self.declared_functions.iter().any(|n| n == name) {
            self.declared_functions.push(name.to_string());
        }
        let ft = if numeric {
            let pt_meta: Vec<BasicMetadataTypeEnum<'ctx>> =
                params.iter().map(|_| self.f64.into()).collect();
            self.f64.fn_type(&pt_meta, false)
        } else {
            let pt_meta: Vec<BasicMetadataTypeEnum<'ctx>> =
                params.iter().map(|_| self.i64.into()).collect();
            self.i64.fn_type(&pt_meta, false)
        };
        let fv = self.module.add_function(name, ft, None);
        self.functions.insert(name.to_string(), fv.clone());
        Ok(fv)
    }

    fn compile_function_body(
        &mut self,
        name: &str,
        params: &[String],
        body: &Expr,
    ) -> Result<(), String> {
        let fv = self.functions.get(name).unwrap().clone();
        let entry = self.ctx.append_basic_block(fv, "entry");
        self.builder.position_at_end(entry);
        // Slots are per-function SSA values; never reuse the caller's map.
        let saved_entry = self.entry_block.replace(entry);
        let saved_slots = std::mem::take(&mut self.mutable_slots);
        let numeric = self.numeric_functions.get(name).copied().unwrap_or(false);
        let saved_current = self.current_fn.replace(name.to_string());
        let mut saved: Vec<(String, Option<Repr<'ctx>>)> = Vec::new();
        for i in 0..fv.count_params() as usize {
            let repr = match fv.get_nth_param(i as u32) {
                Some(BasicValueEnum::FloatValue(v)) => Repr::Num(v),
                Some(BasicValueEnum::IntValue(v)) => {
                    let kind = self
                        .param_kinds
                        .get(name)
                        .and_then(|v| v.get(i))
                        .copied()
                        .unwrap_or(ReprKind::Num);
                    match kind {
                        ReprKind::Num => Repr::Candidate(v),
                        ReprKind::Bool | ReprKind::Boxed => Repr::Boxed(v),
                    }
                }
                _ => return Err(format!("missing param {}", i)),
            };
            let pname = &params[i];
            let prev = self.named_values.insert(pname.clone(), repr);
            saved.push((pname.clone(), prev));
        }
        let body_val = self.compile_expr(body)?;
        self.function_returns.insert(name.to_string(), body_val.kind());
        let result = if numeric {
            self.as_num(body_val).as_basic_value_enum()
        } else {
            self.as_boxed(body_val).as_basic_value_enum()
        };
        self.builder
            .build_return(Some(&result))
            .map_err(|e| format!("return: {}", e))?;
        self.current_fn = saved_current;
        self.mutable_slots = saved_slots;
        self.entry_block = saved_entry;
        for (pname, prev) in saved {
            match prev {
                Some(p) => {
                    self.named_values.insert(pname, p);
                }
                None => {
                    self.named_values.remove(&pname);
                }
            }
        }
        Ok(())
    }

    /// Compile an expression, keeping numeric values as raw `f64` registers
    /// until they must cross an ABI boundary. No retain/release or heap calls
    /// are emitted on the numeric path.
    /// Allocate (once) or look up the entry-block slot backing `name`.
    fn slot_for(&mut self, name: &str) -> Result<PointerValue<'ctx>, String> {
        if let Some(slot) = self.mutable_slots.get(name).copied() {
            return Ok(slot);
        }
        let entry = self
            .entry_block
            .ok_or_else(|| format!("update {} outside a function", name))?;
        let saved = self.builder.get_insert_block();
        match entry.get_first_instruction() {
            Some(first) => self.builder.position_before(&first),
            None => self.builder.position_at_end(entry),
        }
        let slot = self
            .builder
            .build_alloca(self.i64, "slot")
            .map_err(|e| format!("alloca {}: {}", name, e))?;
        if let Some(block) = saved {
            self.builder.position_at_end(block);
        }
        self.mutable_slots.insert(name.to_string(), slot);
        Ok(slot)
    }

    fn slot_load(&self, slot: PointerValue<'ctx>) -> Result<Repr<'ctx>, String> {
        match self.builder.build_load(self.i64, slot, "slotval") {
            Ok(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
            Ok(_) => Err("mutable slot is not an i64".into()),
            Err(e) => Err(format!("slot load: {}", e)),
        }
    }

    fn compile_expr(&mut self, expr: &Expr) -> Result<Repr<'ctx>, String> {
        match expr {
            Expr::Number(n) => Ok(Repr::Num(self.f64.const_float(*n))),
            Expr::String(s) => Ok(Repr::Boxed(self.val_string(s))),
            Expr::Boolean(b) => Ok(Repr::Bool(self.i1.const_int(*b as u64, false))),
            Expr::Null => Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0))),
            Expr::Variable(name) => {
                if let Some(slot) = self.mutable_slots.get(name).copied() {
                    return self.slot_load(slot);
                }
                self.named_values
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("unknown variable: {}", name))
            }
            Expr::Let { bindings, body } => {
                let null = Repr::Boxed(self.tag_const(value::TAG_NULL, 0));
                let mut saved: Vec<(String, Option<Repr<'ctx>>)> = Vec::new();
                // A `let` binding shadows mutable storage too, otherwise an
                // update inside the let would write the outer variable.
                let mut saved_slots: Vec<(String, Option<PointerValue<'ctx>>)> = Vec::new();
                for b in bindings {
                    let prev = self.named_values.insert(b.name.clone(), null);
                    saved.push((b.name.clone(), prev));
                    saved_slots.push((b.name.clone(), self.mutable_slots.remove(&b.name)));
                }
                for b in bindings.iter() {
                    let v = match &b.default {
                        Some(d) => self.compile_expr(d)?,
                        None => null,
                    };
                    self.named_values.insert(b.name.clone(), v);
                }
                let result = self.compile_expr(body)?;
                for (name, prev) in saved {
                    match prev {
                        Some(p) => {
                            self.named_values.insert(name, p);
                        }
                        None => {
                            self.named_values.remove(&name);
                        }
                    }
                }
                for (name, prev) in saved_slots {
                    match prev {
                        Some(slot) => {
                            self.mutable_slots.insert(name, slot);
                        }
                        None => {
                            self.mutable_slots.remove(&name);
                        }
                    }
                }
                Ok(result)
            }
            Expr::IfCond(cond, then_b, else_b) => {
                let c = self.compile_condition(cond)?;
                // Decide the phi representation statically so each arm can be
                // coerced in its own predecessor block, not in the merge.
                let env: HashMap<String, ReprKind> = self
                    .named_values
                    .iter()
                    .map(|(k, v)| (k.clone(), v.kind()))
                    .collect();
                let then_kind = self.infer_kind(then_b, &env);
                let else_kind = else_b
                    .as_ref()
                    .map(|b| self.infer_kind(b, &env))
                    .unwrap_or(ReprKind::Boxed);
                let common = Self::join_kinds(then_kind, else_kind);
                let func = self
                    .builder
                    .get_insert_block()
                    .unwrap()
                    .get_parent()
                    .unwrap();
                let then_blk = self.ctx.append_basic_block(func.clone(), "then");
                let else_blk = self.ctx.append_basic_block(func.clone(), "else");
                let merge = self.ctx.append_basic_block(func, "ifmerge");
                self.builder
                    .build_conditional_branch(c, then_blk, else_blk)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(then_blk);
                let then_repr = self.compile_expr(then_b)?;
                let then_val = match common {
                    ReprKind::Num => self.as_num(then_repr).as_basic_value_enum(),
                    ReprKind::Bool => self.as_bool(then_repr).as_basic_value_enum(),
                    ReprKind::Boxed => self.as_boxed(then_repr).as_basic_value_enum(),
                };
                self.builder
                    .build_unconditional_branch(merge)
                    .map_err(|e| e.to_string())?;
                // The arm may itself lower to several blocks (nested ifs end
                // in their own merge); the phi must name the block that
                // actually branches to `merge`, not the arm entry block.
                let then_end = self.builder.get_insert_block().unwrap();
                self.builder.position_at_end(else_blk);
                // A missing `else` still gets its own block so the null result is
                // materialized there instead of after the then-branch terminator.
                let ev = match else_b.as_ref() {
                    Some(fb) => {
                        let fb_repr = self.compile_expr(fb)?;
                        let v = match common {
                            ReprKind::Num => self.as_num(fb_repr).as_basic_value_enum(),
                            ReprKind::Bool => self.as_bool(fb_repr).as_basic_value_enum(),
                            ReprKind::Boxed => self.as_boxed(fb_repr).as_basic_value_enum(),
                        };
                        self.builder
                            .build_unconditional_branch(merge)
                            .map_err(|e| e.to_string())?;
                        v
                    }
                    None => {
                        let v = match common {
                            ReprKind::Bool => self.i1.const_int(0, false).as_basic_value_enum(),
                            ReprKind::Num => self.f64.const_float(0.0).as_basic_value_enum(),
                            ReprKind::Boxed => self.tag_const(value::TAG_NULL, 0).as_basic_value_enum(),
                        };
                        self.builder
                            .build_unconditional_branch(merge)
                            .map_err(|e| e.to_string())?;
                        v
                    }
                };
                let else_end = self.builder.get_insert_block().unwrap();
                self.builder.position_at_end(merge);
                let phi_ty: BasicTypeEnum<'ctx> = match common {
                    ReprKind::Num => self.f64.into(),
                    ReprKind::Bool => self.i1.into(),
                    ReprKind::Boxed => self.i64.into(),
                };
                let phi = self
                    .builder
                    .build_phi(phi_ty, "ifphi")
                    .map_err(|e| e.to_string())?;
                phi.add_incoming(&[(&then_val, then_end), (&ev, else_end)]);
                match (common, phi.as_basic_value()) {
                    (ReprKind::Num, BasicValueEnum::FloatValue(v)) => Ok(Repr::Num(v)),
                    (ReprKind::Bool, BasicValueEnum::IntValue(v)) => Ok(Repr::Bool(v)),
                    (ReprKind::Boxed, BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => unreachable!("if phi type mismatch"),
                }
            }
            Expr::Try { body, handler } => {
                let b = self.compile_expr(body)?;
                let b_boxed = self.as_boxed(b);
                let is_err = self.is_tag(b_boxed, value::TAG_ERROR);
                let func = self
                    .builder
                    .get_insert_block()
                    .unwrap()
                    .get_parent()
                    .unwrap();
                let catch_blk = self.ctx.append_basic_block(func.clone(), "catch");
                let merge = self.ctx.append_basic_block(func, "trymerge");
                self.builder
                    .build_conditional_branch(is_err, catch_blk, merge)
                    .map_err(|e| e.to_string())?;
                let normal_end = self.builder.get_insert_block().unwrap();

                self.builder.position_at_end(catch_blk);
                // The error payload is already a C string; re-tag it so the
                // handler sees a normal press string. No payload means the
                // shim could not supply a message.
                let payload = self.payload(b_boxed);
                let msg_ptr = self
                    .builder
                    .build_int_to_ptr(payload, self.i8_ptr, "err_ptr")
                    .map_err(|e| e.to_string())?;
                let no_msg = self
                    .builder
                    .build_is_null(msg_ptr, "err_null")
                    .map_err(|e| e.to_string())?;
                let fallback = self.val_string("press error");
                let tagged = self.val_tagged(value::TAG_STR, payload);
                let err_val = self
                    .builder
                    .build_select(no_msg, fallback, tagged, "err_msg")
                    .map_err(|e| e.to_string())?
                    .into_int_value();
                let prev = self
                    .named_values
                    .insert("err".to_string(), Repr::Boxed(err_val));
                let h = self.compile_expr(handler)?;
                let h_boxed = self.as_boxed(h);
                self.builder
                    .build_unconditional_branch(merge)
                    .map_err(|e| e.to_string())?;
                let catch_end = self.builder.get_insert_block().unwrap();
                match prev {
                    Some(p) => {
                        self.named_values.insert("err".to_string(), p);
                    }
                    None => {
                        self.named_values.remove("err");
                    }
                }

                self.builder.position_at_end(merge);
                let phi = self
                    .builder
                    .build_phi(self.i64, "tryphi")
                    .map_err(|e| e.to_string())?;
                phi.add_incoming(&[(&b_boxed, normal_end), (&h_boxed, catch_end)]);
                Ok(Repr::Boxed(phi.as_basic_value().into_int_value()))
            }
            Expr::Loop { condition, body } => {
                // Names written anywhere in the loop must have storage before
                // the first condition evaluation. Variables already updated
                // outside the loop keep their slot and current value; a new
                // one starts from its binding (or null).
                let mut updated = BTreeSet::new();
                collect_updates(condition, &mut updated);
                collect_updates(body, &mut updated);
                for name in &updated {
                    if self.mutable_slots.contains_key(name) {
                        continue;
                    }
                    let slot = self.slot_for(name)?;
                    let init = match self.named_values.get(name).copied() {
                        Some(r) => self.as_boxed(r),
                        None => self.tag_const(value::TAG_NULL, 0),
                    };
                    self.builder
                        .build_store(slot, init)
                        .map_err(|e| format!("loop init {}: {}", name, e))?;
                }
                let func = self
                    .builder
                    .get_insert_block()
                    .unwrap()
                    .get_parent()
                    .unwrap();
                let header = self.ctx.append_basic_block(func.clone(), "loopheader");
                let body_blk = self.ctx.append_basic_block(func.clone(), "loopbody");
                let exit = self.ctx.append_basic_block(func, "loopexit");
                self.builder
                    .build_unconditional_branch(header)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(header);
                let c = self.compile_condition(condition)?;
                self.builder
                    .build_conditional_branch(c, body_blk, exit)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(body_blk);
                self.compile_expr(body)?;
                self.builder
                    .build_unconditional_branch(header)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(exit);
                Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0)))
            }
            Expr::FunctionDef(_, _, _) => Err("FunctionDef handled at top level".into()),
            Expr::Neg(e) => {
                let v = self.compile_expr(e)?;
                let neg = self
                    .builder
                    .build_float_neg(self.as_num(v), "neg")
                    .unwrap();
                Ok(Repr::Num(neg))
            }
            Expr::Update { name, value } => {
                let v = self.compile_expr(value)?;
                let boxed = self.as_boxed(v);
                let slot = self.slot_for(name)?;
                self.builder
                    .build_store(slot, boxed)
                    .map_err(|e| format!("update {}: {}", name, e))?;
                Ok(Repr::Boxed(boxed))
            }
            Expr::FunctionCall(name, args) => {
                if matches!(name.as_str(), "spawn" | "join") {
                    return self.compile_thread_builtin(name, args);
                }
                // Native array builtins are lowered directly, no foreign call.
                if matches!(name.as_str(), "arr" | "len" | "get" | "set" | "free") {
                    return self.compile_array_builtin(name, args);
                }
                if matches!(
                    name.as_str(),
                    "band" | "bor" | "bxor" | "bnot" | "shl" | "shr" | "hash"
                ) {
                    return self.compile_int_builtin(name, args);
                }
                let fv = self
                    .functions
                    .get(name)
                    .ok_or_else(|| format!("unknown function: {}", name))?
                    .clone();
                let numeric = self.numeric_functions.get(name).copied().unwrap_or(false);
                let mut arg_vals = Vec::new();
                for a in args {
                    let repr = self.compile_expr(a)?;
                    if numeric {
                        arg_vals.push(self.as_num(repr).into());
                    } else {
                        arg_vals.push(self.as_boxed(repr).into());
                    }
                }
                let call = self
                    .builder
                    .build_call(fv, &arg_vals, &format!("call_{}", name))
                    .map_err(|e| format!("call {}: {}", name, e))?;
                // Marking internal calls tailable lets recursive numeric
                // functions run in constant stack space.
                call.set_tail_call(true);
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::FloatValue(v)) => Ok(Repr::Num(v)),
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => {
                        match self.function_returns.get(name).copied() {
                            Some(ReprKind::Bool) | Some(ReprKind::Boxed) => Ok(Repr::Boxed(v)),
                            _ => Ok(Repr::Candidate(v)),
                        }
                    }
                    _ => Err("function did not return a press_val".into()),
                }
            }
            Expr::Block(exprs) => {
                let mut last = Repr::Boxed(self.tag_const(value::TAG_NULL, 0));
                for e in exprs {
                    last = self.compile_expr(e)?;
                }
                Ok(last)
            }
            Expr::Steal {
                library,
                language,
                command,
                ..
            } => {
                let lib_ptr = self.string_ptr(library);
                let lang_ptr = self.string_ptr(language);
                let (cmd_ptr, cmd_len) = match command {
                    Some(cmd) => (
                        self.string_ptr(cmd),
                        self.i64.const_int(cmd.len() as u64, false),
                    ),
                    None => (self.i8_ptr.const_null(), self.i64.const_int(0, false)),
                };
                Ok(Repr::Boxed(self.call_press_steal(
                    lib_ptr,
                    lang_ptr,
                    cmd_ptr,
                    cmd_len,
                )))
            }
            // `use()` is a binding form like `steal()`: install-only, no
            // runtime value beyond the acknowledgement string.
            Expr::Use { .. } => Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0))),
            Expr::ForeignCall {
                function,
                args,
                language,
            } => {
                let func_ptr = self.string_ptr(function);
                let lang_ptr = self.string_ptr(language);
                let mut vals = Vec::new();
                for a in args {
                    let repr = self.compile_expr(a)?;
                    vals.push(self.as_boxed(repr));
                }
                let (args_ptr, argc) = if vals.is_empty() {
                    (self.i8_ptr.const_null(), self.i64.const_int(0, false))
                } else {
                    // alloca [N x i64]; GEP over the array type with (0, i).
                    let arr_ty = self.i64.array_type(vals.len() as u32);
                    let array = self.builder.build_alloca(arr_ty, "foreign_args").unwrap();
                    let zero = self.i64.const_int(0, false);
                    for (i, v) in vals.iter().enumerate() {
                        let idx = self.i64.const_int(i as u64, false);
                        let slot = unsafe {
                            self.builder
                                .build_in_bounds_gep(arr_ty, array, &[zero, idx], "arg_slot")
                        }
                        .unwrap();
                        self.builder.build_store(slot, *v).unwrap();
                    }
                    let bytes = self
                        .builder
                        .build_bit_cast(array, self.i8_ptr, "foreign_bytes")
                        .unwrap();
                    let bytes = match bytes {
                        BasicValueEnum::PointerValue(p) => p,
                        _ => unreachable!(),
                    };
                    (bytes, self.i64.const_int(vals.len() as u64, false))
                };
                if let Some(target) = self.plugins.get(&language.to_ascii_lowercase()).cloned() {
                    // Installed plugin: dispatch through the plugin host runtime
                    // instead of the weak-shim table. The manifest is the
                    // contract, so calling an undeclared function is a build
                    // error rather than a runtime surprise.
                    if !target.functions.iter().any(|f| f == function) {
                        return Err(format!(
                            "plugin `{}` does not export `{}`; it declares {}",
                            language,
                            function,
                            target.functions.join(", ")
                        ));
                    }
                    self.uses_plugins = true;
                    return Ok(Repr::Boxed(self.call_press_plugin(
                        lang_ptr, func_ptr, args_ptr, argc,
                    )));
                }
                let cache_key = format!("{}#{}", language, function);
                Ok(Repr::Boxed(self.call_press_foreign(
                    func_ptr,
                    lang_ptr,
                    args_ptr,
                    argc,
                    &cache_key,
                )))
            }
            Expr::BinaryOp { op, left, right } => self.compile_binary_op(op, left, right),
            Expr::Import { module, .. } => {
                let module_path = std::env::current_dir()
                    .unwrap_or_else(|_| std::path::PathBuf::from("."))
                    .join(format!("{}.pressl", module));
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
                if !module_path.exists() {
                    return Err(format!(
                        "module '{}' not found at {}",
                        module,
                        module_path.display()
                    ));
                }
                self.import_stack.push(canonical);
                let source = std::fs::read_to_string(&module_path)
                    .map_err(|e| format!("failed to read module '{}': {}", module, e))?;
                for line in crate::parser::logical_lines(&source) {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') || !line.starts_with("def ") {
                        continue;
                    }
                    let mut env = crate::parser::Environment {
                        variables: HashMap::new(),
                        functions: HashMap::new(),
                    };
                    let (expr, _) = crate::parser::parse_def(line, 0, &mut env)
                        .map_err(|e| format!("parse error in imported def '{}': {}", module, e))?;
                    if let Expr::FunctionDef(name, params, body) = expr {
                        self.declare_function(&name, &params)?;
                        self.compile_function_body(&name, &params, &body)?;
                    }
                }
                self.import_stack.pop();
                Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0)))
            }
            Expr::Return(e) => {
                let v = self.compile_expr(e)?;
                let numeric = self
                    .current_fn
                    .as_ref()
                    .and_then(|n| self.numeric_functions.get(n))
                    .copied()
                    .unwrap_or(false);
                let result = if numeric {
                    self.as_num(v).as_basic_value_enum()
                } else {
                    self.as_boxed(v).as_basic_value_enum()
                };
                self.builder
                    .build_return(Some(&result))
                    .map_err(|e| format!("return: {}", e))?;
                Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0)))
            }
        }
    }

    /// Lower a condition straight to i1 when it is numeric or boolean,
    /// avoiding a boxed bool plus a call into `press_truthy` on the hot path.
    /// Everything else still goes through the runtime truthiness rules.
    fn compile_condition(&mut self, expr: &Expr) -> Result<IntValue<'ctx>, String> {
        let v = self.compile_expr(expr)?;
        Ok(self.as_cond(v))
    }

    /// The LLVM float predicate for a comparison operator, if `op` is one.
    fn comparison_op(op: &BinOp) -> Option<FloatPredicate> {
        match op {
            BinOp::Eq => Some(FloatPredicate::OEQ),
            BinOp::Ne => Some(FloatPredicate::ONE),
            BinOp::Lt => Some(FloatPredicate::OLT),
            BinOp::Le => Some(FloatPredicate::OLE),
            BinOp::Gt => Some(FloatPredicate::OGT),
            BinOp::Ge => Some(FloatPredicate::OGE),
            _ => None,
        }
    }

    fn compile_binary_op(
        &mut self,
        op: &BinOp,
        left: &Expr,
        right: &Expr,
    ) -> Result<Repr<'ctx>, String> {
        let lv = self.compile_expr(left)?;
        let rv = self.compile_expr(right)?;
        let lf = self.as_num(lv);
        let rf = self.as_num(rv);
        match op {
            BinOp::Add => Ok(Repr::Num(
                self.builder.build_float_add(lf, rf, "add").unwrap(),
            )),
            BinOp::Sub => Ok(Repr::Num(
                self.builder.build_float_sub(lf, rf, "sub").unwrap(),
            )),
            BinOp::Mul => Ok(Repr::Num(
                self.builder.build_float_mul(lf, rf, "mul").unwrap(),
            )),
            BinOp::Div => Ok(Repr::Num(
                self.builder.build_float_div(lf, rf, "div").unwrap(),
            )),
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let cmp = self
                    .builder
                    .build_float_compare(Self::comparison_op(op).unwrap(), lf, rf, "cmp")
                    .unwrap();
                Ok(Repr::Bool(cmp))
            }
        }
    }

    // ---- Runtime call wrappers --------------------------------------------

    fn call_truthy(&self, val: IntValue<'ctx>) -> IntValue<'ctx> {
        let call = self
            .builder
            .build_call(self.press_truthy, &[val.into()], "truthy")
            .map_err(|e| format!("press_truthy: {}", e))
            .unwrap();
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_truthy did not return i1"),
        }
    }

    fn call_press_print(&self, val: IntValue<'ctx>) {
        self.builder
            .build_call(self.press_print, &[val.into()], "print")
            .unwrap();
    }

    fn call_press_steal(
        &self,
        lib: PointerValue<'ctx>,
        lang: PointerValue<'ctx>,
        cmd: PointerValue<'ctx>,
        cmd_len: IntValue<'ctx>,
    ) -> IntValue<'ctx> {
        let call = self
            .builder
            .build_call(
                self.press_steal,
                &[lib.into(), lang.into(), cmd.into(), cmd_len.into()],
                "steal",
            )
            .unwrap();
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_steal did not return a press_val"),
        }
    }

    fn malloc_bytes(&mut self, n: u64) -> Result<PointerValue<'ctx>, String> {
        let call = self
            .builder
            .build_call(
                self.malloc_fn,
                &[self.i64.const_int(n, false).into()],
                "malloc",
            )
            .map_err(|e| e.to_string())?;
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::PointerValue(p)) => Ok(p),
            _ => Err("malloc did not return a pointer".into()),
        }
    }

    /// Build (once) the C-ABI trampoline that a pthread runs: take the boxed
    /// argument, call the target with the ABI it was declared with, free the
    /// argument box, return null.
    fn thread_thunk(&mut self, name: &str) -> Result<FunctionValue<'ctx>, String> {
        if let Some(thunk) = self.thread_thunks.get(name).copied() {
            return Ok(thunk);
        }
        let target = self
            .functions
            .get(name)
            .cloned()
            .ok_or_else(|| format!("spawn(): unknown function `{}`", name))?;
        let thunk_ty = self.i8_ptr.fn_type(&[self.i8_ptr.into()], false);
        let thunk = self
            .module
            .add_function(&format!("press_thread_{}", name), thunk_ty, None);
        let saved = self.builder.get_insert_block();
        let entry = self.ctx.append_basic_block(thunk, "entry");
        self.builder.position_at_end(entry);
        let raw = match thunk.get_nth_param(0) {
            Some(BasicValueEnum::PointerValue(p)) => p,
            _ => return Err("thread thunk argument is not a pointer".into()),
        };
        let boxed = self
            .builder
            .build_load(self.i64, raw, "thread_arg")
            .map_err(|e| e.to_string())?
            .into_int_value();
        if self.numeric_functions.get(name).copied().unwrap_or(false) {
            let f = self
                .builder
                .build_bit_cast(boxed, self.f64, "thread_argf")
                .map_err(|e| e.to_string())?
                .into_float_value();
            self.builder
                .build_call(target, &[f.into()], "thread_call")
                .map_err(|e| e.to_string())?;
        } else {
            self.builder
                .build_call(target, &[boxed.into()], "thread_call")
                .map_err(|e| e.to_string())?;
        }
        self.builder
            .build_call(self.free_fn, &[raw.into()], "thread_free_arg")
            .map_err(|e| e.to_string())?;
        let null = self.i8_ptr.const_null();
        self.builder
            .build_return(Some(&null.as_basic_value_enum()))
            .map_err(|e| e.to_string())?;
        if let Some(block) = saved {
            self.builder.position_at_end(block);
        }
        self.thread_thunks.insert(name.to_string(), thunk);
        Ok(thunk)
    }

    /// `spawn(f, arg)` / `join(handle)`. Handles are `TAG_CELL` payloads that
    /// own a small malloc block holding the `pthread_t`. State is shared by
    /// passing an array; `join` is the synchronization point.
    fn compile_thread_builtin(
        &mut self,
        name: &str,
        args: &[Expr],
    ) -> Result<Repr<'ctx>, String> {
        match name {
            "spawn" => {
                if args.len() != 2 {
                    return Err(format!("spawn() takes 2 args, got {}", args.len()));
                }
                let fname = match &args[0] {
                    Expr::Variable(n) => n.clone(),
                    _ => {
                        return Err(
                            "spawn() expects a press function name as its first argument".into()
                        )
                    }
                };
                if !self.functions.contains_key(&fname) {
                    return Err(format!("spawn(): unknown function `{}`", fname));
                }
                if self.function_arity.get(&fname).copied().unwrap_or(0) != 1 {
                    return Err("spawn(): target must take exactly one argument".into());
                }
                if let Some(body) = self.function_bodies.get(&fname).cloned() {
                    if expr_has_foreign(&body, &self.function_bodies, &mut BTreeSet::new()) {
                        return Err(format!(
                            "spawn(): `{}` reaches a foreign call; shims are process-global and not thread-safe",
                            fname
                        ));
                    }
                }
                let r = self.compile_expr(&args[1])?;
                let boxed = self.as_boxed(r);
                let arg_ptr = self.malloc_bytes(8)?;
                self.builder
                    .build_store(arg_ptr, boxed)
                    .map_err(|e| e.to_string())?;
                // 64 bytes is comfortably larger than pthread_t on every
                // supported host.
                let out_ptr = self.malloc_bytes(64)?;
                let thunk = self.thread_thunk(&fname)?;
                let thunk_ptr = thunk.as_global_value().as_pointer_value();
                let null = self.i8_ptr.const_null();
                self.builder
                    .build_call(
                        self.pthread_create,
                        &[
                            out_ptr.into(),
                            null.into(),
                            thunk_ptr.into(),
                            arg_ptr.into(),
                        ],
                        "pthread_create",
                    )
                    .map_err(|e| e.to_string())?;
                let bits = self
                    .builder
                    .build_ptr_to_int(out_ptr, self.i64, "thread_bits")
                    .map_err(|e| e.to_string())?;
                Ok(Repr::Boxed(self.val_tagged(value::TAG_CELL, bits)))
            }
            "join" => {
                if args.len() != 1 {
                    return Err(format!("join() takes 1 arg, got {}", args.len()));
                }
                let r = self.compile_expr(&args[0])?;
                let handle = self.as_boxed(r);
                let func = self
                    .builder
                    .get_insert_block()
                    .unwrap()
                    .get_parent()
                    .unwrap();
                let join_blk = self.ctx.append_basic_block(func.clone(), "thread_join");
                let done = self.ctx.append_basic_block(func, "thread_done");
                let is_thread = self.is_tag(handle, value::TAG_CELL);
                self.builder
                    .build_conditional_branch(is_thread, join_blk, done)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(join_blk);
                let p = self.payload_ptr(handle);
                // pthread_join takes the pthread_t by value while
                // pthread_create takes a pointer to it; both are one machine
                // word on every supported host, so load the stored value and
                // pass its bits through the pointer-typed parameter.
                let tid = self
                    .builder
                    .build_load(self.i64, p, "thread_tid")
                    .map_err(|e| e.to_string())?
                    .into_int_value();
                let tid_ptr = self
                    .builder
                    .build_int_to_ptr(tid, self.i8_ptr, "thread_tid_ptr")
                    .map_err(|e| e.to_string())?;
                let null = self.i8_ptr.const_null();
                self.builder
                    .build_call(
                        self.pthread_join,
                        &[tid_ptr.into(), null.into()],
                        "pthread_join",
                    )
                    .map_err(|e| e.to_string())?;
                self.builder
                    .build_call(self.free_fn, &[p.into()], "thread_free")
                    .map_err(|e| e.to_string())?;
                self.builder
                    .build_unconditional_branch(done)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(done);
                Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0)))
            }
            _ => unreachable!(),
        }
    }

    /// Integer/bits builtins. press still has one numeric type (`f64`), so
    /// these truncate to `i64`, operate, and convert back; values beyond
    /// 2^53 are not exact. `hash` returns 53 bits so the result is exact.
    fn compile_int_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Repr<'ctx>, String> {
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
            let r = self.compile_expr(&args[0])?;
            let v = self.as_boxed(r);
            let call = self
                .builder
                .build_call(self.press_hash, &[v.into()], "hash")
                .map_err(|e| e.to_string())?;
            return match call.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::FloatValue(f)) => Ok(Repr::Num(f)),
                _ => Err("press_hash did not return a number".into()),
            };
        }
        let mut ints = Vec::with_capacity(args.len());
        for a in args {
            let r = self.compile_expr(a)?;
            let f = self.as_num(r);
            ints.push(
                self.builder
                    .build_float_to_signed_int(f, self.i64, "toint")
                    .map_err(|e| e.to_string())?,
            );
        }
        let result = match name {
            "band" => self
                .builder
                .build_and(ints[0], ints[1], "band")
                .map_err(|e| e.to_string())?,
            "bor" => self
                .builder
                .build_or(ints[0], ints[1], "bor")
                .map_err(|e| e.to_string())?,
            "bxor" => self
                .builder
                .build_xor(ints[0], ints[1], "bxor")
                .map_err(|e| e.to_string())?,
            "bnot" => self
                .builder
                .build_not(ints[0], "bnot")
                .map_err(|e| e.to_string())?,
            "shl" | "shr" => {
                // LLVM treats a shift >= bit width as poison; keep it in range.
                let n = self
                    .builder
                    .build_and(ints[1], self.i64.const_int(63, false), "shift_mask")
                    .map_err(|e| e.to_string())?;
                if name == "shl" {
                    self.builder
                        .build_left_shift(ints[0], n, "shl")
                        .map_err(|e| e.to_string())?
                } else {
                    self.builder
                        .build_right_shift(ints[0], n, true, "shr")
                        .map_err(|e| e.to_string())?
                }
            }
            _ => unreachable!(),
        };
        Ok(Repr::Num(
            self.builder
                .build_signed_int_to_float(result, self.f64, "fromint")
                .map_err(|e| e.to_string())?,
        ))
    }

    fn compile_array_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        match name {
            "arr" => {
                if args.len() != 1 {
                    return Err(format!("arr() takes 1 arg, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let n = self.as_boxed(r0);
                let call = self
                    .builder
                    .build_call(self.press_arr_alloc, &[n.into()], "arr_alloc")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_alloc did not return a press_val".into()),
                }
            }
            "len" => {
                if args.len() != 1 {
                    return Err(format!("len() takes 1 arg, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                let call = self
                    .builder
                    .build_call(self.press_arr_len, &[a.into()], "arr_len")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => {
                        Ok(Repr::Num(self.val_to_float(v)))
                    }
                    _ => Err("press_arr_len did not return a press_val".into()),
                }
            }
            "get" => {
                if args.len() != 2 {
                    return Err(format!("get() takes 2 args, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                let r1 = self.compile_expr(&args[1])?;
                let i = self.as_boxed(r1);
                let call = self
                    .builder
                    .build_call(self.press_arr_get, &[a.into(), i.into()], "arr_get")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_get did not return a press_val".into()),
                }
            }
            "free" => {
                if args.len() != 1 {
                    return Err(format!("free() takes 1 arg, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                // Emit the helper only for programs that call `free`; an
                // unconditional body would put `free` into every binary and
                // make the heap-free arithmetic IR assertion meaningless.
                if self.press_arr_free.count_basic_blocks() == 0 {
                    let saved = self.builder.get_insert_block();
                    self.build_press_arr_free_body();
                    if let Some(block) = saved {
                        self.builder.position_at_end(block);
                    }
                }
                let call = self
                    .builder
                    .build_call(self.press_arr_free, &[a.into()], "arr_free")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_free did not return a press_val".into()),
                }
            }
            "set" => {
                if args.len() != 3 {
                    return Err(format!("set() takes 3 args, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                let r1 = self.compile_expr(&args[1])?;
                let i = self.as_boxed(r1);
                let r2 = self.compile_expr(&args[2])?;
                let v = self.as_boxed(r2);
                let call = self
                    .builder
                    .build_call(
                        self.press_arr_set,
                        &[a.into(), i.into(), v.into()],
                        "arr_set",
                    )
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_set did not return a press_val".into()),
                }
            }
            _ => unreachable!(),
        }
    }

    /// Declare which plugin tags this project may call. Must be set before
    /// `compile_entry` so bare `name(args)@tag` calls lower through the plugin
    /// runtime.
    pub fn set_plugins(&mut self, targets: Vec<PluginTarget>) {
        for target in targets {
            self.plugins.insert(target.tag.to_ascii_lowercase(), target);
        }
    }

    /// Whether any call in this program goes to a plugin rather than a shim.
    pub fn uses_plugins(&self) -> bool {
        self.uses_plugins
    }

    fn call_press_plugin(
        &mut self,
        tag: PointerValue<'ctx>,
        func: PointerValue<'ctx>,
        args: PointerValue<'ctx>,
        argc: IntValue<'ctx>,
    ) -> IntValue<'ctx> {
        // Plugin tags fully bypass the shim cache: there is no function pointer
        // to cache, the work is a round trip to another process.
        let argc32 = self
            .builder
            .build_int_truncate(argc, self.i32, "plugin_argc")
            .unwrap();
        let call = self
            .builder
            .build_call(
                self.press_plugin_call,
                &[tag.into(), func.into(), args.into(), argc32.into()],
                "plugin_call",
            )
            .unwrap();
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_plugin_call did not return a press_val"),
        }
    }

    /// Every zero-argument function with the uniform `press_val` ABI becomes a
    /// plugin callback target. A separate process cannot `dlsym` a Press
    /// function, so the host needs its own name table; functions with the
    /// unboxed numeric ABI cannot be called and are skipped.
    fn register_plugin_callbacks(&mut self) {
        for name in self.declared_functions.clone() {
            let numeric = self
                .numeric_functions
                .get(&name)
                .copied()
                .unwrap_or(false);
            let has_params = self
                .function_arity
                .get(&name)
                .copied()
                .unwrap_or(usize::MAX)
                != 0;
            if numeric || has_params {
                continue;
            }
            let Some(fv) = self.functions.get(&name).cloned() else {
                continue;
            };
            let name_ptr = self.string_ptr(&name);
            let fn_ptr = self
                .builder
                .build_pointer_cast(
                    fv.as_global_value().as_pointer_value(),
                    self.i8_ptr,
                    "plugin_cb",
                )
                .unwrap();
            self.builder
                .build_call(
                    self.press_plugin_register,
                    &[name_ptr.into(), fn_ptr.into()],
                    "",
                )
                .ok();
        }
    }

    fn call_press_foreign(
        &mut self,
        func: PointerValue<'ctx>,
        lang: PointerValue<'ctx>,
        args: PointerValue<'ctx>,
        argc: IntValue<'ctx>,
        cache_key: &str,
    ) -> IntValue<'ctx> {
        let slot = self.foreign_cache_slot(cache_key);
        let call = self
            .builder
            .build_call(
                self.press_foreign,
                &[
                    func.into(),
                    lang.into(),
                    args.into(),
                    argc.into(),
                    slot.into(),
                ],
                "foreign",
            )
            .unwrap();
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_foreign did not return a press_val"),
        }
    }

    /// Per-callsite cache slot for one `language#function` key (Part 6,
    /// step 1). Each distinct foreign target gets its own private global so
    /// resolution work happens once per site, not once per call.
    fn foreign_cache_slot(&mut self, key: &str) -> PointerValue<'ctx> {
        if let Some(g) = self.foreign_cache.get(key) {
            return g.as_pointer_value();
        }
        let sanitized: String = key
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect();
        let name = format!("fcache_{}_{}", sanitized, self.foreign_cache.len());
        let g = self.module.add_global(self.i64, None, &name);
        g.set_initializer(&self.i64.const_int(crate::abi::CACHE_EMPTY, false));
        g.set_linkage(inkwell::module::Linkage::Private);
        let ptr = g.as_pointer_value();
        self.foreign_cache.insert(key.to_string(), g);
        ptr
    }

    // ---- Runtime bodies ----------------------------------------------------

    fn build_press_retain_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_retain, "entry");
        self.builder.position_at_end(entry);
        let arg = self.press_retain.get_first_param().unwrap();
        self.builder.build_return(Some(&arg)).unwrap();
    }

    fn build_press_release_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_release, "entry");
        self.builder.position_at_end(entry);
        self.builder.build_return(None).unwrap();
    }

    fn build_press_print_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_print, "entry");
        self.builder.position_at_end(entry);
        let arg = match self.press_print.get_first_param().unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let isnum = self.is_number(arg);
        let num_blk = self.ctx.append_basic_block(self.press_print, "number");
        let tagged_blk = self.ctx.append_basic_block(self.press_print, "tagged");
        let merge = self.ctx.append_basic_block(self.press_print, "after");
        self.builder
            .build_conditional_branch(isnum, num_blk, tagged_blk)
            .unwrap();

        self.builder.position_at_end(num_blk);
        let f = self.val_to_float(arg);
        let fmt = self
            .builder
            .build_global_string_ptr("Number(%.6g)\n", "pfn_fmt")
            .unwrap();
        self.builder
            .build_call(
                self.printf,
                &[fmt.as_pointer_value().into(), f.into()],
                "pfn",
            )
            .unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(tagged_blk);
        let null_blk = self.ctx.append_basic_block(self.press_print, "null");
        let bool_blk = self.ctx.append_basic_block(self.press_print, "bool");
        let str_blk = self.ctx.append_basic_block(self.press_print, "string");
        let opaque_blk = self.ctx.append_basic_block(self.press_print, "opaque");
        let error_blk = self.ctx.append_basic_block(self.press_print, "error");
        let no_msg_blk = self.ctx.append_basic_block(self.press_print, "error_no_msg");
        let msg_blk = self.ctx.append_basic_block(self.press_print, "error_msg");
        let true_blk = self.ctx.append_basic_block(self.press_print, "booltrue");
        let false_blk = self.ctx.append_basic_block(self.press_print, "boolfalse");
        self.builder
            .build_switch(
                self.tag_bits(arg),
                null_blk,
                &[
                    (self.tag_bits_const(value::TAG_NULL), null_blk),
                    (self.tag_bits_const(value::TAG_BOOL_TRUE), bool_blk),
                    (self.tag_bits_const(value::TAG_BOOL_FALSE), bool_blk),
                    (self.tag_bits_const(value::TAG_STR), str_blk),
                    (self.tag_bits_const(value::TAG_ARRAY), opaque_blk),
                    (self.tag_bits_const(value::TAG_FOREIGN), opaque_blk),
                    (self.tag_bits_const(value::TAG_CELL), opaque_blk),
                    (self.tag_bits_const(value::TAG_ERROR), error_blk),
                ],
            )
            .unwrap();

        self.builder.position_at_end(null_blk);
        self.emit_printf("Null\n");
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(bool_blk);
        let is_true = self.is_tag(arg, value::TAG_BOOL_TRUE);
        self.builder
            .build_conditional_branch(is_true, true_blk, false_blk)
            .unwrap();
        self.builder.position_at_end(true_blk);
        self.emit_printf("Boolean(true)\n");
        self.builder.build_unconditional_branch(merge).unwrap();
        self.builder.position_at_end(false_blk);
        self.emit_printf("Boolean(false)\n");
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(str_blk);
        let p = self.payload_ptr(arg);
        let fmt2 = self
            .builder
            .build_global_string_ptr("String(\"%s\")\n", "pfs_fmt")
            .unwrap();
        self.builder
            .build_call(self.printf, &[fmt2.as_pointer_value().into(), p.into()], "pfs")
            .unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(opaque_blk);
        // Arrays print as Array(len N); other opaque handles stay Opaque.
        let arr_blk = self.ctx.append_basic_block(self.press_print, "array");
        let other_blk = self.ctx.append_basic_block(self.press_print, "other");
        let is_arr = self.is_tag(arg, value::TAG_ARRAY);
        self.builder.build_conditional_branch(is_arr, arr_blk, other_blk).unwrap();
        self.builder.position_at_end(arr_blk);
        let arr_raw = self.payload_ptr(arg);
        let arr_len_ptr = self
            .builder
            .build_bit_cast(arr_raw, self.i64.ptr_type(AddressSpace::default()), "parr_len")
            .unwrap();
        let arr_len_ptr = match arr_len_ptr {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let arr_len = match self.builder.build_load(self.i64, arr_len_ptr, "parr_n").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let arr_fmt = self
            .builder
            .build_global_string_ptr("Array(len %ld)\n", "parr_fmt")
            .unwrap();
        self.builder
            .build_call(
                self.printf,
                &[arr_fmt.as_pointer_value().into(), arr_len.into()],
                "parr",
            )
            .unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();
        self.builder.position_at_end(other_blk);
        self.emit_printf("Opaque\n");
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(error_blk);
        let msg_ptr = self.payload_ptr(arg);
        let is_null_msg = self.builder.build_is_null(msg_ptr, "errmsg_null").unwrap();
        self.builder
            .build_conditional_branch(is_null_msg, no_msg_blk, msg_blk)
            .unwrap();
        self.builder.position_at_end(no_msg_blk);
        self.emit_printf("Error\n");
        self.builder.build_unconditional_branch(merge).unwrap();
        self.builder.position_at_end(msg_blk);
        let err_fmt = self
            .builder
            .build_global_string_ptr("Error(\"%s\")\n", "perr_fmt")
            .unwrap();
        self.builder
            .build_call(self.printf, &[err_fmt.as_pointer_value().into(), msg_ptr.into()], "perr")
            .unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        self.builder.build_return(None).unwrap();
    }

    fn build_press_truthy_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_truthy, "entry");
        self.builder.position_at_end(entry);
        let arg = match self.press_truthy.get_first_param().unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let isnum = self.is_number(arg);
        let num_blk = self.ctx.append_basic_block(self.press_truthy, "number");
        let tagged_blk = self.ctx.append_basic_block(self.press_truthy, "tagged");
        let merge = self.ctx.append_basic_block(self.press_truthy, "merge");
        let false_blk = self.ctx.append_basic_block(self.press_truthy, "false");
        self.builder
            .build_conditional_branch(isnum, num_blk, tagged_blk)
            .unwrap();

        self.builder.position_at_end(num_blk);
        let f = self.val_to_float(arg);
        let nonzero = self
            .builder
            .build_float_compare(FloatPredicate::UNE, f, self.f64.const_float(0.0), "nonzero")
            .unwrap();
        self.builder
            .build_conditional_branch(nonzero, merge, false_blk)
            .unwrap();

        self.builder.position_at_end(tagged_blk);
        let null_blk = self.ctx.append_basic_block(self.press_truthy, "null");
        let bool_blk = self.ctx.append_basic_block(self.press_truthy, "bool");
        let str_blk = self.ctx.append_basic_block(self.press_truthy, "string");
        let opaque_blk = self.ctx.append_basic_block(self.press_truthy, "opaque");
        self.builder
            .build_switch(
                self.tag_bits(arg),
                false_blk,
                &[
                    (self.tag_bits_const(value::TAG_NULL), null_blk),
                    (self.tag_bits_const(value::TAG_BOOL_TRUE), bool_blk),
                    (self.tag_bits_const(value::TAG_BOOL_FALSE), bool_blk),
                    (self.tag_bits_const(value::TAG_STR), str_blk),
                    (self.tag_bits_const(value::TAG_ARRAY), opaque_blk),
                    (self.tag_bits_const(value::TAG_FOREIGN), opaque_blk),
                    (self.tag_bits_const(value::TAG_CELL), opaque_blk),
                    (self.tag_bits_const(value::TAG_ERROR), false_blk),
                ],
            )
            .unwrap();

        self.builder.position_at_end(null_blk);
        self.builder.build_unconditional_branch(false_blk).unwrap();

        self.builder.position_at_end(bool_blk);
        let is_true = self.is_tag(arg, value::TAG_BOOL_TRUE);
        self.builder
            .build_conditional_branch(is_true, merge, false_blk)
            .unwrap();

        self.builder.position_at_end(str_blk);
        let p = self.payload_ptr(arg);
        let is_null = self.builder.build_is_null(p, "strnull").unwrap();
        let sload = self.ctx.append_basic_block(self.press_truthy, "sload");
        self.builder
            .build_conditional_branch(is_null, false_blk, sload)
            .unwrap();
        self.builder.position_at_end(sload);
        let first = match self.builder.build_load(self.i8, p, "firstbyte").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let empty = self
            .builder
            .build_int_compare(IntPredicate::EQ, first, self.i8.const_int(0, false), "empty")
            .unwrap();
        self.builder
            .build_conditional_branch(empty, false_blk, merge)
            .unwrap();

        self.builder.position_at_end(opaque_blk);
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(false_blk);
        self.builder
            .build_return(Some(&self.i1.const_int(0, false).as_basic_value_enum()))
            .unwrap();
        self.builder.position_at_end(merge);
        self.builder
            .build_return(Some(&self.i1.const_int(1, false).as_basic_value_enum()))
            .unwrap();
    }

    fn build_press_steal_body(&mut self) {
        let entry = self.ctx.append_basic_block(self.press_steal, "entry");
        self.builder.position_at_end(entry);
        let p = self.string_ptr("steal{} recorded (install-only; no runtime binding)");
        let bits = self.builder.build_ptr_to_int(p, self.i64, "msg_bits").unwrap();
        let result = self.val_tagged(value::TAG_STR, bits);
        self.builder.build_return(Some(&result)).unwrap();
    }

    /// Resolve one `(language, function)` pair through the compile-time shim
    /// table. Getter declarations are extern_weak, so a null getter simply
    /// means "this binary did not link that shim".
    fn build_press_shim_resolve_body(&mut self, nshims: usize) {
        let f = self.shim_resolve;
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let lang = match f.get_nth_param(0).unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let name = match f.get_nth_param(1).unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let zero = self.i64.const_int(0, false);
        let one = self.i64.const_int(1, false);
        let test_blk = self.ctx.append_basic_block(f, "shim_test");
        let miss_blk = self.ctx.append_basic_block(f, "shim_miss");
        self.builder.build_unconditional_branch(test_blk).unwrap();

        self.builder.position_at_end(test_blk);
        let i_phi = self.builder.build_phi(self.i64, "shim_i").unwrap();
        i_phi.add_incoming(&[(&zero, entry)]);
        let more = self
            .builder
            .build_int_compare(
                IntPredicate::ULT,
                i_phi.as_basic_value().into_int_value(),
                self.i64.const_int(nshims as u64, false),
                "shim_more",
            )
            .unwrap();
        let candidate_blk = self.ctx.append_basic_block(f, "shim_candidate");
        let advance_blk = self.ctx.append_basic_block(f, "shim_advance");
        self.builder
            .build_conditional_branch(more, candidate_blk, miss_blk)
            .unwrap();

        let entry_ty = self.ctx.struct_type(&[self.i8_ptr.into(), self.i8_ptr.into()], false);
        let table_ty = entry_ty.array_type(nshims.max(1) as u32);
        self.builder.position_at_end(candidate_blk);
        let slot_ptr = unsafe {
            self.builder
                .build_in_bounds_gep(
                    table_ty,
                    self.shim_table.as_pointer_value(),
                    &[zero, i_phi.as_basic_value().into_int_value()],
                    "shim_entry",
                )
                .unwrap()
        };
        let lang_field = self
            .builder
            .build_struct_gep(entry_ty, slot_ptr, 0, "shim_lang_field")
            .unwrap();
        let candidate_lang = match self.builder.build_load(self.i8_ptr, lang_field, "shim_lang").unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let lang_cmp = self
            .builder
            .build_call(self.strcmp_fn, &[lang.into(), candidate_lang.into()], "shim_strcmp")
            .unwrap()
            .basic()
            .into_int_value();
        let lang_eq = self
            .builder
            .build_int_compare(IntPredicate::EQ, lang_cmp, self.i32.const_int(0, false), "lang_eq")
            .unwrap();
        let getter_blk = self.ctx.append_basic_block(f, "shim_getter");
        self.builder
            .build_conditional_branch(lang_eq, getter_blk, advance_blk)
            .unwrap();

        self.builder.position_at_end(getter_blk);
        let getter_field = self
            .builder
            .build_struct_gep(entry_ty, slot_ptr, 1, "shim_getter_field")
            .unwrap();
        let getter = match self.builder.build_load(self.i8_ptr, getter_field, "getter").unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let getter_null = self.builder.build_is_null(getter, "getter_null").unwrap();
        let descriptor_blk = self.ctx.append_basic_block(f, "shim_descriptor");
        self.builder
            .build_conditional_branch(getter_null, advance_blk, descriptor_blk)
            .unwrap();

        self.builder.position_at_end(descriptor_blk);
        let getter_ty = self.i8_ptr.fn_type(&[], false);
        let shim = self
            .builder
            .build_indirect_call(getter_ty, getter, &[], "shim_desc")
            .unwrap()
            .basic()
            .into_pointer_value();
        let shim_null = self.builder.build_is_null(shim, "shim_null").unwrap();
        let init_blk = self.ctx.append_basic_block(f, "shim_init_check");
        self.builder
            .build_conditional_branch(shim_null, advance_blk, init_blk)
            .unwrap();

        let shim_ty = self.ctx.struct_type(
            &[
                self.i8_ptr.into(),
                self.i32.into(),
                self.i8_ptr.into(),
                self.i8_ptr.into(),
                self.i8_ptr.into(),
            ],
            false,
        );
        self.builder.position_at_end(init_blk);
        let init_field = self
            .builder
            .build_struct_gep(shim_ty, shim, 3, "shim_init_field")
            .unwrap();
        let init_fn = match self.builder.build_load(self.i8_ptr, init_field, "shim_init").unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let init_null = self.builder.build_is_null(init_fn, "init_null").unwrap();
        let after_init_blk = self.ctx.append_basic_block(f, "shim_after_init");
        let call_init_blk = self.ctx.append_basic_block(f, "shim_call_init");
        self.builder
            .build_conditional_branch(init_null, after_init_blk, call_init_blk)
            .unwrap();
        self.builder.position_at_end(call_init_blk);
        self.builder
            .build_indirect_call(self.i32.fn_type(&[], false), init_fn, &[], "shim_init_call")
            .unwrap();
        self.builder.build_unconditional_branch(after_init_blk).unwrap();
        self.builder.position_at_end(after_init_blk);
        let nfns_field = self
            .builder
            .build_struct_gep(shim_ty, shim, 1, "shim_nfns_field")
            .unwrap();
        let nfns = match self.builder.build_load(self.i32, nfns_field, "shim_nfns").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let fn_test_blk = self.ctx.append_basic_block(f, "fn_test");
        self.builder.build_unconditional_branch(fn_test_blk).unwrap();

        self.builder.position_at_end(fn_test_blk);
        let j_phi = self.builder.build_phi(self.i64, "fn_j").unwrap();
        j_phi.add_incoming(&[(&zero, after_init_blk)]);
        let shim_phi = self.builder.build_phi(self.i8_ptr, "fn_shim").unwrap();
        shim_phi.add_incoming(&[(&shim, after_init_blk)]);
        let nfns_phi = self.builder.build_phi(self.i32, "fn_nfns").unwrap();
        nfns_phi.add_incoming(&[(&nfns, after_init_blk)]);
        let nfns64 = self
            .builder
            .build_int_z_extend(
                nfns_phi.as_basic_value().into_int_value(),
                self.i64,
                "fn_nfns64",
            )
            .unwrap();
        let fn_more = self
            .builder
            .build_int_compare(
                IntPredicate::ULT,
                j_phi.as_basic_value().into_int_value(),
                nfns64,
                "fn_more",
            )
            .unwrap();
        let fn_candidate_blk = self.ctx.append_basic_block(f, "fn_candidate");
        self.builder
            .build_conditional_branch(fn_more, fn_candidate_blk, advance_blk)
            .unwrap();

        let fn_entry_ty = self.ctx.struct_type(&[self.i8_ptr.into(), self.i8_ptr.into()], false);
        self.builder.position_at_end(fn_candidate_blk);
        let fns_field = self
            .builder
            .build_struct_gep(shim_ty, shim_phi.as_basic_value().into_pointer_value(), 2, "shim_fns_field")
            .unwrap();
        let fns = match self.builder.build_load(self.i8_ptr, fns_field, "shim_fns").unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let fn_slot = unsafe {
            self.builder
                .build_in_bounds_gep(
                    fn_entry_ty,
                    fns,
                    &[j_phi.as_basic_value().into_int_value()],
                    "fn_entry",
                )
                .unwrap()
        };
        let fname_field = self
            .builder
            .build_struct_gep(fn_entry_ty, fn_slot, 0, "fn_name_field")
            .unwrap();
        let candidate_name = match self.builder.build_load(self.i8_ptr, fname_field, "fn_name").unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let name_cmp = self
            .builder
            .build_call(self.strcmp_fn, &[name.into(), candidate_name.into()], "fn_strcmp")
            .unwrap()
            .basic()
            .into_int_value();
        let name_eq = self
            .builder
            .build_int_compare(IntPredicate::EQ, name_cmp, self.i32.const_int(0, false), "fn_eq")
            .unwrap();
        let found_blk = self.ctx.append_basic_block(f, "fn_found");
        let next_j_blk = self.ctx.append_basic_block(f, "fn_next");
        self.builder
            .build_conditional_branch(name_eq, found_blk, next_j_blk)
            .unwrap();
        self.builder.position_at_end(found_blk);
        let fn_ptr_field = self
            .builder
            .build_struct_gep(fn_entry_ty, fn_slot, 1, "fn_ptr_field")
            .unwrap();
        let fn_ptr = self.builder.build_load(self.i8_ptr, fn_ptr_field, "fn_ptr").unwrap();
        self.builder.build_return(Some(&fn_ptr)).unwrap();

        self.builder.position_at_end(next_j_blk);
        let j1 = self
            .builder
            .build_int_add(j_phi.as_basic_value().into_int_value(), one, "fn_j1")
            .unwrap();
        j_phi.add_incoming(&[(&j1, next_j_blk)]);
        shim_phi.add_incoming(&[(&shim, next_j_blk)]);
        nfns_phi.add_incoming(&[(&nfns, next_j_blk)]);
        self.builder.build_unconditional_branch(fn_test_blk).unwrap();

        self.builder.position_at_end(advance_blk);
        let i1 = self
            .builder
            .build_int_add(i_phi.as_basic_value().into_int_value(), one, "shim_i1")
            .unwrap();
        i_phi.add_incoming(&[(&i1, advance_blk)]);
        self.builder.build_unconditional_branch(test_blk).unwrap();

        self.builder.position_at_end(miss_blk);
        let null = self.i8_ptr.const_null();
        self.builder
            .build_return(Some(&null.as_basic_value_enum()))
            .unwrap();
    }

    fn build_press_foreign_body(&self) {
        // One exported symbol, one per-callsite cache slot. The slot holds
        // either CACHE_EMPTY, CACHE_MISSING, or the resolved shim function
        // pointer, so a 10^6-call loop resolves once per site and then calls
        // directly through that pointer.
        let entry = self.ctx.append_basic_block(self.press_foreign, "entry");
        self.builder.position_at_end(entry);
        let func_ptr = match self.press_foreign.get_nth_param(0).unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let lang_ptr = match self.press_foreign.get_nth_param(1).unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let args_ptr = match self.press_foreign.get_nth_param(2).unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let argc = match self.press_foreign.get_nth_param(3).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let slot_ptr = match self.press_foreign.get_nth_param(4).unwrap() {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let calls_ptr = self.foreign_calls.as_pointer_value();
        let n = match self.builder.build_load(self.i64, calls_ptr, "pf_n").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let n1 = self
            .builder
            .build_int_add(n, self.i64.const_int(1, false), "pf_n1")
            .unwrap();
        self.builder.build_store(calls_ptr, n1).unwrap();

        let empty = self.i64.const_int(crate::abi::CACHE_EMPTY, false);
        let missing = self.i64.const_int(crate::abi::CACHE_MISSING, false);
        let cached = match self.builder.build_load(self.i64, slot_ptr, "pf_cached").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let is_empty = self
            .builder
            .build_int_compare(IntPredicate::EQ, cached, empty, "pf_first")
            .unwrap();
        let resolve_blk = self.ctx.append_basic_block(self.press_foreign, "resolve");
        let check_blk = self.ctx.append_basic_block(self.press_foreign, "check_missing");
        self.builder
            .build_conditional_branch(is_empty, resolve_blk, check_blk)
            .unwrap();

        let invoke_blk = self.ctx.append_basic_block(self.press_foreign, "invoke");
        let miss_blk = self.ctx.append_basic_block(self.press_foreign, "missing");
        self.builder.position_at_end(check_blk);
        let is_missing = self
            .builder
            .build_int_compare(IntPredicate::EQ, cached, missing, "pf_missing")
            .unwrap();
        let cached_fn = self
            .builder
            .build_int_to_ptr(cached, self.i8_ptr, "pf_cached_fn")
            .unwrap();
        self.builder
            .build_conditional_branch(is_missing, miss_blk, invoke_blk)
            .unwrap();

        self.builder.position_at_end(resolve_blk);
        let resolved_fn = self
            .builder
            .build_call(
                self.shim_resolve,
                &[lang_ptr.into(), func_ptr.into()],
                "pf_resolve",
            )
            .unwrap()
            .basic()
            .into_pointer_value();
        let resolved_null = self.builder.build_is_null(resolved_fn, "pf_no_fn").unwrap();
        let resolved_blk = self.ctx.append_basic_block(self.press_foreign, "resolved");
        self.builder
            .build_conditional_branch(resolved_null, miss_blk, resolved_blk)
            .unwrap();
        self.builder.position_at_end(resolved_blk);
        let fn_bits = self
            .builder
            .build_ptr_to_int(resolved_fn, self.i64, "pf_fn_bits")
            .unwrap();
        self.builder.build_store(slot_ptr, fn_bits).unwrap();
        self.builder.build_unconditional_branch(invoke_blk).unwrap();

        self.builder.position_at_end(miss_blk);
        self.builder.build_store(slot_ptr, missing).unwrap();
        let miss_msg = self
            .builder
            .build_global_string_ptr("foreign function not found (no shim linked)\n", "pf_miss_msg")
            .unwrap();
        let miss_bits = self
            .builder
            .build_ptr_to_int(miss_msg.as_pointer_value(), self.i64, "pf_miss_bits")
            .unwrap();
        self.builder
            .build_return(Some(&self.val_tagged(value::TAG_ERROR, miss_bits)))
            .unwrap();

        self.builder.position_at_end(invoke_blk);
        let fn_phi = self.builder.build_phi(self.i8_ptr, "pf_fn").unwrap();
        fn_phi.add_incoming(&[(&cached_fn, check_blk), (&resolved_fn, resolved_blk)]);
        let out = self.builder.build_alloca(self.i64, "pf_out").unwrap();
        self.builder.build_store(out, self.i64.const_int(0, false)).unwrap();
        let argc32 = self
            .builder
            .build_int_truncate(argc, self.i32, "pf_argc32")
            .unwrap();
        let shim_ty = self.i32.fn_type(
            &[self.i8_ptr.into(), self.i32.into(), self.i8_ptr.into()],
            false,
        );
        let status = self
            .builder
            .build_indirect_call(
                shim_ty,
                fn_phi.as_basic_value().into_pointer_value(),
                &[args_ptr.into(), argc32.into(), out.into()],
                "pf_call",
            )
            .unwrap()
            .basic()
            .into_int_value();
        let result = match self.builder.build_load(self.i64, out, "pf_result").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let ok = self
            .builder
            .build_int_compare(IntPredicate::EQ, status, self.i32.const_int(0, false), "pf_ok")
            .unwrap();
        let already_error = self.is_tag(result, value::TAG_ERROR);
        let usable = self
            .builder
            .build_or(ok, already_error, "pf_usable")
            .unwrap();
        let fallback_msg = self
            .builder
            .build_global_string_ptr("foreign call failed\n", "pf_fail_msg")
            .unwrap();
        let fallback_bits = self
            .builder
            .build_ptr_to_int(fallback_msg.as_pointer_value(), self.i64, "pf_fail_bits")
            .unwrap();
        let fallback = self.val_tagged(value::TAG_ERROR, fallback_bits);
        let final_val = self
            .builder
            .build_select(usable, result, fallback, "pf_final")
            .unwrap();
        self.builder.build_return(Some(&final_val)).unwrap();
    }

    fn build_press_foreign_count_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_foreign_count, "entry");
        self.builder.position_at_end(entry);
        let ptr = self.foreign_calls.as_pointer_value();
        let n = self.builder.build_load(self.i64, ptr, "pfc_n").unwrap();
        self.builder.build_return(Some(&n)).unwrap();
    }

    // ---- Native array helpers (Part 4) ------------------------------------
    //
    // Layout: malloc'd block of [len:i64][data: press_val * len]. The press_val
    // holds TAG_ARRAY + low-48-bit pointer. `calloc` zero-inits the payload,
    // and the canonical NaN bit pattern is not a valid number tag, but zeroed
    // memory decodes as +0.0 which is the specified arr() fill value, so no
    // second pass is needed. Out-of-bounds get returns null; set traps via
    // an explicit error message + null return instead of UB.

    fn build_press_arr_alloc_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_arr_alloc, "entry");
        self.builder.position_at_end(entry);
        let n_val = match self.press_arr_alloc.get_first_param().unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        // press_val -> f64 -> i64 element count, clamped at zero.
        let f = self.val_to_float(n_val);
        let ni = self
            .builder
            .build_float_to_signed_int(f, self.i64, "arr_n")
            .unwrap();
        let is_neg = self
            .builder
            .build_int_compare(
                IntPredicate::SLT,
                ni,
                self.i64.const_int(0, false),
                "arr_neg",
            )
            .unwrap();
        let count = self
            .builder
            .build_select(
                is_neg,
                self.i64.const_int(0, false),
                ni,
                "arr_count",
            )
            .unwrap();
        let count = match count {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        // (count + 1) qwords: one header + count payload slots, zeroed.
        let elems = self
            .builder
            .build_int_add(count, self.i64.const_int(1, false), "arr_elems")
            .unwrap();
        let raw = self
            .builder
            .build_call(
                self.calloc_fn,
                &[elems.into(), self.i64.const_int(8, false).into()],
                "arr_mem",
            )
            .unwrap();
        let raw_ptr = match raw.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
            _ => unreachable!("calloc did not return a pointer"),
        };
        // Store length header.
        let len_ptr = self
            .builder
            .build_bit_cast(raw_ptr, self.i64.ptr_type(AddressSpace::default()), "arr_len_ptr")
            .unwrap();
        let len_ptr = match len_ptr {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        self.builder.build_store(len_ptr, count).unwrap();
        let bits = self
            .builder
            .build_ptr_to_int(raw_ptr, self.i64, "arr_bits")
            .unwrap();
        let result = self.val_tagged(value::TAG_ARRAY, bits);
        self.builder.build_return(Some(&result)).unwrap();
    }

    fn build_press_arr_len_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_arr_len, "entry");
        self.builder.position_at_end(entry);
        let a = match self.press_arr_len.get_first_param().unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let ok = self.is_tag(a, value::TAG_ARRAY);
        let good = self.ctx.append_basic_block(self.press_arr_len, "len_good");
        let bad = self.ctx.append_basic_block(self.press_arr_len, "len_bad");
        self.builder.build_conditional_branch(ok, good, bad).unwrap();
        self.builder.position_at_end(bad);
        let zero = self.f64.const_float(0.0);
        let zero_bits = self.num_bits(zero);
        self.builder.build_return(Some(&zero_bits)).unwrap();
        self.builder.position_at_end(good);
        let p = self.payload_ptr(a);
        let len_ptr = self
            .builder
            .build_bit_cast(p, self.i64.ptr_type(AddressSpace::default()), "len_ptr")
            .unwrap();
        let len_ptr = match len_ptr {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let len = match self.builder.build_load(self.i64, len_ptr, "arr_len").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let f = self.builder.build_signed_int_to_float(len, self.f64, "len_f").unwrap();
        let bits = self.num_bits(f);
        self.builder.build_return(Some(&bits)).unwrap();
    }

    fn arr_index_checked(&self, parent: FunctionValue<'ctx>, a: IntValue<'ctx>, idx_val: IntValue<'ctx>, what: &str) -> (PointerValue<'ctx>, BasicBlock<'ctx>) {
        // Returns (element_ptr, oob_block). Caller positions builder in the
        // in-bounds block and loads/stores through element_ptr; the oob block
        // is left for the caller to terminate (null return / error).
        let idx_f = self.val_to_float(idx_val);
        let idx = self
            .builder
            .build_float_to_signed_int(idx_f, self.i64, "idx_i")
            .unwrap();
        let raw = self.payload_ptr(a);
        let len_ptr = match self
            .builder
            .build_bit_cast(raw, self.i64.ptr_type(AddressSpace::default()), "idx_len_ptr")
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let len = match self.builder.build_load(self.i64, len_ptr, "idx_len").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let data_i64_ptr = match self
            .builder
            .build_bit_cast(raw, self.i64.ptr_type(AddressSpace::default()), "data_ptr")
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        // 0 <= idx < len
        let ge0 = self
            .builder
            .build_int_compare(IntPredicate::SGE, idx, self.i64.const_int(0, false), "ge0")
            .unwrap();
        let lt = self
            .builder
            .build_int_compare(IntPredicate::SLT, idx, len, "lt_len")
            .unwrap();
        let in_bounds = self.builder.build_and(ge0, lt, "in_bounds").unwrap();
        let is_arr = self.is_tag(a, value::TAG_ARRAY);
        let ok = self.builder.build_and(is_arr, in_bounds, "idx_ok").unwrap();
        let good = self.ctx.append_basic_block(parent, &format!("{}_good", what));
        let oob = self.ctx.append_basic_block(parent, &format!("{}_oob", what));
        self.builder.build_conditional_branch(ok, good, oob).unwrap();
        self.builder.position_at_end(good);
        // data starts one qword past the header: element = base[1 + idx].
        let one = self.i64.const_int(1, false);
        let slot_idx = self.builder.build_int_add(one, idx, "slot").unwrap();
        let elem_ptr = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, data_i64_ptr, &[slot_idx], "elem")
        }
        .unwrap();
        (elem_ptr, oob)
    }

    fn build_press_arr_get_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_arr_get, "entry");
        self.builder.position_at_end(entry);
        let a = match self.press_arr_get.get_nth_param(0).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let idx_val = match self.press_arr_get.get_nth_param(1).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let parent = self.press_arr_get;
        let (elem_ptr, oob) = self.arr_index_checked(parent, a, idx_val, "get");
        let v = match self.builder.build_load(self.i64, elem_ptr, "got").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        self.builder.build_return(Some(&v)).unwrap();
        self.builder.position_at_end(oob);
        self.builder
            .build_return(Some(&self.tag_const(value::TAG_NULL, 0)))
            .unwrap();
    }

    fn build_press_arr_set_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_arr_set, "entry");
        self.builder.position_at_end(entry);
        let a = match self.press_arr_set.get_nth_param(0).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let idx_val = match self.press_arr_set.get_nth_param(1).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let val = match self.press_arr_set.get_nth_param(2).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let parent = self.press_arr_set;
        let (elem_ptr, oob) = self.arr_index_checked(parent, a, idx_val, "set");
        self.builder.build_store(elem_ptr, val).unwrap();
        self.builder.build_return(Some(&val)).unwrap();
        self.builder.position_at_end(oob);
        // Out-of-bounds set: print a diagnostic and return null instead of UB.
        let msg = self
            .builder
            .build_global_string_ptr("set(): index out of bounds\n", "set_oob_msg")
            .unwrap();
        self.builder
            .build_call(self.printf, &[msg.as_pointer_value().into()], "set_oob")
            .unwrap();
        self.builder
            .build_return(Some(&self.tag_const(value::TAG_NULL, 0)))
            .unwrap();
    }

    /// Release an array's native block. The handle is passed by value, so it
    /// cannot be nulled in the caller; using it after `free` is a use-after-
    /// free, exactly like C. Non-array values are ignored.
    fn build_press_arr_free_body(&self) {
        let f = self.press_arr_free;
        let entry = self.ctx.append_basic_block(f, "arrfree_entry");
        let free_blk = self.ctx.append_basic_block(f, "arrfree_do");
        let do_free = self.ctx.append_basic_block(f, "arrfree_call");
        let done = self.ctx.append_basic_block(f, "arrfree_done");

        self.builder.position_at_end(entry);
        let arg = match f.get_nth_param(0) {
            Some(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_arr_free argument is not i64"),
        };
        let is_arr = self.is_tag(arg, value::TAG_ARRAY);
        self.builder
            .build_conditional_branch(is_arr, free_blk, done)
            .unwrap();

        self.builder.position_at_end(free_blk);
        let p = self.payload_ptr(arg);
        let is_null = self.builder.build_is_null(p, "arrfree_null").unwrap();
        self.builder
            .build_conditional_branch(is_null, done, do_free)
            .unwrap();

        self.builder.position_at_end(do_free);
        self.builder
            .build_call(self.free_fn, &[p.into()], "arrfree")
            .unwrap();
        self.builder.build_unconditional_branch(done).unwrap();

        self.builder.position_at_end(done);
        self.builder
            .build_return(Some(&self.tag_const(value::TAG_NULL, 0)))
            .unwrap();
    }

    /// `press_hash(press_val) -> f64`. Strings hash their bytes (FNV-1a,
    /// stopping at NUL); every other value hashes its 64-bit representation.
    /// The result is masked to 53 bits so it round-trips exactly as a double.
    fn build_press_hash_body(&self) {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01B3;
        const MASK53: u64 = 0x001F_FFFF_FFFF_FFFF;

        let f = self.press_hash;
        let entry = self.ctx.append_basic_block(f, "hash_entry");
        let bits_blk = self.ctx.append_basic_block(f, "hash_bits");
        let str_blk = self.ctx.append_basic_block(f, "hash_str");
        let str_hdr = self.ctx.append_basic_block(f, "hash_str_hdr");
        let str_body = self.ctx.append_basic_block(f, "hash_str_body");
        let str_end = self.ctx.append_basic_block(f, "hash_str_end");
        let merge = self.ctx.append_basic_block(f, "hash_merge");

        self.builder.position_at_end(entry);
        let arg = match f.get_nth_param(0) {
            Some(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_hash argument is not i64"),
        };
        let is_str = self.is_tag(arg, value::TAG_STR);
        self.builder
            .build_conditional_branch(is_str, str_blk, bits_blk)
            .unwrap();

        // Non-string values: FNV-1a over the value's eight bytes.
        self.builder.position_at_end(bits_blk);
        let mut h = self.i64.const_int(OFFSET, false);
        for i in 0..8 {
            let shifted = if i == 0 {
                arg
            } else {
                self.builder
                    .build_right_shift(arg, self.i64.const_int(i * 8, false), false, "hash_sh")
                    .unwrap()
            };
            let byte = self
                .builder
                .build_and(shifted, self.i64.const_int(0xFF, false), "hash_byte")
                .unwrap();
            let x = self.builder.build_xor(h, byte, "hash_x").unwrap();
            h = self
                .builder
                .build_int_mul(x, self.i64.const_int(PRIME, false), "hash_mul")
                .unwrap();
        }
        self.builder.build_unconditional_branch(merge).unwrap();
        let bits_end = self.builder.get_insert_block().unwrap();

        // Strings: walk the NUL-terminated bytes.
        self.builder.position_at_end(str_blk);
        let h_slot = self.builder.build_alloca(self.i64, "hash_h").unwrap();
        let p_slot = self.builder.build_alloca(self.i8_ptr, "hash_p").unwrap();
        self.builder
            .build_store(h_slot, self.i64.const_int(OFFSET, false))
            .unwrap();
        self.builder.build_store(p_slot, self.payload_ptr(arg)).unwrap();
        self.builder.build_unconditional_branch(str_hdr).unwrap();

        self.builder.position_at_end(str_hdr);
        let hv = self
            .builder
            .build_load(self.i64, h_slot, "hash_hv")
            .unwrap()
            .into_int_value();
        let pv = self
            .builder
            .build_load(self.i8_ptr, p_slot, "hash_pv")
            .unwrap()
            .into_pointer_value();
        let byte = self
            .builder
            .build_load(self.i8, pv, "hash_c")
            .unwrap()
            .into_int_value();
        let done = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                byte,
                self.i8.const_int(0, false),
                "hash_done",
            )
            .unwrap();
        self.builder
            .build_conditional_branch(done, str_end, str_body)
            .unwrap();

        self.builder.position_at_end(str_body);
        let byte64 = self.builder.build_int_z_extend(byte, self.i64, "hash_c64").unwrap();
        let x = self.builder.build_xor(hv, byte64, "hash_sx").unwrap();
        let h2 = self
            .builder
            .build_int_mul(x, self.i64.const_int(PRIME, false), "hash_smul")
            .unwrap();
        let pbits = self
            .builder
            .build_ptr_to_int(pv, self.i64, "hash_pint")
            .unwrap();
        let pbits = self
            .builder
            .build_int_add(pbits, self.i64.const_int(1, false), "hash_pnext")
            .unwrap();
        let next = self.builder.build_int_to_ptr(pbits, self.i8_ptr, "hash_pn").unwrap();
        self.builder.build_store(h_slot, h2).unwrap();
        self.builder.build_store(p_slot, next).unwrap();
        self.builder.build_unconditional_branch(str_hdr).unwrap();

        self.builder.position_at_end(str_end);
        let hs = self
            .builder
            .build_load(self.i64, h_slot, "hash_hs")
            .unwrap()
            .into_int_value();
        self.builder.build_unconditional_branch(merge).unwrap();
        let str_end_blk = self.builder.get_insert_block().unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i64, "hash_phi").unwrap();
        phi.add_incoming(&[(&h, bits_end), (&hs, str_end_blk)]);
        let hash = phi.as_basic_value().into_int_value();
        let masked = self
            .builder
            .build_and(hash, self.i64.const_int(MASK53, false), "hash_mask")
            .unwrap();
        let out = self
            .builder
            .build_unsigned_int_to_float(masked, self.f64, "hash_f")
            .unwrap();
        self.builder.build_return(Some(&out)).unwrap();
    }

    fn emit_printf(&self, fmt: &str) {
        let s = self
            .builder
            .build_global_string_ptr(fmt, "pf")
            .expect("printf format");
        self.builder
            .build_call(self.printf, &[s.as_pointer_value().into()], "pf")
            .unwrap();
    }
}

/// Check literal `run("view")@pressUI` callbacks while their definitions and
/// return representations are known. Dynamic names remain a runtime lookup.
fn validate_press_ui_runs(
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
                let Some((_, params, _)) = definitions.iter().find(|(name, _, _)| name == view) else {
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
        Expr::FunctionDef(_, _, body) | Expr::Return(body) | Expr::Neg(body) => {
            validate_press_ui_runs(body, definitions, returns)
        }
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
        Expr::Import { functions, .. } => {
            for function in functions.values() {
                validate_press_ui_runs(&function.body, definitions, returns)?;
            }
            Ok(())
        }
        Expr::Steal { .. }
        | Expr::Use { .. }
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_) => Ok(()),
    }
}

/// True when `expr` reaches a foreign call, directly or through a press
/// function. Thread targets use this because shims keep process-global state.
fn expr_has_foreign(
    expr: &Expr,
    bodies: &HashMap<String, Expr>,
    seen: &mut BTreeSet<String>,
) -> bool {
    match expr {
        Expr::ForeignCall { .. } => true,
        Expr::FunctionCall(name, args) => {
            if let Some(body) = bodies.get(name) {
                if seen.insert(name.clone()) && expr_has_foreign(body, bodies, seen) {
                    return true;
                }
            }
            args.iter().any(|a| expr_has_foreign(a, bodies, seen))
        }
        Expr::Update { value, .. }
        | Expr::Neg(value)
        | Expr::Return(value) => expr_has_foreign(value, bodies, seen),
        Expr::Let { bindings, body } => {
            bindings
                .iter()
                .filter_map(|b| b.default.as_ref())
                .any(|d| expr_has_foreign(d, bodies, seen))
                || expr_has_foreign(body, bodies, seen)
        }
        Expr::IfCond(c, t, e) => {
            expr_has_foreign(c, bodies, seen)
                || expr_has_foreign(t, bodies, seen)
                || e.as_ref()
                    .is_some_and(|e| expr_has_foreign(e, bodies, seen))
        }
        Expr::Loop { condition, body } => {
            expr_has_foreign(condition, bodies, seen)
                || expr_has_foreign(body, bodies, seen)
        }
        Expr::Try { body, handler } => {
            expr_has_foreign(body, bodies, seen) || expr_has_foreign(handler, bodies, seen)
        }
        Expr::Block(exprs) => exprs.iter().any(|e| expr_has_foreign(e, bodies, seen)),
        Expr::BinaryOp { left, right, .. } => {
            expr_has_foreign(left, bodies, seen) || expr_has_foreign(right, bodies, seen)
        }
        Expr::FunctionDef(_, _, body) => expr_has_foreign(body, bodies, seen),
        Expr::Import { functions, .. } => functions
            .values()
            .any(|f| expr_has_foreign(&f.body, bodies, seen)),
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Boolean(_)
        | Expr::Null
        | Expr::Variable(_)
        | Expr::Steal { .. }
        | Expr::Use { .. } => false,
    }
}

/// Collect every name assigned by `update` in an expression tree. A loop
/// needs this before compiling its condition: each name gets one slot that
/// the condition and body both read and write.
fn collect_updates(expr: &Expr, out: &mut BTreeSet<String>) {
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
        Expr::FunctionDef(_, _, body) => collect_updates(body, out),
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
        | Expr::Use { .. } => {}
    }
}
