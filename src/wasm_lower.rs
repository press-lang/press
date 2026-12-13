//! Production WASM -> LLVM lowering (plan §4 production lane, §18.2 stages
//! 2-3, §18.3 tier A).
//!
//! Spike reports (`docs/wasm-llvm-spike.md`, `docs/wasm-llvm-spike-2.md`)
//! proved the two hard questions - structured control flow and the memory
//! model - under inkwell 0.11 / LLVM 21. This module is the production
//! lowerer those spikes approved. It consumes a validated `.wasm` module
//! (`wasmparser`, stage 2 of §18.2) and emits an inkwell `Module` (stage 3)
//! that speaks the frozen shim ABI (`src/press_shim.h` == `src/abi.rs`)
//! through one exported getter, exactly like every Rust shim crate:
//! everything except the getter is `hidden`, trap conditions become
//! `TAG_ERROR` values, and the wasmtime shim stays the default `wasm`
//! backend and correctness oracle (§4 acceptance: adopt `wasm-aot` only
//! where the differential tests and the crossing row agree).
//!
//! Lane scope (v1, named errors - never silent miscompilation):
//! - types i32/i64/f32/f64 (+ funcref tables), one i32 index memory,
//!   multi-value, sign-extension, saturating truncation, bulk memory,
//!   reference-types funcref tables, extended const;
//! - rejected at validate time (`stage: "validate"`): SIMD, relaxed SIMD,
//!   threads/shared memory, tail calls, multi-memory, exceptions,
//!   memory64, GC/function-references/component model, wide arithmetic;
//! - imports: a WASI p1 subset implemented in-module (`fd_write`,
//!   `fd_read`, `proc_exit`, `clock_time_get`, `random_get`,
//!   `sched_yield`, `args_*`, `environ_*`) gated by §21.1 capabilities
//!   (`wasi:<name>`, denied -> `stage: "capability"`); any other function
//!   import is declared external for the embedder to link;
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
use inkwell::types::{BasicType, BasicTypeEnum};
use inkwell::values::{
    BasicValue, BasicValueEnum, FunctionValue, GlobalValue, IntValue, PhiValue, PointerValue,
};
use inkwell::{FloatPredicate, IntPredicate, OptimizationLevel};
use std::collections::HashMap;
use std::fmt;

pub const LOWERING_VERSION: &str = "1";

const PAGE: u64 = 65536;

#[derive(Debug, Clone)]
pub struct LowerError {
    /// `validate` | `lower` | `capability` (plan §21.1 / §18.2).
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
    fn capability(message: impl Into<String>) -> Self {
        Self {
            stage: "capability",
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
    /// §21.1 capabilities granted to this guest (e.g. `wasi:fd_write`).
    pub capabilities: Vec<String>,
    /// Descriptor `language` string for the press_shim table.
    pub language: String,
    pub module_name: String,
    /// Symbol namespace for every lowered symbol except the getter.
    pub symbol_prefix: String,
    /// The one exported getter symbol.
    pub getter: String,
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
        }
    }
}

/// §21.1 grant check, mirroring `LanguageDef::grants` (§18.2: one decision
/// point semantics). Kept as a free function so the lowerer can be driven
/// from the registry or standalone in tests.
pub fn grants(capabilities: &[String], capability: &str) -> bool {
    capabilities.iter().any(|c| {
        c == capability
            || c.strip_suffix(":*")
                .is_some_and(|p| capability.starts_with(p))
    })
}

/// Feature set the lane validates against (§18.2 stage 2): the proposal
/// list above, everything else off with a named validate error.
fn lane_features() -> wasmparser::WasmFeatures {
    use wasmparser::WasmFeatures as F;
    let mut f = F::default();
    // GC_TYPES stays enabled: rec-group encodings of plain function
    // types are emitted by modern toolchains. GC *operations* (the GC
    // bit) and struct/array types are still rejected (lower stage).
    f.remove(
        F::SIMD
            | F::RELAXED_SIMD
            | F::THREADS
            | F::SHARED_EVERYTHING_THREADS
            | F::TAIL_CALL
            | F::MULTI_MEMORY
            | F::EXCEPTIONS
            | F::MEMORY64
            | F::GC
            | F::FUNCTION_REFERENCES
            | F::COMPONENT_MODEL
            | F::MEMORY_CONTROL
            | F::CUSTOM_PAGE_SIZES
            | F::LEGACY_EXCEPTIONS
            | F::STACK_SWITCHING
            | F::WIDE_ARITHMETIC
            | F::CUSTOM_DESCRIPTORS,
    );
    f
}

