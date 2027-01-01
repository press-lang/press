//! Production WASM -> LLVM lowering (plan §4 production lane, §18.2 stages
//! 2-3, §18.3 tier A).
//!
//! Spike reports (`docs/wasm-llvm-spike.md`, `docs/wasm-llvm-spike-2.md`)
//! proved the two hard questions - structured control flow and the memory
//! model - under inkwell 0.11 / LLVM 21. This module is the production
//! lowerer those spikes approved. It consumes a validated `.wasm` module
//! (`wasmparser`, stage 2 of §18.2) and emits an inkwell `Module` (stage 3)
//! that speaks the frozen shim ABI (mirrored by `src/abi.rs`)
//! through one exported getter, exactly like every Rust shim crate:
//! everything except the getter is `hidden`, trap conditions become
//! `TAG_ERROR` values, and the wasmtime shim stays the default `wasm`
//! backend and correctness oracle (§4 acceptance: adopt `wasm-aot` only
//! where the differential tests and the crossing row agree).
//!
//! Lane scope (v1, named errors - never silent miscompilation):
//! - types i32/i64/f32/f64/v128 (+ funcref tables), i32/i64 index memories
//!   including multi-memory and memory64, multi-value, sign-extension,
//!   saturating truncation, bulk memory, reference-types funcref tables,
//!   extended const, full SIMD (standard and relaxed), wide arithmetic, tail
//!   calls;
//! - shared memories, threads/atomic operators and atomic wait/notify lower
//!   in-module (atomics use deterministic sequential single-thread
//!   semantics; guest state remains one instance per host thread);
//! - exception handling lowers with user-space unwinding through a
//!   module-level exception tag and payload slots: legacy `try`/`catch`/
//!   `catch_all`/`throw`/`delegate`/`rethrow`, and the new `try_table`
//!   (`catch`/`catch_ref`/`catch_all`/`catch_all_ref`) with `throw_ref` and
//!   `exnref` values (records allocated on the host heap);
//! - function references (`ref.func`/`ref.null`, `call_ref`,
//!   `return_call_ref`, `ref.as_non_null`, `br_on_null`, `br_on_non_null`)
//!   and GC (recursive/sub types, structs, packed fields, arrays, `i31`,
//!   `ref.eq`, `ref.test`/`ref.cast`, `br_on_cast`/`br_on_cast_fail`,
//!   `any.convert_extern`/`extern.convert_any`, array data/elem initialisers)
//!   lower; GC objects are `malloc`-allocated with a nominal type-id header
//!   and are not reclaimed;
//! - rejected at validate time (`stage: "validate"`): continuation types and
//!   the component model;
//! - imports: the WASI p1 surface (`WASI_SUBSET`) implemented in-module
//!   (`fd_*`, `path_*`, `sock_accept/recv/send/shutdown`, `poll_oneoff`,
//!   stdio, clock/random, args/environ) with full host access (the old
//!   capability gate is gone); any other function import must be bound to a
//!   static runtime symbol or lowering fails with a named missing-import
//!   error;
//! - memory backing is an `mmap(PROT_NONE)` reservation of the declared
//!   maximum (or the full 4 GiB space for unbounded memories) with
//!   `mprotect` commits on instantiation/grow (spike 2 correction), plus
//!   explicit bounds checks unless `--bounds-check` is opted out;
//! - guest traps (OOB access, div-by-zero, bad float truncation,
//!   `unreachable`, bad `call_indirect`) store a trap code through a
//!   hidden out-parameter and surface as `TAG_ERROR` + `PRESS_STATUS_THROW`
//!   at the shim boundary, never as a host crash.

use inkwell::basic_block::BasicBlock;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::Module;
use inkwell::types::{BasicType, BasicTypeEnum, VectorType};
use inkwell::values::{
    BasicValue, BasicValueEnum, FunctionValue, GlobalValue, IntValue, PhiValue, PointerValue,
    VectorValue,
};
use inkwell::{AtomicOrdering, AtomicRMWBinOp, FloatPredicate, IntPredicate, OptimizationLevel};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

pub const LOWERING_VERSION: &str = "3";

const PAGE: u64 = 65536;

#[derive(Debug, Clone)]
pub struct LowerError {
    /// `validate` | `lower` (plan §18.2).
    pub stage: &'static str,
    pub message: String,
}

impl LowerError {
    fn validate(message: impl Into<String>) -> Self {
        Self {
            stage: "validate",
            message: message.into(),
        }
    }
    fn lower(message: impl Into<String>) -> Self {
        Self {
            stage: "lower",
            message: message.into(),
        }
    }
}

impl fmt::Display for LowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.stage, self.message)
    }
}
impl std::error::Error for LowerError {}

impl From<inkwell::builder::BuilderError> for LowerError {
    fn from(e: inkwell::builder::BuilderError) -> Self {
        LowerError::lower(format!("inkwell builder: {e}"))
    }
}

type LResult<T> = Result<T, LowerError>;

#[derive(Debug, Clone)]
pub struct LowerOptions {
    /// Explicit per-access bounds checks (plan §4.2: default on).
    pub bounds_check: bool,
    /// Retained for source compatibility. Ignored: guest modules get full
    /// host access and the WASI capability gate has been removed.
    pub capabilities: Vec<String>,
    /// Descriptor `language` string for the press_shim table.
    pub language: String,
    pub module_name: String,
    /// Symbol namespace for every lowered symbol except the getter.
    pub symbol_prefix: String,
    /// The one exported getter symbol.
    pub getter: String,
    /// Directory exposed as the WASI preopened fd 3 (`path_open`,
    /// `fd_prestat_*`). `rho build` bakes the language sandbox here as the
    /// fallback so a binary finds installed data without environment
    /// variables. At run time `PRESS_RHO_HOME` overrides it with
    /// `<PRESS_RHO_HOME>/<language>`, so the lowered object is independent of
    /// the store path it was built with. When `None` the guest gets the
    /// current directory as its preopen.
    pub preopen_dir: Option<String>,
    /// Static host-import bindings: `(module, name) -> runtime symbol`.
    /// A non-WASI function import must match one of these or lowering fails
    /// with a named missing-import error (plan stage 3.3).
    pub host_imports: BTreeMap<(String, String), String>,
    /// Write the lowered LLVM IR next to the output object (`.ll`) for
    /// inspection (plan stage 3.8). `PRESS_WASM_DUMP_IR=1` also enables it.
    pub dump_ir: bool,
    /// Thread-safe guest lane (plan decision 7): guest memory, globals,
    /// tables and init state live in thread-local storage so `spawn()` threads
    /// each get a fresh guest instance with its own state.
    pub per_thread: bool,
}

impl Default for LowerOptions {
    fn default() -> Self {
        Self {
            bounds_check: true,
            capabilities: Vec::new(),
            language: "wasm-aot".to_string(),
            module_name: "press-wasm-aot".to_string(),
            symbol_prefix: "press_wasm_aot".to_string(),
            getter: "press_shim_wasm_aot".to_string(),
            preopen_dir: None,
            host_imports: BTreeMap::new(),
            dump_ir: false,
            per_thread: false,
        }
    }
}

impl LowerOptions {
    /// Bind one host import (`module.name`) to a static runtime symbol.
    pub fn bind_host_import(&mut self, module: &str, name: &str, symbol: &str) {
        self.host_imports
            .insert((module.to_string(), name.to_string()), symbol.to_string());
    }
}

/// Feature set the lane validates against (§18.2 stage 2): the proposal
/// list above, everything else off with a named validate error.
fn lane_features() -> wasmparser::WasmFeatures {
    use wasmparser::WasmFeatures as F;
    let mut f = F::default();
    // GC_TYPES stays enabled: rec-group encodings of plain function
    // types are emitted by modern toolchains. GC *operations* (the GC
    // bit) and struct/array types are still rejected (lower stage).
    f.insert(F::EXCEPTIONS | F::LEGACY_EXCEPTIONS | F::FUNCTION_REFERENCES | F::GC);
    f.remove(
        F::COMPONENT_MODEL
            | F::MEMORY_CONTROL
            | F::CUSTOM_PAGE_SIZES
            | F::STACK_SWITCHING
            | F::CUSTOM_DESCRIPTORS,
    );
    f
}

fn dbg_stage(msg: &str) {
    if std::env::var_os("PRESS_WASM_LOWER_DEBUG").is_some() {
        eprintln!("[wasm_lower] {msg}");
    }
}

/// Linux futex syscall number for the current press target, when known.
/// Only 64-bit Linux layouts are listed because the wait helper builds a
/// native `struct timespec` with two 64-bit fields.
fn linux_futex_syscall() -> Option<u64> {
    let triple = crate::emit::target_triple();
    if crate::emit::triple_os(&triple) != "linux" {
        return None;
    }
    match crate::emit::triple_arch(&triple) {
        "x86_64" => Some(202),
        "aarch64" | "riscv64" => Some(98),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Owned module picture (parse phase)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum WTy {
    I32,
    I64,
    F32,
    F64,
    V128,
    FuncRef,
    /// Exception reference (`exnref`): carried as an i8* to an exception
    /// record { tag, payload } allocated by the try_table handler.
    ExnRef,
    /// GC reference (any/eq/i31/struct/array/extern/concrete struct/array):
    /// i8* to a heap object, a tagged i31 value, or null.
    GcRef,
    /// Unsupported reference kinds (contref and similar).
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeTag {
    Func,
    Struct,
    Array,
}

fn heap_index(idx: wasmparser::UnpackedIndex, base: u32) -> Option<u32> {
    match idx {
        wasmparser::UnpackedIndex::Module(i) => Some(i),
        wasmparser::UnpackedIndex::RecGroup(r) => Some(base + r),
        _ => None,
    }
}

fn heap_wty_from_tags(
    hty: wasmparser::HeapType,
    base: u32,
    tags: &[TypeTag],
) -> LResult<WTy> {
    use wasmparser::{AbstractHeapType, HeapType};
    Ok(match hty {
        HeapType::Abstract { ty, .. } => match ty {
            AbstractHeapType::Func | AbstractHeapType::NoFunc => WTy::FuncRef,
            AbstractHeapType::Exn | AbstractHeapType::NoExn => WTy::ExnRef,
            AbstractHeapType::Any
            | AbstractHeapType::Eq
            | AbstractHeapType::I31
            | AbstractHeapType::Struct
            | AbstractHeapType::Array
            | AbstractHeapType::None
            | AbstractHeapType::Extern
            | AbstractHeapType::NoExtern => WTy::GcRef,
            _ => WTy::Unsupported,
        },
        HeapType::Concrete(i) | HeapType::Exact(i) => match heap_index(i, base) {
            Some(idx) => match tags.get(idx as usize) {
                Some(TypeTag::Func) => WTy::FuncRef,
                Some(TypeTag::Struct) | Some(TypeTag::Array) => WTy::GcRef,
                None => WTy::Unsupported,
            },
            None => WTy::Unsupported,
        },
    })
}

fn val_ty_from_tags(t: wasmparser::ValType, base: u32, tags: &[TypeTag]) -> LResult<WTy> {
    use wasmparser::ValType;
    Ok(match t {
        ValType::I32 => WTy::I32,
        ValType::I64 => WTy::I64,
        ValType::F32 => WTy::F32,
        ValType::F64 => WTy::F64,
        ValType::V128 => WTy::V128,
        ValType::Ref(rt) => heap_wty_from_tags(rt.heap_type(), base, tags)?,
    })
}

fn tags_of(types: &[TypeDef]) -> Vec<TypeTag> {
    types
        .iter()
        .map(|t| match t.kind {
            TypeKind::Func(_) => TypeTag::Func,
            TypeKind::Struct(_) => TypeTag::Struct,
            TypeKind::Array(_) => TypeTag::Array,
        })
        .collect()
}

fn val_ty_with(t: wasmparser::ValType, types: &[TypeDef]) -> WTy {
    let tags = tags_of(types);
    val_ty_from_tags(t, 0, &tags).unwrap_or(WTy::Unsupported)
}

#[derive(Debug, Clone)]
struct FieldDef {
    ty: WTy,
    /// 0 = unpacked, 8 = i8, 16 = i16.
    packed: u8,
    offset: u32,
    size: u32,
    align: u32,
}

#[derive(Debug, Clone)]
struct StructDef {
    fields: Vec<FieldDef>,
    size: u32,
}

#[derive(Debug, Clone)]
struct ArrayDef {
    elem: FieldDef,
    data_off: u32,
}

#[derive(Debug, Clone)]
enum TypeKind {
    Func(FuncSig),
    Struct(StructDef),
    Array(ArrayDef),
}

#[derive(Debug, Clone)]
struct TypeDef {
    kind: TypeKind,
    supertype: Option<u32>,
}

fn align_up(v: u32, a: u32) -> u32 {
    if a <= 1 {
        v
    } else {
        (v + a - 1) / a * a
    }
}

fn make_field(element_type: wasmparser::StorageType, base: u32, tags: &[TypeTag]) -> LResult<FieldDef> {
    use wasmparser::StorageType;
    let (ty, packed, size, align) = match element_type {
        StorageType::I8 => (WTy::I32, 8u8, 1u32, 1u32),
        StorageType::I16 => (WTy::I32, 16u8, 2u32, 2u32),
        StorageType::Val(v) => {
            let ty = val_ty_from_tags(v, base, tags)?;
            let (size, align) = match ty {
                WTy::I32 | WTy::F32 | WTy::FuncRef => (4, 4),
                WTy::I64 | WTy::F64 | WTy::ExnRef | WTy::GcRef => (8, 8),
                WTy::V128 => (16, 16),
                WTy::Unsupported => {
                    return type_err("validate", "unsupported field storage type")
                }
            };
            (ty, 0u8, size, align)
        }
    };
    Ok(FieldDef {
        ty,
        packed,
        offset: 0,
        size,
        align,
    })
}

fn layout_struct(fields: Vec<FieldDef>) -> LResult<StructDef> {
    let mut off: u32 = 8;
    let mut max_align: u32 = 8;
    let mut out = Vec::with_capacity(fields.len());
    for mut f in fields {
        if f.align == 0 || f.align > 16 {
            return type_err("validate", "invalid field alignment");
        }
        off = align_up(off, f.align);
        f.offset = off;
        off = off
            .checked_add(f.size)
            .ok_or_else(|| LowerError::validate("struct layout overflow"))?;
        max_align = max_align.max(f.align);
        out.push(f);
    }
    let size = align_up(off, max_align);
    Ok(StructDef {
        fields: out,
        size,
    })
}

#[derive(Debug, Clone)]
struct FuncSig {
    params: Vec<WTy>,
    results: Vec<WTy>,
}

#[derive(Debug, Clone)]
enum ConstVal {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
    V128([u8; 16]),
    FuncRef(Option<u32>),
    ExnRefNull,
}

#[derive(Debug, Clone)]
struct ImportInfo {
    module: String,
    name: String,
    type_idx: u32,
}

#[derive(Debug, Clone)]
struct GlobalInfo {
    ty: WTy,
    mutable: bool,
    init: GlobalInit,
}

/// A global initializer: either a value known at parse time, or a GC constant
/// expression evaluated at run time during guest initialization.
#[derive(Debug, Clone)]
enum GlobalInit {
    Const(ConstVal),
    Deferred(Vec<wasmparser::Operator<'static>>),
}

#[derive(Debug, Clone)]
struct TableInfo {
    initial: u64,
    maximum: Option<u64>,
    init_val: ConstVal,
}

#[derive(Debug, Clone, PartialEq)]
enum ElemKind {
    Passive,
    Declared,
    Active { table: u32, offset: i32 },
}

#[derive(Debug, Clone)]
struct ElemSeg {
    kind: ElemKind,
    /// Funcref items: func index, or None for null.
    items: Vec<Option<u32>>,
    elem_ty: WTy,
}

#[derive(Debug, Clone)]
struct DataSeg<'a> {
    active_offset: Option<i64>,
    active_memory: u32,
    data: &'a [u8],
}

struct ModuleInfo<'a> {
    types: Vec<TypeDef>,
    imports: Vec<ImportInfo>,
    func_type_idxs: Vec<u32>,
    tables: Vec<TableInfo>,
    memories: Vec<wasmparser::MemoryType>,
    globals: Vec<GlobalInfo>,
    exports: Vec<(String, wasmparser::ExternalKind, u32)>,
    start: Option<u32>,
    elems: Vec<ElemSeg>,
    datas: Vec<DataSeg<'a>>,
    bodies: Vec<wasmparser::FunctionBody<'a>>,
    /// Exception tag func type indices, in tag-index order.
    tags: Vec<u32>,
}

fn type_err<T>(stage: &'static str, msg: impl Into<String>) -> LResult<T> {
    Err(LowerError {
        stage,
        message: msg.into(),
    })
}

/// Evaluate a constant expression (global inits, segment offsets, table
/// init values) to a Rust-side constant. Supports the const op set:
/// numeric consts, `ref.func` / `ref.null func`, and extended-const
/// i32/i64 add/sub/mul. `global.get` is rejected: our lane has no imported
/// globals, so any reference is a lower-stage feature error.
fn eval_const(expr: &wasmparser::ConstExpr<'_>) -> LResult<ConstVal> {
    use wasmparser::{HeapType, Operator};
    let mut reader = expr.get_operators_reader();
    let mut stack: Vec<ConstVal> = Vec::new();
    loop {
        let op = reader
            .read()
            .map_err(|e| LowerError::validate(format!("const expr: {e}")))?;
        match op {
            Operator::End => break,
            Operator::I32Const { value } => stack.push(ConstVal::I32(value)),
            Operator::I64Const { value } => stack.push(ConstVal::I64(value)),
            Operator::F32Const { value } => stack.push(ConstVal::F32(value.bits())),
            Operator::F64Const { value } => stack.push(ConstVal::F64(value.bits())),
            Operator::V128Const { value } => stack.push(ConstVal::V128(*value.bytes())),
            Operator::RefFunc { function_index } => {
                stack.push(ConstVal::FuncRef(Some(function_index)))
            }
            Operator::RefNull { hty } => match hty {
                HeapType::FUNC | HeapType::Concrete(_) => stack.push(ConstVal::FuncRef(None)),
                HeapType::Abstract {
                    ty: wasmparser::AbstractHeapType::Exn
                    | wasmparser::AbstractHeapType::NoExn
                    | wasmparser::AbstractHeapType::None
                    | wasmparser::AbstractHeapType::NoExtern,
                    ..
                } => stack.push(ConstVal::ExnRefNull),
                HeapType::Abstract {
                    ty: wasmparser::AbstractHeapType::NoFunc,
                    ..
                } => stack.push(ConstVal::FuncRef(None)),
                _ => return type_err("lower", "const ref.null of an unsupported heap type"),
            },
            Operator::GlobalGet { .. } => {
                return type_err("lower", "global.get in a constant expression (imported globals are unsupported in the wasm-aot lane)")
            }
            Operator::I32Add | Operator::I32Sub | Operator::I32Mul => {
                let b = stack.pop();
                let a = stack.pop();
                match (a, b) {
                    (Some(ConstVal::I32(x)), Some(ConstVal::I32(y))) => stack.push(ConstVal::I32(match op {
                        Operator::I32Add => x.wrapping_add(y),
                        Operator::I32Sub => x.wrapping_sub(y),
                        _ => x.wrapping_mul(y),
                    })),
                    _ => return type_err("lower", "extended-const i32 arithmetic on non-i32 constants"),
                }
            }
            Operator::I64Add | Operator::I64Sub | Operator::I64Mul => {
                let b = stack.pop();
                let a = stack.pop();
                match (a, b) {
                    (Some(ConstVal::I64(x)), Some(ConstVal::I64(y))) => stack.push(ConstVal::I64(match op {
                        Operator::I64Add => x.wrapping_add(y),
                        Operator::I64Sub => x.wrapping_sub(y),
                        _ => x.wrapping_mul(y),
                    })),
                    _ => return type_err("lower", "extended-const i64 arithmetic on non-i64 constants"),
                }
            }
            other => {
                return type_err("lower", format!("unsupported operator in constant expression: {other:?}"))
            }
        }
    }
    if stack.len() != 1 {
        return type_err(
            "validate",
            format!("constant expression produced {} values", stack.len()),
        );
    }
    Ok(stack.pop().unwrap())
}

/// Parse a constant expression whose operators need runtime GC allocation
/// (`global.get`, `struct.new`, array constructors, `ref.i31`, ...). Each
/// operator is copied into an owned form so it can run during `$init`.
fn parse_deferred_const(expr: &wasmparser::ConstExpr<'_>) -> LResult<Vec<wasmparser::Operator<'static>>> {
    use wasmparser::Operator;
    let mut reader = expr.get_operators_reader();
    let mut ops = Vec::new();
    loop {
        let op = reader
            .read()
            .map_err(|e| LowerError::validate(format!("const expr: {e}")))?;
        match &op {
            Operator::End => break,
            Operator::I32Const { value } => ops.push(Operator::I32Const { value: *value }),
            Operator::I64Const { value } => ops.push(Operator::I64Const { value: *value }),
            Operator::F32Const { value } => ops.push(Operator::F32Const { value: *value }),
            Operator::F64Const { value } => ops.push(Operator::F64Const { value: *value }),
            Operator::V128Const { value } => ops.push(Operator::V128Const { value: *value }),
            Operator::RefFunc { function_index } => {
                ops.push(Operator::RefFunc { function_index: *function_index })
            }
            Operator::RefNull { hty } => ops.push(Operator::RefNull { hty: hty.clone() }),
            Operator::GlobalGet { global_index } => {
                ops.push(Operator::GlobalGet { global_index: *global_index })
            }
            Operator::I32Add => ops.push(Operator::I32Add),
            Operator::I32Sub => ops.push(Operator::I32Sub),
            Operator::I32Mul => ops.push(Operator::I32Mul),
            Operator::I64Add => ops.push(Operator::I64Add),
            Operator::I64Sub => ops.push(Operator::I64Sub),
            Operator::I64Mul => ops.push(Operator::I64Mul),
            Operator::RefI31 => ops.push(Operator::RefI31),
            Operator::AnyConvertExtern => ops.push(Operator::AnyConvertExtern),
            Operator::ExternConvertAny => ops.push(Operator::ExternConvertAny),
            Operator::StructNew { struct_type_index } => {
                ops.push(Operator::StructNew { struct_type_index: *struct_type_index })
            }
            Operator::StructNewDefault { struct_type_index } => ops.push(
                Operator::StructNewDefault { struct_type_index: *struct_type_index },
            ),
            Operator::ArrayNew { array_type_index } => {
                ops.push(Operator::ArrayNew { array_type_index: *array_type_index })
            }
            Operator::ArrayNewDefault { array_type_index } => ops.push(
                Operator::ArrayNewDefault { array_type_index: *array_type_index },
            ),
            Operator::ArrayNewFixed { array_type_index, array_size } => {
                ops.push(Operator::ArrayNewFixed {
                    array_type_index: *array_type_index,
                    array_size: *array_size,
                })
            }
            Operator::ArrayNewData { array_type_index, array_data_index } => {
                ops.push(Operator::ArrayNewData {
                    array_type_index: *array_type_index,
                    array_data_index: *array_data_index,
                })
            }
            Operator::ArrayNewElem { array_type_index, array_elem_index } => {
                ops.push(Operator::ArrayNewElem {
                    array_type_index: *array_type_index,
                    array_elem_index: *array_elem_index,
                })
            }
            other => {
                return type_err(
                    "lower",
                    format!("unsupported operator in constant expression: {other:?}"),
                )
            }
        }
    }
    Ok(ops)
}

fn const_i32(v: &ConstVal) -> LResult<i32> {
    match v {
        ConstVal::I32(x) => Ok(*x),
        _ => type_err("validate", "expected an i32 constant"),
    }
}

fn const_i64(v: &ConstVal) -> LResult<i64> {
    match v {
        ConstVal::I64(x) => Ok(*x),
        _ => type_err("validate", "expected an i64 constant"),
    }
}

fn parse_module<'a>(bytes: &'a [u8]) -> LResult<ModuleInfo<'a>> {
    use wasmparser::{CompositeInnerType, ExternalKind, Payload};
    let mut info = ModuleInfo {
        types: Vec::new(),
        imports: Vec::new(),
        func_type_idxs: Vec::new(),
        tables: Vec::new(),
        memories: Vec::new(),
        globals: Vec::new(),
        exports: Vec::new(),
        start: None,
        elems: Vec::new(),
        datas: Vec::new(),
        bodies: Vec::new(),
        tags: Vec::new(),
    };
    let mut n_imported_funcs = 0u32;
    for payload in wasmparser::Parser::new(0).parse_all(bytes) {
        let payload = payload.map_err(|e| LowerError::validate(format!("{e}")))?;
        match payload {
            Payload::Version { encoding, .. } => {
                if encoding != wasmparser::Encoding::Module {
                    return type_err(
                        "validate",
                        "component model modules are unsupported in the wasm-aot lane",
                    );
                }
            }
            Payload::TypeSection(reader) => {
                // Collect the whole type section first: GC signature/field
                // types can refer to types declared later in the same
                // recursive group, so kind resolution needs the full list.
                let mut raw: Vec<(u32, wasmparser::SubType)> = Vec::new();
                let mut base = 0u32;
                for group in reader {
                    let group = group.map_err(|e| LowerError::validate(format!("{e}")))?;
                    let n = group.types().len() as u32;
                    for sub in group.into_types() {
                        raw.push((base, sub));
                    }
                    base += n;
                }
                let mut tags: Vec<TypeTag> = Vec::with_capacity(raw.len());
                for (_, sub) in &raw {
                    tags.push(match &sub.composite_type.inner {
                        CompositeInnerType::Func(_) => TypeTag::Func,
                        CompositeInnerType::Struct(_) => TypeTag::Struct,
                        CompositeInnerType::Array(_) => TypeTag::Array,
                        _ => {
                            return type_err(
                                "validate",
                                "continuation types are unsupported in the wasm-aot lane",
                            )
                        }
                    });
                }
                for (base, sub) in raw {
                    let kind = match &sub.composite_type.inner {
                        CompositeInnerType::Func(f) => {
                            let mut params = Vec::with_capacity(f.params().len());
                            for p in f.params() {
                                params.push(val_ty_from_tags(*p, base, &tags)?);
                            }
                            let mut results = Vec::with_capacity(f.results().len());
                            for r in f.results() {
                                results.push(val_ty_from_tags(*r, base, &tags)?);
                            }
                            TypeKind::Func(FuncSig { params, results })
                        }
                        CompositeInnerType::Struct(s) => {
                            let mut fields = Vec::with_capacity(s.fields.len());
                            for fd in s.fields.iter() {
                                fields.push(make_field(fd.element_type, base, &tags)?);
                            }
                            TypeKind::Struct(layout_struct(fields)?)
                        }
                        CompositeInnerType::Array(a) => {
                            let elem = make_field(a.0.element_type, base, &tags)?;
                            let data_off = align_up(8, elem.align);
                            TypeKind::Array(ArrayDef { elem, data_off })
                        }
                        _ => {
                            return type_err(
                                "validate",
                                "continuation types are unsupported in the wasm-aot lane",
                            )
                        }
                    };
                    let supertype = sub.supertype_idxs.first().and_then(|p| {
                        p.as_module_index()
                            .or_else(|| p.as_rec_group_index().map(|r| base + r))
                    });
                    info.types.push(TypeDef {
                        kind,
                        supertype,
                    });
                }
            }
            Payload::ImportSection(reader) => {
                fn push_import(
                    info: &mut ModuleInfo<'_>,
                    n_imported_funcs: &mut u32,
                    module: &str,
                    name: &str,
                    ty: &wasmparser::TypeRef,
                ) -> LResult<()> {
                    match ty {
                        wasmparser::TypeRef::Func(type_idx) => {
                            info.imports.push(ImportInfo {
                                module: module.to_string(),
                                name: name.to_string(),
                                type_idx: *type_idx,
                            });
                            *n_imported_funcs += 1;
                            Ok(())
                        }
                        _ => type_err(
                            "lower",
                            format!(
                                "import {module}.{name}: only function imports are supported in the wasm-aot lane"
                            ),
                        ),
                    }
                }
                for imp in reader {
                    let imp = imp.map_err(|e| LowerError::validate(format!("{e}")))?;
                    match imp {
                        wasmparser::Imports::Single(_off, imp) => {
                            push_import(
                                &mut info,
                                &mut n_imported_funcs,
                                imp.module,
                                imp.name,
                                &imp.ty,
                            )?;
                        }
                        wasmparser::Imports::Compact1 { module, items } => {
                            for item in items {
                                let item =
                                    item.map_err(|e| LowerError::validate(format!("{e}")))?;
                                push_import(
                                    &mut info,
                                    &mut n_imported_funcs,
                                    module,
                                    item.name,
                                    &item.ty,
                                )?;
                            }
                        }
                        wasmparser::Imports::Compact2 { module, ty, names } => {
                            for name in names {
                                let name =
                                    name.map_err(|e| LowerError::validate(format!("{e}")))?;
                                push_import(&mut info, &mut n_imported_funcs, module, name, &ty)?;
                            }
                        }
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                for ty in reader {
                    let ty = ty.map_err(|e| LowerError::validate(format!("{e}")))?;
                    info.func_type_idxs.push(ty);
                }
            }
            Payload::TableSection(reader) => {
                for table in reader {
                    let table = table.map_err(|e| LowerError::validate(format!("{e}")))?;
                    if table.ty.table64 {
                        return type_err(
                            "validate",
                            "64-bit tables are unsupported in the wasm-aot lane",
                        );
                    }
                    let init_val = match val_ty_with(
                        wasmparser::ValType::Ref(table.ty.element_type),
                        &info.types,
                    )
                    {
                        WTy::FuncRef => match &table.init {
                            wasmparser::TableInit::RefNull => ConstVal::FuncRef(None),
                            wasmparser::TableInit::Expr(expr) => eval_const(expr)?,
                        },
                        _ => {
                            return type_err(
                                "validate",
                                "only funcref tables are supported in the wasm-aot lane",
                            )
                        }
                    };
                    info.tables.push(TableInfo {
                        initial: table.ty.initial,
                        maximum: table.ty.maximum,
                        init_val,
                    });
                }
            }
            Payload::MemorySection(reader) => {
                for mem in reader {
                    let mem = mem.map_err(|e| LowerError::validate(format!("{e}")))?;
                    if mem.shared && mem.maximum.is_none() {
                        return type_err(
                            "validate",
                            "shared memory in the wasm-aot lane requires a declared maximum",
                        );
                    }
                    info.memories.push(mem);
                }
            }
            Payload::GlobalSection(reader) => {
                for g in reader {
                    let g = g.map_err(|e| LowerError::validate(format!("{e}")))?;
                    let ty = val_ty_with(g.ty.content_type, &info.types);
                    if ty == WTy::Unsupported {
                        return type_err("validate", "global of unsupported type (v128/externref/typed-ref) in the wasm-aot lane");
                    }
                    let init = match eval_const(&g.init_expr) {
                        Ok(v) => GlobalInit::Const(v),
                        Err(err) => match parse_deferred_const(&g.init_expr) {
                            Ok(ops) => GlobalInit::Deferred(ops),
                            Err(_) => return Err(err),
                        },
                    };
                    info.globals.push(GlobalInfo {
                        ty,
                        mutable: g.ty.mutable,
                        init,
                    });
                }
            }
            Payload::ExportSection(reader) => {
                for ex in reader {
                    let ex = ex.map_err(|e| LowerError::validate(format!("{e}")))?;
                    info.exports.push((ex.name.to_string(), ex.kind, ex.index));
                }
            }
            Payload::StartSection { func, .. } => info.start = Some(func),
            Payload::ElementSection(reader) => {
                let _ = n_imported_funcs;
                for el in reader {
                    let el = el.map_err(|e| LowerError::validate(format!("{e}")))?;
                    let (kind, elem_ty) = match &el.kind {
                        wasmparser::ElementKind::Passive => (ElemKind::Passive, WTy::FuncRef),
                        wasmparser::ElementKind::Declared => (ElemKind::Declared, WTy::FuncRef),
                        wasmparser::ElementKind::Active {
                            table_index,
                            offset_expr,
                        } => {
                            let off = const_i32(&eval_const(offset_expr)?)?;
                            (
                                ElemKind::Active {
                                    table: table_index.unwrap_or(0),
                                    offset: off,
                                },
                                WTy::FuncRef,
                            )
                        }
                    };
                    let mut items: Vec<Option<u32>> = Vec::new();
                    match el.items {
                        wasmparser::ElementItems::Functions(reader) => {
                            for f in reader {
                                let f = f.map_err(|e| LowerError::validate(format!("{e}")))?;
                                items.push(Some(f));
                            }
                        }
                        wasmparser::ElementItems::Expressions(_rt, reader) => {
                            for expr in reader {
                                let expr =
                                    expr.map_err(|e| LowerError::validate(format!("{e}")))?;
                                match eval_const(&expr)? {
                                    ConstVal::FuncRef(v) => items.push(v),
                                    _ => {
                                        return type_err(
                                            "validate",
                                            "element segment expression is not a funcref",
                                        )
                                    }
                                }
                            }
                        }
                    }
                    info.elems.push(ElemSeg {
                        kind,
                        items,
                        elem_ty,
                    });
                }
            }
            Payload::DataSection(reader) => {
                for d in reader {
                    let d = d.map_err(|e| LowerError::validate(format!("{e}")))?;
                    let (active_offset, active_memory) = match &d.kind {
                        wasmparser::DataKind::Passive => (None, 0),
                        wasmparser::DataKind::Active {
                            memory_index,
                            offset_expr,
                        } => {
                            let val = eval_const(offset_expr)?;
                            let is64 = info
                                .memories
                                .get(*memory_index as usize)
                                .map(|m| m.memory64)
                                .unwrap_or(false);
                            let off = if is64 {
                                const_i64(&val)?
                            } else {
                                const_i32(&val)? as i64
                            };
                            (Some(off), *memory_index)
                        }
                    };
                    if active_offset.is_some() && active_memory as usize >= info.memories.len() {
                        return type_err("validate", "data segment references unknown memory");
                    }
                    info.datas.push(DataSeg {
                        active_offset,
                        active_memory,
                        data: d.data,
                    });
                }
            }
            Payload::CodeSectionEntry(body) => info.bodies.push(body),
            Payload::End(_) => break,
            Payload::TagSection(reader) => {
                for tag in reader {
                    let tag = tag.map_err(|e| LowerError::validate(format!("{e}")))?;
                    info.tags.push(tag.func_type_idx);
                }
            }
            _ => {}
        }
    }
    let _ = ExternalKind::Func;
    Ok(info)
}

// ---------------------------------------------------------------------------
// LLVM helpers
// ---------------------------------------------------------------------------

fn llvm_ty(ctx: &Context, t: WTy) -> BasicTypeEnum<'_> {
    match t {
        WTy::I32 => ctx.i32_type().into(),
        WTy::I64 => ctx.i64_type().into(),
        WTy::F32 => ctx.f32_type().into(),
        WTy::F64 => ctx.f64_type().into(),
        // v128 is carried as a 4-lane i32 LLVM vector (128 bits). SIMD
        // operations bitcast it to their lane view (<16 x i8>, <8 x i16>,
        // <2 x i64>, <4 x f32>, <2 x f64>); loads/stores move 16 bytes.
        WTy::V128 => ctx.i32_type().vec_type(4).into(),
        // funcref is represented as an i32 func index (-1 = null): stack
        // values stay plain scalars, tables store index+sig+ptr per entry.
        WTy::FuncRef | WTy::Unsupported => ctx.i32_type().into(),
        // exnref is a pointer to a heap exception record (null = none).
        WTy::ExnRef | WTy::GcRef => ctx.ptr_type(inkwell::AddressSpace::default()).into(),
    }
}

fn zero_val<'ctx>(ctx: &'ctx Context, t: WTy) -> BasicValueEnum<'ctx> {
    match t {
        WTy::I32 | WTy::FuncRef | WTy::Unsupported => ctx.i32_type().const_int(0, false).into(),
        WTy::ExnRef | WTy::GcRef => {
            ctx.ptr_type(inkwell::AddressSpace::default()).const_null().into()
        }
        WTy::I64 => ctx.i64_type().const_int(0, false).into(),
        WTy::F32 => ctx.f32_type().const_float(0.0).into(),
        WTy::F64 => ctx.f64_type().const_float(0.0).into(),
        WTy::V128 => ctx.i32_type().vec_type(4).const_zero().into(),
    }
}

fn as_int<'ctx>(v: BasicValueEnum<'ctx>) -> IntValue<'ctx> {
    v.into_int_value()
}

/// Trap codes stored through the hidden trap pointer (wrapper maps these
/// to TAG_ERROR messages at the shim boundary).
const TRAP_OOB: i32 = 1;
const TRAP_DIV_ZERO: i32 = 2;
const TRAP_DIV_OVERFLOW: i32 = 3;
const TRAP_BAD_TRUNC: i32 = 4;
const TRAP_UNREACHABLE: i32 = 5;
const TRAP_CALL_INDIRECT: i32 = 6;
const TRAP_TABLE_OOB: i32 = 7;
const TRAP_UNHANDLED_EXCEPTION: i32 = 8;
const TRAP_NULL_EXN: i32 = 9;
const TRAP_NULL_REF: i32 = 10;
const TRAP_NULL_GC: i32 = 11;
const TRAP_CAST: i32 = 12;
const TRAP_OOM: i32 = 13;

const TRAP_MESSAGES: &[(i32, &str)] = &[
    (TRAP_OOB, "wasm trap: out of bounds memory access"),
    (TRAP_DIV_ZERO, "wasm trap: integer divide by zero"),
    (TRAP_DIV_OVERFLOW, "wasm trap: integer division overflow"),
    (TRAP_BAD_TRUNC, "wasm trap: bad float-to-int truncation"),
    (TRAP_UNREACHABLE, "wasm trap: unreachable executed"),
    (
        TRAP_CALL_INDIRECT,
        "wasm trap: indirect call type mismatch or null",
    ),
    (TRAP_TABLE_OOB, "wasm trap: table access out of bounds"),
    (TRAP_UNHANDLED_EXCEPTION, "wasm trap: unhandled exception"),
    (TRAP_NULL_EXN, "wasm trap: null exception reference"),
    (TRAP_NULL_REF, "wasm trap: null function reference"),
    (TRAP_NULL_GC, "wasm trap: null reference"),
    (TRAP_CAST, "wasm trap: cast failure"),
    (TRAP_OOM, "wasm trap: out of memory"),
];

/// WASI p1 subset implemented in-module (plan §18.2), with full host access.
/// Anything else in wasi_snapshot_preview1 is unsupported in this lane
/// version.
const WASI_SUBSET: &[&str] = &[
    "adapter_close_badfd",
    "adapter_open_badfd",
    "args_get",
    "args_sizes_get",
    "environ_get",
    "environ_sizes_get",
    "clock_res_get",
    "clock_time_get",
    "fd_advise",
    "fd_allocate",
    "fd_close",
    "fd_datasync",
    "fd_fdstat_get",
    "fd_fdstat_set_flags",
    "fd_fdstat_set_rights",
    "fd_filestat_get",
    "fd_filestat_set_size",
    "fd_filestat_set_times",
    "fd_pread",
    "fd_prestat_dir_name",
    "fd_prestat_get",
    "fd_pwrite",
    "fd_read",
    "fd_readdir",
    "fd_renumber",
    "fd_seek",
    "fd_sync",
    "fd_tell",
    "fd_write",
    "path_create_directory",
    "path_filestat_get",
    "path_filestat_set_times",
    "path_link",
    "path_open",
    "path_readlink",
    "path_remove_directory",
    "path_rename",
    "path_symlink",
    "path_unlink_file",
    "poll_oneoff",
    "proc_exit",
    "proc_raise",
    "random_get",
    "sched_yield",
    "sock_accept",
    "sock_recv",
    "sock_send",
    "sock_shutdown",
];

fn is_wasi_module(m: &str) -> bool {
    m == "wasi_snapshot_preview1" || m == "wasi_unstable"
}

/// One fixed Guest ABI v1 import (`press.wiki/Guest-ABI.md`, module `press`).
/// `ptrs` lists the wasm parameters that carry guest linear-memory offsets;
/// the generated thunk translates them with the module's memory base.
struct GuestAbiImport {
    name: &'static str,
    params: &'static [WTy],
    results: &'static [WTy],
    ptrs: &'static [usize],
}

const GUEST_ABI_IMPORTS: &[GuestAbiImport] = &[
    GuestAbiImport {
        name: "press_call",
        params: &[WTy::I64, WTy::I32, WTy::I32, WTy::I32, WTy::I32],
        results: &[WTy::I64],
        ptrs: &[1, 3],
    },
    GuestAbiImport {
        name: "press_callback",
        params: &[WTy::I64, WTy::I32, WTy::I32],
        results: &[WTy::I64],
        ptrs: &[1],
    },
    GuestAbiImport {
        name: "press_make_handle",
        params: &[WTy::I64],
        results: &[WTy::I64],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_release",
        params: &[WTy::I64],
        results: &[WTy::I64],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_string",
        params: &[WTy::I32, WTy::I32],
        results: &[WTy::I64],
        ptrs: &[0],
    },
    GuestAbiImport {
        name: "press_string_len",
        params: &[WTy::I64],
        results: &[WTy::I32],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_string_read",
        params: &[WTy::I64, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[1],
    },
    GuestAbiImport {
        name: "press_array",
        params: &[WTy::I32],
        results: &[WTy::I64],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_object",
        params: &[],
        results: &[WTy::I64],
        ptrs: &[],
    },
    // Process and stdio API (#29).
    GuestAbiImport {
        name: "press_exec",
        params: &[WTy::I32, WTy::I32, WTy::I32, WTy::I32, WTy::I32, WTy::I32],
        results: &[WTy::I64],
        ptrs: &[0, 2, 4],
    },
    GuestAbiImport {
        name: "press_pipe_start",
        params: &[WTy::I32, WTy::I32],
        results: &[WTy::I64],
        ptrs: &[0],
    },
    GuestAbiImport {
        name: "press_pipe_write",
        params: &[WTy::I64, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[1],
    },
    GuestAbiImport {
        name: "press_pipe_read",
        params: &[WTy::I64, WTy::I32, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[2],
    },
    GuestAbiImport {
        name: "press_pipe_wait",
        params: &[WTy::I64],
        results: &[WTy::I32],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_pipe_close",
        params: &[WTy::I64],
        results: &[WTy::I32],
        ptrs: &[],
    },
    // Terminal/TTY API (#30).
    GuestAbiImport {
        name: "press_term_is_tty",
        params: &[],
        results: &[WTy::I32],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_term_size",
        params: &[WTy::I32],
        results: &[WTy::I32],
        ptrs: &[0],
    },
    GuestAbiImport {
        name: "press_term_raw_mode",
        params: &[WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_term_write",
        params: &[WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[0],
    },
    GuestAbiImport {
        name: "press_term_poll",
        params: &[WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
    },
    GuestAbiImport {
        name: "press_term_read_key",
        params: &[WTy::I32, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[0],
    },
    GuestAbiImport {
        name: "press_term_mouse",
        params: &[WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
    },
];

fn guest_abi_import(name: &str) -> Option<&'static GuestAbiImport> {
    GUEST_ABI_IMPORTS.iter().find(|i| i.name == name)
}

fn guest_abi_names() -> String {
    GUEST_ABI_IMPORTS
        .iter()
        .map(|i| i.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Explicit native capability imports. The first argument added by the
/// generated thunk is the guest memory base (null for handle-only
/// operations); `ptrs` lists wasm parameters that carry guest linear-memory
/// offsets, which the thunk translates to host pointers.
struct CapabilityImport {
    module: &'static str,
    name: &'static str,
    params: &'static [WTy],
    results: &'static [WTy],
    ptrs: &'static [usize],
    symbol: &'static str,
}

const CAPABILITY_IMPORTS: &[CapabilityImport] = &[
    CapabilityImport {
        module: "press:window",
        name: "create",
        params: &[WTy::I32, WTy::I32],
        results: &[WTy::I64],
        ptrs: &[],
        symbol: "press_guest_window_create",
    },
    CapabilityImport {
        module: "press:window",
        name: "destroy",
        params: &[WTy::I64],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_destroy",
    },
    CapabilityImport {
        module: "press:window",
        name: "present",
        params: &[WTy::I64, WTy::I32, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[1],
        symbol: "press_guest_window_present",
    },
    CapabilityImport {
        module: "press:window",
        name: "poll",
        params: &[WTy::I64, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[1],
        symbol: "press_guest_window_poll",
    },
    CapabilityImport {
        module: "press:window",
        name: "begin_drag",
        params: &[WTy::I64],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_begin_drag",
    },
    CapabilityImport {
        module: "press:window",
        name: "close",
        params: &[WTy::I64],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_close",
    },
    CapabilityImport {
        module: "press:window",
        name: "set_title",
        params: &[WTy::I64, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[1],
        symbol: "press_guest_window_set_title",
    },
    CapabilityImport {
        module: "press:window",
        name: "set_cursor",
        params: &[WTy::I64, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_set_cursor",
    },
    CapabilityImport {
        module: "press:window",
        name: "begin_resize",
        params: &[WTy::I64, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_begin_resize",
    },
    CapabilityImport {
        module: "press:window",
        name: "set_click_through",
        params: &[WTy::I64, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_set_click_through",
    },
    CapabilityImport {
        module: "press:window",
        name: "set_hit_rects",
        params: &[WTy::I64, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[1],
        symbol: "press_guest_window_set_hit_rects",
    },
    CapabilityImport {
        module: "press:window",
        name: "set_ime_allowed",
        params: &[WTy::I64, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_set_ime_allowed",
    },
    CapabilityImport {
        module: "press:window",
        name: "set_ime_area",
        params: &[WTy::I64, WTy::I32, WTy::I32, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_window_set_ime_area",
    },
    CapabilityImport {
        module: "press:window",
        name: "get_text",
        params: &[WTy::I64, WTy::I32, WTy::I32],
        results: &[WTy::I32],
        ptrs: &[1],
        symbol: "press_guest_window_get_text",
    },
    CapabilityImport {
        module: "press:gpu",
        name: "create_context",
        params: &[WTy::I64],
        results: &[WTy::I64],
        ptrs: &[],
        symbol: "press_guest_gpu_create_context",
    },
    CapabilityImport {
        module: "press:gpu",
        name: "destroy_context",
        params: &[WTy::I64],
        results: &[WTy::I32],
        ptrs: &[],
        symbol: "press_guest_gpu_destroy_context",
    },
];

fn capability_import(module: &str, name: &str) -> Option<&'static CapabilityImport> {
    CAPABILITY_IMPORTS
        .iter()
        .find(|i| i.module == module && i.name == name)
}

fn fmt_wty(t: WTy) -> &'static str {
    match t {
        WTy::I32 => "i32",
        WTy::I64 => "i64",
        WTy::F32 => "f32",
        WTy::F64 => "f64",
        WTy::V128 => "v128",
        WTy::FuncRef => "funcref",
        WTy::ExnRef => "exnref",
        WTy::GcRef => "ref",
        WTy::Unsupported => "unsupported",
    }
}

fn fmt_sig(params: &[WTy], results: &[WTy]) -> String {
    let p: Vec<&str> = params.iter().map(|t| fmt_wty(*t)).collect();
    let r: Vec<&str> = results.iter().map(|t| fmt_wty(*t)).collect();
    format!("({}) -> ({})", p.join(", "), r.join(", "))
}

/// Whether a WASI import uses the preopened sandbox directory (as opposed to
/// stdio/clock/random/args). Only these imports cause init to open the baked
/// preopen directory, so a module with no filesystem imports gets no fd 3.
fn wasi_needs_preopen(name: &str) -> bool {
    !matches!(
        name,
        "fd_write"
            | "fd_read"
            | "fd_close"
            | "proc_exit"
            | "proc_raise"
            | "clock_time_get"
            | "clock_res_get"
            | "random_get"
            | "sched_yield"
            | "args_get"
            | "args_sizes_get"
            | "environ_get"
            | "environ_sizes_get"
    )
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Canonical signature id for `call_indirect` checks: structurally equal
/// `(params, results)` share an id. Order = first appearance in the type
/// section, so ids are deterministic for a given module.
fn sig_ids(types: &[TypeDef]) -> Vec<u32> {
    let mut seen: Vec<&FuncSig> = Vec::new();
    let mut out = Vec::with_capacity(types.len());
    for td in types {
        let id = match &td.kind {
            TypeKind::Func(t) => match seen
                .iter()
                .position(|s| s.params == t.params && s.results == t.results)
            {
                Some(i) => i as u32,
                None => {
                    seen.push(t);
                    (seen.len() - 1) as u32
                }
            },
            // Non-function types do not participate in signature ids.
            _ => u32::MAX,
        };
        out.push(id);
    }
    out
}

struct Lowerer<'ctx, 'a> {
    ctx: &'ctx Context,
    module: Module<'ctx>,
    opts: LowerOptions,
    info: ModuleInfo<'a>,
    builder: Builder<'ctx>,
    /// Trap-convention function per funcidx (param0: i32 trap ptr).
    func_values: Vec<FunctionValue<'ctx>>,
    /// Raw import per importidx (declared or WASI implementation).
    import_values: Vec<FunctionValue<'ctx>>,
    global_values: Vec<GlobalValue<'ctx>>,
    mem_bases: Vec<GlobalValue<'ctx>>,
    mem_pages: Vec<GlobalValue<'ctx>>,
    mem_initials: Vec<u64>,
    mem_maximums: Vec<Option<u64>>,
    mem_is64: Vec<bool>,
    mem_shared: Vec<bool>,
    table_ptrs: Vec<GlobalValue<'ctx>>,
    table_sizes: Vec<GlobalValue<'ctx>>,
    table_caps: Vec<GlobalValue<'ctx>>,
    func_ptrs: Option<GlobalValue<'ctx>>,
    func_sigs: Option<GlobalValue<'ctx>>,
    entry_ty: inkwell::types::StructType<'ctx>,
    elem_globals: Vec<(GlobalValue<'ctx>, GlobalValue<'ctx>)>,
    data_globals: Vec<GlobalValue<'ctx>>,
    data_dropped: Vec<GlobalValue<'ctx>>,
    init_done: GlobalValue<'ctx>,
    init_status: GlobalValue<'ctx>,
    intrinsics: HashMap<String, FunctionValue<'ctx>>,
    cached_table_fill: Option<FunctionValue<'ctx>>,
    cached_table_init: Option<FunctionValue<'ctx>>,
    cached_table_grow: Option<FunctionValue<'ctx>>,
    cached_mem_grows: Vec<Option<FunctionValue<'ctx>>>,
    preopen_path: Option<GlobalValue<'ctx>>,
    /// Current preopen path length (i32), set when the path is resolved.
    preopen_len: Option<GlobalValue<'ctx>>,
    preopen_fd: Option<GlobalValue<'ctx>>,
    /// Legacy EH: active exception tag (-1 = none) and payload slots.
    exc_tag: GlobalValue<'ctx>,
    exc_payload: GlobalValue<'ctx>,
    /// GC: constant i32 -1 global used as a safe dummy object header for
    /// type-id loads when a reference is null or an immediate i31.
    gc_dummy: Option<GlobalValue<'ctx>>,
    gc_head: Option<GlobalValue<'ctx>>,
    gc_mark_fn: Option<FunctionValue<'ctx>>,
    gc_sweep_fn: Option<FunctionValue<'ctx>>,
    gc_free_all_fn: Option<FunctionValue<'ctx>>,
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn i32t(&self) -> inkwell::types::IntType<'ctx> {
        self.ctx.i32_type()
    }
    fn i64t(&self) -> inkwell::types::IntType<'ctx> {
        self.ctx.i64_type()
    }
    fn i8t(&self) -> inkwell::types::IntType<'ctx> {
        self.ctx.i8_type()
    }
    fn i8pt(&self) -> inkwell::types::PointerType<'ctx> {
        self.ctx.ptr_type(inkwell::AddressSpace::default())
    }
    fn prefix(&self) -> &str {
        &self.opts.symbol_prefix
    }
    fn hidden_fn(&self, name: &str, ty: inkwell::types::FunctionType<'ctx>) -> FunctionValue<'ctx> {
        let f = self.module.add_function(name, ty, None);
        f.as_global_value()
            .set_visibility(inkwell::GlobalVisibility::Hidden);
        f
    }
    fn hidden_global(&self, ty: BasicTypeEnum<'ctx>, name: &str) -> GlobalValue<'ctx> {
        let g = self.module.add_global(ty, None, name);
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        // LLVMAddGlobal with no initializer is an external declaration;
        // every global we create is a definition starting zeroed.
        g.set_initializer(&ty.const_zero());
        g
    }
    /// Mutable guest state global. On a thread-safe (`free`) lane it is
    /// thread-local, so each `spawn()` thread gets a fresh guest instance.
    fn hidden_state_global(&self, ty: BasicTypeEnum<'ctx>, name: &str) -> GlobalValue<'ctx> {
        let g = self.hidden_global(ty, name);
        if self.opts.per_thread {
            g.set_thread_local(true);
        }
        g
    }
    fn intrinsic(
        &mut self,
        name: &str,
        decl_params: &[BasicTypeEnum<'ctx>],
    ) -> LResult<FunctionValue<'ctx>> {
        if let Some(f) = self.intrinsics.get(name) {
            return Ok(*f);
        }
        let mut found = inkwell::intrinsics::Intrinsic::find(name);
        if found.is_none() {
            // LLVMLookupIntrinsicID accepts the base name for overloaded
            // intrinsics; strip ".f32"/".i64" style suffixes and retry.
            let mut cur = name;
            while let Some((base, _)) = cur.rsplit_once('.') {
                cur = base;
                found = inkwell::intrinsics::Intrinsic::find(cur);
                if found.is_some() {
                    break;
                }
            }
        }
        let found =
            found.ok_or_else(|| LowerError::lower(format!("unknown LLVM intrinsic {name}")))?;
        let f = found
            .get_declaration(&self.module, decl_params)
            .ok_or_else(|| LowerError::lower(format!("cannot declare intrinsic {name}")))?;
        self.intrinsics.insert(name.to_string(), f);
        Ok(f)
    }
    /// `r = name(arg, extra...)` intrinsic call; `decl_tys` are the exact
    /// LLVM parameter types of the declaration (used for overload lookup).
    fn call_intrinsic(
        &mut self,
        name: &str,
        decl_tys: &[BasicTypeEnum<'ctx>],
        args: &[BasicValueEnum<'ctx>],
    ) -> LResult<BasicValueEnum<'ctx>> {
        let f = self.intrinsic(name, decl_tys)?;
        let margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|v| (*v).into()).collect();
        let call = self.builder.build_call(f, &margs, "intr")?;
        Ok(call
            .try_as_basic_value()
            .basic()
            .expect("intrinsic returns a value"))
    }
    fn sig_of(&self, type_idx: u32) -> LResult<&FuncSig> {
        let td = self
            .info
            .types
            .get(type_idx as usize)
            .ok_or_else(|| LowerError::validate(format!("type index {type_idx} out of range")))?;
        match &td.kind {
            TypeKind::Func(s) => Ok(s),
            _ => type_err(
                "validate",
                format!("type index {type_idx} is not a function type"),
            ),
        }
    }
    /// Trap-convention LLVM fn type: void(trap_ptr, params..., results_ptr).
    /// Trap ptr is an i8* to an i32 cell (all callers alloca i32 storage).
    fn trap_fn_type(&self, sig: &FuncSig) -> inkwell::types::FunctionType<'ctx> {
        let void_ty = self.ctx.void_type();
        let mut params: Vec<BasicTypeEnum<'ctx>> = vec![self.i8pt().into()];
        for p in &sig.params {
            params.push(llvm_ty(self.ctx, *p));
        }
        params.push(self.i8pt().into()); // results struct ptr (null if none)
        let meta: Vec<inkwell::types::BasicMetadataTypeEnum<'ctx>> =
            params.iter().map(|p| (*p).into()).collect();
        void_ty.fn_type(&meta, false)
    }
    fn results_struct_ty(&self, sig: &FuncSig) -> Option<inkwell::types::StructType<'ctx>> {
        if sig.results.is_empty() {
            return None;
        }
        let fields: Vec<BasicTypeEnum<'ctx>> =
            sig.results.iter().map(|t| llvm_ty(self.ctx, *t)).collect();
        Some(self.ctx.struct_type(&fields, false))
    }
    /// Plain (non-trap) wasm-signature LLVM fn type for raw imports and
    /// for the in-module WASI implementations.
    fn plain_fn_type(&self, sig: &FuncSig) -> inkwell::types::FunctionType<'ctx> {
        let params: Vec<BasicTypeEnum<'ctx>> =
            sig.params.iter().map(|t| llvm_ty(self.ctx, *t)).collect();
        let meta: Vec<inkwell::types::BasicMetadataTypeEnum<'ctx>> =
            params.iter().map(|p| (*p).into()).collect();
        match sig.results.as_slice() {
            [] => self.ctx.void_type().fn_type(&meta, false),
            [single] => llvm_ty(self.ctx, *single).fn_type(&meta, false),
            _ => self.ctx.void_type().fn_type(&meta, false), // multi-result raw imports: callers reject at wrapper gen
        }
    }
    fn entry_ptr_ty(&self) -> inkwell::types::PointerType<'ctx> {
        self.entry_ty.ptr_type(inkwell::AddressSpace::default())
    }
    /// Address of entry `idx`: GEP over the entry struct array. `entries`
    /// is the raw i8* table pointer.
    fn entry_ptr(
        &self,
        entries: PointerValue<'ctx>,
        idx: IntValue<'ctx>,
    ) -> LResult<PointerValue<'ctx>> {
        let entries_typed =
            self.builder
                .build_pointer_cast(entries, self.entry_ptr_ty(), "entries_t")?;
        let idx64 = self
            .builder
            .build_int_z_extend_or_bit_cast(idx, self.i64t(), "idx64")?;
        Ok(unsafe {
            self.builder
                .build_gep(self.entry_ty, entries_typed, &[idx64.into()], "entry_p")
        }?)
    }
    fn load_global_i32(&self, g: GlobalValue<'ctx>) -> LResult<IntValue<'ctx>> {
        Ok(self
            .builder
            .build_load(self.i32t(), g.as_pointer_value(), "g32")?
            .into_int_value())
    }
    fn load_global_i64(&self, g: GlobalValue<'ctx>) -> LResult<IntValue<'ctx>> {
        Ok(self
            .builder
            .build_load(self.i64t(), g.as_pointer_value(), "g64")?
            .into_int_value())
    }
    fn load_global_i8(&self, g: GlobalValue<'ctx>) -> LResult<IntValue<'ctx>> {
        Ok(self
            .builder
            .build_load(self.i8t(), g.as_pointer_value(), "g8")?
            .into_int_value())
    }
    fn load_global_ptr(&self, g: GlobalValue<'ctx>) -> LResult<PointerValue<'ctx>> {
        Ok(self
            .builder
            .build_load(self.i8pt(), g.as_pointer_value(), "gp")?
            .into_pointer_value())
    }
    fn store_global(&self, g: GlobalValue<'ctx>, v: BasicValueEnum<'ctx>) -> LResult<()> {
        self.builder.build_store(g.as_pointer_value(), v)?;
        Ok(())
    }
    /// Declare `malloc`/`realloc`/`free`/`mmap`/`mprotect`/`memcpy`/
    /// `memmove`/`memset`/`write`/`read`/`getrandom`/`clock_gettime`/
    /// `exit` once (libc is consumed as a library, §18.1; these are
    /// declarations, never inline asm or compiler invocations).
    fn libc(&mut self, name: &str) -> LResult<FunctionValue<'ctx>> {
        if let Some(f) = self.intrinsics.get(&format!("libc:{name}")) {
            return Ok(*f);
        }
        let i32t: inkwell::types::BasicMetadataTypeEnum<'ctx> = self.i32t().into();
        let i64t: inkwell::types::BasicMetadataTypeEnum<'ctx> = self.i64t().into();
        let i8p: inkwell::types::BasicMetadataTypeEnum<'ctx> = self.i8pt().into();
        let ty = match name {
            "malloc" | "realloc" => {
                if name == "malloc" {
                    self.i8pt().fn_type(&[i64t], false)
                } else {
                    self.i8pt().fn_type(&[i8p, i64t], false)
                }
            }
            "free" => self.ctx.void_type().fn_type(&[i8p], false),
            "mmap" => self
                .i8pt()
                .fn_type(&[i8p, i64t, i32t, i32t, i32t, i64t], false),
            "mprotect" => self.i32t().fn_type(&[i8p, i64t, i32t], false),
            "munmap" => self.i32t().fn_type(&[i8p, i64t], false),
            "memcpy" | "memmove" => self.i8pt().fn_type(&[i8p, i8p, i64t], false),
            "memset" => self.i8pt().fn_type(&[i8p, i32t, i64t], false),
            "write" | "read" => self.i64t().fn_type(&[i32t, i8p, i64t], false),
            "pread" | "pwrite" => self.i64t().fn_type(&[i32t, i8p, i64t, i64t], false),
            "getrandom" => self.i64t().fn_type(&[i8p, i64t, i32t], false),
            "clock_gettime" => self.i32t().fn_type(&[i32t, i8p], false),
            "exit" => self.ctx.void_type().fn_type(&[i32t], false),
            "open" => self.i32t().fn_type(&[i8p, i32t, i32t], false),
            "getenv" => self.i8pt().fn_type(&[i8p], false),
            "strlen" => self.i64t().fn_type(&[i8p], false),
            "openat" => self.i32t().fn_type(&[i32t, i8p, i32t, i32t], false),
            "close" => self.i32t().fn_type(&[i32t], false),
            "lseek" => self.i64t().fn_type(&[i32t, i64t, i32t], false),
            "fsync" | "fdatasync" | "ftruncate" | "futimens" => {
                if name == "ftruncate" {
                    self.i32t().fn_type(&[i32t, i64t], false)
                } else if name == "futimens" {
                    self.i32t().fn_type(&[i32t, i8p], false)
                } else {
                    self.i32t().fn_type(&[i32t], false)
                }
            }
            "dup2" => self.i32t().fn_type(&[i32t, i32t], false),
            "posix_fallocate" => self.i32t().fn_type(&[i32t, i64t, i64t], false),
            "accept" => self.i32t().fn_type(&[i32t, i8p, i8p], false),
            "recv" | "send" => self.i64t().fn_type(&[i32t, i8p, i64t, i32t], false),
            "shutdown" => self.i32t().fn_type(&[i32t, i32t], false),
            "mkdirat" => self.i32t().fn_type(&[i32t, i8p, i32t], false),
            "unlinkat" => self.i32t().fn_type(&[i32t, i8p, i32t], false),
            "renameat" => self.i32t().fn_type(&[i32t, i8p, i32t, i8p], false),
            "linkat" => self.i32t().fn_type(&[i32t, i8p, i32t, i8p, i32t], false),
            "symlinkat" => self.i32t().fn_type(&[i8p, i32t, i8p], false),
            "readlinkat" => self.i64t().fn_type(&[i32t, i8p, i8p, i64t], false),
            "statx" => self
                .i32t()
                .fn_type(&[i32t, i8p, i32t, i32t, i8p], false),
            "utimensat" => self.i32t().fn_type(&[i32t, i8p, i8p, i32t], false),
            "strndup" => self.i8pt().fn_type(&[i8p, i64t], false),
            "__errno_location" => self.i8pt().fn_type(&[], false),
            "syscall" => self.i64t().fn_type(&[i64t], true),
            _ => return type_err("lower", format!("unknown libc helper {name}")),
        };
        let f = self.module.add_function(name, ty, None);
        self.intrinsics.insert(format!("libc:{name}"), f);
        Ok(f)
    }
    fn call_void(
        &self,
        f: FunctionValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
        name: &str,
    ) -> LResult<()> {
        let margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|v| (*v).into()).collect();
        self.builder.build_call(f, &margs, name)?;
        Ok(())
    }
    fn call_i32(
        &self,
        f: FunctionValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
        name: &str,
    ) -> LResult<IntValue<'ctx>> {
        let margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|v| (*v).into()).collect();
        let call = self.builder.build_call(f, &margs, name)?;
        Ok(call
            .try_as_basic_value()
            .basic()
            .expect("i32 call returns")
            .into_int_value())
    }
    fn call_ptr(
        &self,
        f: FunctionValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
        name: &str,
    ) -> LResult<PointerValue<'ctx>> {
        let margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|v| (*v).into()).collect();
        let call = self.builder.build_call(f, &margs, name)?;
        Ok(call
            .try_as_basic_value()
            .basic()
            .expect("ptr call returns")
            .into_pointer_value())
    }
    fn call_i64(
        &self,
        f: FunctionValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
        name: &str,
    ) -> LResult<IntValue<'ctx>> {
        let margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|v| (*v).into()).collect();
        let call = self.builder.build_call(f, &margs, name)?;
        Ok(call
            .try_as_basic_value()
            .basic()
            .expect("i64 call returns")
            .into_int_value())
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn fn_name(&self, kind: &str, idx: u32) -> String {
        format!("{}$func{}_{}", self.prefix(), idx, kind)
    }

    /// Declare/define every module-level symbol: raw imports (external
    /// declarations or in-module WASI implementations), trap-convention
    /// wrappers for imports, defined-function declarations, globals,
    /// memory/table state, segment storage. Bodies are filled later.
    fn setup(&mut self) -> LResult<()> {
        let p = self.prefix().to_string();
        // --- raw imports + trap wrappers ---
        let imports = self.info.imports.clone();
        for (i, imp) in imports.iter().enumerate() {
            let sig = self.sig_of(imp.type_idx)?.clone();
            if sig.params.iter().any(|t| *t == WTy::Unsupported)
                || sig.results.iter().any(|t| *t == WTy::Unsupported)
            {
                return type_err(
                    "lower",
                    format!(
                        "import {}.{} uses an unsupported type (v128/externref)",
                        imp.module, imp.name
                    ),
                );
            }
            if sig.results.len() > 1 {
                return type_err(
                    "lower",
                    format!(
                        "import {}.{} has {} results; raw multi-result imports are unsupported",
                        imp.module,
                        imp.name,
                        sig.results.len()
                    ),
                );
            }
            let raw_name = format!(
                "{}$import{}_{}${}",
                p,
                i,
                sanitize(&imp.module),
                sanitize(&imp.name)
            );
            let fty = self.plain_fn_type(&sig);
            // WASI subset: defined in-module below (generated in setup_wasi).
            let is_wasi = is_wasi_module(&imp.module);
            let is_wasi_p2 = imp.module.starts_with("wasi:");
            let raw = if is_wasi {
                if !WASI_SUBSET.contains(&imp.name.as_str()) {
                    return type_err(
                        "lower",
                        format!(
                            "wasi import {}.{} is not in the wasm-aot v1 subset ({} implemented)",
                            imp.module,
                            imp.name,
                            WASI_SUBSET.join(", ")
                        ),
                    );
                }
                self.hidden_fn(&raw_name, fty)
            } else if is_wasi_p2 {
                // WASI preview 2 component-world interface imports (used by
                // toolchains whose core modules are wrapped in components).
                // The core lowering is reachable; host interfaces outside the
                // WASI p1 subset are safe no-op/default stubs until used.
                self.hidden_fn(&raw_name, fty)
            } else if imp.module == "press" {
                // Fixed Guest ABI v1 import table. Bodies are generated in
                // `gen_guest_abi_thunks`; each thunk passes the guest memory
                // base to the `press_guest_*` runtime symbol from press_rt.
                let Some(spec) = guest_abi_import(&imp.name) else {
                    return type_err(
                        "lower",
                        format!(
                            "unknown guest ABI import press.{}: Guest ABI v1 provides {}",
                            imp.name,
                            guest_abi_names()
                        ),
                    );
                };
                if sig.params != spec.params || sig.results != spec.results {
                    return type_err(
                        "lower",
                        format!(
                            "guest ABI import press.{} has signature {}; Guest ABI v1 expects {} (stage: lower)",
                            imp.name,
                            fmt_sig(&sig.params, &sig.results),
                            fmt_sig(spec.params, spec.results)
                        ),
                    );
                }
                if !spec.ptrs.is_empty() && self.info.memories.is_empty() {
                    return type_err(
                        "lower",
                        format!(
                            "guest ABI import press.{} takes a guest memory pointer but module has no linear memory",
                            imp.name
                        ),
                    );
                }
                self.hidden_fn(&raw_name, fty)
            } else if imp.module.starts_with("press:") {
                // Capability modules have a fixed, versioned import table.
                // Unknown names still fail explicitly rather than silently
                // binding to an arbitrary host symbol.
                let Some(spec) = capability_import(&imp.module, &imp.name) else {
                    return type_err(
                        "lower",
                        format!(
                            "missing import {}.{}: host capability module `{}` is not provided by this build (stage: lower)",
                            imp.module, imp.name, imp.module
                        ),
                    );
                };
                if sig.params != spec.params || sig.results != spec.results {
                    return type_err(
                        "lower",
                        format!(
                            "capability import {}.{} has signature {}; expected {}",
                            imp.module,
                            imp.name,
                            fmt_sig(&sig.params, &sig.results),
                            fmt_sig(spec.params, spec.results)
                        ),
                    );
                }
                if !spec.ptrs.is_empty() && self.info.memories.is_empty() {
                    return type_err(
                        "lower",
                        format!(
                            "capability import {}.{} takes a guest memory pointer but module has no linear memory",
                            imp.module, imp.name
                        ),
                    );
                }
                self.hidden_fn(&raw_name, fty)
            } else if let Some(symbol) = self
                .opts
                .host_imports
                .get(&(imp.module.clone(), imp.name.clone()))
            {
                // Static runtime binding: the shared runtime object linked
                // with every WASM module provides this symbol.
                let existing = self.module.get_function(symbol);
                match existing {
                    Some(f) => f,
                    None => self.module.add_function(symbol, fty, None),
                }
            } else {
                return type_err(
                    "lower",
                    format!(
                        "missing import {}.{}: not a WASI call and no static runtime binding was declared (stage: lower)",
                        imp.module, imp.name
                    ),
                );
            };
            self.import_values.push(raw);
            // Trap-convention wrapper (also the func_ptrs table entry).
            let wty = self.trap_fn_type(&sig);
            let wrapper = self.hidden_fn(&format!("{}$wrap{}", p, i), wty);
            self.func_values.push(wrapper);
        }
        // --- defined functions (declarations; bodies in lower_bodies) ---
        let defined_sig_idxs: Vec<u32> = self.info.func_type_idxs.clone();
        for (j, type_idx) in defined_sig_idxs.iter().enumerate() {
            let sig = self.sig_of(*type_idx)?.clone();
            let ty = self.trap_fn_type(&sig);
            let idx = (self.import_values.len() + j) as u32;
            let f = self.hidden_fn(&self.fn_name("def", idx), ty);
            self.func_values.push(f);
        }
        // --- globals ---
        let globals = self.info.globals.clone();
        for (i, g) in globals.iter().enumerate() {
            let gv = self.hidden_state_global(
                llvm_ty(self.ctx, g.ty),
                &format!("{}${}", p, format!("global{i}")),
            );
            self.global_values.push(gv);
        }
        // --- memory state ---
        for (i, m) in self.info.memories.iter().enumerate() {
            let base = self.hidden_state_global(
                self.i8pt().into(),
                &format!("{}$mem{}_base", p, i),
            );
            let pages = self.hidden_state_global(
                self.i64t().into(),
                &format!("{}$mem{}_pages", p, i),
            );
            self.mem_bases.push(base);
            self.mem_pages.push(pages);
            self.mem_initials.push(m.initial);
            self.mem_maximums.push(m.maximum);
            self.mem_is64.push(m.memory64);
            self.mem_shared.push(m.shared);
            self.cached_mem_grows.push(None);
        }
        // --- table state ---
        for (i, t) in self.info.tables.iter().enumerate() {
            let cap = t.maximum.unwrap_or(t.initial) as i32;
            let ptr = self.hidden_state_global(self.i8pt().into(), &format!("{}$table{}_ptr", p, i));
            let size = self.hidden_state_global(self.i32t().into(), &format!("{}$table{}_size", p, i));
            let caps = self.hidden_state_global(self.i32t().into(), &format!("{}$table{}_cap", p, i));
            self.table_ptrs.push(ptr);
            self.table_sizes.push(size);
            self.table_caps.push(caps);
            let _ = cap;
        }
        // --- func index tables (populated by the init function) ---
        let nfuncs = self.func_values.len() as u32;
        let fptrs_ty = self.i8pt().array_type(nfuncs.max(1));
        self.func_ptrs = Some(self.hidden_state_global(fptrs_ty.into(), &format!("{}$func_ptrs", p)));
        let fsigs_ty = self.i32t().array_type(nfuncs.max(1));
        self.func_sigs = Some(self.hidden_state_global(fsigs_ty.into(), &format!("{}$func_sigs", p)));
        // --- segment storage ---
        for (i, seg) in self.info.elems.iter().enumerate() {
            let arr_ty = self.i32t().array_type(seg.items.len() as u32);
            let g = self.hidden_global(arr_ty.into(), &format!("{}$elem{}_data", p, i));
            let vals: Vec<IntValue<'ctx>> = seg
                .items
                .iter()
                .map(|it| {
                    self.i32t()
                        .const_int(it.map(|f| f as u64).unwrap_or(u32::MAX as u64), false)
                })
                .collect();
            if !vals.is_empty() {
                g.set_initializer(&self.i32t().const_array(&vals));
            }
            g.set_constant(true);
            let dropped =
                self.hidden_state_global(self.i8t().into(), &format!("{}$elem{}_dropped", p, i));
            self.elem_globals.push((g, dropped));
        }
        for (i, seg) in self.info.datas.iter().enumerate() {
            let arr_ty = self.i8t().array_type(seg.data.len() as u32);
            let g = self.hidden_global(arr_ty.into(), &format!("{}$data{}_bytes", p, i));
            if !seg.data.is_empty() {
                let vals: Vec<IntValue<'ctx>> = seg
                    .data
                    .iter()
                    .map(|b| self.i8t().const_int(*b as u64, false))
                    .collect();
                g.set_initializer(&self.i8t().const_array(&vals));
            }
            g.set_constant(true);
            let dropped =
                self.hidden_state_global(self.i8t().into(), &format!("{}$data{}_dropped", p, i));
            self.data_globals.push(g);
            self.data_dropped.push(dropped);
        }
        self.init_done = self.hidden_state_global(self.i8t().into(), &format!("{}$init_done", p));
        self.init_status = self.hidden_state_global(self.i32t().into(), &format!("{}$init_status", p));
        // GC safety object: type id -1 never matches a real type index.
        let gc_dummy = self.hidden_global(self.i32t().into(), &format!("{}$gc_dummy", p));
        gc_dummy.set_initializer(&self.i32t().const_int(u32::MAX as u64, false));
        gc_dummy.set_constant(true);
        self.gc_dummy = Some(gc_dummy);
        // Head of the thread-local linked list of live GC objects. Every
        // allocation stores its previous head at obj-16 and its mark bit at
        // obj-8; the object pointer itself still starts with the wasm GC
        // header (type id/len), so all object offsets are unchanged.
        let gc_head = self.hidden_state_global(self.i8pt().into(), &format!("{}$gc_head", p));
        self.gc_head = Some(gc_head);
        // WASI preopen directory (guest fd 3). The default path (the language
        // sandbox) is the initial content of a fixed-size mutable buffer. At
        // init, `PRESS_RHO_HOME` overrides it with `<PRESS_RHO_HOME>/<language>`,
        // so a lowered object does not depend on one store path and can be
        // shared in the shim cache.
        const PREOPEN_MAX: usize = 4096;
        let preopen_default = self
            .opts
            .preopen_dir
            .clone()
            .unwrap_or_else(|| ".".to_string());
        let default_bytes: Vec<u8> = preopen_default
            .bytes()
            .take(PREOPEN_MAX - 1)
            .collect();
        let default_len = default_bytes.len();
        let mut pp_bytes: Vec<IntValue<'ctx>> = default_bytes
            .iter()
            .chain(std::iter::once(&0))
            .map(|b| self.i8t().const_int(*b as u64, false))
            .collect();
        while pp_bytes.len() < PREOPEN_MAX {
            pp_bytes.push(self.i8t().const_int(0, false));
        }
        let pp_g = self.hidden_state_global(
            self.i8t().array_type(PREOPEN_MAX as u32).into(),
            &format!("{}_preopen_path", p),
        );
        pp_g.set_initializer(&self.i8t().const_array(&pp_bytes));
        self.preopen_path = Some(pp_g);
        let plen = self.hidden_state_global(self.i32t().into(), &format!("{}$preopen_len", p));
        plen.set_initializer(&self.i32t().const_int(default_len as u64, false));
        self.preopen_len = Some(plen);
        let pfd = self.hidden_state_global(self.i32t().into(), &format!("{}$preopen_fd", p));
        pfd.set_initializer(&self.i32t().const_int(u32::MAX as u64, false));
        self.preopen_fd = Some(pfd);
        let tag = self.hidden_state_global(self.i32t().into(), &format!("{}$exc_tag", p));
        tag.set_initializer(&self.i32t().const_int(u32::MAX as u64, false));
        self.exc_tag = tag;
        let payload = self.hidden_state_global(
            self.i64t().array_type(8).into(),
            &format!("{}$exc_payload", p),
        );
        self.exc_payload = payload;
        Ok(())
    }

    /// Per-funcidx canonical type id table (for func_sigs + call_indirect).
    fn func_sig_ids(&self) -> Vec<u32> {
        let ids = sig_ids(&self.info.types);
        let mut out = Vec::with_capacity(self.func_values.len());
        for imp in &self.info.imports {
            out.push(ids[imp.type_idx as usize]);
        }
        for t in &self.info.func_type_idxs {
            out.push(ids[*t as usize]);
        }
        out
    }
    fn func_type_idx_of(&self, funcidx: u32) -> LResult<u32> {
        let n_imp = self.info.imports.len() as u32;
        if funcidx < n_imp {
            Ok(self.info.imports[funcidx as usize].type_idx)
        } else {
            let j = (funcidx - n_imp) as usize;
            self.info.func_type_idxs.get(j).copied().ok_or_else(|| {
                LowerError::validate(format!("function index {funcidx} out of range"))
            })
        }
    }
    fn func_sig_of(&self, funcidx: u32) -> LResult<FuncSig> {
        let t = self.func_type_idx_of(funcidx)?;
        Ok(self.sig_of(t)?.clone())
    }
    fn type_id_of(&self, type_idx: u32) -> LResult<u32> {
        Ok(sig_ids(&self.info.types)[type_idx as usize])
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    /// Resolve a funcref index value to (fn ptr, sig id) via the module's
    /// func_ptrs/func_sigs arrays (pointer params). Safe for idx == -1.
    fn resolve_funcref(
        &self,
        func_ptrs: PointerValue<'ctx>,
        func_sigs: PointerValue<'ctx>,
        val_idx: IntValue<'ctx>,
    ) -> LResult<(BasicValueEnum<'ctx>, BasicValueEnum<'ctx>)> {
        if self.func_values.is_empty() {
            return Ok((
                self.i8pt().const_null().into(),
                self.i32t().const_int(u32::MAX as u64, false).into(),
            ));
        }
        let nonneg = self.builder.build_int_compare(
            IntPredicate::SGE,
            val_idx,
            self.i32t().const_int(0, false),
            "fr_nonneg",
        )?;
        let safe: BasicValueEnum<'ctx> = self.builder.build_select(
            nonneg,
            val_idx,
            self.i32t().const_int(0, false),
            "fr_safe",
        )?;
        let safe_i = safe.into_int_value();
        let p_off = self.builder.build_int_mul(
            self.builder
                .build_int_z_extend_or_bit_cast(safe_i, self.i64t(), "fri")?,
            self.i64t().const_int(8, false),
            "fr_poff",
        )?;
        let p_gep = unsafe {
            self.builder
                .build_gep(self.i8t(), func_ptrs, &[p_off.into()], "fr_pgep")
        }?;
        let loaded_p = self.builder.build_load(self.i8pt(), p_gep, "fr_p")?;
        let s_off = self.builder.build_int_mul(
            self.builder
                .build_int_z_extend_or_bit_cast(safe_i, self.i64t(), "fri2")?,
            self.i64t().const_int(4, false),
            "fr_soff",
        )?;
        let s_gep = unsafe {
            self.builder
                .build_gep(self.i8t(), func_sigs, &[s_off.into()], "fr_sgep")
        }?;
        let loaded_s = self.builder.build_load(self.i32t(), s_gep, "fr_s")?;
        let p: BasicValueEnum<'ctx> = self.builder.build_select(
            nonneg,
            loaded_p,
            BasicValueEnum::PointerValue(self.i8pt().const_null()),
            "fr_ptr",
        )?;
        let s: BasicValueEnum<'ctx> = self.builder.build_select(
            nonneg,
            loaded_s,
            BasicValueEnum::IntValue(self.i32t().const_int(u32::MAX as u64, false)),
            "fr_sig",
        )?;
        Ok((p, s))
    }

    /// Store one table entry {idx, sig, ptr} at position `pos`.
    fn store_entry(
        &self,
        entries: PointerValue<'ctx>,
        pos: IntValue<'ctx>,
        val_idx: IntValue<'ctx>,
        func_ptrs: PointerValue<'ctx>,
        func_sigs: PointerValue<'ctx>,
    ) -> LResult<()> {
        let (p, s) = self.resolve_funcref(func_ptrs, func_sigs, val_idx)?;
        let base = self.entry_ptr(entries, pos)?;
        let f0 = self
            .builder
            .build_struct_gep(self.entry_ty, base, 0, "e_idx")?;
        self.builder.build_store(f0, val_idx)?;
        let base2 = self.entry_ptr(entries, pos)?;
        let f1 = self
            .builder
            .build_struct_gep(self.entry_ty, base2, 1, "e_sig")?;
        self.builder.build_store(f1, s)?;
        let base3 = self.entry_ptr(entries, pos)?;
        let f2 = self
            .builder
            .build_struct_gep(self.entry_ty, base3, 2, "e_ptr")?;
        self.builder.build_store(f2, p)?;
        Ok(())
    }

    fn table_fill(&mut self) -> LResult<FunctionValue<'ctx>> {
        if let Some(f) = self.cached_table_fill {
            return Ok(f);
        }
        let f = self.create_table_fill_fn()?;
        self.cached_table_fill = Some(f);
        Ok(f)
    }
    fn table_init(&mut self) -> LResult<FunctionValue<'ctx>> {
        if let Some(f) = self.cached_table_init {
            return Ok(f);
        }
        let f = self.create_table_init_fn()?;
        self.cached_table_init = Some(f);
        Ok(f)
    }
    fn table_grow(&mut self) -> LResult<FunctionValue<'ctx>> {
        if let Some(f) = self.cached_table_grow {
            return Ok(f);
        }
        let f = self.create_table_grow_fn()?;
        self.cached_table_grow = Some(f);
        Ok(f)
    }
    fn mem_grow(&mut self, index: u32) -> LResult<FunctionValue<'ctx>> {
        let slot = index as usize;
        if let Some(f) = self.cached_mem_grows[slot] {
            return Ok(f);
        }
        let f = self.create_mem_grow_fn(index)?;
        self.cached_mem_grows[slot] = Some(f);
        Ok(f)
    }
    fn create_table_fill_fn(&mut self) -> LResult<FunctionValue<'ctx>> {
        let name = format!("{}$table_fill", self.prefix());
        let ty = self.ctx.void_type().fn_type(
            &[
                self.i8pt().into(),
                self.i32t().into(),
                self.i32t().into(),
                self.i32t().into(),
                self.i8pt().into(),
                self.i8pt().into(),
            ],
            false,
        );
        let f = self.hidden_fn(&name, ty);
        let entry = self.ctx.append_basic_block(f, "entry");
        let header = self.ctx.append_basic_block(f, "loop");
        let body = self.ctx.append_basic_block(f, "body");
        let exit = self.ctx.append_basic_block(f, "exit");
        let params = f.get_params();
        let start = params[1].into_int_value();
        let count = params[2].into_int_value();
        self.builder.position_at_end(entry);
        let end = self.builder.build_int_add(start, count, "end")?;
        self.builder.build_unconditional_branch(header)?;
        self.builder.position_at_end(header);
        let phi = self.builder.build_phi(self.i32t(), "i")?;
        phi.add_incoming(&[(&start, entry)]);
        let cond = self.builder.build_int_compare(
            IntPredicate::ULT,
            phi.as_basic_value().into_int_value(),
            end,
            "more",
        )?;
        self.builder.build_conditional_branch(cond, body, exit)?;
        self.builder.position_at_end(body);
        let p = f.get_params();
        let entries = p[0].into_pointer_value();
        let val = p[3].into_int_value();
        let fptrs = p[4].into_pointer_value();
        let fsigs = p[5].into_pointer_value();
        let i = phi.as_basic_value().into_int_value();
        self.store_entry(entries, i, val, fptrs, fsigs)?;
        let inext = self
            .builder
            .build_int_add(i, self.i32t().const_int(1, false), "inext")?;
        self.builder.build_unconditional_branch(header)?;
        phi.add_incoming(&[(&inext, body)]);
        self.builder.position_at_end(exit);
        self.builder.build_return(None)?;
        Ok(f)
    }

    fn create_table_init_fn(&mut self) -> LResult<FunctionValue<'ctx>> {
        let name = format!("{}$table_init_from_seg", self.prefix());
        let ty = self.ctx.void_type().fn_type(
            &[
                self.i8pt().into(),
                self.i32t().into(),
                self.i8pt().into(),
                self.i32t().into(),
                self.i32t().into(),
                self.i8pt().into(),
                self.i8pt().into(),
            ],
            false,
        );
        let f = self.hidden_fn(&name, ty);
        let entry = self.ctx.append_basic_block(f, "entry");
        let header = self.ctx.append_basic_block(f, "loop");
        let body = self.ctx.append_basic_block(f, "body");
        let exit = self.ctx.append_basic_block(f, "exit");
        let p0 = f.get_params();
        let entries = p0[0].into_pointer_value();
        let dst = p0[1].into_int_value();
        let seg_ptr = p0[2].into_pointer_value();
        let src = p0[3].into_int_value();
        let count = p0[4].into_int_value();
        let fptrs = p0[5].into_pointer_value();
        let fsigs = p0[6].into_pointer_value();
        self.builder.position_at_end(entry);
        self.builder.build_unconditional_branch(header)?;
        self.builder.position_at_end(header);
        let phi = self.builder.build_phi(self.i32t(), "k")?;
        phi.add_incoming(&[(&self.i32t().const_int(0, false), entry)]);
        let cond = self.builder.build_int_compare(
            IntPredicate::ULT,
            phi.as_basic_value().into_int_value(),
            count,
            "more",
        )?;
        self.builder.build_conditional_branch(cond, body, exit)?;
        self.builder.position_at_end(body);
        let k = phi.as_basic_value().into_int_value();
        let src_i = self.builder.build_int_add(src, k, "src_i")?;
        let seg_elem = unsafe {
            self.builder.build_gep(
                self.i32t(),
                seg_ptr,
                &[self
                    .builder
                    .build_int_z_extend_or_bit_cast(src_i, self.i64t(), "s64")?
                    .into()],
                "seg_elem",
            )
        }?;
        let val_idx = self
            .builder
            .build_load(self.i32t(), seg_elem, "seg_val")?
            .into_int_value();
        let dst_i = self.builder.build_int_add(dst, k, "dst_i")?;
        self.store_entry(entries, dst_i, val_idx, fptrs, fsigs)?;
        let knext = self
            .builder
            .build_int_add(k, self.i32t().const_int(1, false), "knext")?;
        self.builder.build_unconditional_branch(header)?;
        phi.add_incoming(&[(&knext, body)]);
        self.builder.position_at_end(exit);
        self.builder.build_return(None)?;
        Ok(f)
    }

    fn create_table_grow_fn(&mut self) -> LResult<FunctionValue<'ctx>> {
        // Fill helper must exist before we start emitting the grow body:
        // generating a function repositions the shared builder.
        let fill_fn = self.table_fill()?;
        let name = format!("{}$table_grow", self.prefix());
        let ty = self.i32t().fn_type(
            &[
                self.i8pt().into(),
                self.i8pt().into(),
                self.i8pt().into(),
                self.i64t().into(),
                self.i32t().into(),
                self.i32t().into(),
                self.i8pt().into(),
                self.i8pt().into(),
            ],
            false,
        );
        let f = self.hidden_fn(&name, ty);
        let entry = self.ctx.append_basic_block(f, "entry");
        let fail = self.ctx.append_basic_block(f, "fail");
        let cont = self.ctx.append_basic_block(f, "cont");
        let grow = self.ctx.append_basic_block(f, "grow");
        let exit = self.ctx.append_basic_block(f, "exit");
        self.builder.position_at_end(exit);
        let result_phi = self.builder.build_phi(self.i32t(), "result")?;
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let entries_g = p[0].into_pointer_value();
        let size_g = p[1].into_pointer_value();
        let cap_g = p[2].into_pointer_value();
        let maximum = p[3].into_int_value();
        let delta = p[4].into_int_value();
        let val = p[5].into_int_value();
        let fptrs = p[6].into_pointer_value();
        let fsigs = p[7].into_pointer_value();
        let old = self
            .builder
            .build_load(self.i32t(), size_g, "old")?
            .into_int_value();
        let delta64 = self
            .builder
            .build_int_z_extend_or_bit_cast(delta, self.i64t(), "d64")?;
        let old64 = self
            .builder
            .build_int_z_extend_or_bit_cast(old, self.i64t(), "o64")?;
        let new64 = self.builder.build_int_add(old64, delta64, "new64")?;
        let is_zero = self.builder.build_int_compare(
            IntPredicate::EQ,
            delta,
            self.i32t().const_int(0, false),
            "dz",
        )?;
        self.builder.build_conditional_branch(is_zero, exit, cont)?;
        result_phi.add_incoming(&[(&old, entry)]);
        self.builder.position_at_end(fail);
        result_phi.add_incoming(&[(&self.i32t().const_int(u32::MAX as u64, false), fail)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(cont);
        let has_max = self.builder.build_int_compare(
            IntPredicate::SGE,
            maximum,
            self.i64t().const_int(0, false),
            "hm",
        )?;
        let over = self
            .builder
            .build_int_compare(IntPredicate::UGT, new64, maximum, "over")?;
        let too_big = self.builder.build_and(has_max, over, "toobig")?;
        self.builder.build_conditional_branch(too_big, fail, grow)?;
        self.builder.position_at_end(grow);
        let cap = self
            .builder
            .build_load(self.i32t(), cap_g, "cap")?
            .into_int_value();
        let cap64 = self
            .builder
            .build_int_z_extend_or_bit_cast(cap, self.i64t(), "cap64")?;
        let need = self
            .builder
            .build_int_compare(IntPredicate::UGT, new64, cap64, "need")?;
        let realloc_bb = self.ctx.append_basic_block(f, "realloc");
        let fill_bb = self.ctx.append_basic_block(f, "fill");
        let done_bb = self.ctx.append_basic_block(f, "done");
        self.builder
            .build_conditional_branch(need, realloc_bb, fill_bb)?;
        self.builder.position_at_end(realloc_bb);
        let entries_old = self
            .builder
            .build_load(self.i8pt(), entries_g, "entries_old")?
            .into_pointer_value();
        let sixteen = self.i64t().const_int(16, false);
        let bytes = self.builder.build_int_mul(new64, sixteen, "bytes")?;
        let realloc_fn = self.libc("realloc")?;
        let new_entries =
            self.call_ptr(realloc_fn, &[entries_old.into(), bytes.into()], "realloc")?;
        let is_null = self
            .builder
            .build_ptr_to_int(new_entries, self.i64t(), "np")?;
        let is_null = self.builder.build_int_compare(
            IntPredicate::EQ,
            is_null,
            self.i64t().const_int(0, false),
            "null",
        )?;
        let realloc_ok = self.ctx.append_basic_block(f, "realloc_ok");
        self.builder
            .build_conditional_branch(is_null, fail, realloc_ok)?;
        self.builder.position_at_end(realloc_ok);
        self.builder.build_store(entries_g, new_entries)?;
        let new_cap32 = self
            .builder
            .build_int_truncate(new64, self.i32t(), "newcap")?;
        self.builder.build_store(cap_g, new_cap32)?;
        self.builder.build_unconditional_branch(fill_bb)?;
        self.builder.position_at_end(fill_bb);
        let entries_now = self
            .builder
            .build_load(self.i8pt(), entries_g, "entries_now")?
            .into_pointer_value();
        self.builder.build_call(
            fill_fn,
            &[
                entries_now.into(),
                old.into(),
                delta.into(),
                val.into(),
                fptrs.into(),
                fsigs.into(),
            ],
            "fill",
        )?;
        self.builder.build_unconditional_branch(done_bb)?;
        self.builder.position_at_end(done_bb);
        let new32 = self
            .builder
            .build_int_truncate(new64, self.i32t(), "new32")?;
        self.builder.build_store(size_g, new32)?;
        self.builder.build_unconditional_branch(exit)?;
        result_phi.add_incoming(&[(&old, done_bb)]);
        self.builder.position_at_end(exit);
        self.builder
            .build_return(Some(&result_phi.as_basic_value().into_int_value()))?;
        Ok(f)
    }

    fn create_mem_grow_fn(&mut self, index: u32) -> LResult<FunctionValue<'ctx>> {
        let name = format!("{}$mem{}_grow", self.prefix(), index);
        let ty = self.i64t().fn_type(&[self.i64t().into()], false);
        let f = self.hidden_fn(&name, ty);
        let entry = self.ctx.append_basic_block(f, "entry");
        let fail = self.ctx.append_basic_block(f, "fail");
        let check_max = self.ctx.append_basic_block(f, "check_max");
        let do_grow = self.ctx.append_basic_block(f, "do_grow");
        let done = self.ctx.append_basic_block(f, "done");
        let exit = self.ctx.append_basic_block(f, "exit");
        self.builder.position_at_end(exit);
        let phi = self.builder.build_phi(self.i64t(), "result")?;
        self.builder.position_at_end(entry);
        let delta = f.get_params()[0].into_int_value();
        let pages_g = self.mem_pages[index as usize];
        let base_g = self.mem_bases[index as usize];
        let old64 = self.load_global_i64(pages_g)?;
        let old = old64;
        let delta64 = delta;
        let new64 = self.builder.build_int_add(old64, delta64, "new64")?;
        let is_zero = self.builder.build_int_compare(
            IntPredicate::EQ,
            delta64,
            self.i64t().const_int(0, false),
            "dz",
        )?;
        self.builder
            .build_conditional_branch(is_zero, done, check_max)?;
        phi.add_incoming(&[(&old, done)]);
        self.builder.position_at_end(fail);
        phi.add_incoming(&[(&self.i64t().const_int(u64::MAX, false), fail)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(check_max);
        let max_pages = self.mem_maximums[index as usize].unwrap_or_else(|| {
            if self.mem_is64(index) {
                1u64 << 48
            } else {
                65536
            }
        });
        let over = self.builder.build_int_compare(
            IntPredicate::UGT,
            new64,
            self.i64t().const_int(max_pages, false),
            "over",
        )?;
        self.builder.build_conditional_branch(over, fail, do_grow)?;
        self.builder.position_at_end(do_grow);
        let base = self.load_global_ptr(base_g)?;
        let page_bytes = self.i64t().const_int(PAGE as u64, false);
        let off = self.builder.build_int_mul(old64, page_bytes, "off")?;
        let dst = unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[off.into()], "dst")
        }?;
        let len = self.builder.build_int_mul(delta64, page_bytes, "len")?;
        let mprotect = self.libc("mprotect")?;
        let rc = self.call_i32(
            mprotect,
            &[
                dst.into(),
                len.into(),
                self.i32t().const_int(3, false).into(),
            ],
            "mprotect",
        )?;
        let failed = self.builder.build_int_compare(
            IntPredicate::NE,
            rc,
            self.i32t().const_int(0, false),
            "failed",
        )?;
        self.builder.build_conditional_branch(failed, fail, done)?;
        self.builder.position_at_end(done);
        // `done` has preds entry (dz) and do_grow; both return old count.
        self.builder
            .build_store(pages_g.as_pointer_value(), new64)?;
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(exit);
        self.builder
            .build_return(Some(&phi.as_basic_value().into_int_value()))?;
        Ok(f)
    }
    fn const_value(&self, v: &ConstVal, ty: WTy) -> LResult<BasicValueEnum<'ctx>> {
        Ok(match (v, ty) {
            (ConstVal::I32(x), WTy::I32) => self.i32t().const_int(*x as u32 as u64, false).into(),
            (ConstVal::I64(x), WTy::I64) => self.i64t().const_int(*x as u64, false).into(),
            (ConstVal::F32(bits), WTy::F32) => {
                let i = self.i32t().const_int(*bits as u64, false);
                self.builder
                    .build_bit_cast(i, self.ctx.f32_type(), "f32c")?
            }
            (ConstVal::F64(bits), WTy::F64) => {
                let i = self.i64t().const_int(*bits, false);
                self.builder
                    .build_bit_cast(i, self.ctx.f64_type(), "f64c")?
            }
            (ConstVal::V128(bytes), WTy::V128) => {
                let lanes: Vec<IntValue<'ctx>> = (0..4)
                    .map(|i| {
                        let w = u32::from_le_bytes([
                            bytes[i * 4],
                            bytes[i * 4 + 1],
                            bytes[i * 4 + 2],
                            bytes[i * 4 + 3],
                        ]);
                        self.i32t().const_int(w as u64, false)
                    })
                    .collect();
                VectorType::const_vector(&lanes).into()
            }
            (ConstVal::FuncRef(Some(f)), WTy::FuncRef) => {
                self.i32t().const_int(*f as u64, false).into()
            }
            (ConstVal::FuncRef(None), WTy::FuncRef) => {
                self.i32t().const_int(u32::MAX as u64, false).into()
            }
            (ConstVal::FuncRef(None), WTy::GcRef) => self.i8pt().const_null().into(),
            (ConstVal::ExnRefNull, WTy::ExnRef | WTy::GcRef) => {
                self.i8pt().const_null().into()
            }
            _ => {
                return type_err(
                    "validate",
                    "constant value does not match the declared type",
                )
            }
        })
    }

    /// Resolve the preopen path at runtime. When `PRESS_RHO_HOME` is set and
    /// the result fits in the preopen buffer, use `<PRESS_RHO_HOME>/<lang>`;
    /// otherwise keep the baked default path. This keeps the lowered object
    /// independent of the store path it was built with.
    fn resolve_preopen_env(
        &mut self,
        f: FunctionValue<'ctx>,
        path_g: GlobalValue<'ctx>,
    ) -> LResult<()> {
        let p = self.prefix().to_string();
        let pp_addr = self.builder.build_pointer_cast(
            path_g.as_pointer_value(),
            self.i8pt(),
            "pp_env_buf",
        )?;
        let key = self
            .builder
            .build_global_string_ptr("PRESS_RHO_HOME", &format!("{p}_rho_home_key"))?
            .as_pointer_value();
        let suffix = format!("/{}", self.opts.language);
        let suffix_len = suffix.len() as u64;
        let suffix_ptr = self
            .builder
            .build_global_string_ptr(&suffix, &format!("{p}_rho_lang_suffix"))?
            .as_pointer_value();
        let getenv = self.libc("getenv")?;
        let home = self.call_ptr(getenv, &[key.into()], "rho_home")?;
        let check_bb = self.ctx.append_basic_block(f, "preopen_env_check");
        let copy_bb = self.ctx.append_basic_block(f, "preopen_env_copy");
        let done_bb = self.ctx.append_basic_block(f, "preopen_env_done");
        let is_null = self.builder.build_is_null(home, "rho_home_null")?;
        self.builder.build_conditional_branch(is_null, done_bb, check_bb)?;
        self.builder.position_at_end(check_bb);
        let strlen = self.libc("strlen")?;
        let home_len = self.call_i64(strlen, &[home.into()], "rho_home_len")?;
        let total = self.builder.build_int_add(
            home_len,
            self.i64t().const_int(suffix_len, false),
            "pp_total",
        )?;
        let fits = self.builder.build_int_compare(
            IntPredicate::ULT,
            total,
            self.i64t().const_int(4096, false),
            "pp_fits",
        )?;
        let first = self
            .builder
            .build_load(self.i8t(), home, "rho_home_first")?
            .into_int_value();
        let non_empty = self.builder.build_int_compare(
            IntPredicate::NE,
            first,
            self.i8t().const_int(0, false),
            "rho_home_set",
        )?;
        let ok = self.builder.build_and(fits, non_empty, "pp_env_ok")?;
        self.builder.build_conditional_branch(ok, copy_bb, done_bb)?;
        self.builder.position_at_end(copy_bb);
        if let Some(len_g) = self.preopen_len {
            let total32 = self.builder.build_int_truncate(total, self.i32t(), "pp_len32")?;
            self.store_global(len_g, total32.into())?;
        }
        let memcpy = self.libc("memcpy")?;
        let _ = self.call_ptr(
            memcpy,
            &[pp_addr.into(), home.into(), home_len.into()],
            "pp_copy_home",
        )?;
        let pp_int = self.builder.build_ptr_to_int(pp_addr, self.i64t(), "pp_int")?;
        let dst_int = self.builder.build_int_add(pp_int, home_len, "pp_dst_int")?;
        let dst = self.builder.build_int_to_ptr(dst_int, self.i8pt(), "pp_dst")?;
        let _ = self.call_ptr(
            memcpy,
            &[
                dst.into(),
                suffix_ptr.into(),
                self.i64t().const_int(suffix_len + 1, false).into(),
            ],
            "pp_copy_lang",
        )?;
        self.builder.build_unconditional_branch(done_bb)?;
        self.builder.position_at_end(done_bb);
        Ok(())
    }

    /// The `prefix$init` instantiation function: mmap/commit memory,
    /// populate func tables, allocate+fill tables, initialize globals,
    /// apply active segments, run start. Returns 0 or 1 (trap in
    /// instantiation). Idempotent: later calls return the stored status.
    fn gen_init(&mut self) -> LResult<FunctionValue<'ctx>> {
        let name = format!("{}$init", self.prefix());
        let ty = self.i32t().fn_type(&[], false);
        let f = self.hidden_fn(&name, ty);
        let entry = self.ctx.append_basic_block(f, "entry");
        let fail = self.ctx.append_basic_block(f, "fail");
        let ret_done = self.ctx.append_basic_block(f, "ret_done");
        let mut cur;
        let mut n = 0usize;
        macro_rules! next_bb {
            () => {{
                n += 1;
                self.ctx.append_basic_block(f, &format!("init{n}"))
            }};
        }
        self.builder.position_at_end(entry);
        let init_trap_ptr = self.builder.build_alloca(self.i32t(), "init_trap")?;
        let done_flag = self.load_global_i8(self.init_done)?;
        let already = self.builder.build_int_compare(
            IntPredicate::NE,
            done_flag,
            self.i8t().const_int(0, false),
            "already",
        )?;
        self.builder.build_conditional_branch(already, ret_done, {
            let bb = self.ctx.append_basic_block(f, "init_body");
            cur = bb;
            bb
        });
        self.builder.position_at_end(cur);
        // 1. memory reservation + commit (one mapping per memory)
        for mem_i in 0..self.info.memories.len() {
            let reserve = self.mem_maximums[mem_i]
                .and_then(|m| m.checked_mul(PAGE))
                .unwrap_or(1u64 << 32);
            let mmap = self.libc("mmap")?;
            // Shared memories use MAP_SHARED|MAP_ANONYMOUS so host threads
            // share the mapping; private memories keep MAP_PRIVATE.
            let map_flags = if self.mem_shared.get(mem_i).copied().unwrap_or(false) {
                0x21
            } else {
                0x22
            };
            let base = self.call_ptr(
                mmap,
                &[
                    self.i8pt().const_null().into(),
                    self.i64t().const_int(reserve, false).into(),
                    self.i32t().const_int(0, false).into(), // PROT_NONE
                    self.i32t().const_int(map_flags, false).into(), // MAP_SHARED/PRIVATE|MAP_ANONYMOUS
                    self.i32t().const_int(u32::MAX as u64, false).into(), // -1
                    self.i64t().const_int(0, false).into(),
                ],
                "mmap",
            )?;
            let base_int = self
                .builder
                .build_ptr_to_int(base, self.i64t(), "base_int")?;
            let map_failed = self.builder.build_int_compare(
                IntPredicate::EQ,
                base_int,
                self.i64t().const_int(u64::MAX, false),
                "map_failed",
            )?;
            let commit_bb = self.ctx.append_basic_block(f, "commit");
            self.builder
                .build_conditional_branch(map_failed, fail, commit_bb)?;
            self.builder.position_at_end(commit_bb);
            cur = commit_bb;
            let initial = self.mem_initials[mem_i];
            if initial > 0 {
                let mprotect = self.libc("mprotect")?;
                let rc = self.call_i32(
                    mprotect,
                    &[
                        base.into(),
                        self.i64t().const_int(initial * PAGE, false).into(),
                        self.i32t().const_int(3, false).into(),
                    ],
                    "mprotect_init",
                )?;
                let bad = self.builder.build_int_compare(
                    IntPredicate::NE,
                    rc,
                    self.i32t().const_int(0, false),
                    "commit_bad",
                )?;
                let nb = next_bb!();
                self.builder.build_conditional_branch(bad, fail, nb)?;
                cur = nb;
                self.builder.position_at_end(cur);
            }
            self.store_global(self.mem_bases[mem_i], base.into())?;
            self.store_global(
                self.mem_pages[mem_i],
                self.i64t().const_int(initial, false).into(),
            )?;
        }
        // 1b. WASI preopen directory (host fd; guest sees it as fd 3)
        let needs_preopen = self
            .info
            .imports
            .iter()
            .any(|imp| is_wasi_module(&imp.module) && wasi_needs_preopen(&imp.name));
        if needs_preopen {
            if let (Some(path_g), Some(fd_g)) = (self.preopen_path, self.preopen_fd) {
            self.resolve_preopen_env(f, path_g)?;
            let path_ptr = self
                .builder
                .build_pointer_cast(path_g.as_pointer_value(), self.i8pt(), "pp")?;
            let open_fn = self.libc("open")?;
            let rc = self.call_i32(
                open_fn,
                &[
                    path_ptr.into(),
                    self.i32t().const_int(0x9_0000, false).into(), // O_RDONLY|O_DIRECTORY|O_CLOEXEC
                    self.i32t().const_int(0, false).into(),
                ],
                "preopen_open",
            )?;
            let ok = self.builder.build_int_compare(
                IntPredicate::SGE,
                rc,
                self.i32t().const_int(0, false),
                "pp_ok",
            )?;
            let sel = self.builder.build_select(
                ok,
                rc,
                self.i32t().const_int(u32::MAX as u64, false),
                "pp_fd",
            )?;
            self.store_global(fd_g, sel.into())?;
            }
        }
        // 2. func_ptrs / func_sigs
        {
            let sig_ids = self.func_sig_ids();
            let fptrs_g = self.func_ptrs.unwrap();
            let fsigs_g = self.func_sigs.unwrap();
            let n_funcs = self.func_values.len() as u32;
            let fptrs_arr = self.i8pt().array_type(n_funcs.max(1));
            let fsigs_arr = self.i32t().array_type(n_funcs.max(1));
            for (idx, fv) in self.func_values.iter().enumerate() {
                let dst = unsafe {
                    self.builder.build_gep(
                        fptrs_arr,
                        fptrs_g.as_pointer_value(),
                        &[
                            self.i32t().const_int(0, false).into(),
                            self.i32t().const_int(idx as u64, false).into(),
                        ],
                        "fp_dst",
                    )
                }?;
                self.builder
                    .build_store(dst, fv.as_global_value().as_pointer_value())?;
                let dts = unsafe {
                    self.builder.build_gep(
                        fsigs_arr,
                        fsigs_g.as_pointer_value(),
                        &[
                            self.i32t().const_int(0, false).into(),
                            self.i32t().const_int(idx as u64, false).into(),
                        ],
                        "fs_dst",
                    )
                }?;
                self.builder
                    .build_store(dts, self.i32t().const_int(sig_ids[idx] as u64, false))?;
            }
        }
        // 3. tables
        if !self.info.tables.is_empty() {
            let fill_fn = self.table_fill()?;
            for (i, t) in self.info.tables.clone().iter().enumerate() {
                let cap = t.maximum.unwrap_or(t.initial);
                let bytes = cap.max(1) * 16;
                let malloc = self.libc("malloc")?;
                let entries = self.call_ptr(
                    malloc,
                    &[self.i64t().const_int(bytes, false).into()],
                    "table_alloc",
                )?;
                let entries_int = self
                    .builder
                    .build_ptr_to_int(entries, self.i64t(), "te_int")?;
                let is_null = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    entries_int,
                    self.i64t().const_int(0, false),
                    "te_null",
                )?;
                let nb = next_bb!();
                self.builder.build_conditional_branch(is_null, fail, nb)?;
                cur = nb;
                self.builder.position_at_end(cur);
                self.store_global(self.table_ptrs[i], entries.into())?;
                self.store_global(
                    self.table_sizes[i],
                    self.i32t().const_int(t.initial, false).into(),
                )?;
                self.store_global(self.table_caps[i], self.i32t().const_int(cap, false).into())?;
                let init_idx = match t.init_val {
                    ConstVal::FuncRef(Some(x)) => x as u32,
                    _ => u32::MAX,
                };
                if t.initial > 0 {
                    self.builder.build_call(
                        fill_fn,
                        &[
                            entries.into(),
                            self.i32t().const_int(0, false).into(),
                            self.i32t().const_int(t.initial, false).into(),
                            self.i32t().const_int(init_idx as u64, false).into(),
                            self.func_ptrs.unwrap().as_pointer_value().into(),
                            self.func_sigs.unwrap().as_pointer_value().into(),
                        ],
                        "table_fill_init",
                    )?;
                }
            }
        }
        // 4. globals
        let globals = self.info.globals.clone();
        for (i, g) in globals.iter().enumerate() {
            let gv = self.global_values[i];
            match &g.init {
                GlobalInit::Const(cv) => {
                    let v = self.const_value(cv, g.ty)?;
                    self.builder.build_store(gv.as_pointer_value(), v)?;
                }
                GlobalInit::Deferred(ops) => {
                    // GC constant expressions allocate objects and may read
                    // earlier globals; evaluate them once during init.
                    let cur_bb = self.builder.get_insert_block().unwrap();
                    let mut st = FnState {
                        func: f,
                        stack: Vec::new(),
                        frames: Vec::new(),
                        locals: Vec::new(),
                        locals_tys: Vec::new(),
                        trap_ptr: init_trap_ptr,
                        results_ptr: self.i8pt().const_null(),
                        prop_bb: fail,
                        cur_bb,
                        terminated: false,
                        dead_until: None,
                        block_seq: 0,
                    };
                    for op in ops {
                        self.lower_op(&mut st, op.clone())?;
                    }
                    let val = st.stack.pop().ok_or_else(|| {
                        LowerError::lower(format!("global {i} initializer produced no value"))
                    })?;
                    self.builder.position_at_end(st.cur_bb);
                    self.builder.build_store(gv.as_pointer_value(), val)?;
                    cur = st.cur_bb;
                }
            }
        }
        // 5. active element segments
        if !self.info.elems.is_empty() {
            let init_fn_seg = self.table_init()?;
            // table_init() emits its helper body when it is not cached yet;
            // restore the init builder position before continuing.
            self.builder.position_at_end(cur);
            for (i, seg) in self.info.elems.clone().iter().enumerate() {
                if let ElemKind::Active { table, offset } = seg.kind {
                    let size = self.load_global_i32(self.table_sizes[table as usize])?;
                    let size64 =
                        self.builder
                            .build_int_z_extend_or_bit_cast(size, self.i64t(), "tsize")?;
                    let off64 = self.i64t().const_int(offset as u32 as u64, false);
                    let end = self.builder.build_int_add(
                        off64,
                        self.i64t().const_int(seg.items.len() as u64, false),
                        "eend",
                    )?;
                    let bad =
                        self.builder
                            .build_int_compare(IntPredicate::UGT, end, size64, "ebad")?;
                    let nb = next_bb!();
                    self.builder.build_conditional_branch(bad, fail, nb)?;
                    cur = nb;
                    self.builder.position_at_end(cur);
                    let entries = self.load_global_ptr(self.table_ptrs[table as usize])?;
                    if !seg.items.is_empty() {
                        self.builder.build_call(
                            init_fn_seg,
                            &[
                                entries.into(),
                                self.i32t().const_int(offset as u32 as u64, false).into(),
                                self.elem_globals[i].0.as_pointer_value().into(),
                                self.i32t().const_int(0, false).into(),
                                self.i32t().const_int(seg.items.len() as u64, false).into(),
                                self.func_ptrs.unwrap().as_pointer_value().into(),
                                self.func_sigs.unwrap().as_pointer_value().into(),
                            ],
                            "elem_apply",
                        )?;
                    }
                }
            }
        }
        // 6. active data segments
        if !self.info.datas.is_empty() {
            for (i, seg) in self.info.datas.clone().iter().enumerate() {
                if let Some(offset) = seg.active_offset {
                    let mem_i = seg.active_memory as usize;
                    let limit = if mem_i < self.mem_pages.len() {
                        let pages = self.load_global_i64(self.mem_pages[mem_i])?;
                        self.builder.build_int_mul(
                            pages,
                            self.i64t().const_int(PAGE, false),
                            "limit",
                        )?
                    } else {
                        self.i64t().const_int(0, false)
                    };
                    let off64 = self.i64t().const_int(offset as u64, false);
                    let end = self.builder.build_int_add(
                        off64,
                        self.i64t().const_int(seg.data.len() as u64, false),
                        "dend",
                    )?;
                    let bad =
                        self.builder
                            .build_int_compare(IntPredicate::UGT, end, limit, "dbad")?;
                    let nb = next_bb!();
                    self.builder.build_conditional_branch(bad, fail, nb)?;
                    cur = nb;
                    self.builder.position_at_end(cur);
                    if !seg.data.is_empty() {
                        let base = if mem_i < self.mem_bases.len() {
                            self.load_global_ptr(self.mem_bases[mem_i])?
                        } else {
                            self.i8pt().const_null()
                        };
                        let dst = unsafe {
                            self.builder
                                .build_gep(self.i8t(), base, &[off64.into()], "data_dst")
                        }?;
                        let memcpy = self.libc("memcpy")?;
                        self.call_ptr(
                            memcpy,
                            &[
                                dst.into(),
                                self.data_globals[i].as_pointer_value().into(),
                                self.i64t().const_int(seg.data.len() as u64, false).into(),
                            ],
                            "data_apply",
                        )?;
                    }
                }
            }
        }
        // 7. start function
        if let Some(start) = self.info.start {
            let trap_cell = self.builder.build_alloca(self.i32t(), "start_trap")?;
            self.builder
                .build_store(trap_cell, self.i32t().const_int(0, false))?;
            let fv = self.func_values[start as usize];
            self.builder.build_call(
                fv,
                &[trap_cell.into(), self.i8pt().const_null().into()],
                "start_call",
            )?;
            let flag = self
                .builder
                .build_load(self.i32t(), trap_cell, "start_flag")?
                .into_int_value();
            let trapped = self.builder.build_int_compare(
                IntPredicate::NE,
                flag,
                self.i32t().const_int(0, false),
                "start_trapped",
            )?;
            let nb = next_bb!();
            self.builder.build_conditional_branch(trapped, fail, nb)?;
            cur = nb;
            self.builder.position_at_end(cur);
        }
        // 7b. WASI reactor initialization. Modules built with the reactor ABI
        // (for example Go's `-buildmode=c-shared` wasip1 modules) export
        // `_initialize` instead of having a start section. Call it once so
        // the reactor runtime is initialized before any member entry runs.
        if self.info.start.is_none() {
            let reactor = self
                .info
                .exports
                .iter()
                .find(|(name, kind, _)| {
                    name == "_initialize"
                        && matches!(
                            kind,
                            wasmparser::ExternalKind::Func
                                | wasmparser::ExternalKind::FuncExact
                        )
                })
                .map(|(_, _, idx)| *idx);
            if let Some(idx) = reactor {
                let trap_cell = self.builder.build_alloca(self.i32t(), "reactor_trap")?;
                self.builder
                    .build_store(trap_cell, self.i32t().const_int(0, false))?;
                let fv = self.func_values[idx as usize];
                self.builder.build_call(
                    fv,
                    &[trap_cell.into(), self.i8pt().const_null().into()],
                    "reactor_init_call",
                )?;
                let flag = self
                    .builder
                    .build_load(self.i32t(), trap_cell, "reactor_flag")?
                    .into_int_value();
                let trapped = self.builder.build_int_compare(
                    IntPredicate::NE,
                    flag,
                    self.i32t().const_int(0, false),
                    "reactor_trapped",
                )?;
                let nb = next_bb!();
                self.builder.build_conditional_branch(trapped, fail, nb)?;
                cur = nb;
                self.builder.position_at_end(cur);
            }
        }
        // 8. success
        self.store_global(self.init_status, self.i32t().const_int(0, false).into())?;
        self.builder.build_store(
            self.init_done.as_pointer_value(),
            self.i8t().const_int(1, false),
        )?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(fail);
        self.builder.build_store(
            self.init_status.as_pointer_value(),
            self.i32t().const_int(1, false),
        )?;
        self.builder.build_store(
            self.init_done.as_pointer_value(),
            self.i8t().const_int(1, false),
        )?;
        self.builder
            .build_return(Some(&self.i32t().const_int(1, false)))?;
        self.builder.position_at_end(ret_done);
        let st = self.load_global_i32(self.init_status)?;
        self.builder.build_return(Some(&st))?;
        Ok(f)
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn mem_is64(&self, mem: u32) -> bool {
        self.mem_is64.get(mem as usize).copied().unwrap_or(false)
    }
    fn mem_addr_ty(&self, mem: u32) -> WTy {
        if self.mem_is64(mem) {
            WTy::I64
        } else {
            WTy::I32
        }
    }
    fn mem_addr_pop(&mut self, st: &mut FnState<'ctx>, mem: u32) -> IntValue<'ctx> {
        let ty = self.mem_addr_ty(mem);
        as_int(self.pop_ty(st, ty))
    }
    fn mem_base_val_idx(&self, mem: u32) -> LResult<BasicValueEnum<'ctx>> {
        match self.mem_bases.get(mem as usize) {
            Some(g) => Ok(self.load_global_ptr(*g)?.into()),
            None => Ok(self.i8pt().const_null().into()),
        }
    }
    fn mem_base_val(&self) -> LResult<BasicValueEnum<'ctx>> {
        self.mem_base_val_idx(0)
    }
    fn mem_limit_i64_idx(&self, mem: u32) -> LResult<IntValue<'ctx>> {
        match self.mem_pages.get(mem as usize) {
            Some(pg) => {
                let p64 = self.load_global_i64(*pg)?;
                Ok(self
                    .builder
                    .build_int_mul(p64, self.i64t().const_int(PAGE, false), "mlim")?)
            }
            None => Ok(self.i64t().const_int(0, false)),
        }
    }
    fn mem_limit_i64(&self) -> LResult<IntValue<'ctx>> {
        self.mem_limit_i64_idx(0)
    }
    /// `ptr+len <= mem_limit` (i32 guest pointer + i32 length, u64 math).
    fn range_ok(&self, ptr: IntValue<'ctx>, len: IntValue<'ctx>) -> LResult<IntValue<'ctx>> {
        let limit = self.mem_limit_i64()?;
        let p64 = self
            .builder
            .build_int_z_extend_or_bit_cast(ptr, self.i64t(), "rg_p")?;
        let l64 = self
            .builder
            .build_int_z_extend_or_bit_cast(len, self.i64t(), "rg_l")?;
        let end = self.builder.build_int_add(p64, l64, "rg_end")?;
        Ok(self
            .builder
            .build_int_compare(IntPredicate::ULE, end, limit, "rg_ok")?)
    }
    fn guest_gep(&self, off_i64: IntValue<'ctx>) -> LResult<PointerValue<'ctx>> {
        let base = match self.mem_base_val()? {
            v => v.into_pointer_value(),
        };
        Ok(unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[off_i64.into()], "guest_ptr")
        }?)
    }
    fn load_guest_i32_at(&self, base_off: IntValue<'ctx>, add: u64) -> LResult<IntValue<'ctx>> {
        let off =
            self.builder
                .build_int_add(base_off, self.i64t().const_int(add, false), "gl_off")?;
        let gp = unsafe {
            self.builder.build_gep(
                self.i8t(),
                self.mem_base_val()?.into_pointer_value(),
                &[off.into()],
                "gl_ptr",
            )
        }?;
        Ok(self
            .builder
            .build_load(self.i32t(), gp, "gl32a")?
            .into_int_value())
    }
    fn store_guest_i32(&self, ptr: IntValue<'ctx>, v: IntValue<'ctx>) -> LResult<()> {
        let p64 = self
            .builder
            .build_int_z_extend_or_bit_cast(ptr, self.i64t(), "st_p")?;
        let gp = self.guest_gep(p64)?;
        self.builder.build_store(gp, v)?;
        Ok(())
    }
    fn store_guest_i64(&self, ptr: IntValue<'ctx>, v: IntValue<'ctx>) -> LResult<()> {
        let p64 = self
            .builder
            .build_int_z_extend_or_bit_cast(ptr, self.i64t(), "st_p64")?;
        let gp = self.guest_gep(p64)?;
        self.builder.build_store(gp, v)?;
        Ok(())
    }

    fn check_wasi_sig(&self, name: &str, sig: &FuncSig) -> LResult<()> {
        use WTy::{I32, I64};
        let expect: (&[WTy], &[WTy]) = match name {
            "fd_write" | "fd_read" => (&[I32, I32, I32, I32], &[I32]),
            "proc_exit" => (&[I32], &[]),
            "proc_raise" => (&[I32], &[I32]),
            "clock_time_get" => (&[I32, I64, I32], &[I32]),
            "clock_res_get" => (&[I32, I32], &[I32]),
            "random_get" => (&[I32, I32], &[I32]),
            "sched_yield" => (&[], &[I32]),
            "args_get" | "environ_get" => (&[I32, I32], &[I32]),
            "args_sizes_get" | "environ_sizes_get" => (&[I32, I32], &[I32]),
            "fd_close" | "fd_datasync" | "fd_sync" | "adapter_close_badfd" | "adapter_open_badfd" => (&[I32], &[I32]),
            "fd_tell" | "fd_prestat_get" | "fd_filestat_get" | "fd_fdstat_get" => {
                (&[I32, I32], &[I32])
            }
            "fd_seek" => (&[I32, I64, I32, I32], &[I32]),
            "fd_filestat_set_size" => (&[I32, I64], &[I32]),
            "fd_filestat_set_times" => (&[I32, I64, I64, I32], &[I32]),
            "fd_fdstat_set_flags" => (&[I32, I32], &[I32]),
            "fd_fdstat_set_rights" => (&[I32, I64, I64], &[I32]),
            "fd_advise" => (&[I32, I64, I64, I32], &[I32]),
            "fd_allocate" => (&[I32, I64, I64], &[I32]),
            "fd_prestat_dir_name" => (&[I32, I32, I32], &[I32]),
            "fd_pread" | "fd_pwrite" => (&[I32, I32, I32, I64, I32], &[I32]),
            "fd_readdir" => (&[I32, I32, I32, I64, I32], &[I32]),
            "fd_renumber" => (&[I32, I32], &[I32]),
            "path_open" => (&[I32, I32, I32, I32, I32, I64, I64, I32, I32], &[I32]),
            "path_create_directory" | "path_remove_directory" | "path_unlink_file" => {
                (&[I32, I32, I32], &[I32])
            }
            "path_filestat_get" => (&[I32, I32, I32, I32, I32], &[I32]),
            "path_filestat_set_times" => (&[I32, I32, I32, I32, I64, I64, I32], &[I32]),
            "path_rename" => (&[I32, I32, I32, I32, I32, I32], &[I32]),
            "path_link" => (&[I32, I32, I32, I32, I32, I32, I32], &[I32]),
            "path_symlink" => (&[I32, I32, I32, I32, I32], &[I32]),
            "path_readlink" => (&[I32, I32, I32, I32, I32, I32], &[I32]),
            "poll_oneoff" => (&[I32, I32, I32, I32], &[I32]),
            "sock_accept" => (&[I32, I32, I32], &[I32]),
            "sock_recv" => (&[I32, I32, I32, I32, I32, I32], &[I32]),
            "sock_send" => (&[I32, I32, I32, I32, I32], &[I32]),
            "sock_shutdown" => (&[I32, I32], &[I32]),
            _ => return type_err("lower", format!("unsupported wasi import {name}")),
        };
        if sig.params != expect.0 || sig.results != expect.1 {
            return type_err(
                "lower",
                format!("wasi import {name} has a non-standard signature"),
            );
        }
        Ok(())
    }

    /// Branch to a fault return of `err` when `ok` is false; the builder
    /// continues in the success block.
    fn wasi_require(&mut self, f: FunctionValue<'ctx>, ok: IntValue<'ctx>, err: i64) -> LResult<()> {
        let cont = self.ctx.append_basic_block(f, "ok");
        let fault = self.ctx.append_basic_block(f, "fault");
        self.builder.build_conditional_branch(ok, cont, fault)?;
        self.builder.position_at_end(fault);
        self.builder
            .build_return(Some(&self.i32t().const_int(err as u64, false)))?;
        self.builder.position_at_end(cont);
        Ok(())
    }
    fn wasi_require_ptr(&mut self, f: FunctionValue<'ctx>, ptr: IntValue<'ctx>, len: u32) -> LResult<()> {
        let ok = self.range_ok(ptr, self.i32t().const_int(len as u64, false))?;
        self.wasi_require(f, ok, 21)
    }
    fn wasi_errno(&mut self, f: FunctionValue<'ctx>) -> LResult<IntValue<'ctx>> {
        let loc = self.libc("__errno_location")?;
        let p = self.call_ptr(loc, &[], "errno_loc")?;
        let typed = self
            .builder
            .build_pointer_cast(p, self.i32t().ptr_type(inkwell::AddressSpace::default()), "errno_p")?;
        let e = self
            .builder
            .build_load(self.i32t(), typed, "errno")?
            .into_int_value();
        let map: &[(u64, u64)] = &[
            (1, 63),
            (2, 44),
            (4, 27),
            (5, 29),
            (9, 8),
            (11, 6),
            (12, 48),
            (13, 2),
            (17, 20),
            (20, 54),
            (21, 31),
            (22, 28),
            (23, 33),
            (27, 22),
            (28, 51),
            (29, 70),
            (30, 69),
            (36, 37),
            (39, 55),
            (40, 32),
            (75, 61),
        ];
        let mut out = self.i32t().const_int(29, false); // EIO fallback
        for (lin, wasi) in map {
            let is = self.builder.build_int_compare(
                IntPredicate::EQ,
                e,
                self.i32t().const_int(*lin, false),
                "errno_eq",
            )?;
            out = self
                .builder
                .build_select(
                    is,
                    self.i32t().const_int(*wasi, false),
                    out,
                    "errno_map",
                )?
                .into_int_value();
        }
        let _ = f;
        Ok(out)
    }
    fn wasi_zext(&self, p: IntValue<'ctx>) -> LResult<IntValue<'ctx>> {
        Ok(self
            .builder
            .build_int_z_extend_or_bit_cast(p, self.i64t(), "wz")?)
    }
    fn wasi_guest_ptr(&self, p: IntValue<'ctx>) -> LResult<PointerValue<'ctx>> {
        let p64 = self.wasi_zext(p)?;
        self.guest_gep(p64)
    }
    fn wasi_store(&self, base: IntValue<'ctx>, off: u64, ty: BasicTypeEnum<'ctx>, v: BasicValueEnum<'ctx>) -> LResult<()> {
        let b64 = self.wasi_zext(base)?;
        let o = self
            .builder
            .build_int_add(b64, self.i64t().const_int(off, false), "w_so")?;
        let ptr = self.guest_gep(o)?;
        self.builder.build_store(ptr, v)?;
        Ok(())
    }
    fn wasi_store_u16(&self, base: IntValue<'ctx>, off: u64, v: IntValue<'ctx>) -> LResult<()> {
        let t = self.builder.build_int_truncate(v, self.ctx.i16_type(), "w_u16")?;
        self.wasi_store(base, off, self.ctx.i16_type().into(), t.into())
    }
    fn wasi_store_u32(&self, base: IntValue<'ctx>, off: u64, v: IntValue<'ctx>) -> LResult<()> {
        self.wasi_store(base, off, self.i32t().into(), v.into())
    }
    fn wasi_store_u64(&self, base: IntValue<'ctx>, off: u64, v: IntValue<'ctx>) -> LResult<()> {
        self.wasi_store(base, off, self.i64t().into(), v.into())
    }
    /// Copy a guest string (ptr, len) to a malloc'd NUL-terminated host
    /// string; returns the host pointer (caller must free).
    fn wasi_cstr(&mut self, f: FunctionValue<'ctx>, ptr: IntValue<'ctx>, len: IntValue<'ctx>) -> LResult<PointerValue<'ctx>> {
        let ok = self.range_ok(ptr, len)?;
        self.wasi_require(f, ok, 21)?;
        let gp = self.wasi_guest_ptr(ptr)?;
        let len64 = self.wasi_zext(len)?;
        let dup = self.libc("strndup")?;
        self.call_ptr(dup, &[gp.into(), len64.into()], "cstr")
    }
    fn wasi_resolve_dirfd(&mut self, f: FunctionValue<'ctx>, dirfd: IntValue<'ctx>) -> LResult<IntValue<'ctx>> {
        let pfd = match self.preopen_fd {
            Some(g) => self.load_global_i32(g)?,
            None => self.i32t().const_int(u32::MAX as u64, false),
        };
        let is3 = self.builder.build_int_compare(
            IntPredicate::EQ,
            dirfd,
            self.i32t().const_int(3, false),
            "is_preopen",
        )?;
        let resolved = self
            .builder
            .build_select(is3, pfd, dirfd, "dirfd")?
            .into_int_value();
        let ok = self.builder.build_int_compare(
            IntPredicate::SGE,
            resolved,
            self.i32t().const_int(0, false),
            "dirfd_ok",
        )?;
        self.wasi_require(f, ok, 8)?; // EBADF
        Ok(resolved)
    }
    /// Emit the full body of a statx-based filestat query and return 0 or
    /// the mapped errno. `path == None` uses AT_EMPTY_PATH on `dirfd`.
    fn wasi_filestat_emit(
        &mut self,
        f: FunctionValue<'ctx>,
        dirfd: IntValue<'ctx>,
        path: Option<PointerValue<'ctx>>,
        follow: Option<bool>,
        out: IntValue<'ctx>,
    ) -> LResult<()> {
        self.wasi_require_ptr(f, out, 64)?;
        let stx = self
            .builder
            .build_alloca(self.i8t().array_type(256), "stx")?;
        let flags = match follow {
            None => self.i32t().const_int(0x1000, false), // AT_EMPTY_PATH
            Some(true) => self.i32t().const_int(0, false),
            Some(false) => self.i32t().const_int(0x100, false), // AT_SYMLINK_NOFOLLOW
        };
        let path_arg: BasicValueEnum<'ctx> = match path {
            Some(p) => p.into(),
            None => self
                .builder
                .build_global_string_ptr("\0", &format!("{}_empty", self.prefix()))?
                .as_pointer_value()
                .into(),
        };
        let statx = self.libc("statx")?;
        let rc = self.call_i32(
            statx,
            &[
                dirfd.into(),
                path_arg,
                flags.into(),
                self.i32t().const_int(0x7ff, false).into(),
                stx.into(),
            ],
            "statx",
        )?;
        let ok_bb = self.ctx.append_basic_block(f, "stat_ok");
        let err_bb = self.ctx.append_basic_block(f, "stat_err");
        let bad = self.builder.build_int_compare(
            IntPredicate::NE,
            rc,
            self.i32t().const_int(0, false),
            "stat_bad",
        )?;
        self.builder.build_conditional_branch(bad, err_bb, ok_bb)?;
        self.builder.position_at_end(err_bb);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        self.builder.position_at_end(ok_bb);
        let load_at = |this: &Self, ty: BasicTypeEnum<'ctx>, off: u64| -> LResult<BasicValueEnum<'ctx>> {
            let p = unsafe {
                this.builder.build_gep(
                    this.i8t(),
                    stx,
                    &[this.i64t().const_int(off, false).into()],
                    "stx_p",
                )
            }?;
            Ok(this.builder.build_load(ty, p, "stx_v")?)
        };
        let mode16 = load_at(self, self.ctx.i16_type().into(), 28)?.into_int_value();
        let mode = self.builder.build_int_z_extend(mode16, self.i32t(), "mode")?;
        let ftype = self.map_filetype(mode)?;
        let nlink = load_at(self, self.i32t().into(), 16)?.into_int_value();
        let ino = load_at(self, self.i64t().into(), 32)?.into_int_value();
        let size = load_at(self, self.i64t().into(), 40)?.into_int_value();
        let at_s = load_at(self, self.i64t().into(), 64)?.into_int_value();
        let at_ns = load_at(self, self.i64t().into(), 72)?.into_int_value();
        let mt_s = load_at(self, self.i64t().into(), 80)?.into_int_value();
        let mt_ns = load_at(self, self.i64t().into(), 88)?.into_int_value();
        let ct_s = load_at(self, self.i64t().into(), 96)?.into_int_value();
        let ct_ns = load_at(self, self.i64t().into(), 104)?.into_int_value();
        let billion = self.i64t().const_int(1_000_000_000, false);
        let at = self
            .builder
            .build_int_add(self.builder.build_int_mul(at_s, billion, "at")?, at_ns, "at2")?;
        let mt = self
            .builder
            .build_int_add(self.builder.build_int_mul(mt_s, billion, "mt")?, mt_ns, "mt2")?;
        let ct = self
            .builder
            .build_int_add(self.builder.build_int_mul(ct_s, billion, "ct")?, ct_ns, "ct2")?;
        let nlink64 = self.builder.build_int_z_extend(nlink, self.i64t(), "nl64")?;
        let ftype64 = self.builder.build_int_z_extend(ftype, self.i64t(), "ft64")?;
        self.wasi_store_u64(out, 0, self.i64t().const_int(0, false))?;
        self.wasi_store_u64(out, 8, ino)?;
        let ft8 = self.builder.build_int_truncate(ftype64, self.i8t(), "ft8")?;
        self.wasi_store(out, 16, self.i8t().into(), ft8.into())?;
        self.wasi_store_u64(out, 24, nlink64)?;
        self.wasi_store_u64(out, 32, size)?;
        self.wasi_store_u64(out, 40, at)?;
        self.wasi_store_u64(out, 48, mt)?;
        self.wasi_store_u64(out, 56, ct)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }
    fn map_filetype(&self, mode: IntValue<'ctx>) -> LResult<IntValue<'ctx>> {
        let mut out = self.i32t().const_int(0, false);
        for (mask, ft) in [
            (0o170000u64, 0u64),
            (0o010000, 6), // fifo
            (0o020000, 2), // char
            (0o040000, 3), // dir
            (0o060000, 1), // block
            (0o100000, 4), // regular
            (0o120000, 7), // symlink
            (0o140000, 5), // socket
        ] {
            if ft == 0 {
                continue;
            }
            let masked = self.builder.build_and(
                mode,
                self.i32t().const_int(mask, false),
                "ft_m",
            )?;
            let is = self.builder.build_int_compare(
                IntPredicate::EQ,
                masked,
                self.i32t().const_int(mask, false),
                "ft_eq",
            )?;
            out = self
                .builder
                .build_select(
                    is,
                    self.i32t().const_int(ft, false),
                    out,
                    "ft_sel",
                )?
                .into_int_value();
        }
        Ok(out)
    }

    /// Generate the in-module thunks for fixed Guest ABI v1 imports
    /// (`press.*`). Each thunk passes the guest memory base as the first
    /// argument of the `press_guest_*` runtime symbol and translates guest
    /// memory offsets (listed in `GuestAbiImport::ptrs`) to host pointers.
    fn gen_guest_abi_thunks(&mut self) -> LResult<()> {
        let imports = self.info.imports.clone();
        for (i, imp) in imports.iter().enumerate() {
            let (symbol, ptrs): (String, &[usize]) = if imp.module == "press" {
                let Some(spec) = guest_abi_import(&imp.name) else {
                    continue;
                };
                (format!("press_guest_{}", imp.name), spec.ptrs)
            } else if let Some(spec) = capability_import(&imp.module, &imp.name) {
                (spec.symbol.to_string(), spec.ptrs)
            } else {
                continue;
            };
            let sig = self.sig_of(imp.type_idx)?.clone();
            let f = self.import_values[i];
            let entry = self.ctx.append_basic_block(f, "entry");
            self.builder.position_at_end(entry);
            let i8p = self.i8pt();
            let base_global = self.mem_bases.first().copied();
            let base = if !ptrs.is_empty() {
                match base_global {
                    Some(g) => self
                        .builder
                        .build_load(i8p, g.as_pointer_value(), "abi_mem_base")?
                        .into_pointer_value(),
                    None => return type_err("lower", "guest ABI pointer import without memory"),
                }
            } else {
                i8p.const_null()
            };
            let mut rparams: Vec<inkwell::types::BasicMetadataTypeEnum<'ctx>> = vec![i8p.into()];
            for (k, t) in sig.params.iter().enumerate() {
                if ptrs.contains(&k) {
                    rparams.push(i8p.into());
                } else {
                    rparams.push(llvm_ty(self.ctx, *t).into());
                }
            }
            let rty = match sig.results.as_slice() {
                [] => self.ctx.void_type().fn_type(&rparams, false),
                [single] => llvm_ty(self.ctx, *single).fn_type(&rparams, false),
                _ => {
                    return type_err(
                        "lower",
                        format!("guest ABI import press.{} has multiple results", imp.name),
                    )
                }
            };
            let runtime = match self.module.get_function(&symbol) {
                Some(f) => f,
                None => self.module.add_function(&symbol, rty, None),
            };
            let mut cargs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                vec![base.into()];
            let params = f.get_params();
            for (k, t) in sig.params.iter().enumerate() {
                let p = params[k];
                if ptrs.contains(&k) {
                    let off = match t {
                        WTy::I32 => self.builder.build_int_z_extend(
                            p.into_int_value(),
                            self.i64t(),
                            "abi_off",
                        )?,
                        WTy::I64 => p.into_int_value(),
                        _ => {
                            return type_err(
                                "lower",
                                format!(
                                    "guest ABI import press.{}: pointer parameter {k} is not an integer",
                                    imp.name
                                ),
                            )
                        }
                    };
                    let ptr = unsafe {
                        self.builder
                            .build_gep(self.i8t(), base, &[off.into()], "abi_ptr")?
                    };
                    cargs.push(ptr.into());
                } else {
                    cargs.push(p.into());
                }
            }
            let call = self.builder.build_call(runtime, &cargs, "abi_call")?;
            if sig.results.is_empty() {
                self.builder.build_return(None)?;
            } else {
                let v = call
                    .try_as_basic_value()
                    .basic()
                    .expect("guest ABI import result");
                self.builder.build_return(Some(&v))?;
            }
        }
        Ok(())
    }

    /// Fill the bodies of the in-module WASI implementations (the raw
    /// import functions created in `setup`).
    fn gen_wasi(&mut self) -> LResult<()> {
        let imports = self.info.imports.clone();
        for (i, imp) in imports.iter().enumerate() {
            if !is_wasi_module(&imp.module) {
                continue;
            }
            let sig = self.sig_of(imp.type_idx)?.clone();
            self.check_wasi_sig(&imp.name, &sig)?;
            let f = self.import_values[i];
            match imp.name.as_str() {
                "fd_write" => self.gen_wasi_fd(f, true)?,
                "fd_read" => self.gen_wasi_fd(f, false)?,
                "clock_time_get" => self.gen_wasi_clock(f)?,
                "random_get" => self.gen_wasi_random(f)?,
                "proc_exit" => {
                    let entry = self.ctx.append_basic_block(f, "entry");
                    self.builder.position_at_end(entry);
                    let code = f.get_params()[0].into_int_value();
                    let exit_fn = self.libc("exit")?;
                    self.call_void(exit_fn, &[code.into()], "proc_exit")?;
                    self.builder.build_unreachable()?;
                }
                "sched_yield" => {
                    let entry = self.ctx.append_basic_block(f, "entry");
                    self.builder.position_at_end(entry);
                    self.builder
                        .build_return(Some(&self.i32t().const_int(0, false)))?;
                }
                "args_sizes_get" | "environ_sizes_get" => {
                    let entry = self.ctx.append_basic_block(f, "entry");
                    self.builder.position_at_end(entry);
                    let p = f.get_params();
                    let a0 = p[0].into_int_value();
                    let a1 = p[1].into_int_value();
                    let ok0 = self.range_ok(a0, self.i32t().const_int(4, false))?;
                    let ok1 = self.range_ok(a1, self.i32t().const_int(4, false))?;
                    let both = self.builder.build_and(ok0, ok1, "ok")?;
                    let ok_bb = self.ctx.append_basic_block(f, "ok");
                    let fault_bb = self.ctx.append_basic_block(f, "fault");
                    self.builder
                        .build_conditional_branch(both, ok_bb, fault_bb)?;
                    self.builder.position_at_end(ok_bb);
                    self.store_guest_i32(a0, self.i32t().const_int(0, false))?;
                    self.store_guest_i32(a1, self.i32t().const_int(0, false))?;
                    self.builder
                        .build_return(Some(&self.i32t().const_int(0, false)))?;
                    self.builder.position_at_end(fault_bb);
                    self.builder
                        .build_return(Some(&self.i32t().const_int(21, false)))?;
                }
                "args_get" | "environ_get" => {
                    let entry = self.ctx.append_basic_block(f, "entry");
                    self.builder.position_at_end(entry);
                    self.builder
                        .build_return(Some(&self.i32t().const_int(0, false)))?;
                }
                "clock_res_get" => self.gen_wasi_clock_res(f)?,
                "fd_close" => self.gen_wasi_unary_fd(f, "close")?,
                "fd_sync" => self.gen_wasi_unary_fd(f, "fsync")?,
                "fd_datasync" => self.gen_wasi_unary_fd(f, "fdatasync")?,
                "fd_fdstat_get" => self.gen_wasi_fdstat_get(f)?,
                "fd_fdstat_set_flags" | "fd_fdstat_set_rights" | "fd_advise"
                | "path_filestat_set_times" | "fd_filestat_set_times" | "proc_raise"
                | "adapter_close_badfd" | "adapter_open_badfd" => {
                    let entry = self.ctx.append_basic_block(f, "entry");
                    self.builder.position_at_end(entry);
                    self.builder
                        .build_return(Some(&self.i32t().const_int(0, false)))?;
                }
                "fd_seek" => self.gen_wasi_seek(f)?,
                "fd_tell" => self.gen_wasi_tell(f)?,
                "fd_filestat_get" => self.gen_wasi_filestat_get(f)?,
                "fd_filestat_set_size" => self.gen_wasi_ftruncate(f)?,
                "fd_allocate" => self.gen_wasi_allocate(f)?,
                "fd_prestat_get" => self.gen_wasi_prestat_get(f)?,
                "fd_prestat_dir_name" => self.gen_wasi_prestat_dir_name(f)?,
                "fd_pread" => self.gen_wasi_pio(f, false)?,
                "fd_pwrite" => self.gen_wasi_pio(f, true)?,
                "fd_readdir" | "poll_oneoff" => {
                    let entry = self.ctx.append_basic_block(f, "entry");
                    self.builder.position_at_end(entry);
                    self.builder
                        .build_return(Some(&self.i32t().const_int(52, false)))?;
                }
                "fd_renumber" => self.gen_wasi_renumber(f)?,
                "path_open" => self.gen_wasi_path_open(f)?,
                "path_create_directory" => self.gen_wasi_path_simple(f, "mkdir")?,
                "path_remove_directory" => self.gen_wasi_path_simple(f, "rmdir")?,
                "path_unlink_file" => self.gen_wasi_path_simple(f, "unlink")?,
                "path_rename" => self.gen_wasi_path_rename(f)?,
                "path_link" => self.gen_wasi_path_link(f)?,
                "path_symlink" => self.gen_wasi_path_symlink(f)?,
                "path_readlink" => self.gen_wasi_path_readlink(f)?,
                "path_filestat_get" => self.gen_wasi_path_filestat_get(f)?,
                "sock_accept" => self.gen_wasi_sock_accept(f)?,
                "sock_recv" => self.gen_wasi_sock_io(f, false)?,
                "sock_send" => self.gen_wasi_sock_io(f, true)?,
                "sock_shutdown" => self.gen_wasi_sock_shutdown(f)?,
                _ => unreachable!("checked by check_wasi_sig"),
            }
        }
        // Preview-2 world imports: emit deterministic default-value stubs.
        // C#/.NET WASI builds carry several wasi:* interface imports from the
        // linked sysroot; none are required for scalar managed exports. A
        // component that actually depends on preview-2 streams/sockets should
        // be built as a preview-1 module or use explicit host bindings.
        for (i, imp) in imports.iter().enumerate() {
            if !imp.module.starts_with("wasi:") {
                continue;
            }
            let sig = self.sig_of(imp.type_idx)?.clone();
            let f = self.import_values[i];
            let entry = self.ctx.append_basic_block(f, "p2_entry");
            self.builder.position_at_end(entry);
            if sig.results.is_empty() {
                self.builder.build_return(None)?;
            } else {
                let rv: BasicValueEnum<'ctx> = match sig.results[0] {
                    WTy::I64 => self.i64t().const_int(0, false).into(),
                    WTy::F32 => self.ctx.f32_type().const_float(0.0).into(),
                    WTy::F64 => self.ctx.f64_type().const_float(0.0).into(),
                    _ => self.i32t().const_int(0, false).into(),
                };
                self.builder.build_return(Some(&rv))?;
            }
        }
        Ok(())
    }

    fn gen_wasi_fd(&mut self, f: FunctionValue<'ctx>, write: bool) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        let header = self.ctx.append_basic_block(f, "loop");
        let body = self.ctx.append_basic_block(f, "body");
        let fault = self.ctx.append_basic_block(f, "fault");
        let ioerr = self.ctx.append_basic_block(f, "ioerr");
        let exit = self.ctx.append_basic_block(f, "exit");
        self.builder.position_at_end(exit);
        let result_phi = self.builder.build_phi(self.i32t(), "errno")?;
        self.builder.position_at_end(fault);
        result_phi.add_incoming(&[(&self.i32t().const_int(21, false), fault)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(ioerr);
        result_phi.add_incoming(&[(&self.i32t().const_int(29, false), ioerr)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let iovs = p[1].into_int_value();
        let iovs_len = p[2].into_int_value();
        let nwritten = p[3].into_int_value();
        let total_cell = self.builder.build_alloca(self.i32t(), "total")?;
        self.builder
            .build_store(total_cell, self.i32t().const_int(0, false))?;
        let k_cell = self.builder.build_alloca(self.i32t(), "k")?;
        self.builder
            .build_store(k_cell, self.i32t().const_int(0, false))?;
        // iovs region check: len*8 bytes at iovs
        let iovs_bytes64 = {
            let l64 = self
                .builder
                .build_int_z_extend_or_bit_cast(iovs_len, self.i64t(), "ivl")?;
            self.builder
                .build_int_mul(l64, self.i64t().const_int(8, false), "ivb")?
        };
        let limit = self.mem_limit_i64()?;
        let ip64 = self
            .builder
            .build_int_z_extend_or_bit_cast(iovs, self.i64t(), "ivp")?;
        let iend = self.builder.build_int_add(ip64, iovs_bytes64, "ivend")?;
        let in_range = self
            .builder
            .build_int_compare(IntPredicate::ULE, iend, limit, "iv_ok")?;
        self.builder
            .build_conditional_branch(in_range, header, fault)?;
        self.builder.position_at_end(header);
        let k = self
            .builder
            .build_load(self.i32t(), k_cell, "k")?
            .into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::ULT, k, iovs_len, "more")?;
        let done_bb = self.ctx.append_basic_block(f, "done");
        self.builder.build_conditional_branch(more, body, done_bb)?;
        self.builder.position_at_end(body);
        let koff = {
            let k64 = self
                .builder
                .build_int_z_extend_or_bit_cast(k, self.i64t(), "k64")?;
            let b = self
                .builder
                .build_int_mul(k64, self.i64t().const_int(8, false), "k8")?;
            self.builder.build_int_add(ip64, b, "koff")?
        };
        let gptr = self.load_guest_i32_at(koff, 0)?;
        let glen = self.load_guest_i32_at(koff, 4)?;
        let ok = self.range_ok(gptr, glen)?;
        let rw_bb = self.ctx.append_basic_block(f, "rw");
        self.builder.build_conditional_branch(ok, rw_bb, fault)?;
        self.builder.position_at_end(rw_bb);
        let g64 = self
            .builder
            .build_int_z_extend_or_bit_cast(gptr, self.i64t(), "g64")?;
        let gp = self.guest_gep(g64)?;
        let gl64 = self
            .builder
            .build_int_z_extend_or_bit_cast(glen, self.i64t(), "gl64")?;
        let io_fn = self.libc(if write { "write" } else { "read" })?;
        let got = self.call_i64(io_fn, &[fd.into(), gp.into(), gl64.into()], "io")?;
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            got,
            self.i64t().const_int(0, false),
            "neg",
        )?;
        let accum_bb = self.ctx.append_basic_block(f, "accum");
        self.builder
            .build_conditional_branch(neg, ioerr, accum_bb)?;
        self.builder.position_at_end(accum_bb);
        let got32 = self.builder.build_int_truncate(got, self.i32t(), "got32")?;
        let total = self
            .builder
            .build_load(self.i32t(), total_cell, "total")?
            .into_int_value();
        let total2 = self.builder.build_int_add(total, got32, "total2")?;
        self.builder.build_store(total_cell, total2)?;
        let k2 = self
            .builder
            .build_int_add(k, self.i32t().const_int(1, false), "k2")?;
        self.builder.build_store(k_cell, k2)?;
        self.builder.build_unconditional_branch(header)?;
        self.builder.position_at_end(done_bb);
        let totalNow = self
            .builder
            .build_load(self.i32t(), total_cell, "total_now")?
            .into_int_value();
        let nw_ok = self.range_ok(nwritten, self.i32t().const_int(4, false))?;
        let store_bb = self.ctx.append_basic_block(f, "store_nw");
        self.builder
            .build_conditional_branch(nw_ok, store_bb, fault)?;
        self.builder.position_at_end(store_bb);
        self.store_guest_i32(nwritten, totalNow)?;
        self.builder.build_unconditional_branch(exit)?;
        result_phi.add_incoming(&[(&self.i32t().const_int(0, false), store_bb)]);
        self.builder.position_at_end(exit);
        self.builder
            .build_return(Some(&result_phi.as_basic_value().into_int_value()))?;
        Ok(())
    }

    fn gen_wasi_clock(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        let ok_bb = self.ctx.append_basic_block(f, "ok");
        let fault_bb = self.ctx.append_basic_block(f, "fault");
        let inval_bb = self.ctx.append_basic_block(f, "inval");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let id = p[0].into_int_value();
        let result = p[2].into_int_value();
        let ts_ty = self
            .ctx
            .struct_type(&[self.i64t().into(), self.i64t().into()], false);
        let ts = self.builder.build_alloca(ts_ty, "ts")?;
        let cgt = self.libc("clock_gettime")?;
        let rc = self.call_i32(cgt, &[id.into(), ts.into()], "clock_gettime")?;
        let bad = self.builder.build_int_compare(
            IntPredicate::NE,
            rc,
            self.i32t().const_int(0, false),
            "bad",
        )?;
        self.builder
            .build_conditional_branch(bad, inval_bb, ok_bb)?;
        self.builder.position_at_end(inval_bb);
        self.builder
            .build_return(Some(&self.i32t().const_int(28, false)))?;
        self.builder.position_at_end(ok_bb);
        let sec_p = self.builder.build_struct_gep(ts_ty, ts, 0, "sec_p")?;
        let sec = self
            .builder
            .build_load(self.i64t(), sec_p, "sec")?
            .into_int_value();
        let nsec_p = self.builder.build_struct_gep(ts_ty, ts, 1, "nsec_p")?;
        let nsec = self
            .builder
            .build_load(self.i64t(), nsec_p, "nsec")?
            .into_int_value();
        let scaled = self.builder.build_int_mul(
            sec,
            self.i64t().const_int(1_000_000_000, false),
            "scaled",
        )?;
        let total = self.builder.build_int_add(scaled, nsec, "total")?;
        let ok = self.range_ok(result, self.i32t().const_int(8, false))?;
        let store_bb = self.ctx.append_basic_block(f, "store");
        self.builder
            .build_conditional_branch(ok, store_bb, fault_bb)?;
        self.builder.position_at_end(store_bb);
        self.store_guest_i64(result, total)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(fault_bb);
        self.builder
            .build_return(Some(&self.i32t().const_int(21, false)))?;
        Ok(())
    }

    fn gen_wasi_random(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        let header = self.ctx.append_basic_block(f, "loop");
        let body = self.ctx.append_basic_block(f, "body");
        let adv = self.ctx.append_basic_block(f, "adv");
        let done_bb = self.ctx.append_basic_block(f, "done");
        let ioerr = self.ctx.append_basic_block(f, "ioerr");
        let fault = self.ctx.append_basic_block(f, "fault");
        self.builder.position_at_end(entry);
        let off_cell = self.builder.build_alloca(self.i64t(), "off")?;
        self.builder
            .build_store(off_cell, self.i64t().const_int(0, false))?;
        let p = f.get_params();
        let buf = p[0].into_int_value();
        let len = p[1].into_int_value();
        let ok = self.range_ok(buf, len)?;
        self.builder.build_conditional_branch(ok, header, fault)?;
        self.builder.position_at_end(fault);
        self.builder
            .build_return(Some(&self.i32t().const_int(21, false)))?;
        self.builder.position_at_end(header);
        let off = self
            .builder
            .build_load(self.i64t(), off_cell, "off")?
            .into_int_value();
        let len64 = self
            .builder
            .build_int_z_extend_or_bit_cast(len, self.i64t(), "l64")?;
        let remaining = self.builder.build_int_sub(len64, off, "remaining")?;
        let more = self.builder.build_int_compare(
            IntPredicate::SGT,
            remaining,
            self.i64t().const_int(0, false),
            "more",
        )?;
        self.builder.build_conditional_branch(more, body, done_bb)?;
        self.builder.position_at_end(body);
        let buf64 = self
            .builder
            .build_int_z_extend_or_bit_cast(buf, self.i64t(), "b64")?;
        let at = self.builder.build_int_add(buf64, off, "at")?;
        let gp = self.guest_gep(at)?;
        let gr = self.libc("getrandom")?;
        let got = self.call_i64(
            gr,
            &[
                gp.into(),
                remaining.into(),
                self.i32t().const_int(0, false).into(),
            ],
            "getrandom",
        )?;
        let bad = self.builder.build_int_compare(
            IntPredicate::SLE,
            got,
            self.i64t().const_int(0, false),
            "bad",
        )?;
        self.builder.build_conditional_branch(bad, ioerr, adv)?;
        self.builder.position_at_end(adv);
        let off_now = self
            .builder
            .build_load(self.i64t(), off_cell, "off_now")?
            .into_int_value();
        let off_next = self.builder.build_int_add(off_now, got, "off_next")?;
        self.builder.build_store(off_cell, off_next)?;
        self.builder.build_unconditional_branch(header)?;
        self.builder.position_at_end(ioerr);
        self.builder
            .build_return(Some(&self.i32t().const_int(29, false)))?;
        self.builder.position_at_end(done_bb);
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }

    fn wasi_flag(&self, flags: IntValue<'ctx>, bit: u64, value: u64) -> LResult<IntValue<'ctx>> {
        let masked = self
            .builder
            .build_and(flags, self.i32t().const_int(bit, false), "wf_m")?;
        let set = self.builder.build_int_compare(
            IntPredicate::NE,
            masked,
            self.i32t().const_int(0, false),
            "wf_set",
        )?;
        Ok(self
            .builder
            .build_select(
                set,
                self.i32t().const_int(value, false),
                self.i32t().const_int(0, false),
                "wf_v",
            )?
            .into_int_value())
    }
    fn wasi_ret_neg(&mut self, f: FunctionValue<'ctx>, rc: IntValue<'ctx>) -> LResult<()> {
        let ok = self.ctx.append_basic_block(f, "ok");
        let bad = self.ctx.append_basic_block(f, "bad");
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            rc,
            self.i32t().const_int(0, false),
            "neg",
        )?;
        self.builder.build_conditional_branch(neg, bad, ok)?;
        self.builder.position_at_end(ok);
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(bad);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        Ok(())
    }
    fn wasi_ret_neg_store(&mut self, f: FunctionValue<'ctx>, rc: IntValue<'ctx>, out: IntValue<'ctx>) -> LResult<()> {
        let ok = self.ctx.append_basic_block(f, "ok");
        let bad = self.ctx.append_basic_block(f, "bad");
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            rc,
            self.i32t().const_int(0, false),
            "neg",
        )?;
        self.builder.build_conditional_branch(neg, bad, ok)?;
        self.builder.position_at_end(ok);
        self.wasi_store_u32(out, 0, rc)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(bad);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        Ok(())
    }
    fn gen_wasi_clock_res(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let out = f.get_params()[1].into_int_value();
        self.wasi_require_ptr(f, out, 8)?;
        self.wasi_store_u64(out, 0, self.i64t().const_int(1, false))?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }
    fn gen_wasi_unary_fd(&mut self, f: FunctionValue<'ctx>, name: &str) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let fd = f.get_params()[0].into_int_value();
        let func = self.libc(name)?;
        let rc = self.call_i32(func, &[fd.into()], name)?;
        self.wasi_ret_neg(f, rc)
    }
    fn gen_wasi_fdstat_get(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let buf = p[1].into_int_value();
        self.wasi_require_ptr(f, buf, 24)?;
        let pfd = match self.preopen_fd {
            Some(g) => self.load_global_i32(g)?,
            None => self.i32t().const_int(u32::MAX as u64, false),
        };
        let pfd_ok = self.builder.build_int_compare(
            IntPredicate::SGE,
            pfd,
            self.i32t().const_int(0, false),
            "pfd_ok",
        )?;
        let is3 = self.builder.build_int_compare(
            IntPredicate::EQ,
            fd,
            self.i32t().const_int(3, false),
            "is3",
        )?;
        let is_dir = self.builder.build_and(is3, pfd_ok, "is_dir")?;
        let le2 = self.builder.build_int_compare(
            IntPredicate::ULE,
            fd,
            self.i32t().const_int(2, false),
            "le2",
        )?;
        let ftype = self
            .builder
            .build_select(
                is_dir,
                self.i32t().const_int(3, false),
                self.i32t().const_int(4, false),
                "ft_tmp",
            )?
            .into_int_value();
        let ftype = self
            .builder
            .build_select(
                le2,
                self.i32t().const_int(2, false),
                ftype,
                "ft",
            )?
            .into_int_value();
        let ft8 = self.builder.build_int_truncate(ftype, self.i8t(), "ft8")?;
        self.wasi_store(buf, 0, self.i8t().into(), ft8.into())?;
        self.wasi_store_u16(buf, 2, self.i32t().const_int(0, false))?;
        let all = self.i64t().const_int(u64::MAX, false);
        self.wasi_store_u64(buf, 8, all)?;
        self.wasi_store_u64(buf, 16, all)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }
    fn gen_wasi_seek(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let offset = p[1].into_int_value();
        let whence = p[2].into_int_value();
        let out = p[3].into_int_value();
        self.wasi_require_ptr(f, out, 8)?;
        let lseek = self.libc("lseek")?;
        let rc = self.call_i64(lseek, &[fd.into(), offset.into(), whence.into()], "lseek")?;
        let ok = self.ctx.append_basic_block(f, "seek_ok");
        let bad = self.ctx.append_basic_block(f, "seek_bad");
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            rc,
            self.i64t().const_int(0, false),
            "seek_neg",
        )?;
        self.builder.build_conditional_branch(neg, bad, ok)?;
        self.builder.position_at_end(ok);
        self.wasi_store_u64(out, 0, rc)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(bad);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        Ok(())
    }
    fn gen_wasi_tell(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let out = p[1].into_int_value();
        self.wasi_require_ptr(f, out, 8)?;
        let lseek = self.libc("lseek")?;
        let rc = self.call_i64(
            lseek,
            &[
                fd.into(),
                self.i64t().const_int(0, false).into(),
                self.i32t().const_int(1, false).into(),
            ],
            "tell",
        )?;
        let ok = self.ctx.append_basic_block(f, "tell_ok");
        let bad = self.ctx.append_basic_block(f, "tell_bad");
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            rc,
            self.i64t().const_int(0, false),
            "tell_neg",
        )?;
        self.builder.build_conditional_branch(neg, bad, ok)?;
        self.builder.position_at_end(ok);
        self.wasi_store_u64(out, 0, rc)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(bad);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        Ok(())
    }
    fn gen_wasi_filestat_get(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let out = p[1].into_int_value();
        let resolved = self.wasi_resolve_dirfd(f, fd)?;
        self.wasi_filestat_emit(f, resolved, None, None, out)
    }
    fn gen_wasi_ftruncate(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let size = p[1].into_int_value();
        let ftruncate = self.libc("ftruncate")?;
        let rc = self.call_i32(ftruncate, &[fd.into(), size.into()], "ftruncate")?;
        self.wasi_ret_neg(f, rc)
    }
    fn gen_wasi_allocate(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let off = p[1].into_int_value();
        let len = p[2].into_int_value();
        let pf = self.libc("posix_fallocate")?;
        let rc = self.call_i32(pf, &[fd.into(), off.into(), len.into()], "fallocate")?;
        let ok = self.ctx.append_basic_block(f, "ok");
        let bad = self.ctx.append_basic_block(f, "bad");
        let nz = self.builder.build_int_compare(
            IntPredicate::NE,
            rc,
            self.i32t().const_int(0, false),
            "nz",
        )?;
        self.builder.build_conditional_branch(nz, bad, ok)?;
        self.builder.position_at_end(ok);
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(bad);
        self.builder.build_return(Some(&rc))?;
        Ok(())
    }
    fn gen_wasi_prestat_get(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let buf = p[1].into_int_value();
        let pfd = match self.preopen_fd {
            Some(g) => self.load_global_i32(g)?,
            None => self.i32t().const_int(u32::MAX as u64, false),
        };
        let is3 = self.builder.build_int_compare(
            IntPredicate::EQ,
            fd,
            self.i32t().const_int(3, false),
            "is3",
        )?;
        let ok = self.builder.build_int_compare(
            IntPredicate::SGE,
            pfd,
            self.i32t().const_int(0, false),
            "pfd_ok",
        )?;
        let good = self.builder.build_and(is3, ok, "good")?;
        self.wasi_require(f, good, 8)?;
        self.wasi_require_ptr(f, buf, 8)?;
        let name_len = match self.preopen_len {
            Some(g) => self.load_global_i32(g)?,
            None => self.i32t().const_int(1, false),
        };
        self.wasi_store(buf, 0, self.i8t().into(), self.i8t().const_int(0, false).into())?;
        self.wasi_store_u32(buf, 4, name_len)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }
    fn gen_wasi_prestat_dir_name(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let path = p[1].into_int_value();
        let len = p[2].into_int_value();
        let pfd = match self.preopen_fd {
            Some(g) => self.load_global_i32(g)?,
            None => self.i32t().const_int(u32::MAX as u64, false),
        };
        let is3 = self.builder.build_int_compare(
            IntPredicate::EQ,
            fd,
            self.i32t().const_int(3, false),
            "is3",
        )?;
        let ok = self.builder.build_int_compare(
            IntPredicate::SGE,
            pfd,
            self.i32t().const_int(0, false),
            "pfd_ok",
        )?;
        let good = self.builder.build_and(is3, ok, "good")?;
        self.wasi_require(f, good, 8)?;
        let name_len = match self.preopen_len {
            Some(g) => self.load_global_i32(g)?,
            None => self.i32t().const_int(1, false),
        };
        let big_enough = self.builder.build_int_compare(
            IntPredicate::UGE,
            len,
            name_len,
            "len_ok",
        )?;
        self.wasi_require(f, big_enough, 37)?;
        let range_ok = self.range_ok(path, name_len)?;
        self.wasi_require(f, range_ok, 21)?;
        let name_len64 = self.wasi_zext(name_len)?;
        let dst = self.wasi_guest_ptr(path)?;
        let src_g = self.preopen_path.expect("preopen path");
        let src = self
            .builder
            .build_pointer_cast(src_g.as_pointer_value(), self.i8pt(), "pp_src")?;
        let memcpy = self.libc("memcpy")?;
        self.call_ptr(
            memcpy,
            &[dst.into(), src.into(), name_len64.into()],
            "preopen_copy",
        )?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }
    fn gen_wasi_pio(&mut self, f: FunctionValue<'ctx>, write: bool) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        let header = self.ctx.append_basic_block(f, "loop");
        let fault = self.ctx.append_basic_block(f, "fault");
        let ioerr = self.ctx.append_basic_block(f, "ioerr");
        let exit = self.ctx.append_basic_block(f, "exit");
        self.builder.position_at_end(exit);
        let result_phi = self.builder.build_phi(self.i32t(), "errno")?;
        self.builder.position_at_end(fault);
        result_phi.add_incoming(&[(&self.i32t().const_int(21, false), fault)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(ioerr);
        let ie = self.wasi_errno(f)?;
        result_phi.add_incoming(&[(&ie, ioerr)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let iovs = p[1].into_int_value();
        let iovs_len = p[2].into_int_value();
        let base_off = p[3].into_int_value();
        let nwritten = p[4].into_int_value();
        self.wasi_require_ptr(f, nwritten, 4)?;
        let iovs_bytes64 = {
            let l64 = self.wasi_zext(iovs_len)?;
            self.builder
                .build_int_mul(l64, self.i64t().const_int(8, false), "ivb")?
        };
        let limit = self.mem_limit_i64()?;
        let ip64 = self.wasi_zext(iovs)?;
        let iend = self.builder.build_int_add(ip64, iovs_bytes64, "ivend")?;
        let in_range = self
            .builder
            .build_int_compare(IntPredicate::ULE, iend, limit, "iv_ok")?;
        self.builder
            .build_conditional_branch(in_range, header, fault)?;
        self.builder.position_at_end(header);
        let k_slot = self.builder.build_alloca(self.i32t(), "k2")?;
        let tot_slot = self.builder.build_alloca(self.i32t(), "t2")?;
        self.builder
            .build_store(k_slot, self.i32t().const_int(0, false))?;
        self.builder
            .build_store(tot_slot, self.i32t().const_int(0, false))?;
        let loop_bb = self.ctx.append_basic_block(f, "pio_loop");
        self.builder.build_unconditional_branch(loop_bb)?;
        self.builder.position_at_end(loop_bb);
        let k_now = self
            .builder
            .build_load(self.i32t(), k_slot, "k_now")?
            .into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::ULT, k_now, iovs_len, "more")?;
        let body_bb = self.ctx.append_basic_block(f, "pio_body");
        let done_bb = self.ctx.append_basic_block(f, "pio_done");
        self.builder.build_conditional_branch(more, body_bb, done_bb)?;
        self.builder.position_at_end(body_bb);
        let koff = {
            let k64 = self.wasi_zext(k_now)?;
            let b = self
                .builder
                .build_int_mul(k64, self.i64t().const_int(8, false), "k8")?;
            self.builder.build_int_add(ip64, b, "koff")?
        };
        let gptr = self.load_guest_i32_at(koff, 0)?;
        let glen = self.load_guest_i32_at(koff, 4)?;
        let ok = self.range_ok(gptr, glen)?;
        self.wasi_require(f, ok, 21)?;
        let gp = self.wasi_guest_ptr(gptr)?;
        let gl64 = self.wasi_zext(glen)?;
        let tot_now = self
            .builder
            .build_load(self.i32t(), tot_slot, "t_now")?
            .into_int_value();
        let tot64 = self.wasi_zext(tot_now)?;
        let pos = self.builder.build_int_add(base_off, tot64, "pos")?;
        let io_fn = self.libc(if write { "pwrite" } else { "pread" })?;
        let got = self.call_i64(io_fn, &[fd.into(), gp.into(), gl64.into(), pos.into()], "pio")?;
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            got,
            self.i64t().const_int(0, false),
            "pio_neg",
        )?;
        let accum_bb = self.ctx.append_basic_block(f, "pio_accum");
        self.builder
            .build_conditional_branch(neg, ioerr, accum_bb)?;
        self.builder.position_at_end(accum_bb);
        let got32 = self.builder.build_int_truncate(got, self.i32t(), "got32")?;
        let tot2 = self.builder.build_int_add(tot_now, got32, "tot2")?;
        self.builder.build_store(tot_slot, tot2)?;
        let k2 = self
            .builder
            .build_int_add(k_now, self.i32t().const_int(1, false), "k2")?;
        self.builder.build_store(k_slot, k2)?;
        self.builder.build_unconditional_branch(loop_bb)?;
        self.builder.position_at_end(done_bb);
        let total_final = self
            .builder
            .build_load(self.i32t(), tot_slot, "tot_f")?
            .into_int_value();
        self.wasi_store_u32(nwritten, 0, total_final)?;
        self.builder.build_unconditional_branch(exit)?;
        result_phi.add_incoming(&[(&self.i32t().const_int(0, false), done_bb)]);
        self.builder.position_at_end(exit);
        self.builder
            .build_return(Some(&result_phi.as_basic_value().into_int_value()))?;
        Ok(())
    }
    fn gen_wasi_renumber(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let from = p[0].into_int_value();
        let to = p[1].into_int_value();
        let dup2 = self.libc("dup2")?;
        let rc = self.call_i32(dup2, &[from.into(), to.into()], "dup2")?;
        let bad = self.builder.build_int_compare(
            IntPredicate::SLT,
            rc,
            self.i32t().const_int(0, false),
            "dup_bad",
        )?;
        let err_bb = self.ctx.append_basic_block(f, "err");
        let ok_bb = self.ctx.append_basic_block(f, "ok");
        self.builder.build_conditional_branch(bad, err_bb, ok_bb)?;
        self.builder.position_at_end(err_bb);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        self.builder.position_at_end(ok_bb);
        let same = self.builder.build_int_compare(
            IntPredicate::EQ,
            from,
            to,
            "same",
        )?;
        let close_bb = self.ctx.append_basic_block(f, "close");
        let ret_bb = self.ctx.append_basic_block(f, "ret");
        self.builder.build_conditional_branch(same, ret_bb, close_bb)?;
        self.builder.position_at_end(close_bb);
        let close = self.libc("close")?;
        self.call_i32(close, &[from.into()], "close_from")?;
        self.builder.build_unconditional_branch(ret_bb)?;
        self.builder.position_at_end(ret_bb);
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }
    fn gen_wasi_path_open(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let dirfd = p[0].into_int_value();
        let path = p[2].into_int_value();
        let plen = p[3].into_int_value();
        let oflags = p[4].into_int_value();
        let rights = p[5].into_int_value();
        let fdflags = p[7].into_int_value();
        let out = p[8].into_int_value();
        self.wasi_require_ptr(f, out, 4)?;
        let resolved = self.wasi_resolve_dirfd(f, dirfd)?;
        let cstr = self.wasi_cstr(f, path, plen)?;
        let rmask = self.i64t().const_int(64, false);
        let wbit = self.builder.build_and(rights, rmask, "wbit")?;
        let is_write = self.builder.build_int_compare(
            IntPredicate::NE,
            wbit,
            self.i64t().const_int(0, false),
            "is_write",
        )?;
        let rmask2 = self.i64t().const_int(2, false);
        let rbit = self.builder.build_and(rights, rmask2, "rbit")?;
        let is_read = self.builder.build_int_compare(
            IntPredicate::NE,
            rbit,
            self.i64t().const_int(0, false),
            "is_read",
        )?;
        let rw = self
            .builder
            .build_select(
                is_read,
                self.i32t().const_int(2, false),
                self.i32t().const_int(1, false),
                "rw",
            )?
            .into_int_value();
        let mut flags = self
            .builder
            .build_select(
                is_write,
                rw,
                self.i32t().const_int(0, false),
                "acc",
            )?
            .into_int_value();
        for (bit, val) in [
            (1u64, 0x40u64),      // CREAT
            (2, 0x1_0000),        // DIRECTORY
            (4, 0x80),            // EXCL
            (8, 0x200),           // TRUNC
        ] {
            let fv = self.wasi_flag(oflags, bit, val)?;
            flags = self.builder.build_or(flags, fv, "ofl")?;
        }
        for (bit, val) in [(2u64, 0x400u64), (32, 0x800)] {
            let fv = self.wasi_flag(fdflags, bit, val)?;
            flags = self.builder.build_or(flags, fv, "fdfl")?;
        }
        let openat = self.libc("openat")?;
        let rc = self.call_i32(
            openat,
            &[
                resolved.into(),
                cstr.into(),
                flags.into(),
                self.i32t().const_int(438, false).into(), // 0o666
            ],
            "openat",
        )?;
        let free = self.libc("free")?;
        self.call_void(free, &[cstr.into()], "free_cstr")?;
        self.wasi_ret_neg_store(f, rc, out)
    }
    fn gen_wasi_path_simple(&mut self, f: FunctionValue<'ctx>, kind: &str) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let dirfd = p[0].into_int_value();
        let path = p[1].into_int_value();
        let plen = p[2].into_int_value();
        let resolved = self.wasi_resolve_dirfd(f, dirfd)?;
        let cstr = self.wasi_cstr(f, path, plen)?;
        let rc = match kind {
            "mkdir" => {
                let m = self.libc("mkdirat")?;
                self.call_i32(
                    m,
                    &[
                        resolved.into(),
                        cstr.into(),
                        self.i32t().const_int(0o777, false).into(),
                    ],
                    "mkdirat",
                )?
            }
            "rmdir" => {
                let u = self.libc("unlinkat")?;
                self.call_i32(
                    u,
                    &[
                        resolved.into(),
                        cstr.into(),
                        self.i32t().const_int(0x200, false).into(),
                    ],
                    "rmdir",
                )?
            }
            _ => {
                let u = self.libc("unlinkat")?;
                self.call_i32(
                    u,
                    &[
                        resolved.into(),
                        cstr.into(),
                        self.i32t().const_int(0, false).into(),
                    ],
                    "unlink",
                )?
            }
        };
        let free = self.libc("free")?;
        self.call_void(free, &[cstr.into()], "free_cstr")?;
        self.wasi_ret_neg(f, rc)
    }
    fn gen_wasi_path_rename(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let ofd = p[0].into_int_value();
        let opath = p[1].into_int_value();
        let olen = p[2].into_int_value();
        let nfd = p[3].into_int_value();
        let npath = p[4].into_int_value();
        let nlen = p[5].into_int_value();
        let ofd = self.wasi_resolve_dirfd(f, ofd)?;
        let nfd = self.wasi_resolve_dirfd(f, nfd)?;
        let oc = self.wasi_cstr(f, opath, olen)?;
        let nc = self.wasi_cstr(f, npath, nlen)?;
        let rename = self.libc("renameat")?;
        let rc = self.call_i32(
            rename,
            &[ofd.into(), oc.into(), nfd.into(), nc.into()],
            "renameat",
        )?;
        let free = self.libc("free")?;
        self.call_void(free, &[oc.into()], "free_o")?;
        self.call_void(free, &[nc.into()], "free_n")?;
        self.wasi_ret_neg(f, rc)
    }
    fn gen_wasi_path_link(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let ofd = p[0].into_int_value();
        let opath = p[2].into_int_value();
        let olen = p[3].into_int_value();
        let nfd = p[4].into_int_value();
        let npath = p[5].into_int_value();
        let nlen = p[6].into_int_value();
        let ofd = self.wasi_resolve_dirfd(f, ofd)?;
        let nfd = self.wasi_resolve_dirfd(f, nfd)?;
        let oc = self.wasi_cstr(f, opath, olen)?;
        let nc = self.wasi_cstr(f, npath, nlen)?;
        let link = self.libc("linkat")?;
        let rc = self.call_i32(
            link,
            &[
                ofd.into(),
                oc.into(),
                nfd.into(),
                nc.into(),
                self.i32t().const_int(0, false).into(),
            ],
            "linkat",
        )?;
        let free = self.libc("free")?;
        self.call_void(free, &[oc.into()], "free_o")?;
        self.call_void(free, &[nc.into()], "free_n")?;
        self.wasi_ret_neg(f, rc)
    }
    fn gen_wasi_path_symlink(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let opath = p[0].into_int_value();
        let olen = p[1].into_int_value();
        let nfd = p[2].into_int_value();
        let npath = p[3].into_int_value();
        let nlen = p[4].into_int_value();
        let nfd = self.wasi_resolve_dirfd(f, nfd)?;
        let oc = self.wasi_cstr(f, opath, olen)?;
        let nc = self.wasi_cstr(f, npath, nlen)?;
        let symlink = self.libc("symlinkat")?;
        let rc = self.call_i32(
            symlink,
            &[oc.into(), nfd.into(), nc.into()],
            "symlinkat",
        )?;
        let free = self.libc("free")?;
        self.call_void(free, &[oc.into()], "free_o")?;
        self.call_void(free, &[nc.into()], "free_n")?;
        self.wasi_ret_neg(f, rc)
    }
    fn gen_wasi_path_readlink(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let dirfd = p[0].into_int_value();
        let path = p[1].into_int_value();
        let plen = p[2].into_int_value();
        let buf = p[3].into_int_value();
        let buflen = p[4].into_int_value();
        let used = p[5].into_int_value();
        self.wasi_require_ptr(f, used, 4)?;
        let resolved = self.wasi_resolve_dirfd(f, dirfd)?;
        let cstr = self.wasi_cstr(f, path, plen)?;
        let ok = self.range_ok(buf, buflen)?;
        self.wasi_require(f, ok, 21)?;
        let dst = self.wasi_guest_ptr(buf)?;
        let len64 = self.wasi_zext(buflen)?;
        let rl = self.libc("readlinkat")?;
        let rc = self.call_i64(
            rl,
            &[resolved.into(), cstr.into(), dst.into(), len64.into()],
            "readlinkat",
        )?;
        let free = self.libc("free")?;
        self.call_void(free, &[cstr.into()], "free_cstr")?;
        let ok_bb = self.ctx.append_basic_block(f, "ok");
        let bad_bb = self.ctx.append_basic_block(f, "bad");
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            rc,
            self.i64t().const_int(0, false),
            "rl_neg",
        )?;
        self.builder.build_conditional_branch(neg, bad_bb, ok_bb)?;
        self.builder.position_at_end(ok_bb);
        let n32 = self.builder.build_int_truncate(rc, self.i32t(), "rl32")?;
        self.wasi_store_u32(used, 0, n32)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        self.builder.position_at_end(bad_bb);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        Ok(())
    }
    fn gen_wasi_path_filestat_get(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let dirfd = p[0].into_int_value();
        let flags = p[1].into_int_value();
        let path = p[2].into_int_value();
        let plen = p[3].into_int_value();
        let out = p[4].into_int_value();
        let resolved = self.wasi_resolve_dirfd(f, dirfd)?;
        let cstr = self.wasi_cstr(f, path, plen)?;
        let fbit = self.builder.build_and(
            flags,
            self.i32t().const_int(1, false),
            "follow_bit",
        )?;
        let follow1 = self.builder.build_int_compare(
            IntPredicate::NE,
            fbit,
            self.i32t().const_int(0, false),
            "follow",
        )?;
        let follow = self.builder.build_int_z_extend(follow1, self.i32t(), "follow32")?;
        self.wasi_filestat_emit_path(f, resolved, cstr, follow, out)
    }
    fn gen_wasi_sock_accept(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let out = p[2].into_int_value();
        self.wasi_require_ptr(f, out, 4)?;
        let accept = self.libc("accept")?;
        let rc = self.call_i32(
            accept,
            &[
                fd.into(),
                self.i8pt().const_null().into(),
                self.i8pt().const_null().into(),
            ],
            "accept",
        )?;
        self.wasi_ret_neg_store(f, rc, out)
    }
    fn gen_wasi_sock_io(&mut self, f: FunctionValue<'ctx>, write: bool) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        let loop_bb = self.ctx.append_basic_block(f, "loop");
        let body = self.ctx.append_basic_block(f, "body");
        let fault = self.ctx.append_basic_block(f, "fault");
        let ioerr = self.ctx.append_basic_block(f, "ioerr");
        let done_bb = self.ctx.append_basic_block(f, "done");
        let exit = self.ctx.append_basic_block(f, "exit");
        self.builder.position_at_end(exit);
        let result_phi = self.builder.build_phi(self.i32t(), "errno")?;
        self.builder.position_at_end(fault);
        result_phi.add_incoming(&[(&self.i32t().const_int(21, false), fault)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(ioerr);
        let ie = self.wasi_errno(f)?;
        result_phi.add_incoming(&[(&ie, ioerr)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let iovs = p[1].into_int_value();
        let iovs_len = p[2].into_int_value();
        let sflags = p[3].into_int_value();
        let count_ptr = if write { p[4].into_int_value() } else { p[4].into_int_value() };
        let ro_flags_ptr = if write { None } else { Some(p[5].into_int_value()) };
        self.wasi_require_ptr(f, count_ptr, 4)?;
        if let Some(rf) = ro_flags_ptr {
            self.wasi_require_ptr(f, rf, 2)?;
        }
        let iovs_bytes64 = {
            let l64 = self.wasi_zext(iovs_len)?;
            self.builder
                .build_int_mul(l64, self.i64t().const_int(8, false), "ivb")?
        };
        let limit = self.mem_limit_i64()?;
        let ip64 = self.wasi_zext(iovs)?;
        let iend = self.builder.build_int_add(ip64, iovs_bytes64, "ivend")?;
        let in_range = self
            .builder
            .build_int_compare(IntPredicate::ULE, iend, limit, "iv_ok")?;
        self.builder
            .build_conditional_branch(in_range, loop_bb, fault)?;
        self.builder.position_at_end(loop_bb);
        let k_slot = self.builder.build_alloca(self.i32t(), "sk")?;
        let tot_slot = self.builder.build_alloca(self.i32t(), "st")?;
        self.builder.build_store(k_slot, self.i32t().const_int(0, false))?;
        self.builder.build_store(tot_slot, self.i32t().const_int(0, false))?;
        let loop2 = self.ctx.append_basic_block(f, "sloop");
        self.builder.build_unconditional_branch(loop2)?;
        self.builder.position_at_end(loop2);
        let k_now = self
            .builder
            .build_load(self.i32t(), k_slot, "skv")?
            .into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::ULT, k_now, iovs_len, "more")?;
        self.builder.build_conditional_branch(more, body, done_bb)?;
        self.builder.position_at_end(body);
        let koff = {
            let k64 = self.wasi_zext(k_now)?;
            let b = self
                .builder
                .build_int_mul(k64, self.i64t().const_int(8, false), "k8")?;
            self.builder.build_int_add(ip64, b, "koff")?
        };
        let gptr = self.load_guest_i32_at(koff, 0)?;
        let glen = self.load_guest_i32_at(koff, 4)?;
        let ok = self.range_ok(gptr, glen)?;
        self.wasi_require(f, ok, 21)?;
        let gp = self.wasi_guest_ptr(gptr)?;
        let gl64 = self.wasi_zext(glen)?;
        let msgflags = if write {
            self.wasi_flag(sflags, 1, 0x4000)?
        } else {
            let peek = self.wasi_flag(sflags, 1, 2)?;
            let waitall = self.wasi_flag(sflags, 2, 0x100)?;
            self.builder.build_or(peek, waitall, "msgfl")?
        };
        let io_fn = self.libc(if write { "send" } else { "recv" })?;
        let got = self.call_i64(
            io_fn,
            &[fd.into(), gp.into(), gl64.into(), msgflags.into()],
            "sock_io",
        )?;
        let neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            got,
            self.i64t().const_int(0, false),
            "sneg",
        )?;
        let accum = self.ctx.append_basic_block(f, "saccum");
        self.builder.build_conditional_branch(neg, ioerr, accum)?;
        self.builder.position_at_end(accum);
        let got32 = self.builder.build_int_truncate(got, self.i32t(), "sg32")?;
        let tot_now = self
            .builder
            .build_load(self.i32t(), tot_slot, "st_now")?
            .into_int_value();
        let tot2 = self.builder.build_int_add(tot_now, got32, "st2")?;
        self.builder.build_store(tot_slot, tot2)?;
        let k2 = self
            .builder
            .build_int_add(k_now, self.i32t().const_int(1, false), "sk2")?;
        self.builder.build_store(k_slot, k2)?;
        self.builder.build_unconditional_branch(loop2)?;
        self.builder.position_at_end(done_bb);
        let tot_final = self
            .builder
            .build_load(self.i32t(), tot_slot, "st_f")?
            .into_int_value();
        self.wasi_store_u32(count_ptr, 0, tot_final)?;
        if let Some(rf) = ro_flags_ptr {
            self.wasi_store_u16(rf, 0, self.i32t().const_int(0, false))?;
        }
        self.builder.build_unconditional_branch(exit)?;
        result_phi.add_incoming(&[(&self.i32t().const_int(0, false), done_bb)]);
        self.builder.position_at_end(exit);
        self.builder
            .build_return(Some(&result_phi.as_basic_value().into_int_value()))?;
        Ok(())
    }
    fn gen_wasi_sock_shutdown(&mut self, f: FunctionValue<'ctx>) -> LResult<()> {
        let entry = self.ctx.append_basic_block(f, "entry");
        self.builder.position_at_end(entry);
        let p = f.get_params();
        let fd = p[0].into_int_value();
        let how = p[1].into_int_value();
        let is_rd = self.builder.build_int_compare(
            IntPredicate::EQ,
            how,
            self.i32t().const_int(1, false),
            "rd",
        )?;
        let is_wr = self.builder.build_int_compare(
            IntPredicate::EQ,
            how,
            self.i32t().const_int(2, false),
            "wr",
        )?;
        let t1 = self
            .builder
            .build_select(
                is_rd,
                self.i32t().const_int(0, false),
                self.i32t().const_int(2, false),
                "sd1",
            )?
            .into_int_value();
        let t2 = self
            .builder
            .build_select(
                is_wr,
                self.i32t().const_int(1, false),
                t1,
                "sd2",
            )?
            .into_int_value();
        let shutdown = self.libc("shutdown")?;
        let rc = self.call_i32(shutdown, &[fd.into(), t2.into()], "shutdown")?;
        self.wasi_ret_neg(f, rc)
    }
    /// Same as `wasi_filestat_emit` but with a checked guest path already
    /// converted to a host C string; frees the string after statx returns.
    fn wasi_filestat_emit_path(
        &mut self,
        f: FunctionValue<'ctx>,
        dirfd: IntValue<'ctx>,
        cstr: PointerValue<'ctx>,
        follow: IntValue<'ctx>,
        out: IntValue<'ctx>,
    ) -> LResult<()> {
        self.wasi_require_ptr(f, out, 64)?;
        let stx = self
            .builder
            .build_alloca(self.i8t().array_type(256), "stx")?;
        let one = self.builder.build_int_compare(
            IntPredicate::NE,
            follow,
            self.i32t().const_int(0, false),
            "fl",
        )?;
        let flags = self
            .builder
            .build_select(
                one,
                self.i32t().const_int(0, false),
                self.i32t().const_int(0x100, false),
                "atfl",
            )?
            .into_int_value();
        let statx = self.libc("statx")?;
        let rc = self.call_i32(
            statx,
            &[
                dirfd.into(),
                cstr.into(),
                flags.into(),
                self.i32t().const_int(0x7ff, false).into(),
                stx.into(),
            ],
            "statx",
        )?;
        let free = self.libc("free")?;
        self.call_void(free, &[cstr.into()], "free_cstr")?;
        let ok_bb = self.ctx.append_basic_block(f, "stat_ok");
        let err_bb = self.ctx.append_basic_block(f, "stat_err");
        let bad = self.builder.build_int_compare(
            IntPredicate::NE,
            rc,
            self.i32t().const_int(0, false),
            "stat_bad",
        )?;
        self.builder.build_conditional_branch(bad, err_bb, ok_bb)?;
        self.builder.position_at_end(err_bb);
        let e = self.wasi_errno(f)?;
        self.builder.build_return(Some(&e))?;
        self.builder.position_at_end(ok_bb);
        let load_at = |this: &Self, ty: BasicTypeEnum<'ctx>, off: u64| -> LResult<BasicValueEnum<'ctx>> {
            let p = unsafe {
                this.builder.build_gep(
                    this.i8t(),
                    stx,
                    &[this.i64t().const_int(off, false).into()],
                    "stx_p",
                )
            }?;
            Ok(this.builder.build_load(ty, p, "stx_v")?)
        };
        let mode16 = load_at(self, self.ctx.i16_type().into(), 28)?.into_int_value();
        let mode = self.builder.build_int_z_extend(mode16, self.i32t(), "mode")?;
        let ftype = self.map_filetype(mode)?;
        let nlink = load_at(self, self.i32t().into(), 16)?.into_int_value();
        let ino = load_at(self, self.i64t().into(), 32)?.into_int_value();
        let size = load_at(self, self.i64t().into(), 40)?.into_int_value();
        let at_s = load_at(self, self.i64t().into(), 64)?.into_int_value();
        let at_ns = load_at(self, self.i64t().into(), 72)?.into_int_value();
        let mt_s = load_at(self, self.i64t().into(), 80)?.into_int_value();
        let mt_ns = load_at(self, self.i64t().into(), 88)?.into_int_value();
        let ct_s = load_at(self, self.i64t().into(), 96)?.into_int_value();
        let ct_ns = load_at(self, self.i64t().into(), 104)?.into_int_value();
        let billion = self.i64t().const_int(1_000_000_000, false);
        let at = self
            .builder
            .build_int_add(self.builder.build_int_mul(at_s, billion, "at")?, at_ns, "at2")?;
        let mt = self
            .builder
            .build_int_add(self.builder.build_int_mul(mt_s, billion, "mt")?, mt_ns, "mt2")?;
        let ct = self
            .builder
            .build_int_add(self.builder.build_int_mul(ct_s, billion, "ct")?, ct_ns, "ct2")?;
        let nlink64 = self.builder.build_int_z_extend(nlink, self.i64t(), "nl64")?;
        let ftype64 = self.builder.build_int_z_extend(ftype, self.i64t(), "ft64")?;
        self.wasi_store_u64(out, 0, self.i64t().const_int(0, false))?;
        self.wasi_store_u64(out, 8, ino)?;
        let ft8 = self.builder.build_int_truncate(ftype64, self.i8t(), "ft8")?;
        self.wasi_store(out, 16, self.i8t().into(), ft8.into())?;
        self.wasi_store_u64(out, 24, nlink64)?;
        self.wasi_store_u64(out, 32, size)?;
        self.wasi_store_u64(out, 40, at)?;
        self.wasi_store_u64(out, 48, mt)?;
        self.wasi_store_u64(out, 56, ct)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(())
    }

    /// Trap-convention wrappers around raw imports.
    fn gen_import_wrappers(&mut self) -> LResult<()> {
        let imports = self.info.imports.clone();
        for i in 0..imports.len() {
            let imp = &imports[i];
            let sig = self.sig_of(imp.type_idx)?.clone();
            let wrapper = self.func_values[i];
            let raw = self.import_values[i];
            let entry = self.ctx.append_basic_block(wrapper, "entry");
            self.builder.position_at_end(entry);
            let params = wrapper.get_params();
            // params[0] trap ptr (unused), params[1..1+n] guest args, last results ptr
            let mut args: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> = Vec::new();
            for (k, _) in sig.params.iter().enumerate() {
                args.push(params[1 + k].into());
            }
            let call = self.builder.build_call(raw, &args, "import_call")?;
            if let [single] = sig.results.as_slice() {
                let results_ty = self.ctx.struct_type(&[llvm_ty(self.ctx, *single)], false);
                let results_ptr = params[params.len() - 1].into_pointer_value();
                let field =
                    self.builder
                        .build_struct_gep(results_ty, results_ptr, 0, "res_field")?;
                let v = call.try_as_basic_value().basic().expect("import result");
                self.builder.build_store(field, v)?;
            }
            self.builder.build_return(None)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Function-body lowering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum FrameKind {
    Func,
    Block,
    Loop,
    If,
    Else,
    Try,
    TryTable,
}

#[derive(Debug, Clone)]
struct TtCatch {
    /// Tag matched (None = catch_all).
    tag: Option<u32>,
    /// Label depth relative to the frames outside the try_table block.
    label: u32,
    /// catch_ref / catch_all_ref: pass an exnref to the target label.
    is_ref: bool,
}

struct Frame<'ctx> {
    kind: FrameKind,
    params: Vec<WTy>,
    results: Vec<WTy>,
    base: usize,
    label_block: BasicBlock<'ctx>,
    label_phis: Vec<PhiValue<'ctx>>,
    label_edges: Vec<(Vec<BasicValueEnum<'ctx>>, BasicBlock<'ctx>)>,
    else_block: Option<BasicBlock<'ctx>>,
    entry_block: BasicBlock<'ctx>,
    start_values: Vec<BasicValueEnum<'ctx>>,
    /// Legacy EH: dispatch block for this try/catch frame.
    handler_bb: Option<BasicBlock<'ctx>>,
    /// Catch clauses `(tag, block)`; `None` tag is catch_all.
    catches: Vec<(Option<u32>, BasicBlock<'ctx>)>,
    /// True once lowering is inside a catch handler of this try frame.
    in_catch: bool,
    /// Legacy EH: when this try ends with `delegate`, exceptions from its body
    /// are forwarded to this block instead of being caught by this frame.
    delegate_bb: Option<BasicBlock<'ctx>>,
    /// Legacy EH: saved tag + payload of the exception caught by this try,
    /// used by `rethrow` to re-raise the same exception later.
    caught_save: Option<PointerValue<'ctx>>,
    /// try_table proposal: catch clauses attached to this frame.
    tt_catches: Vec<TtCatch>,
}

impl<'ctx> Frame<'ctx> {
    fn label_tys(&self) -> &[WTy] {
        if self.kind == FrameKind::Loop {
            &self.params
        } else {
            &self.results
        }
    }
}

struct FnState<'ctx> {
    func: FunctionValue<'ctx>,
    stack: Vec<BasicValueEnum<'ctx>>,
    frames: Vec<Frame<'ctx>>,
    locals: Vec<PointerValue<'ctx>>,
    locals_tys: Vec<WTy>,
    trap_ptr: PointerValue<'ctx>,
    results_ptr: PointerValue<'ctx>,
    prop_bb: BasicBlock<'ctx>,
    cur_bb: BasicBlock<'ctx>,
    terminated: bool,
    dead_until: Option<usize>,
    block_seq: u32,
}

impl<'ctx> FnState<'ctx> {
    fn dead(&self) -> bool {
        self.dead_until.is_some()
    }
    fn new_bb(&mut self, ctx: &'ctx Context, prefix: &str) -> BasicBlock<'ctx> {
        self.block_seq += 1;
        ctx.append_basic_block(self.func, &format!("{}_{}", prefix, self.block_seq))
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn pos(&self, st: &mut FnState<'ctx>, bb: BasicBlock<'ctx>) {
        self.builder.position_at_end(bb);
        st.cur_bb = bb;
        st.terminated = false;
    }
    /// Ensure the builder sits in a non-terminated block (create a fresh
    /// dead block after a terminator when needed).
    fn ensure_block(&mut self, st: &mut FnState<'ctx>) -> BasicBlock<'ctx> {
        if st.terminated {
            let bb = st.new_bb(self.ctx, "dead");
            self.builder.position_at_end(bb);
            st.cur_bb = bb;
            st.terminated = false;
        }
        st.cur_bb
    }
    fn push(&self, st: &mut FnState<'ctx>, v: BasicValueEnum<'ctx>) {
        st.stack.push(v);
    }
    fn pop_ty(&self, st: &mut FnState<'ctx>, ty: WTy) -> BasicValueEnum<'ctx> {
        st.stack.pop().unwrap_or_else(|| zero_val(self.ctx, ty))
    }
    fn pop_n(&self, st: &mut FnState<'ctx>, tys: &[WTy]) -> Vec<BasicValueEnum<'ctx>> {
        let mut out = Vec::with_capacity(tys.len());
        for t in tys.iter().rev() {
            out.push(self.pop_ty(st, *t));
        }
        out.reverse();
        out
    }
    fn peek_n(&self, st: &FnState<'ctx>, tys: &[WTy]) -> Vec<BasicValueEnum<'ctx>> {
        let n = tys.len();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let idx = st.stack.len().wrapping_sub(n - i);
            if idx < st.stack.len() {
                out.push(st.stack[idx]);
            } else {
                out.push(zero_val(self.ctx, tys[i]));
            }
        }
        out
    }
    /// Following ops are skipped until `frame` (by index) closes. The
    /// frame is the innermost frame containing the transfer: code after
    /// its End lands in a merge block that is reachable only via edges,
    /// so resuming there is sound even when the fallthrough path is
    /// unreachable (the block simply never executes).
    fn mark_dead(&self, st: &mut FnState<'ctx>, frame: usize) {
        st.dead_until = Some(frame);
    }
    /// Emit `store code; br prop` trap block entered conditionally.
    fn branch_or_trap(
        &mut self,
        st: &mut FnState<'ctx>,
        ok: IntValue<'ctx>,
        code: i32,
    ) -> LResult<()> {
        let trap_bb = st.new_bb(self.ctx, "trap");
        let cont_bb = st.new_bb(self.ctx, "cont");
        let pred = st.cur_bb;
        self.builder
            .build_conditional_branch(ok, cont_bb, trap_bb)?;
        st.terminated = true;
        self.builder.position_at_end(trap_bb);
        st.cur_bb = trap_bb;
        st.terminated = false;
        self.builder.build_store(
            st.trap_ptr,
            self.i32t().const_int(code as u32 as u64, false),
        )?;
        self.builder.build_unconditional_branch(st.prop_bb)?;
        let _ = pred;
        self.pos(st, cont_bb);
        Ok(())
    }
    /// Unconditional trap (unreachable/div checks use branch_or_trap).
    fn emit_trap(&mut self, st: &mut FnState<'ctx>, code: i32) -> LResult<()> {
        self.builder.build_store(
            st.trap_ptr,
            self.i32t().const_int(code as u32 as u64, false),
        )?;
        self.builder.build_unconditional_branch(st.prop_bb)?;
        st.terminated = true;
        let top = st.frames.len() - 1;
        self.mark_dead(st, top);
        Ok(())
    }
    /// After a trap-convention call: if the shared trap cell is set,
    /// propagate to this function's exit (the callee already stored the
    /// code through the same pointer).
    fn check_trap_propagate(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let flag = self
            .builder
            .build_load(self.i32t(), st.trap_ptr, "trap_flag")?
            .into_int_value();
        let trapped = self.builder.build_int_compare(
            IntPredicate::NE,
            flag,
            self.i32t().const_int(0, false),
            "trapped",
        )?;
        let cont_bb = st.new_bb(self.ctx, "after_call");
        self.builder
            .build_conditional_branch(trapped, st.prop_bb, cont_bb)?;
        st.terminated = true;
        self.pos(st, cont_bb);
        Ok(())
    }

    // --- Legacy exception handling (tag-based try/catch/throw) -----------
    //
    // Unwinding is user-space: a module-level `exc_tag` global holds the
    // active thrown tag (u32::MAX = none) and `exc_payload` holds up to eight
    // 64-bit argument slots. A throw branches to the nearest lexical catch
    // dispatcher in the current function, or to the function's propagate
    // block (which returns zero results) so callers observe the flag after
    // the call. Every call site checks the flag and continues propagation.
    // `wasi-libc` setjmp/longjmp (built with `-mllvm -wasm-enable-sjlj`) uses
    // tag 0 with one i32 jmp_buf pointer, which this lowering supports.

    fn exc_tag_ptr(&self) -> PointerValue<'ctx> {
        self.exc_tag.as_pointer_value()
    }
    fn exc_payload_base(&mut self) -> LResult<PointerValue<'ctx>> {
        let p = self.exc_payload.as_pointer_value();
        let cast = self.builder.build_pointer_cast(
            p,
            self.i64t().ptr_type(inkwell::AddressSpace::default()),
            "exc_payload_p",
        )?;
        Ok(cast)
    }
    fn exc_payload_slot(&mut self, idx: u64) -> LResult<PointerValue<'ctx>> {
        let base = self.exc_payload_base()?;
        Ok(unsafe {
            self.builder.build_gep(
                self.i64t(),
                base,
                &[self.i64t().const_int(idx, false).into()],
                "exc_slot",
            )
        }?)
    }
    fn exc_pack_arg(&mut self, v: BasicValueEnum<'ctx>) -> LResult<IntValue<'ctx>> {
        Ok(match v {
            BasicValueEnum::IntValue(i) => {
                if i.get_type().get_bit_width() < 64 {
                    self.builder.build_int_z_extend(i, self.i64t(), "exc_ze")?
                } else {
                    i
                }
            }
            BasicValueEnum::FloatValue(f) => {
                if f.get_type() == self.ctx.f32_type() {
                    let b = self.builder.build_bit_cast(f, self.i32t(), "exc_f32b")?;
                    let i = b.into_int_value();
                    self.builder.build_int_z_extend(i, self.i64t(), "exc_f32z")?
                } else {
                    self.builder.build_bit_cast(f, self.i64t(), "exc_f64b")?.into_int_value()
                }
            }
            BasicValueEnum::PointerValue(p) => {
                self.builder.build_ptr_to_int(p, self.i64t(), "exc_ptr")?
            }
            _ => self.i64t().const_int(0, false),
        })
    }
    fn exc_unpack_arg(&mut self, raw: IntValue<'ctx>, ty: WTy) -> LResult<BasicValueEnum<'ctx>> {
        Ok(match ty {
            WTy::I32 => {
                let t = self.builder.build_int_truncate(raw, self.i32t(), "exc_i32")?;
                t.into()
            }
            WTy::I64 => raw.into(),
            WTy::F32 => {
                let t = self.builder.build_int_truncate(raw, self.i32t(), "exc_f32t")?;
                self.builder.build_bit_cast(t, self.ctx.f32_type(), "exc_f32")?
            }
            WTy::F64 => self.builder.build_bit_cast(raw, self.ctx.f64_type(), "exc_f64")?,
            WTy::GcRef | WTy::ExnRef => {
                self.builder.build_int_to_ptr(raw, self.i8pt(), "exc_ref")?.into()
            }
            WTy::FuncRef => {
                let t = self.builder.build_int_truncate(raw, self.i32t(), "exc_funcref")?;
                t.into()
            }
            _ => self.i32t().const_int(0, false).into(),
        })
    }
    fn exc_store(&mut self, tag_index: u32, args: &[BasicValueEnum<'ctx>]) -> LResult<()> {
        if args.len() > 8 {
            return type_err(
                "lower",
                format!("exception tag {tag_index} has {} params; max 8", args.len()),
            );
        }
        self.builder.build_store(
            self.exc_tag_ptr(),
            self.i32t().const_int(tag_index as u64, false),
        )?;
        for (i, a) in args.iter().enumerate() {
            let packed = self.exc_pack_arg(*a)?;
            let slot = self.exc_payload_slot(i as u64)?;
            self.builder.build_store(slot, packed)?;
        }
        Ok(())
    }
    fn exc_clear(&mut self) -> LResult<()> {
        self.builder.build_store(
            self.exc_tag_ptr(),
            self.i32t().const_int(u32::MAX as u64, false),
        )?;
        Ok(())
    }
    fn exc_load_args(&mut self, tag_index: u32) -> LResult<Vec<BasicValueEnum<'ctx>>> {
        let sig_idx = *self
            .info
            .tags
            .get(tag_index as usize)
            .ok_or_else(|| LowerError::validate(format!("throw of unknown tag {tag_index}")))?;
        let params = self.sig_of(sig_idx)?.params.clone();
        let mut out = Vec::with_capacity(params.len());
        for (i, ty) in params.iter().enumerate() {
            let slot = self.exc_payload_slot(i as u64)?;
            let raw = self
                .builder
                .build_load(self.i64t(), slot, "exc_arg")?
                .into_int_value();
            out.push(self.exc_unpack_arg(raw, *ty)?);
        }
        Ok(out)
    }
    /// Nearest enclosing catch dispatcher, or the function propagate block.
    fn exc_target_bb(&self, st: &FnState<'ctx>) -> BasicBlock<'ctx> {
        for fr in st.frames.iter().rev() {
            if matches!(fr.kind, FrameKind::Try | FrameKind::TryTable) && !fr.in_catch {
                if let Some(h) = fr.handler_bb {
                    return h;
                }
            }
        }
        st.prop_bb
    }
    /// Exception target outside the frame at index `below` (used by rethrow
    /// and by try_table handlers, which must not re-enter their own frame).
    fn exc_target_below(&self, st: &FnState<'ctx>, below: usize) -> BasicBlock<'ctx> {
        for fr in st.frames[..below].iter().rev() {
            if matches!(fr.kind, FrameKind::Try | FrameKind::TryTable) && !fr.in_catch {
                if let Some(h) = fr.handler_bb {
                    return h;
                }
            }
        }
        st.prop_bb
    }
    /// Save the active exception tag + payload into a fresh stack alloca
    /// (`[9 x i64]`, slot 8 = tag) so `rethrow` can restore it later.
    fn exc_save_caught(&mut self) -> LResult<PointerValue<'ctx>> {
        let arr_ty = self.i64t().array_type(9);
        let slot = self.builder.build_alloca(arr_ty, "exc_save")?;
        let p = self.builder.build_pointer_cast(
            slot,
            self.i64t().ptr_type(inkwell::AddressSpace::default()),
            "exc_save_p",
        )?;
        let tag = self
            .builder
            .build_load(self.i32t(), self.exc_tag_ptr(), "exc_save_tag")?
            .into_int_value();
        let tag64 = self
            .builder
            .build_int_z_extend(tag, self.i64t(), "exc_save_tag64")?;
        let tag_slot = unsafe {
            self.builder.build_gep(
                self.i64t(),
                p,
                &[self.i64t().const_int(8, false).into()],
                "exc_save_tagp",
            )
        }?;
        self.builder.build_store(tag_slot, tag64)?;
        for i in 0..8u64 {
            let src = self.exc_payload_slot(i)?;
            let v = self
                .builder
                .build_load(self.i64t(), src, "exc_save_v")?
                .into_int_value();
            let dst = unsafe {
                self.builder.build_gep(
                    self.i64t(),
                    p,
                    &[self.i64t().const_int(i, false).into()],
                    "exc_save_p_slot",
                )
            }?;
            self.builder.build_store(dst, v)?;
        }
        Ok(slot)
    }
    /// Restore a saved exception (see `exc_save_caught`) into the active
    /// exception globals.
    fn exc_restore_caught(&mut self, slot: PointerValue<'ctx>) -> LResult<()> {
        let p = self.builder.build_pointer_cast(
            slot,
            self.i64t().ptr_type(inkwell::AddressSpace::default()),
            "exc_restore_p",
        )?;
        for i in 0..8u64 {
            let src = unsafe {
                self.builder.build_gep(
                    self.i64t(),
                    p,
                    &[self.i64t().const_int(i, false).into()],
                    "exc_restore_slot",
                )
            }?;
            let v = self
                .builder
                .build_load(self.i64t(), src, "exc_restore_v")?
                .into_int_value();
            let dst = self.exc_payload_slot(i)?;
            self.builder.build_store(dst, v)?;
        }
        let tag_slot = unsafe {
            self.builder.build_gep(
                self.i64t(),
                p,
                &[self.i64t().const_int(8, false).into()],
                "exc_restore_tagp",
            )
        }?;
        let tag64 = self
            .builder
            .build_load(self.i64t(), tag_slot, "exc_restore_tag64")?
            .into_int_value();
        let tag = self
            .builder
            .build_int_truncate(tag64, self.i32t(), "exc_restore_tag")?;
        self.builder.build_store(self.exc_tag_ptr(), tag)?;
        Ok(())
    }
    /// Allocate a heap exception record (`[9 x i64]`, slot 8 = tag) and copy
    /// the active exception into it. The returned i8* is an `exnref` value.
    fn exc_record_from_globals(&mut self) -> LResult<PointerValue<'ctx>> {
        let malloc = self.libc("malloc")?;
        let rec = self.call_ptr(
            malloc,
            &[self.i64t().const_int(72, false).into()],
            "exc_rec",
        )?;
        let p = self.builder.build_pointer_cast(
            rec,
            self.i64t().ptr_type(inkwell::AddressSpace::default()),
            "exc_rec_p",
        )?;
        let tag = self
            .builder
            .build_load(self.i32t(), self.exc_tag_ptr(), "exc_rec_tag")?
            .into_int_value();
        let tag64 = self
            .builder
            .build_int_z_extend(tag, self.i64t(), "exc_rec_tag64")?;
        let tag_slot = unsafe {
            self.builder.build_gep(
                self.i64t(),
                p,
                &[self.i64t().const_int(8, false).into()],
                "exc_rec_tagp",
            )
        }?;
        self.builder.build_store(tag_slot, tag64)?;
        for i in 0..8u64 {
            let src = self.exc_payload_slot(i)?;
            let v = self
                .builder
                .build_load(self.i64t(), src, "exc_rec_v")?
                .into_int_value();
            let dst = unsafe {
                self.builder.build_gep(
                    self.i64t(),
                    p,
                    &[self.i64t().const_int(i, false).into()],
                    "exc_rec_slot",
                )
            }?;
            self.builder.build_store(dst, v)?;
        }
        Ok(rec)
    }
    /// Load an exception record (an `exnref` value) back into the active
    /// exception globals.
    fn exc_record_load(&mut self, rec: PointerValue<'ctx>) -> LResult<()> {
        let p = self.builder.build_pointer_cast(
            rec,
            self.i64t().ptr_type(inkwell::AddressSpace::default()),
            "exc_unp",
        )?;
        for i in 0..8u64 {
            let src = unsafe {
                self.builder.build_gep(
                    self.i64t(),
                    p,
                    &[self.i64t().const_int(i, false).into()],
                    "exc_unp_slot",
                )
            }?;
            let v = self
                .builder
                .build_load(self.i64t(), src, "exc_unp_v")?
                .into_int_value();
            let dst = self.exc_payload_slot(i)?;
            self.builder.build_store(dst, v)?;
        }
        let tag_slot = unsafe {
            self.builder.build_gep(
                self.i64t(),
                p,
                &[self.i64t().const_int(8, false).into()],
                "exc_unp_tagp",
            )
        }?;
        let tag64 = self
            .builder
            .build_load(self.i64t(), tag_slot, "exc_unp_tag64")?
            .into_int_value();
        let tag = self
            .builder
            .build_int_truncate(tag64, self.i32t(), "exc_unp_tag")?;
        self.builder.build_store(self.exc_tag_ptr(), tag)?;
        Ok(())
    }
    /// After a call: if an exception is in flight, unwind to the nearest
    /// catch dispatcher (or propagate out of the function).
    fn check_exception_propagate(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        if self.info.tags.is_empty() {
            return Ok(());
        }
        let tag = self
            .builder
            .build_load(self.i32t(), self.exc_tag_ptr(), "exc_flag")?
            .into_int_value();
        let thrown = self.builder.build_int_compare(
            IntPredicate::NE,
            tag,
            self.i32t().const_int(u32::MAX as u64, false),
            "exc_set",
        )?;
        let target = self.exc_target_bb(st);
        let cont_bb = st.new_bb(self.ctx, "exc_cont");
        self.builder
            .build_conditional_branch(thrown, target, cont_bb)?;
        st.terminated = true;
        self.pos(st, cont_bb);
        Ok(())
    }

    fn finalize_phis(
        &self,
        phis: &[PhiValue<'ctx>],
        edges: &[(Vec<BasicValueEnum<'ctx>>, BasicBlock<'ctx>)],
        tys: &[WTy],
    ) -> LResult<()> {
        if phis.is_empty() {
            return Ok(());
        }
        for (i, phi) in phis.iter().enumerate() {
            let incoming: Vec<(BasicValueEnum<'ctx>, BasicBlock<'ctx>)> =
                edges.iter().map(|(vals, pred)| (vals[i], *pred)).collect();
            if incoming.is_empty() {
                return type_err(
                    "lower",
                    format!("internal: phi {i} has no incoming edges (tys={tys:?})"),
                );
            }
            // PhiValue::add_incoming takes (&dyn BasicValue, block) pairs.
            let pairs: Vec<(&dyn BasicValue<'ctx>, BasicBlock<'ctx>)> = incoming
                .iter()
                .map(|(v, b)| (v as &dyn BasicValue<'ctx>, *b))
                .collect();
            phi.add_incoming(&pairs);
        }
        Ok(())
    }

    fn resolve_blockty(&self, bt: wasmparser::BlockType) -> LResult<(Vec<WTy>, Vec<WTy>)> {
        use wasmparser::BlockType;
        match bt {
            BlockType::Empty => Ok((Vec::new(), Vec::new())),
            BlockType::Type(t) => Ok((Vec::new(), vec![val_ty_with(t, &self.info.types)])),
            BlockType::FuncType(idx) => {
                let s = self.sig_of(idx)?;
                Ok((s.params.clone(), s.results.clone()))
            }
        }
    }

    fn enter_block(
        &mut self,
        st: &mut FnState<'ctx>,
        kind: FrameKind,
        params: Vec<WTy>,
        results: Vec<WTy>,
    ) -> LResult<()> {
        let pred = self.ensure_block(st);
        let start_values = self.pop_n(st, &params);
        let base = st.stack.len();
        match kind {
            FrameKind::Loop => {
                let header = st.new_bb(self.ctx, "loop");
                self.builder.build_unconditional_branch(header)?;
                st.terminated = true;
                self.pos(st, header);
                let mut phis = Vec::new();
                for (i, t) in params.iter().enumerate() {
                    let phi = self
                        .builder
                        .build_phi(llvm_ty(self.ctx, *t), &format!("lp{i}"))?;
                    phis.push(phi);
                }
                let entry_edge = (start_values.clone(), pred);
                let header_vals: Vec<BasicValueEnum<'ctx>> =
                    phis.iter().map(|p| p.as_basic_value()).collect();
                st.frames.push(Frame {
                    kind,
                    params,
                    results,
                    base,
                    label_block: header,
                    label_phis: phis,
                    label_edges: vec![entry_edge],
                    else_block: None,
                    entry_block: pred,
                    start_values,
                    handler_bb: None,
            delegate_bb: None,
                    catches: Vec::new(),
                    in_catch: false,
                    caught_save: None,
                    tt_catches: Vec::new(),
                });
                for v in header_vals {
                    st.stack.push(v);
                }
            }
            FrameKind::Block => {
                let header = st.new_bb(self.ctx, "block");
                let merge = st.new_bb(self.ctx, "merge");
                self.builder.build_unconditional_branch(header)?;
                st.terminated = true;
                // merge phis first (merge block is empty)
                self.pos(st, merge);
                let mut merge_phis = Vec::new();
                for (i, t) in results.iter().enumerate() {
                    merge_phis.push(
                        self.builder
                            .build_phi(llvm_ty(self.ctx, *t), &format!("mp{i}"))?,
                    );
                }
                self.pos(st, header);
                let mut param_phis = Vec::new();
                for (i, t) in params.iter().enumerate() {
                    let phi = self
                        .builder
                        .build_phi(llvm_ty(self.ctx, *t), &format!("bp{i}"))?;
                    phi.add_incoming(&[(&start_values[i] as &dyn BasicValue<'ctx>, pred)]);
                    param_phis.push(phi);
                }
                let header_vals: Vec<BasicValueEnum<'ctx>> =
                    param_phis.iter().map(|p| p.as_basic_value()).collect();
                st.frames.push(Frame {
                    kind,
                    params,
                    results,
                    base,
                    label_block: merge,
                    label_phis: merge_phis,
                    label_edges: Vec::new(),
                    else_block: None,
                    entry_block: pred,
                    start_values,
                    handler_bb: None,
            delegate_bb: None,
                    catches: Vec::new(),
                    in_catch: false,
                    caught_save: None,
                    tt_catches: Vec::new(),
                });
                for v in header_vals {
                    st.stack.push(v);
                }
            }
            _ => unreachable!("enter_block is for Block/Loop"),
        }
        Ok(())
    }

    fn enter_if(
        &mut self,
        st: &mut FnState<'ctx>,
        params: Vec<WTy>,
        results: Vec<WTy>,
    ) -> LResult<()> {
        let pred = self.ensure_block(st);
        let cond_v = self.pop_ty(st, WTy::I32);
        let cond_i = as_int(cond_v);
        let start_values = self.pop_n(st, &params);
        let base = st.stack.len();
        let then_bb = st.new_bb(self.ctx, "then");
        let else_bb = st.new_bb(self.ctx, "else");
        let merge = st.new_bb(self.ctx, "ifmerge");
        // merge phis first
        self.pos(st, merge);
        let mut merge_phis = Vec::new();
        for (i, t) in results.iter().enumerate() {
            merge_phis.push(
                self.builder
                    .build_phi(llvm_ty(self.ctx, *t), &format!("ip{i}"))?,
            );
        }
        self.pos(st, pred);
        let cond_b = self.builder.build_int_compare(
            IntPredicate::NE,
            cond_i,
            self.i32t().const_int(0, false),
            "ifcond",
        )?;
        self.builder
            .build_conditional_branch(cond_b, then_bb, else_bb)?;
        st.terminated = true;
        self.pos(st, then_bb);
        let mut param_phis = Vec::new();
        for (i, t) in params.iter().enumerate() {
            let phi = self
                .builder
                .build_phi(llvm_ty(self.ctx, *t), &format!("tp{i}"))?;
            phi.add_incoming(&[(&start_values[i] as &dyn BasicValue<'ctx>, pred)]);
            param_phis.push(phi);
        }
        let then_vals: Vec<BasicValueEnum<'ctx>> =
            param_phis.iter().map(|p| p.as_basic_value()).collect();
        st.frames.push(Frame {
            kind: FrameKind::If,
            params,
            results,
            base,
            label_block: merge,
            label_phis: merge_phis,
            label_edges: Vec::new(),
            else_block: Some(else_bb),
            entry_block: pred,
            start_values,
            handler_bb: None,
            delegate_bb: None,
            catches: Vec::new(),
            in_catch: false,
            caught_save: None,
            tt_catches: Vec::new(),
        });
        for v in then_vals {
            st.stack.push(v);
        }
        Ok(())
    }

    fn enter_try(
        &mut self,
        st: &mut FnState<'ctx>,
        params: Vec<WTy>,
        results: Vec<WTy>,
    ) -> LResult<()> {
        let pred = self.ensure_block(st);
        let start_values = self.pop_n(st, &params);
        let base = st.stack.len();
        let header = st.new_bb(self.ctx, "try");
        let merge = st.new_bb(self.ctx, "trymerge");
        let handler_bb = st.new_bb(self.ctx, "tryhandler");
        self.builder.build_unconditional_branch(header)?;
        st.terminated = true;
        self.pos(st, merge);
        let mut merge_phis = Vec::new();
        for (i, t) in results.iter().enumerate() {
            merge_phis.push(
                self.builder
                    .build_phi(llvm_ty(self.ctx, *t), &format!("tmerge{i}"))?,
            );
        }
        self.pos(st, header);
        let mut param_phis = Vec::new();
        for (i, t) in params.iter().enumerate() {
            let phi = self
                .builder
                .build_phi(llvm_ty(self.ctx, *t), &format!("tp{i}"))?;
            phi.add_incoming(&[(&start_values[i] as &dyn BasicValue<'ctx>, pred)]);
            param_phis.push(phi);
        }
        let header_vals: Vec<BasicValueEnum<'ctx>> =
            param_phis.iter().map(|p| p.as_basic_value()).collect();
        st.frames.push(Frame {
            kind: FrameKind::Try,
            params,
            results,
            base,
            label_block: merge,
            label_phis: merge_phis,
            label_edges: Vec::new(),
            else_block: None,
            entry_block: pred,
            start_values,
            handler_bb: Some(handler_bb),
            delegate_bb: None,
            catches: Vec::new(),
            in_catch: false,
            caught_save: None,
            tt_catches: Vec::new(),
        });
        for v in header_vals {
            st.stack.push(v);
        }
        Ok(())
    }

    /// Finish the current try/catch arm and start a catch arm (`tag == None`
    /// is catch_all). The catch body receives the tag params on the stack.
    fn do_catch(&mut self, st: &mut FnState<'ctx>, tag: Option<u32>) -> LResult<()> {
        let frame_idx = st.frames.len() - 1;
        if st.frames[frame_idx].kind != FrameKind::Try {
            return type_err("validate", "catch without a matching try");
        }
        let (results, base, merge) = {
            let fr = &st.frames[frame_idx];
            (fr.results.clone(), fr.base, fr.label_block)
        };
        if !st.dead() {
            let pred = self.ensure_block(st);
            let vals = self.pop_n(st, &results);
            st.frames[frame_idx].label_edges.push((vals, pred));
            self.builder.build_unconditional_branch(merge)?;
            st.terminated = true;
        }
        let catch_bb = st.new_bb(self.ctx, "catch");
        st.frames[frame_idx].catches.push((tag, catch_bb));
        st.frames[frame_idx].in_catch = true;
        if st.dead_until == Some(frame_idx) {
            st.dead_until = None;
        }
        self.pos(st, catch_bb);
        st.stack.truncate(base);
        if let Some(t) = tag {
            let args = self.exc_load_args(t)?;
            for a in args {
                st.stack.push(a);
            }
        }
        // Keep the caught exception for a later `rethrow` in this arm.
        let saved = self.exc_save_caught()?;
        st.frames[frame_idx].caught_save = Some(saved);
        self.exc_clear()?;
        Ok(())
    }

    /// `try_table bt (catch ...)`: a block whose body is inside an exception
    /// handler. Exceptions that reach the frame are matched against the
    /// catch clauses at close time and branch to the target label (located
    /// outside this frame, per the validator).
    fn enter_try_table(
        &mut self,
        st: &mut FnState<'ctx>,
        params: Vec<WTy>,
        results: Vec<WTy>,
        catches: Vec<TtCatch>,
    ) -> LResult<()> {
        let pred = self.ensure_block(st);
        let start_values = self.pop_n(st, &params);
        let base = st.stack.len();
        let header = st.new_bb(self.ctx, "ttbody");
        let merge = st.new_bb(self.ctx, "ttmerge");
        let handler_bb = st.new_bb(self.ctx, "tthandler");
        self.builder.build_unconditional_branch(header)?;
        st.terminated = true;
        self.pos(st, merge);
        let mut merge_phis = Vec::new();
        for (i, t) in results.iter().enumerate() {
            merge_phis.push(
                self.builder
                    .build_phi(llvm_ty(self.ctx, *t), &format!("ttm{i}"))?,
            );
        }
        self.pos(st, header);
        let mut param_phis = Vec::new();
        for (i, t) in params.iter().enumerate() {
            let phi = self
                .builder
                .build_phi(llvm_ty(self.ctx, *t), &format!("ttp{i}"))?;
            phi.add_incoming(&[(&start_values[i] as &dyn BasicValue<'ctx>, pred)]);
            param_phis.push(phi);
        }
        let header_vals: Vec<BasicValueEnum<'ctx>> =
            param_phis.iter().map(|p| p.as_basic_value()).collect();
        st.frames.push(Frame {
            kind: FrameKind::TryTable,
            params,
            results,
            base,
            label_block: merge,
            label_phis: merge_phis,
            label_edges: Vec::new(),
            else_block: None,
            entry_block: pred,
            start_values,
            handler_bb: Some(handler_bb),
            delegate_bb: None,
            catches: Vec::new(),
            in_catch: false,
            caught_save: None,
            tt_catches: catches,
        });
        for v in header_vals {
            st.stack.push(v);
        }
        Ok(())
    }

    /// Emit the catch dispatch of a try_table frame. Runs after the frame
    /// has been popped so catch labels resolve in the outer frame stack.
    fn emit_try_table_handler(
        &mut self,
        st: &mut FnState<'ctx>,
        handler_bb: BasicBlock<'ctx>,
        catches: &[TtCatch],
    ) -> LResult<()> {
        let mut cur_bb = handler_bb;
        let mut dispatch_done = false;
        for c in catches {
            if dispatch_done {
                break;
            }
            if c.label as usize >= st.frames.len() {
                return type_err(
                    "validate",
                    format!("try_table catch label {} out of range", c.label),
                );
            }
            let tf = st.frames.len() - 1 - c.label as usize;
            let target_block = st.frames[tf].label_block;
            let expected = st.frames[tf].label_tys().to_vec();
            let match_bb = st.new_bb(self.ctx, "ttmatch");
            self.pos(st, cur_bb);
            let mut next_bb = None;
            match c.tag {
                Some(t) => {
                    let cur = self
                        .builder
                        .build_load(self.i32t(), self.exc_tag_ptr(), "tt_tag")?
                        .into_int_value();
                    let is_t = self.builder.build_int_compare(
                        IntPredicate::EQ,
                        cur,
                        self.i32t().const_int(t as u64, false),
                        "tt_cmp",
                    )?;
                    let nb = st.new_bb(self.ctx, "ttnext");
                    self.builder.build_conditional_branch(is_t, match_bb, nb)?;
                    next_bb = Some(nb);
                }
                None => {
                    self.builder.build_unconditional_branch(match_bb)?;
                    dispatch_done = true;
                }
            }
            // Build the caught values and branch to the target label.
            self.pos(st, match_bb);
            let mut vals: Vec<BasicValueEnum<'ctx>> = Vec::new();
            if let Some(t) = c.tag {
                let args = self.exc_load_args(t)?;
                vals.extend(args);
            }
            if c.is_ref {
                let rec = self.exc_record_from_globals()?;
                vals.push(rec.into());
            }
            if vals.len() != expected.len() {
                return type_err(
                    "lower",
                    format!(
                        "try_table catch produces {} values but label {} expects {}",
                        vals.len(),
                        c.label,
                        expected.len()
                    ),
                );
            }
            let pred = st.cur_bb;
            st.frames[tf].label_edges.push((vals, pred));
            self.exc_clear()?;
            self.builder.build_unconditional_branch(target_block)?;
            st.terminated = true;
            if let Some(nb) = next_bb {
                cur_bb = nb;
            }
        }
        if !dispatch_done {
            let outer = self.exc_target_below(st, st.frames.len());
            self.pos(st, cur_bb);
            self.builder.build_unconditional_branch(outer)?;
            st.terminated = true;
        }
        Ok(())
    }

    /// Legacy EH `delegate l`: finish this try like `end`, but exceptions in
    /// its body go to the handler of the enclosing frame at relative depth `l`
    /// (per the legacy spec, `l` is relative to the try's parent frame). If
    /// that frame is not a try, continue outward to the nearest try or the
    /// function propagate block.
    fn do_delegate(&mut self, st: &mut FnState<'ctx>, relative_depth: u32) -> LResult<()> {
        let frame_idx = st.frames.len() - 1;
        if st.frames[frame_idx].kind != FrameKind::Try {
            return type_err("validate", "delegate without a matching try");
        }
        let parent_len = frame_idx;
        let depth = relative_depth as usize;
        let mut target = st.prop_bb;
        if parent_len > 0 && depth < parent_len {
            let start = parent_len - 1 - depth;
            for i in (0..=start).rev() {
                let fr = &st.frames[i];
                if fr.kind == FrameKind::Try && !fr.in_catch {
                    if let Some(h) = fr.handler_bb {
                        target = h;
                        break;
                    }
                }
            }
        }
        st.frames[frame_idx].delegate_bb = Some(target);
        self.close_frame(st)
    }

    fn do_else(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let frame_idx = st.frames.len() - 1;
        if st.frames[frame_idx].kind != FrameKind::If {
            return type_err("validate", "else without a matching if");
        }
        let (results, base, else_bb, entry_block, start_values, merge) = {
            let fr = &st.frames[frame_idx];
            (
                fr.results.clone(),
                fr.base,
                fr.else_block.expect("if frame has else block"),
                fr.entry_block,
                fr.start_values.clone(),
                fr.label_block,
            )
        };
        if !st.dead() {
            let pred = self.ensure_block(st);
            let vals = self.pop_n(st, &results);
            st.frames[frame_idx].label_edges.push((vals, pred));
            self.builder.build_unconditional_branch(merge)?;
            st.terminated = true;
        }
        if st.dead() && !st.terminated {
            self.builder.build_unreachable()?;
            st.terminated = true;
        }
        self.pos(st, else_bb);
        // The else arm is reachable from the if condition even when the then
        // arm ended with a branch/return; clear any dead-region marker.
        st.dead_until = None;
        let mut phis = Vec::new();
        for (i, t) in st.frames[frame_idx].params.clone().iter().enumerate() {
            let phi = self
                .builder
                .build_phi(llvm_ty(self.ctx, *t), &format!("ep{i}"))?;
            phi.add_incoming(&[(&start_values[i] as &dyn BasicValue<'ctx>, entry_block)]);
            phis.push(phi);
        }
        let else_vals: Vec<BasicValueEnum<'ctx>> =
            phis.iter().map(|p| p.as_basic_value()).collect();
        st.stack.truncate(base);
        for v in else_vals {
            st.stack.push(v);
        }
        st.frames[frame_idx].kind = FrameKind::Else;
        Ok(())
    }

    fn do_br(
        &mut self,
        st: &mut FnState<'ctx>,
        depth: u32,
        cond: Option<BasicValueEnum<'ctx>>,
    ) -> LResult<()> {
        let len = st.frames.len();
        if (depth as usize) >= len {
            return type_err("validate", format!("br depth {depth} out of range"));
        }
        let tf = len - 1 - depth as usize;
        let (label_block, arity_tys) = {
            let fr = &st.frames[tf];
            (fr.label_block, fr.label_tys().to_vec())
        };
        let pred = self.ensure_block(st);
        let vals = if st.dead() {
            arity_tys.iter().map(|t| zero_val(self.ctx, *t)).collect()
        } else {
            self.peek_n(st, &arity_tys)
        };
        match cond {
            None => {
                // Record even in dead regions: the emitted branch makes
                // this block a predecessor of the label, and its phis
                // need an incoming for every predecessor.
                st.frames[tf].label_edges.push((vals, pred));
                self.builder.build_unconditional_branch(label_block)?;
                st.terminated = true;
                self.mark_dead(st, len - 1);
            }
            Some(c) => {
                if st.dead() {
                    // dead br_if: no edge, no branch needed
                    return Ok(());
                }
                let fall = st.new_bb(self.ctx, "brfall");
                let cond_i = as_int(c);
                let cond_b = self.builder.build_int_compare(
                    IntPredicate::NE,
                    cond_i,
                    self.i32t().const_int(0, false),
                    "brcond",
                )?;
                st.frames[tf].label_edges.push((vals, pred));
                self.builder
                    .build_conditional_branch(cond_b, label_block, fall)?;
                st.terminated = true;
                self.pos(st, fall);
            }
        }
        Ok(())
    }

    fn close_frame(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let frame = st.frames.pop().expect("frame to close");
        let was_target = st.dead_until == Some(st.frames.len());
        let dead_at_close = st.dead();
        match frame.kind {
            FrameKind::Loop => {
                // finalize header phis: entry edge was recorded at
                // creation into label_phis directly; br edges collected.
                // (entry edge is in label_edges? No - header phis got the
                // entry incoming at creation; label_edges holds only brs.
                // add_incoming appends, so finalize with br edges only.)
                self.finalize_phis(&frame.label_phis, &frame.label_edges, &frame.params)?;
                let vals = if dead_at_close {
                    frame
                        .results
                        .iter()
                        .map(|t| zero_val(self.ctx, *t))
                        .collect::<Vec<_>>()
                } else {
                    self.pop_n(st, &frame.results)
                };
                st.stack.truncate(frame.base);
                for v in vals {
                    st.stack.push(v);
                }
            }
            FrameKind::Block | FrameKind::Else | FrameKind::If | FrameKind::Try | FrameKind::TryTable => {
                let mut edges = frame.label_edges.clone();
                if !dead_at_close {
                    let pred = self.ensure_block(st);
                    let vals = self.pop_n(st, &frame.results);
                    edges.push((vals, pred));
                    self.builder.build_unconditional_branch(frame.label_block)?;
                    st.terminated = true;
                } else if !st.terminated {
                    self.builder.build_unreachable()?;
                    st.terminated = true;
                }
                if frame.kind == FrameKind::If {
                    // no else: false edge from else_bb carries params==results
                    let else_bb = frame.else_block.expect("if else bb");
                    self.pos(st, else_bb);
                    let vals: Vec<BasicValueEnum<'ctx>> = frame
                        .results
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            frame
                                .start_values
                                .get(i)
                                .copied()
                                .unwrap_or_else(|| zero_val(self.ctx, *t))
                        })
                        .collect();
                    edges.push((vals, else_bb));
                    self.builder.build_unconditional_branch(frame.label_block)?;
                    st.terminated = true;
                }
                if frame.kind == FrameKind::Try {
                    // Emit the catch dispatcher: compare the in-flight tag
                    // against each catch clause, else continue unwinding
                    // through the enclosing frames / function exit.
                    let handler_bb = frame.handler_bb.expect("try handler bb");
                    let outer = frame
                        .delegate_bb
                        .unwrap_or_else(|| self.exc_target_bb(st));
                    st.cur_bb = handler_bb;
                    st.terminated = false;
                    self.builder.position_at_end(handler_bb);
                    let mut dispatch_done = frame.delegate_bb.is_some();
                    for (tag, catch_bb) in &frame.catches {
                        if dispatch_done {
                            break;
                        }
                        match tag {
                            Some(t) => {
                                let cur = self
                                    .builder
                                    .build_load(self.i32t(), self.exc_tag_ptr(), "eh_tag")?
                                    .into_int_value();
                                let is_t = self.builder.build_int_compare(
                                    IntPredicate::EQ,
                                    cur,
                                    self.i32t().const_int(*t as u64, false),
                                    "eh_cmp",
                                )?;
                                let next_bb = st.new_bb(self.ctx, "eh_next");
                                self.builder
                                    .build_conditional_branch(is_t, *catch_bb, next_bb)?;
                                self.builder.position_at_end(next_bb);
                            }
                            None => {
                                self.builder.build_unconditional_branch(*catch_bb)?;
                                dispatch_done = true;
                            }
                        }
                    }
                    if !dispatch_done {
                        self.builder.build_unconditional_branch(outer)?;
                    } else if frame.delegate_bb.is_some() {
                        self.builder.build_unconditional_branch(outer)?;
                    }
                }
                if frame.kind == FrameKind::TryTable {
                    // Exceptions reaching this frame branch to the catch
                    // table; the frame itself is already popped, so catch
                    // labels resolve in the outer frame stack.
                    let handler_bb = frame.handler_bb.expect("try_table handler bb");
                    self.emit_try_table_handler(st, handler_bb, &frame.tt_catches)?;
                }
                if edges.is_empty() {
                    let bb = st.new_bb(self.ctx, "deadedge");
                    self.pos(st, bb);
                    let vals: Vec<BasicValueEnum<'ctx>> = frame
                        .results
                        .iter()
                        .map(|t| zero_val(self.ctx, *t))
                        .collect();
                    edges.push((vals, bb));
                    self.builder.build_unconditional_branch(frame.label_block)?;
                    st.terminated = true;
                }
                self.finalize_phis(&frame.label_phis, &edges, &frame.results)?;
                self.pos(st, frame.label_block);
                st.stack.truncate(frame.base);
                for p in &frame.label_phis {
                    st.stack.push(p.as_basic_value());
                }
            }
            FrameKind::Func => {
                let mut edges = frame.label_edges.clone();
                if !dead_at_close {
                    let pred = self.ensure_block(st);
                    let vals = self.pop_n(st, &frame.results);
                    edges.push((vals, pred));
                    self.builder.build_unconditional_branch(frame.label_block)?;
                    st.terminated = true;
                }
                // prop_bb always branches to exit (trap path): supply a
                // zero incoming for it so exit phis cover every pred.
                if !frame.label_phis.is_empty() {
                    let zeros: Vec<BasicValueEnum<'ctx>> = frame
                        .results
                        .iter()
                        .map(|t| zero_val(self.ctx, *t))
                        .collect();
                    edges.push((zeros, st.prop_bb));
                }
                if edges.is_empty() && !frame.label_phis.is_empty() {
                    let bb = st.new_bb(self.ctx, "deadret");
                    self.pos(st, bb);
                    let vals: Vec<BasicValueEnum<'ctx>> = frame
                        .results
                        .iter()
                        .map(|t| zero_val(self.ctx, *t))
                        .collect();
                    edges.push((vals, bb));
                    self.builder.build_unconditional_branch(frame.label_block)?;
                    st.terminated = true;
                }
                self.finalize_phis(&frame.label_phis, &edges, &frame.results)?;
                self.pos(st, frame.label_block);
                if !frame.results.is_empty() {
                    let fields: Vec<BasicTypeEnum<'ctx>> = frame
                        .results
                        .iter()
                        .map(|t| llvm_ty(self.ctx, *t))
                        .collect();
                    let sty = self.ctx.struct_type(&fields, false);
                    let typed = self.builder.build_pointer_cast(
                        st.results_ptr,
                        sty.ptr_type(inkwell::AddressSpace::default()),
                        "results_t",
                    )?;
                    for (i, phi) in frame.label_phis.iter().enumerate() {
                        let field =
                            self.builder
                                .build_struct_gep(sty, typed, i as u32, "res_store")?;
                        self.builder.build_store(field, phi.as_basic_value())?;
                    }
                }
                self.builder.build_return(None)?;
                st.terminated = true;
            }
        }
        if was_target {
            st.dead_until = None;
        }
        Ok(())
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn int_ty_of(&self, t: WTy) -> inkwell::types::IntType<'ctx> {
        match t {
            WTy::I64 => self.i64t(),
            _ => self.i32t(),
        }
    }
    fn memarg_index(&self, memarg: &wasmparser::MemArg) -> LResult<u32> {
        match memarg.target {
            wasmparser::MemArgTarget::Memory(i) if (i as usize) < self.mem_bases.len() => Ok(i),
            wasmparser::MemArgTarget::Memory(i) => type_err(
                "validate",
                format!("memory access references unknown memory {i}"),
            ),
            _ => type_err("validate", "memory64 memarg is unsupported in the wasm-aot lane"),
        }
    }
    /// Effective pointer for an access, with bounds trap branch when on.
    fn mem_ptr(
        &mut self,
        st: &mut FnState<'ctx>,
        mem: u32,
        addr: IntValue<'ctx>,
        offset: u64,
        width: u64,
    ) -> LResult<PointerValue<'ctx>> {
        let base_g = *self
            .mem_bases
            .get(mem as usize)
            .ok_or_else(|| LowerError::validate("memory access in a module with no memory"))?;
        let addr64 = self
            .builder
            .build_int_z_extend_or_bit_cast(addr, self.i64t(), "addr64")?;
        let eff =
            self.builder
                .build_int_add(addr64, self.i64t().const_int(offset, false), "eff")?;
        if self.opts.bounds_check {
            let pages = self.load_global_i64(self.mem_pages[mem as usize])?;
            let limit =
                self.builder
                    .build_int_mul(pages, self.i64t().const_int(PAGE, false), "limit")?;
            let end =
                self.builder
                    .build_int_add(eff, self.i64t().const_int(width, false), "end")?;
            let ok = self
                .builder
                .build_int_compare(IntPredicate::ULE, end, limit, "inb")?;
            self.branch_or_trap(st, ok, TRAP_OOB)?;
        }
        let base = self.load_global_ptr(base_g)?;
        Ok(unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[eff.into()], "mem_p")
        }?)
    }
    fn to_i64(&self, v: IntValue<'ctx>) -> LResult<IntValue<'ctx>> {
        if v.get_type().get_bit_width() < 64 {
            Ok(self.builder.build_int_z_extend(v, self.i64t(), "to64")?)
        } else {
            Ok(v)
        }
    }
    fn atomic_load_ty(&self, bytes: u64) -> inkwell::types::IntType<'ctx> {
        match bytes {
            1 => self.i8t(),
            2 => self.ctx.i16_type(),
            4 => self.i32t(),
            _ => self.i64t(),
        }
    }
    fn atomic_old_extended(&self, old: IntValue<'ctx>, result_ty: WTy) -> LResult<IntValue<'ctx>> {
        let dst = self.int_ty_of(result_ty);
        if old.get_type().get_bit_width() < dst.get_bit_width() {
            Ok(self.builder.build_int_z_extend(old, dst, "atom_ze")?)
        } else {
            Ok(old)
        }
    }
    fn mark_atomic_instruction(
        &self,
        inst: inkwell::values::InstructionValue<'ctx>,
        bytes: u64,
    ) -> LResult<()> {
        inst.set_atomic_ordering(AtomicOrdering::SequentiallyConsistent)
            .map_err(|e| LowerError::lower(format!("atomic ordering failed: {e}")))?;
        inst.set_alignment(bytes as u32)
            .map_err(|e| LowerError::lower(format!("atomic alignment failed: {e}")))?;
        Ok(())
    }
    /// Emit hidden futex-backed wait/notify helpers on Linux targets where
    /// the kernel futex syscall number is known. Other targets keep the
    /// deterministic sequential fallback in `do_atomic_wait/notify`.
    fn gen_atomic_helpers(&mut self) -> LResult<()> {
        let Some(sysno) = linux_futex_syscall() else {
            return Ok(());
        };
        let syscall_fn = self.libc("syscall")?;
        let errno_fn = self.libc("__errno_location")?;
        let p = self.prefix().to_string();
        let i8pt = self.i8pt();
        let i64t = self.i64t();
        let i32t = self.i32t();
        for is64 in [false, true] {
            let name = format!("{}$atomic_wait{}", p, if is64 { 64 } else { 32 });
            let fty = i32t.fn_type(&[i8pt.into(), i64t.into(), i64t.into()], false);
            let f = self.hidden_fn(&name, fty);
            let entry = self.ctx.append_basic_block(f, "entry");
            let do_wait = self.ctx.append_basic_block(f, "do_wait");
            let prep_fin = self.ctx.append_basic_block(f, "prep_fin");
            let call_inf = self.ctx.append_basic_block(f, "call_inf");
            let call_fin = self.ctx.append_basic_block(f, "call_fin");
            let exit = self.ctx.append_basic_block(f, "exit");
            let params = f.get_params();
            let ptr = params[0].into_pointer_value();
            let expected = params[1].into_int_value();
            let timeout = params[2].into_int_value();
            let ts_ty = self
                .ctx
                .struct_type(&[i64t.into(), i64t.into()], false);
            self.builder.position_at_end(entry);
            let ts = self.builder.build_alloca(ts_ty, "ts")?;
            let res_slot = self.builder.build_alloca(i32t, "wait_res")?;
            let ts_int = self.builder.build_ptr_to_int(ts, i64t, "ts_int")?;
            let ptr_int = self.builder.build_ptr_to_int(ptr, i64t, "wait_ptr")?;
            let exp32 = self
                .builder
                .build_int_truncate(expected, i32t, "wait_exp32")?;
            let exp_arg = self
                .builder
                .build_int_z_extend(exp32, i64t, "wait_exp64")?;
            let zero = i64t.const_int(0, false);
            let sysno_v = i64t.const_int(sysno, false);
            if is64 {
                let cur = self
                    .builder
                    .build_load(i64t, ptr, "wait_cur")?
                    .into_int_value();
                let inst = cur
                    .as_instruction_value()
                    .ok_or_else(|| LowerError::lower("atomic wait load did not yield an instruction"))?;
                self.mark_atomic_instruction(inst, 8)?;
                let ne = self
                    .builder
                    .build_int_compare(IntPredicate::NE, cur, expected, "wait_ne")?;
                let early = self.ctx.append_basic_block(f, "not_equal");
                self.builder.build_conditional_branch(ne, early, do_wait)?;
                self.builder.position_at_end(early);
                self.builder
                    .build_return(Some(&i32t.const_int(1, false)))?;
                self.builder.position_at_end(do_wait);
            } else {
                self.builder.build_unconditional_branch(do_wait)?;
                self.builder.position_at_end(do_wait);
            }
            let neg = self.builder.build_int_compare(
                IntPredicate::SLT,
                timeout,
                i64t.const_int(0, false),
                "wait_neg",
            )?;
            self.builder
                .build_conditional_branch(neg, call_inf, prep_fin)?;
            self.builder.position_at_end(prep_fin);
            let billion = i64t.const_int(1_000_000_000, false);
            let sec = self
                .builder
                .build_int_unsigned_div(timeout, billion, "ts_sec")?;
            let nsec = self
                .builder
                .build_int_unsigned_rem(timeout, billion, "ts_nsec")?;
            let sp = self.builder.build_struct_gep(ts_ty, ts, 0, "ts_sec_p")?;
            self.builder.build_store(sp, sec)?;
            let np = self.builder.build_struct_gep(ts_ty, ts, 1, "ts_nsec_p")?;
            self.builder.build_store(np, nsec)?;
            self.builder.build_unconditional_branch(call_fin)?;
            let futex_wait = i64t.const_int(0, false);
            for (bb, ts_arg) in [(call_inf, zero), (call_fin, ts_int)] {
                self.builder.position_at_end(bb);
                let ret = self.call_i64(
                    syscall_fn,
                    &[
                        sysno_v.into(),
                        ptr_int.into(),
                        futex_wait.into(),
                        exp_arg.into(),
                        ts_arg.into(),
                        zero.into(),
                        zero.into(),
                    ],
                    "futex_wait",
                )?;
                let woken = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, ret, zero, "wait_woken")?;
                let errno_ptr = self.call_ptr(errno_fn, &[], "errno_p")?;
                let errno = self
                    .builder
                    .build_load(i32t, errno_ptr, "errno")?
                    .into_int_value();
                let is_timeout = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    errno,
                    i32t.const_int(110, false),
                    "is_timeout",
                )?;
                let is_again = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    errno,
                    i32t.const_int(11, false),
                    "is_again",
                )?;
                let other = self
                    .builder
                    .build_select(
                        is_timeout,
                        i32t.const_int(2, false),
                        i32t.const_int(1, false),
                        "wait_timeout_sel",
                    )?
                    .into_int_value();
                let err_res = self
                    .builder
                    .build_select(
                        is_again,
                        i32t.const_int(1, false),
                        other,
                        "wait_again_sel",
                    )?
                    .into_int_value();
                let res = self
                    .builder
                    .build_select(
                        woken,
                        i32t.const_int(0, false),
                        err_res,
                        "wait_res",
                    )?
                    .into_int_value();
                self.builder.build_store(res_slot, res)?;
                self.builder.build_unconditional_branch(exit)?;
            }
            self.builder.position_at_end(exit);
            let out = self
                .builder
                .build_load(i32t, res_slot, "wait_out")?
                .into_int_value();
            self.builder.build_return(Some(&out))?;
        }
        // notify helper: futex WAKE with count, returning woken count.
        let nty = i32t.fn_type(&[i8pt.into(), i32t.into()], false);
        let nf = self.hidden_fn(&format!("{}$atomic_notify", p), nty);
        let entry = self.ctx.append_basic_block(nf, "entry");
        self.builder.position_at_end(entry);
        let params = nf.get_params();
        let ptr = params[0].into_pointer_value();
        let count = params[1].into_int_value();
        let ptr_int = self.builder.build_ptr_to_int(ptr, i64t, "notify_ptr")?;
        let count64 = self
            .builder
            .build_int_z_extend(count, i64t, "notify_count")?;
        let zero = i64t.const_int(0, false);
        let ret = self.call_i64(
            syscall_fn,
            &[
                i64t.const_int(sysno, false).into(),
                ptr_int.into(),
                i64t.const_int(1, false).into(), // FUTEX_WAKE
                count64.into(),
                zero.into(),
                zero.into(),
                zero.into(),
            ],
            "futex_wake",
        )?;
        let is_neg = self.builder.build_int_compare(
            IntPredicate::SLT,
            ret,
            zero,
            "notify_neg",
        )?;
        let ret32 = self.builder.build_int_truncate(ret, i32t, "notify_ret32")?;
        let out = self
            .builder
            .build_select(
                is_neg,
                i32t.const_int(0, false),
                ret32,
                "notify_out",
            )?
            .into_int_value();
        self.builder.build_return(Some(&out))?;
        Ok(())
    }
    fn do_atomic_notify(&mut self, st: &mut FnState<'ctx>, memarg: &wasmparser::MemArg) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let count = self.pop_ty(st, WTy::I32);
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, memarg.offset, 4)?;
        let helper_name = format!("{}$atomic_notify", self.prefix());
        if let Some(helper) = self.module.get_function(&helper_name) {
            let res = self.call_i32(helper, &[ptr.into(), count.into()], "notify_call")?;
            self.push(st, res.into());
        } else {
            // Non-Linux/unsupported target fallback: deterministic sequential
            // semantics with no sleepers to wake.
            self.push(st, self.i32t().const_int(0, false).into());
        }
        Ok(())
    }
    fn do_atomic_wait(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        is64: bool,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let timeout = self.pop_ty(st, WTy::I64);
        let expected = as_int(self.pop_ty(st, if is64 { WTy::I64 } else { WTy::I32 }));
        let addr = self.mem_addr_pop(st, mem);
        let width = if is64 { 8 } else { 4 };
        let ptr = self.mem_ptr(st, mem, addr, memarg.offset, width)?;
        let helper_name = format!(
            "{}$atomic_wait{}",
            self.prefix(),
            if is64 { 64 } else { 32 }
        );
        if let Some(helper) = self.module.get_function(&helper_name) {
            let expected64 = if is64 {
                expected
            } else {
                self.builder
                    .build_int_z_extend(expected, self.i64t(), "wait_exp64")?
            };
            let res = self.call_i32(
                helper,
                &[ptr.into(), expected64.into(), timeout.into()],
                "wait_call",
            )?;
            self.push(st, res.into());
            return Ok(());
        }
        // Fallback for targets without the futex helper: atomic load, then
        // deterministic not-equal/timed-out result without sleeping.
        let load_ty = if is64 { self.i64t() } else { self.i32t() };
        let cur = self.builder.build_load(load_ty, ptr, "wait_cur")?.into_int_value();
        let inst = cur
            .as_instruction_value()
            .ok_or_else(|| LowerError::lower("atomic wait load did not yield an instruction"))?;
        self.mark_atomic_instruction(inst, width)?;
        let ne = self
            .builder
            .build_int_compare(IntPredicate::NE, cur, expected, "wait_ne")?;
        let res = self.builder.build_select(
            ne,
            self.i32t().const_int(1, false),
            self.i32t().const_int(2, false),
            "wait_res",
        )?;
        self.push(st, res.into_int_value().into());
        Ok(())
    }
    fn do_atomic_load(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        result_ty: WTy,
        bytes: u64,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, memarg.offset, bytes)?;
        let lt = self.atomic_load_ty(bytes);
        let old = self.builder.build_load(lt, ptr, "aload")?.into_int_value();
        let inst = old
            .as_instruction_value()
            .ok_or_else(|| LowerError::lower("atomic load did not yield an instruction"))?;
        self.mark_atomic_instruction(inst, bytes)?;
        let out = self.atomic_old_extended(old, result_ty)?;
        self.push(st, out.into());
        Ok(())
    }
    fn do_atomic_store(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        val_ty: WTy,
        bytes: u64,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let v = as_int(self.pop_ty(st, val_ty));
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, memarg.offset, bytes)?;
        let lt = self.atomic_load_ty(bytes);
        let stored = if v.get_type().get_bit_width() > lt.get_bit_width() {
            self.builder.build_int_truncate(v, lt, "astore_tr")?
        } else {
            v
        };
        let inst = self.builder.build_store(ptr, stored)?;
        self.mark_atomic_instruction(inst, bytes)?;
        Ok(())
    }
    fn do_atomic_rmw(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        result_ty: WTy,
        bytes: u64,
        op: AtomicRmw,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let val = as_int(self.pop_ty(st, result_ty));
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, memarg.offset, bytes)?;
        let lt = self.atomic_load_ty(bytes);
        let v = if val.get_type().get_bit_width() > lt.get_bit_width() {
            self.builder.build_int_truncate(val, lt, "armw_v")?
        } else {
            val
        };
        let binop = match op {
            AtomicRmw::Add => AtomicRMWBinOp::Add,
            AtomicRmw::Sub => AtomicRMWBinOp::Sub,
            AtomicRmw::And => AtomicRMWBinOp::And,
            AtomicRmw::Or => AtomicRMWBinOp::Or,
            AtomicRmw::Xor => AtomicRMWBinOp::Xor,
            AtomicRmw::Xchg => AtomicRMWBinOp::Xchg,
        };
        let old = self
            .builder
            .build_atomicrmw(binop, ptr, v, AtomicOrdering::SequentiallyConsistent)?;
        let out = self.atomic_old_extended(old, result_ty)?;
        self.push(st, out.into());
        Ok(())
    }
    fn do_atomic_cmpxchg(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        result_ty: WTy,
        bytes: u64,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let replacement = as_int(self.pop_ty(st, result_ty));
        let expected = as_int(self.pop_ty(st, result_ty));
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, memarg.offset, bytes)?;
        let lt = self.atomic_load_ty(bytes);
        let trunc = |b: &Self, v: IntValue<'ctx>, name: &str| -> LResult<IntValue<'ctx>> {
            if v.get_type().get_bit_width() > lt.get_bit_width() {
                Ok(b.builder.build_int_truncate(v, lt, name)?)
            } else {
                Ok(v)
            }
        };
        let exp_t = trunc(self, expected, "acmp_exp")?;
        let rep_t = trunc(self, replacement, "acmp_rep")?;
        let res = self.builder.build_cmpxchg(
            ptr,
            exp_t,
            rep_t,
            AtomicOrdering::SequentiallyConsistent,
            AtomicOrdering::SequentiallyConsistent,
        )?;
        let old = self
            .builder
            .build_extract_value(res, 0, "acmp_old")?
            .into_int_value();
        let old_z = self.atomic_old_extended(old, result_ty)?;
        self.push(st, old_z.into());
        Ok(())
    }
    fn do_load(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        result_ty: WTy,
        load_ty: BasicTypeEnum<'ctx>,
        bytes: u64,
        extend_signed: Option<bool>,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let offset = memarg.offset;
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, offset, bytes)?;
        let loaded = self.builder.build_load(load_ty, ptr, "load")?;
        let v = match extend_signed {
            None => loaded,
            Some(signed) => {
                let dst = self.int_ty_of(result_ty);
                let li = loaded.into_int_value();
                if signed {
                    self.builder.build_int_s_extend(li, dst, "load_se")?.into()
                } else {
                    self.builder.build_int_z_extend(li, dst, "load_ze")?.into()
                }
            }
        };
        self.push(st, v);
        Ok(())
    }
    fn do_store(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        val_ty: WTy,
        bytes: u64,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let offset = memarg.offset;
        let v = self.pop_ty(st, val_ty);
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, offset, bytes)?;
        let stored = match val_ty {
            WTy::I32 | WTy::I64 => {
                let iv = as_int(v);
                let store_ty = match bytes {
                    1 => self.i8t(),
                    2 => self.ctx.i16_type(),
                    4 => self.i32t(),
                    _ => self.i64t(),
                };
                if iv.get_type().get_bit_width() > store_ty.get_bit_width() {
                    self.builder
                        .build_int_truncate(iv, store_ty, "store_tr")?
                        .into()
                } else {
                    iv.into()
                }
            }
            _ => v,
        };
        self.builder.build_store(ptr, stored)?;
        Ok(())
    }
    fn range_check_i64(
        &mut self,
        st: &mut FnState<'ctx>,
        start: IntValue<'ctx>,
        len: IntValue<'ctx>,
        limit: IntValue<'ctx>,
        code: i32,
    ) -> LResult<()> {
        let s64 = self.to_i64(start)?;
        let l64 = self.to_i64(len)?;
        let end = self.builder.build_int_add(s64, l64, "rc_end")?;
        let ok = self
            .builder
            .build_int_compare(IntPredicate::ULE, end, limit, "rc_ok")?;
        self.branch_or_trap(st, ok, code)
    }
    fn call_guest(
        &mut self,
        st: &mut FnState<'ctx>,
        funcidx: u32,
        args: Vec<BasicValueEnum<'ctx>>,
        sig: &FuncSig,
    ) -> LResult<Vec<BasicValueEnum<'ctx>>> {
        let fv = self.func_values[funcidx as usize];
        let mut margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> = Vec::new();
        margs.push(st.trap_ptr.into());
        for a in &args {
            margs.push((*a).into());
        }
        let results_ptr: PointerValue<'ctx>;
        if sig.results.is_empty() {
            results_ptr = self.i8pt().const_null();
        } else {
            let sty = self.results_struct_ty(sig).expect("results struct");
            results_ptr = self.builder.build_alloca(sty, "results")?;
        }
        margs.push(results_ptr.into());
        self.builder.build_call(fv, &margs, "call")?;
        let n_imp = self.info.imports.len() as u32;
        if funcidx >= n_imp {
            self.check_trap_propagate(st)?;
            self.check_exception_propagate(st)?;
        }
        let mut out = Vec::new();
        if !sig.results.is_empty() {
            let sty = self.results_struct_ty(sig).expect("results struct");
            for (i, t) in sig.results.iter().enumerate() {
                let field = self
                    .builder
                    .build_struct_gep(sty, results_ptr, i as u32, "res_f")?;
                out.push(
                    self.builder
                        .build_load(llvm_ty(self.ctx, *t), field, "res_v")?,
                );
            }
        }
        Ok(out)
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn lower_bodies(&mut self) -> LResult<()> {
        let n_imp = self.info.imports.len();
        let bodies: Vec<wasmparser::FunctionBody<'a>> = self.info.bodies.clone();
        for (j, body) in bodies.iter().enumerate() {
            let funcidx = (n_imp + j) as u32;
            let sig = self.func_sig_of(funcidx)?;
            if sig.params.iter().any(|t| *t == WTy::Unsupported)
                || sig.results.iter().any(|t| *t == WTy::Unsupported)
            {
                return type_err(
                    "lower",
                    format!("function {funcidx} uses an unsupported type (externref/typed-ref)"),
                );
            }
            let func = self.func_values[funcidx as usize];
            let entry = self.ctx.append_basic_block(func, "entry");
            let exit_bb = self.ctx.append_basic_block(func, "exit");
            let prop_bb = self.ctx.append_basic_block(func, "propagate");
            // exit phis + return (terminator emitted once, here)
            self.builder.position_at_end(exit_bb);
            let mut exit_phis = Vec::new();
            for (i, t) in sig.results.iter().enumerate() {
                exit_phis.push(
                    self.builder
                        .build_phi(llvm_ty(self.ctx, *t), &format!("ret{i}"))?,
                );
            }
            // (return emitted at Func close, after result stores)
            self.builder.position_at_end(prop_bb);
            self.builder.build_unconditional_branch(exit_bb)?;
            self.builder.position_at_end(entry);
            let fparams = func.get_params();
            let trap_ptr = fparams[0].into_pointer_value();
            let results_ptr = fparams[fparams.len() - 1].into_pointer_value();
            // locals: params first (stored), then declared locals
            let mut locals_tys: Vec<WTy> = sig.params.clone();
            {
                let mut lr = body
                    .get_locals_reader()
                    .map_err(|e| LowerError::validate(format!("locals: {e}")))?;
                let n_groups = lr.get_count();
                for _g in 0..n_groups {
                    let (count, ty) = lr
                        .read()
                        .map_err(|e| LowerError::validate(format!("locals: {e}")))?;
                    let wt = val_ty_with(ty, &self.info.types);
                    if wt == WTy::Unsupported {
                        return type_err(
                            "lower",
                            format!("function {funcidx} has a local of unsupported type"),
                        );
                    }
                    for _ in 0..count {
                        locals_tys.push(wt);
                    }
                }
            }
            let mut locals: Vec<PointerValue<'ctx>> = Vec::new();
            for (i, t) in locals_tys.iter().enumerate() {
                let slot = self
                    .builder
                    .build_alloca(llvm_ty(self.ctx, *t), &format!("local{i}"))?;
                locals.push(slot);
                if i < sig.params.len() {
                    self.builder.build_store(slot, fparams[1 + i])?;
                } else {
                    self.builder.build_store(slot, zero_val(self.ctx, *t))?;
                }
            }
            let mut st = FnState {
                func,
                stack: Vec::new(),
                frames: vec![Frame {
                    kind: FrameKind::Func,
                    params: Vec::new(),
                    results: sig.results.clone(),
                    base: 0,
                    label_block: exit_bb,
                    label_phis: exit_phis,
                    label_edges: Vec::new(),
                    else_block: None,
                    entry_block: entry,
                    start_values: Vec::new(),
                    handler_bb: None,
            delegate_bb: None,
                    catches: Vec::new(),
                    in_catch: false,
                    caught_save: None,
                    tt_catches: Vec::new(),
                }],
                locals,
                locals_tys,
                trap_ptr,
                results_ptr,
                prop_bb,
                cur_bb: entry,
                terminated: false,
                dead_until: None,
                block_seq: 0,
            };
            let mut reader = body
                .get_operators_reader()
                .map_err(|e| LowerError::validate(format!("operators: {e}")))?;
            loop {
                let op = reader
                    .read()
                    .map_err(|e| LowerError::validate(format!("function {funcidx}: {e}")))?;
                self.lower_op(&mut st, op)?;
                if st.frames.is_empty() {
                    break;
                }
            }
            if !st.frames.is_empty() {
                return type_err(
                    "validate",
                    format!("function {funcidx} ended inside a control frame"),
                );
            }
        }
        Ok(())
    }

    fn lower_op(&mut self, st: &mut FnState<'ctx>, op: wasmparser::Operator<'_>) -> LResult<()> {
        use wasmparser::Operator as Op;
        // Control ops are processed even in dead regions (frame nesting).
        match &op {
            Op::Block { blockty } => {
                let (p, r) = self.resolve_blockty(*blockty)?;
                return self.enter_block(st, FrameKind::Block, p, r);
            }
            Op::Loop { blockty } => {
                let (p, r) = self.resolve_blockty(*blockty)?;
                return self.enter_block(st, FrameKind::Loop, p, r);
            }
            Op::If { blockty } => {
                let (p, r) = self.resolve_blockty(*blockty)?;
                return self.enter_if(st, p, r);
            }
            Op::Try { blockty } => {
                let (p, r) = self.resolve_blockty(*blockty)?;
                return self.enter_try(st, p, r);
            }
            Op::TryTable { try_table } => {
                let (p, r) = self.resolve_blockty(try_table.ty)?;
                let mut catches = Vec::with_capacity(try_table.catches.len());
                for c in &try_table.catches {
                    catches.push(match *c {
                        wasmparser::Catch::One { tag, label } => TtCatch {
                            tag: Some(tag),
                            label,
                            is_ref: false,
                        },
                        wasmparser::Catch::OneRef { tag, label } => TtCatch {
                            tag: Some(tag),
                            label,
                            is_ref: true,
                        },
                        wasmparser::Catch::All { label } => TtCatch {
                            tag: None,
                            label,
                            is_ref: false,
                        },
                        wasmparser::Catch::AllRef { label } => TtCatch {
                            tag: None,
                            label,
                            is_ref: true,
                        },
                    });
                }
                return self.enter_try_table(st, p, r, catches);
            }
            Op::Catch { tag_index } => return self.do_catch(st, Some(*tag_index)),
            Op::CatchAll => return self.do_catch(st, None),
            Op::Else => return self.do_else(st),
            Op::End => return self.close_frame(st),
            Op::Br { relative_depth } => return self.do_br(st, *relative_depth, None),
            Op::BrIf { relative_depth } => {
                let c = self.pop_ty(st, WTy::I32);
                return self.do_br(st, *relative_depth, Some(c));
            }
            Op::BrTable { targets } => return self.do_br_table(st, targets),
            Op::Return => {
                let depth = (st.frames.len() - 1) as u32;
                return self.do_br(st, depth, None);
            }
            Op::Unreachable => {
                if !st.dead() {
                    self.ensure_block(st);
                    return self.emit_trap(st, TRAP_UNREACHABLE);
                }
                return Ok(());
            }
            _ => {}
        }
        if st.dead() {
            return Ok(());
        }
        self.ensure_block(st);
        match op {
            Op::Throw { tag_index } => {
                let sig_idx = *self.info.tags.get(tag_index as usize).ok_or_else(|| {
                    LowerError::validate(format!("throw of unknown tag {tag_index}"))
                })?;
                let sig = self.sig_of(sig_idx)?.clone();
                if !sig.results.is_empty() {
                    return type_err("lower", "exception tag with results is invalid");
                }
                let args = self.pop_n(st, &sig.params);
                self.exc_store(tag_index, &args)?;
                let target = self.exc_target_bb(st);
                self.builder.build_unconditional_branch(target)?;
                st.terminated = true;
                let top = st.frames.len() - 1;
                self.mark_dead(st, top);
                Ok(())
            }
            Op::Rethrow { relative_depth } => {
                let len = st.frames.len();
                let depth = relative_depth as usize;
                if depth >= len {
                    return type_err(
                        "validate",
                        format!("rethrow depth {relative_depth} out of range"),
                    );
                }
                let tf = len - 1 - depth;
                let saved = st.frames[tf].caught_save.ok_or_else(|| {
                    LowerError::validate(format!(
                        "rethrow depth {relative_depth} does not target a catch block"
                    ))
                })?;
                self.exc_restore_caught(saved)?;
                let target = self.exc_target_below(st, tf);
                self.builder.build_unconditional_branch(target)?;
                st.terminated = true;
                let top = st.frames.len() - 1;
                self.mark_dead(st, top);
                Ok(())
            }
            Op::Delegate { relative_depth } => return self.do_delegate(st, relative_depth),
            Op::ThrowRef => {
                let rec = self.pop_ty(st, WTy::ExnRef).into_pointer_value();
                let is_null = self.builder.build_is_null(rec, "exn_is_null")?;
                let not_null = self.builder.build_not(is_null, "exn_not_null")?;
                self.branch_or_trap(st, not_null, TRAP_NULL_EXN)?;
                self.exc_record_load(rec)?;
                let target = self.exc_target_bb(st);
                self.builder.build_unconditional_branch(target)?;
                st.terminated = true;
                let top = st.frames.len() - 1;
                self.mark_dead(st, top);
                Ok(())
            }
            Op::Nop => Ok(()),
            Op::Drop => {
                let _ = st.stack.pop();
                Ok(())
            }
            Op::Select | Op::TypedSelect { .. } => {
                let cond = as_int(self.pop_ty(st, WTy::I32));
                let v2 = st
                    .stack
                    .pop()
                    .unwrap_or_else(|| self.i32t().const_int(0, false).into());
                let v1 = st
                    .stack
                    .pop()
                    .unwrap_or_else(|| self.i32t().const_int(0, false).into());
                let condb = self.builder.build_int_compare(
                    IntPredicate::NE,
                    cond,
                    self.i32t().const_int(0, false),
                    "selcond",
                )?;
                let v = self.builder.build_select(condb, v1, v2, "select")?;
                self.push(st, v);
                Ok(())
            }
            Op::LocalGet { local_index } => {
                let ty = st.locals_tys[local_index as usize];
                let v = self.builder.build_load(
                    llvm_ty(self.ctx, ty),
                    st.locals[local_index as usize],
                    "lget",
                )?;
                self.push(st, v);
                Ok(())
            }
            Op::LocalSet { local_index } => {
                let ty = st.locals_tys[local_index as usize];
                let v = self.pop_ty(st, ty);
                self.builder
                    .build_store(st.locals[local_index as usize], v)?;
                Ok(())
            }
            Op::LocalTee { local_index } => {
                let ty = st.locals_tys[local_index as usize];
                let v = *st.stack.last().expect("tee value");
                self.builder
                    .build_store(st.locals[local_index as usize], v)?;
                Ok(())
            }
            Op::GlobalGet { global_index } => {
                let g = &self.info.globals[global_index as usize];
                let v = self.builder.build_load(
                    llvm_ty(self.ctx, g.ty),
                    self.global_values[global_index as usize].as_pointer_value(),
                    "gget",
                )?;
                self.push(st, v);
                Ok(())
            }
            Op::GlobalSet { global_index } => {
                let g = &self.info.globals[global_index as usize];
                if !g.mutable {
                    return type_err(
                        "validate",
                        format!("global.set on immutable global {global_index}"),
                    );
                }
                let v = self.pop_ty(st, g.ty);
                self.builder.build_store(
                    self.global_values[global_index as usize].as_pointer_value(),
                    v,
                )?;
                Ok(())
            }
            Op::Call { function_index } => {
                let sig = self.func_sig_of(function_index)?;
                let args = self.pop_n(st, &sig.params);
                let outs = self.call_guest(st, function_index, args, &sig)?;
                for v in outs {
                    self.push(st, v);
                }
                Ok(())
            }
            Op::ReturnCall { function_index } => {
                // Tail call: call, push results, then branch to the function
                // result frame. Semantics are those of a normal call + return.
                let sig = self.func_sig_of(function_index)?;
                let args = self.pop_n(st, &sig.params);
                let outs = self.call_guest(st, function_index, args, &sig)?;
                for v in outs {
                    self.push(st, v);
                }
                let depth = (st.frames.len() - 1) as u32;
                self.do_br(st, depth, None)
            }
            Op::ReturnCallIndirect {
                type_index,
                table_index,
            } => {
                self.do_call_indirect(st, type_index, table_index)?;
                let depth = (st.frames.len() - 1) as u32;
                self.do_br(st, depth, None)
            }
            Op::CallIndirect {
                type_index,
                table_index,
            } => self.do_call_indirect(st, type_index, table_index),
            Op::CallRef { type_index } => self.do_call_ref(st, type_index),
            Op::ReturnCallRef { type_index } => {
                self.do_call_ref(st, type_index)?;
                let depth = (st.frames.len() - 1) as u32;
                self.do_br(st, depth, None)
            }
            Op::RefAsNonNull => {
                let v = st
                    .stack
                    .pop()
                    .ok_or_else(|| LowerError::lower("ref.as_non_null on empty stack"))?;
                let is_null = self.build_ref_is_null(v)?;
                let not_null = self.builder.build_not(is_null, "nonnull")?;
                self.branch_or_trap(st, not_null, TRAP_NULL_REF)?;
                self.push(st, v);
                Ok(())
            }
            Op::BrOnNull { relative_depth } => {
                let v = st
                    .stack
                    .pop()
                    .ok_or_else(|| LowerError::lower("br_on_null on empty stack"))?;
                let len = st.frames.len();
                let depth = relative_depth as usize;
                if depth >= len {
                    return type_err("validate", format!("br_on_null depth {relative_depth} out of range"));
                }
                let tf = len - 1 - depth;
                let label_tys = st.frames[tf].label_tys().to_vec();
                let label_block = st.frames[tf].label_block;
                let vals = self.peek_n(st, &label_tys);
                let is_null = self.build_ref_is_null(v)?;
                let fall = st.new_bb(self.ctx, "bronnull_fall");
                let pred = st.cur_bb;
                st.frames[tf].label_edges.push((vals, pred));
                self.builder
                    .build_conditional_branch(is_null, label_block, fall)?;
                st.terminated = true;
                self.pos(st, fall);
                self.push(st, v);
                Ok(())
            }
            Op::BrOnNonNull { relative_depth } => {
                let v = st
                    .stack
                    .pop()
                    .ok_or_else(|| LowerError::lower("br_on_non_null on empty stack"))?;
                let len = st.frames.len();
                let depth = relative_depth as usize;
                if depth >= len {
                    return type_err(
                        "validate",
                        format!("br_on_non_null depth {relative_depth} out of range"),
                    );
                }
                let tf = len - 1 - depth;
                let label_tys = st.frames[tf].label_tys().to_vec();
                if label_tys.is_empty() {
                    return type_err("validate", "br_on_non_null target has no label types");
                }
                let label_block = st.frames[tf].label_block;
                let below = self.peek_n(st, &label_tys[..label_tys.len() - 1]);
                let mut vals = below;
                vals.push(v);
                let is_null = self.build_ref_is_null(v)?;
                let not_null = self.builder.build_not(is_null, "nonnull_br")?;
                let fall = st.new_bb(self.ctx, "bronnonnull_fall");
                let pred = st.cur_bb;
                st.frames[tf].label_edges.push((vals, pred));
                self.builder
                    .build_conditional_branch(not_null, label_block, fall)?;
                st.terminated = true;
                self.pos(st, fall);
                Ok(())
            }
            Op::RefEq => {
                let b = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                let a = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                let eq = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    self.builder.build_ptr_to_int(a, self.i64t(), "req_a")?,
                    self.builder.build_ptr_to_int(b, self.i64t(), "req_b")?,
                    "req_eq",
                )?;
                let out = self.i1_to_i32(eq)?;
                self.push(st, out.into());
                Ok(())
            }
            Op::AnyConvertExtern | Op::ExternConvertAny => Ok(()),
            Op::RefI31 => {
                let v = as_int(self.pop_ty(st, WTy::I32));
                let masked = self.builder.build_and(
                    v,
                    self.i32t().const_int(0x7fff_ffff, false),
                    "i31_mask",
                )?;
                let wide = self
                    .builder
                    .build_int_z_extend(masked, self.i64t(), "i31_wide")?;
                let sh = self.builder.build_left_shift(
                    wide,
                    self.i64t().const_int(1, false),
                    "i31_sh",
                )?;
                let tagged = self.builder.build_or(
                    sh,
                    self.i64t().const_int(1, false),
                    "i31_tag",
                )?;
                let p = self
                    .builder
                    .build_int_to_ptr(tagged, self.i8pt(), "i31_ptr")?;
                self.push(st, p.into());
                Ok(())
            }
            Op::I31GetS | Op::I31GetU => {
                let signed = matches!(op, Op::I31GetS);
                let p = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                let bits = self.builder.build_ptr_to_int(p, self.i64t(), "i31_bits")?;
                let val64 = self.builder.build_right_shift(
                    bits,
                    self.i64t().const_int(1, false),
                    false,
                    "i31_val64",
                )?;
                let v = self
                    .builder
                    .build_int_truncate(val64, self.i32t(), "i31_v")?;
                let out = if signed {
                    let sh = self.builder.build_left_shift(
                        v,
                        self.i32t().const_int(1, false),
                        "i31_sl",
                    )?;
                    self.builder.build_right_shift(
                        sh,
                        self.i32t().const_int(1, false),
                        true,
                        "i31_sar",
                    )?
                } else {
                    v
                };
                self.push(st, out.into());
                Ok(())
            }
            Op::StructNew { struct_type_index } => {
                let s = self.struct_def(struct_type_index)?;
                let tys: Vec<WTy> = s.fields.iter().map(|f| f.ty).collect();
                let vals = self.pop_n(st, &tys);
                let obj = self.gc_alloc(
                    st,
                    self.i64t().const_int(s.size as u64, false),
                )?;
                self.gc_store_header(obj, struct_type_index, None)?;
                for (i, f) in s.fields.iter().enumerate() {
                    let fp = self.gc_gep_const(obj, f.offset)?;
                    self.gc_store_field(fp, f, vals[i])?;
                }
                self.push(st, obj.into());
                Ok(())
            }
            Op::StructNewDefault { struct_type_index } => {
                let s = self.struct_def(struct_type_index)?;
                let obj = self.gc_alloc(
                    st,
                    self.i64t().const_int(s.size as u64, false),
                )?;
                self.gc_store_header(obj, struct_type_index, None)?;
                for f in s.fields.iter() {
                    let fp = self.gc_gep_const(obj, f.offset)?;
                    let z = zero_val(self.ctx, f.ty);
                    self.gc_store_field(fp, f, z)?;
                }
                self.push(st, obj.into());
                Ok(())
            }
            Op::StructGet { struct_type_index, field_index }
            | Op::StructGetS { struct_type_index, field_index }
            | Op::StructGetU { struct_type_index, field_index } => {
                let signed = match op {
                    Op::StructGetS { .. } => Some(true),
                    Op::StructGetU { .. } => Some(false),
                    _ => None,
                };
                let s = self.struct_def(struct_type_index)?;
                let f = s
                    .fields
                    .get(field_index as usize)
                    .cloned()
                    .ok_or_else(|| LowerError::validate("struct field index out of range"))?;
                let obj = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, obj)?;
                let fp = self.gc_gep_const(obj, f.offset)?;
                let v = self.gc_load_field(fp, &f, signed)?;
                self.push(st, v);
                Ok(())
            }
            Op::StructSet { struct_type_index, field_index } => {
                let s = self.struct_def(struct_type_index)?;
                let f = s
                    .fields
                    .get(field_index as usize)
                    .cloned()
                    .ok_or_else(|| LowerError::validate("struct field index out of range"))?;
                let v = self.pop_ty(st, f.ty);
                let obj = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, obj)?;
                let fp = self.gc_gep_const(obj, f.offset)?;
                self.gc_store_field(fp, &f, v)?;
                Ok(())
            }
            Op::ArrayNew { array_type_index } => {
                let a = self.array_def(array_type_index)?;
                let len = as_int(self.pop_ty(st, WTy::I32));
                let val = self.pop_ty(st, a.elem.ty);
                let len64 = self.to_i64(len)?;
                let bytes = self.builder.build_int_mul(
                    len64,
                    self.i64t().const_int(a.elem.size as u64, false),
                    "an_bytes",
                )?;
                let total = self.builder.build_int_add(
                    bytes,
                    self.i64t().const_int(a.data_off as u64, false),
                    "an_total",
                )?;
                let obj = self.gc_alloc(st, total)?;
                self.gc_store_header(obj, array_type_index, Some(len))?;
                let i_slot = self.builder.build_alloca(self.i32t(), "an_i")?;
                self.builder.build_store(i_slot, self.i32t().const_int(0, false))?;
                let loop_bb = st.new_bb(self.ctx, "an_loop");
                let body_bb = st.new_bb(self.ctx, "an_body");
                let exit_bb = st.new_bb(self.ctx, "an_exit");
                self.builder.build_unconditional_branch(loop_bb)?;
                st.terminated = true;
                self.pos(st, loop_bb);
                let i = self
                    .builder
                    .build_load(self.i32t(), i_slot, "an_iv")?
                    .into_int_value();
                let cond = self.builder.build_int_compare(
                    IntPredicate::ULT,
                    i,
                    len,
                    "an_cond",
                )?;
                self.builder.build_conditional_branch(cond, body_bb, exit_bb)?;
                st.terminated = true;
                self.pos(st, body_bb);
                let ep = self.gc_elem_ptr(obj, &a, i)?;
                self.gc_store_field(ep, &a.elem, val)?;
                let next = self.builder.build_int_add(
                    i,
                    self.i32t().const_int(1, false),
                    "an_next",
                )?;
                self.builder.build_store(i_slot, next)?;
                self.builder.build_unconditional_branch(loop_bb)?;
                st.terminated = true;
                self.pos(st, exit_bb);
                self.push(st, obj.into());
                Ok(())
            }
            Op::ArrayNewDefault { array_type_index } => {
                let a = self.array_def(array_type_index)?;
                let len = as_int(self.pop_ty(st, WTy::I32));
                let len64 = self.to_i64(len)?;
                let bytes = self.builder.build_int_mul(
                    len64,
                    self.i64t().const_int(a.elem.size as u64, false),
                    "and_bytes",
                )?;
                let total = self.builder.build_int_add(
                    bytes,
                    self.i64t().const_int(a.data_off as u64, false),
                    "and_total",
                )?;
                let obj = self.gc_alloc(st, total)?;
                self.gc_store_header(obj, array_type_index, Some(len))?;
                let dp = self.gc_gep_const(obj, a.data_off)?;
                let memset = self.libc("memset")?;
                self.call_ptr(
                    memset,
                    &[
                        dp.into(),
                        self.i32t().const_int(0, false).into(),
                        bytes.into(),
                    ],
                    "and_zero",
                )?;
                self.push(st, obj.into());
                Ok(())
            }
            Op::ArrayNewFixed { array_type_index, array_size } => {
                let a = self.array_def(array_type_index)?;
                let tys: Vec<WTy> = (0..array_size).map(|_| a.elem.ty).collect();
                let vals = self.pop_n(st, &tys);
                let size = a.data_off + array_size * a.elem.size;
                let obj = self.gc_alloc(st, self.i64t().const_int(size as u64, false))?;
                self.gc_store_header(
                    obj,
                    array_type_index,
                    Some(self.i32t().const_int(array_size as u64, false)),
                )?;
                for (i, v) in vals.iter().enumerate() {
                    let idx = self.i32t().const_int(i as u64, false);
                    let ep = self.gc_elem_ptr(obj, &a, idx)?;
                    self.gc_store_field(ep, &a.elem, *v)?;
                }
                self.push(st, obj.into());
                Ok(())
            }
            Op::ArrayLen => {
                let p = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, p)?;
                let lp = self.gc_gep_const(p, 4)?;
                let len = self.builder.build_load(self.i32t(), lp, "alen")?;
                self.push(st, len);
                Ok(())
            }
            Op::ArrayGet { array_type_index }
            | Op::ArrayGetS { array_type_index }
            | Op::ArrayGetU { array_type_index } => {
                let signed = match op {
                    Op::ArrayGetS { .. } => Some(true),
                    Op::ArrayGetU { .. } => Some(false),
                    _ => None,
                };
                let a = self.array_def(array_type_index)?;
                let idx = as_int(self.pop_ty(st, WTy::I32));
                let obj = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, obj)?;
                let lp = self.gc_gep_const(obj, 4)?;
                let len = self
                    .builder
                    .build_load(self.i32t(), lp, "ag_len")?
                    .into_int_value();
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, idx, len, "ag_ok")?;
                self.branch_or_trap(st, ok, TRAP_OOB)?;
                let ep = self.gc_elem_ptr(obj, &a, idx)?;
                let v = self.gc_load_field(ep, &a.elem, signed)?;
                self.push(st, v);
                Ok(())
            }
            Op::ArraySet { array_type_index } => {
                let a = self.array_def(array_type_index)?;
                let val = self.pop_ty(st, a.elem.ty);
                let idx = as_int(self.pop_ty(st, WTy::I32));
                let obj = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, obj)?;
                let lp = self.gc_gep_const(obj, 4)?;
                let len = self
                    .builder
                    .build_load(self.i32t(), lp, "as_len")?
                    .into_int_value();
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, idx, len, "as_ok")?;
                self.branch_or_trap(st, ok, TRAP_OOB)?;
                let ep = self.gc_elem_ptr(obj, &a, idx)?;
                self.gc_store_field(ep, &a.elem, val)?;
                Ok(())
            }
            Op::ArrayFill { array_type_index } => {
                let a = self.array_def(array_type_index)?;
                let n = as_int(self.pop_ty(st, WTy::I32));
                let val = self.pop_ty(st, a.elem.ty);
                let d = as_int(self.pop_ty(st, WTy::I32));
                let obj = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, obj)?;
                let lp = self.gc_gep_const(obj, 4)?;
                let len = self
                    .builder
                    .build_load(self.i32t(), lp, "af_len")?
                    .into_int_value();
                let lim = self.to_i64(len)?;
                self.range_check_i64(st, d, n, lim, TRAP_OOB)?;
                let end = self.builder.build_int_add(d, n, "af_end")?;
                let i_slot = self.builder.build_alloca(self.i32t(), "af_i")?;
                self.builder.build_store(i_slot, d)?;
                let loop_bb = st.new_bb(self.ctx, "af_loop");
                let body_bb = st.new_bb(self.ctx, "af_body");
                let exit_bb = st.new_bb(self.ctx, "af_exit");
                self.builder.build_unconditional_branch(loop_bb)?;
                st.terminated = true;
                self.pos(st, loop_bb);
                let i = self
                    .builder
                    .build_load(self.i32t(), i_slot, "af_iv")?
                    .into_int_value();
                let cond = self.builder.build_int_compare(
                    IntPredicate::ULT,
                    i,
                    end,
                    "af_cond",
                )?;
                self.builder.build_conditional_branch(cond, body_bb, exit_bb)?;
                st.terminated = true;
                self.pos(st, body_bb);
                let ep = self.gc_elem_ptr(obj, &a, i)?;
                self.gc_store_field(ep, &a.elem, val)?;
                let next = self.builder.build_int_add(
                    i,
                    self.i32t().const_int(1, false),
                    "af_next",
                )?;
                self.builder.build_store(i_slot, next)?;
                self.builder.build_unconditional_branch(loop_bb)?;
                st.terminated = true;
                self.pos(st, exit_bb);
                Ok(())
            }
            Op::ArrayCopy { array_type_index_dst, array_type_index_src } => {
                let ad = self.array_def(array_type_index_dst)?;
                let asrc = self.array_def(array_type_index_src)?;
                let n = as_int(self.pop_ty(st, WTy::I32));
                let si = as_int(self.pop_ty(st, WTy::I32));
                let src = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                let di = as_int(self.pop_ty(st, WTy::I32));
                let dst = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, dst)?;
                self.gc_check_non_null(st, src)?;
                let dlp = self.gc_gep_const(dst, 4)?;
                let dlen = self
                    .builder
                    .build_load(self.i32t(), dlp, "ac_dlen")?
                    .into_int_value();
                let slp = self.gc_gep_const(src, 4)?;
                let slen = self
                    .builder
                    .build_load(self.i32t(), slp, "ac_slen")?
                    .into_int_value();
                let dlim = self.to_i64(dlen)?;
                let slim = self.to_i64(slen)?;
                self.range_check_i64(st, di, n, dlim, TRAP_OOB)?;
                self.range_check_i64(st, si, n, slim, TRAP_OOB)?;
                let i_slot = self.builder.build_alloca(self.i32t(), "ac_i")?;
                self.builder.build_store(i_slot, self.i32t().const_int(0, false))?;
                let loop_bb = st.new_bb(self.ctx, "ac_loop");
                let body_bb = st.new_bb(self.ctx, "ac_body");
                let exit_bb = st.new_bb(self.ctx, "ac_exit");
                self.builder.build_unconditional_branch(loop_bb)?;
                st.terminated = true;
                self.pos(st, loop_bb);
                let k = self
                    .builder
                    .build_load(self.i32t(), i_slot, "ac_kv")?
                    .into_int_value();
                let cond = self.builder.build_int_compare(
                    IntPredicate::ULT,
                    k,
                    n,
                    "ac_cond",
                )?;
                self.builder.build_conditional_branch(cond, body_bb, exit_bb)?;
                st.terminated = true;
                self.pos(st, body_bb);
                let sp = self
                    .builder
                    .build_int_add(si, k, "ac_sidx")?;
                let dp = self
                    .builder
                    .build_int_add(di, k, "ac_didx")?;
                let sep = self.gc_elem_ptr(src, &asrc, sp)?;
                let v = self.gc_load_field(sep, &asrc.elem, None)?;
                let dep = self.gc_elem_ptr(dst, &ad, dp)?;
                self.gc_store_field(dep, &ad.elem, v)?;
                let next = self.builder.build_int_add(
                    k,
                    self.i32t().const_int(1, false),
                    "ac_next",
                )?;
                self.builder.build_store(i_slot, next)?;
                self.builder.build_unconditional_branch(loop_bb)?;
                st.terminated = true;
                self.pos(st, exit_bb);
                Ok(())
            }
            Op::ArrayNewData { array_type_index, array_data_index } => {
                let a = self.array_def(array_type_index)?;
                let len = as_int(self.pop_ty(st, WTy::I32));
                let off = as_int(self.pop_ty(st, WTy::I32));
                let seglen = self.data_seg_len(st, array_data_index as usize)?;
                let seglim = self.to_i64(seglen)?;
                let len64 = self.to_i64(len)?;
                let bytes = self.builder.build_int_mul(
                    len64,
                    self.i64t().const_int(a.elem.size as u64, false),
                    "and_bytes",
                )?;
                let off64 = self.to_i64(off)?;
                let end = self.builder.build_int_add(off64, bytes, "and_end")?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, end, seglim, "and_ok")?;
                self.branch_or_trap(st, ok, TRAP_OOB)?;
                let total = self.builder.build_int_add(
                    bytes,
                    self.i64t().const_int(a.data_off as u64, false),
                    "and_tot",
                )?;
                let obj = self.gc_alloc(st, total)?;
                self.gc_store_header(obj, array_type_index, Some(len))?;
                let dp = self.gc_gep_const(obj, a.data_off)?;
                let sb = self.data_globals[array_data_index as usize].as_pointer_value();
                let sp = self.gc_gep_dyn(sb, off64)?;
                let cp = self.libc("memcpy")?;
                self.call_ptr(cp, &[dp.into(), sp.into(), bytes.into()], "and_copy")?;
                self.push(st, obj.into());
                Ok(())
            }
            Op::ArrayInitData { array_type_index, array_data_index } => {
                let a = self.array_def(array_type_index)?;
                let n = as_int(self.pop_ty(st, WTy::I32));
                let so = as_int(self.pop_ty(st, WTy::I32));
                let d = as_int(self.pop_ty(st, WTy::I32));
                let obj = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, obj)?;
                let lp = self.gc_gep_const(obj, 4)?;
                let len = self
                    .builder
                    .build_load(self.i32t(), lp, "aid_len")?
                    .into_int_value();
                let dlim = self.to_i64(len)?;
                self.range_check_i64(st, d, n, dlim, TRAP_OOB)?;
                let seglen = self.data_seg_len(st, array_data_index as usize)?;
                let seglim = self.to_i64(seglen)?;
                let n64 = self.to_i64(n)?;
                let bytes = self.builder.build_int_mul(
                    n64,
                    self.i64t().const_int(a.elem.size as u64, false),
                    "aid_bytes",
                )?;
                let so64 = self.to_i64(so)?;
                let end = self.builder.build_int_add(so64, bytes, "aid_end")?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, end, seglim, "aid_ok")?;
                self.branch_or_trap(st, ok, TRAP_OOB)?;
                let dp = self.gc_elem_ptr(obj, &a, d)?;
                let sb = self.data_globals[array_data_index as usize].as_pointer_value();
                let sp = self.gc_gep_dyn(sb, so64)?;
                let cp = self.libc("memcpy")?;
                self.call_ptr(cp, &[dp.into(), sp.into(), bytes.into()], "aid_copy")?;
                Ok(())
            }
            Op::ArrayNewElem { array_type_index, array_elem_index } => {
                let a = self.array_def(array_type_index)?;
                let seg = self
                    .info
                    .elems
                    .get(array_elem_index as usize)
                    .cloned()
                    .ok_or_else(|| LowerError::validate("array.new_elem of unknown segment"))?;
                if seg.elem_ty != WTy::FuncRef || a.elem.ty != WTy::FuncRef {
                    return type_err("lower", "array.new_elem supports funcref segments only");
                }
                let len = as_int(self.pop_ty(st, WTy::I32));
                let off = as_int(self.pop_ty(st, WTy::I32));
                let seglen = self.table_seg_len(st, array_elem_index as usize)?;
                let seglim = self.to_i64(seglen)?;
                self.range_check_i64(st, off, len, seglim, TRAP_OOB)?;
                let len64 = self.to_i64(len)?;
                let bytes = self.builder.build_int_mul(
                    len64,
                    self.i64t().const_int(4, false),
                    "ane_bytes",
                )?;
                let total = self.builder.build_int_add(
                    bytes,
                    self.i64t().const_int(a.data_off as u64, false),
                    "ane_tot",
                )?;
                let obj = self.gc_alloc(st, total)?;
                self.gc_store_header(obj, array_type_index, Some(len))?;
                let dp = self.gc_gep_const(obj, a.data_off)?;
                let sb = self.elem_globals[array_elem_index as usize].0.as_pointer_value();
                let off64 = self.to_i64(off)?;
                let eff = self.builder.build_int_mul(
                    off64,
                    self.i64t().const_int(4, false),
                    "ane_off",
                )?;
                let sp = self.gc_gep_dyn(sb, eff)?;
                let cp = self.libc("memcpy")?;
                self.call_ptr(cp, &[dp.into(), sp.into(), bytes.into()], "ane_copy")?;
                self.push(st, obj.into());
                Ok(())
            }
            Op::ArrayInitElem { array_type_index, array_elem_index } => {
                let a = self.array_def(array_type_index)?;
                let seg = self
                    .info
                    .elems
                    .get(array_elem_index as usize)
                    .cloned()
                    .ok_or_else(|| LowerError::validate("array.init_elem of unknown segment"))?;
                if seg.elem_ty != WTy::FuncRef || a.elem.ty != WTy::FuncRef {
                    return type_err("lower", "array.init_elem supports funcref segments only");
                }
                let n = as_int(self.pop_ty(st, WTy::I32));
                let so = as_int(self.pop_ty(st, WTy::I32));
                let d = as_int(self.pop_ty(st, WTy::I32));
                let obj = self.pop_ty(st, WTy::GcRef).into_pointer_value();
                self.gc_check_non_null(st, obj)?;
                let lp = self.gc_gep_const(obj, 4)?;
                let len = self
                    .builder
                    .build_load(self.i32t(), lp, "aie_len")?
                    .into_int_value();
                let dlim = self.to_i64(len)?;
                self.range_check_i64(st, d, n, dlim, TRAP_OOB)?;
                let seglen = self.table_seg_len(st, array_elem_index as usize)?;
                let seglim = self.to_i64(seglen)?;
                self.range_check_i64(st, so, n, seglim, TRAP_OOB)?;
                let n64 = self.to_i64(n)?;
                let bytes = self.builder.build_int_mul(
                    n64,
                    self.i64t().const_int(4, false),
                    "aie_bytes",
                )?;
                let dp = self.gc_elem_ptr(obj, &a, d)?;
                let sb = self.elem_globals[array_elem_index as usize].0.as_pointer_value();
                let so64 = self.to_i64(so)?;
                let eff = self.builder.build_int_mul(
                    so64,
                    self.i64t().const_int(4, false),
                    "aie_off",
                )?;
                let sp = self.gc_gep_dyn(sb, eff)?;
                let cp = self.libc("memcpy")?;
                self.call_ptr(cp, &[dp.into(), sp.into(), bytes.into()], "aie_copy")?;
                Ok(())
            }
            Op::RefTestNonNull { hty } | Op::RefTestNullable { hty } => {
                let nullable = matches!(op, Op::RefTestNullable { .. });
                let v = st
                    .stack
                    .pop()
                    .ok_or_else(|| LowerError::lower("ref.test on empty stack"))?;
                let m = self.gc_ref_matches(v, hty, nullable)?;
                let out = self.i1_to_i32(m)?;
                self.push(st, out.into());
                Ok(())
            }
            Op::RefCastNonNull { hty } | Op::RefCastNullable { hty } => {
                let nullable = matches!(op, Op::RefCastNullable { .. });
                let v = st
                    .stack
                    .pop()
                    .ok_or_else(|| LowerError::lower("ref.cast on empty stack"))?;
                let m = self.gc_ref_matches(v, hty, nullable)?;
                self.branch_or_trap(st, m, TRAP_CAST)?;
                self.push(st, v);
                Ok(())
            }
            Op::BrOnCast { relative_depth, to_ref_type, .. }
            | Op::BrOnCastFail { relative_depth, to_ref_type, .. } => {
                let fail = matches!(op, Op::BrOnCastFail { .. });
                let v = st
                    .stack
                    .pop()
                    .ok_or_else(|| LowerError::lower("br_on_cast on empty stack"))?;
                let len = st.frames.len();
                let depth = relative_depth as usize;
                if depth >= len {
                    return type_err("validate", "br_on_cast depth out of range");
                }
                let tf = len - 1 - depth;
                let label_tys = st.frames[tf].label_tys().to_vec();
                if label_tys.is_empty() {
                    return type_err("validate", "br_on_cast target has no label types");
                }
                let label_block = st.frames[tf].label_block;
                let below = self.peek_n(st, &label_tys[..label_tys.len() - 1]);
                let mut vals = below;
                vals.push(v);
                let m = self
                    .gc_ref_matches(v, to_ref_type.heap_type(), to_ref_type.is_nullable())?;
                let cond = if fail {
                    self.builder.build_not(m, "bcf_not")?
                } else {
                    m
                };
                let fall = st.new_bb(self.ctx, "broncast_fall");
                let pred = st.cur_bb;
                st.frames[tf].label_edges.push((vals, pred));
                self.builder
                    .build_conditional_branch(cond, label_block, fall)?;
                st.terminated = true;
                self.pos(st, fall);
                self.push(st, v);
                Ok(())
            }
            Op::RefNull { hty } => {
                let tags = tags_of(&self.info.types);
                let wty = heap_wty_from_tags(hty, 0, &tags)?;
                match wty {
                    WTy::FuncRef => self.push(
                        st,
                        self.i32t().const_int(u32::MAX as u64, false).into(),
                    ),
                    WTy::GcRef | WTy::ExnRef => {
                        self.push(st, self.i8pt().const_null().into())
                    }
                    _ => return type_err("lower", "ref.null of an unsupported heap type"),
                }
                Ok(())
            }
            Op::RefIsNull => {
                // The stack value type is not known from the opcode alone;
                // check the LLVM type to pick scalar vs pointer null.
                let top = 
                    *st.stack.last().ok_or_else(|| LowerError::lower("ref.is_null on empty stack"))?;
                let is_null = match top {
                    BasicValueEnum::IntValue(v) => self.builder.build_int_compare(
                        IntPredicate::EQ,
                        v,
                        self.i32t().const_int(u32::MAX as u64, false),
                        "refnull",
                    )?,
                    BasicValueEnum::PointerValue(v) => {
                        self.builder.build_is_null(v, "refnullp")?
                    }
                    _ => return type_err("lower", "ref.is_null on a non-reference value"),
                };
                st.stack.pop();
                let out = self
                    .builder
                    .build_int_z_extend(is_null, self.i32t(), "refnull32")?;
                self.push(st, out.into());
                Ok(())
            }
            Op::RefFunc { function_index } => {
                self.push(
                    st,
                    self.i32t().const_int(function_index as u64, false).into(),
                );
                Ok(())
            }
            Op::AtomicFence { .. } => {
                self.builder.build_fence(
                    AtomicOrdering::SequentiallyConsistent,
                    false,
                    "atomic_fence",
                )?;
                Ok(())
            }
            Op::MemoryAtomicNotify { memarg } => self.do_atomic_notify(st, &memarg),
            Op::MemoryAtomicWait32 { memarg } => self.do_atomic_wait(st, &memarg, false),
            Op::MemoryAtomicWait64 { memarg } => self.do_atomic_wait(st, &memarg, true),
            Op::I32AtomicLoad { memarg } => self.do_atomic_load(st, &memarg, WTy::I32, 4),
            Op::I32AtomicLoad8U { memarg } => self.do_atomic_load(st, &memarg, WTy::I32, 1),
            Op::I32AtomicLoad16U { memarg } => self.do_atomic_load(st, &memarg, WTy::I32, 2),
            Op::I64AtomicLoad { memarg } => self.do_atomic_load(st, &memarg, WTy::I64, 8),
            Op::I64AtomicLoad8U { memarg } => self.do_atomic_load(st, &memarg, WTy::I64, 1),
            Op::I64AtomicLoad16U { memarg } => self.do_atomic_load(st, &memarg, WTy::I64, 2),
            Op::I64AtomicLoad32U { memarg } => self.do_atomic_load(st, &memarg, WTy::I64, 4),
            Op::I32AtomicStore { memarg } => self.do_atomic_store(st, &memarg, WTy::I32, 4),
            Op::I32AtomicStore8 { memarg } => self.do_atomic_store(st, &memarg, WTy::I32, 1),
            Op::I32AtomicStore16 { memarg } => self.do_atomic_store(st, &memarg, WTy::I32, 2),
            Op::I64AtomicStore { memarg } => self.do_atomic_store(st, &memarg, WTy::I64, 8),
            Op::I64AtomicStore8 { memarg } => self.do_atomic_store(st, &memarg, WTy::I64, 1),
            Op::I64AtomicStore16 { memarg } => self.do_atomic_store(st, &memarg, WTy::I64, 2),
            Op::I64AtomicStore32 { memarg } => self.do_atomic_store(st, &memarg, WTy::I64, 4),
            Op::I32AtomicRmwAdd { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 4, AtomicRmw::Add),
            Op::I64AtomicRmwAdd { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 8, AtomicRmw::Add),
            Op::I32AtomicRmw8AddU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 1, AtomicRmw::Add),
            Op::I32AtomicRmw16AddU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 2, AtomicRmw::Add),
            Op::I64AtomicRmw8AddU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 1, AtomicRmw::Add),
            Op::I64AtomicRmw16AddU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 2, AtomicRmw::Add),
            Op::I64AtomicRmw32AddU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 4, AtomicRmw::Add),
            Op::I32AtomicRmwSub { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 4, AtomicRmw::Sub),
            Op::I64AtomicRmwSub { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 8, AtomicRmw::Sub),
            Op::I32AtomicRmw8SubU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 1, AtomicRmw::Sub),
            Op::I32AtomicRmw16SubU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 2, AtomicRmw::Sub),
            Op::I64AtomicRmw8SubU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 1, AtomicRmw::Sub),
            Op::I64AtomicRmw16SubU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 2, AtomicRmw::Sub),
            Op::I64AtomicRmw32SubU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 4, AtomicRmw::Sub),
            Op::I32AtomicRmwAnd { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 4, AtomicRmw::And),
            Op::I64AtomicRmwAnd { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 8, AtomicRmw::And),
            Op::I32AtomicRmw8AndU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 1, AtomicRmw::And),
            Op::I32AtomicRmw16AndU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 2, AtomicRmw::And),
            Op::I64AtomicRmw8AndU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 1, AtomicRmw::And),
            Op::I64AtomicRmw16AndU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 2, AtomicRmw::And),
            Op::I64AtomicRmw32AndU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 4, AtomicRmw::And),
            Op::I32AtomicRmwOr { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 4, AtomicRmw::Or),
            Op::I64AtomicRmwOr { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 8, AtomicRmw::Or),
            Op::I32AtomicRmw8OrU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 1, AtomicRmw::Or),
            Op::I32AtomicRmw16OrU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 2, AtomicRmw::Or),
            Op::I64AtomicRmw8OrU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 1, AtomicRmw::Or),
            Op::I64AtomicRmw16OrU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 2, AtomicRmw::Or),
            Op::I64AtomicRmw32OrU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 4, AtomicRmw::Or),
            Op::I32AtomicRmwXor { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 4, AtomicRmw::Xor),
            Op::I64AtomicRmwXor { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 8, AtomicRmw::Xor),
            Op::I32AtomicRmw8XorU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 1, AtomicRmw::Xor),
            Op::I32AtomicRmw16XorU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 2, AtomicRmw::Xor),
            Op::I64AtomicRmw8XorU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 1, AtomicRmw::Xor),
            Op::I64AtomicRmw16XorU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 2, AtomicRmw::Xor),
            Op::I64AtomicRmw32XorU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 4, AtomicRmw::Xor),
            Op::I32AtomicRmwXchg { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 4, AtomicRmw::Xchg),
            Op::I64AtomicRmwXchg { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 8, AtomicRmw::Xchg),
            Op::I32AtomicRmw8XchgU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 1, AtomicRmw::Xchg),
            Op::I32AtomicRmw16XchgU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I32, 2, AtomicRmw::Xchg),
            Op::I64AtomicRmw8XchgU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 1, AtomicRmw::Xchg),
            Op::I64AtomicRmw16XchgU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 2, AtomicRmw::Xchg),
            Op::I64AtomicRmw32XchgU { memarg } => self.do_atomic_rmw(st, &memarg, WTy::I64, 4, AtomicRmw::Xchg),
            Op::I32AtomicRmwCmpxchg { memarg } => self.do_atomic_cmpxchg(st, &memarg, WTy::I32, 4),
            Op::I32AtomicRmw8CmpxchgU { memarg } => self.do_atomic_cmpxchg(st, &memarg, WTy::I32, 1),
            Op::I32AtomicRmw16CmpxchgU { memarg } => self.do_atomic_cmpxchg(st, &memarg, WTy::I32, 2),
            Op::I64AtomicRmwCmpxchg { memarg } => self.do_atomic_cmpxchg(st, &memarg, WTy::I64, 8),
            Op::I64AtomicRmw8CmpxchgU { memarg } => self.do_atomic_cmpxchg(st, &memarg, WTy::I64, 1),
            Op::I64AtomicRmw16CmpxchgU { memarg } => self.do_atomic_cmpxchg(st, &memarg, WTy::I64, 2),
            Op::I64AtomicRmw32CmpxchgU { memarg } => self.do_atomic_cmpxchg(st, &memarg, WTy::I64, 4),
            Op::MemorySize { mem } => {
                let pg = *self
                    .mem_pages
                    .get(mem as usize)
                    .ok_or_else(|| LowerError::validate("memory.size with no memory"))?;
                let pages64 = self.load_global_i64(pg)?;
                let v = if self.mem_is64(mem) {
                    pages64
                } else {
                    self.builder.build_int_truncate(pages64, self.i32t(), "msize32")?
                };
                self.push(st, v.into());
                Ok(())
            }
            Op::MemoryGrow { mem } => {
                if mem as usize >= self.mem_pages.len() {
                    return type_err("validate", "memory.grow references unknown memory");
                }
                let is64 = self.mem_is64(mem);
                let delta = if is64 {
                    as_int(self.pop_ty(st, WTy::I64))
                } else {
                    let d32 = as_int(self.pop_ty(st, WTy::I32));
                    self.builder
                        .build_int_z_extend(d32, self.i64t(), "grow_d64")?
                };
                let f = self.mem_grow(mem)?;
                let old = self.call_i64(f, &[delta.into()], "mem_grow")?;
                let out = if is64 {
                    old
                } else {
                    self.builder.build_int_truncate(old, self.i32t(), "grow_old32")?
                };
                self.push(st, out.into());
                Ok(())
            }
            Op::MemoryInit { data_index, mem } => self.do_memory_init(st, data_index, mem),
            Op::DataDrop { data_index } => {
                let g = self.data_dropped[data_index as usize];
                self.builder
                    .build_store(g.as_pointer_value(), self.i8t().const_int(1, false))?;
                Ok(())
            }
            Op::MemoryCopy { dst_mem, src_mem } => self.do_memory_copy(st, dst_mem, src_mem),
            Op::MemoryFill { mem } => self.do_memory_fill(st, mem),
            Op::TableGet { table } => self.do_table_get(st, table),
            Op::TableSet { table } => self.do_table_set(st, table),
            Op::TableSize { table } => {
                let v = self.load_global_i32(self.table_sizes[table as usize])?;
                self.push(st, v.into());
                Ok(())
            }
            Op::TableGrow { table } => self.do_table_grow(st, table),
            Op::TableFill { table } => self.do_table_fill(st, table),
            Op::TableCopy {
                dst_table,
                src_table,
            } => self.do_table_copy(st, dst_table, src_table),
            Op::TableInit { elem_index, table } => self.do_table_init(st, elem_index, table),
            Op::ElemDrop { elem_index } => {
                let g = self.elem_globals[elem_index as usize].1;
                self.builder
                    .build_store(g.as_pointer_value(), self.i8t().const_int(1, false))?;
                Ok(())
            }
            other => self.lower_numeric_op(st, other),
        }
    }

    fn do_br_table(
        &mut self,
        st: &mut FnState<'ctx>,
        targets: &wasmparser::BrTable<'_>,
    ) -> LResult<()> {
        if st.dead() {
            let _ = self.pop_ty(st, WTy::I32);
            return Ok(());
        }
        let idx = as_int(self.pop_ty(st, WTy::I32));
        let all_targets: Vec<u32> = targets
            .targets()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| LowerError::validate(format!("br_table: {e}")))?
            .into_iter()
            .chain(std::iter::once(targets.default()))
            .collect();
        let default_depth = *all_targets.last().unwrap();
        let _ = default_depth;
        // arity values peeked from the (common) target frame at depth of
        // the default target; validator guarantees all targets agree.
        let len = st.frames.len();
        let tf_default = len - 1 - default_depth as usize;
        let arity_tys = st.frames[tf_default].label_tys().to_vec();
        let vals = self.peek_n(st, &arity_tys);
        // cascade of case blocks, default last
        let mut cur_idx = idx;
        let targets_list: Vec<u32> = targets
            .targets()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| LowerError::validate(format!("br_table: {e}")))?;
        let pred0 = st.cur_bb;
        let mut pred = pred0;
        for (i, depth) in targets_list.iter().enumerate() {
            let tf = len - 1 - *depth as usize;
            let label_block = st.frames[tf].label_block;
            let case_bb = st.new_bb(self.ctx, &format!("brt_case{i}"));
            let next_bb = st.new_bb(self.ctx, &format!("brt_next{i}"));
            self.builder.position_at_end(pred);
            st.cur_bb = pred;
            st.terminated = false;
            let eq = self.builder.build_int_compare(
                IntPredicate::EQ,
                cur_idx,
                self.i32t().const_int(i as u64, false),
                "brt_eq",
            )?;
            self.builder
                .build_conditional_branch(eq, case_bb, next_bb)?;
            st.terminated = true;
            // case block: record edge + branch
            self.pos(st, case_bb);
            st.frames[tf].label_edges.push((vals.clone(), case_bb));
            self.builder.build_unconditional_branch(label_block)?;
            st.terminated = true;
            pred = next_bb;
            cur_idx = idx;
            let _ = cur_idx;
        }
        // default target from final next block
        let tf = len - 1 - default_depth as usize;
        let label_block = st.frames[tf].label_block;
        self.pos(st, pred);
        st.frames[tf].label_edges.push((vals.clone(), pred));
        self.builder.build_unconditional_branch(label_block)?;
        st.terminated = true;
        let base = st.frames[tf_default].base;
        st.stack.truncate(base);
        // Dead region ends at the innermost frame's End: landing pads
        // after that frame are reached via the br_table edges.
        let _ = tf_default;
        self.mark_dead(st, len - 1);
        Ok(())
    }

    fn build_ref_is_null(&mut self, v: BasicValueEnum<'ctx>) -> LResult<IntValue<'ctx>> {
        match v {
            BasicValueEnum::IntValue(i) => Ok(self.builder.build_int_compare(
                IntPredicate::EQ,
                i,
                self.i32t().const_int(u32::MAX as u64, false),
                "isnull",
            )?),
            BasicValueEnum::PointerValue(p) => {
                Ok(self.builder.build_is_null(p, "isnullp")?)
            }
            _ => type_err("lower", "null check on a non-reference value"),
        }
    }

    // --- GC helpers -------------------------------------------------------

    fn gc_dummy_ptr(&self) -> PointerValue<'ctx> {
        self.gc_dummy
            .expect("gc dummy global created in setup")
            .as_pointer_value()
    }
    fn gc_gep_const(&self, base: PointerValue<'ctx>, off: u32) -> LResult<PointerValue<'ctx>> {
        Ok(unsafe {
            self.builder.build_gep(
                self.i8t(),
                base,
                &[self.i64t().const_int(off as u64, false).into()],
                "gc_off",
            )
        }?)
    }
    fn gc_gep_dyn(&self, base: PointerValue<'ctx>, off: IntValue<'ctx>) -> LResult<PointerValue<'ctx>> {
        Ok(unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[off.into()], "gc_doff")
        }?)
    }
    fn gc_alloc(&mut self, st: &mut FnState<'ctx>, size64: IntValue<'ctx>) -> LResult<PointerValue<'ctx>> {
        let malloc = self.libc("malloc")?;
        let alloc_size = self.builder.build_int_add(
            size64,
            self.i64t().const_int(16, false),
            "gc_alloc_size",
        )?;
        let raw = self.call_ptr(malloc, &[alloc_size.into()], "gc_alloc")?;
        let is_null = self.builder.build_is_null(raw, "gc_alloc_null")?;
        let ok = self.builder.build_not(is_null, "gc_alloc_ok")?;
        self.branch_or_trap(st, ok, TRAP_OOM)?;
        // 16-byte hidden prefix: [0] next, [8] mark byte. Return raw+16 so
        // the wasm-visible object header still starts at offset 0.
        let obj = self.gc_gep_const(raw, 16)?;
        let mark_p = self.gc_gep_const(raw, 8)?;
        self.builder
            .build_store(mark_p, self.i8t().const_int(0, false))?;
        let head_g = self
            .gc_head
            .ok_or_else(|| LowerError::lower("gc head global missing"))?;
        let old_head = self.load_global_ptr(head_g)?;
        self.builder.build_store(raw, old_head)?;
        self.store_global(head_g, obj.into())?;
        Ok(obj)
    }
    fn gc_gep_signed(&self, base: PointerValue<'ctx>, off: i64) -> LResult<PointerValue<'ctx>> {
        Ok(unsafe {
            self.builder.build_gep(
                self.i8t(),
                base,
                &[self.i64t().const_int(off as u64, false).into()],
                "gc_soff",
            )
        }?)
    }
    fn gc_type_is_traceable(kind: &TypeKind) -> bool {
        match kind {
            TypeKind::Struct(s) => s
                .fields
                .iter()
                .any(|f| f.packed == 0 && f.ty == WTy::GcRef),
            TypeKind::Array(a) => a.elem.packed == 0 && a.elem.ty == WTy::GcRef,
            TypeKind::Func(_) => false,
        }
    }
    /// Create the GC mark/sweep/free-all helpers. Mark/sweep runs at export
    /// boundaries when no GC reference crosses the host ABI (so module GC
    /// globals are the complete persistent root set) and memory is not
    /// shared; free-all always runs in shim_fini.
    fn gen_gc_helpers(&mut self) -> LResult<()> {
        let types = self.info.types.clone();
        if !types
            .iter()
            .any(|t| matches!(t.kind, TypeKind::Struct(_) | TypeKind::Array(_)))
        {
            return Ok(());
        }
        let mut sweep_ok = !self.mem_shared.iter().any(|s| *s);
        if sweep_ok {
            for (_, kind, idx) in self.info.exports.clone() {
                if matches!(
                    kind,
                    wasmparser::ExternalKind::Func | wasmparser::ExternalKind::FuncExact
                ) {
                    let sig = self.func_sig_of(idx)?;
                    if sig
                        .params
                        .iter()
                        .chain(sig.results.iter())
                        .any(|t| *t == WTy::GcRef)
                    {
                        sweep_ok = false;
                        break;
                    }
                }
            }
        }
        if sweep_ok {
            for imp in self.info.imports.clone() {
                let sig = self.sig_of(imp.type_idx)?.clone();
                if sig
                    .params
                    .iter()
                    .chain(sig.results.iter())
                    .any(|t| *t == WTy::GcRef)
                {
                    sweep_ok = false;
                    break;
                }
            }
        }
        let i8p = self.i8pt();
        let i8t = self.i8t();
        let i32t = self.i32t();
        let i64t = self.i64t();
        let void_ty = self.ctx.void_type();
        if sweep_ok {
            let mark_name = format!("{}$gc_mark", self.prefix());
            let mark_ty = void_ty.fn_type(&[i8p.into()], false);
            let mark_f = self.hidden_fn(&mark_name, mark_ty);
            self.gc_mark_fn = Some(mark_f);
            let entry = self.ctx.append_basic_block(mark_f, "entry");
            let check = self.ctx.append_basic_block(mark_f, "check");
            let domark = self.ctx.append_basic_block(mark_f, "domark");
            let ret = self.ctx.append_basic_block(mark_f, "ret");
            self.builder.position_at_end(entry);
            let p = mark_f.get_params()[0].into_pointer_value();
            let bits = self.builder.build_ptr_to_int(p, i64t, "gm_bits")?;
            let low = self.builder.build_and(bits, i64t.const_int(1, false), "gm_low")?;
            let is_i31 =
                self.builder
                    .build_int_compare(IntPredicate::NE, low, i64t.const_int(0, false), "gm_i31")?;
            let is_null = self.builder.build_is_null(p, "gm_null")?;
            let skip = self.builder.build_or(is_null, is_i31, "gm_skip")?;
            self.builder.build_conditional_branch(skip, ret, check)?;
            self.builder.position_at_end(check);
            let mark_p = self.gc_gep_signed(p, -8)?;
            let mark = self.builder.build_load(i8t, mark_p, "gm_mark")?;
            let marked = self.builder.build_int_compare(
                IntPredicate::NE,
                mark.into_int_value(),
                i8t.const_int(0, false),
                "gm_marked",
            )?;
            self.builder.build_conditional_branch(marked, ret, domark)?;
            self.builder.position_at_end(domark);
            self.builder.build_store(mark_p, i8t.const_int(1, false))?;
            let id = self
                .builder
                .build_load(i32t, p, "gm_type")?
                .into_int_value();
            let mut case_blocks: Vec<(u32, BasicBlock<'ctx>)> = Vec::new();
            let mut cases: Vec<(IntValue<'ctx>, BasicBlock<'ctx>)> = Vec::new();
            for (idx, td) in types.iter().enumerate() {
                if Self::gc_type_is_traceable(&td.kind) {
                    let bb = self.ctx.append_basic_block(mark_f, "gm_case");
                    cases.push((i32t.const_int(idx as u64, false), bb));
                    case_blocks.push((idx as u32, bb));
                }
            }
            self.builder.build_switch(id, ret, &cases)?;
            for (idx, bb) in case_blocks {
                self.builder.position_at_end(bb);
                match &types[idx as usize].kind {
                    TypeKind::Struct(s) => {
                        for f in s.fields.iter().filter(|f| f.packed == 0 && f.ty == WTy::GcRef) {
                            let fp = self.gc_gep_const(p, f.offset)?;
                            let child = self
                                .builder
                                .build_load(i8p, fp, "gm_child")?
                                .into_pointer_value();
                            self.builder.build_call(mark_f, &[child.into()], "gm_call")?;
                        }
                        self.builder.build_unconditional_branch(ret)?;
                    }
                    TypeKind::Array(a) => {
                        let lenp = self.gc_gep_const(p, 4)?;
                        let len = self
                            .builder
                            .build_load(i32t, lenp, "gm_len")?
                            .into_int_value();
                        let i_slot = self.builder.build_alloca(i32t, "gm_i")?;
                        self.builder.build_store(i_slot, i32t.const_int(0, false))?;
                        let loop_bb = self.ctx.append_basic_block(mark_f, "gm_loop");
                        let elem_bb = self.ctx.append_basic_block(mark_f, "gm_elem");
                        self.builder.build_unconditional_branch(loop_bb)?;
                        self.builder.position_at_end(loop_bb);
                        let i = self
                            .builder
                            .build_load(i32t, i_slot, "gm_iv")?
                            .into_int_value();
                        let more =
                            self.builder
                                .build_int_compare(IntPredicate::ULT, i, len, "gm_more")?;
                        self.builder.build_conditional_branch(more, elem_bb, ret)?;
                        self.builder.position_at_end(elem_bb);
                        let i64v = self.builder.build_int_z_extend(i, i64t, "gm_i64")?;
                        let off = self.builder.build_int_mul(
                            i64v,
                            i64t.const_int(a.elem.size as u64, false),
                            "gm_off",
                        )?;
                        let off2 = self.builder.build_int_add(
                            off,
                            i64t.const_int(a.data_off as u64, false),
                            "gm_off2",
                        )?;
                        let ep = self.gc_gep_dyn(p, off2)?;
                        let child = self
                            .builder
                            .build_load(i8p, ep, "gm_echild")?
                            .into_pointer_value();
                        self.builder.build_call(mark_f, &[child.into()], "gm_ecall")?;
                        let next = self.builder.build_int_add(
                            i,
                            i32t.const_int(1, false),
                            "gm_next",
                        )?;
                        self.builder.build_store(i_slot, next)?;
                        self.builder.build_unconditional_branch(loop_bb)?;
                    }
                    TypeKind::Func(_) => {
                        self.builder.build_unconditional_branch(ret)?;
                    }
                }
            }
            self.builder.position_at_end(ret);
            self.builder.build_return(None)?;
            // sweep function
            let sweep_name = format!("{}$gc_sweep", self.prefix());
            let sweep_ty = void_ty.fn_type(&[], false);
            let sweep_f = self.hidden_fn(&sweep_name, sweep_ty);
            self.gc_sweep_fn = Some(sweep_f);
            let entry = self.ctx.append_basic_block(sweep_f, "entry");
            let loop_bb = self.ctx.append_basic_block(sweep_f, "loop");
            let body_bb = self.ctx.append_basic_block(sweep_f, "body");
            let keep_bb = self.ctx.append_basic_block(sweep_f, "keep");
            let drop_bb = self.ctx.append_basic_block(sweep_f, "drop");
            let done_bb = self.ctx.append_basic_block(sweep_f, "done");
            self.builder.position_at_end(entry);
            for (i, g) in self.info.globals.clone().iter().enumerate() {
                if g.ty == WTy::GcRef {
                    let root = self.load_global_ptr(self.global_values[i])?;
                    self.builder.build_call(mark_f, &[root.into()], "gc_root")?;
                }
            }
            let head_g = self
                .gc_head
                .ok_or_else(|| LowerError::lower("gc head global missing"))?;
            // link_slot holds the address of the pointer slot that currently
            // contains the object being visited (initially &gc_head; after a
            // kept object it becomes the address of that object's next field).
            let link_slot = self.builder.build_alloca(i8p, "gc_link")?;
            let head_addr = head_g.as_pointer_value();
            self.builder.build_store(link_slot, head_addr)?;
            self.builder.build_unconditional_branch(loop_bb)?;
            self.builder.position_at_end(loop_bb);
            let link_addr = self
                .builder
                .build_load(i8p, link_slot, "gc_linkv")?
                .into_pointer_value();
            let cur = self
                .builder
                .build_load(i8p, link_addr, "gc_cur")?
                .into_pointer_value();
            let is_null = self.builder.build_is_null(cur, "gc_cur_null")?;
            self.builder.build_conditional_branch(is_null, done_bb, body_bb)?;
            self.builder.position_at_end(body_bb);
            let raw = self.gc_gep_signed(cur, -16)?;
            let mark_p = self.gc_gep_signed(cur, -8)?;
            let next = self
                .builder
                .build_load(i8p, raw, "gc_next")?
                .into_pointer_value();
            let mark = self.builder.build_load(i8t, mark_p, "gc_markv")?;
            let marked = self.builder.build_int_compare(
                IntPredicate::NE,
                mark.into_int_value(),
                i8t.const_int(0, false),
                "gc_markedv",
            )?;
            self.builder.build_conditional_branch(marked, keep_bb, drop_bb)?;
            self.builder.position_at_end(keep_bb);
            self.builder.build_store(mark_p, i8t.const_int(0, false))?;
            self.builder.build_store(link_slot, raw)?;
            self.builder.build_unconditional_branch(loop_bb)?;
            self.builder.position_at_end(drop_bb);
            self.builder.build_store(link_addr, next)?;
            let free_fn = self.libc("free")?;
            self.call_void(free_fn, &[raw.into()], "gc_free")?;
            self.builder.build_unconditional_branch(loop_bb)?;
            self.builder.position_at_end(done_bb);
            self.builder.build_return(None)?;
        }
        // free-all helper: release any objects still rooted in globals/host
        // at instance teardown.
        let free_all_name = format!("{}$gc_free_all", self.prefix());
        let free_all_ty = void_ty.fn_type(&[], false);
        let free_all = self.hidden_fn(&free_all_name, free_all_ty);
        self.gc_free_all_fn = Some(free_all);
        let entry = self.ctx.append_basic_block(free_all, "entry");
        let loop_bb = self.ctx.append_basic_block(free_all, "loop");
        let body_bb = self.ctx.append_basic_block(free_all, "body");
        let done_bb = self.ctx.append_basic_block(free_all, "done");
        self.builder.position_at_end(entry);
        self.builder.build_unconditional_branch(loop_bb)?;
        self.builder.position_at_end(loop_bb);
        let head_g = self
            .gc_head
            .ok_or_else(|| LowerError::lower("gc head global missing"))?;
        let head_addr = head_g.as_pointer_value();
        let cur = self
            .builder
            .build_load(i8p, head_addr, "gcf_cur")?
            .into_pointer_value();
        let is_null = self.builder.build_is_null(cur, "gcf_null")?;
        self.builder.build_conditional_branch(is_null, done_bb, body_bb)?;
        self.builder.position_at_end(body_bb);
        let raw = self.gc_gep_signed(cur, -16)?;
        let next = self
            .builder
            .build_load(i8p, raw, "gcf_next")?
            .into_pointer_value();
        self.builder.build_store(head_addr, next)?;
        let free_fn = self.libc("free")?;
        self.call_void(free_fn, &[raw.into()], "gcf_free")?;
        self.builder.build_unconditional_branch(loop_bb)?;
        self.builder.position_at_end(done_bb);
        self.builder.build_return(None)?;
        Ok(())
    }
    fn gc_store_header(
        &self,
        obj: PointerValue<'ctx>,
        type_idx: u32,
        len: Option<IntValue<'ctx>>,
    ) -> LResult<()> {
        let p0 = self.gc_gep_const(obj, 0)?;
        self.builder.build_store(
            p0,
            self.i32t().const_int(type_idx as u64, false),
        )?;
        if let Some(l) = len {
            let p4 = self.gc_gep_const(obj, 4)?;
            self.builder.build_store(p4, l)?;
        }
        Ok(())
    }
    fn gc_check_non_null(&mut self, st: &mut FnState<'ctx>, p: PointerValue<'ctx>) -> LResult<()> {
        let is_null = self.builder.build_is_null(p, "gc_isnull")?;
        let ok = self.builder.build_not(is_null, "gc_notnull")?;
        self.branch_or_trap(st, ok, TRAP_NULL_GC)
    }
    fn struct_def(&self, idx: u32) -> LResult<StructDef> {
        match self.info.types.get(idx as usize).map(|t| &t.kind) {
            Some(TypeKind::Struct(s)) => Ok(s.clone()),
            _ => type_err("validate", format!("type index {idx} is not a struct type")),
        }
    }
    fn array_def(&self, idx: u32) -> LResult<ArrayDef> {
        match self.info.types.get(idx as usize).map(|t| &t.kind) {
            Some(TypeKind::Array(a)) => Ok(a.clone()),
            _ => type_err("validate", format!("type index {idx} is not an array type")),
        }
    }
    fn gc_load_field(
        &self,
        ptr: PointerValue<'ctx>,
        f: &FieldDef,
        signed: Option<bool>,
    ) -> LResult<BasicValueEnum<'ctx>> {
        if f.packed != 0 {
            let raw = if f.packed == 8 {
                self.builder.build_load(self.i8t(), ptr, "gc_p8")?
            } else {
                self.builder.build_load(self.ctx.i16_type(), ptr, "gc_p16")?
            }
            .into_int_value();
            let ext = if signed == Some(true) {
                self.builder.build_int_s_extend(raw, self.i32t(), "gc_sext")?
            } else {
                self.builder.build_int_z_extend(raw, self.i32t(), "gc_zext")?
            };
            Ok(ext.into())
        } else {
            Ok(self.builder.build_load(llvm_ty(self.ctx, f.ty), ptr, "gc_ld")?)
        }
    }
    fn gc_store_field(
        &self,
        ptr: PointerValue<'ctx>,
        f: &FieldDef,
        v: BasicValueEnum<'ctx>,
    ) -> LResult<()> {
        if f.packed != 0 {
            let iv = as_int(v);
            if f.packed == 8 {
                let t = self.builder.build_int_truncate(iv, self.i8t(), "gc_t8")?;
                self.builder.build_store(ptr, t)?;
            } else {
                let t = self.builder.build_int_truncate(iv, self.ctx.i16_type(), "gc_t16")?;
                self.builder.build_store(ptr, t)?;
            }
        } else {
            self.builder.build_store(ptr, v)?;
        }
        Ok(())
    }
    fn gc_elem_ptr(
        &self,
        obj: PointerValue<'ctx>,
        a: &ArrayDef,
        idx: IntValue<'ctx>,
    ) -> LResult<PointerValue<'ctx>> {
        let idx64 = self.to_i64(idx)?;
        let off = self.builder.build_int_mul(
            idx64,
            self.i64t().const_int(a.elem.size as u64, false),
            "gc_eoff",
        )?;
        let off2 = self.builder.build_int_add(
            off,
            self.i64t().const_int(a.data_off as u64, false),
            "gc_eoff2",
        )?;
        self.gc_gep_dyn(obj, off2)
    }
    fn func_type_index(&self, funcidx: u32) -> Option<u32> {
        let n_imp = self.info.imports.len() as u32;
        if funcidx < n_imp {
            self.info
                .imports
                .get(funcidx as usize)
                .map(|i| i.type_idx)
        } else {
            self.info
                .func_type_idxs
                .get((funcidx - n_imp) as usize)
                .copied()
        }
    }
    fn type_is_subtype(&self, sub: u32, sup: u32) -> bool {
        let mut cur = Some(sub);
        let mut guard = 0usize;
        while let Some(c) = cur {
            if c == sup {
                return true;
            }
            guard += 1;
            if guard > self.info.types.len() + 1 {
                return false;
            }
            cur = self
                .info
                .types
                .get(c as usize)
                .and_then(|t| t.supertype);
        }
        false
    }
    /// Runtime cast/test predicate: returns i1 = the reference `v` matches
    /// heap type `hty` (with null allowed when `nullable`).
    fn gc_ref_matches(
        &self,
        v: BasicValueEnum<'ctx>,
        hty: wasmparser::HeapType,
        nullable: bool,
    ) -> LResult<IntValue<'ctx>> {
        use wasmparser::{AbstractHeapType as A, HeapType as H};
        let i1t = self.ctx.bool_type();
        let false_v = i1t.const_int(0, false);
        let true_v = i1t.const_int(1, false);
        let (is_null, matched) = match v {
            BasicValueEnum::IntValue(iv) => {
                let is_null = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    iv,
                    self.i32t().const_int(u32::MAX as u64, false),
                    "gc_fnull",
                )?;
                let mut acc = false_v;
                match hty {
                    H::Abstract { ty: A::Func, .. } => {
                        acc = self.builder.build_not(is_null, "gc_func_nn")?;
                    }
                    H::Abstract {
                        ty: A::NoFunc | A::None,
                        ..
                    } => {}
                    H::Concrete(idx) | H::Exact(idx) => {
                        let target = heap_index(idx, 0)
                            .ok_or_else(|| LowerError::validate("unresolved cast target"))?;
                        let exact = matches!(hty, H::Exact(_));
                        let n_imp = self.info.imports.len() as u32;
                        let total = n_imp + self.info.func_type_idxs.len() as u32;
                        for f in 0..total {
                            if let Some(ft) = self.func_type_index(f) {
                                let ok = if exact {
                                    ft == target
                                } else {
                                    self.type_is_subtype(ft, target)
                                };
                                if ok {
                                    let eq = self.builder.build_int_compare(
                                        IntPredicate::EQ,
                                        iv,
                                        self.i32t().const_int(f as u64, false),
                                        "gc_feq",
                                    )?;
                                    acc = self.builder.build_or(acc, eq, "gc_for")?;
                                }
                            }
                        }
                    }
                    H::Abstract { ty: A::Exn | A::NoExn, .. } => {}
                    _ => {
                        return type_err(
                            "lower",
                            "ref test/cast of a function reference against a GC heap type",
                        )
                    }
                }
                (is_null, acc)
            }
            BasicValueEnum::PointerValue(p) => {
                let is_null = self.builder.build_is_null(p, "gc_pnull")?;
                let not_null = self.builder.build_not(is_null, "gc_pnn")?;
                let bits = self.builder.build_ptr_to_int(p, self.i64t(), "gc_bits")?;
                let tag = self.builder.build_and(
                    bits,
                    self.i64t().const_int(1, false),
                    "gc_tag",
                )?;
                let is_i31 = self.builder.build_int_compare(
                    IntPredicate::NE,
                    tag,
                    self.i64t().const_int(0, false),
                    "gc_isi31",
                )?;
                let dummy = self.gc_dummy_ptr();
                let safe_cond = self.builder.build_or(is_null, is_i31, "gc_safecond")?;
                let safe = self.builder.build_select(safe_cond, dummy, p, "gc_safe")?;
                let safe_p = safe.into_pointer_value();
                let hp = self.gc_gep_const(safe_p, 0)?;
                let id = self
                    .builder
                    .build_load(self.i32t(), hp, "gc_id")?
                    .into_int_value();
                let cmp_id = |id_val: IntValue<'ctx>, tid: u32| -> LResult<IntValue<'ctx>> {
                    Ok(self.builder.build_int_compare(
                        IntPredicate::EQ,
                        id_val,
                        self.i32t().const_int(tid as u64, false),
                        "gc_ideq",
                    )?)
                };
                let mut acc = false_v;
                match hty {
                    H::Abstract { ty: A::Any, .. } | H::Abstract { ty: A::Extern, .. } => {
                        acc = not_null;
                    }
                    H::Abstract {
                        ty: A::None | A::NoExtern | A::NoFunc | A::NoExn,
                        ..
                    } => {}
                    H::Abstract { ty: A::I31, .. } => acc = is_i31,
                    H::Abstract { ty: A::Eq, .. } => {
                        acc = is_i31;
                        for (t, td) in self.info.types.iter().enumerate() {
                            if matches!(td.kind, TypeKind::Struct(_) | TypeKind::Array(_)) {
                                let eq = cmp_id(id, t as u32)?;
                                acc = self.builder.build_or(acc, eq, "gc_eqor")?;
                            }
                        }
                    }
                    H::Abstract { ty: A::Struct, .. } => {
                        for (t, td) in self.info.types.iter().enumerate() {
                            if matches!(td.kind, TypeKind::Struct(_)) {
                                let eq = cmp_id(id, t as u32)?;
                                acc = self.builder.build_or(acc, eq, "gc_stror")?;
                            }
                        }
                    }
                    H::Abstract { ty: A::Array, .. } => {
                        for (t, td) in self.info.types.iter().enumerate() {
                            if matches!(td.kind, TypeKind::Array(_)) {
                                let eq = cmp_id(id, t as u32)?;
                                acc = self.builder.build_or(acc, eq, "gc_arror")?;
                            }
                        }
                    }
                    H::Abstract { ty: A::Func | A::NoFunc, .. } => {}
                    H::Concrete(idx) | H::Exact(idx) => {
                        let target = heap_index(idx, 0)
                            .ok_or_else(|| LowerError::validate("unresolved cast target"))?;
                        let exact = matches!(hty, H::Exact(_));
                        for (t, td) in self.info.types.iter().enumerate() {
                            if !matches!(td.kind, TypeKind::Struct(_) | TypeKind::Array(_)) {
                                continue;
                            }
                            let ok = if exact {
                                t as u32 == target
                            } else {
                                self.type_is_subtype(t as u32, target)
                            };
                            if ok {
                                let eq = cmp_id(id, t as u32)?;
                                acc = self.builder.build_or(acc, eq, "gc_conor")?;
                            }
                        }
                    }
                    H::Abstract { ty: A::Exn | A::NoExn, .. } => {
                        acc = not_null;
                    }
                    _ => {
                        return type_err("lower", "unsupported heap type in ref test/cast")
                    }
                }
                (is_null, acc)
            }
            _ => return type_err("lower", "ref test/cast on a non-reference value"),
        };
        if nullable {
            Ok(self.builder.build_or(is_null, matched, "gc_nullok")?)
        } else {
            Ok(matched)
        }
    }
    fn i1_to_i32(&self, b: IntValue<'ctx>) -> LResult<IntValue<'ctx>> {
        Ok(self
            .builder
            .build_int_z_extend(b, self.i32t(), "b32")?)
    }

    /// `call_ref ti`: the function reference value (i32 func index, -1 =
    /// null) is on the stack below the arguments. Null or signature mismatch
    /// traps like `call_indirect`.
    fn do_call_ref(&mut self, st: &mut FnState<'ctx>, type_index: u32) -> LResult<()> {
        let sig = self.sig_of(type_index)?.clone();
        if sig.params.iter().any(|t| *t == WTy::Unsupported)
            || sig.results.iter().any(|t| *t == WTy::Unsupported)
        {
            return type_err("lower", "call_ref signature uses an unsupported type");
        }
        let idx = as_int(self.pop_ty(st, WTy::FuncRef));
        let args = self.pop_n(st, &sig.params);
        let nonneg = self.builder.build_int_compare(
            IntPredicate::SGE,
            idx,
            self.i32t().const_int(0, false),
            "cr_nonneg",
        )?;
        self.branch_or_trap(st, nonneg, TRAP_NULL_REF)?;
        let got_ptr_b = self.resolve_funcref(
            self.func_ptrs.unwrap().as_pointer_value(),
            self.func_sigs.unwrap().as_pointer_value(),
            idx,
        )?;
        let got_ptr = got_ptr_b.0.into_pointer_value();
        let got_sig = got_ptr_b.1.into_int_value();
        let want_sig = self.type_id_of(type_index)?;
        let sig_ok = self.builder.build_int_compare(
            IntPredicate::EQ,
            got_sig,
            self.i32t().const_int(want_sig as u64, false),
            "cr_sigok",
        )?;
        self.branch_or_trap(st, sig_ok, TRAP_CALL_INDIRECT)?;
        let fty = self.trap_fn_type(&sig);
        let mut margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> = Vec::new();
        margs.push(st.trap_ptr.into());
        for a in &args {
            margs.push((*a).into());
        }
        let results_ptr: PointerValue<'ctx> = if sig.results.is_empty() {
            self.i8pt().const_null()
        } else {
            let sty = self.results_struct_ty(&sig).expect("results struct");
            self.builder.build_alloca(sty, "cr_results")?
        };
        margs.push(results_ptr.into());
        self.builder
            .build_indirect_call(fty, got_ptr, &margs, "call_ref")?;
        self.check_trap_propagate(st)?;
        self.check_exception_propagate(st)?;
        if !sig.results.is_empty() {
            let sty = self.results_struct_ty(&sig).expect("results struct");
            for (i, t) in sig.results.iter().enumerate() {
                let field = self
                    .builder
                    .build_struct_gep(sty, results_ptr, i as u32, "cr_res")?;
                let v = self
                    .builder
                    .build_load(llvm_ty(self.ctx, *t), field, "cr_resv")?;
                self.push(st, v);
            }
        }
        Ok(())
    }

    fn do_call_indirect(
        &mut self,
        st: &mut FnState<'ctx>,
        type_index: u32,
        table_index: u32,
    ) -> LResult<()> {
        let sig = self.sig_of(type_index)?.clone();
        if sig.params.iter().any(|t| *t == WTy::Unsupported)
            || sig.results.iter().any(|t| *t == WTy::Unsupported)
        {
            return type_err("lower", "call_indirect signature uses an unsupported type");
        }
        let idx = as_int(self.pop_ty(st, WTy::I32));
        let args = self.pop_n(st, &sig.params);
        let entries = self.load_global_ptr(self.table_ptrs[table_index as usize])?;
        let size = self.load_global_i32(self.table_sizes[table_index as usize])?;
        let in_range = self
            .builder
            .build_int_compare(IntPredicate::ULT, idx, size, "ci_range")?;
        // Bounds first: never load an entry for an out-of-range index.
        self.branch_or_trap(st, in_range, TRAP_CALL_INDIRECT)?;
        let entry = self.entry_ptr(entries, idx)?;
        let sig_f = self
            .builder
            .build_struct_gep(self.entry_ty, entry, 1, "ci_sigf")?;
        let got_sig = self
            .builder
            .build_load(self.i32t(), sig_f, "ci_sig")?
            .into_int_value();
        let entry2 = self.entry_ptr(entries, idx)?;
        let ptr_f = self
            .builder
            .build_struct_gep(self.entry_ty, entry2, 2, "ci_ptrf")?;
        let got_ptr = self
            .builder
            .build_load(self.i8pt(), ptr_f, "ci_ptr")?
            .into_pointer_value();
        let want_sig = self.type_id_of(type_index)?;
        let sig_ok = self.builder.build_int_compare(
            IntPredicate::EQ,
            got_sig,
            self.i32t().const_int(want_sig as u64, false),
            "ci_sigok",
        )?;
        let ptr_int = self
            .builder
            .build_ptr_to_int(got_ptr, self.i64t(), "ci_pint")?;
        let ptr_ok = self.builder.build_int_compare(
            IntPredicate::NE,
            ptr_int,
            self.i64t().const_int(0, false),
            "ci_ptrok",
        )?;
        let ok1 = self.builder.build_and(in_range, sig_ok, "ci_ok1")?;
        let ok = self.builder.build_and(ok1, ptr_ok, "ci_ok")?;
        self.branch_or_trap(st, ok, TRAP_CALL_INDIRECT)?;
        let fty = self.trap_fn_type(&sig);
        let mut margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> = Vec::new();
        margs.push(st.trap_ptr.into());
        for a in &args {
            margs.push((*a).into());
        }
        let results_ptr: PointerValue<'ctx>;
        if sig.results.is_empty() {
            results_ptr = self.i8pt().const_null();
        } else {
            let sty = self.results_struct_ty(&sig).expect("results struct");
            results_ptr = self.builder.build_alloca(sty, "ci_results")?;
        }
        margs.push(results_ptr.into());
        self.builder
            .build_indirect_call(fty, got_ptr, &margs, "call_ind")?;
        self.check_trap_propagate(st)?;
        self.check_exception_propagate(st)?;
        if !sig.results.is_empty() {
            let sty = self.results_struct_ty(&sig).expect("results struct");
            for (i, t) in sig.results.iter().enumerate() {
                let field = self
                    .builder
                    .build_struct_gep(sty, results_ptr, i as u32, "ci_res")?;
                let v = self
                    .builder
                    .build_load(llvm_ty(self.ctx, *t), field, "ci_resv")?;
                self.push(st, v);
            }
        }
        Ok(())
    }

    fn table_seg_len(&self, st: &mut FnState<'ctx>, seg: usize) -> LResult<IntValue<'ctx>> {
        let dropped = self
            .builder
            .build_load(
                self.i8t(),
                self.elem_globals[seg].1.as_pointer_value(),
                "seg_dropped",
            )?
            .into_int_value();
        let is_dropped = self.builder.build_int_compare(
            IntPredicate::NE,
            dropped,
            self.i8t().const_int(0, false),
            "seg_drop",
        )?;
        let len_full = self
            .i32t()
            .const_int(self.info.elems[seg].items.len() as u64, false);
        let len: BasicValueEnum<'ctx> = self.builder.build_select(
            is_dropped,
            self.i32t().const_int(0, false),
            len_full,
            "seg_len",
        )?;
        Ok(len.into_int_value())
    }
    fn do_table_get(&mut self, st: &mut FnState<'ctx>, table: u32) -> LResult<()> {
        let idx = as_int(self.pop_ty(st, WTy::I32));
        let size = self.load_global_i32(self.table_sizes[table as usize])?;
        let ok = self
            .builder
            .build_int_compare(IntPredicate::ULT, idx, size, "tg_ok")?;
        self.branch_or_trap(st, ok, TRAP_TABLE_OOB)?;
        let entries = self.load_global_ptr(self.table_ptrs[table as usize])?;
        let entry = self.entry_ptr(entries, idx)?;
        let f0 = self
            .builder
            .build_struct_gep(self.entry_ty, entry, 0, "tg_f0")?;
        let v = self.builder.build_load(self.i32t(), f0, "tg_v")?;
        self.push(st, v);
        Ok(())
    }
    fn do_table_set(&mut self, st: &mut FnState<'ctx>, table: u32) -> LResult<()> {
        let val = as_int(self.pop_ty(st, WTy::FuncRef));
        let idx = as_int(self.pop_ty(st, WTy::I32));
        let size = self.load_global_i32(self.table_sizes[table as usize])?;
        let ok = self
            .builder
            .build_int_compare(IntPredicate::ULT, idx, size, "ts_ok")?;
        self.branch_or_trap(st, ok, TRAP_TABLE_OOB)?;
        let entries = self.load_global_ptr(self.table_ptrs[table as usize])?;
        self.store_entry(
            entries,
            idx,
            val,
            self.func_ptrs.unwrap().as_pointer_value(),
            self.func_sigs.unwrap().as_pointer_value(),
        )?;
        Ok(())
    }
    fn do_table_grow(&mut self, st: &mut FnState<'ctx>, table: u32) -> LResult<()> {
        let delta = as_int(self.pop_ty(st, WTy::I32));
        let val = as_int(self.pop_ty(st, WTy::FuncRef));
        let f = self.table_grow()?;
        let maximum = self.info.tables[table as usize].maximum;
        let max_i = match maximum {
            Some(m) => self.i64t().const_int(m, false),
            None => self.i64t().const_int(u64::MAX, false),
        };
        // helper treats maximum<0 as none; pass -1 via all-ones when no max
        let max_arg = if maximum.is_none() {
            self.i64t().const_int(u64::MAX, false)
        } else {
            max_i
        };
        let r = self.call_i32(
            f,
            &[
                self.table_ptrs[table as usize].as_pointer_value().into(),
                self.table_sizes[table as usize].as_pointer_value().into(),
                self.table_caps[table as usize].as_pointer_value().into(),
                max_arg.into(),
                delta.into(),
                val.into(),
                self.func_ptrs.unwrap().as_pointer_value().into(),
                self.func_sigs.unwrap().as_pointer_value().into(),
            ],
            "table_grow_call",
        )?;
        self.push(st, r.into());
        Ok(())
    }
    fn do_table_fill(&mut self, st: &mut FnState<'ctx>, table: u32) -> LResult<()> {
        let n = as_int(self.pop_ty(st, WTy::I32));
        let val = as_int(self.pop_ty(st, WTy::FuncRef));
        let start = as_int(self.pop_ty(st, WTy::I32));
        let size = self.load_global_i32(self.table_sizes[table as usize])?;
        self.range_check_i64(
            st,
            start,
            n,
            {
                let s64 = self
                    .builder
                    .build_int_z_extend_or_bit_cast(size, self.i64t(), "fs64")?;
                s64
            },
            TRAP_TABLE_OOB,
        )?;
        let f = self.table_fill()?;
        let entries = self.load_global_ptr(self.table_ptrs[table as usize])?;
        self.builder.build_call(
            f,
            &[
                entries.into(),
                start.into(),
                n.into(),
                val.into(),
                self.func_ptrs.unwrap().as_pointer_value().into(),
                self.func_sigs.unwrap().as_pointer_value().into(),
            ],
            "table_fill_call",
        )?;
        Ok(())
    }
    fn do_table_copy(
        &mut self,
        st: &mut FnState<'ctx>,
        dst_table: u32,
        src_table: u32,
    ) -> LResult<()> {
        let n = as_int(self.pop_ty(st, WTy::I32));
        let src = as_int(self.pop_ty(st, WTy::I32));
        let dst = as_int(self.pop_ty(st, WTy::I32));
        let dsize = self.load_global_i32(self.table_sizes[dst_table as usize])?;
        let d64 = self
            .builder
            .build_int_z_extend_or_bit_cast(dsize, self.i64t(), "ds64")?;
        self.range_check_i64(st, dst, n, d64, TRAP_TABLE_OOB)?;
        let ssize = self.load_global_i32(self.table_sizes[src_table as usize])?;
        let s64 = self
            .builder
            .build_int_z_extend_or_bit_cast(ssize, self.i64t(), "ss64")?;
        self.range_check_i64(st, src, n, s64, TRAP_TABLE_OOB)?;
        let dentries = self.load_global_ptr(self.table_ptrs[dst_table as usize])?;
        let sentries = self.load_global_ptr(self.table_ptrs[src_table as usize])?;
        let dptr = self.entry_ptr(dentries, dst)?;
        let sptr = self.entry_ptr(sentries, src)?;
        let n64 = self
            .builder
            .build_int_z_extend_or_bit_cast(n, self.i64t(), "n64")?;
        let bytes = self
            .builder
            .build_int_mul(n64, self.i64t().const_int(16, false), "bytes")?;
        let mv = self.libc("memmove")?;
        self.call_ptr(mv, &[dptr.into(), sptr.into(), bytes.into()], "table_copy")?;
        Ok(())
    }
    fn do_table_init(
        &mut self,
        st: &mut FnState<'ctx>,
        elem_index: u32,
        table: u32,
    ) -> LResult<()> {
        let n = as_int(self.pop_ty(st, WTy::I32));
        let src = as_int(self.pop_ty(st, WTy::I32));
        let dst = as_int(self.pop_ty(st, WTy::I32));
        let seglen = self.table_seg_len(st, elem_index as usize)?;
        self.range_check_i64(
            st,
            src,
            n,
            {
                let l = self
                    .builder
                    .build_int_z_extend_or_bit_cast(seglen, self.i64t(), "sl64")?;
                l
            },
            TRAP_TABLE_OOB,
        )?;
        let size = self.load_global_i32(self.table_sizes[table as usize])?;
        let s64 = self
            .builder
            .build_int_z_extend_or_bit_cast(size, self.i64t(), "ts64")?;
        self.range_check_i64(st, dst, n, s64, TRAP_TABLE_OOB)?;
        let f = self.table_init()?;
        let entries = self.load_global_ptr(self.table_ptrs[table as usize])?;
        self.builder.build_call(
            f,
            &[
                entries.into(),
                dst.into(),
                self.elem_globals[elem_index as usize]
                    .0
                    .as_pointer_value()
                    .into(),
                src.into(),
                n.into(),
                self.func_ptrs.unwrap().as_pointer_value().into(),
                self.func_sigs.unwrap().as_pointer_value().into(),
            ],
            "table_init_call",
        )?;
        Ok(())
    }
    fn data_seg_len(&self, st: &mut FnState<'ctx>, seg: usize) -> LResult<IntValue<'ctx>> {
        let dropped = self
            .builder
            .build_load(
                self.i8t(),
                self.data_dropped[seg].as_pointer_value(),
                "data_dropped",
            )?
            .into_int_value();
        let is_dropped = self.builder.build_int_compare(
            IntPredicate::NE,
            dropped,
            self.i8t().const_int(0, false),
            "data_drop",
        )?;
        let full = self
            .i32t()
            .const_int(self.info.datas[seg].data.len() as u64, false);
        let len: BasicValueEnum<'ctx> = self.builder.build_select(
            is_dropped,
            self.i32t().const_int(0, false),
            full,
            "data_len",
        )?;
        Ok(len.into_int_value())
    }
    fn do_memory_init(&mut self, st: &mut FnState<'ctx>, data_index: u32, mem: u32) -> LResult<()> {
        if mem as usize >= self.mem_pages.len() {
            return type_err("validate", "memory.init references unknown memory");
        }
        let ity = self.mem_addr_ty(mem);
        let n = as_int(self.pop_ty(st, ity));
        let src = as_int(self.pop_ty(st, ity));
        let dst = as_int(self.pop_ty(st, ity));
        let seglen = self.data_seg_len(st, data_index as usize)?;
        let sl64 = self.to_i64(seglen)?;
        self.range_check_i64(st, src, n, sl64, TRAP_OOB)?;
        let limit = self.mem_limit_i64_idx(mem)?;
        self.range_check_i64(st, dst, n, limit, TRAP_OOB)?;
        let base = self.load_global_ptr(self.mem_bases[mem as usize])?;
        let dst64 = self.to_i64(dst)?;
        let dstp = unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[dst64.into()], "mi_dst")
        }?;
        let src64 = self.to_i64(src)?;
        let segp = unsafe {
            self.builder.build_gep(
                self.i8t(),
                self.data_globals[data_index as usize].as_pointer_value(),
                &[src64.into()],
                "mi_src",
            )
        }?;
        let n64 = self.to_i64(n)?;
        let cp = self.libc("memcpy")?;
        self.call_ptr(cp, &[dstp.into(), segp.into(), n64.into()], "mem_init")?;
        Ok(())
    }
    fn do_memory_copy(
        &mut self,
        st: &mut FnState<'ctx>,
        dst_mem: u32,
        src_mem: u32,
    ) -> LResult<()> {
        if dst_mem as usize >= self.mem_pages.len() || src_mem as usize >= self.mem_pages.len() {
            return type_err("validate", "memory.copy references unknown memory");
        }
        let dst_ty = self.mem_addr_ty(dst_mem);
        let src_ty = self.mem_addr_ty(src_mem);
        let n = as_int(self.pop_ty(st, dst_ty));
        let src = as_int(self.pop_ty(st, src_ty));
        let dst = as_int(self.pop_ty(st, dst_ty));
        let limit = self.mem_limit_i64_idx(dst_mem)?;
        self.range_check_i64(st, dst, n, limit, TRAP_OOB)?;
        let limit2 = self.mem_limit_i64_idx(src_mem)?;
        self.range_check_i64(st, src, n, limit2, TRAP_OOB)?;
        let dst_base = self.load_global_ptr(self.mem_bases[dst_mem as usize])?;
        let src_base = self.load_global_ptr(self.mem_bases[src_mem as usize])?;
        let dst64 = self.to_i64(dst)?;
        let dstp = unsafe {
            self.builder
                .build_gep(self.i8t(), dst_base, &[dst64.into()], "mc_dst")
        }?;
        let src64 = self.to_i64(src)?;
        let srcp = unsafe {
            self.builder
                .build_gep(self.i8t(), src_base, &[src64.into()], "mc_src")
        }?;
        let n64 = self.to_i64(n)?;
        let mv = self.libc("memmove")?;
        self.call_ptr(mv, &[dstp.into(), srcp.into(), n64.into()], "mem_copy")?;
        Ok(())
    }
    fn do_memory_fill(&mut self, st: &mut FnState<'ctx>, mem: u32) -> LResult<()> {
        if mem as usize >= self.mem_pages.len() {
            return type_err("validate", "memory.fill references unknown memory");
        }
        let ity = self.mem_addr_ty(mem);
        let n = as_int(self.pop_ty(st, ity));
        let val = as_int(self.pop_ty(st, WTy::I32));
        let dst = as_int(self.pop_ty(st, ity));
        let limit = self.mem_limit_i64_idx(mem)?;
        self.range_check_i64(st, dst, n, limit, TRAP_OOB)?;
        let base = self.load_global_ptr(self.mem_bases[mem as usize])?;
        let dst64 = self.to_i64(dst)?;
        let dstp = unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[dst64.into()], "mf_dst")
        }?;
        let n64 = self.to_i64(n)?;
        let ms = self.libc("memset")?;
        self.call_ptr(ms, &[dstp.into(), val.into(), n64.into()], "mem_fill")?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum AtomicRmw {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Xchg,
}
#[derive(Clone, Copy)]
enum IntBin {
    Add,
    Sub,
    Mul,
    DivS,
    DivU,
    RemS,
    RemU,
    And,
    Or,
    Xor,
    Shl,
    ShrS,
    ShrU,
    Rotl,
    Rotr,
}
#[derive(Clone, Copy)]
enum IntUn {
    Clz,
    Ctz,
    Popcnt,
    Eqz,
}
#[derive(Clone, Copy)]
enum FloatBin {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    Copysign,
}
#[derive(Clone, Copy)]
enum FloatUn {
    Abs,
    Neg,
    Ceil,
    Floor,
    Trunc,
    Nearest,
    Sqrt,
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn op_int_bin(&mut self, st: &mut FnState<'ctx>, kind: IntBin) -> LResult<()> {
        let b = as_int(self.pop_ty(st, WTy::I64));
        let a = as_int(self.pop_ty(st, WTy::I64));
        let bits = a.get_type().get_bit_width();
        let r: IntValue<'ctx> = match kind {
            IntBin::Add => self.builder.build_int_add(a, b, "add")?,
            IntBin::Sub => self.builder.build_int_sub(a, b, "sub")?,
            IntBin::Mul => self.builder.build_int_mul(a, b, "mul")?,
            IntBin::And => self.builder.build_and(a, b, "and")?,
            IntBin::Or => self.builder.build_or(a, b, "or")?,
            IntBin::Xor => self.builder.build_xor(a, b, "xor")?,
            IntBin::Shl | IntBin::ShrS | IntBin::ShrU => {
                let mask = self
                    .int_ty_of(if bits == 64 { WTy::I64 } else { WTy::I32 })
                    .const_int((bits - 1) as u64, false);
                let cnt = self.builder.build_and(b, mask, "cnt")?;
                match kind {
                    IntBin::Shl => self.builder.build_left_shift(a, cnt, "shl")?,
                    IntBin::ShrS => self.builder.build_right_shift(a, cnt, true, "shr_s")?,
                    _ => self.builder.build_right_shift(a, cnt, false, "shr_u")?,
                }
            }
            IntBin::Rotl | IntBin::Rotr => {
                let ty = a.get_type();
                let mask = ty.const_int((bits - 1) as u64, false);
                let r = self.builder.build_and(b, mask, "rotr_cnt")?;
                let bits_minus = self.builder.build_int_sub(
                    ty.const_int(bits as u64, false),
                    r,
                    "bits_minus",
                )?;
                let other = self.builder.build_and(bits_minus, mask, "other_cnt")?;
                if matches!(kind, IntBin::Rotl) {
                    let l = self.builder.build_left_shift(a, r, "rotl_l")?;
                    let h = self.builder.build_right_shift(a, other, false, "rotl_h")?;
                    self.builder.build_or(l, h, "rotl")?
                } else {
                    let h = self.builder.build_right_shift(a, r, false, "rotr_h")?;
                    let l = self.builder.build_left_shift(a, other, "rotr_l")?;
                    self.builder.build_or(l, h, "rotr")?
                }
            }
            IntBin::DivS | IntBin::DivU | IntBin::RemS | IntBin::RemU => {
                let signed = matches!(kind, IntBin::DivS | IntBin::RemS);
                let is_rem = matches!(kind, IntBin::RemS | IntBin::RemU);
                // divide-by-zero trap
                let zero = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    b,
                    a.get_type().const_int(0, false),
                    "dz",
                )?;
                let not_zero = self.builder.build_not(zero, "not_dz")?;
                self.branch_or_trap(st, not_zero, TRAP_DIV_ZERO)?;
                if signed && is_rem {
                    // INT_MIN % -1 == 0 in wasm (no trap, no poison)
                    let min_v = a.get_type().const_int(1u64 << (bits - 1), false);
                    let neg_one = a.get_type().const_int(u64::MAX, false);
                    let is_min =
                        self.builder
                            .build_int_compare(IntPredicate::EQ, a, min_v, "ismin")?;
                    let is_neg1 =
                        self.builder
                            .build_int_compare(IntPredicate::EQ, b, neg_one, "isneg1")?;
                    let ovf = self.builder.build_and(is_min, is_neg1, "ovf")?;
                    let safe_b = self
                        .builder
                        .build_select(ovf, a.get_type().const_int(1, false), b, "safe_b")?
                        .into_int_value();
                    let rem = self.builder.build_int_signed_rem(a, safe_b, "rem_s")?;
                    self.builder
                        .build_select(ovf, a.get_type().const_int(0, false), rem, "rem_fix")?
                        .into_int_value()
                } else {
                    if signed {
                        // INT_MIN / -1 trap
                        let min_v = a.get_type().const_int(1u64 << (bits - 1), false);
                        let neg_one = a.get_type().const_int(u64::MAX, false);
                        let is_min =
                            self.builder
                                .build_int_compare(IntPredicate::EQ, a, min_v, "ismin")?;
                        let is_neg1 = self.builder.build_int_compare(
                            IntPredicate::EQ,
                            b,
                            neg_one,
                            "isneg1",
                        )?;
                        let ovf = self.builder.build_and(is_min, is_neg1, "ovf")?;
                        let not_ovf = self.builder.build_not(ovf, "not_ovf")?;
                        self.branch_or_trap(st, not_ovf, TRAP_DIV_OVERFLOW)?;
                    }
                    if signed {
                        self.builder.build_int_signed_div(a, b, "div_s")?
                    } else if is_rem {
                        self.builder.build_int_unsigned_rem(a, b, "rem_u")?
                    } else {
                        self.builder.build_int_unsigned_div(a, b, "div_u")?
                    }
                }
            }
        };
        self.push(st, r.into());
        Ok(())
    }
    fn op_int_un(&mut self, st: &mut FnState<'ctx>, kind: IntUn) -> LResult<()> {
        let a = as_int(self.pop_ty(st, WTy::I64));
        let bits = a.get_type().get_bit_width();
        let suffix = if bits == 64 { ".i64" } else { ".i32" };
        let r: IntValue<'ctx> = match kind {
            IntUn::Eqz => {
                let c = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    a,
                    a.get_type().const_int(0, false),
                    "eqz",
                )?;
                self.builder.build_int_z_extend(c, self.i32t(), "eqz32")?
            }
            IntUn::Clz | IntUn::Ctz | IntUn::Popcnt => {
                let (base, with_flag) = match kind {
                    IntUn::Clz => ("llvm.ctlz", true),
                    IntUn::Ctz => ("llvm.cttz", true),
                    _ => ("llvm.ctpop", false),
                };
                let name = format!("{base}{suffix}");
                let ty = a.get_type();
                if with_flag {
                    let flag = self.ctx.bool_type().const_int(0, false);
                    let v = self.call_intrinsic(&name, &[ty.into()], &[a.into(), flag.into()])?;
                    v.into_int_value()
                } else {
                    let v = self.call_intrinsic(&name, &[ty.into()], &[a.into()])?;
                    v.into_int_value()
                }
            }
        };
        self.push(st, r.into());
        Ok(())
    }
    fn op_int_cmp(&mut self, st: &mut FnState<'ctx>, pred: IntPredicate) -> LResult<()> {
        let b = as_int(self.pop_ty(st, WTy::I64));
        let a = as_int(self.pop_ty(st, WTy::I64));
        let c = self.builder.build_int_compare(pred, a, b, "icmp")?;
        let out = self.builder.build_int_z_extend(c, self.i32t(), "icmp32")?;
        self.push(st, out.into());
        Ok(())
    }
    fn op_float_bin(&mut self, st: &mut FnState<'ctx>, kind: FloatBin) -> LResult<()> {
        let b = self.pop_ty(st, WTy::F64);
        let a = self.pop_ty(st, WTy::F64);
        let (ty, suffix): (BasicTypeEnum<'ctx>, &str) = match (
            a.into_float_value().get_type(),
            b.into_float_value().get_type(),
        ) {
            (t, _) if t == self.ctx.f32_type() => (self.ctx.f32_type().into(), ".f32"),
            _ => (self.ctx.f64_type().into(), ".f64"),
        };
        let _ = ty;
        let af = a.into_float_value();
        let bf = b.into_float_value();
        let r = match kind {
            FloatBin::Add => self.builder.build_float_add(af, bf, "fadd")?.into(),
            FloatBin::Sub => self.builder.build_float_sub(af, bf, "fsub")?.into(),
            FloatBin::Mul => self.builder.build_float_mul(af, bf, "fmul")?.into(),
            FloatBin::Div => self.builder.build_float_div(af, bf, "fdiv")?.into(),
            FloatBin::Min | FloatBin::Max => {
                let base = if matches!(kind, FloatBin::Min) {
                    "llvm.minimum"
                } else {
                    "llvm.maximum"
                };
                let name = format!("{base}{suffix}");
                self.call_intrinsic(&name, &[ty], &[a, b])?
            }
            FloatBin::Copysign => {
                let name = format!("llvm.copysign{suffix}");
                self.call_intrinsic(&name, &[ty], &[a, b])?
            }
        };
        self.push(st, r);
        Ok(())
    }
    fn op_float_un(&mut self, st: &mut FnState<'ctx>, kind: FloatUn) -> LResult<()> {
        let a = self.pop_ty(st, WTy::F64);
        let af = a.into_float_value();
        let is32 = af.get_type() == self.ctx.f32_type();
        let suffix = if is32 { ".f32" } else { ".f64" };
        let ty: BasicTypeEnum<'ctx> = if is32 {
            self.ctx.f32_type().into()
        } else {
            self.ctx.f64_type().into()
        };
        let r = match kind {
            FloatUn::Neg => self.builder.build_float_neg(af, "fneg")?.into(),
            FloatUn::Abs => {
                let name = format!("llvm.fabs{suffix}");
                self.call_intrinsic(&name, &[ty], &[a])?
            }
            FloatUn::Ceil | FloatUn::Floor | FloatUn::Trunc | FloatUn::Nearest | FloatUn::Sqrt => {
                let base = match kind {
                    FloatUn::Ceil => "llvm.ceil",
                    FloatUn::Floor => "llvm.floor",
                    FloatUn::Trunc => "llvm.trunc",
                    FloatUn::Nearest => "llvm.nearbyint",
                    _ => "llvm.sqrt",
                };
                let name = format!("{base}{suffix}");
                self.call_intrinsic(&name, &[ty], &[a])?
            }
        };
        self.push(st, r);
        Ok(())
    }
    fn op_float_cmp(&mut self, st: &mut FnState<'ctx>, pred: FloatPredicate) -> LResult<()> {
        let b = self.pop_ty(st, WTy::F64);
        let a = self.pop_ty(st, WTy::F64);
        let c = self.builder.build_float_compare(
            pred,
            a.into_float_value(),
            b.into_float_value(),
            "fcmp",
        )?;
        let out = self.builder.build_int_z_extend(c, self.i32t(), "fcmp32")?;
        self.push(st, out.into());
        Ok(())
    }
    fn trunc_checked(
        &mut self,
        st: &mut FnState<'ctx>,
        src_ty: WTy,
        dst_ty: WTy,
        signed: bool,
    ) -> LResult<()> {
        let v = self.pop_ty(st, src_ty);
        // promote to f64 for uniform range checks (exact for f32 inputs)
        let x: inkwell::values::FloatValue<'ctx> = if src_ty == WTy::F32 {
            self.builder
                .build_float_ext(v.into_float_value(), self.ctx.f64_type(), "promote")?
        } else {
            v.into_float_value()
        };
        let f64t = self.ctx.f64_type();
        let fc = |val: f64| f64t.const_float(val);
        let (lo_ok_pred, lo, hi) = match (dst_ty, signed) {
            (WTy::I32, true) => (FloatPredicate::OGT, -2147483649.0, 2147483648.0),
            (WTy::I64, true) => (
                FloatPredicate::OGE,
                -9223372036854775808.0,
                9223372036854775808.0,
            ),
            (WTy::I32, false) => (FloatPredicate::OGT, -1.0, 4294967296.0),
            _ => (FloatPredicate::OGT, -1.0, 18446744073709551616.0),
        };
        let lo_ok = self
            .builder
            .build_float_compare(lo_ok_pred, x, fc(lo), "lo_ok")?;
        let hi_ok = self
            .builder
            .build_float_compare(FloatPredicate::OLT, x, fc(hi), "hi_ok")?;
        let ok = self.builder.build_and(lo_ok, hi_ok, "trunc_ok")?;
        self.branch_or_trap(st, ok, TRAP_BAD_TRUNC)?;
        let dst = self.int_ty_of(dst_ty);
        let src_f = v.into_float_value();
        let r = if signed {
            self.builder
                .build_float_to_signed_int(src_f, dst, "trunc_s")?
        } else {
            self.builder
                .build_float_to_unsigned_int(src_f, dst, "trunc_u")?
        };
        self.push(st, r.into());
        Ok(())
    }
    fn trunc_sat(
        &mut self,
        st: &mut FnState<'ctx>,
        src_ty: WTy,
        dst_ty: WTy,
        signed: bool,
    ) -> LResult<()> {
        let v = self.pop_ty(st, src_ty);
        let dst_suf = if dst_ty == WTy::I64 { ".i64" } else { ".i32" };
        let src_suf = if src_ty == WTy::F64 { ".f64" } else { ".f32" };
        let base = if signed {
            "llvm.fptosi.sat"
        } else {
            "llvm.fptoui.sat"
        };
        let name = format!("{base}{dst_suf}{src_suf}");
        let decl = [llvm_ty(self.ctx, dst_ty), llvm_ty(self.ctx, src_ty)];
        let r = self.call_intrinsic(&name, &decl, &[v])?;
        self.push(st, r);
        Ok(())
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn lower_numeric_op(
        &mut self,
        st: &mut FnState<'ctx>,
        op: wasmparser::Operator<'_>,
    ) -> LResult<()> {
        use wasmparser::Operator as Op;
        match op {
            Op::I32Const { value } => {
                self.push(st, self.i32t().const_int(value as u32 as u64, false).into());
                Ok(())
            }
            Op::I64Const { value } => {
                self.push(st, self.i64t().const_int(value as u64, false).into());
                Ok(())
            }
            Op::F32Const { value } => {
                let i = self.i32t().const_int(value.bits() as u64, false);
                let v = self
                    .builder
                    .build_bit_cast(i, self.ctx.f32_type(), "f32c")?;
                self.push(st, v.into());
                Ok(())
            }
            Op::F64Const { value } => {
                let i = self.i64t().const_int(value.bits(), false);
                let v = self
                    .builder
                    .build_bit_cast(i, self.ctx.f64_type(), "f64c")?;
                self.push(st, v.into());
                Ok(())
            }
            // ---- loads ----
            Op::I32Load { memarg } => {
                self.do_load(st, &memarg, WTy::I32, self.i32t().into(), 4, None)
            }
            Op::I64Load { memarg } => {
                self.do_load(st, &memarg, WTy::I64, self.i64t().into(), 8, None)
            }
            Op::F32Load { memarg } => {
                self.do_load(st, &memarg, WTy::F32, self.ctx.f32_type().into(), 4, None)
            }
            Op::F64Load { memarg } => {
                self.do_load(st, &memarg, WTy::F64, self.ctx.f64_type().into(), 8, None)
            }
            Op::I32Load8S { memarg } => {
                self.do_load(st, &memarg, WTy::I32, self.i8t().into(), 1, Some(true))
            }
            Op::I32Load8U { memarg } => {
                self.do_load(st, &memarg, WTy::I32, self.i8t().into(), 1, Some(false))
            }
            Op::I32Load16S { memarg } => self.do_load(
                st,
                &memarg,
                WTy::I32,
                self.ctx.i16_type().into(),
                2,
                Some(true),
            ),
            Op::I32Load16U { memarg } => self.do_load(
                st,
                &memarg,
                WTy::I32,
                self.ctx.i16_type().into(),
                2,
                Some(false),
            ),
            Op::I64Load8S { memarg } => {
                self.do_load(st, &memarg, WTy::I64, self.i8t().into(), 1, Some(true))
            }
            Op::I64Load8U { memarg } => {
                self.do_load(st, &memarg, WTy::I64, self.i8t().into(), 1, Some(false))
            }
            Op::I64Load16S { memarg } => self.do_load(
                st,
                &memarg,
                WTy::I64,
                self.ctx.i16_type().into(),
                2,
                Some(true),
            ),
            Op::I64Load16U { memarg } => self.do_load(
                st,
                &memarg,
                WTy::I64,
                self.ctx.i16_type().into(),
                2,
                Some(false),
            ),
            Op::I64Load32S { memarg } => {
                self.do_load(st, &memarg, WTy::I64, self.i32t().into(), 4, Some(true))
            }
            Op::I64Load32U { memarg } => {
                self.do_load(st, &memarg, WTy::I64, self.i32t().into(), 4, Some(false))
            }
            // ---- stores ----
            Op::I32Store { memarg } => self.do_store(st, &memarg, WTy::I32, 4),
            Op::I64Store { memarg } => self.do_store(st, &memarg, WTy::I64, 8),
            Op::F32Store { memarg } => self.do_store(st, &memarg, WTy::F32, 4),
            Op::F64Store { memarg } => self.do_store(st, &memarg, WTy::F64, 8),
            Op::I32Store8 { memarg } => self.do_store(st, &memarg, WTy::I32, 1),
            Op::I32Store16 { memarg } => self.do_store(st, &memarg, WTy::I32, 2),
            Op::I64Store8 { memarg } => self.do_store(st, &memarg, WTy::I64, 1),
            Op::I64Store16 { memarg } => self.do_store(st, &memarg, WTy::I64, 2),
            Op::I64Store32 { memarg } => self.do_store(st, &memarg, WTy::I64, 4),
            // ---- i32 arithmetic ----
            Op::I32Eqz => self.op_int_un(st, IntUn::Eqz),
            Op::I32Eq => self.op_int_cmp(st, IntPredicate::EQ),
            Op::I32Ne => self.op_int_cmp(st, IntPredicate::NE),
            Op::I32LtS => self.op_int_cmp(st, IntPredicate::SLT),
            Op::I32LtU => self.op_int_cmp(st, IntPredicate::ULT),
            Op::I32GtS => self.op_int_cmp(st, IntPredicate::SGT),
            Op::I32GtU => self.op_int_cmp(st, IntPredicate::UGT),
            Op::I32LeS => self.op_int_cmp(st, IntPredicate::SLE),
            Op::I32LeU => self.op_int_cmp(st, IntPredicate::ULE),
            Op::I32GeS => self.op_int_cmp(st, IntPredicate::SGE),
            Op::I32GeU => self.op_int_cmp(st, IntPredicate::UGE),
            Op::I32Clz => self.op_int_un(st, IntUn::Clz),
            Op::I32Ctz => self.op_int_un(st, IntUn::Ctz),
            Op::I32Popcnt => self.op_int_un(st, IntUn::Popcnt),
            Op::I32Add => self.op_int_bin(st, IntBin::Add),
            Op::I32Sub => self.op_int_bin(st, IntBin::Sub),
            Op::I32Mul => self.op_int_bin(st, IntBin::Mul),
            Op::I32DivS => self.op_int_bin(st, IntBin::DivS),
            Op::I32DivU => self.op_int_bin(st, IntBin::DivU),
            Op::I32RemS => self.op_int_bin(st, IntBin::RemS),
            Op::I32RemU => self.op_int_bin(st, IntBin::RemU),
            Op::I32And => self.op_int_bin(st, IntBin::And),
            Op::I32Or => self.op_int_bin(st, IntBin::Or),
            Op::I32Xor => self.op_int_bin(st, IntBin::Xor),
            Op::I32Shl => self.op_int_bin(st, IntBin::Shl),
            Op::I32ShrS => self.op_int_bin(st, IntBin::ShrS),
            Op::I32ShrU => self.op_int_bin(st, IntBin::ShrU),
            Op::I32Rotl => self.op_int_bin(st, IntBin::Rotl),
            Op::I32Rotr => self.op_int_bin(st, IntBin::Rotr),
            // ---- i64 arithmetic ----
            Op::I64Eqz => self.op_int_un(st, IntUn::Eqz),
            Op::I64Eq => self.op_int_cmp(st, IntPredicate::EQ),
            Op::I64Ne => self.op_int_cmp(st, IntPredicate::NE),
            Op::I64LtS => self.op_int_cmp(st, IntPredicate::SLT),
            Op::I64LtU => self.op_int_cmp(st, IntPredicate::ULT),
            Op::I64GtS => self.op_int_cmp(st, IntPredicate::SGT),
            Op::I64GtU => self.op_int_cmp(st, IntPredicate::UGT),
            Op::I64LeS => self.op_int_cmp(st, IntPredicate::SLE),
            Op::I64LeU => self.op_int_cmp(st, IntPredicate::ULE),
            Op::I64GeS => self.op_int_cmp(st, IntPredicate::SGE),
            Op::I64GeU => self.op_int_cmp(st, IntPredicate::UGE),
            Op::I64Clz => self.op_int_un(st, IntUn::Clz),
            Op::I64Ctz => self.op_int_un(st, IntUn::Ctz),
            Op::I64Popcnt => self.op_int_un(st, IntUn::Popcnt),
            Op::I64Add => self.op_int_bin(st, IntBin::Add),
            Op::I64Sub => self.op_int_bin(st, IntBin::Sub),
            Op::I64Mul => self.op_int_bin(st, IntBin::Mul),
            Op::I64DivS => self.op_int_bin(st, IntBin::DivS),
            Op::I64DivU => self.op_int_bin(st, IntBin::DivU),
            Op::I64RemS => self.op_int_bin(st, IntBin::RemS),
            Op::I64RemU => self.op_int_bin(st, IntBin::RemU),
            Op::I64And => self.op_int_bin(st, IntBin::And),
            Op::I64Or => self.op_int_bin(st, IntBin::Or),
            Op::I64Xor => self.op_int_bin(st, IntBin::Xor),
            Op::I64Shl => self.op_int_bin(st, IntBin::Shl),
            Op::I64ShrS => self.op_int_bin(st, IntBin::ShrS),
            Op::I64ShrU => self.op_int_bin(st, IntBin::ShrU),
            Op::I64Add128 => self.op_wide_add128(st, true),
            Op::I64Sub128 => self.op_wide_add128(st, false),
            Op::I64MulWideS => self.op_wide_mul(st, true),
            Op::I64MulWideU => self.op_wide_mul(st, false),
            Op::I64Rotl => self.op_int_bin(st, IntBin::Rotl),
            Op::I64Rotr => self.op_int_bin(st, IntBin::Rotr),
            // ---- floats ----
            Op::F32Eq => self.op_float_cmp(st, FloatPredicate::OEQ),
            Op::F32Ne => self.op_float_cmp(st, FloatPredicate::UNE),
            Op::F32Lt => self.op_float_cmp(st, FloatPredicate::OLT),
            Op::F32Gt => self.op_float_cmp(st, FloatPredicate::OGT),
            Op::F32Le => self.op_float_cmp(st, FloatPredicate::OLE),
            Op::F32Ge => self.op_float_cmp(st, FloatPredicate::OGE),
            Op::F64Eq => self.op_float_cmp(st, FloatPredicate::OEQ),
            Op::F64Ne => self.op_float_cmp(st, FloatPredicate::UNE),
            Op::F64Lt => self.op_float_cmp(st, FloatPredicate::OLT),
            Op::F64Gt => self.op_float_cmp(st, FloatPredicate::OGT),
            Op::F64Le => self.op_float_cmp(st, FloatPredicate::OLE),
            Op::F64Ge => self.op_float_cmp(st, FloatPredicate::OGE),
            Op::F32Abs => self.op_float_un(st, FloatUn::Abs),
            Op::F32Neg => self.op_float_un(st, FloatUn::Neg),
            Op::F32Ceil => self.op_float_un(st, FloatUn::Ceil),
            Op::F32Floor => self.op_float_un(st, FloatUn::Floor),
            Op::F32Trunc => self.op_float_un(st, FloatUn::Trunc),
            Op::F32Nearest => self.op_float_un(st, FloatUn::Nearest),
            Op::F32Sqrt => self.op_float_un(st, FloatUn::Sqrt),
            Op::F32Add => self.op_float_bin(st, FloatBin::Add),
            Op::F32Sub => self.op_float_bin(st, FloatBin::Sub),
            Op::F32Mul => self.op_float_bin(st, FloatBin::Mul),
            Op::F32Div => self.op_float_bin(st, FloatBin::Div),
            Op::F32Min => self.op_float_bin(st, FloatBin::Min),
            Op::F32Max => self.op_float_bin(st, FloatBin::Max),
            Op::F32Copysign => self.op_float_bin(st, FloatBin::Copysign),
            Op::F64Abs => self.op_float_un(st, FloatUn::Abs),
            Op::F64Neg => self.op_float_un(st, FloatUn::Neg),
            Op::F64Ceil => self.op_float_un(st, FloatUn::Ceil),
            Op::F64Floor => self.op_float_un(st, FloatUn::Floor),
            Op::F64Trunc => self.op_float_un(st, FloatUn::Trunc),
            Op::F64Nearest => self.op_float_un(st, FloatUn::Nearest),
            Op::F64Sqrt => self.op_float_un(st, FloatUn::Sqrt),
            Op::F64Add => self.op_float_bin(st, FloatBin::Add),
            Op::F64Sub => self.op_float_bin(st, FloatBin::Sub),
            Op::F64Mul => self.op_float_bin(st, FloatBin::Mul),
            Op::F64Div => self.op_float_bin(st, FloatBin::Div),
            Op::F64Min => self.op_float_bin(st, FloatBin::Min),
            Op::F64Max => self.op_float_bin(st, FloatBin::Max),
            Op::F64Copysign => self.op_float_bin(st, FloatBin::Copysign),
            // ---- conversions ----
            Op::I32WrapI64 => {
                let v = as_int(self.pop_ty(st, WTy::I64));
                let r = self.builder.build_int_truncate(v, self.i32t(), "wrap")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I64ExtendI32S => {
                let v = as_int(self.pop_ty(st, WTy::I32));
                let r = self.builder.build_int_s_extend(v, self.i64t(), "ext_s")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I64ExtendI32U => {
                let v = as_int(self.pop_ty(st, WTy::I32));
                let r = self.builder.build_int_z_extend(v, self.i64t(), "ext_u")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I32TruncF32S => self.trunc_checked(st, WTy::F32, WTy::I32, true),
            Op::I32TruncF32U => self.trunc_checked(st, WTy::F32, WTy::I32, false),
            Op::I32TruncF64S => self.trunc_checked(st, WTy::F64, WTy::I32, true),
            Op::I32TruncF64U => self.trunc_checked(st, WTy::F64, WTy::I32, false),
            Op::I64TruncF32S => self.trunc_checked(st, WTy::F32, WTy::I64, true),
            Op::I64TruncF32U => self.trunc_checked(st, WTy::F32, WTy::I64, false),
            Op::I64TruncF64S => self.trunc_checked(st, WTy::F64, WTy::I64, true),
            Op::I64TruncF64U => self.trunc_checked(st, WTy::F64, WTy::I64, false),
            Op::I32TruncSatF32S => self.trunc_sat(st, WTy::F32, WTy::I32, true),
            Op::I32TruncSatF32U => self.trunc_sat(st, WTy::F32, WTy::I32, false),
            Op::I32TruncSatF64S => self.trunc_sat(st, WTy::F64, WTy::I32, true),
            Op::I32TruncSatF64U => self.trunc_sat(st, WTy::F64, WTy::I32, false),
            Op::I64TruncSatF32S => self.trunc_sat(st, WTy::F32, WTy::I64, true),
            Op::I64TruncSatF32U => self.trunc_sat(st, WTy::F32, WTy::I64, false),
            Op::I64TruncSatF64S => self.trunc_sat(st, WTy::F64, WTy::I64, true),
            Op::I64TruncSatF64U => self.trunc_sat(st, WTy::F64, WTy::I64, false),
            Op::F32ConvertI32S => {
                let v = as_int(self.pop_ty(st, WTy::I32));
                let r = self
                    .builder
                    .build_signed_int_to_float(v, self.ctx.f32_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F32ConvertI32U => {
                let v = as_int(self.pop_ty(st, WTy::I32));
                let r = self
                    .builder
                    .build_unsigned_int_to_float(v, self.ctx.f32_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F32ConvertI64S => {
                let v = as_int(self.pop_ty(st, WTy::I64));
                let r = self
                    .builder
                    .build_signed_int_to_float(v, self.ctx.f32_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F32ConvertI64U => {
                let v = as_int(self.pop_ty(st, WTy::I64));
                let r = self
                    .builder
                    .build_unsigned_int_to_float(v, self.ctx.f32_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F64ConvertI32S => {
                let v = as_int(self.pop_ty(st, WTy::I32));
                let r = self
                    .builder
                    .build_signed_int_to_float(v, self.ctx.f64_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F64ConvertI32U => {
                let v = as_int(self.pop_ty(st, WTy::I32));
                let r = self
                    .builder
                    .build_unsigned_int_to_float(v, self.ctx.f64_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F64ConvertI64S => {
                let v = as_int(self.pop_ty(st, WTy::I64));
                let r = self
                    .builder
                    .build_signed_int_to_float(v, self.ctx.f64_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F64ConvertI64U => {
                let v = as_int(self.pop_ty(st, WTy::I64));
                let r = self
                    .builder
                    .build_unsigned_int_to_float(v, self.ctx.f64_type(), "cvt")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F32DemoteF64 => {
                let v = self.pop_ty(st, WTy::F64).into_float_value();
                let r = self
                    .builder
                    .build_float_trunc(v, self.ctx.f32_type(), "demote")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F64PromoteF32 => {
                let v = self.pop_ty(st, WTy::F32).into_float_value();
                let r = self
                    .builder
                    .build_float_ext(v, self.ctx.f64_type(), "promote")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I32ReinterpretF32 => {
                let v = self.pop_ty(st, WTy::F32);
                let r = self.builder.build_bit_cast(v, self.i32t(), "reinterpret")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I64ReinterpretF64 => {
                let v = self.pop_ty(st, WTy::F64);
                let r = self.builder.build_bit_cast(v, self.i64t(), "reinterpret")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F32ReinterpretI32 => {
                let v = self.pop_ty(st, WTy::I32);
                let r = self
                    .builder
                    .build_bit_cast(v, self.ctx.f32_type(), "reinterpret")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::F64ReinterpretI64 => {
                let v = self.pop_ty(st, WTy::I64);
                let r = self
                    .builder
                    .build_bit_cast(v, self.ctx.f64_type(), "reinterpret")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I32Extend8S => self.extend_small(st, 8, WTy::I32),
            Op::I32Extend16S => self.extend_small(st, 16, WTy::I32),
            Op::I64Extend8S => self.extend_small(st, 8, WTy::I64),
            Op::I64Extend16S => self.extend_small(st, 16, WTy::I64),
            Op::I64Extend32S => self.extend_small(st, 32, WTy::I64),
            other => self.lower_simd_op(st, other),
        }
    }

    /// SIMD lane view helpers. v128 sits on the stack as `<4 x i32>`; every
    /// lane operation bitcasts to its view (`<16 x i8>`, `<8 x i16>`, ...),
    /// runs the LLVM vector op, and bitcasts back. This covers the proposal
    /// without SIMD intrinsics; unsupported SIMD ops stay named lower-stage
    /// rejections.
    fn v128_ty(&self) -> VectorType<'ctx> {
        self.i32t().vec_type(4)
    }
    fn vec_of(&self, v: BasicValueEnum<'ctx>, ty: VectorType<'ctx>, n: &str) -> LResult<VectorValue<'ctx>> {
        Ok(self.builder.build_bit_cast(v, ty, n)?.into_vector_value())
    }
    fn back_to_v128(&self, v: VectorValue<'ctx>) -> LResult<BasicValueEnum<'ctx>> {
        Ok(self.builder.build_bit_cast(v, self.v128_ty(), "v128")?)
    }
    fn splat_lanes(
        &self,
        ty: VectorType<'ctx>,
        elem: BasicValueEnum<'ctx>,
        lanes: u32,
    ) -> LResult<VectorValue<'ctx>> {
        let mut v = ty.const_zero();
        for i in 0..lanes {
            v = self.builder.build_insert_element(
                v,
                elem,
                self.i32t().const_int(i as u64, false),
                "splat",
            )?;
        }
        Ok(v)
    }
    fn lower_simd_op(
        &mut self,
        st: &mut FnState<'ctx>,
        op: wasmparser::Operator<'_>,
    ) -> LResult<()> {
        use wasmparser::Operator as Op;
        let i8v = self.ctx.i8_type().vec_type(16);
        let i16v = self.ctx.i16_type().vec_type(8);
        let i32v = self.i32t().vec_type(4);
        let i64v = self.i64t().vec_type(2);
        let f32v = self.ctx.f32_type().vec_type(4);
        let f64v = self.ctx.f64_type().vec_type(2);
        let pop_v = |this: &mut Self, st: &mut FnState<'ctx>| -> BasicValueEnum<'ctx> {
            this.pop_ty(st, WTy::V128)
        };
        macro_rules! ibin {
            ($view:expr, $method:ident) => {{
                let (a, b) = { let b = pop_v(self, st); let a = pop_v(self, st); (a, b) };
                let av = self.vec_of(a, $view, "sv_a")?;
                let bv = self.vec_of(b, $view, "sv_b")?;
                let r = self.builder.$method(av, bv, "sv_r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }};
        }
        macro_rules! icmp {
            ($view:expr, $pred:expr) => {{
                let (a, b) = { let b = pop_v(self, st); let a = pop_v(self, st); (a, b) };
                let av = self.vec_of(a, $view, "sc_a")?;
                let bv = self.vec_of(b, $view, "sc_b")?;
                let m = self.builder.build_int_compare($pred, av, bv, "sc_m")?;
                let full = self.builder.build_int_s_extend_or_bit_cast(m, $view, "sc_f")?;
                let out = self.back_to_v128(full)?;
                self.push(st, out);
                Ok(())
            }};
        }
        macro_rules! iun {
            ($view:expr, $method:ident) => {{
                let a = pop_v(self, st);
                let av = self.vec_of(a, $view, "su_a")?;
                let r = self.builder.$method(av, "su_r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }};
        }
        macro_rules! fbin {
            ($view:expr, $method:ident) => {{
                let b = pop_v(self, st);
                let a = pop_v(self, st);
                let av = self.vec_of(a, $view, "sf_a")?;
                let bv = self.vec_of(b, $view, "sf_b")?;
                let r = self.builder.$method(av, bv, "sf_r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }};
        }
        macro_rules! fun {
            ($view:expr, $method:ident) => {{
                let a = pop_v(self, st);
                let av = self.vec_of(a, $view, "sfu_a")?;
                let r = self.builder.$method(av, "sfu_r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }};
        }
        macro_rules! fcmp {
            ($view:expr, $pred:expr) => {{
                let b = pop_v(self, st);
                let a = pop_v(self, st);
                let av = self.vec_of(a, $view, "sfc_a")?;
                let bv = self.vec_of(b, $view, "sfc_b")?;
                let m = self.builder.build_float_compare($pred, av, bv, "sfc_m")?;
                let full = self.builder.build_int_s_extend_or_bit_cast(m, $view, "sfc_f")?;
                let out = self.back_to_v128(full)?;
                self.push(st, out);
                Ok(())
            }};
        }
        // Convert a boolean vector reduction (`all_true`/`any_true`).
        let to_bool_i32 = |this: &mut Self, st: &mut FnState<'ctx>, v: BasicValueEnum<'ctx>, view: VectorType<'ctx>, lanes: u32, all: bool| -> LResult<()> {
            let vec = this.vec_of(v, view, "red_v")?;
            let zero = view.const_zero();
            let mask = this.builder.build_int_compare(IntPredicate::NE, vec, zero, "red_m")?;
            let mut acc: Option<inkwell::values::IntValue<'ctx>> = None;
            for i in 0..lanes {
                let bit = this.builder.build_extract_element(mask, this.i32t().const_int(i as u64, false), "red_b")?;
                let bi = bit.into_int_value();
                acc = Some(match acc {
                    None => bi,
                    Some(a) if all => this.builder.build_and(a, bi, "red_and")?,
                    Some(a) => this.builder.build_or(a, bi, "red_or")?,
                });
            }
            let r = acc.expect("lanes > 0");
            let out = this.builder.build_int_z_extend(r, this.i32t(), "red_i32")?;
            this.push(st, out.into());
            Ok(())
        };
        match op {
            Op::V128Const { value } => {
                let b = value.bytes();
                let lanes: Vec<IntValue<'ctx>> = (0..4)
                    .map(|i| {
                        let w = u32::from_le_bytes([b[i*4], b[i*4+1], b[i*4+2], b[i*4+3]]);
                        self.i32t().const_int(w as u64, false)
                    })
                    .collect();
                self.push(st, VectorType::const_vector(&lanes).into());
                Ok(())
            }
            Op::V128Load { memarg } => {
                let mem = self.memarg_index(&memarg)?;
                let addr = self.mem_addr_pop(st, mem);
                let ptr = self.mem_ptr(st, mem, addr, memarg.offset, 16)?;
                let v = self.builder.build_load(self.v128_ty(), ptr, "vload")?;
                self.push(st, v);
                Ok(())
            }
            Op::V128Store { memarg } => {
                let mem = self.memarg_index(&memarg)?;
                let v = self.pop_ty(st, WTy::V128);
                let addr = self.mem_addr_pop(st, mem);
                let ptr = self.mem_ptr(st, mem, addr, memarg.offset, 16)?;
                self.builder.build_store(ptr, v)?;
                Ok(())
            }
            Op::V128Not => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, i32v, "n_a")?;
                let r = self.builder.build_not(av, "not")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::V128And => ibin!(i32v, build_and),
            Op::V128Or => ibin!(i32v, build_or),
            Op::V128Xor => ibin!(i32v, build_xor),
            Op::V128AndNot => {
                let b = pop_v(self, st);
                let a = pop_v(self, st);
                let av = self.vec_of(a, i32v, "an_a")?;
                let bv = self.vec_of(b, i32v, "an_b")?;
                let nb = self.builder.build_not(bv, "an_nb")?;
                let r = self.builder.build_and(av, nb, "an_r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::V128Bitselect => {
                let c = pop_v(self, st);
                let b = pop_v(self, st);
                let a = pop_v(self, st);
                let av = self.vec_of(a, i32v, "bs_a")?;
                let bv = self.vec_of(b, i32v, "bs_b")?;
                let cv = self.vec_of(c, i32v, "bs_c")?;
                let ab = self.builder.build_xor(av, bv, "bs_x")?;
                let m = self.builder.build_and(cv, ab, "bs_m")?;
                let r = self.builder.build_xor(bv, m, "bs_r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::V128AnyTrue => {
                let a = pop_v(self, st);
                to_bool_i32(self, st, a, i32v, 4, false)
            }
            // splat
            Op::I8x16Splat => {
                let x = as_int(self.pop_ty(st, WTy::I32));
                let x8 = self.builder.build_int_truncate(x, self.i8t(), "s8")?;
                let v = self.splat_lanes(i8v, x8.into(), 16)?;
                let out = self.back_to_v128(v)?;
                self.push(st, out);
                Ok(())
            }
            Op::I16x8Splat => {
                let x = as_int(self.pop_ty(st, WTy::I32));
                let x16 = self.builder.build_int_truncate(x, self.ctx.i16_type(), "s16")?;
                let v = self.splat_lanes(i16v, x16.into(), 8)?;
                let out = self.back_to_v128(v)?;
                self.push(st, out);
                Ok(())
            }
            Op::I32x4Splat => {
                let x = self.pop_ty(st, WTy::I32);
                let v = self.splat_lanes(i32v, x, 4)?;
                let out = self.back_to_v128(v)?;
                self.push(st, out);
                Ok(())
            }
            Op::I64x2Splat => {
                let x = self.pop_ty(st, WTy::I64);
                let v = self.splat_lanes(i64v, x, 2)?;
                let out = self.back_to_v128(v)?;
                self.push(st, out);
                Ok(())
            }
            Op::F32x4Splat => {
                let x = self.pop_ty(st, WTy::F32);
                let v = self.splat_lanes(f32v, x, 4)?;
                let out = self.back_to_v128(v)?;
                self.push(st, out);
                Ok(())
            }
            Op::F64x2Splat => {
                let x = self.pop_ty(st, WTy::F64);
                let v = self.splat_lanes(f64v, x, 2)?;
                let out = self.back_to_v128(v)?;
                self.push(st, out);
                Ok(())
            }
            // extract / replace
            Op::I8x16ExtractLaneS { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, i8v, "e8")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?.into_int_value();
                let r = self.builder.build_int_s_extend(x, self.i32t(), "e8s")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I8x16ExtractLaneU { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, i8v, "e8")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?.into_int_value();
                let r = self.builder.build_int_z_extend(x, self.i32t(), "e8u")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I16x8ExtractLaneS { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, i16v, "e16")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?.into_int_value();
                let r = self.builder.build_int_s_extend(x, self.i32t(), "e16s")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I16x8ExtractLaneU { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, i16v, "e16")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?.into_int_value();
                let r = self.builder.build_int_z_extend(x, self.i32t(), "e16u")?;
                self.push(st, r.into());
                Ok(())
            }
            Op::I32x4ExtractLane { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, i32v, "e32")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?;
                self.push(st, x);
                Ok(())
            }
            Op::I64x2ExtractLane { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, i64v, "e64")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?;
                self.push(st, x);
                Ok(())
            }
            Op::F32x4ExtractLane { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, f32v, "ef32")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?;
                self.push(st, x);
                Ok(())
            }
            Op::F64x2ExtractLane { lane } => {
                let a = pop_v(self, st);
                let av = self.vec_of(a, f64v, "ef64")?;
                let x = self.builder.build_extract_element(av, self.i32t().const_int(lane as u64, false), "e")?;
                self.push(st, x);
                Ok(())
            }
            Op::I8x16ReplaceLane { lane } => {
                let x = as_int(self.pop_ty(st, WTy::I32));
                let a = pop_v(self, st);
                let av = self.vec_of(a, i8v, "r8")?;
                let x8 = self.builder.build_int_truncate(x, self.i8t(), "r8t")?;
                let r = self.builder.build_insert_element(av, x8, self.i32t().const_int(lane as u64, false), "r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::I16x8ReplaceLane { lane } => {
                let x = as_int(self.pop_ty(st, WTy::I32));
                let a = pop_v(self, st);
                let av = self.vec_of(a, i16v, "r16")?;
                let x16 = self.builder.build_int_truncate(x, self.ctx.i16_type(), "r16t")?;
                let r = self.builder.build_insert_element(av, x16, self.i32t().const_int(lane as u64, false), "r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::I32x4ReplaceLane { lane } => {
                let x = self.pop_ty(st, WTy::I32);
                let a = pop_v(self, st);
                let av = self.vec_of(a, i32v, "r32")?;
                let r = self.builder.build_insert_element(av, x, self.i32t().const_int(lane as u64, false), "r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::I64x2ReplaceLane { lane } => {
                let x = self.pop_ty(st, WTy::I64);
                let a = pop_v(self, st);
                let av = self.vec_of(a, i64v, "r64")?;
                let r = self.builder.build_insert_element(av, x, self.i32t().const_int(lane as u64, false), "r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::F32x4ReplaceLane { lane } => {
                let x = self.pop_ty(st, WTy::F32);
                let a = pop_v(self, st);
                let av = self.vec_of(a, f32v, "rf32")?;
                let r = self.builder.build_insert_element(av, x, self.i32t().const_int(lane as u64, false), "r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::F64x2ReplaceLane { lane } => {
                let x = self.pop_ty(st, WTy::F64);
                let a = pop_v(self, st);
                let av = self.vec_of(a, f64v, "rf64")?;
                let r = self.builder.build_insert_element(av, x, self.i32t().const_int(lane as u64, false), "r")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::I8x16Shuffle { lanes } => {
                let b = pop_v(self, st);
                let a = pop_v(self, st);
                let av = self.vec_of(a, i8v, "sh_a")?;
                let bv = self.vec_of(b, i8v, "sh_b")?;
                let tips: Vec<IntValue<'ctx>> = lanes.iter().map(|l| self.i32t().const_int(*l as u64, false)).collect();
                let mask = VectorType::const_vector(&tips);
                let r = self.builder.build_shuffle_vector(av, bv, mask, "shuf")?;
                let out = self.back_to_v128(r)?;
                self.push(st, out);
                Ok(())
            }
            Op::I8x16Swizzle => {
                let b = pop_v(self, st);
                let a = pop_v(self, st);
                let av = self.vec_of(a, i8v, "sw_a")?;
                let bv = self.vec_of(b, i8v, "sw_b")?;
                let mut acc = i8v.const_zero();
                let zero8 = self.i8t().const_int(0, false);
                for i in 0..16u32 {
                    let idx8 = self.builder.build_extract_element(bv, self.i32t().const_int(i as u64, false), "sw_i")?.into_int_value();
                    let idx32 = self.builder.build_int_z_extend(idx8, self.i32t(), "sw_idx")?;
                    let in_range = self.builder.build_int_compare(IntPredicate::ULT, idx32, self.i32t().const_int(16, false), "sw_ok")?;
                    let masked = self.builder.build_and(idx32, self.i32t().const_int(15, false), "sw_m")?;
                    let elem = self.builder.build_extract_element(av, masked, "sw_e")?;
                    let chosen = self.builder.build_select(in_range, elem, BasicValueEnum::IntValue(zero8), "sw_s")?;
                    acc = self.builder.build_insert_element(acc, chosen, self.i32t().const_int(i as u64, false), "sw_acc")?;
                }
                let out = self.back_to_v128(acc)?;
                self.push(st, out);
                Ok(())
            }
            // bitwise reducers
            Op::I8x16AllTrue => { let a = pop_v(self, st); to_bool_i32(self, st, a, i8v, 16, true) }
            Op::I16x8AllTrue => { let a = pop_v(self, st); to_bool_i32(self, st, a, i16v, 8, true) }
            Op::I32x4AllTrue => { let a = pop_v(self, st); to_bool_i32(self, st, a, i32v, 4, true) }
            Op::I64x2AllTrue => { let a = pop_v(self, st); to_bool_i32(self, st, a, i64v, 2, true) }
            // integer comparisons
            Op::I8x16Eq => icmp!(i8v, IntPredicate::EQ),
            Op::I8x16Ne => icmp!(i8v, IntPredicate::NE),
            Op::I8x16LtS => icmp!(i8v, IntPredicate::SLT),
            Op::I8x16LtU => icmp!(i8v, IntPredicate::ULT),
            Op::I8x16GtS => icmp!(i8v, IntPredicate::SGT),
            Op::I8x16GtU => icmp!(i8v, IntPredicate::UGT),
            Op::I8x16LeS => icmp!(i8v, IntPredicate::SLE),
            Op::I8x16LeU => icmp!(i8v, IntPredicate::ULE),
            Op::I8x16GeS => icmp!(i8v, IntPredicate::SGE),
            Op::I8x16GeU => icmp!(i8v, IntPredicate::UGE),
            Op::I16x8Eq => icmp!(i16v, IntPredicate::EQ),
            Op::I16x8Ne => icmp!(i16v, IntPredicate::NE),
            Op::I16x8LtS => icmp!(i16v, IntPredicate::SLT),
            Op::I16x8LtU => icmp!(i16v, IntPredicate::ULT),
            Op::I16x8GtS => icmp!(i16v, IntPredicate::SGT),
            Op::I16x8GtU => icmp!(i16v, IntPredicate::UGT),
            Op::I16x8LeS => icmp!(i16v, IntPredicate::SLE),
            Op::I16x8LeU => icmp!(i16v, IntPredicate::ULE),
            Op::I16x8GeS => icmp!(i16v, IntPredicate::SGE),
            Op::I16x8GeU => icmp!(i16v, IntPredicate::UGE),
            Op::I32x4Eq => icmp!(i32v, IntPredicate::EQ),
            Op::I32x4Ne => icmp!(i32v, IntPredicate::NE),
            Op::I32x4LtS => icmp!(i32v, IntPredicate::SLT),
            Op::I32x4LtU => icmp!(i32v, IntPredicate::ULT),
            Op::I32x4GtS => icmp!(i32v, IntPredicate::SGT),
            Op::I32x4GtU => icmp!(i32v, IntPredicate::UGT),
            Op::I32x4LeS => icmp!(i32v, IntPredicate::SLE),
            Op::I32x4LeU => icmp!(i32v, IntPredicate::ULE),
            Op::I32x4GeS => icmp!(i32v, IntPredicate::SGE),
            Op::I32x4GeU => icmp!(i32v, IntPredicate::UGE),
            Op::I64x2Eq => icmp!(i64v, IntPredicate::EQ),
            Op::I64x2Ne => icmp!(i64v, IntPredicate::NE),
            Op::I64x2LtS => icmp!(i64v, IntPredicate::SLT),
            Op::I64x2GtS => icmp!(i64v, IntPredicate::SGT),
            Op::I64x2LeS => icmp!(i64v, IntPredicate::SLE),
            Op::I64x2GeS => icmp!(i64v, IntPredicate::SGE),
            // floats
            Op::F32x4Add => fbin!(f32v, build_float_add),
            Op::F32x4Sub => fbin!(f32v, build_float_sub),
            Op::F32x4Mul => fbin!(f32v, build_float_mul),
            Op::F32x4Div => fbin!(f32v, build_float_div),
            Op::F32x4Abs => self.simd_fabs(st, f32v, self.i32t(), 0x7fff_ffff),
            Op::F32x4Neg => fun!(f32v, build_float_neg),
            Op::F64x2Add => fbin!(f64v, build_float_add),
            Op::F64x2Sub => fbin!(f64v, build_float_sub),
            Op::F64x2Mul => fbin!(f64v, build_float_mul),
            Op::F64x2Div => fbin!(f64v, build_float_div),
            Op::F64x2Abs => self.simd_fabs(st, f64v, self.i64t(), 0x7fff_ffff_ffff_ffff),
            Op::F64x2Neg => fun!(f64v, build_float_neg),
            Op::F32x4Eq => fcmp!(f32v, FloatPredicate::OEQ),
            Op::F32x4Ne => fcmp!(f32v, FloatPredicate::UNE),
            Op::F32x4Lt => fcmp!(f32v, FloatPredicate::OLT),
            Op::F32x4Gt => fcmp!(f32v, FloatPredicate::OGT),
            Op::F32x4Le => fcmp!(f32v, FloatPredicate::OLE),
            Op::F32x4Ge => fcmp!(f32v, FloatPredicate::OGE),
            Op::F64x2Eq => fcmp!(f64v, FloatPredicate::OEQ),
            Op::F64x2Ne => fcmp!(f64v, FloatPredicate::UNE),
            Op::F64x2Lt => fcmp!(f64v, FloatPredicate::OLT),
            Op::F64x2Gt => fcmp!(f64v, FloatPredicate::OGT),
            Op::F64x2Le => fcmp!(f64v, FloatPredicate::OLE),
            Op::F64x2Ge => fcmp!(f64v, FloatPredicate::OGE),
            // integer arithmetic
            Op::I8x16Add => ibin!(i8v, build_int_add),
            Op::I8x16Sub => ibin!(i8v, build_int_sub),
            Op::I8x16Neg => iun!(i8v, build_int_neg),
            Op::I16x8Add => ibin!(i16v, build_int_add),
            Op::I16x8Sub => ibin!(i16v, build_int_sub),
            Op::I16x8Mul => ibin!(i16v, build_int_mul),
            Op::I16x8Neg => iun!(i16v, build_int_neg),
            Op::I32x4Add => ibin!(i32v, build_int_add),
            Op::I32x4Sub => ibin!(i32v, build_int_sub),
            Op::I32x4Mul => ibin!(i32v, build_int_mul),
            Op::I32x4Neg => iun!(i32v, build_int_neg),
            Op::I64x2Add => ibin!(i64v, build_int_add),
            Op::I64x2Sub => ibin!(i64v, build_int_sub),
            Op::I64x2Mul => ibin!(i64v, build_int_mul),
            Op::I64x2Neg => iun!(i64v, build_int_neg),
            Op::I8x16Abs => self.simd_iabs(st, i8v),
            Op::I16x8Abs => self.simd_iabs(st, i16v),
            Op::I32x4Abs => self.simd_iabs(st, i32v),
            Op::I64x2Abs => self.simd_iabs(st, i64v),
            // shifts (count is scalar i32, masked to lane width)
            Op::I8x16Shl => self.simd_shift(st, i8v, self.i8t(), 8, false, false),
            Op::I8x16ShrS => self.simd_shift(st, i8v, self.i8t(), 8, true, false),
            Op::I8x16ShrU => self.simd_shift(st, i8v, self.i8t(), 8, false, true),
            Op::I16x8Shl => self.simd_shift(st, i16v, self.ctx.i16_type(), 16, false, false),
            Op::I16x8ShrS => self.simd_shift(st, i16v, self.ctx.i16_type(), 16, true, false),
            Op::I16x8ShrU => self.simd_shift(st, i16v, self.ctx.i16_type(), 16, false, true),
            Op::I32x4Shl => self.simd_shift(st, i32v, self.i32t(), 32, false, false),
            Op::I32x4ShrS => self.simd_shift(st, i32v, self.i32t(), 32, true, false),
            Op::I32x4ShrU => self.simd_shift(st, i32v, self.i32t(), 32, false, true),
            Op::I64x2Shl => self.simd_shift(st, i64v, self.i64t(), 64, false, false),
            Op::I64x2ShrS => self.simd_shift(st, i64v, self.i64t(), 64, true, false),
            Op::I64x2ShrU => self.simd_shift(st, i64v, self.i64t(), 64, false, true),
            // min/max
            Op::I8x16MinS => self.simd_minmax(st, i8v, IntPredicate::SLT, true),
            Op::I8x16MinU => self.simd_minmax(st, i8v, IntPredicate::ULT, true),
            Op::I8x16MaxS => self.simd_minmax(st, i8v, IntPredicate::SLT, false),
            Op::I8x16MaxU => self.simd_minmax(st, i8v, IntPredicate::ULT, false),
            Op::I16x8MinS => self.simd_minmax(st, i16v, IntPredicate::SLT, true),
            Op::I16x8MinU => self.simd_minmax(st, i16v, IntPredicate::ULT, true),
            Op::I16x8MaxS => self.simd_minmax(st, i16v, IntPredicate::SLT, false),
            Op::I16x8MaxU => self.simd_minmax(st, i16v, IntPredicate::ULT, false),
            Op::I32x4MinS => self.simd_minmax(st, i32v, IntPredicate::SLT, true),
            Op::I32x4MinU => self.simd_minmax(st, i32v, IntPredicate::ULT, true),
            Op::I32x4MaxS => self.simd_minmax(st, i32v, IntPredicate::SLT, false),
            Op::I32x4MaxU => self.simd_minmax(st, i32v, IntPredicate::ULT, false),
            // loads / stores (splat, widen, zero, lane)
            Op::V128Load8x8S { memarg } => {
                let src = self.ctx.i8_type().vec_type(8);
                self.simd_load_extend(st, &memarg, src, i16v, 8, true)
            }
            Op::V128Load8x8U { memarg } => {
                let src = self.ctx.i8_type().vec_type(8);
                self.simd_load_extend(st, &memarg, src, i16v, 8, false)
            }
            Op::V128Load16x4S { memarg } => {
                let src = self.ctx.i16_type().vec_type(4);
                self.simd_load_extend(st, &memarg, src, i32v, 8, true)
            }
            Op::V128Load16x4U { memarg } => {
                let src = self.ctx.i16_type().vec_type(4);
                self.simd_load_extend(st, &memarg, src, i32v, 8, false)
            }
            Op::V128Load32x2S { memarg } => {
                let src = self.ctx.i32_type().vec_type(2);
                self.simd_load_extend(st, &memarg, src, i64v, 8, true)
            }
            Op::V128Load32x2U { memarg } => {
                let src = self.ctx.i32_type().vec_type(2);
                self.simd_load_extend(st, &memarg, src, i64v, 8, false)
            }
            Op::V128Load8Splat { memarg } => {
                self.simd_load_splat(st, &memarg, self.i8t().into(), i8v, 1, 16)
            }
            Op::V128Load16Splat { memarg } => {
                self.simd_load_splat(st, &memarg, self.ctx.i16_type().into(), i16v, 2, 8)
            }
            Op::V128Load32Splat { memarg } => {
                self.simd_load_splat(st, &memarg, self.i32t().into(), i32v, 4, 4)
            }
            Op::V128Load64Splat { memarg } => {
                self.simd_load_splat(st, &memarg, self.i64t().into(), i64v, 8, 2)
            }
            Op::V128Load32Zero { memarg } => self.simd_load_zero(st, &memarg, self.i32t(), i32v, 4),
            Op::V128Load64Zero { memarg } => self.simd_load_zero(st, &memarg, self.i64t(), i64v, 8),
            Op::V128Load8Lane { memarg, lane } => {
                self.simd_load_lane(st, &memarg, lane, self.i8t().into(), i8v, 1)
            }
            Op::V128Load16Lane { memarg, lane } => {
                self.simd_load_lane(st, &memarg, lane, self.ctx.i16_type().into(), i16v, 2)
            }
            Op::V128Load32Lane { memarg, lane } => {
                self.simd_load_lane(st, &memarg, lane, self.i32t().into(), i32v, 4)
            }
            Op::V128Load64Lane { memarg, lane } => {
                self.simd_load_lane(st, &memarg, lane, self.i64t().into(), i64v, 8)
            }
            Op::V128Store8Lane { memarg, lane } => {
                self.simd_store_lane(st, &memarg, lane, i8v, 1)
            }
            Op::V128Store16Lane { memarg, lane } => {
                self.simd_store_lane(st, &memarg, lane, i16v, 2)
            }
            Op::V128Store32Lane { memarg, lane } => {
                self.simd_store_lane(st, &memarg, lane, i32v, 4)
            }
            Op::V128Store64Lane { memarg, lane } => {
                self.simd_store_lane(st, &memarg, lane, i64v, 8)
            }
            // reductions
            Op::I8x16Popcnt => self.simd_popcnt(st),
            Op::I8x16Bitmask => self.simd_bitmask(st, i8v, 16),
            Op::I16x8Bitmask => self.simd_bitmask(st, i16v, 8),
            Op::I32x4Bitmask => self.simd_bitmask(st, i32v, 4),
            Op::I64x2Bitmask => self.simd_bitmask(st, i64v, 2),
            // narrowing
            Op::I8x16NarrowI16x8S => {
                self.simd_narrow(st, i16v, self.ctx.i16_type(), i8v, self.i8t(), 8, true)
            }
            Op::I8x16NarrowI16x8U => {
                self.simd_narrow(st, i16v, self.ctx.i16_type(), i8v, self.i8t(), 8, false)
            }
            Op::I16x8NarrowI32x4S => {
                self.simd_narrow(st, i32v, self.i32t(), i16v, self.ctx.i16_type(), 4, true)
            }
            Op::I16x8NarrowI32x4U => {
                self.simd_narrow(st, i32v, self.i32t(), i16v, self.ctx.i16_type(), 4, false)
            }
            // saturating arithmetic
            Op::I8x16AddSatS => self.simd_sat_arith(st, i8v, 8, 16, true, true),
            Op::I8x16AddSatU => self.simd_sat_arith(st, i8v, 8, 16, false, true),
            Op::I8x16SubSatS => self.simd_sat_arith(st, i8v, 8, 16, true, false),
            Op::I8x16SubSatU => self.simd_sat_arith(st, i8v, 8, 16, false, false),
            Op::I16x8AddSatS => self.simd_sat_arith(st, i16v, 16, 8, true, true),
            Op::I16x8AddSatU => self.simd_sat_arith(st, i16v, 16, 8, false, true),
            Op::I16x8SubSatS => self.simd_sat_arith(st, i16v, 16, 8, true, false),
            Op::I16x8SubSatU => self.simd_sat_arith(st, i16v, 16, 8, false, false),
            Op::I8x16AvgrU => self.simd_avgr(st, i8v, 16),
            Op::I16x8AvgrU => self.simd_avgr(st, i16v, 8),
            // pairwise widening / dot / q15mulr
            Op::I16x8ExtAddPairwiseI8x16S => {
                self.simd_extadd_pairwise(st, i8v, i16v, self.ctx.i16_type(), 8, true)
            }
            Op::I16x8ExtAddPairwiseI8x16U => {
                self.simd_extadd_pairwise(st, i8v, i16v, self.ctx.i16_type(), 8, false)
            }
            Op::I32x4ExtAddPairwiseI16x8S => {
                self.simd_extadd_pairwise(st, i16v, i32v, self.i32t(), 4, true)
            }
            Op::I32x4ExtAddPairwiseI16x8U => {
                self.simd_extadd_pairwise(st, i16v, i32v, self.i32t(), 4, false)
            }
            Op::I16x8Q15MulrSatS => self.simd_q15mulr(st),
            // widening extend / extmul
            Op::I16x8ExtendLowI8x16S => {
                self.simd_extend(st, i8v, i16v, self.ctx.i16_type(), 8, false, true)
            }
            Op::I16x8ExtendHighI8x16S => {
                self.simd_extend(st, i8v, i16v, self.ctx.i16_type(), 8, true, true)
            }
            Op::I16x8ExtendLowI8x16U => {
                self.simd_extend(st, i8v, i16v, self.ctx.i16_type(), 8, false, false)
            }
            Op::I16x8ExtendHighI8x16U => {
                self.simd_extend(st, i8v, i16v, self.ctx.i16_type(), 8, true, false)
            }
            Op::I32x4ExtendLowI16x8S => {
                self.simd_extend(st, i16v, i32v, self.i32t(), 4, false, true)
            }
            Op::I32x4ExtendHighI16x8S => {
                self.simd_extend(st, i16v, i32v, self.i32t(), 4, true, true)
            }
            Op::I32x4ExtendLowI16x8U => {
                self.simd_extend(st, i16v, i32v, self.i32t(), 4, false, false)
            }
            Op::I32x4ExtendHighI16x8U => {
                self.simd_extend(st, i16v, i32v, self.i32t(), 4, true, false)
            }
            Op::I64x2ExtendLowI32x4S => {
                self.simd_extend(st, i32v, i64v, self.i64t(), 2, false, true)
            }
            Op::I64x2ExtendHighI32x4S => {
                self.simd_extend(st, i32v, i64v, self.i64t(), 2, true, true)
            }
            Op::I64x2ExtendLowI32x4U => {
                self.simd_extend(st, i32v, i64v, self.i64t(), 2, false, false)
            }
            Op::I64x2ExtendHighI32x4U => {
                self.simd_extend(st, i32v, i64v, self.i64t(), 2, true, false)
            }
            Op::I16x8ExtMulLowI8x16S => {
                self.simd_extmul(st, i8v, i16v, self.ctx.i16_type(), 8, false, true)
            }
            Op::I16x8ExtMulHighI8x16S => {
                self.simd_extmul(st, i8v, i16v, self.ctx.i16_type(), 8, true, true)
            }
            Op::I16x8ExtMulLowI8x16U => {
                self.simd_extmul(st, i8v, i16v, self.ctx.i16_type(), 8, false, false)
            }
            Op::I16x8ExtMulHighI8x16U => {
                self.simd_extmul(st, i8v, i16v, self.ctx.i16_type(), 8, true, false)
            }
            Op::I32x4ExtMulLowI16x8S => {
                self.simd_extmul(st, i16v, i32v, self.i32t(), 4, false, true)
            }
            Op::I32x4ExtMulHighI16x8S => {
                self.simd_extmul(st, i16v, i32v, self.i32t(), 4, true, true)
            }
            Op::I32x4ExtMulLowI16x8U => {
                self.simd_extmul(st, i16v, i32v, self.i32t(), 4, false, false)
            }
            Op::I32x4ExtMulHighI16x8U => {
                self.simd_extmul(st, i16v, i32v, self.i32t(), 4, true, false)
            }
            Op::I64x2ExtMulLowI32x4S => {
                self.simd_extmul(st, i32v, i64v, self.i64t(), 2, false, true)
            }
            Op::I64x2ExtMulHighI32x4S => {
                self.simd_extmul(st, i32v, i64v, self.i64t(), 2, true, true)
            }
            Op::I64x2ExtMulLowI32x4U => {
                self.simd_extmul(st, i32v, i64v, self.i64t(), 2, false, false)
            }
            Op::I64x2ExtMulHighI32x4U => {
                self.simd_extmul(st, i32v, i64v, self.i64t(), 2, true, false)
            }
            Op::I32x4DotI16x8S => self.simd_dot(st),
            // float rounding / min / max / pmin / pmax
            Op::F32x4Ceil => self.simd_float_un_intr(st, f32v, "llvm.ceil"),
            Op::F32x4Floor => self.simd_float_un_intr(st, f32v, "llvm.floor"),
            Op::F32x4Trunc => self.simd_float_un_intr(st, f32v, "llvm.trunc"),
            Op::F32x4Nearest => self.simd_float_un_intr(st, f32v, "llvm.nearbyint"),
            Op::F32x4Sqrt => self.simd_float_un_intr(st, f32v, "llvm.sqrt"),
            Op::F64x2Ceil => self.simd_float_un_intr(st, f64v, "llvm.ceil"),
            Op::F64x2Floor => self.simd_float_un_intr(st, f64v, "llvm.floor"),
            Op::F64x2Trunc => self.simd_float_un_intr(st, f64v, "llvm.trunc"),
            Op::F64x2Nearest => self.simd_float_un_intr(st, f64v, "llvm.nearbyint"),
            Op::F64x2Sqrt => self.simd_float_un_intr(st, f64v, "llvm.sqrt"),
            Op::F32x4Min => self.simd_float_minmax(st, f32v, "llvm.minimum"),
            Op::F32x4Max => self.simd_float_minmax(st, f32v, "llvm.maximum"),
            Op::F64x2Min => self.simd_float_minmax(st, f64v, "llvm.minimum"),
            Op::F64x2Max => self.simd_float_minmax(st, f64v, "llvm.maximum"),
            Op::F32x4PMin => self.simd_float_pminmax(st, f32v, true),
            Op::F32x4PMax => self.simd_float_pminmax(st, f32v, false),
            Op::F64x2PMin => self.simd_float_pminmax(st, f64v, true),
            Op::F64x2PMax => self.simd_float_pminmax(st, f64v, false),
            // conversions
            Op::I32x4TruncSatF32x4S => self.simd_trunc_sat_vec(st, true),
            Op::I32x4TruncSatF32x4U => self.simd_trunc_sat_vec(st, false),
            Op::I32x4TruncSatF64x2SZero => self.simd_trunc_sat_f64_zero(st, true),
            Op::I32x4TruncSatF64x2UZero => self.simd_trunc_sat_f64_zero(st, false),
            Op::F32x4ConvertI32x4S => self.simd_convert_i32_to_f32(st, true),
            Op::F32x4ConvertI32x4U => self.simd_convert_i32_to_f32(st, false),
            Op::F64x2ConvertLowI32x4S => self.simd_convert_low_i32_to_f64(st, true),
            Op::F64x2ConvertLowI32x4U => self.simd_convert_low_i32_to_f64(st, false),
            Op::F32x4DemoteF64x2Zero => self.simd_demote_zero(st),
            Op::F64x2PromoteLowF32x4 => self.simd_promote_low(st),
            // relaxed SIMD: every operator lowers to one of its permitted
            // deterministic results (non-fused madd, min/max, bitselect,
            // saturating truncation).
            Op::I8x16RelaxedSwizzle => {
                self.lower_simd_op(st, wasmparser::Operator::I8x16Swizzle)
            }
            Op::I32x4RelaxedTruncF32x4S => self.simd_trunc_sat_vec(st, true),
            Op::I32x4RelaxedTruncF32x4U => self.simd_trunc_sat_vec(st, false),
            Op::I32x4RelaxedTruncF64x2SZero => self.simd_trunc_sat_f64_zero(st, true),
            Op::I32x4RelaxedTruncF64x2UZero => self.simd_trunc_sat_f64_zero(st, false),
            Op::F32x4RelaxedMadd => self.simd_relaxed_madd(st, f32v, false),
            Op::F32x4RelaxedNmadd => self.simd_relaxed_madd(st, f32v, true),
            Op::F64x2RelaxedMadd => self.simd_relaxed_madd(st, f64v, false),
            Op::F64x2RelaxedNmadd => self.simd_relaxed_madd(st, f64v, true),
            Op::I8x16RelaxedLaneselect
            | Op::I16x8RelaxedLaneselect
            | Op::I32x4RelaxedLaneselect
            | Op::I64x2RelaxedLaneselect => {
                self.lower_simd_op(st, wasmparser::Operator::V128Bitselect)
            }
            Op::F32x4RelaxedMin => self.simd_float_minmax(st, f32v, "llvm.minimum"),
            Op::F32x4RelaxedMax => self.simd_float_minmax(st, f32v, "llvm.maximum"),
            Op::F64x2RelaxedMin => self.simd_float_minmax(st, f64v, "llvm.minimum"),
            Op::F64x2RelaxedMax => self.simd_float_minmax(st, f64v, "llvm.maximum"),
            Op::I16x8RelaxedQ15mulrS => self.simd_q15mulr(st),
            Op::I16x8RelaxedDotI8x16I7x16S => self.simd_relaxed_dot(st, false),
            Op::I32x4RelaxedDotI8x16I7x16AddS => self.simd_relaxed_dot(st, true),
            other => type_err(
                "lower",
                format!("unsupported SIMD operator in the wasm-aot lane: {other:?}"),
            ),
        }
    }
    fn simd_relaxed_madd(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        nmadd: bool,
    ) -> LResult<()> {
        let args = self.pop_n(st, &[WTy::V128, WTy::V128, WTy::V128]);
        let av = self.vec_of(args[0], view, "rm_a")?;
        let bv = self.vec_of(args[1], view, "rm_b")?;
        let cv = self.vec_of(args[2], view, "rm_c")?;
        let mul = self.builder.build_float_mul(av, bv, "rm_mul")?;
        let term = if nmadd {
            self.builder.build_float_neg(mul, "rm_neg")?
        } else {
            mul
        };
        let r = self.builder.build_float_add(term, cv, "rm_add")?;
        let out = self.back_to_v128(r)?;
        self.push(st, out);
        Ok(())
    }
    fn simd_relaxed_dot(&mut self, st: &mut FnState<'ctx>, accumulate: bool) -> LResult<()> {
        let i8v = self.ctx.i8_type().vec_type(16);
        if accumulate {
            let args = self.pop_n(st, &[WTy::V128, WTy::V128, WTy::V128]);
            let av = self.vec_of(args[0], i8v, "rd_a")?;
            let bv = self.vec_of(args[1], i8v, "rd_b")?;
            let dst = self.i32t().vec_type(4);
            let cv = self.vec_of(args[2], dst, "rd_c")?;
            let mut out = dst.const_zero();
            for i in 0..4u32 {
                let mut sum = self.i32t().const_int(0, false);
                for j in 0..4u32 {
                    let lane = self.i32t().const_int((4 * i + j) as u64, false);
                    let a = self
                        .builder
                        .build_int_s_extend(
                            self.builder.build_extract_element(av, lane, "rd_ax")?.into_int_value(),
                            self.i32t(),
                            "rd_as",
                        )?;
                    let b = self
                        .builder
                        .build_int_s_extend(
                            self.builder.build_extract_element(bv, lane, "rd_bx")?.into_int_value(),
                            self.i32t(),
                            "rd_bs",
                        )?;
                    let prod = self.builder.build_int_mul(a, b, "rd_p")?;
                    sum = self.builder.build_int_add(sum, prod, "rd_sum")?;
                }
                let c = self
                    .builder
                    .build_extract_element(cv, self.i32t().const_int(i as u64, false), "rd_cx")?
                    .into_int_value();
                let total = self.builder.build_int_add(c, sum, "rd_tot")?;
                out = self.builder.build_insert_element(
                    out,
                    total,
                    self.i32t().const_int(i as u64, false),
                    "rd_out",
                )?;
            }
            let outv = self.back_to_v128(out)?;
            self.push(st, outv);
        } else {
            let (b, a) = (self.pop_ty(st, WTy::V128), self.pop_ty(st, WTy::V128));
            let av = self.vec_of(a, i8v, "rd_a")?;
            let bv = self.vec_of(b, i8v, "rd_b")?;
            let dst = self.ctx.i16_type().vec_type(8);
            let mut out = dst.const_zero();
            for i in 0..8u32 {
                let mut sum = self.i32t().const_int(0, false);
                for k in 0..2u32 {
                    let lane = self.i32t().const_int((2 * i + k) as u64, false);
                    let x = self
                        .builder
                        .build_int_s_extend(
                            self.builder.build_extract_element(av, lane, "rd_ax")?.into_int_value(),
                            self.i32t(),
                            "rd_as",
                        )?;
                    let y = self
                        .builder
                        .build_int_s_extend(
                            self.builder.build_extract_element(bv, lane, "rd_bx")?.into_int_value(),
                            self.i32t(),
                            "rd_bs",
                        )?;
                    let prod = self.builder.build_int_mul(x, y, "rd_p")?;
                    sum = self.builder.build_int_add(sum, prod, "rd_sum")?;
                }
                let lane16 = self.builder.build_int_truncate(
                    sum,
                    self.ctx.i16_type(),
                    "rd_16",
                )?;
                out = self.builder.build_insert_element(
                    out,
                    lane16,
                    self.i32t().const_int(i as u64, false),
                    "rd_out",
                )?;
            }
            let outv = self.back_to_v128(out)?;
            self.push(st, outv);
        }
        Ok(())
    }
    fn op_wide_add128(&mut self, st: &mut FnState<'ctx>, add: bool) -> LResult<()> {
        let args = self.pop_n(st, &[WTy::I64, WTy::I64, WTy::I64, WTy::I64]);
        let i128t = self.ctx.i128_type();
        let to128 = |this: &mut Self, v: BasicValueEnum<'ctx>| -> LResult<IntValue<'ctx>> {
            Ok(this.builder.build_int_z_extend(v.into_int_value(), i128t, "w_z")?)
        };
        let pack = |this: &mut Self, lo: BasicValueEnum<'ctx>, hi: BasicValueEnum<'ctx>| -> LResult<IntValue<'ctx>> {
            let lo = to128(this, lo)?;
            let hi = to128(this, hi)?;
            let sh = this.builder.build_left_shift(
                hi,
                i128t.const_int(64, false),
                "w_sh",
            )?;
            Ok(this.builder.build_or(sh, lo, "w_pack")?)
        };
        let a = pack(self, args[0], args[1])?;
        let b = pack(self, args[2], args[3])?;
        let r = if add {
            self.builder.build_int_add(a, b, "w_add")?
        } else {
            self.builder.build_int_sub(a, b, "w_sub")?
        };
        let lo = self.builder.build_int_truncate(r, self.i64t(), "w_lo")?;
        let hi128 = self.builder.build_right_shift(
            r,
            i128t.const_int(64, false),
            false,
            "w_hi128",
        )?;
        let hi = self.builder.build_int_truncate(hi128, self.i64t(), "w_hi")?;
        self.push(st, lo.into());
        self.push(st, hi.into());
        Ok(())
    }
    fn op_wide_mul(&mut self, st: &mut FnState<'ctx>, signed: bool) -> LResult<()> {
        let args = self.pop_n(st, &[WTy::I64, WTy::I64]);
        let i128t = self.ctx.i128_type();
        let ext = |this: &mut Self, v: BasicValueEnum<'ctx>| -> LResult<IntValue<'ctx>> {
            if signed {
                Ok(this.builder.build_int_s_extend(v.into_int_value(), i128t, "wm_s")?)
            } else {
                Ok(this.builder.build_int_z_extend(v.into_int_value(), i128t, "wm_z")?)
            }
        };
        let a = ext(self, args[0])?;
        let b = ext(self, args[1])?;
        let r = self.builder.build_int_mul(a, b, "wm_mul")?;
        let lo = self.builder.build_int_truncate(r, self.i64t(), "wm_lo")?;
        let hi128 = self.builder.build_right_shift(
            r,
            i128t.const_int(64, false),
            false,
            "wm_hi128",
        )?;
        let hi = self.builder.build_int_truncate(hi128, self.i64t(), "wm_hi")?;
        self.push(st, lo.into());
        self.push(st, hi.into());
        Ok(())
    }
    fn simd_load_extend(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        src_view: VectorType<'ctx>,
        dst_view: VectorType<'ctx>,
        bytes: u64,
        signed: bool,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let offset = memarg.offset;
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, offset, bytes)?;
        let raw = self.builder.build_load(src_view, ptr, "lx")?.into_vector_value();
        let ext = if signed {
            self.builder.build_int_s_extend_or_bit_cast(raw, dst_view, "lx_s")?
        } else {
            self.builder.build_int_z_extend_or_bit_cast(raw, dst_view, "lx_u")?
        };
        let out = self.back_to_v128(ext)?;
        self.push(st, out);
        Ok(())
    }
    fn simd_load_splat(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        lane_ty: BasicTypeEnum<'ctx>,
        view: VectorType<'ctx>,
        bytes: u64,
        lanes: u32,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let offset = memarg.offset;
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, offset, bytes)?;
        let raw = self.builder.build_load(lane_ty, ptr, "lsp")?;
        let v = self.splat_lanes(view, raw, lanes)?;
        let out = self.back_to_v128(v)?;
        self.push(st, out);
        Ok(())
    }
    fn simd_load_zero(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        lane_ty: inkwell::types::IntType<'ctx>,
        view: VectorType<'ctx>,
        bytes: u64,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let offset = memarg.offset;
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, offset, bytes)?;
        let raw = self.builder.build_load(lane_ty, ptr, "lz")?.into_int_value();
        let base = view.const_zero();
        let inserted = self.builder.build_insert_element(
            base,
            raw,
            self.i32t().const_int(0, false),
            "lz_i",
        )?;
        let out = self.back_to_v128(inserted)?;
        self.push(st, out);
        Ok(())
    }
    fn simd_load_lane(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        lane: u8,
        lane_ty: BasicTypeEnum<'ctx>,
        view: VectorType<'ctx>,
        bytes: u64,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let offset = memarg.offset;
        let v = self.pop_ty(st, WTy::V128);
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, offset, bytes)?;
        let raw = self.builder.build_load(lane_ty, ptr, "ll")?;
        let av = self.vec_of(v, view, "ll_v")?;
        let inserted = self.builder.build_insert_element(
            av,
            raw,
            self.i32t().const_int(lane as u64, false),
            "ll_i",
        )?;
        let out = self.back_to_v128(inserted)?;
        self.push(st, out);
        Ok(())
    }
    fn simd_store_lane(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        lane: u8,
        view: VectorType<'ctx>,
        bytes: u64,
    ) -> LResult<()> {
        let mem = self.memarg_index(memarg)?;
        let offset = memarg.offset;
        let v = self.pop_ty(st, WTy::V128);
        let addr = self.mem_addr_pop(st, mem);
        let ptr = self.mem_ptr(st, mem, addr, offset, bytes)?;
        let av = self.vec_of(v, view, "sl_v")?;
        let element = self
            .builder
            .build_extract_element(av, self.i32t().const_int(lane as u64, false), "sl_e")?;
        self.builder.build_store(ptr, element)?;
        Ok(())
    }
    fn simd_bitmask(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        lanes: u32,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "bm_v")?;
        let mut acc = self.i32t().const_int(0, false);
        for i in 0..lanes {
            let x = self
                .builder
                .build_extract_element(av, self.i32t().const_int(i as u64, false), "bm_e")?
                .into_int_value();
            let zero = x.get_type().const_int(0, false);
            let neg = self
                .builder
                .build_int_compare(IntPredicate::SLT, x, zero, "bm_c")?;
            let bit = self.builder.build_int_z_extend(neg, self.i32t(), "bm_b")?;
            let shifted = self.builder.build_left_shift(
                bit,
                self.i32t().const_int(i as u64, false),
                "bm_s",
            )?;
            acc = self.builder.build_or(acc, shifted, "bm_o")?;
        }
        self.push(st, acc.into());
        Ok(())
    }
    fn simd_popcnt(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let view = self.ctx.i8_type().vec_type(16);
        let av = self.vec_of(a, view, "pc_v")?;
        let ty: BasicTypeEnum<'ctx> = view.into();
        let r = self.call_intrinsic("llvm.ctpop.i8", &[ty], &[av.into()])?;
        let out = self.back_to_v128(r.into_vector_value())?;
        self.push(st, out);
        Ok(())
    }
    fn simd_narrow(
        &mut self,
        st: &mut FnState<'ctx>,
        src_view: VectorType<'ctx>,
        src_int: inkwell::types::IntType<'ctx>,
        dst_view: VectorType<'ctx>,
        dst_int: inkwell::types::IntType<'ctx>,
        src_lanes: u32,
        signed: bool,
    ) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, src_view, "nw_a")?;
        let bv = self.vec_of(b, src_view, "nw_b")?;
        let dst_bits = dst_int.get_bit_width();
        let lo: i128 = if signed { -(1i128 << (dst_bits - 1)) } else { 0 };
        let hi: i128 = if signed {
            (1i128 << (dst_bits - 1)) - 1
        } else {
            (1i128 << dst_bits) - 1
        };
        let lo_v = src_int.const_int(lo as i64 as u64, false);
        let hi_v = src_int.const_int(hi as i64 as u64, false);
        let mut out = dst_view.const_zero();
        for (which, vec) in [av, bv].into_iter().enumerate() {
            for i in 0..src_lanes {
                let x = self
                    .builder
                    .build_extract_element(
                        vec,
                        self.i32t().const_int(i as u64, false),
                        "nw_e",
                    )?
                    .into_int_value();
                let below = self
                    .builder
                    .build_int_compare(IntPredicate::SLT, x, lo_v, "nw_lo")?;
                let x1 = self
                    .builder
                    .build_select(below, lo_v, x, "nw_cl")?
                    .into_int_value();
                let above = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, x1, hi_v, "nw_hi")?;
                let x2 = self
                    .builder
                    .build_select(above, hi_v, x1, "nw_ch")?
                    .into_int_value();
                let t = self.builder.build_int_truncate(x2, dst_int, "nw_t")?;
                let idx = which as u32 * src_lanes + i;
                out = self.builder.build_insert_element(
                    out,
                    t,
                    self.i32t().const_int(idx as u64, false),
                    "nw_i",
                )?;
            }
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_sat_arith(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        lane_bits: u32,
        lanes: u32,
        signed: bool,
        is_add: bool,
    ) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "sat_a")?;
        let bv = self.vec_of(b, view, "sat_b")?;
        let lo: i64 = if signed { -(1i64 << (lane_bits - 1)) } else { 0 };
        let hi: i64 = if signed {
            (1i64 << (lane_bits - 1)) - 1
        } else {
            (1i64 << lane_bits) - 1
        };
        let lo_v = self.i32t().const_int(lo as u64, false);
        let hi_v = self.i32t().const_int(hi as u64, false);
        let mut out = view.const_zero();
        for i in 0..lanes {
            let x = self
                .builder
                .build_extract_element(av, self.i32t().const_int(i as u64, false), "sat_x")?
                .into_int_value();
            let y = self
                .builder
                .build_extract_element(bv, self.i32t().const_int(i as u64, false), "sat_y")?
                .into_int_value();
            let (xw, yw) = if signed {
                (
                    self.builder.build_int_s_extend(x, self.i32t(), "sat_xw")?,
                    self.builder.build_int_s_extend(y, self.i32t(), "sat_yw")?,
                )
            } else {
                (
                    self.builder.build_int_z_extend(x, self.i32t(), "sat_xw")?,
                    self.builder.build_int_z_extend(y, self.i32t(), "sat_yw")?,
                )
            };
            let r = if is_add {
                self.builder.build_int_add(xw, yw, "sat_add")?
            } else {
                self.builder.build_int_sub(xw, yw, "sat_sub")?
            };
            let below = self
                .builder
                .build_int_compare(IntPredicate::SLT, r, lo_v, "sat_lo")?;
            let r1 = self
                .builder
                .build_select(below, lo_v, r, "sat_cl")?
                .into_int_value();
            let above = self
                .builder
                .build_int_compare(IntPredicate::SGT, r1, hi_v, "sat_hi")?;
            let r2 = self
                .builder
                .build_select(above, hi_v, r1, "sat_ch")?
                .into_int_value();
            let t = self.builder.build_int_truncate(r2, x.get_type(), "sat_t")?;
            out = self.builder.build_insert_element(
                out,
                t,
                self.i32t().const_int(i as u64, false),
                "sat_i",
            )?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_avgr(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        lanes: u32,
    ) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "av_a")?;
        let bv = self.vec_of(b, view, "av_b")?;
        let one = self.i32t().const_int(1, false);
        let mut out = view.const_zero();
        for i in 0..lanes {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self.builder.build_extract_element(av, idx, "av_x")?.into_int_value();
            let y = self.builder.build_extract_element(bv, idx, "av_y")?.into_int_value();
            let xw = self.builder.build_int_z_extend(x, self.i32t(), "av_xw")?;
            let yw = self.builder.build_int_z_extend(y, self.i32t(), "av_yw")?;
            let sum = self.builder.build_int_add(xw, yw, "av_sum")?;
            let plus = self.builder.build_int_add(sum, one, "av_one")?;
            let avg = self.builder.build_right_shift(plus, one, false, "av_shr")?;
            let t = self.builder.build_int_truncate(avg, x.get_type(), "av_t")?;
            out = self.builder.build_insert_element(out, t, idx, "av_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_extadd_pairwise(
        &mut self,
        st: &mut FnState<'ctx>,
        src_view: VectorType<'ctx>,
        dst_view: VectorType<'ctx>,
        dst_int: inkwell::types::IntType<'ctx>,
        out_lanes: u32,
        signed: bool,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, src_view, "ep_a")?;
        let mut out = dst_view.const_zero();
        for i in 0..out_lanes {
            let lo = self.i32t().const_int((2 * i) as u64, false);
            let hi = self.i32t().const_int((2 * i + 1) as u64, false);
            let x = self.builder.build_extract_element(av, lo, "ep_x")?.into_int_value();
            let y = self.builder.build_extract_element(av, hi, "ep_y")?.into_int_value();
            let (xw, yw) = if signed {
                (
                    self.builder.build_int_s_extend(x, dst_int, "ep_xw")?,
                    self.builder.build_int_s_extend(y, dst_int, "ep_yw")?,
                )
            } else {
                (
                    self.builder.build_int_z_extend(x, dst_int, "ep_xw")?,
                    self.builder.build_int_z_extend(y, dst_int, "ep_yw")?,
                )
            };
            let sum = self.builder.build_int_add(xw, yw, "ep_sum")?;
            out = self.builder.build_insert_element(
                out,
                sum,
                self.i32t().const_int(i as u64, false),
                "ep_i",
            )?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_q15mulr(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let view = self.ctx.i16_type().vec_type(8);
        let av = self.vec_of(a, view, "q_a")?;
        let bv = self.vec_of(b, view, "q_b")?;
        let lo = self.i32t().const_int(-32768i64 as u64, false);
        let hi = self.i32t().const_int(32767, false);
        let round = self.i32t().const_int(0x4000, false);
        let sh = self.i32t().const_int(15, false);
        let mut out = view.const_zero();
        for i in 0..8u32 {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self.builder.build_extract_element(av, idx, "q_x")?.into_int_value();
            let y = self.builder.build_extract_element(bv, idx, "q_y")?.into_int_value();
            let xw = self.builder.build_int_s_extend(x, self.i32t(), "q_xw")?;
            let yw = self.builder.build_int_s_extend(y, self.i32t(), "q_yw")?;
            let prod = self.builder.build_int_mul(xw, yw, "q_mul")?;
            let r0 = self.builder.build_int_add(prod, round, "q_round")?;
            let r1 = self.builder.build_right_shift(r0, sh, true, "q_shift")?;
            let below = self
                .builder
                .build_int_compare(IntPredicate::SLT, r1, lo, "q_lo")?;
            let r2 = self
                .builder
                .build_select(below, lo, r1, "q_cl")?
                .into_int_value();
            let above = self
                .builder
                .build_int_compare(IntPredicate::SGT, r2, hi, "q_hi")?;
            let r3 = self
                .builder
                .build_select(above, hi, r2, "q_ch")?
                .into_int_value();
            let t = self.builder.build_int_truncate(r3, self.ctx.i16_type(), "q_t")?;
            out = self.builder.build_insert_element(out, t, idx, "q_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_extend(
        &mut self,
        st: &mut FnState<'ctx>,
        src_view: VectorType<'ctx>,
        dst_view: VectorType<'ctx>,
        dst_int: inkwell::types::IntType<'ctx>,
        out_lanes: u32,
        high: bool,
        signed: bool,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, src_view, "ex_a")?;
        let mut out = dst_view.const_zero();
        for i in 0..out_lanes {
            let src_i = if high { i + out_lanes } else { i };
            let x = self
                .builder
                .build_extract_element(av, self.i32t().const_int(src_i as u64, false), "ex_x")?
                .into_int_value();
            let w = if signed {
                self.builder.build_int_s_extend(x, dst_int, "ex_s")?
            } else {
                self.builder.build_int_z_extend(x, dst_int, "ex_z")?
            };
            out = self.builder.build_insert_element(
                out,
                w,
                self.i32t().const_int(i as u64, false),
                "ex_i",
            )?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_extmul(
        &mut self,
        st: &mut FnState<'ctx>,
        src_view: VectorType<'ctx>,
        dst_view: VectorType<'ctx>,
        dst_int: inkwell::types::IntType<'ctx>,
        out_lanes: u32,
        high: bool,
        signed: bool,
    ) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, src_view, "em_a")?;
        let bv = self.vec_of(b, src_view, "em_b")?;
        let mut out = dst_view.const_zero();
        for i in 0..out_lanes {
            let src_i = if high { i + out_lanes } else { i };
            let idx = self.i32t().const_int(src_i as u64, false);
            let x = self.builder.build_extract_element(av, idx, "em_x")?.into_int_value();
            let y = self.builder.build_extract_element(bv, idx, "em_y")?.into_int_value();
            let (xw, yw) = if signed {
                (
                    self.builder.build_int_s_extend(x, dst_int, "em_xw")?,
                    self.builder.build_int_s_extend(y, dst_int, "em_yw")?,
                )
            } else {
                (
                    self.builder.build_int_z_extend(x, dst_int, "em_xw")?,
                    self.builder.build_int_z_extend(y, dst_int, "em_yw")?,
                )
            };
            let prod = self.builder.build_int_mul(xw, yw, "em_mul")?;
            out = self.builder.build_insert_element(
                out,
                prod,
                self.i32t().const_int(i as u64, false),
                "em_i",
            )?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_dot(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let src = self.ctx.i16_type().vec_type(8);
        let dst = self.i32t().vec_type(4);
        let av = self.vec_of(a, src, "dot_a")?;
        let bv = self.vec_of(b, src, "dot_b")?;
        let mut out = dst.const_zero();
        for i in 0..4u32 {
            let lo = self.i32t().const_int((2 * i) as u64, false);
            let hi = self.i32t().const_int((2 * i + 1) as u64, false);
            let a0 = self.builder.build_int_s_extend(
                self.builder.build_extract_element(av, lo, "dot_a0")?.into_int_value(),
                self.i32t(),
                "dot_s",
            )?;
            let b0 = self.builder.build_int_s_extend(
                self.builder.build_extract_element(bv, lo, "dot_b0")?.into_int_value(),
                self.i32t(),
                "dot_s",
            )?;
            let a1 = self.builder.build_int_s_extend(
                self.builder.build_extract_element(av, hi, "dot_a1")?.into_int_value(),
                self.i32t(),
                "dot_s",
            )?;
            let b1 = self.builder.build_int_s_extend(
                self.builder.build_extract_element(bv, hi, "dot_b1")?.into_int_value(),
                self.i32t(),
                "dot_s",
            )?;
            let p0 = self.builder.build_int_mul(a0, b0, "dot_m0")?;
            let p1 = self.builder.build_int_mul(a1, b1, "dot_m1")?;
            let s = self.builder.build_int_add(p0, p1, "dot_add")?;
            out = self.builder.build_insert_element(
                out,
                s,
                self.i32t().const_int(i as u64, false),
                "dot_i",
            )?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_float_un_intr(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        name: &str,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "fu_a")?;
        let ty: BasicTypeEnum<'ctx> = view.into();
        let suffix = match view.get_element_type() {
            BasicTypeEnum::FloatType(ft) if ft == self.ctx.f32_type() => ".v4f32",
            _ => ".v2f64",
        };
        let full = format!("{name}{suffix}");
        let r = self.call_intrinsic(&full, &[ty], &[av.into()])?;
        let out = self.back_to_v128(r.into_vector_value())?;
        self.push(st, out);
        Ok(())
    }
    fn simd_float_minmax(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        name: &str,
    ) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "fm_a")?;
        let bv = self.vec_of(b, view, "fm_b")?;
        let ty: BasicTypeEnum<'ctx> = view.into();
        let suffix = match view.get_element_type() {
            BasicTypeEnum::FloatType(ft) if ft == self.ctx.f32_type() => ".v4f32",
            _ => ".v2f64",
        };
        let full = format!("{name}{suffix}");
        let r = self.call_intrinsic(&full, &[ty], &[av.into(), bv.into()])?;
        let out = self.back_to_v128(r.into_vector_value())?;
        self.push(st, out);
        Ok(())
    }
    fn simd_float_pminmax(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        is_min: bool,
    ) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "pm_a")?;
        let bv = self.vec_of(b, view, "pm_b")?;
        let cmp = if is_min {
            self.builder
                .build_float_compare(FloatPredicate::OLT, bv, av, "pm_c")?
        } else {
            self.builder
                .build_float_compare(FloatPredicate::OLT, av, bv, "pm_c")?
        };
        let r = self.builder.build_select(cmp, bv, av, "pm_r")?;
        let out = self.back_to_v128(r.into_vector_value())?;
        self.push(st, out);
        Ok(())
    }
    fn simd_trunc_sat_vec(&mut self, st: &mut FnState<'ctx>, signed: bool) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let f32v = self.ctx.f32_type().vec_type(4);
        let av = self.vec_of(a, f32v, "ts_a")?;
        let dst = self.i32t().vec_type(4);
        let mut out = dst.const_zero();
        let name = if signed {
            "llvm.fptosi.sat.i32.f32"
        } else {
            "llvm.fptoui.sat.i32.f32"
        };
        let decl: [BasicTypeEnum<'ctx>; 2] = [self.i32t().into(), self.ctx.f32_type().into()];
        for i in 0..4u32 {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self.builder.build_extract_element(av, idx, "ts_x")?;
            let c = self.call_intrinsic(name, &decl, &[x])?.into_int_value();
            out = self.builder.build_insert_element(out, c, idx, "ts_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_trunc_sat_f64_zero(
        &mut self,
        st: &mut FnState<'ctx>,
        signed: bool,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let f64v = self.ctx.f64_type().vec_type(2);
        let av = self.vec_of(a, f64v, "tz_a")?;
        let dst = self.i32t().vec_type(4);
        let mut out = dst.const_zero();
        let name = if signed {
            "llvm.fptosi.sat.i32.f64"
        } else {
            "llvm.fptoui.sat.i32.f64"
        };
        let decl: [BasicTypeEnum<'ctx>; 2] = [self.i32t().into(), self.ctx.f64_type().into()];
        for i in 0..2u32 {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self.builder.build_extract_element(av, idx, "tz_x")?;
            let c = self.call_intrinsic(name, &decl, &[x])?.into_int_value();
            out = self.builder.build_insert_element(out, c, idx, "tz_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_convert_i32_to_f32(
        &mut self,
        st: &mut FnState<'ctx>,
        signed: bool,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let src = self.i32t().vec_type(4);
        let av = self.vec_of(a, src, "cf_a")?;
        let dst = self.ctx.f32_type().vec_type(4);
        let mut out = dst.const_zero();
        for i in 0..4u32 {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self
                .builder
                .build_extract_element(av, idx, "cf_x")?
                .into_int_value();
            let f = if signed {
                self.builder
                    .build_signed_int_to_float(x, self.ctx.f32_type(), "cf_s")?
            } else {
                self.builder
                    .build_unsigned_int_to_float(x, self.ctx.f32_type(), "cf_u")?
            };
            out = self.builder.build_insert_element(out, f, idx, "cf_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_convert_low_i32_to_f64(
        &mut self,
        st: &mut FnState<'ctx>,
        signed: bool,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let src = self.i32t().vec_type(4);
        let av = self.vec_of(a, src, "cl_a")?;
        let dst = self.ctx.f64_type().vec_type(2);
        let mut out = dst.const_zero();
        for i in 0..2u32 {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self
                .builder
                .build_extract_element(av, idx, "cl_x")?
                .into_int_value();
            let f = if signed {
                self.builder
                    .build_signed_int_to_float(x, self.ctx.f64_type(), "cl_s")?
            } else {
                self.builder
                    .build_unsigned_int_to_float(x, self.ctx.f64_type(), "cl_u")?
            };
            out = self.builder.build_insert_element(out, f, idx, "cl_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_demote_zero(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let src = self.ctx.f64_type().vec_type(2);
        let av = self.vec_of(a, src, "dz_a")?;
        let dst = self.ctx.f32_type().vec_type(4);
        let mut out = dst.const_zero();
        for i in 0..2u32 {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self
                .builder
                .build_extract_element(av, idx, "dz_x")?
                .into_float_value();
            let f = self.builder.build_float_trunc(x, self.ctx.f32_type(), "dz_f")?;
            out = self.builder.build_insert_element(out, f, idx, "dz_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_promote_low(&mut self, st: &mut FnState<'ctx>) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let src = self.ctx.f32_type().vec_type(4);
        let av = self.vec_of(a, src, "pl_a")?;
        let dst = self.ctx.f64_type().vec_type(2);
        let mut out = dst.const_zero();
        for i in 0..2u32 {
            let idx = self.i32t().const_int(i as u64, false);
            let x = self
                .builder
                .build_extract_element(av, idx, "pl_x")?
                .into_float_value();
            let f = self.builder.build_float_ext(x, self.ctx.f64_type(), "pl_f")?;
            out = self.builder.build_insert_element(out, f, idx, "pl_i")?;
        }
        let v = self.back_to_v128(out)?;
        self.push(st, v);
        Ok(())
    }
    fn simd_shift(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        lane_ty: inkwell::types::IntType<'ctx>,
        bits: u64,
        arithmetic: bool,
        unsigned: bool,
    ) -> LResult<()> {
        let cnt = as_int(self.pop_ty(st, WTy::I32));
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "sh_a")?;
        // wasm masks the shift count to log2(lane bits)
        let mask = self.i32t().const_int(bits - 1, false);
        let masked = self.builder.build_and(cnt, mask, "sh_c")?;
        let cnt_lane = if lane_ty.get_bit_width() < 32 {
            self.builder.build_int_truncate(masked, lane_ty, "sh_ct")?
        } else if lane_ty.get_bit_width() == 32 {
            masked
        } else {
            self.builder.build_int_z_extend(masked, lane_ty, "sh_c64")?
        };
        let lanes: u32 = (128 / bits) as u32;
        let cnt_v = self.splat_lanes(view, cnt_lane.into(), lanes)?;
        let r = if unsigned {
            self.builder.build_right_shift(av, cnt_v, false, "sh_r")?
        } else if arithmetic {
            self.builder.build_right_shift(av, cnt_v, true, "sh_r")?
        } else {
            self.builder.build_left_shift(av, cnt_v, "sh_r")?
        };
        let out = self.back_to_v128(r)?;
        self.push(st, out);
        Ok(())
    }
    fn simd_minmax(
        &mut self,
        st: &mut FnState<'ctx>,
        view: VectorType<'ctx>,
        pred: IntPredicate,
        is_min: bool,
    ) -> LResult<()> {
        let b = self.pop_ty(st, WTy::V128);
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "mm_a")?;
        let bv = self.vec_of(b, view, "mm_b")?;
        let cmp = self.builder.build_int_compare(pred, av, bv, "mm_c")?;
        let r = if is_min {
            self.builder.build_select(cmp, av, bv, "mm_min")?
        } else {
            self.builder.build_select(cmp, bv, av, "mm_max")?
        };
        let out = self.back_to_v128(r.into_vector_value())?;
        self.push(st, out);
        Ok(())
    }
    fn simd_iabs(&mut self, st: &mut FnState<'ctx>, view: VectorType<'ctx>) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let av = self.vec_of(a, view, "ab_a")?;
        let zero_v = view.const_zero();
        let neg = self.builder.build_int_compare(IntPredicate::SLT, av, zero_v, "ab_c")?;
        let negated = self.builder.build_int_neg(av, "ab_n")?;
        let r = self.builder.build_select(neg, negated, av, "ab_r")?;
        let out = self.back_to_v128(r.into_vector_value())?;
        self.push(st, out);
        Ok(())
    }
    fn simd_fabs(
        &mut self,
        st: &mut FnState<'ctx>,
        fview: VectorType<'ctx>,
        iview: inkwell::types::IntType<'ctx>,
        mask: u64,
    ) -> LResult<()> {
        let a = self.pop_ty(st, WTy::V128);
        let n = 128 / iview.get_bit_width() as u32;
        let iv = iview.vec_type(n);
        let av = self.vec_of(a, iv, "fa_a")?;
        let m = VectorType::const_vector(&vec![iview.const_int(mask, false); n as usize]);
        let r = self.builder.build_and(av, m, "fa_r")?;
        let fr = self.builder.build_bit_cast(r, fview, "fa_f")?;
        let out = self.back_to_v128(fr.into_vector_value())?;
        self.push(st, out);
        Ok(())
    }
    fn extend_small(&mut self, st: &mut FnState<'ctx>, bits: u32, dst: WTy) -> LResult<()> {
        let v = as_int(self.pop_ty(st, dst));
        let small_ty = match bits {
            8 => self.i8t(),
            16 => self.ctx.i16_type(),
            _ => self.i32t(),
        };
        let small = self.builder.build_int_truncate(v, small_ty, "ext_small")?;
        let r = self
            .builder
            .build_int_s_extend(small, v.get_type(), "ext_sign")?;
        self.push(st, r.into());
        Ok(())
    }
}

impl<'ctx, 'a> Lowerer<'ctx, 'a> {
    fn tagged_error_val(&self, msg_ptr: PointerValue<'ctx>) -> LResult<IntValue<'ctx>> {
        let bits = self
            .builder
            .build_ptr_to_int(msg_ptr, self.i64t(), "msg_bits")?;
        let payload_mask = self.i64t().const_int(0x0000_ffff_ffff_ffff, false);
        let payload = self.builder.build_and(bits, payload_mask, "msg_payload")?;
        let tag_const = self
            .i64t()
            .const_int(0x7ff8_0000_0000_0000 | (8u64 << 48), false);
        Ok(self.builder.build_or(payload, tag_const, "err_val")?)
    }
    fn store_out(&self, out_ptr: PointerValue<'ctx>, v: IntValue<'ctx>) -> LResult<()> {
        self.builder.build_store(out_ptr, v)?;
        Ok(())
    }
    fn const_tagged_null(&self) -> IntValue<'ctx> {
        // TAG_NULL logical 1 -> raw tag bits (1+8)=9
        self.i64t()
            .const_int(0x7ff8_0000_0000_0000 | (9u64 << 48), false)
    }

    /// Generate one press_fn entry (or an ERR stub for exports whose
    /// signature the press ABI cannot carry).
    fn gen_entry(&mut self, export_name: &str, funcidx: u32) -> LResult<FunctionValue<'ctx>> {
        let sig = self.func_sig_of(funcidx)?;
        let entry_name = format!("{}$entry_{}", self.prefix(), sanitize(export_name));
        let press_fn_ty = self.i32t().fn_type(
            &[self.i8pt().into(), self.i32t().into(), self.i8pt().into()],
            false,
        );
        let f = self.hidden_fn(&entry_name, press_fn_ty);
        let entry = self.ctx.append_basic_block(f, "entry");
        let p = f.get_params();
        let args_ptr = p[0].into_pointer_value();
        let argc = p[1].into_int_value();
        let out_ptr = p[2].into_pointer_value();
        self.builder.position_at_end(entry);
        let unsupported = sig.params.iter().any(|t| *t == WTy::Unsupported || *t == WTy::V128)
            || sig.results.iter().any(|t| *t == WTy::Unsupported || *t == WTy::V128)
            || sig.results.len() > 1;
        if unsupported {
            let msg = self.builder.build_global_string_ptr(
                "wasm-aot export signature is not callable through the press ABI (multi-result or v128/externref)\0",
                &format!("{}${}_stub_msg", self.prefix(), sanitize(export_name)),
            )?;
            let v = self.tagged_error_val(msg.as_pointer_value())?;
            self.store_out(out_ptr, v)?;
            self.builder
                .build_return(Some(&self.i32t().const_int(1, false)))?;
            return Ok(f);
        }
        // instantiation (idempotent)
        let init_f = {
            let name = format!("{}$init", self.prefix());
            self.module
                .get_function(&name)
                .expect("init generated before entries")
        };
        let init_status = self.call_i32(init_f, &[], "init_call")?;
        let inst_bad = self.builder.build_int_compare(
            IntPredicate::NE,
            init_status,
            self.i32t().const_int(0, false),
            "inst_bad",
        )?;
        let inst_fail = self.ctx.append_basic_block(f, "inst_fail");
        let arity_bb = self.ctx.append_basic_block(f, "arity");
        let main_bb = self.ctx.append_basic_block(f, "main");
        self.builder
            .build_conditional_branch(inst_bad, inst_fail, arity_bb)?;
        self.builder.position_at_end(inst_fail);
        let msg = self.builder.build_global_string_ptr(
            "wasm-aot instantiation trapped\0",
            &format!("{}${}_inst_msg", self.prefix(), sanitize(export_name)),
        )?;
        let v = self.tagged_error_val(msg.as_pointer_value())?;
        self.store_out(out_ptr, v)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(2, false)))?;
        self.builder.position_at_end(arity_bb);
        let arity_bad = self.builder.build_int_compare(
            IntPredicate::NE,
            argc,
            self.i32t().const_int(sig.params.len() as u64, false),
            "arity_bad",
        )?;
        let arity_fail = self.ctx.append_basic_block(f, "arity_fail");
        self.builder
            .build_conditional_branch(arity_bad, arity_fail, main_bb)?;
        self.builder.position_at_end(arity_fail);
        let msg = self.builder.build_global_string_ptr(
            "wasm-aot export arity mismatch\0",
            &format!("{}${}_arity_msg", self.prefix(), sanitize(export_name)),
        )?;
        let v = self.tagged_error_val(msg.as_pointer_value())?;
        self.store_out(out_ptr, v)?;
        self.builder
            .build_return(Some(&self.i32t().const_int(1, false)))?;
        self.builder.position_at_end(main_bb);
        // trap cell
        let trap_cell = self.builder.build_alloca(self.i32t(), "trap")?;
        self.builder
            .build_store(trap_cell, self.i32t().const_int(0, false))?;
        // load + convert args
        let mut guest_args: Vec<BasicValueEnum<'ctx>> = Vec::new();
        for (i, t) in sig.params.iter().enumerate() {
            let gep = unsafe {
                self.builder.build_gep(
                    self.i64t(),
                    args_ptr,
                    &[self.i64t().const_int(i as u64, false).into()],
                    "arg_p",
                )
            }?;
            let raw = self
                .builder
                .build_load(self.i64t(), gep, "arg_raw")?
                .into_int_value();
            let converted: BasicValueEnum<'ctx> = match t {
                WTy::FuncRef => self
                    .builder
                    .build_int_truncate(raw, self.i32t(), "arg32")?
                    .into(),
                WTy::I32 => {
                    // Press numbers cross the ABI as NaN-boxed f64 bits.
                    // The raw wasm-differential ABI passes plain integers;
                    // keep that convention working too:
                    //   i32: high 32 bits all 0 or all 1 means raw integer.
                    // Numbers from Press arrive as f64 bits and are converted
                    // to the guest integer type.
                    let nan_mask = self.i64t().const_int(0x7ff8_0000_0000_0000, false);
                    let masked = self.builder.build_and(raw, nan_mask, "arg_masked")?;
                    let is_num = self.builder.build_int_compare(
                        IntPredicate::NE,
                        masked,
                        nan_mask,
                        "arg_isnum",
                    )?;
                    let as_f64_bve: BasicValueEnum<'ctx> =
                        self.builder
                            .build_bit_cast(raw, self.ctx.f64_type(), "arg_f64")?;
                    let as_f64 = as_f64_bve.into_float_value();
                    {
                        let raw_i32 = self
                            .builder
                            .build_int_truncate(raw, self.i32t(), "arg_raw32")?;
                        let as_i32 = self
                            .builder
                            .build_float_to_signed_int(as_f64, self.i32t(), "arg_num32i")?;
                        let num_or_raw = self.builder.build_select(
                            is_num,
                            BasicValueEnum::IntValue(as_i32),
                            BasicValueEnum::IntValue(raw_i32),
                            "arg_i32num",
                        )?;
                        let hi = self.builder.build_right_shift(
                            raw,
                            self.i64t().const_int(32, false),
                            false,
                            "arg_hi",
                        )?;
                        let hi_zero = self.builder.build_int_compare(
                            IntPredicate::EQ,
                            hi,
                            self.i64t().const_int(0, false),
                            "arg_hi0",
                        )?;
                        let hi_neg = self.builder.build_int_compare(
                            IntPredicate::EQ,
                            hi,
                            self.i64t().const_int(u32::MAX as u64, false),
                            "arg_hineg",
                        )?;
                        let is_raw = self.builder.build_or(hi_zero, hi_neg, "arg_israw")?;
                        self.builder
                            .build_select(
                                is_raw,
                                BasicValueEnum::IntValue(raw_i32),
                                num_or_raw,
                                "arg_i32",
                            )?
                            .into()
                    }
                }
                WTy::I64 => raw.into(),
                WTy::F32 | WTy::F64 => {
                    let nan_mask = self.i64t().const_int(0x7ff8_0000_0000_0000, false);
                    let masked = self.builder.build_and(raw, nan_mask, "arg_masked")?;
                    let is_num = self.builder.build_int_compare(
                        IntPredicate::NE,
                        masked,
                        nan_mask,
                        "arg_isnum",
                    )?;
                    let as_f64_bve: BasicValueEnum<'ctx> =
                        self.builder
                            .build_bit_cast(raw, self.ctx.f64_type(), "arg_f64")?;
                    let as_f64 = as_f64_bve.into_float_value();
                    if *t == WTy::F32 {
                        let as_f32 = self.builder.build_float_trunc(
                            as_f64,
                            self.ctx.f32_type(),
                            "arg_f32",
                        )?;
                        {
                            let sel: BasicValueEnum<'ctx> = self.builder.build_select(
                                is_num,
                                BasicValueEnum::FloatValue(as_f32),
                                BasicValueEnum::FloatValue(self.ctx.f32_type().const_float(0.0)),
                                "arg_num32",
                            )?;
                            sel
                        }
                    } else {
                        {
                            let sel: BasicValueEnum<'ctx> = self.builder.build_select(
                                is_num,
                                BasicValueEnum::FloatValue(as_f64),
                                BasicValueEnum::FloatValue(self.ctx.f64_type().const_float(0.0)),
                                "arg_num64",
                            )?;
                            sel
                        }
                    }
                }
                WTy::ExnRef | WTy::GcRef => self
                    .builder
                    .build_int_to_ptr(raw, self.i8pt(), "arg_ref")
                    ?
                    .into(),
                WTy::V128 | WTy::Unsupported => unreachable!("stubbed above"),
            };
            guest_args.push(converted);
        }
        let results_ptr: PointerValue<'ctx> = if sig.results.is_empty() {
            self.i8pt().const_null()
        } else {
            let sty = self.results_struct_ty(&sig).expect("results struct");
            self.builder.build_alloca(sty, "results")?
        };
        let mut margs: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> = Vec::new();
        margs.push(trap_cell.into());
        for a in &guest_args {
            margs.push((*a).into());
        }
        margs.push(results_ptr.into());
        self.builder
            .build_call(self.func_values[funcidx as usize], &margs, "guest_call")?;
        let flag = self
            .builder
            .build_load(self.i32t(), trap_cell, "flag")?
            .into_int_value();
        let flag = if !self.info.tags.is_empty() {
            let tag = self
                .builder
                .build_load(self.i32t(), self.exc_tag_ptr(), "entry_exc")?
                .into_int_value();
            let exc_set = self.builder.build_int_compare(
                IntPredicate::NE,
                tag,
                self.i32t().const_int(u32::MAX as u64, false),
                "entry_exc_set",
            )?;
            self.builder
                .build_select(
                    exc_set,
                    self.i32t().const_int(TRAP_UNHANDLED_EXCEPTION as u64, false),
                    flag,
                    "flag_exc",
                )?
                .into_int_value()
        } else {
            flag
        };
        let trapped = self.builder.build_int_compare(
            IntPredicate::NE,
            flag,
            self.i32t().const_int(0, false),
            "trapped",
        )?;
        let trap_bb = self.ctx.append_basic_block(f, "trap_exit");
        let done_bb = self.ctx.append_basic_block(f, "done");
        self.builder
            .build_conditional_branch(trapped, trap_bb, done_bb)?;
        self.builder.position_at_end(trap_bb);
        // select message by trap code
        let mut msg_val: BasicValueEnum<'ctx> = {
            let g = self.builder.build_global_string_ptr(
                TRAP_MESSAGES[0].1,
                &format!("{}${}_trap{}", self.prefix(), sanitize(export_name), TRAP_MESSAGES[0].0),
            )?;
            g.as_pointer_value().into()
        };
        for (code, text) in TRAP_MESSAGES.iter().skip(1) {
            let g = self.builder.build_global_string_ptr(
                text,
                &format!("{}${}_trap{}", self.prefix(), sanitize(export_name), code),
            )?;
            let is_this = self.builder.build_int_compare(
                IntPredicate::EQ,
                flag,
                self.i32t().const_int(*code as u64, false),
                "trap_eq",
            )?;
            msg_val = self.builder.build_select(
                is_this,
                g.as_pointer_value().into(),
                msg_val,
                "trap_msg",
            )?;
        }
        let v = self.tagged_error_val(msg_val.into_pointer_value())?;
        self.store_out(out_ptr, v)?;
        if let Some(sweep) = self.gc_sweep_fn {
            self.builder.build_call(sweep, &[], "gc_sweep_trap")?;
        }
        self.builder
            .build_return(Some(&self.i32t().const_int(2, false)))?;
        self.builder.position_at_end(done_bb);
        // convert result
        let out_val: IntValue<'ctx> = match sig.results.as_slice() {
            [] => self.const_tagged_null(),
            [single] => {
                let sty = self.results_struct_ty(&sig).expect("results struct");
                let field = self
                    .builder
                    .build_struct_gep(sty, results_ptr, 0, "res_f0")?;
                let loaded =
                    self.builder
                        .build_load(llvm_ty(self.ctx, *single), field, "res_v0")?;
                match single {
                    WTy::F64 => {
                        let fv = loaded.into_float_value();
                        let is_nan = self.builder.build_float_compare(
                            FloatPredicate::UNO,
                            fv,
                            self.ctx.f64_type().const_float(0.0),
                            "res_nan",
                        )?;
                        let bits = self.builder.build_bit_cast(fv, self.i64t(), "res_bits")?;
                        self.builder
                            .build_select(
                                is_nan,
                                BasicValueEnum::IntValue(
                                    self.i64t().const_int(0x7ff8_0000_0000_0000, false),
                                ),
                                bits,
                                "res_fold",
                            )?
                            .into_int_value()
                    }
                    WTy::F32 => {
                        let fv = self.builder.build_float_ext(
                            loaded.into_float_value(),
                            self.ctx.f64_type(),
                            "res_prom",
                        )?;
                        let is_nan = self.builder.build_float_compare(
                            FloatPredicate::UNO,
                            fv,
                            self.ctx.f64_type().const_float(0.0),
                            "res_nan32",
                        )?;
                        let bits = self.builder.build_bit_cast(fv, self.i64t(), "res_bits32")?;
                        self.builder
                            .build_select(
                                is_nan,
                                BasicValueEnum::IntValue(
                                    self.i64t().const_int(0x7ff8_0000_0000_0000, false),
                                ),
                                bits,
                                "res_fold32",
                            )?
                            .into_int_value()
                    }
                    WTy::I64 => loaded.into_int_value(),
                    WTy::I32 => {
                        let iv = loaded.into_int_value();
                        let ext = self
                            .builder
                            .build_int_s_extend(iv, self.i64t(), "res_sext")?;
                        let fv = self.builder.build_signed_int_to_float(
                            ext,
                            self.ctx.f64_type(),
                            "res_f",
                        )?;
                        self.builder
                            .build_bit_cast(fv, self.i64t(), "res_i32bits")?
                            .into_int_value()
                    }
                    WTy::FuncRef => {
                        let iv = loaded.into_int_value();
                        let is_null = self.builder.build_int_compare(
                            IntPredicate::SLT,
                            iv,
                            self.i32t().const_int(0, false),
                            "res_fnull",
                        )?;
                        let fv = self.builder.build_signed_int_to_float(
                            iv,
                            self.ctx.f64_type(),
                            "res_fref",
                        )?;
                        let bits = self
                            .builder
                            .build_bit_cast(fv, self.i64t(), "res_frefbits")?;
                        self.builder
                            .build_select(
                                is_null,
                                BasicValueEnum::IntValue(self.const_tagged_null()),
                                bits,
                                "res_frefv",
                            )?
                            .into_int_value()
                    }
                    WTy::ExnRef | WTy::GcRef => {
                        let iv = self
                            .builder
                            .build_ptr_to_int(loaded.into_pointer_value(), self.i64t(), "res_ref")?;
                        iv
                    }
                    WTy::V128 | WTy::Unsupported => unreachable!("stubbed above"),
                }
            }
            _ => unreachable!("stubbed above"),
        };
        self.store_out(out_ptr, out_val)?;
        if let Some(sweep) = self.gc_sweep_fn {
            self.builder.build_call(sweep, &[], "gc_sweep_entry")?;
        }
        self.builder
            .build_return(Some(&self.i32t().const_int(0, false)))?;
        Ok(f)
    }

    fn gen_wrappers(&mut self) -> LResult<()> {
        // exported functions in export order (descriptor order is the
        // resolver's strcmp scan order; keep it deterministic)
        let mut entries: Vec<(String, FunctionValue<'ctx>)> = Vec::new();
        for (name, kind, index) in self.info.exports.clone() {
            if matches!(
                kind,
                wasmparser::ExternalKind::Func | wasmparser::ExternalKind::FuncExact
            ) {
                let f = self.gen_entry(&name, index)?;
                entries.push((name, f));
            }
        }
        // shim_init / shim_fini
        let init_name = format!("{}$init", self.prefix());
        let init_fn = self.module.get_function(&init_name).expect("init exists");
        let shim_init_ty = self.i32t().fn_type(&[], false);
        let shim_init = self.hidden_fn(&format!("{}$shim_init", self.prefix()), shim_init_ty);
        {
            let bb = self.ctx.append_basic_block(shim_init, "entry");
            self.builder.position_at_end(bb);
            let st = self.call_i32(init_fn, &[], "shim_init_call")?;
            self.builder.build_return(Some(&st))?;
        }
        let shim_fini = self.hidden_fn(
            &format!("{}$shim_fini", self.prefix()),
            self.ctx.void_type().fn_type(&[], false),
        );
        {
            let bb = self.ctx.append_basic_block(shim_fini, "entry");
            self.builder.position_at_end(bb);
            // Release fixed runtime resources: preopen fd, mmap'd guest
            // memory, and table storage. Guest tables/segments use malloc.
            if let Some(fd_g) = self.preopen_fd {
                let fd = self.load_global_i32(fd_g)?;
                let ok = self.builder.build_int_compare(
                    IntPredicate::SGE,
                    fd,
                    self.i32t().const_int(0, false),
                    "fini_fd_ok",
                )?;
                let close_bb = self.ctx.append_basic_block(shim_fini, "close_preopen");
                let after_bb = self.ctx.append_basic_block(shim_fini, "after_close");
                self.builder.build_conditional_branch(ok, close_bb, after_bb)?;
                self.builder.position_at_end(close_bb);
                let close = self.libc("close")?;
                self.call_i32(close, &[fd.into()], "close_preopen")?;
                self.builder.build_unconditional_branch(after_bb)?;
                self.builder.position_at_end(after_bb);
            }
            for i in 0..self.mem_bases.len() {
                let base = self.load_global_ptr(self.mem_bases[i])?;
                let reserve = self.mem_maximums[i]
                    .and_then(|m| m.checked_mul(PAGE))
                    .unwrap_or(1u64 << 32);
                let munmap = self.libc("munmap")?;
                self.call_i32(
                    munmap,
                    &[base.into(), self.i64t().const_int(reserve, false).into()],
                    "munmap",
                )?;
            }
            for i in 0..self.table_ptrs.len() {
                let ptr = self.load_global_ptr(self.table_ptrs[i])?;
                let free = self.libc("free")?;
                self.call_void(free, &[ptr.into()], "free_table")?;
            }
            if let Some(free_all) = self.gc_free_all_fn {
                self.builder.build_call(free_all, &[], "gc_free_all")?;
            }
            self.builder.build_return(None)?;
        }
        // descriptor tables (const-initialized, the codegen/core.rs pattern)
        let i8t = self.i8t();
        let entry_ty = self
            .ctx
            .struct_type(&[self.i8pt().into(), self.i8pt().into()], false);
        let mut entry_vals: Vec<inkwell::values::StructValue<'ctx>> = Vec::new();
        for (i, (name, f)) in entries.iter().enumerate() {
            let bytes: Vec<IntValue<'ctx>> = name
                .as_bytes()
                .iter()
                .chain(std::iter::once(&0))
                .map(|b| i8t.const_int(*b as u64, false))
                .collect();
            let lang = self.hidden_global(
                i8t.array_type((name.len() + 1) as u32).into(),
                &format!("{}_fn_name_{i}", self.prefix()),
            );
            lang.set_initializer(&i8t.const_array(&bytes));
            lang.set_constant(true);
            entry_vals.push(entry_ty.const_named_struct(&[
                lang.as_pointer_value().into(),
                f.as_global_value().as_pointer_value().into(),
            ]));
        }
        while entry_vals.len() < entries.len().max(1) {
            entry_vals.push(entry_ty.const_zero());
        }
        let fns_global = self.hidden_global(
            entry_ty.array_type(entries.len().max(1) as u32).into(),
            &format!("{}$fns", self.prefix()),
        );
        fns_global.set_initializer(&entry_ty.const_array(&entry_vals));
        fns_global.set_constant(true);
        let lang_bytes: Vec<IntValue<'ctx>> = self
            .opts
            .language
            .as_bytes()
            .iter()
            .chain(std::iter::once(&0))
            .map(|b| i8t.const_int(*b as u64, false))
            .collect();
        let lang_g = self.hidden_global(
            i8t.array_type((self.opts.language.len() + 1) as u32).into(),
            &format!("{}$language", self.prefix()),
        );
        lang_g.set_initializer(&i8t.const_array(&lang_bytes));
        lang_g.set_constant(true);
        let shim_ty = self.ctx.struct_type(
            &[
                self.i8pt().into(),
                self.i32t().into(),
                self.i8pt().into(),
                self.i8pt().into(),
                self.i8pt().into(),
            ],
            false,
        );
        let descriptor =
            self.hidden_global(shim_ty.into(), &format!("{}$descriptor", self.prefix()));
        descriptor.set_initializer(&shim_ty.const_named_struct(&[
            lang_g.as_pointer_value().into(),
            self.i32t().const_int(entries.len() as u64, false).into(),
            fns_global.as_pointer_value().into(),
            shim_init.as_global_value().as_pointer_value().into(),
            shim_fini.as_global_value().as_pointer_value().into(),
        ]));
        // the one visible symbol: the getter
        let getter_ty = self.i8pt().fn_type(&[], false);
        let getter = self
            .module
            .add_function(&self.opts.getter.clone(), getter_ty, None);
        let bb = self.ctx.append_basic_block(getter, "entry");
        self.builder.position_at_end(bb);
        self.builder
            .build_return(Some(&descriptor.as_pointer_value()))?;
        Ok(())
    }
}

/// Reject out-of-lane proposals with the lane's stable named validate
/// errors before the generic feature-disabled validator message can leak.
/// The parser scan is deliberately best-effort: malformed binaries fall
/// through to the validator so its normal diagnostics are preserved.
fn reject_out_of_lane_named(bytes: &[u8]) -> LResult<()> {
    use wasmparser::{
        AbstractHeapType, CompositeInnerType, Encoding, HeapType, Payload, Parser, StorageType,
        ValType,
    };
    fn heap_has_cont(h: HeapType) -> bool {
        matches!(
            h,
            HeapType::Abstract {
                ty: AbstractHeapType::Cont | AbstractHeapType::NoCont,
                ..
            }
        )
    }
    fn val_has_cont(v: ValType) -> bool {
        match v {
            ValType::Ref(rt) => heap_has_cont(rt.heap_type()),
            _ => false,
        }
    }
    fn storage_has_cont(s: StorageType) -> bool {
        match s {
            StorageType::Val(v) => val_has_cont(v),
            StorageType::I8 | StorageType::I16 => false,
        }
    }
    for payload in Parser::new(0).parse_all(bytes) {
        let Ok(payload) = payload else { break };
        match payload {
            Payload::Version { encoding, .. } => {
                if encoding != Encoding::Module {
                    return type_err(
                        "validate",
                        "component model modules are unsupported in the wasm-aot lane",
                    );
                }
            }
            Payload::TypeSection(reader) => {
                for group in reader {
                    let Ok(group) = group else { break };
                    for sub in group.into_types() {
                        match &sub.composite_type.inner {
                            CompositeInnerType::Cont(_) => {
                                return type_err(
                                    "validate",
                                    "continuation types are unsupported in the wasm-aot lane",
                                )
                            }
                            CompositeInnerType::Func(f) => {
                                if f.params().iter().any(|v| val_has_cont(*v))
                                    || f.results().iter().any(|v| val_has_cont(*v))
                                {
                                    return type_err(
                                        "validate",
                                        "continuation types are unsupported in the wasm-aot lane",
                                    );
                                }
                            }
                            CompositeInnerType::Struct(s) => {
                                if s.fields.iter().any(|fd| storage_has_cont(fd.element_type)) {
                                    return type_err(
                                        "validate",
                                        "continuation types are unsupported in the wasm-aot lane",
                                    );
                                }
                            }
                            CompositeInnerType::Array(a) => {
                                if storage_has_cont(a.0.element_type) {
                                    return type_err(
                                        "validate",
                                        "continuation types are unsupported in the wasm-aot lane",
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Payload::GlobalSection(reader) => {
                for g in reader {
                    let Ok(g) = g else { break };
                    if val_has_cont(g.ty.content_type) {
                        return type_err(
                            "validate",
                            "continuation types are unsupported in the wasm-aot lane",
                        );
                    }
                }
            }
            Payload::CodeSectionEntry(body) => {
                if let Ok(locals) = body.get_locals_reader() {
                    for decl in locals {
                        let Ok((_, vt)) = decl else { break };
                        if val_has_cont(vt) {
                            return type_err(
                                "validate",
                                "continuation types are unsupported in the wasm-aot lane",
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Validate `bytes` against the lane feature set (plan §18.2 stage 2).
/// Exposed for the §21.5 fuzz gate so generated modules can be classified
/// before lowering is attempted.
pub fn validate_lane(bytes: &[u8]) -> LResult<()> {
    reject_out_of_lane_named(bytes)?;
    wasmparser::Validator::new_with_features(lane_features())
        .validate_all(bytes)
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("continuation") || msg.contains("stack switching") || msg.contains("contref") {
                LowerError::validate("continuation types are unsupported in the wasm-aot lane")
            } else {
                LowerError::validate(msg)
            }
        })?;
    Ok(())
}

/// Function exports of a validated guest module, in export order. Used by
/// the build to register only real guest symbols in the aggregate shim
/// descriptor (no fixed builtin surface for real C/Rust modules).
pub fn wasm_export_names(bytes: &[u8]) -> LResult<Vec<String>> {
    let mut out = Vec::new();
    for payload in wasmparser::Parser::new(0).parse_all(bytes) {
        let payload = payload.map_err(|e| LowerError::validate(format!("{e}")))?;
        if let wasmparser::Payload::ExportSection(reader) = payload {
            for ex in reader {
                let ex = ex.map_err(|e| LowerError::validate(format!("{e}")))?;
                if matches!(
                    ex.kind,
                    wasmparser::ExternalKind::Func
                        | wasmparser::ExternalKind::FuncExact
                ) {
                    out.push(ex.name.to_string());
                }
            }
        }
    }
    Ok(out)
}

/// Emit the per-language aggregate getter object for split library objects.
/// Each library lowers to its own object with a unique symbol prefix; this
/// object builds the single `press_shim_<lang>()` descriptor that points at
/// every library's wrappers and combines their init/fini hooks.
pub fn emit_aggregate_getter_object(
    path: &std::path::Path,
    language: &str,
    getter: &str,
    entries: &[(String, String)],
    init_symbols: &[String],
    fini_symbols: &[String],
) -> LResult<()> {
    let ctx = Context::create();
    let module = ctx.create_module(&format!("press-shim-{language}-aggregate"));
    let builder = ctx.create_builder();
    let i32t = ctx.i32_type();
    let i8t = ctx.i8_type();
    let i8p = ctx.ptr_type(inkwell::AddressSpace::default());

    let press_fn_ty = i32t.fn_type(&[i8p.into(), i32t.into(), i8p.into()], false);
    let mut wrapper_ptrs: Vec<inkwell::values::PointerValue> = Vec::new();
    let mut name_globals: Vec<GlobalValue> = Vec::new();
    let mut fn_by_symbol: HashMap<String, FunctionValue> = HashMap::new();
    for (i, (name, symbol)) in entries.iter().enumerate() {
        let mut bytes: Vec<u8> = name.as_bytes().to_vec();
        bytes.push(0);
        let vals: Vec<_> = bytes
            .iter()
            .map(|b| i8t.const_int(*b as u64, false))
            .collect();
        let g = module.add_global(i8t.array_type(bytes.len() as u32), None, &format!("agg_name_{i}"));
        g.set_initializer(&i8t.const_array(&vals));
        g.set_constant(true);
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        g.set_linkage(inkwell::module::Linkage::Internal);
        name_globals.push(g);
        let f = if let Some(existing) = fn_by_symbol.get(symbol) {
            *existing
        } else {
            let f = module.add_function(symbol, press_fn_ty, None);
            fn_by_symbol.insert(symbol.clone(), f);
            f
        };
        wrapper_ptrs.push(f.as_global_value().as_pointer_value());
    }
    let entry_ty = ctx.struct_type(&[i8p.into(), i8p.into()], false);
    let mut entry_vals: Vec<inkwell::values::StructValue> = Vec::new();
    for (i, p) in wrapper_ptrs.iter().enumerate() {
        entry_vals.push(entry_ty.const_named_struct(&[
            name_globals[i].as_pointer_value().into(),
            (*p).into(),
        ]));
    }
    while entry_vals.len() < entries.len().max(1) {
        entry_vals.push(entry_ty.const_zero());
    }
    let fns_global = module.add_global(
        entry_ty.array_type(entries.len().max(1) as u32),
        None,
        "agg_fns",
    );
    fns_global.set_initializer(&entry_ty.const_array(&entry_vals));
    fns_global.set_constant(true);
    fns_global.set_visibility(inkwell::GlobalVisibility::Hidden);
    fns_global.set_linkage(inkwell::module::Linkage::Internal);

    let lang_bytes: Vec<u8> = language.as_bytes().iter().copied().chain(std::iter::once(0)).collect();
    let lang_vals: Vec<_> = lang_bytes
        .iter()
        .map(|b| i8t.const_int(*b as u64, false))
        .collect();
    let lang_g = module.add_global(i8t.array_type(lang_bytes.len() as u32), None, "agg_lang");
    lang_g.set_initializer(&i8t.const_array(&lang_vals));
    lang_g.set_constant(true);
    lang_g.set_visibility(inkwell::GlobalVisibility::Hidden);
    lang_g.set_linkage(inkwell::module::Linkage::Internal);

    // init: call every library's hidden shim_init and OR the statuses.
    let init_ty = i32t.fn_type(&[], false);
    let init_fn = module.add_function(&format!("{getter}$agg_init"), init_ty, None);
    init_fn
        .as_global_value()
        .set_visibility(inkwell::GlobalVisibility::Hidden);
    let bb = ctx.append_basic_block(init_fn, "entry");
    builder.position_at_end(bb);
    let mut status = i32t.const_int(0, false);
    for sym in init_symbols {
        let f = module.get_function(sym).unwrap_or_else(|| module.add_function(sym, init_ty, None));
        let call = builder
            .build_call(f, &[], "agg_init_call")
            .map_err(|e| LowerError::lower(format!("aggregate init call failed: {e}")))?;
        let v = call
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| LowerError::lower("aggregate init call returned no value"))?;
        status = builder
            .build_or(status, v.into_int_value(), "agg_status")
            .map_err(|e| LowerError::lower(format!("aggregate status failed: {e}")))?;
    }
    builder
        .build_return(Some(&status))
        .map_err(|e| LowerError::lower(format!("aggregate init return failed: {e}")))?;

    // fini: call every library's hidden shim_fini.
    let fini_ty = ctx.void_type().fn_type(&[], false);
    let fini_fn = module.add_function(&format!("{getter}$agg_fini"), fini_ty, None);
    fini_fn
        .as_global_value()
        .set_visibility(inkwell::GlobalVisibility::Hidden);
    let bb = ctx.append_basic_block(fini_fn, "entry");
    builder.position_at_end(bb);
    for sym in fini_symbols {
        let f = module.get_function(sym).unwrap_or_else(|| module.add_function(sym, fini_ty, None));
        builder
            .build_call(f, &[], "agg_fini_call")
            .map_err(|e| LowerError::lower(format!("aggregate fini call failed: {e}")))?;
    }
    builder
        .build_return(None)
        .map_err(|e| LowerError::lower(format!("aggregate fini return failed: {e}")))?;

    // Descriptor and the single visible getter.
    let shim_ty = ctx.struct_type(
        &[i8p.into(), i32t.into(), i8p.into(), i8p.into(), i8p.into()],
        false,
    );
    let descriptor = module.add_global(shim_ty, None, &format!("{getter}$descriptor"));
    descriptor.set_initializer(&shim_ty.const_named_struct(&[
        lang_g.as_pointer_value().into(),
        i32t.const_int(entries.len() as u64, false).into(),
        fns_global.as_pointer_value().into(),
        init_fn.as_global_value().as_pointer_value().into(),
        fini_fn.as_global_value().as_pointer_value().into(),
    ]));
    descriptor.set_visibility(inkwell::GlobalVisibility::Hidden);
    descriptor.set_linkage(inkwell::module::Linkage::Internal);
    let getter_ty = i8p.fn_type(&[], false);
    let getter_fn = module.add_function(getter, getter_ty, None);
    let bb = ctx.append_basic_block(getter_fn, "entry");
    builder.position_at_end(bb);
    builder
        .build_return(Some(&descriptor.as_pointer_value()))
        .map_err(|e| LowerError::lower(format!("aggregate getter return failed: {e}")))?;
    module.verify().map_err(|e| {
        LowerError::lower(format!("aggregate module failed verification: {}", e.to_string_lossy()))
    })?;
    crate::emit::write_object(&module, path)
        .map_err(|e| LowerError::lower(format!("aggregate object emission failed: {e}")))?;
    Ok(())
}

/// Lower a validated wasm module to an inkwell module speaking the press
/// shim ABI (plan §4). Stage errors name their stage: `validate` (bad
/// module / out-of-lane proposal) or `lower` (unsupported construct in the
/// lane). Guest modules get full host access; there is no capability stage.
pub fn lower_module<'ctx>(
    ctx: &'ctx Context,
    bytes: &[u8],
    opts: &LowerOptions,
) -> LResult<Module<'ctx>> {
    validate_lane(bytes)?;
    let info = parse_module(bytes)?;
    if opts.per_thread && info.memories.iter().any(|m| m.shared) {
        return type_err(
            "lower",
            "shared memory cannot be shared across per-thread guest instances in the wasm-aot lane",
        );
    }
    let module = ctx.create_module(&opts.module_name);
    let builder = ctx.create_builder();
    // Placeholders replaced by setup() with the real hidden globals.
    let init_done_ph = {
        let g = module.add_global(ctx.i8_type(), None, "init_done_placeholder");
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        if opts.per_thread {
            g.set_thread_local(true);
        }
        g
    };
    let init_status_ph = {
        let g = module.add_global(ctx.i32_type(), None, "init_status_placeholder");
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        if opts.per_thread {
            g.set_thread_local(true);
        }
        g
    };
    let exc_tag_ph = {
        let g = module.add_global(ctx.i32_type(), None, "exc_tag_placeholder");
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        if opts.per_thread {
            g.set_thread_local(true);
        }
        g
    };
    let exc_payload_ph = {
        let at = ctx.i64_type().array_type(8);
        let g = module.add_global(at, None, "exc_payload_placeholder");
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        if opts.per_thread {
            g.set_thread_local(true);
        }
        g
    };
    let entry_ty = ctx.struct_type(
        &[
            ctx.i32_type().into(),
            ctx.i32_type().into(),
            ctx.ptr_type(inkwell::AddressSpace::default()).into(),
        ],
        false,
    );
    let mut lo = Lowerer {
        ctx,
        module,
        opts: opts.clone(),
        info,
        builder,
        func_values: Vec::new(),
        import_values: Vec::new(),
        global_values: Vec::new(),
        mem_bases: Vec::new(),
        mem_pages: Vec::new(),
        mem_initials: Vec::new(),
        mem_maximums: Vec::new(),
        mem_is64: Vec::new(),
        mem_shared: Vec::new(),
        table_ptrs: Vec::new(),
        table_sizes: Vec::new(),
        table_caps: Vec::new(),
        func_ptrs: None,
        func_sigs: None,
        entry_ty,
        elem_globals: Vec::new(),
        data_globals: Vec::new(),
        data_dropped: Vec::new(),
        init_done: init_done_ph,
        init_status: init_status_ph,
        intrinsics: HashMap::new(),
        cached_table_fill: None,
        cached_table_init: None,
        cached_table_grow: None,
        cached_mem_grows: Vec::new(),
        preopen_path: None,
        preopen_len: None,
        preopen_fd: None,
        exc_tag: exc_tag_ph,
        exc_payload: exc_payload_ph,
        gc_dummy: None,
        gc_head: None,
        gc_mark_fn: None,
        gc_sweep_fn: None,
        gc_free_all_fn: None,
    };
    dbg_stage("setup");
    lo.setup()?;
    dbg_stage("setup done");
    // Pre-generate helpers before any body emission repositions the builder.
    if !lo.info.tables.is_empty() {
        lo.table_fill()?;
        lo.table_init()?;
        lo.table_grow()?;
    } else if !lo.info.elems.is_empty() {
        // Declared/passive segments need the init helper even with no table.
        lo.table_init()?;
    }
    for i in 0..lo.info.memories.len() as u32 {
        lo.mem_grow(i)?;
    }
    if lo.info.memories.iter().any(|m| m.shared) {
        lo.gen_atomic_helpers()?;
    }
    lo.gen_gc_helpers()?;
    dbg_stage("wasi");
    lo.gen_wasi()?;
    dbg_stage("guest abi thunks");
    lo.gen_guest_abi_thunks()?;
    dbg_stage("import wrappers");
    lo.gen_import_wrappers()?;
    dbg_stage("bodies");
    lo.lower_bodies()?;
    dbg_stage("bodies done");
    dbg_stage("init");
    lo.gen_init()?;
    dbg_stage("wrappers");
    lo.gen_wrappers()?;
    dbg_stage("wrappers done; verifying");
    if let Err(e) = lo.module.verify() {
        if std::env::var_os("PRESS_WASM_LOWER_DEBUG_IR").is_some() {
            eprintln!("{}", lo.module.print_to_string().to_string_lossy());
        }
        return Err(LowerError::lower(format!(
            "lowered module failed LLVM verification: {}",
            e.to_string_lossy()
        )));
    }
    Ok(lo.module)
}

/// Convenience: lower `bytes` and emit a native object at `path`
/// (plan §18.2 stages 2-4 in one call, used by `rho build`'s
/// `wasm-aot` shim branch).
pub fn lower_to_object(bytes: &[u8], opts: &LowerOptions, path: &std::path::Path) -> LResult<()> {
    let ctx = Context::create();
    let module = lower_module(&ctx, bytes, opts)?;
    if std::env::var_os("PRESS_WASM_LOWER_DEBUG_IR").is_some() {
        eprintln!("{}", module.print_to_string().to_string_lossy());
    }
    // Stable IR dump (plan stage 3.8): gated by LowerOptions::dump_ir or
    // `PRESS_WASM_DUMP_IR=1`; written beside the object as `<name>.ll`.
    let dump = opts.dump_ir
        || std::env::var_os("PRESS_WASM_DUMP_IR").is_some_and(|v| {
            let v = v.to_string_lossy();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        });
    if dump {
        let ll_path = path.with_extension("ll");
        module
            .print_to_file(&ll_path)
            .map_err(|e| LowerError::lower(format!("IR dump failed ({}): {e}", ll_path.display())))?;
    }
    dbg_stage("emit object");
    let r = crate::emit::write_object(&module, path);
    if std::env::var_os("PRESS_WASM_LOWER_DEBUG_IR2").is_some() {
        eprintln!("{}", module.print_to_string().to_string_lossy());
    }
    r.map_err(|e| LowerError::lower(format!("object emission failed: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_module_lowers_with_empty_descriptor() {
        let ctx = Context::create();
        let bytes = b"\0asm\x01\0\0\0";
        let module =
            lower_module(&ctx, bytes, &LowerOptions::default()).expect("empty module lowers");
        assert!(module.get_function("press_shim_wasm_aot").is_some());
    }

    #[test]
    fn garbage_is_a_validate_error() {
        let ctx = Context::create();
        let err = lower_module(&ctx, b"not wasm", &LowerOptions::default()).unwrap_err();
        assert_eq!(err.stage, "validate");
    }

    #[test]
    fn memory64_lowers() {
        // header + memory section: 1 memory, limits flag 0x04 (memory64), min 1
        let bytes = b"\0asm\x01\0\0\0\x05\x03\x01\x04\x01";
        let ctx = Context::create();
        let module =
            lower_module(&ctx, bytes, &LowerOptions::default()).expect("memory64 module lowers");
        assert!(module.get_function("press_shim_wasm_aot").is_some());
    }
}
