//! Shared runtime object for the WASM lane (docs/wasm-every-language-plan.md
//! stage 4). One object per executable provides static host-import symbols
//! that lowered modules can bind to; it contains no language runtime, only
//! tiny libc wrappers and no-op init/fini hooks. Emitted in-process with
//! inkwell (no C toolchain), and deterministic for the same version.

use inkwell::context::Context;
use inkwell::values::{BasicMetadataValueEnum, BasicValue, BasicValueEnum};
use inkwell::AddressSpace;
use std::path::Path;

pub const RUNTIME_VERSION: &str = "7";

fn decl_printf<'ctx>(ctx: &'ctx Context, module: &inkwell::module::Module<'ctx>, name: &str) -> inkwell::values::FunctionValue<'ctx> {
    let i8p = ctx.ptr_type(AddressSpace::default());
    let ty = match name {
        "puts" => ctx.i32_type().fn_type(&[i8p.into()], false),
        "malloc" => i8p.fn_type(&[ctx.i64_type().into()], false),
        "free" => ctx.void_type().fn_type(&[i8p.into()], false),
        "abort" => ctx.void_type().fn_type(&[], false),
        "printf" => ctx.i32_type().fn_type(&[i8p.into()], true),
        "snprintf" => ctx
            .i32_type()
            .fn_type(&[i8p.into(), ctx.i64_type().into(), i8p.into()], true),
        "strlen" => ctx.i64_type().fn_type(&[i8p.into()], false),
        _ => ctx.void_type().fn_type(&[], false),
    };
    module
        .get_function(name)
        .unwrap_or_else(|| module.add_function(name, ty, None))
}

/// Build the shared runtime module in-process.
pub fn build_runtime_module<'ctx>(ctx: &'ctx Context) -> inkwell::module::Module<'ctx> {
    build_runtime_module_suffix(ctx, "")
}