fn dbg_stage(msg: &str) {
    if std::env::var_os("PRESS_WASM_LOWER_DEBUG").is_some() {
        eprintln!("[wasm_lower] {msg}");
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
    FuncRef,
    /// v128 / externref / typed-ref: present in the type grammar, rejected
    /// here because the lane feature set disables their proposals (SIMD,
    /// GC/function-references). The validate stage fires first; this arm
    /// keeps the lowerer total if options ever widen.
    Unsupported,
}

fn val_ty_of(t: wasmparser::ValType) -> WTy {
    use wasmparser::{AbstractHeapType, HeapType, RefType, ValType};
    match t {
        ValType::I32 => WTy::I32,
        ValType::I64 => WTy::I64,
        ValType::F32 => WTy::F32,
        ValType::F64 => WTy::F64,
        ValType::V128 => WTy::Unsupported,
        ValType::Ref(rt) => match rt.heap_type() {
            HeapType::Abstract {
                ty: AbstractHeapType::Func,
                ..
            } => WTy::FuncRef,
            _ => WTy::Unsupported,
        },
    }
}

#[derive(Debug, Clone)]
struct FuncSig {
    params: Vec<WTy>,
    results: Vec<WTy>,
}

impl FuncSig {
    fn llvm_types<'ctx>(&self, ctx: &'ctx Context, out: &mut Vec<BasicTypeEnum<'ctx>>) {
        for p in &self.params {
            out.push(llvm_ty(ctx, *p));
        }
    }
}

#[derive(Debug, Clone)]
enum ConstVal {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
    FuncRef(Option<u32>),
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
    init: ConstVal,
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
    active_offset: Option<i32>,
    data: &'a [u8],
}

struct ModuleInfo<'a> {
    types: Vec<FuncSig>,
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
            Operator::RefFunc { function_index } => {
                stack.push(ConstVal::FuncRef(Some(function_index)))
            }
            Operator::RefNull { hty } => match hty {
                HeapType::FUNC => stack.push(ConstVal::FuncRef(None)),
                _ => return type_err("lower", "const ref.null of a non-funcref heap type"),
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

fn const_i32(v: &ConstVal) -> LResult<i32> {
    match v {
        ConstVal::I32(x) => Ok(*x),
        _ => type_err("validate", "expected an i32 constant"),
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
                for group in reader {
                    let group = group.map_err(|e| LowerError::validate(format!("{e}")))?;
                    for sub in group.types() {
                        match &sub.composite_type.inner {
                            CompositeInnerType::Func(f) => info.types.push(FuncSig {
                                params: f.params().iter().copied().map(val_ty_of).collect(),
                                results: f.results().iter().copied().map(val_ty_of).collect(),
                            }),
                            _ => {
                                return type_err(
                                    "validate",
                                    "non-function type in the type section (GC/array/struct types are unsupported in the wasm-aot lane)",
                                )
                            }
                        }
                    }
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
                    let init_val = match val_ty_of(wasmparser::ValType::Ref(table.ty.element_type))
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
                    if mem.memory64 {
                        return type_err(
                            "validate",
                            "memory64 is unsupported in the wasm-aot lane",
                        );
                    }
                    if mem.shared {
                        return type_err(
                            "validate",
                            "shared memory is unsupported in the wasm-aot lane",
                        );
                    }
                    info.memories.push(mem);
                }
            }
            Payload::GlobalSection(reader) => {
                for g in reader {
                    let g = g.map_err(|e| LowerError::validate(format!("{e}")))?;
                    if g.ty.shared {
                        return type_err(
                            "validate",
                            "shared globals are unsupported in the wasm-aot lane",
                        );
                    }
                    let ty = val_ty_of(g.ty.content_type);
                    if ty == WTy::Unsupported {
                        return type_err("validate", "global of unsupported type (v128/externref/typed-ref) in the wasm-aot lane");
                    }
                    info.globals.push(GlobalInfo {
                        ty,
                        mutable: g.ty.mutable,
                        init: eval_const(&g.init_expr)?,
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
                    let active_offset = match &d.kind {
                        wasmparser::DataKind::Passive => None,
                        wasmparser::DataKind::Active {
                            memory_index,
                            offset_expr,
                        } => {
                            if *memory_index != 0 {
                                return type_err(
                                    "validate",
                                    "multi-memory is unsupported in the wasm-aot lane",
                                );
                            }
                            Some(const_i32(&eval_const(offset_expr)?)?)
                        }
                    };
                    info.datas.push(DataSeg {
                        active_offset,
                        data: d.data,
                    });
                }
            }
            Payload::CodeSectionEntry(body) => info.bodies.push(body),
            Payload::End(_) => break,
            Payload::TagSection(_) => {
                return type_err(
                    "validate",
                    "exception tags are unsupported in the wasm-aot lane",
                )
            }
            _ => {}
        }
    }
    if info.memories.len() > 1 {
        return type_err(
            "validate",
            "multi-memory is unsupported in the wasm-aot lane",
        );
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
        // funcref is represented as an i32 func index (-1 = null): stack
        // values stay plain scalars, tables store index+sig+ptr per entry.
        WTy::FuncRef | WTy::Unsupported => ctx.i32_type().into(),
    }
}

fn zero_val<'ctx>(ctx: &'ctx Context, t: WTy) -> BasicValueEnum<'ctx> {
    match t {
        WTy::I32 | WTy::FuncRef | WTy::Unsupported => ctx.i32_type().const_int(0, false).into(),
        WTy::I64 => ctx.i64_type().const_int(0, false).into(),
        WTy::F32 => ctx.f32_type().const_float(0.0).into(),
        WTy::F64 => ctx.f64_type().const_float(0.0).into(),
    }
}

