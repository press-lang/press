use super::*;
impl<'ctx> Codegen<'ctx> {
    pub(super) fn compile_expr(&mut self, expr: &Expr) -> Result<Repr<'ctx>, String> {
        match expr {
            Expr::Number(n) => Ok(Repr::Num(self.f64.const_float(*n))),
            Expr::String(s) => Ok(Repr::Boxed(self.val_string(s))),
            Expr::Boolean(b) => Ok(Repr::Bool(self.i1.const_int(*b as u64, false))),
            Expr::Null => Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0))),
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
                // §20.3 rule 2: retain the new value (or take transfer of a
                // fresh one), then release the slot's old value.
                if self.arc_enabled {
                    if !Self::expr_produces_owned(value) {
                        self.emit_retain(boxed);
                    }
                    if let Ok(BasicValueEnum::IntValue(old)) =
                        self.builder.build_load(self.i64, slot, "upd_old")
                    {
                        self.emit_release(old);
                    }
                }
                self.builder
                    .build_store(slot, boxed)
                    .map_err(|e| format!("update {}: {}", name, e))?;
                Ok(Repr::Boxed(boxed))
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
}
