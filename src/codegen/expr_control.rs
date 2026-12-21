use super::*;
impl<'ctx> Codegen<'ctx> {
    pub(super) fn compile_let(
        &mut self,
        bindings: &[crate::expr::LetBinding],
        body: &Expr,
    ) -> Result<Repr<'ctx>, String> {
        let null = Repr::Boxed(self.tag_const(value::TAG_NULL, 0));
        let mut saved: Vec<(String, Option<Repr<'ctx>>)> = Vec::new();
        // A `let` binding shadows mutable storage too, otherwise an
        // update inside the let would write the outer variable.
        let mut saved_slots: Vec<(String, Option<PointerValue<'ctx>>)> = Vec::new();
        for b in bindings {
            let prev = self.named_values.insert(b.name.clone(), null);
            saved.push((b.name.clone(), prev));
            saved_slots.push((b.name.clone(), self.mutable_slots.remove(&b.name)));
        }
        for b in bindings.iter() {
            let v = match &b.default {
                Some(d) => self.compile_expr(d)?,
                None => null,
            };
            // No aliasing: a let binding owns an independent copy of its
            // value. The runtime copy is fresh (+1); a fresh temporary
            // original is released, a borrowed original is left alone.
            let v = if self.arc_enabled {
                let owned = match &b.default {
                    Some(d) => Self::expr_produces_owned(d),
                    None => false,
                };
                match v {
                    Repr::Boxed(iv) => {
                        let copy = self.emit_copy_boxed(iv);
                        if owned {
                            self.emit_release(iv);
                        }
                        Repr::Boxed(copy)
                    }
                    other => {
                        if !owned {
                            self.emit_retain(self.as_boxed(other));
                        }
                        other
                    }
                }
            } else {
                v
            };
            self.named_values.insert(b.name.clone(), v);
        }
        // Let-body defaults are evaluated in the enclosing context;
        // the body itself stays on the tail spine. The bindings'
        // own releases queue (tail) or emit — flushed by the tail
        // self-call, or at function epilogue.
        let result = self.compile_expr(body)?;
        // §20.3 rule 1: when the body's result *is* a binding, the
        // binding's reference moves to the result. Releasing it here
        // would free a value that escapes the scope (use-after-free;
        // `--debug` poisoning makes it visible).
        let escaped = if self.arc_enabled {
            Self::let_result_aliases(body)
        } else {
            Vec::new()
        };
        // §20.3: leaving the let scope releases each binding once
        // (the body's result is returned by value, transferred).
        // In tail context these queue; if the body already emitted
        // a tail self-call, insert the releases before it.
        if self.arc_enabled {
            for b in bindings.iter() {
                if escaped.iter().any(|name| name == &b.name) {
                    continue;
                }
                if let Some(cur) = self.named_values.get(&b.name).copied() {
                    if Self::same_boxed(&result, &cur) {
                        continue;
                    }
                    self.emit_release(self.as_boxed(cur));
                }
            }
            // The recorded tail call may be in a predecessor arm
            // block (this merge position is where let-exit lands);
            // insertion-before-instruction is block-agnostic.
            if self.in_tail_ctx() && self.last_tail_self_call.is_some() {
                self.flush_deferred_before_last_self_call();
            }
        }
        for (name, prev) in saved {
            match prev {
                Some(p) => {
                    self.named_values.insert(name, p);
                }
                None => {
                    self.named_values.remove(&name);
                }
            }
        }
        for (name, prev) in saved_slots {
            match prev {
                Some(slot) => {
                    self.mutable_slots.insert(name, slot);
                }
                None => {
                    self.mutable_slots.remove(&name);
                }
            }
        }
        Ok(result)
    }

    pub(super) fn compile_if(
        &mut self,
        cond: &Expr,
        then_b: &Expr,
        else_b: Option<&Expr>,
    ) -> Result<Repr<'ctx>, String> {
        // Condition is not tail; arms stay on the spine. Releases
        // queued in the condition (none should outlive it) flush
        // before the branch.
        let cond_tail = std::mem::replace(&mut self.in_tail_self_call, false);
        let c = self.compile_condition(cond)?;
        self.in_tail_self_call = cond_tail;
        self.flush_deferred();
        // Decide the phi representation statically so each arm can be
        // coerced in its own predecessor block, not in the merge.
        let env: HashMap<String, ReprKind> = self
            .named_values
            .iter()
            .map(|(k, v)| (k.clone(), v.kind()))
            .collect();
        let then_kind = self.infer_kind(then_b, &env);
        let else_kind = else_b
            .map(|b| self.infer_kind(b, &env))
            .unwrap_or(ReprKind::Boxed);
        let common = Self::join_kinds(then_kind, else_kind);
        let func = self
            .builder
            .get_insert_block()
            .unwrap()
            .get_parent()
            .unwrap();
        let then_blk = self.ctx.append_basic_block(func.clone(), "then");
        let else_blk = self.ctx.append_basic_block(func.clone(), "else");
        let merge = self.ctx.append_basic_block(func, "ifmerge");
        self.builder
            .build_conditional_branch(c, then_blk, else_blk)
            .map_err(|e| e.to_string())?;
        let then_mark = self.mark_defer();
        self.builder.position_at_end(then_blk);
        let then_repr = self.compile_expr(then_b)?;
        // Releases queued in this arm that were not consumed by a
        // tail self-call must land before the merge branch.
        if self.in_tail_ctx() {
            // Arm ended in a self-call: insert the WHOLE queue
            // (outer scopes included — they dominate this arm and
            // must precede the call) before it. Ended in a value:
            // only arm-local entries flush here; outer entries stay
            // queued for the merge (the other arm may recurse, and
            // lets enclosing this if flush at their own exits).
            if self.last_tail_self_call.is_some() {
                self.flush_deferred_before_last_self_call();
            } else {
                let base = then_mark.min(self.defer_releases.len());
                self.flush_deferred_from(base);
            }
        }
        let then_val = match common {
            ReprKind::Num => self.as_num(then_repr).as_basic_value_enum(),
            ReprKind::Bool => self.as_bool(then_repr).as_basic_value_enum(),
            ReprKind::Boxed => self.as_boxed(then_repr).as_basic_value_enum(),
        };
        self.builder
            .build_unconditional_branch(merge)
            .map_err(|e| e.to_string())?;
        // The arm may itself lower to several blocks (nested ifs end
        // in their own merge); the phi must name the block that
        // actually branches to `merge`, not the arm entry block.
        let then_end = self.builder.get_insert_block().unwrap();
        let else_mark = self.mark_defer();
        self.builder.position_at_end(else_blk);
        // A missing `else` still gets its own block so the null result is
        // materialized there instead of after the then-branch terminator.
        let ev = match else_b {
            Some(fb) => {
                let fb_repr = self.compile_expr(fb)?;

                if self.in_tail_ctx() {
                    if self.last_tail_self_call.is_some() {
                        self.flush_deferred_before_last_self_call();
                    } else {
                        let m = else_mark.min(self.defer_releases.len());
                        self.flush_deferred_from(m);
                    }
                }
                let v = match common {
                    ReprKind::Num => self.as_num(fb_repr).as_basic_value_enum(),
                    ReprKind::Bool => self.as_bool(fb_repr).as_basic_value_enum(),
                    ReprKind::Boxed => self.as_boxed(fb_repr).as_basic_value_enum(),
                };
                self.builder
                    .build_unconditional_branch(merge)
                    .map_err(|e| e.to_string())?;
                v
            }
            None => {
                let v = match common {
                    ReprKind::Bool => self.i1.const_int(0, false).as_basic_value_enum(),
                    ReprKind::Num => self.f64.const_float(0.0).as_basic_value_enum(),
                    ReprKind::Boxed => {
                        self.tag_const(value::TAG_NULL, 0).as_basic_value_enum()
                    }
                };
                self.builder
                    .build_unconditional_branch(merge)
                    .map_err(|e| e.to_string())?;
                v
            }
        };
        let else_end = self.builder.get_insert_block().unwrap();
        self.builder.position_at_end(merge);
        let phi_ty: BasicTypeEnum<'ctx> = match common {
            ReprKind::Num => self.f64.into(),
            ReprKind::Bool => self.i1.into(),
            ReprKind::Boxed => self.i64.into(),
        };
        let phi = self
            .builder
            .build_phi(phi_ty, "ifphi")
            .map_err(|e| e.to_string())?;
        phi.add_incoming(&[(&then_val, then_end), (&ev, else_end)]);
        match (common, phi.as_basic_value()) {
            (ReprKind::Num, BasicValueEnum::FloatValue(v)) => Ok(Repr::Num(v)),
            (ReprKind::Bool, BasicValueEnum::IntValue(v)) => Ok(Repr::Bool(v)),
            (ReprKind::Boxed, BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
            _ => unreachable!("if phi type mismatch"),
        }
    }

