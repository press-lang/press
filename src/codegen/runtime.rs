use super::*;
// ---- Runtime bodies ----------------------------------------------------
impl<'ctx> Codegen<'ctx> {
    pub(super) fn build_press_print_body(&self) {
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
        let no_msg_blk = self
            .ctx
            .append_basic_block(self.press_print, "error_no_msg");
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
            .build_call(
                self.printf,
                &[fmt2.as_pointer_value().into(), p.into()],
                "pfs",
            )
            .unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(opaque_blk);
        // Arrays print as Array(len N); other opaque handles stay Opaque.
        let arr_blk = self.ctx.append_basic_block(self.press_print, "array");
        let other_blk = self.ctx.append_basic_block(self.press_print, "other");
        let is_arr = self.is_tag(arg, value::TAG_ARRAY);
        self.builder
            .build_conditional_branch(is_arr, arr_blk, other_blk)
            .unwrap();
        self.builder.position_at_end(arr_blk);
        let arr_raw = self.payload_ptr(arg);
        let arr_len_ptr = self
            .builder
            .build_bit_cast(
                arr_raw,
                self.i64.ptr_type(AddressSpace::default()),
                "parr_len",
            )
            .unwrap();
        let arr_len_ptr = match arr_len_ptr {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let arr_len = match self
            .builder
            .build_load(self.i64, arr_len_ptr, "parr_n")
            .unwrap()
        {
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
            .build_call(
                self.printf,
                &[err_fmt.as_pointer_value().into(), msg_ptr.into()],
                "perr",
            )
            .unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        self.builder.build_return(None).unwrap();
    }

    pub(super) fn build_press_truthy_body(&self) {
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
            .build_int_compare(
                IntPredicate::EQ,
                first,
                self.i8.const_int(0, false),
                "empty",
            )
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

    pub(super) fn build_press_steal_body(&mut self) {
        let entry = self.ctx.append_basic_block(self.press_steal, "entry");
        self.builder.position_at_end(entry);
        let p = self.string_ptr("steal{} recorded (install-only; no runtime binding)");
        let bits = self
            .builder
            .build_ptr_to_int(p, self.i64, "msg_bits")
            .unwrap();
        let result = self.val_tagged(value::TAG_STR, bits);
        self.builder.build_return(Some(&result)).unwrap();
    }

}
