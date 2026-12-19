//! Shared runtime object for the WASM lane (docs/wasm-every-language-plan.md
//! stage 4). One object per executable provides static host-import symbols
//! that lowered modules can bind to; it contains no language runtime, only
//! tiny libc wrappers and no-op init/fini hooks. Emitted in-process with
//! inkwell (no C toolchain), and deterministic for the same version.

use inkwell::context::Context;
use inkwell::values::{BasicMetadataValueEnum, BasicValueEnum};
use inkwell::AddressSpace;
use std::path::Path;

pub const RUNTIME_VERSION: &str = "1";

fn decl_printf<'ctx>(ctx: &'ctx Context, module: &inkwell::module::Module<'ctx>, name: &str) -> inkwell::values::FunctionValue<'ctx> {
    let i8p = ctx.ptr_type(AddressSpace::default());
    let ty = match name {
        "puts" => ctx.i32_type().fn_type(&[i8p.into()], false),
        "malloc" => i8p.fn_type(&[ctx.i64_type().into()], false),
        "free" => ctx.void_type().fn_type(&[i8p.into()], false),
        "abort" => ctx.void_type().fn_type(&[], false),
        "printf" => ctx.i32_type().fn_type(&[i8p.into()], true),
        _ => ctx.void_type().fn_type(&[], false),
    };
    module
        .get_function(name)
        .unwrap_or_else(|| module.add_function(name, ty, None))
}

/// Build the shared runtime module in-process.
pub fn build_runtime_module<'ctx>(ctx: &'ctx Context) -> inkwell::module::Module<'ctx> {
    let module = ctx.create_module("press-wasm-runtime");
    let builder = ctx.create_builder();
    let i32t = ctx.i32_type();
    let i64t = ctx.i64_type();
    let i8p = ctx.ptr_type(AddressSpace::default());

    // press_runtime_init() -> i32 { return 0; }
    let init = module.add_function("press_runtime_init", i32t.fn_type(&[], false), None);
    let bb = ctx.append_basic_block(init, "entry");
    builder.position_at_end(bb);
    let _ = builder.build_return(Some(&i32t.const_int(0, false)));

    // press_runtime_fini() -> void {}
    let fini = module.add_function("press_runtime_fini", ctx.void_type().fn_type(&[], false), None);
    let bb = ctx.append_basic_block(fini, "entry");
    builder.position_at_end(bb);
    let _ = builder.build_return(None);

    // press_rt_put_i64(v: i64) -> i32
    let put_i64 = module.add_function(
        "press_rt_put_i64",
        i32t.fn_type(&[i64t.into()], false),
        None,
    );
    let bb = ctx.append_basic_block(put_i64, "entry");
    builder.position_at_end(bb);
    let fmt_i64 = builder
        .build_global_string_ptr("%lld", "fmt_i64")
        .expect("global string")
        .as_pointer_value();
    let printf = decl_printf(ctx, &module, "printf");
    let arg = put_i64.get_nth_param(0).expect("param");
    let call = builder
        .build_call(
            printf,
            &[
                BasicMetadataValueEnum::PointerValue(fmt_i64),
                BasicMetadataValueEnum::IntValue(arg.into_int_value()),
            ],
            "printf",
        )
        .expect("call");
    let _ = builder.build_return(Some(&call.try_as_basic_value().basic().expect("ret")));

    // press_rt_put_f64(v: f64) -> i32
    let put_f64 = module.add_function(
        "press_rt_put_f64",
        i32t.fn_type(&[ctx.f64_type().into()], false),
        None,
    );
    let bb = ctx.append_basic_block(put_f64, "entry");
    builder.position_at_end(bb);
    let fmt_f64 = builder
        .build_global_string_ptr("%g", "fmt_f64")
        .expect("global string")
        .as_pointer_value();
    let printf2 = decl_printf(ctx, &module, "printf");
    let arg2 = put_f64.get_nth_param(0).expect("param");
    let call2 = builder
        .build_call(
            printf2,
            &[
                BasicMetadataValueEnum::PointerValue(fmt_f64),
                BasicMetadataValueEnum::FloatValue(arg2.into_float_value()),
            ],
            "printf",
        )
        .expect("call");
    let _ = builder.build_return(Some(&call2.try_as_basic_value().basic().expect("ret")));

    // press_rt_puts(s: i8*) -> i32
    let puts_sym = module.add_function("press_rt_puts", i32t.fn_type(&[i8p.into()], false), None);
    let bb = ctx.append_basic_block(puts_sym, "entry");
    builder.position_at_end(bb);
    let puts = decl_printf(ctx, &module, "puts");
    let arg = puts_sym.get_nth_param(0).expect("param");
    let call = builder
        .build_call(puts, &[BasicMetadataValueEnum::PointerValue(arg.into_pointer_value())], "puts")
        .expect("call");
    let _ = builder.build_return(Some(&call.try_as_basic_value().basic().expect("ret")));

    // press_rt_malloc(n: i64) -> i8*
    let m = module.add_function("press_rt_malloc", i8p.fn_type(&[i64t.into()], false), None);
    let bb = ctx.append_basic_block(m, "entry");
    builder.position_at_end(bb);
    let malloc = decl_printf(ctx, &module, "malloc");
    let arg = m.get_nth_param(0).expect("param");
    let call = builder
        .build_call(malloc, &[BasicMetadataValueEnum::IntValue(arg.into_int_value())], "malloc")
        .expect("call");
    let _ = builder.build_return(Some(&call.try_as_basic_value().basic().expect("ret")));

    // press_rt_free(p: i8*) -> void
    let f = module.add_function("press_rt_free", ctx.void_type().fn_type(&[i8p.into()], false), None);
    let bb = ctx.append_basic_block(f, "entry");
    builder.position_at_end(bb);
    let free = decl_printf(ctx, &module, "free");
    let arg = f.get_nth_param(0).expect("param");
    let _ = builder.build_call(free, &[BasicMetadataValueEnum::PointerValue(arg.into_pointer_value())], "free");
    let _ = builder.build_return(None);

    // press_rt_abort() -> void
    let abort = module.add_function(
        "press_rt_abort",
        ctx.void_type().fn_type(&[], false),
        None,
    );
    let bb = ctx.append_basic_block(abort, "entry");
    builder.position_at_end(bb);
    let abort_fn = decl_printf(ctx, &module, "abort");
    let _ = builder.build_call(abort_fn, &[], "abort");
    let _ = builder.build_return(None);

    let _ = BasicValueEnum::IntValue(i32t.const_int(0, false));
    module
}

/// Emit the shared runtime object at `path`.
pub fn emit_runtime_object(path: &Path) -> Result<(), String> {
    let ctx = Context::create();
    let module = build_runtime_module(&ctx);
    crate::emit::write_object(&module, path)
}
