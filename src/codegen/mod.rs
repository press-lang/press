use crate::expr::{BinOp, Expr};
use crate::value;
use inkwell::basic_block::BasicBlock;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::{Linkage, Module};
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum, FloatType, IntType, PointerType};
use inkwell::values::{
    BasicValue, BasicValueEnum, CallSiteValue, FloatValue, FunctionValue, GlobalValue, IntValue,
    PointerValue, StructValue, ValueKind,
};
use inkwell::AddressSpace;
use inkwell::FloatPredicate;
use inkwell::GlobalVisibility;
use inkwell::IntPredicate;
use std::collections::{BTreeSet, HashMap};

/// A press value is one `i64`: an inline f64 when the quiet-NaN bits are clear,
/// otherwise a tag in bits 48..51 plus a 48-bit payload. See `src/value.rs`.
/// No heap object is allocated for numbers, booleans or null.

pub use analysis::{Analysis, PluginTarget};
pub(crate) use analysis::infer_kind;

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
    strlen_fn: FunctionValue<'ctx>,
    press_retain: FunctionValue<'ctx>,
    press_release: FunctionValue<'ctx>,
    /// press_rt ARC entry points (§20.2), declared always, defined by
    /// press_rt and linked unconditionally (ARC is forced).
    press_arc_alloc: FunctionValue<'ctx>,
    press_retain_local: FunctionValue<'ctx>,
    press_retain_atomic: FunctionValue<'ctx>,
    press_release_local: FunctionValue<'ctx>,
    press_release_atomic: FunctionValue<'ctx>,
    press_arc_copy_cstr: FunctionValue<'ctx>,
    /// Deep copy helper (`press_value_copy(press_val) -> press_val`).
    press_value_copy: FunctionValue<'ctx>,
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
    /// Set when this program is built as a plugin binary (`rho.list`
    /// `plugins: true`). `main` serves protocol v1 instead of just returning.
    plugin_server: Option<PluginServer>,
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
    realloc_fn: FunctionValue<'ctx>,
    press_arr_free: FunctionValue<'ctx>,
    press_arr_alloc: FunctionValue<'ctx>,
    press_arr_len: FunctionValue<'ctx>,
    press_arr_get: FunctionValue<'ctx>,
    press_arr_set: FunctionValue<'ctx>,
    /// `hash(value) -> number`: FNV-1a over string bytes or the value's bits.
    press_hash: FunctionValue<'ctx>,
    press_gc_tidy: FunctionValue<'ctx>,
    pthread_create: FunctionValue<'ctx>,
    pthread_join: FunctionValue<'ctx>,
    /// Windows thread entry points, used when the compiler target is Windows.
    create_thread: FunctionValue<'ctx>,
    wait_object: FunctionValue<'ctx>,
    close_handle: FunctionValue<'ctx>,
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
    /// Canonical language keys declared by `steal()`/`use()` in this module.
    stolen_languages: BTreeSet<String>,
    /// Press functions defined under a tag: `(tag, function name)`.
    tagged_functions: BTreeSet<(String, String)>,
    /// Untagged Press function names.
    untagged_functions: BTreeSet<String>,
    /// Function currently being compiled, for `return` lowering.
    current_fn: Option<String>,
    /// Stack of module paths currently being imported, for cycle detection.
    import_stack: Vec<String>,
    /// Whole-program analysis this unit lowers against (plan §19.3).
    /// `None` until `apply_analysis`; the serial `compile_entry` path sets it.
    analysis: Option<Analysis>,
    /// True only for the unit that defines the runtime surface (shim table,
    /// resolver, foreign dispatcher, array helpers). Other units declare
    /// those symbols and reference the definitions across objects.
    owns_runtime: bool,
    /// ARC is forced (plan §20): press-allocated blocks carry 16-byte
    /// headers and lowering emits retain/release per the ownership rules.
    /// When false, codegen is byte-identical to the pre-ARC compiler.
    arc_enabled: bool,
    /// Counting mode (§20.2): ATOMIC when `spawn` is reachable, else LOCAL.
    arc_atomic: bool,
    /// Tail-position context for ARC release deferral (§20.3/TCO): along the
    /// tail spine of the current function (if arms / let bodies / blocks),
    /// releases are queued here and flushed immediately before the tail
    /// self-call, so the call stays a tail call. Scopes that exit the spine
    /// (block non-final items, loop bodies, discarded expressions) flush at
    /// their own exit. Queue holds boxed values (SSA) whose releases must
    /// dominate the call.
    defer_releases: Vec<IntValue<'ctx>>,
    /// True while compiling an expression on the current function's tail
    /// spine. Set at function entry when the body contains a self-call in
    /// tail position; cleared inside call arguments, conditions, loop
    /// bodies, and any other non-tail subexpression.
    in_tail_self_call: bool,
    /// The exact tail self-call instruction most recently emitted on the
    /// spine, if any. Releases queued after it (let-scope exits compiled
    /// after the call) are inserted immediately before this instruction —
    /// matched by identity, not by scanning block instruction names, which
    /// LLVM renames (`call_spin`, `call_spin1`, ...) when a name repeats.
    last_tail_self_call: Option<inkwell::values::InstructionValue<'ctx>>,
}

/// Identity and exports a plugin-mode build bakes into its `main`.
#[derive(Debug, Clone)]
pub struct PluginServer {
    pub tag: String,
    pub version: String,
    pub functions: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReprKind {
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


mod analysis;
mod arc;
mod arr;
mod calls;
mod core;
mod expr_control;
mod expr_calls;
mod exprs;
mod plugin_server;
mod program;
mod runtime;
mod shim_runtime;
mod util;
use util::*;