    pub(super) fn compile_try(
        &mut self,
        body: &Expr,
        handler: &Expr,
    ) -> Result<Repr<'ctx>, String> {
        let b = self.compile_expr(body)?;
        let b_boxed = self.as_boxed(b);
        let is_err = self.is_tag(b_boxed, value::TAG_ERROR);
        let func = self
            .builder
            .get_insert_block()
            .unwrap()
            .get_parent()
            .unwrap();
        let catch_blk = self.ctx.append_basic_block(func.clone(), "catch");
        let merge = self.ctx.append_basic_block(func, "trymerge");
        self.builder
            .build_conditional_branch(is_err, catch_blk, merge)
            .map_err(|e| e.to_string())?;
        let normal_end = self.builder.get_insert_block().unwrap();

        self.builder.position_at_end(catch_blk);
        // The error payload is already a C string; re-tag it so the
        // handler sees a normal press string. No payload means the
        // shim could not supply a message.
        let payload = self.payload(b_boxed);
        let msg_ptr = self
            .builder
            .build_int_to_ptr(payload, self.i8_ptr, "err_ptr")
            .map_err(|e| e.to_string())?;
        let no_msg = self
            .builder
            .build_is_null(msg_ptr, "err_null")
            .map_err(|e| e.to_string())?;
        let fallback = self.val_string("press error");
        let tagged = self.val_tagged(value::TAG_STR, payload);
        let err_val = self
            .builder
            .build_select(no_msg, fallback, tagged, "err_msg")
            .map_err(|e| e.to_string())?
            .into_int_value();
        let prev = self
            .named_values
            .insert("err".to_string(), Repr::Boxed(err_val));
        let h = self.compile_expr(handler)?;
        let h_boxed = self.as_boxed(h);
        self.builder
            .build_unconditional_branch(merge)
            .map_err(|e| e.to_string())?;
        let catch_end = self.builder.get_insert_block().unwrap();
        match prev {
            Some(p) => {
                self.named_values.insert("err".to_string(), p);
            }
            None => {
                self.named_values.remove("err");
            }
        }

