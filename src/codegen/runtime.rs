use super::*;
// ---- Runtime bodies ----------------------------------------------------
impl<'ctx> Codegen<'ctx> {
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