fn build_runtime_module_suffix<'ctx>(
    ctx: &'ctx Context,
    suffix: &str,
) -> inkwell::module::Module<'ctx> {
    let module = ctx.create_module("press-wasm-runtime");
    let builder = ctx.create_builder();
    let i32t = ctx.i32_type();
    let i64t = ctx.i64_type();
    let i8p = ctx.ptr_type(AddressSpace::default());

    // press_runtime_init() -> i32 { return 0; }
    let init = module.add_function(&format!("press_runtime_init{suffix}"), i32t.fn_type(&[], false), None);
    let bb = ctx.append_basic_block(init, "entry");
    builder.position_at_end(bb);
    let _ = builder.build_return(Some(&i32t.const_int(0, false)));

    // press_runtime_fini() -> void {}
    let fini = module.add_function(&format!("press_runtime_fini{suffix}"), ctx.void_type().fn_type(&[], false), None);
    let bb = ctx.append_basic_block(fini, "entry");
    builder.position_at_end(bb);
    let _ = builder.build_return(None);

    // press_rt_put_i64(v: i64) -> i32
    let put_i64 = module.add_function(
        &format!("press_rt_put_i64{suffix}"),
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
        &format!("press_rt_put_f64{suffix}"),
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
    let puts_sym = module.add_function(&format!("press_rt_puts{suffix}"), i32t.fn_type(&[i8p.into()], false), None);
    let bb = ctx.append_basic_block(puts_sym, "entry");
    builder.position_at_end(bb);
    let puts = decl_printf(ctx, &module, "puts");
    let arg = puts_sym.get_nth_param(0).expect("param");
    let call = builder
        .build_call(puts, &[BasicMetadataValueEnum::PointerValue(arg.into_pointer_value())], "puts")
        .expect("call");
    let _ = builder.build_return(Some(&call.try_as_basic_value().basic().expect("ret")));

    // press_rt_malloc(n: i64) -> i8*
    let m = module.add_function(&format!("press_rt_malloc{suffix}"), i8p.fn_type(&[i64t.into()], false), None);
    let bb = ctx.append_basic_block(m, "entry");
    builder.position_at_end(bb);
    let malloc = decl_printf(ctx, &module, "malloc");
    let arg = m.get_nth_param(0).expect("param");
    let call = builder
        .build_call(malloc, &[BasicMetadataValueEnum::IntValue(arg.into_int_value())], "malloc")
        .expect("call");
    let _ = builder.build_return(Some(&call.try_as_basic_value().basic().expect("ret")));

    // press_rt_free(p: i8*) -> void
    let f = module.add_function(&format!("press_rt_free{suffix}"), ctx.void_type().fn_type(&[i8p.into()], false), None);
    let bb = ctx.append_basic_block(f, "entry");
    builder.position_at_end(bb);
    let free = decl_printf(ctx, &module, "free");
    let arg = f.get_nth_param(0).expect("param");
    let _ = builder.build_call(free, &[BasicMetadataValueEnum::PointerValue(arg.into_pointer_value())], "free");
    let _ = builder.build_return(None);

    // press_rt_abort() -> void
    let abort = module.add_function(
        &format!("press_rt_abort{suffix}"),
        ctx.void_type().fn_type(&[], false),
        None,
    );
    let bb = ctx.append_basic_block(abort, "entry");
    builder.position_at_end(bb);
    let abort_fn = decl_printf(ctx, &module, "abort");
    let _ = builder.build_call(abort_fn, &[], "abort");
    let _ = builder.build_return(None);


    // Raw press_val helpers used by the language frontends. A press_val is a
    // NaN-boxed u64; raw helpers take and return the bits unchanged so guest
    // exports can carry numbers, strings and tagged values across the same
    // ABI the Rust shims use.

    // press_rt_value_cstr(v: i64, len_out: *mut i64) -> i8*
    // Normalises one press_val to a C string (numeric values are formatted
    // with "%g"), storing the byte length through len_out. The returned
    // pointer is either into a stack buffer (numbers) or into the value's
    // owned storage (strings/errors) or a static literal.
    let piece_ty = i8p.fn_type(&[i64t.into(), i8p.into(), i8p.into()], false);
    let piece = module.add_function(&format!("press_rt_value_cstr{suffix}"), piece_ty, None);
    {
        let entry = ctx.append_basic_block(piece, "entry");
        builder.position_at_end(entry);
        let raw = piece.get_nth_param(0).unwrap().into_int_value();
        let len_out = piece.get_nth_param(1).unwrap().into_pointer_value();
        let buf_p = piece.get_nth_param(2).unwrap().into_pointer_value();
        let ptr_slot = builder.build_alloca(i8p, "ptr_slot").unwrap();
        let fmt = builder.build_global_string_ptr("%g", "fmt_g").expect("fmt").as_pointer_value();
        let empty = builder.build_global_string_ptr("", "empty_s").expect("empty").as_pointer_value();
        let s_true = builder.build_global_string_ptr("true", "s_true").expect("true").as_pointer_value();
        let s_false = builder.build_global_string_ptr("false", "s_false").expect("false").as_pointer_value();
        let s_null = builder.build_global_string_ptr("null", "s_null").expect("null").as_pointer_value();

        let nan_mask = i64t.const_int(0x7ff8_0000_0000_0000, false);
        let masked = builder.build_and(raw, nan_mask, "masked").unwrap();
        let is_num = builder.build_int_compare(
            inkwell::IntPredicate::NE, masked, nan_mask, "is_num",
        ).unwrap();
        let num_bb = ctx.append_basic_block(piece, "num");
        let tag_bb = ctx.append_basic_block(piece, "tag");
        builder.build_conditional_branch(is_num, num_bb, tag_bb).unwrap();

        builder.position_at_end(num_bb);
        let fv = builder.build_bit_cast(raw, ctx.f64_type(), "fv").unwrap().into_float_value();
        let snprintf = decl_printf(ctx, &module, "snprintf");
        let n = builder
            .build_call(snprintf, &[buf_p.into(), i64t.const_int(64, false).into(), fmt.into(), fv.into()], "sn")
            .unwrap()
            .try_as_basic_value()
            .basic()
            .unwrap()
            .into_int_value();
        let n64 = builder.build_int_z_extend(n, i64t, "n64").unwrap();
        builder.build_store(len_out, n64).unwrap();
        builder.build_store(ptr_slot, buf_p).unwrap();
        let done = ctx.append_basic_block(piece, "done");
        builder.build_unconditional_branch(done).unwrap();

        // Tagged values: tag nibble is (raw >> 48) & 0xf; tags are offset by 8.
        builder.position_at_end(tag_bb);
        let shifted = builder.build_right_shift(raw, i64t.const_int(48, false), false, "sh").unwrap();
        let tag = builder.build_and(shifted, i64t.const_int(15, false), "tag").unwrap();
        let is_str = builder.build_int_compare(
            inkwell::IntPredicate::EQ, tag, i64t.const_int(12, false), "is_str",
        ).unwrap();
        let is_num_tag = builder.build_int_compare(
            inkwell::IntPredicate::EQ, tag, i64t.const_int(8, false), "is_err",
        ).unwrap();
        let is_str_or_err = builder.build_or(is_str, is_num_tag, "str_or_err").unwrap();
        let str_bb = ctx.append_basic_block(piece, "str");
        let other_bb = ctx.append_basic_block(piece, "other");
        builder.build_conditional_branch(is_str_or_err, str_bb, other_bb).unwrap();

        builder.position_at_end(str_bb);
        let payload_mask = i64t.const_int(0x0000_ffff_ffff_ffff, false);
        let payload = builder.build_and(raw, payload_mask, "payload").unwrap();
        let sp = builder.build_int_to_ptr(payload, i8p, "sp").unwrap();
        let null_int = builder.build_ptr_to_int(sp, i64t, "sp_i").unwrap();
        let is_null_ptr = builder.build_int_compare(
            inkwell::IntPredicate::EQ, null_int, i64t.const_int(0, false), "sp_null",
        ).unwrap();
        let real_str = ctx.append_basic_block(piece, "real_str");
        let empty_str = ctx.append_basic_block(piece, "empty_str");
        builder.build_conditional_branch(is_null_ptr, empty_str, real_str).unwrap();
        builder.position_at_end(real_str);
        let strlen = decl_printf(ctx, &module, "strlen");
        let slen = builder
            .build_call(strlen, &[sp.into()], "slen")
            .unwrap()
            .try_as_basic_value()
            .basic()
            .unwrap()
            .into_int_value();
        builder.build_store(len_out, slen).unwrap();
        builder.build_store(ptr_slot, sp).unwrap();
        builder.build_unconditional_branch(done).unwrap();
        builder.position_at_end(empty_str);
        builder.build_store(len_out, i64t.const_int(0, false)).unwrap();
        builder.build_store(ptr_slot, empty).unwrap();
        builder.build_unconditional_branch(done).unwrap();

        builder.position_at_end(other_bb);
        let is_true = builder.build_int_compare(
            inkwell::IntPredicate::EQ, tag, i64t.const_int(11, false), "is_true",
        ).unwrap();
        let true_bb = ctx.append_basic_block(piece, "true");
        let not_true = ctx.append_basic_block(piece, "not_true");
        builder.build_conditional_branch(is_true, true_bb, not_true).unwrap();
        builder.position_at_end(true_bb);
        builder.build_store(len_out, i64t.const_int(4, false)).unwrap();
        builder.build_store(ptr_slot, s_true).unwrap();
        builder.build_unconditional_branch(done).unwrap();

        builder.position_at_end(not_true);
        let is_false = builder.build_int_compare(
            inkwell::IntPredicate::EQ, tag, i64t.const_int(10, false), "is_false",
        ).unwrap();
        let false_bb = ctx.append_basic_block(piece, "false");
        let not_false = ctx.append_basic_block(piece, "not_false");
        builder.build_conditional_branch(is_false, false_bb, not_false).unwrap();
        builder.position_at_end(false_bb);
        builder.build_store(len_out, i64t.const_int(5, false)).unwrap();
        builder.build_store(ptr_slot, s_false).unwrap();
        builder.build_unconditional_branch(done).unwrap();

        builder.position_at_end(not_false);
        let is_null = builder.build_int_compare(
            inkwell::IntPredicate::EQ, tag, i64t.const_int(9, false), "is_null",
        ).unwrap();
        let null_bb = ctx.append_basic_block(piece, "null");
        let unk_bb = ctx.append_basic_block(piece, "unk");
        builder.build_conditional_branch(is_null, null_bb, unk_bb).unwrap();
        builder.position_at_end(null_bb);
        builder.build_store(len_out, i64t.const_int(4, false)).unwrap();
        builder.build_store(ptr_slot, s_null).unwrap();
        builder.build_unconditional_branch(done).unwrap();
        builder.position_at_end(unk_bb);
        builder.build_store(len_out, i64t.const_int(0, false)).unwrap();
        builder.build_store(ptr_slot, empty).unwrap();
        builder.build_unconditional_branch(done).unwrap();

        builder.position_at_end(done);
        let out_ptr = builder.build_load(i8p, ptr_slot, "out_ptr").unwrap().into_pointer_value();
        builder.build_return(Some(&out_ptr)).unwrap();
    }

    // press_rt_concat_raw(a: i64, b: i64) -> i64
    let concat = module.add_function(
        &format!("press_rt_concat_raw{suffix}"),
        i64t.fn_type(&[i64t.into(), i64t.into()], false),
        None,
    );
    {
        let entry = ctx.append_basic_block(concat, "entry");
        builder.position_at_end(entry);
        let a = concat.get_nth_param(0).unwrap().into_int_value();
        let b = concat.get_nth_param(1).unwrap().into_int_value();
        let len_a_p = builder.build_alloca(i64t, "len_a").unwrap();
        let len_b_p = builder.build_alloca(i64t, "len_b").unwrap();
        let scratch_ty = ctx.i8_type().array_type(64);
        let scratch_a = builder.build_alloca(scratch_ty, "scratch_a").unwrap();
        let scratch_b = builder.build_alloca(scratch_ty, "scratch_b").unwrap();
        let scratch_a_p = builder.build_pointer_cast(scratch_a, i8p, "scratch_a_p").unwrap();
        let scratch_b_p = builder.build_pointer_cast(scratch_b, i8p, "scratch_b_p").unwrap();
        let pa = builder
            .build_call(piece, &[a.into(), len_a_p.into(), scratch_a_p.into()], "pa")
            .unwrap()
            .try_as_basic_value()
            .basic()
            .unwrap()
            .into_pointer_value();
        let pb = builder
            .build_call(piece, &[b.into(), len_b_p.into(), scratch_b_p.into()], "pb")
            .unwrap()
            .try_as_basic_value()
            .basic()
            .unwrap()
            .into_pointer_value();
        let la = builder.build_load(i64t, len_a_p, "la").unwrap().into_int_value();
        let lb = builder.build_load(i64t, len_b_p, "lb").unwrap().into_int_value();
        let total = builder.build_int_add(la, lb, "total").unwrap();
        let alloc_n = builder.build_int_add(total, i64t.const_int(1, false), "alloc_n").unwrap();
        let malloc = decl_printf(ctx, &module, "malloc");
        let out = builder
            .build_call(malloc, &[alloc_n.into()], "malloc_out")
            .unwrap()
            .try_as_basic_value()
            .basic()
            .unwrap()
            .into_pointer_value();
        let out_i = builder.build_ptr_to_int(out, i64t, "out_i").unwrap();
        let is_null = builder.build_int_compare(
            inkwell::IntPredicate::EQ, out_i, i64t.const_int(0, false), "out_null",
        ).unwrap();
        let fail_bb = ctx.append_basic_block(concat, "fail");
        let copy_bb = ctx.append_basic_block(concat, "copy");
        builder.build_conditional_branch(is_null, fail_bb, copy_bb).unwrap();
        builder.position_at_end(fail_bb);
        let err_tag = i64t.const_int(0x7ff8_0000_0000_0000, false);
        builder.build_return(Some(&err_tag)).unwrap();
        builder.position_at_end(copy_bb);
        builder.build_memcpy(out, 1, pa, 1, la).unwrap();
        let out_b = unsafe {
            builder.build_gep(ctx.i8_type(), out, &[la.into()], "out_b")
        }.unwrap();
        builder.build_memcpy(out_b, 1, pb, 1, lb).unwrap();
        let nul = unsafe {
            builder.build_gep(ctx.i8_type(), out, &[total.into()], "nul")
        }.unwrap();
        builder.build_store(nul, ctx.i8_type().const_int(0, false)).unwrap();
        let payload_mask = i64t.const_int(0x0000_ffff_ffff_ffff, false);
        let ptr_bits = builder.build_ptr_to_int(out, i64t, "out_bits").unwrap();
        let pl = builder.build_and(ptr_bits, payload_mask, "pl").unwrap();
        // TAG_STR is 4; raw tag nibble is 4 + 8 = 12.
        let tagbits = i64t.const_int(0x7ff8_0000_0000_0000 | (12u64 << 48), false);
        let tagged = builder.build_or(tagbits, pl, "tagged").unwrap();
        builder.build_return(Some(&tagged)).unwrap();
    }

    // press_rt_put_raw(v: i64) -> i64
    let put = module.add_function(
        &format!("press_rt_put_raw{suffix}"),
        i64t.fn_type(&[i64t.into()], false),
        None,
    );
    {
        let entry = ctx.append_basic_block(put, "entry");
        builder.position_at_end(entry);
        let v = put.get_nth_param(0).unwrap().into_int_value();
        let len_p = builder.build_alloca(i64t, "put_len").unwrap();
        let scratch_ty = ctx.i8_type().array_type(64);
        let scratch = builder.build_alloca(scratch_ty, "put_scratch").unwrap();
        let scratch_p = builder.build_pointer_cast(scratch, i8p, "put_scratch_p").unwrap();
        let sp = builder
            .build_call(piece, &[v.into(), len_p.into(), scratch_p.into()], "put_s")
            .unwrap()
            .try_as_basic_value()
            .basic()
            .unwrap()
            .into_pointer_value();
        let puts = decl_printf(ctx, &module, "puts");
        let _ = builder.build_call(puts, &[sp.into()], "puts").unwrap();
        let null_bits = i64t.const_int(0x7ff9_0000_0000_0000, false);
        builder.build_return(Some(&null_bits)).unwrap();
    }

    let _ = BasicValueEnum::IntValue(i32t.const_int(0, false));
    module
}

