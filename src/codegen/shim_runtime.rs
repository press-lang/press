use super::*;
impl<'ctx> Codegen<'ctx> {
    /// Resolve one `(language, function)` pair through the compile-time shim
    /// table. Getter declarations are extern_weak, so a null getter simply
    /// means "this binary did not link that shim".
    pub(super) fn build_press_shim_resolve_body(&mut self, nshims: usize) {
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

        let entry_ty = self
            .ctx
            .struct_type(&[self.i8_ptr.into(), self.i8_ptr.into()], false);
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
        let candidate_lang = match self
            .builder
            .build_load(self.i8_ptr, lang_field, "shim_lang")
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let lang_cmp = self
            .builder
            .build_call(
                self.strcmp_fn,
                &[lang.into(), candidate_lang.into()],
                "shim_strcmp",
            )
            .unwrap()
            .basic()
            .into_int_value();
        let lang_eq = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                lang_cmp,
                self.i32.const_int(0, false),
                "lang_eq",
            )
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
        let getter = match self
            .builder
            .build_load(self.i8_ptr, getter_field, "getter")
            .unwrap()
        {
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
        let init_fn = match self
            .builder
            .build_load(self.i8_ptr, init_field, "shim_init")
            .unwrap()
        {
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
        self.builder
            .build_unconditional_branch(after_init_blk)
            .unwrap();
        self.builder.position_at_end(after_init_blk);
        let nfns_field = self
            .builder
            .build_struct_gep(shim_ty, shim, 1, "shim_nfns_field")
            .unwrap();
        let nfns = match self
            .builder
            .build_load(self.i32, nfns_field, "shim_nfns")
            .unwrap()
        {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let fn_test_blk = self.ctx.append_basic_block(f, "fn_test");
        self.builder
            .build_unconditional_branch(fn_test_blk)
            .unwrap();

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

        let fn_entry_ty = self
            .ctx
            .struct_type(&[self.i8_ptr.into(), self.i8_ptr.into()], false);
        self.builder.position_at_end(fn_candidate_blk);
        let fns_field = self
            .builder
            .build_struct_gep(
                shim_ty,
                shim_phi.as_basic_value().into_pointer_value(),
                2,
                "shim_fns_field",
            )
            .unwrap();
        let fns = match self
            .builder
            .build_load(self.i8_ptr, fns_field, "shim_fns")
            .unwrap()
        {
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
        let candidate_name = match self
            .builder
            .build_load(self.i8_ptr, fname_field, "fn_name")
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let name_cmp = self
            .builder
            .build_call(
                self.strcmp_fn,
                &[name.into(), candidate_name.into()],
                "fn_strcmp",
            )
            .unwrap()
            .basic()
            .into_int_value();
        let name_eq = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                name_cmp,
                self.i32.const_int(0, false),
                "fn_eq",
            )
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
        let fn_ptr = self
            .builder
            .build_load(self.i8_ptr, fn_ptr_field, "fn_ptr")
            .unwrap();
        self.builder.build_return(Some(&fn_ptr)).unwrap();

        self.builder.position_at_end(next_j_blk);
        let j1 = self
            .builder
            .build_int_add(j_phi.as_basic_value().into_int_value(), one, "fn_j1")
            .unwrap();
        j_phi.add_incoming(&[(&j1, next_j_blk)]);
        shim_phi.add_incoming(&[(&shim, next_j_blk)]);
        nfns_phi.add_incoming(&[(&nfns, next_j_blk)]);
        self.builder
            .build_unconditional_branch(fn_test_blk)
            .unwrap();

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

    pub(super) fn build_press_foreign_body(&self) {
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
        let n = match self
            .builder
            .build_load(self.i64, calls_ptr, "pf_n")
            .unwrap()
        {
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
        let cached = match self
            .builder
            .build_load(self.i64, slot_ptr, "pf_cached")
            .unwrap()
        {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let is_empty = self
            .builder
            .build_int_compare(IntPredicate::EQ, cached, empty, "pf_first")
            .unwrap();
        let resolve_blk = self.ctx.append_basic_block(self.press_foreign, "resolve");
        let check_blk = self
            .ctx
            .append_basic_block(self.press_foreign, "check_missing");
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
            .build_global_string_ptr(
                "foreign function not found (no shim linked)\n",
                "pf_miss_msg",
            )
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
        self.builder
            .build_store(out, self.i64.const_int(0, false))
            .unwrap();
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
            .build_int_compare(
                IntPredicate::EQ,
                status,
                self.i32.const_int(0, false),
                "pf_ok",
            )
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
        let final_val = match final_val {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!("foreign result is not a press_val"),
        };
        let final_val = self.arc_wrap_foreign_result(final_val, "pf");
        self.builder.build_return(Some(&final_val)).unwrap();
    }

    pub(super) fn build_press_foreign_count_body(&self) {
        let entry = self
            .ctx
            .append_basic_block(self.press_foreign_count, "entry");
        self.builder.position_at_end(entry);
        let ptr = self.foreign_calls.as_pointer_value();
        let n = self.builder.build_load(self.i64, ptr, "pfc_n").unwrap();
        self.builder.build_return(Some(&n)).unwrap();
    }

    // ---- Native array helpers (Part 4) ------------------------------------
    //
}