fn as_int<'ctx>(v: BasicValueEnum<'ctx>) -> IntValue<'ctx> {
    v.into_int_value()
}
fn as_float<'ctx>(v: BasicValueEnum<'ctx>) -> inkwell::values::FloatValue<'ctx> {
    v.into_float_value()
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
];

/// WASI p1 subset implemented in-module (plan §18.2), each gated by the
/// `wasi:<name>` capability (§21.1). Anything else in wasi_snapshot_preview1
/// is unsupported in this lane version.
const WASI_SUBSET: &[&str] = &[
    "fd_write",
    "fd_read",
    "proc_exit",
    "clock_time_get",
    "random_get",
    "sched_yield",
    "args_get",
    "args_sizes_get",
    "environ_get",
    "environ_sizes_get",
];

fn is_wasi_module(m: &str) -> bool {
    m == "wasi_snapshot_preview1" || m == "wasi_unstable"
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
fn sig_ids(types: &[FuncSig]) -> Vec<u32> {
    let mut seen: Vec<&FuncSig> = Vec::new();
    let mut out = Vec::with_capacity(types.len());
    for t in types {
        let id = match seen
            .iter()
            .position(|s| s.params == t.params && s.results == t.results)
        {
            Some(i) => i as u32,
            None => {
                seen.push(t);
                (seen.len() - 1) as u32
            }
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
    mem_base: Option<GlobalValue<'ctx>>,
    mem_pages: Option<GlobalValue<'ctx>>,
    mem_initial: u64,
    mem_maximum: Option<u64>,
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
    cached_mem_grow: Option<FunctionValue<'ctx>>,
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
    fn float_suffix(&self, t: WTy) -> &'static str {
        match t {
            WTy::F32 => ".f32",
            WTy::F64 => ".f64",
            WTy::I32 => ".i32",
            WTy::I64 => ".i64",
            _ => ".i32",
        }
    }
    fn sig_of(&self, type_idx: u32) -> LResult<&FuncSig> {
        self.info
            .types
            .get(type_idx as usize)
            .ok_or_else(|| LowerError::validate(format!("type index {type_idx} out of range")))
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
            "memcpy" | "memmove" => self.i8pt().fn_type(&[i8p, i8p, i64t], false),
            "memset" => self.i8pt().fn_type(&[i8p, i32t, i64t], false),
            "write" | "read" => self.i64t().fn_type(&[i32t, i8p, i64t], false),
            "getrandom" => self.i64t().fn_type(&[i8p, i64t, i32t], false),
            "clock_gettime" => self.i32t().fn_type(&[i32t, i8p], false),
            "exit" => self.ctx.void_type().fn_type(&[i32t], false),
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
            if is_wasi && !WASI_SUBSET.contains(&imp.name.as_str()) {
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
            if is_wasi && !grants(&self.opts.capabilities, &format!("wasi:{}", imp.name)) {
                return type_err(
                    "capability",
                    format!(
                        "guest import {}.{} requires capability `wasi:{}` (stage: capability)",
                        imp.module, imp.name, imp.name
                    ),
                );
            }
            let raw = if is_wasi {
                self.hidden_fn(&raw_name, fty)
            } else {
                // External declaration: the embedder links this symbol.
                self.module.add_function(&raw_name, fty, None)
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
            let gv = self.hidden_global(
                llvm_ty(self.ctx, g.ty),
                &format!("{}${}", p, format!("global{i}")),
            );
            self.global_values.push(gv);
        }
        // --- memory state ---
        if !self.info.memories.is_empty() {
            self.mem_initial = self.info.memories[0].initial;
            self.mem_maximum = self.info.memories[0].maximum;
            self.mem_base =
                Some(self.hidden_global(self.i8pt().into(), &format!("{}$mem_base", p)));
            self.mem_pages =
                Some(self.hidden_global(self.i32t().into(), &format!("{}$mem_pages", p)));
        }
        // --- table state ---
        for (i, t) in self.info.tables.iter().enumerate() {
            let cap = t.maximum.unwrap_or(t.initial) as i32;
            let ptr = self.hidden_global(self.i8pt().into(), &format!("{}$table{}_ptr", p, i));
            let size = self.hidden_global(self.i32t().into(), &format!("{}$table{}_size", p, i));
            let caps = self.hidden_global(self.i32t().into(), &format!("{}$table{}_cap", p, i));
            self.table_ptrs.push(ptr);
            self.table_sizes.push(size);
            self.table_caps.push(caps);
            let _ = cap;
        }
        // --- func index tables (populated by the init function) ---
        let nfuncs = self.func_values.len() as u32;
        let fptrs_ty = self.i8pt().array_type(nfuncs.max(1));
        self.func_ptrs = Some(self.hidden_global(fptrs_ty.into(), &format!("{}$func_ptrs", p)));
        let fsigs_ty = self.i32t().array_type(nfuncs.max(1));
        self.func_sigs = Some(self.hidden_global(fsigs_ty.into(), &format!("{}$func_sigs", p)));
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
                self.hidden_global(self.i8t().into(), &format!("{}$elem{}_dropped", p, i));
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
                self.hidden_global(self.i8t().into(), &format!("{}$data{}_dropped", p, i));
            self.data_globals.push(g);
            self.data_dropped.push(dropped);
        }
        self.init_done = self.hidden_global(self.i8t().into(), &format!("{}$init_done", p));
        self.init_status = self.hidden_global(self.i32t().into(), &format!("{}$init_status", p));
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
    fn mem_grow(&mut self) -> LResult<FunctionValue<'ctx>> {
        if let Some(f) = self.cached_mem_grow {
            return Ok(f);
        }
        let f = self.create_mem_grow_fn()?;
        self.cached_mem_grow = Some(f);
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

    fn create_mem_grow_fn(&mut self) -> LResult<FunctionValue<'ctx>> {
        let name = format!("{}$mem_grow", self.prefix());
        let ty = self.i32t().fn_type(&[self.i32t().into()], false);
        let f = self.hidden_fn(&name, ty);
        let entry = self.ctx.append_basic_block(f, "entry");
        let fail = self.ctx.append_basic_block(f, "fail");
        let check_max = self.ctx.append_basic_block(f, "check_max");
        let do_grow = self.ctx.append_basic_block(f, "do_grow");
        let done = self.ctx.append_basic_block(f, "done");
        let exit = self.ctx.append_basic_block(f, "exit");
        self.builder.position_at_end(exit);
        let phi = self.builder.build_phi(self.i32t(), "result")?;
        self.builder.position_at_end(entry);
        let delta = f.get_params()[0].into_int_value();
        let pages_g = self.mem_pages.expect("mem_grow with memory");
        let base_g = self.mem_base.expect("mem_grow with memory");
        let old = self.load_global_i32(pages_g)?;
        let old64 = self
            .builder
            .build_int_z_extend_or_bit_cast(old, self.i64t(), "old64")?;
        let delta64 = self
            .builder
            .build_int_z_extend_or_bit_cast(delta, self.i64t(), "d64")?;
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
        phi.add_incoming(&[(&self.i32t().const_int(u32::MAX as u64, false), fail)]);
        self.builder.build_unconditional_branch(exit)?;
        self.builder.position_at_end(check_max);
        let max_pages = self.mem_maximum.unwrap_or(65536) as u64;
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
        // `done` has preds entry (dz) and do_grow; phi incoming for the
        // do_grow edge carries `old` too (success returns old count).
        let new32 = self
            .builder
            .build_int_truncate(new64, self.i32t(), "new32")?;
        self.builder
            .build_store(pages_g.as_pointer_value(), new32)?;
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
            (ConstVal::FuncRef(Some(f)), WTy::FuncRef) => {
                self.i32t().const_int(*f as u64, false).into()
            }
            (ConstVal::FuncRef(None), WTy::FuncRef) => {
                self.i32t().const_int(u32::MAX as u64, false).into()
            }
            _ => {
                return type_err(
                    "validate",
                    "constant value does not match the declared type",
                )
            }
        })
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
        let mut cur = entry;
        let mut n = 0usize;
        macro_rules! next_bb {
            () => {{
                n += 1;
                self.ctx.append_basic_block(f, &format!("init{n}"))
            }};
        }
        self.builder.position_at_end(entry);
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
        // 1. memory reservation + commit
        if !self.info.memories.is_empty() {
            let reserve = self.mem_maximum.map(|m| m * PAGE).unwrap_or(1u64 << 32);
            let mmap = self.libc("mmap")?;
            let base = self.call_ptr(
                mmap,
                &[
                    self.i8pt().const_null().into(),
                    self.i64t().const_int(reserve, false).into(),
                    self.i32t().const_int(0, false).into(), // PROT_NONE
                    self.i32t().const_int(0x22, false).into(), // MAP_PRIVATE|MAP_ANONYMOUS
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
            if self.mem_initial > 0 {
                let mprotect = self.libc("mprotect")?;
                let rc = self.call_i32(
                    mprotect,
                    &[
                        base.into(),
                        self.i64t().const_int(self.mem_initial * PAGE, false).into(),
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
            self.store_global(self.mem_base.unwrap(), base.into())?;
            self.store_global(
                self.mem_pages.unwrap(),
                self.i32t().const_int(self.mem_initial, false).into(),
            )?;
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
        for (i, g) in self.info.globals.iter().enumerate() {
            let v = self.const_value(&g.init, g.ty)?;
            let gv = self.global_values[i];
            self.builder.build_store(gv.as_pointer_value(), v)?;
        }
        // 5. active element segments
        if !self.info.elems.is_empty() {
            let init_fn_seg = self.table_init()?;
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
                    let limit = match self.mem_pages {
                        Some(pg) => {
                            let pages = self.load_global_i32(pg)?;
                            let p64 = self.builder.build_int_z_extend_or_bit_cast(
                                pages,
                                self.i64t(),
                                "pages64",
                            )?;
                            self.builder.build_int_mul(
                                p64,
                                self.i64t().const_int(PAGE, false),
                                "limit",
                            )?
                        }
                        None => self.i64t().const_int(0, false),
                    };
                    let off64 = self.i64t().const_int(offset as u32 as u64, false);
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
                        let base = match self.mem_base {
                            Some(g) => self.load_global_ptr(g)?,
                            None => self.i8pt().const_null(),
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
    fn mem_base_val(&self) -> LResult<BasicValueEnum<'ctx>> {
        match self.mem_base {
            Some(g) => Ok(self.load_global_ptr(g)?.into()),
            None => Ok(self.i8pt().const_null().into()),
        }
    }
    fn mem_limit_i64(&self) -> LResult<IntValue<'ctx>> {
        match self.mem_pages {
            Some(pg) => {
                let pages = self.load_global_i32(pg)?;
                let p64 =
                    self.builder
                        .build_int_z_extend_or_bit_cast(pages, self.i64t(), "mlim_p")?;
                Ok(self
                    .builder
                    .build_int_mul(p64, self.i64t().const_int(PAGE, false), "mlim")?)
            }
            None => Ok(self.i64t().const_int(0, false)),
        }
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
    fn load_guest_i32(&self, ptr: IntValue<'ctx>) -> LResult<IntValue<'ctx>> {
        let p64 = self
            .builder
            .build_int_z_extend_or_bit_cast(ptr, self.i64t(), "gl_p")?;
        let gp = self.guest_gep(p64)?;
        Ok(self
            .builder
            .build_load(self.i32t(), gp, "gl32")?
            .into_int_value())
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
        let expect: (&[WTy], &[WTy]) = match name {
            "fd_write" | "fd_read" => (&[WTy::I32, WTy::I32, WTy::I32, WTy::I32], &[WTy::I32]),
            "proc_exit" => (&[WTy::I32], &[]),
            "clock_time_get" => (&[WTy::I32, WTy::I64, WTy::I32], &[WTy::I32]),
            "random_get" => (&[WTy::I32, WTy::I32], &[WTy::I32]),
            "sched_yield" => (&[], &[WTy::I32]),
            "args_get" | "environ_get" => (&[WTy::I32, WTy::I32], &[WTy::I32]),
            "args_sizes_get" | "environ_sizes_get" => (&[WTy::I32, WTy::I32], &[WTy::I32]),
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
                _ => unreachable!("checked by check_wasi_sig"),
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
        let p = f.get_params();
        let buf = p[0].into_int_value();
        let len = p[1].into_int_value();
        let ok = self.range_ok(buf, len)?;
        self.builder.build_conditional_branch(ok, header, fault)?;
        self.builder.position_at_end(fault);
        self.builder
            .build_return(Some(&self.i32t().const_int(21, false)))?;
        let off_cell = self.builder.build_alloca(self.i64t(), "off")?;
        self.builder
            .build_store(off_cell, self.i64t().const_int(0, false))?;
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
}

struct Frame<'ctx> {
    kind: FrameKind,
    params: Vec<WTy>,
    results: Vec<WTy>,
    base: usize,
    label_block: BasicBlock<'ctx>,
    label_phis: Vec<PhiValue<'ctx>>,
    label_edges: Vec<(Vec<BasicValueEnum<'ctx>>, BasicBlock<'ctx>)>,
    header_block: BasicBlock<'ctx>,
    else_block: Option<BasicBlock<'ctx>>,
    entry_block: BasicBlock<'ctx>,
    start_values: Vec<BasicValueEnum<'ctx>>,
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
    sig: FuncSig,
    stack: Vec<BasicValueEnum<'ctx>>,
    frames: Vec<Frame<'ctx>>,
    locals: Vec<PointerValue<'ctx>>,
    locals_tys: Vec<WTy>,
    trap_ptr: PointerValue<'ctx>,
    results_ptr: PointerValue<'ctx>,
    exit_bb: BasicBlock<'ctx>,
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
            BlockType::Type(t) => Ok((Vec::new(), vec![val_ty_of(t)])),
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
                    header_block: header,
                    else_block: None,
                    entry_block: pred,
                    start_values,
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
                    header_block: header,
                    else_block: None,
                    entry_block: pred,
                    start_values,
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
            header_block: then_bb,
            else_block: Some(else_bb),
            entry_block: pred,
            start_values,
        });
        for v in then_vals {
            st.stack.push(v);
        }
        Ok(())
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
        self.pos(st, else_bb);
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
        let (label_block, arity_tys, base) = {
            let fr = &st.frames[tf];
            (fr.label_block, fr.label_tys().to_vec(), fr.base)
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
                st.stack.truncate(base);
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
            FrameKind::Block | FrameKind::Else | FrameKind::If => {
                let mut edges = frame.label_edges.clone();
                if !dead_at_close {
                    let pred = self.ensure_block(st);
                    let vals = self.pop_n(st, &frame.results);
                    edges.push((vals, pred));
                    self.builder.build_unconditional_branch(frame.label_block)?;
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
    fn check_memarg(&self, memarg: &wasmparser::MemArg) -> LResult<u64> {
        match memarg.target {
            wasmparser::MemArgTarget::Memory(0) => Ok(memarg.offset),
            _ => type_err(
                "lower",
                "non-zero memory index in memarg (multi-memory unsupported)",
            ),
        }
    }
    /// Effective pointer for an access, with bounds trap branch when on.
    fn mem_ptr(
        &mut self,
        st: &mut FnState<'ctx>,
        addr: IntValue<'ctx>,
        offset: u64,
        width: u64,
    ) -> LResult<PointerValue<'ctx>> {
        let base_g = self
            .mem_base
            .ok_or_else(|| LowerError::validate("memory access in a module with no memory"))?;
        let addr64 = self
            .builder
            .build_int_z_extend_or_bit_cast(addr, self.i64t(), "addr64")?;
        let eff =
            self.builder
                .build_int_add(addr64, self.i64t().const_int(offset, false), "eff")?;
        if self.opts.bounds_check {
            let pages = self.load_global_i32(self.mem_pages.unwrap())?;
            let p64 = self
                .builder
                .build_int_z_extend_or_bit_cast(pages, self.i64t(), "mp64")?;
            let limit =
                self.builder
                    .build_int_mul(p64, self.i64t().const_int(PAGE, false), "limit")?;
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
    fn do_load(
        &mut self,
        st: &mut FnState<'ctx>,
        memarg: &wasmparser::MemArg,
        result_ty: WTy,
        load_ty: BasicTypeEnum<'ctx>,
        bytes: u64,
        extend_signed: Option<bool>,
    ) -> LResult<()> {
        let offset = self.check_memarg(memarg)?;
        let addr = as_int(self.pop_ty(st, WTy::I32));
        let ptr = self.mem_ptr(st, addr, offset, bytes)?;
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
        let offset = self.check_memarg(memarg)?;
        let v = self.pop_ty(st, val_ty);
        let addr = as_int(self.pop_ty(st, WTy::I32));
        let ptr = self.mem_ptr(st, addr, offset, bytes)?;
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
        let s64 = self
            .builder
            .build_int_z_extend_or_bit_cast(start, self.i64t(), "rc_s")?;
        let l64 = self
            .builder
            .build_int_z_extend_or_bit_cast(len, self.i64t(), "rc_l")?;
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
                    format!("function {funcidx} uses an unsupported type (v128/externref)"),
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
                    let wt = val_ty_of(ty);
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
                sig: sig.clone(),
                stack: Vec::new(),
                frames: vec![Frame {
                    kind: FrameKind::Func,
                    params: Vec::new(),
                    results: sig.results.clone(),
                    base: 0,
                    label_block: exit_bb,
                    label_phis: exit_phis,
                    label_edges: Vec::new(),
                    header_block: entry,
                    else_block: None,
                    entry_block: entry,
                    start_values: Vec::new(),
                }],
                locals,
                locals_tys,
                trap_ptr,
                results_ptr,
                exit_bb,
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
            Op::CallIndirect {
                type_index,
                table_index,
            } => self.do_call_indirect(st, type_index, table_index),
            Op::RefNull { hty } => {
                if hty != wasmparser::HeapType::FUNC {
                    return type_err("lower", "ref.null of a non-funcref heap type");
                }
                self.push(st, self.i32t().const_int(u32::MAX as u64, false).into());
                Ok(())
            }
            Op::RefIsNull => {
                let v = as_int(self.pop_ty(st, WTy::FuncRef));
                let is_null = self.builder.build_int_compare(
                    IntPredicate::EQ,
                    v,
                    self.i32t().const_int(u32::MAX as u64, false),
                    "refnull",
                )?;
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
            Op::MemorySize { mem } => {
                if mem != 0 {
                    return type_err(
                        "validate",
                        "multi-memory is unsupported in the wasm-aot lane",
                    );
                }
                let v = self.load_global_i32(
                    self.mem_pages
                        .ok_or_else(|| LowerError::validate("memory.size with no memory"))?,
                )?;
                self.push(st, v.into());
                Ok(())
            }
            Op::MemoryGrow { mem } => {
                if mem != 0 {
                    return type_err(
                        "validate",
                        "multi-memory is unsupported in the wasm-aot lane",
                    );
                }
                let delta = as_int(self.pop_ty(st, WTy::I32));
                let f = self.mem_grow()?;
                let old = self.call_i32(f, &[delta.into()], "mem_grow")?;
                self.push(st, old.into());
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
        if mem != 0 {
            return type_err(
                "validate",
                "multi-memory is unsupported in the wasm-aot lane",
            );
        }
        let n = as_int(self.pop_ty(st, WTy::I32));
        let src = as_int(self.pop_ty(st, WTy::I32));
        let dst = as_int(self.pop_ty(st, WTy::I32));
        let seglen = self.data_seg_len(st, data_index as usize)?;
        let sl64 = self
            .builder
            .build_int_z_extend_or_bit_cast(seglen, self.i64t(), "dsl")?;
        self.range_check_i64(st, src, n, sl64, TRAP_OOB)?;
        let limit = self.mem_limit_i64()?;
        self.range_check_i64(st, dst, n, limit, TRAP_OOB)?;
        let base = self.load_global_ptr(
            self.mem_base
                .ok_or_else(|| LowerError::validate("memory.init with no memory"))?,
        )?;
        let dst64 = self
            .builder
            .build_int_z_extend_or_bit_cast(dst, self.i64t(), "mdst")?;
        let dstp = unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[dst64.into()], "mi_dst")
        }?;
        let src64 = self
            .builder
            .build_int_z_extend_or_bit_cast(src, self.i64t(), "msrc")?;
        let segp = unsafe {
            self.builder.build_gep(
                self.i8t(),
                self.data_globals[data_index as usize].as_pointer_value(),
                &[src64.into()],
                "mi_src",
            )
        }?;
        let n64 = self
            .builder
            .build_int_z_extend_or_bit_cast(n, self.i64t(), "mn")?;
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
        if dst_mem != 0 || src_mem != 0 {
            return type_err(
                "validate",
                "multi-memory is unsupported in the wasm-aot lane",
            );
        }
        let n = as_int(self.pop_ty(st, WTy::I32));
        let src = as_int(self.pop_ty(st, WTy::I32));
        let dst = as_int(self.pop_ty(st, WTy::I32));
        let limit = self.mem_limit_i64()?;
        self.range_check_i64(st, dst, n, limit, TRAP_OOB)?;
        let limit2 = self.mem_limit_i64()?;
        self.range_check_i64(st, src, n, limit2, TRAP_OOB)?;
        let base = self.load_global_ptr(
            self.mem_base
                .ok_or_else(|| LowerError::validate("memory.copy with no memory"))?,
        )?;
        let dst64 = self
            .builder
            .build_int_z_extend_or_bit_cast(dst, self.i64t(), "cdst")?;
        let dstp = unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[dst64.into()], "mc_dst")
        }?;
        let src64 = self
            .builder
            .build_int_z_extend_or_bit_cast(src, self.i64t(), "csrc")?;
        let srcp = unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[src64.into()], "mc_src")
        }?;
        let n64 = self
            .builder
            .build_int_z_extend_or_bit_cast(n, self.i64t(), "cn")?;
        let mv = self.libc("memmove")?;
        self.call_ptr(mv, &[dstp.into(), srcp.into(), n64.into()], "mem_copy")?;
        Ok(())
    }
    fn do_memory_fill(&mut self, st: &mut FnState<'ctx>, mem: u32) -> LResult<()> {
        if mem != 0 {
            return type_err(
                "validate",
                "multi-memory is unsupported in the wasm-aot lane",
            );
        }
        let n = as_int(self.pop_ty(st, WTy::I32));
        let val = as_int(self.pop_ty(st, WTy::I32));
        let dst = as_int(self.pop_ty(st, WTy::I32));
        let limit = self.mem_limit_i64()?;
        self.range_check_i64(st, dst, n, limit, TRAP_OOB)?;
        let base = self.load_global_ptr(
            self.mem_base
                .ok_or_else(|| LowerError::validate("memory.fill with no memory"))?,
        )?;
        let dst64 = self
            .builder
            .build_int_z_extend_or_bit_cast(dst, self.i64t(), "fdst")?;
        let dstp = unsafe {
            self.builder
                .build_gep(self.i8t(), base, &[dst64.into()], "mf_dst")
        }?;
        let n64 = self
            .builder
            .build_int_z_extend_or_bit_cast(n, self.i64t(), "fn")?;
        let ms = self.libc("memset")?;
        self.call_ptr(ms, &[dstp.into(), val.into(), n64.into()], "mem_fill")?;
        Ok(())
    }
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
            Op::I64Rotl => self.op_int_bin(st, IntBin::Rotl),
            Op::I64Rotr => self.op_int_bin(st, IntBin::Rotr),
            // ---- floats ----
            Op::F32Eq => self.op_float_cmp(st, FloatPredicate::OEQ),
            Op::F32Ne => self.op_float_cmp(st, FloatPredicate::ONE),
            Op::F32Lt => self.op_float_cmp(st, FloatPredicate::OLT),
            Op::F32Gt => self.op_float_cmp(st, FloatPredicate::OGT),
            Op::F32Le => self.op_float_cmp(st, FloatPredicate::OLE),
            Op::F32Ge => self.op_float_cmp(st, FloatPredicate::OGE),
            Op::F64Eq => self.op_float_cmp(st, FloatPredicate::OEQ),
            Op::F64Ne => self.op_float_cmp(st, FloatPredicate::ONE),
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
            other => type_err(
                "lower",
                format!("unsupported operator in the wasm-aot lane: {other:?}"),
            ),
        }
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
        let unsupported = sig.params.iter().any(|t| *t == WTy::Unsupported)
            || sig.results.iter().any(|t| *t == WTy::Unsupported)
            || sig.results.len() > 1;
        if unsupported {
            let msg = self.builder.build_global_string_ptr(
                "wasm-aot export signature is not callable through the press ABI (multi-result or v128/externref)\0",
                &format!("{}_stub_msg", sanitize(export_name)),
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
            &format!("{}_inst_msg", sanitize(export_name)),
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
            &format!("{}_arity_msg", sanitize(export_name)),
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
                WTy::I32 | WTy::FuncRef => self
                    .builder
                    .build_int_truncate(raw, self.i32t(), "arg32")?
                    .into(),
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
                WTy::Unsupported => unreachable!("stubbed above"),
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
                &format!("{}_trap{}", sanitize(export_name), TRAP_MESSAGES[0].0),
            )?;
            g.as_pointer_value().into()
        };
        for (code, text) in TRAP_MESSAGES.iter().skip(1) {
            let g = self.builder.build_global_string_ptr(
                text,
                &format!("{}_trap{}", sanitize(export_name), code),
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
                    WTy::Unsupported => unreachable!("stubbed above"),
                }
            }
            _ => unreachable!("stubbed above"),
        };
        self.store_out(out_ptr, out_val)?;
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

/// Validate `bytes` against the lane feature set (plan §18.2 stage 2).
/// Exposed for the §21.5 fuzz gate so generated modules can be classified
/// before lowering is attempted.
pub fn validate_lane(bytes: &[u8]) -> LResult<()> {
    wasmparser::Validator::new_with_features(lane_features())
        .validate_all(bytes)
        .map_err(|e| LowerError::validate(format!("{e}")))?;
    Ok(())
}

/// Lower a validated wasm module to an inkwell module speaking the press
/// shim ABI (plan §4). Stage errors name their stage: `validate` (bad
/// module / out-of-lane proposal), `capability` (§21.1 denied guest
/// import), `lower` (unsupported construct in the lane).
pub fn lower_module<'ctx>(
    ctx: &'ctx Context,
    bytes: &[u8],
    opts: &LowerOptions,
) -> LResult<Module<'ctx>> {
    validate_lane(bytes)?;
    let info = parse_module(bytes)?;
    let module = ctx.create_module(&opts.module_name);
    let builder = ctx.create_builder();
    // Placeholders replaced by setup() with the real hidden globals.
    let init_done_ph = {
        let g = module.add_global(ctx.i8_type(), None, "init_done_placeholder");
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
        g
    };
    let init_status_ph = {
        let g = module.add_global(ctx.i32_type(), None, "init_status_placeholder");
        g.set_visibility(inkwell::GlobalVisibility::Hidden);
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
        mem_base: None,
        mem_pages: None,
        mem_initial: 0,
        mem_maximum: None,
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
        cached_mem_grow: None,
    };
    dbg_stage("setup");
    lo.setup()?;
    dbg_stage("setup done");
    // Pre-generate helpers before any body emission repositions the builder.
    if !lo.info.tables.is_empty() {
        lo.table_fill()?;
        lo.table_init()?;
        lo.table_grow()?;
    }
    if !lo.info.memories.is_empty() {
        lo.mem_grow()?;
    }
    dbg_stage("wasi");
    lo.gen_wasi()?;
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
    fn grants_match_ecosystem_semantics() {
        assert!(!grants(&[], "wasi:fd_write"));
        assert!(grants(&["wasi:fd_write".into()], "wasi:fd_write"));
        assert!(grants(&["wasi:*".into()], "wasi:fd_write"));
        assert!(!grants(&["wasi:*".into()], "fs:read:/tmp"));
        assert!(grants(&["fs:*".into()], "fs:read:/tmp"));
    }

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
    fn memory64_is_rejected_at_validate_stage() {
        // header + memory section: 1 memory, limits flag 0x04 (memory64), min 1
        let bytes = b"\0asm\x01\0\0\0\x05\x03\x01\x04\x01";
        let ctx = Context::create();
        let err = lower_module(&ctx, bytes, &LowerOptions::default()).unwrap_err();
        assert_eq!(err.stage, "validate", "got: {err}");
    }
}