/// Suffix a shared runtime symbol with the language key so each language
/// links its own shared runtime object without symbol collisions.
pub fn scoped_symbol(base: &str, language: &str) -> String {
    let part: String = language
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{base}__{part}")
}

/// Build the shared runtime module for one language (or the generic module
/// when `language` is `None`). Every runtime function is renamed with the
/// language suffix so two languages can link two runtime objects together.
pub fn build_runtime_module_for<'ctx>(
    ctx: &'ctx Context,
    language: Option<&str>,
) -> inkwell::module::Module<'ctx> {
    let suffix = language
        .map(|lang| {
            format!(
                "__{}",
                lang.chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
                    .collect::<String>()
            )
        })
        .unwrap_or_default();
    build_runtime_module_suffix(ctx, &suffix)
}

/// Emit the shared runtime object at `path`.
pub fn emit_runtime_object(path: &Path) -> Result<(), String> {
    let ctx = Context::create();
    let module = build_runtime_module(&ctx);
    crate::emit::write_object(&module, path)
}

/// Emit the shared runtime object for one language (or generic when `None`).
pub fn emit_runtime_object_for(path: &Path, language: Option<&str>) -> Result<(), String> {
    let ctx = Context::create();
    let module = build_runtime_module_for(&ctx, language);
    crate::emit::write_object(&module, path)
}
