use super::*;
impl<'ctx> Codegen<'ctx> {
    pub(super) fn compile_expr(&mut self, expr: &Expr) -> Result<Repr<'ctx>, String> {
        match expr {
            Expr::Number(n) => Ok(Repr::Num(self.f64.const_float(*n))),
            Expr::String(s) => Ok(Repr::Boxed(self.val_string(s))),
            Expr::Boolean(b) => Ok(Repr::Bool(self.i1.const_int(*b as u64, false))),
            Expr::Null => Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0))),
            Expr::Object(pairs) => self.compile_object_literal(pairs),
            Expr::Variable(name) => {
                if let Some(slot) = self.mutable_slots.get(name).copied() {
                    return self.slot_load(slot);
                }
                self.named_values
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("unknown variable: {}", name))
            }
            Expr::Let { bindings, body } => self.compile_let(bindings, body),
            Expr::IfCond(cond, then_b, else_b) => {
                self.compile_if(cond, then_b, else_b.as_deref())
            }
            Expr::Try { body, handler } => self.compile_try(body, handler),
            Expr::Loop { condition, body } => self.compile_loop(condition, body),
            Expr::FunctionDef(_, _, _) => Err("FunctionDef handled at top level".into()),
            Expr::TaggedFunctionDef { .. } => {
                Err("TaggedFunctionDef handled at top level".into())
            }
            Expr::TagDef(_) => Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0))),
            Expr::Neg(e) => {
                let v = self.compile_expr(e)?;
                let neg = self.builder.build_float_neg(self.as_num(v), "neg").unwrap();
                Ok(Repr::Num(neg))
            }
            Expr::Update { name, value } => {
                let v = self.compile_expr(value)?;
                let boxed = self.as_boxed(v);
                let slot = self.slot_for(name)?;
                if self.arc_enabled {
                    // No aliasing: the variable gets an independent copy.
                    let owned = Self::expr_produces_owned(value);
                    let copy = self.emit_copy_boxed(boxed);
                    if owned {
                        self.emit_release(boxed);
                    }
                    if let Ok(BasicValueEnum::IntValue(old)) =
                        self.builder.build_load(self.i64, slot, "upd_old")
                    {
                        self.emit_release(old);
                    }
                    self.builder
                        .build_store(slot, copy)
                        .map_err(|e| format!("update {}: {}", name, e))?;
                    Ok(Repr::Boxed(copy))
                } else {
                    self.builder
                        .build_store(slot, boxed)
                        .map_err(|e| format!("update {}: {}", name, e))?;
                    Ok(Repr::Boxed(boxed))
                }
            }
            Expr::FunctionCall(name, args) => self.compile_function_call(name, args),
            Expr::Block(exprs) => {
                let mut last = Repr::Boxed(self.tag_const(value::TAG_NULL, 0));
                let n = exprs.len();
                for (i, e) in exprs.iter().enumerate() {
                    // Non-final items exit tail context: their discards must
                    // land here, not defer to a later tail call.
                    let item_tail = if i + 1 < n {
                        std::mem::replace(&mut self.in_tail_self_call, false)
                    } else {
                        self.in_tail_self_call
                    };
                    let v = self.compile_expr(e)?;
                    self.in_tail_self_call = item_tail;
                    // §20.3 rule 1: a discarded fresh temporary is released;
                    // the last element transfers out of the block.
                    if self.arc_enabled && i + 1 < n && Self::expr_produces_owned(e) {
                        self.emit_release(self.as_boxed(v));
                    }
                    last = v;
                }
                Ok(last)
            }
            Expr::Steal {
                library,
                language,
                command,
                ..
            } => self.compile_steal(library, language, command.as_deref()),
            // `use()` is a binding form like `steal()`: install-only, no
            // runtime value beyond the acknowledgement string.
            Expr::Use { .. } => Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0))),
            Expr::ForeignCall {
                function,
                args,
                language,
            } => self.compile_foreign_call(function, args, language),
            Expr::BinaryOp { op, left, right } => self.compile_binary_op(op, left, right),
            Expr::Import { module, .. } => self.compile_import(module),
            Expr::Return(e) => {
                let v = self.compile_expr(e)?;
                // §20.3 rule 3: returns are owned. A borrowed result is
                // retained for the caller; a fresh one transfers.
                if self.arc_enabled && !Self::expr_produces_owned(e) {
                    self.emit_retain(self.as_boxed(v));
                }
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
    pub(super) fn compile_condition(&mut self, expr: &Expr) -> Result<IntValue<'ctx>, String> {
        let v = self.compile_expr(expr)?;
        Ok(self.as_cond(v))
    }

    /// The LLVM float predicate for a comparison operator, if `op` is one.
    pub(super) fn comparison_op(op: &BinOp) -> Option<FloatPredicate> {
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

    pub(super) fn compile_binary_op(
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

    pub(super) fn call_truthy(&self, val: IntValue<'ctx>) -> IntValue<'ctx> {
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

    pub(super) fn call_press_steal(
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

    pub(super) fn malloc_bytes(&mut self, n: u64) -> Result<PointerValue<'ctx>, String> {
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

    /// Lower an object literal `{ "k": v, ... }` to a TAG_OBJECT ARC block:
    /// `[count: i64][cap: i64][data: i64]`. `data` points to a separate heap
    /// table of `cap` `[key, value]` pairs, so `set(obj, key, val)` can add a
    /// new key by growing that table without moving the object handle.
    /// Keys are string literals (enforced by the parser). Keys and values are
    /// retained so the block owns its elements; the result is a fresh owned
    /// press_val, so callers transfer it without an extra retain.
    pub(super) fn compile_object_literal(
        &mut self,
        pairs: &[(String, Box<Expr>)],
    ) -> Result<Repr<'ctx>, String> {
        let n = pairs.len();
        let size = self.i64.const_int((3 * 8) as u64, false);
        let payload = if self.arc_enabled {
            // ARC always uses press_arc_alloc, which prepends the ARC header; its body
            // is defined by press_rt and linked into every binary.
            let kind = self.i32.const_int(value::TAG_OBJECT as u64, false);
            let call = self
                .builder
                .build_call(
                    self.press_arc_alloc,
                    &[size.into(), kind.into()],
                    "obj_alloc",
                )
                .map_err(|e| format!("object allocation: {e}"))?;
            match call.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
                _ => return Err("press_arc_alloc did not return a payload".into()),
            }
        } else {
            // Without ARC there is no header: a zeroed block of payload bytes
            // suffices, and nothing ever frees it (same as `arr()`).
            let call = self
                .builder
                .build_call(
                    self.calloc_fn,
                    &[size.into(), self.i64.const_int(1, false).into()],
                    "obj_calloc",
                )
                .map_err(|e| format!("object allocation: {e}"))?;
            match call.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
                _ => return Err("calloc did not return a payload".into()),
            }
        };
        let i64_ptr = self.i64.ptr_type(AddressSpace::default());
        let data = match self
            .builder
            .build_bit_cast(payload, i64_ptr, "obj_data")
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        let count_slot = unsafe {
            self.builder.build_in_bounds_gep(
                self.i64,
                data,
                &[self.i64.const_int(0, false)],
                "obj_count_slot",
            )
        }.unwrap();
        self.builder
            .build_store(count_slot, self.i64.const_int(n as u64, false))
            .unwrap();
        let cap = n.max(4) as u64;
        let cap_slot = unsafe {
            self.builder.build_in_bounds_gep(
                self.i64,
                data,
                &[self.i64.const_int(1, false)],
                "obj_cap_slot",
            )
        }.unwrap();
        self.builder
            .build_store(cap_slot, self.i64.const_int(cap, false))
            .unwrap();
        // Entry table: `cap` pairs of press_val, owned by this object.
        let alloc = self
            .builder
            .build_call(
                self.malloc_fn,
                &[self.i64.const_int(cap * 16, false).into()],
                "obj_table",
            )
            .map_err(|e| e.to_string())?;
        let table_ptr = match alloc.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
            _ => return Err("malloc did not return a pointer".into()),
        };
        let table_bits = self
            .builder
            .build_ptr_to_int(table_ptr, self.i64, "obj_table_bits")
            .unwrap();
        let data_slot = unsafe {
            self.builder.build_in_bounds_gep(
                self.i64,
                data,
                &[self.i64.const_int(2, false)],
                "obj_data_slot",
            )
        }.unwrap();
        self.builder.build_store(data_slot, table_bits).unwrap();
        let table = match self
            .builder
            .build_bit_cast(table_ptr, i64_ptr, "obj_table_i64")
            .unwrap()
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => unreachable!(),
        };
        for (i, (key, value)) in pairs.iter().enumerate() {
            let key_b = self.val_string(key);
            let val_v = self.compile_expr(value)?;
            let val_b = self.as_boxed(val_v);
            let stored_val = if self.arc_enabled {
                // No aliasing: every object entry owns a deep copy of its
                // value. The key is an immutable literal and is shared.
                let owned = Self::expr_produces_owned(value);
                let copied = self.emit_copy_boxed(val_b);
                if owned {
                    self.emit_release(val_b);
                }
                self.emit_retain(key_b);
                copied
            } else {
                val_b
            };
            let key_slot = unsafe {
                self.builder.build_in_bounds_gep(
                    self.i64,
                    table,
                    &[self.i64.const_int((2 * i) as u64, false)],
                    "obj_key_slot",
                )
            }.unwrap();
            let val_slot = unsafe {
                self.builder.build_in_bounds_gep(
                    self.i64,
                    table,
                    &[self.i64.const_int((2 * i + 1) as u64, false)],
                    "obj_val_slot",
                )
            }.unwrap();
            self.builder.build_store(key_slot, key_b).unwrap();
            self.builder.build_store(val_slot, stored_val).unwrap();
        }
        let bits = self.builder.build_ptr_to_int(payload, self.i64, "obj_bits").unwrap();
        Ok(Repr::Boxed(self.val_tagged(value::TAG_OBJECT, bits)))
    }
}