        self.builder.position_at_end(merge);
        let phi = self
            .builder
            .build_phi(self.i64, "tryphi")
            .map_err(|e| e.to_string())?;
        phi.add_incoming(&[(&b_boxed, normal_end), (&h_boxed, catch_end)]);
        Ok(Repr::Boxed(phi.as_basic_value().into_int_value()))
    }

    pub(super) fn compile_loop(
        &mut self,
        condition: &Expr,
        body: &Expr,
    ) -> Result<Repr<'ctx>, String> {
        // Names written anywhere in the loop must have storage before
        // the first condition evaluation. Variables already updated
        // outside the loop keep their slot and current value; a new
        // one starts from its binding (or null).
        let mut updated = BTreeSet::new();
        collect_updates(condition, &mut updated);
        collect_updates(body, &mut updated);
        for name in &updated {
            if self.mutable_slots.contains_key(name) {
                continue;
            }
            let slot = self.slot_for(name)?;
            let init = match self.named_values.get(name).copied() {
                Some(r) => self.as_boxed(r),
                None => self.tag_const(value::TAG_NULL, 0),
            };
            self.builder
                .build_store(slot, init)
                .map_err(|e| format!("loop init {}: {}", name, e))?;
        }
        let func = self
            .builder
            .get_insert_block()
            .unwrap()
            .get_parent()
            .unwrap();
        let header = self.ctx.append_basic_block(func.clone(), "loopheader");
        let body_blk = self.ctx.append_basic_block(func.clone(), "loopbody");
        let exit = self.ctx.append_basic_block(func, "loopexit");
        self.builder
            .build_unconditional_branch(header)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(header);
        let c = self.compile_condition(condition)?;
        self.builder
            .build_conditional_branch(c, body_blk, exit)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(body_blk);
        // Loop bodies are never on the tail spine: the body's
        // discards land before the back-edge branch.
        let saved_body_tail = std::mem::replace(&mut self.in_tail_self_call, false);
        let loop_val = self.compile_expr(body)?;
        self.flush_deferred();
        self.in_tail_self_call = saved_body_tail;
        // The loop discards its body's value each iteration (§20.3
        // rule 1): release a fresh temporary, keep borrowed homes.
        if self.arc_enabled && Self::expr_produces_owned(body) {
            self.emit_release(self.as_boxed(loop_val));
        }
        self.builder
            .build_unconditional_branch(header)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(exit);
        Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0)))
    }
}
