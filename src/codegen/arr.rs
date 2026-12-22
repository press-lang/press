use super::*;
impl<'ctx> Codegen<'ctx> {
    // Layout: malloc'd block of [len:i64][data: press_val * len]. The press_val
    // holds TAG_ARRAY + low-48-bit pointer. `calloc` zero-inits the payload,
    // and the canonical NaN bit pattern is not a valid number tag, but zeroed
    // memory decodes as +0.0 which is the specified arr() fill value, so no
    // second pass is needed. Out-of-bounds get returns null; set traps via
    // an explicit error message + null return instead of UB.

    pub(super) fn build_press_arr_alloc_body(&self) {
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
            .build_select(is_neg, self.i64.const_int(0, false), ni, "arr_count")
            .unwrap();
        let count = match count {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        // (count + 1) qwords: one length header + count payload slots, zeroed.
        // ARC (§20) always carries the 16-byte ARC
        // header *before* the payload: press_rt's press_arc_alloc prepends
        // it, so the payload pointer still lands on slot 0 and every existing
        // offset calculation (arr_index_checked etc.) is unchanged.
        let (raw_ptr_value) = if self.arc_enabled {
            // payload bytes = (count + 1) qwords (length slot + elements)
            let payload_qwords = self
                .builder
                .build_int_add(count, self.i64.const_int(1, false), "arr_payload_q")
                .unwrap();
            let bytes = self
                .builder
                .build_left_shift(
                    payload_qwords,
                    self.i64.const_int(3, false),
                    "arr_payload_bytes",
                )
                .unwrap();
            let kind = self.i32.const_int(value::TAG_ARRAY as u64, false);
            let raw = self
                .builder
                .build_call(
                    self.press_arc_alloc,
                    &[bytes.into(), kind.into()],
                    "arr_mem",
                )
                .unwrap();
            match raw.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p.as_basic_value_enum(),
                _ => unreachable!("press_arc_alloc did not return a pointer"),
            }
        } else {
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
            match raw.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p.as_basic_value_enum(),
                _ => unreachable!("calloc did not return a pointer"),
            }
        };
        let raw_ptr = match raw_ptr_value {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        // Store length header.
        let len_ptr = self
            .builder
            .build_bit_cast(
                raw_ptr,
                self.i64.ptr_type(AddressSpace::default()),
                "arr_len_ptr",
            )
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

    pub(super) fn build_press_arr_len_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_arr_len, "entry");
        self.builder.position_at_end(entry);
        let a = match self.press_arr_len.get_first_param().unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let is_arr = self.is_tag(a, value::TAG_ARRAY);
        let is_obj = self.is_tag(a, value::TAG_OBJECT);
        let is_str = self.is_tag(a, value::TAG_STR);
        let ok = self.builder.build_or(is_arr, is_obj, "len_is_coll").unwrap();
        let str_blk = self.ctx.append_basic_block(self.press_arr_len, "len_str");
        let coll_blk = self.ctx.append_basic_block(self.press_arr_len, "len_coll");
        let good = self.ctx.append_basic_block(self.press_arr_len, "len_good");
        let bad = self.ctx.append_basic_block(self.press_arr_len, "len_bad");
        self.builder
            .build_conditional_branch(is_str, str_blk, coll_blk)
            .unwrap();
        // Strings: byte length up to the NUL terminator (same as presslang).
        self.builder.position_at_end(str_blk);
        let sp = self.payload_ptr(a);
        let slen = self
            .builder
            .build_call(self.strlen_fn, &[sp.into()], "str_len")
            .unwrap();
        let slen_i = match slen.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => self.i64.const_int(0, false),
        };
        let sf = self
            .builder
            .build_signed_int_to_float(slen_i, self.f64, "str_len_f")
            .unwrap();
        let sbits = self.num_bits(sf);
        self.builder.build_return(Some(&sbits)).unwrap();
        self.builder.position_at_end(coll_blk);
        self.builder
            .build_conditional_branch(ok, good, bad)
            .unwrap();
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
        let len = match self
            .builder
            .build_load(self.i64, len_ptr, "arr_len")
            .unwrap()
        {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let f = self
            .builder
            .build_signed_int_to_float(len, self.f64, "len_f")
            .unwrap();
        let bits = self.num_bits(f);
        self.builder.build_return(Some(&bits)).unwrap();
    }

    pub(super) fn arr_index_checked(
        &self,
        parent: FunctionValue<'ctx>,
        a: IntValue<'ctx>,
        idx_val: IntValue<'ctx>,
        what: &str,
    ) -> (PointerValue<'ctx>, BasicBlock<'ctx>) {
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
            .build_bit_cast(
                raw,
                self.i64.ptr_type(AddressSpace::default()),
                "idx_len_ptr",
            )
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let len = match self
            .builder
            .build_load(self.i64, len_ptr, "idx_len")
            .unwrap()
        {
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
        let good = self
            .ctx
            .append_basic_block(parent, &format!("{}_good", what));
        let oob = self
            .ctx
            .append_basic_block(parent, &format!("{}_oob", what));
        self.builder
            .build_conditional_branch(ok, good, oob)
            .unwrap();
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

    pub(super) fn build_press_arr_get_body(&self) {
        let parent = self.press_arr_get;
        let entry = self.ctx.append_basic_block(parent, "entry");
        self.builder.position_at_end(entry);
        let a = match self.press_arr_get.get_nth_param(0).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let idx_val = match self.press_arr_get.get_nth_param(1).unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let is_obj = self.is_tag(a, value::TAG_OBJECT);
        let obj_blk = self.ctx.append_basic_block(parent, "get_obj");
        let arr_blk = self.ctx.append_basic_block(parent, "get_arr");
        self.builder
            .build_conditional_branch(is_obj, obj_blk, arr_blk)
            .unwrap();

        // Array path: integer index.
        self.builder.position_at_end(arr_blk);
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

        // Object path: string key lookup.
        let obj_start = self.ctx.append_basic_block(parent, "get_obj_start");
        let obj_cond = self.ctx.append_basic_block(parent, "get_obj_cond");
        let obj_body = self.ctx.append_basic_block(parent, "get_obj_body");
        let obj_next = self.ctx.append_basic_block(parent, "get_obj_next");
        let obj_found = self.ctx.append_basic_block(parent, "get_obj_found");
        let obj_miss = self.ctx.append_basic_block(parent, "get_obj_miss");
        self.builder.position_at_end(obj_blk);
        let key_ok = self.is_tag(idx_val, value::TAG_STR);
        self.builder
            .build_conditional_branch(key_ok, obj_start, obj_miss)
            .unwrap();
        self.builder.position_at_end(obj_start);
        let idx_slot = self.builder.build_alloca(self.i64, "obj_i").unwrap();
        self.builder
            .build_store(idx_slot, self.i64.const_int(0, false))
            .unwrap();
        self.builder.build_unconditional_branch(obj_cond).unwrap();
        self.builder.position_at_end(obj_miss);
        self.builder
            .build_return(Some(&self.tag_const(value::TAG_NULL, 0)))
            .unwrap();
        self.builder.position_at_end(obj_cond);
        let i = match self.builder.build_load(self.i64, idx_slot, "obj_i_val").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let data = match self
            .builder
            .build_bit_cast(
                self.payload_ptr(a),
                self.i64.ptr_type(AddressSpace::default()),
                "obj_data",
            )
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let count = match self.builder.build_load(self.i64, data, "obj_count").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let tbl_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, data, &[self.i64.const_int(2, false)], "obj_tbl_slot")
        }
        .unwrap();
        let tbl_bits = match self.builder.build_load(self.i64, tbl_slot, "obj_tbl").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let data = self
            .builder
            .build_int_to_ptr(tbl_bits, self.i64.ptr_type(AddressSpace::default()), "obj_table")
            .unwrap();
        let in_range = self
            .builder
            .build_int_compare(IntPredicate::SLT, i, count, "obj_in")
            .unwrap();
        self.builder
            .build_conditional_branch(in_range, obj_body, obj_miss)
            .unwrap();
        self.builder.position_at_end(obj_body);
        let two = self.i64.const_int(2, false);
        let two_i = self.builder.build_int_mul(i, two, "two_i").unwrap();
        let key_index = two_i;
        let key_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, data, &[key_index], "obj_key_slot")
        }
        .unwrap();
        let key_v = match self.builder.build_load(self.i64, key_slot, "obj_key").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let key_is_str = self.is_tag(key_v, value::TAG_STR);
        let key_ptr = self.payload_ptr(key_v);
        let arg_ptr = self.payload_ptr(idx_val);
        let cmp = match self
            .builder
            .build_call(self.strcmp_fn, &[key_ptr.into(), arg_ptr.into()], "obj_cmp")
            .unwrap()
            .try_as_basic_value()
            .basic()
        {
            Some(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!(),
        };
        let eq = self
            .builder
            .build_int_compare(IntPredicate::EQ, cmp, self.i32.const_int(0, false), "obj_eq")
            .unwrap();
        let matched = self.builder.build_and(key_is_str, eq, "obj_match").unwrap();
        self.builder
            .build_conditional_branch(matched, obj_found, obj_next)
            .unwrap();
        self.builder.position_at_end(obj_found);
        let one_v = self.i64.const_int(1, false);
        let val_index = self.builder.build_int_add(two_i, one_v, "val_i").unwrap();
        let val_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, data, &[val_index], "obj_val_slot")
        }
        .unwrap();
        let val = match self.builder.build_load(self.i64, val_slot, "obj_val").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        self.builder.build_return(Some(&val)).unwrap();
        self.builder.position_at_end(obj_next);
        let one2 = self.i64.const_int(1, false);
        let next_i = self.builder.build_int_add(i, one2, "next_i").unwrap();
        self.builder.build_store(idx_slot, next_i).unwrap();
        self.builder.build_unconditional_branch(obj_cond).unwrap();
    }

    pub(super) fn build_press_arr_set_body(&self) {
        let parent = self.press_arr_set;
        let entry = self.ctx.append_basic_block(parent, "entry");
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
        let is_obj = self.is_tag(a, value::TAG_OBJECT);
        let obj_blk = self.ctx.append_basic_block(parent, "set_obj");
        let arr_blk = self.ctx.append_basic_block(parent, "set_arr");
        self.builder
            .build_conditional_branch(is_obj, obj_blk, arr_blk)
            .unwrap();

        // Array path.
        self.builder.position_at_end(arr_blk);
        let (elem_ptr, oob) = self.arr_index_checked(parent, a, idx_val, "set");
        // §20.3 rule 2: the slot retains the new value, then releases the
        // displaced one. (ARC only; flag-off IR is unchanged.)
        if self.arc_enabled {
            self.emit_retain(val);
            if let Ok(BasicValueEnum::IntValue(old)) =
                self.builder.build_load(self.i64, elem_ptr, "set_old")
            {
                self.builder
                    .build_call(self.press_release, &[old.into()], "arc_release_set_old")
                    .unwrap();
            }
        }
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

        // Object path: replace an existing string key, or add a new one.
        let obj_start = self.ctx.append_basic_block(parent, "set_obj_start");
        let obj_cond = self.ctx.append_basic_block(parent, "set_obj_cond");
        let obj_body = self.ctx.append_basic_block(parent, "set_obj_body");
        let obj_next = self.ctx.append_basic_block(parent, "set_obj_next");
        let obj_found = self.ctx.append_basic_block(parent, "set_obj_found");
        let obj_append = self.ctx.append_basic_block(parent, "set_obj_append");
        let obj_grow = self.ctx.append_basic_block(parent, "set_obj_grow");
        let obj_append_do = self.ctx.append_basic_block(parent, "set_obj_append_do");
        let obj_bad = self.ctx.append_basic_block(parent, "set_obj_bad");
        self.builder.position_at_end(obj_blk);
        let key_ok = self.is_tag(idx_val, value::TAG_STR);
        self.builder
            .build_conditional_branch(key_ok, obj_start, obj_bad)
            .unwrap();
        self.builder.position_at_end(obj_start);
        let idx_slot = self.builder.build_alloca(self.i64, "obj_i").unwrap();
        self.builder
            .build_store(idx_slot, self.i64.const_int(0, false))
            .unwrap();
        self.builder.build_unconditional_branch(obj_cond).unwrap();
        self.builder.position_at_end(obj_bad);
        self.builder
            .build_return(Some(&self.tag_const(value::TAG_NULL, 0)))
            .unwrap();
        self.builder.position_at_end(obj_cond);
        let i = match self.builder.build_load(self.i64, idx_slot, "obj_i_val").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let data = match self
            .builder
            .build_bit_cast(
                self.payload_ptr(a),
                self.i64.ptr_type(AddressSpace::default()),
                "obj_data",
            )
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let count = match self.builder.build_load(self.i64, data, "obj_count").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let tbl_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, data, &[self.i64.const_int(2, false)], "obj_tbl_slot")
        }
        .unwrap();
        let tbl_bits = match self.builder.build_load(self.i64, tbl_slot, "obj_tbl").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let table = self
            .builder
            .build_int_to_ptr(tbl_bits, self.i64.ptr_type(AddressSpace::default()), "obj_table")
            .unwrap();
        let in_range = self
            .builder
            .build_int_compare(IntPredicate::SLT, i, count, "obj_in")
            .unwrap();
        self.builder
            .build_conditional_branch(in_range, obj_body, obj_append)
            .unwrap();
        self.builder.position_at_end(obj_body);
        let two = self.i64.const_int(2, false);
        let two_i = self.builder.build_int_mul(i, two, "two_i").unwrap();
        let key_index = two_i;
        let key_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, table, &[key_index], "obj_key_slot")
        }
        .unwrap();
        let key_v = match self.builder.build_load(self.i64, key_slot, "obj_key").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let key_is_str = self.is_tag(key_v, value::TAG_STR);
        let key_ptr = self.payload_ptr(key_v);
        let arg_ptr = self.payload_ptr(idx_val);
        let cmp = match self
            .builder
            .build_call(self.strcmp_fn, &[key_ptr.into(), arg_ptr.into()], "obj_cmp")
            .unwrap()
            .try_as_basic_value()
            .basic()
        {
            Some(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!(),
        };
        let eq = self
            .builder
            .build_int_compare(IntPredicate::EQ, cmp, self.i32.const_int(0, false), "obj_eq")
            .unwrap();
        let matched = self.builder.build_and(key_is_str, eq, "obj_match").unwrap();
        self.builder
            .build_conditional_branch(matched, obj_found, obj_next)
            .unwrap();
        self.builder.position_at_end(obj_found);
        let one_v = self.i64.const_int(1, false);
        let val_index = self.builder.build_int_add(two_i, one_v, "val_i").unwrap();
        let val_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, table, &[val_index], "obj_val_slot")
        }
        .unwrap();
        if self.arc_enabled {
            self.emit_retain(val);
            if let Ok(BasicValueEnum::IntValue(old)) =
                self.builder.build_load(self.i64, val_slot, "set_obj_old")
            {
                self.builder
                    .build_call(self.press_release, &[old.into()], "arc_release_set_obj_old")
                    .unwrap();
            }
        }
        self.builder.build_store(val_slot, val).unwrap();
        self.builder.build_return(Some(&val)).unwrap();
        self.builder.position_at_end(obj_next);
        let one2 = self.i64.const_int(1, false);
        let next_i = self.builder.build_int_add(i, one2, "next_i").unwrap();
        self.builder.build_store(idx_slot, next_i).unwrap();
        self.builder.build_unconditional_branch(obj_cond).unwrap();

        // Append: grow the entry table when count has reached capacity, then
        // write the new pair at index count and increment count.
        self.builder.position_at_end(obj_append);
        let cap_slot = unsafe {
            self.builder.build_in_bounds_gep(
                self.i64,
                data,
                &[self.i64.const_int(1, false)],
                "set_cap_slot",
            )
        }
        .unwrap();
        let cap = match self.builder.build_load(self.i64, cap_slot, "set_cap").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let full = self
            .builder
            .build_int_compare(IntPredicate::SGE, count, cap, "set_full")
            .unwrap();
        self.builder
            .build_conditional_branch(full, obj_grow, obj_append_do)
            .unwrap();
        self.builder.position_at_end(obj_grow);
        let cap2 = self
            .builder
            .build_int_mul(cap, self.i64.const_int(2, false), "set_cap2")
            .unwrap();
        let old_tbl = self
            .builder
            .build_int_to_ptr(tbl_bits, self.i8_ptr, "set_old_tbl")
            .unwrap();
        let new_bytes = self
            .builder
            .build_int_mul(cap2, self.i64.const_int(16, false), "set_bytes")
            .unwrap();
        let grown = self
            .builder
            .build_call(
                self.realloc_fn,
                &[old_tbl.into(), new_bytes.into()],
                "set_grow_call",
            )
            .unwrap();
        let new_tbl = match grown.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
            _ => self.i8_ptr.const_null(),
        };
        let new_null = self.builder.build_is_null(new_tbl, "set_grow_null").unwrap();
        let grow_ok = self.ctx.append_basic_block(parent, "set_obj_grow_ok");
        self.builder
            .build_conditional_branch(new_null, obj_bad, grow_ok)
            .unwrap();
        self.builder.position_at_end(grow_ok);
        let new_bits = self
            .builder
            .build_ptr_to_int(new_tbl, self.i64, "set_new_bits")
            .unwrap();
        self.builder.build_store(tbl_slot, new_bits).unwrap();
        self.builder.build_store(cap_slot, cap2).unwrap();
        self.builder.build_unconditional_branch(obj_append_do).unwrap();

        self.builder.position_at_end(obj_append_do);
        let app_count = match self.builder.build_load(self.i64, data, "app_count").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let app_tbl_bits = match self.builder.build_load(self.i64, tbl_slot, "app_tbl").unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let app_table = self
            .builder
            .build_int_to_ptr(
                app_tbl_bits,
                self.i64.ptr_type(AddressSpace::default()),
                "app_table",
            )
            .unwrap();
        let two_c = self
            .builder
            .build_int_mul(app_count, self.i64.const_int(2, false), "app_two")
            .unwrap();
        let app_val_i = self
            .builder
            .build_int_add(two_c, self.i64.const_int(1, false), "app_val_i")
            .unwrap();
        let app_key_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, app_table, &[two_c], "app_key_slot")
        }
        .unwrap();
        let app_val_slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.i64, app_table, &[app_val_i], "app_val_slot")
        }
        .unwrap();
        if self.arc_enabled {
            // The object owns the new key and value; the key argument is a
            // temporary that its caller releases.
            self.emit_retain(idx_val);
            self.emit_retain(val);
        }
        self.builder.build_store(app_key_slot, idx_val).unwrap();
        self.builder.build_store(app_val_slot, val).unwrap();
        let app_next = self
            .builder
            .build_int_add(app_count, self.i64.const_int(1, false), "app_next")
            .unwrap();
        self.builder.build_store(data, app_next).unwrap();
        self.builder.build_return(Some(&val)).unwrap();
    }

    /// Release an array's native block. The handle is passed by value, so it
    /// cannot be nulled in the caller; using it after `free` is a use-after-
    /// free, exactly like C. Non-array values are ignored.
    pub(super) fn build_press_arr_free_body(&self) {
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
        let is_obj = self.is_tag(arg, value::TAG_OBJECT);
        let free_ok = self.builder.build_or(is_arr, is_obj, "free_coll").unwrap();
        self.builder
            .build_conditional_branch(free_ok, free_blk, done)
            .unwrap();

        self.builder.position_at_end(free_blk);
        let p = self.payload_ptr(arg);
        let is_null = self.builder.build_is_null(p, "arrfree_null").unwrap();
        self.builder
            .build_conditional_branch(is_null, done, do_free)
            .unwrap();

        self.builder.position_at_end(do_free);
        if self.arc_enabled {
            // §20.3 rule 4: free(a) is a release. press_rt's release walks
            // array elements (deep release), so one call suffices here.
            self.builder
                .build_call(self.press_release, &[arg.into()], "arc_release_free")
                .unwrap();
        } else {
            // Non-ARC objects own a separate entry table: free it first.
            let freed_obj = self.ctx.append_basic_block(f, "arrfree_objs");
            let freed_plain = self.ctx.append_basic_block(f, "arrfree_plain");
            self.builder
                .build_conditional_branch(is_obj, freed_obj, freed_plain)
                .unwrap();
            self.builder.position_at_end(freed_obj);
            let words = match self
                .builder
                .build_bit_cast(p, self.i64.ptr_type(AddressSpace::default()), "of_obj_words")
                .unwrap()
            {
                BasicValueEnum::PointerValue(q) => q,
                _ => unreachable!(),
            };
            let tbl_slot = unsafe {
                self.builder
                    .build_in_bounds_gep(self.i64, words, &[self.i64.const_int(2, false)], "of_tbl_slot")
            }
            .unwrap();
            let tbl_bits = match self.builder.build_load(self.i64, tbl_slot, "of_tbl").unwrap() {
                BasicValueEnum::IntValue(v) => v,
                _ => unreachable!(),
            };
            let tbl_ptr = self
                .builder
                .build_int_to_ptr(tbl_bits, self.i8_ptr, "of_tbl_ptr")
                .unwrap();
            let tbl_null = self.builder.build_is_null(tbl_ptr, "of_tbl_null").unwrap();
            let of_free_tbl = self.ctx.append_basic_block(f, "of_free_tbl");
            self.builder
                .build_conditional_branch(tbl_null, freed_plain, of_free_tbl)
                .unwrap();
            self.builder.position_at_end(of_free_tbl);
            self.builder
                .build_call(self.free_fn, &[tbl_ptr.into()], "of_tbl_free")
                .unwrap();
            self.builder.build_unconditional_branch(freed_plain).unwrap();
            self.builder.position_at_end(freed_plain);
            self.builder
                .build_call(self.free_fn, &[p.into()], "arrfree")
                .unwrap();
        }
        self.builder.build_unconditional_branch(done).unwrap();

        self.builder.position_at_end(done);
        self.builder
            .build_return(Some(&self.tag_const(value::TAG_NULL, 0)))
            .unwrap();
    }

    /// `press_hash(press_val) -> f64`. Strings hash their bytes (FNV-1a,
    /// stopping at NUL); every other value hashes its 64-bit representation.
    /// The result is masked to 53 bits so it round-trips exactly as a double.
    pub(super) fn build_press_hash_body(&self) {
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
        self.builder
            .build_store(p_slot, self.payload_ptr(arg))
            .unwrap();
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
        let byte64 = self
            .builder
            .build_int_z_extend(byte, self.i64, "hash_c64")
            .unwrap();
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
        let next = self
            .builder
            .build_int_to_ptr(pbits, self.i8_ptr, "hash_pn")
            .unwrap();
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

    pub(super) fn emit_printf(&self, fmt: &str) {
        let s = self
            .builder
            .build_global_string_ptr(fmt, "pf")
            .expect("printf format");
        self.builder
            .build_call(self.printf, &[s.as_pointer_value().into()], "pf")
            .unwrap();
    }
}

