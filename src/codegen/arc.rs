use super::*;
impl<'ctx> Codegen<'ctx> {
    pub(super) fn build_press_retain_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_retain, "entry");
        self.builder.position_at_end(entry);
        let arg = self.press_retain.get_first_param().unwrap();
        self.builder.build_return(Some(&arg)).unwrap();
    }

    pub(super) fn build_press_release_body(&self) {
        let entry = self.ctx.append_basic_block(self.press_release, "entry");
        self.builder.position_at_end(entry);
        self.builder.build_return(None).unwrap();
    }

    /// Variable names a `let` body may evaluate to directly (`a`,
    /// `if(c)(a)else(a)`, …). Those bindings transfer ownership to the body's
    /// result, so the let-exit release must skip them (§20.3 rule 1). A call
    /// that returns its argument (`def (id(x))(x)`) is covered by the SSA value
    /// comparison at the call site instead.
    pub(super) fn let_result_aliases(body: &Expr) -> Vec<String> {
        match body {
            Expr::Variable(name) => vec![name.clone()],
            Expr::IfCond(_, then_b, else_b) => {
                let mut out = Self::let_result_aliases(then_b);
                if let Some(e) = else_b {
                    out.extend(Self::let_result_aliases(e));
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// True when two reprs are the same boxed SSA value (an identity call
    /// hands the binding back unchanged; it must not be released at scope
    /// exit).
    pub(super) fn same_boxed(a: &Repr<'ctx>, b: &Repr<'ctx>) -> bool {
        match (a, b) {
            (Repr::Boxed(x), Repr::Boxed(y)) => x == y,
            _ => false,
        }
    }

    /// ARC retain (§20.2/§20.3): only STR/ARRAY/ERROR payloads are counted;
    /// immediates and FOREIGN/CELL handles pass through untouched. The
    /// counting mode is a compile-time constant of this unit — the atomic
    /// decision was folded into which press_rt entry point gets called.
    pub(super) fn build_press_retain_body_arc(&self) {
        let f = self.press_retain;
        let entry = self.ctx.append_basic_block(f, "entry");
        let do_blk = self.ctx.append_basic_block(f, "arc_retain_do");
        let done = self.ctx.append_basic_block(f, "arc_retain_done");
        self.builder.position_at_end(entry);
        let arg = match f.get_first_param().unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let counted = self.arc_counted_tag(arg);
        self.builder
            .build_conditional_branch(counted, do_blk, done)
            .unwrap();
        self.builder.position_at_end(do_blk);
        let p = self.payload_ptr(arg);
        let slow = if self.arc_atomic {
            self.press_retain_atomic
        } else {
            self.press_retain_local
        };
        self.builder
            .build_call(slow, &[p.into()], "arc_retain")
            .unwrap();
        self.builder.build_unconditional_branch(done).unwrap();
        self.builder.position_at_end(done);
        self.builder.build_return(Some(&arg)).unwrap();
    }

    /// ARC release (§20.2/§20.3): mirror of retain.
    pub(super) fn build_press_release_body_arc(&self) {
        let f = self.press_release;
        let entry = self.ctx.append_basic_block(f, "entry");
        let do_blk = self.ctx.append_basic_block(f, "arc_release_do");
        let done = self.ctx.append_basic_block(f, "arc_release_done");
        self.builder.position_at_end(entry);
        let arg = match f.get_first_param().unwrap() {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        };
        let counted = self.arc_counted_tag(arg);
        self.builder
            .build_conditional_branch(counted, do_blk, done)
            .unwrap();
        self.builder.position_at_end(do_blk);
        let p = self.payload_ptr(arg);
        let slow = if self.arc_atomic {
            self.press_release_atomic
        } else {
            self.press_release_local
        };
        self.builder
            .build_call(slow, &[p.into()], "arc_release")
            .unwrap();
        self.builder.build_unconditional_branch(done).unwrap();
        self.builder.position_at_end(done);
        self.builder.build_return(None).unwrap();
    }

    /// Deep-copy one boxed value (`press_value_copy`). The runtime returns a
    /// fresh owned value; immediates and handles pass through unchanged.
    pub(super) fn emit_copy_boxed(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        if !self.arc_enabled {
            return v;
        }
        let call = self
            .builder
            .build_call(self.press_value_copy, &[v.into()], "value_copy")
            .unwrap();
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(copy)) => copy,
            _ => unreachable!("press_value_copy did not return a press_val"),
        }
    }

    /// Emit a retain of a boxed value (ARC is always enabled). The runtime
    /// body tag-checks, so immediates are safe to pass.
    pub(super) fn emit_retain(&self, v: IntValue<'ctx>) {
        if self.arc_enabled {
            self.builder
                .build_call(self.press_retain, &[v.into()], "arc_retain")
                .unwrap();
        }
    }

    /// Emit a release of a boxed value (ARC is always enabled). The runtime
    pub(super) fn emit_release(&mut self, v: IntValue<'ctx>) {
        if !self.arc_enabled {
            return;
        }
        // Tail context: queue the release instead of emitting it, so it can
        // be flushed *before* the tail self-call (see `flush_deferred`).
        // Emitting after the call would pin a frame per iteration.
        if self.in_tail_ctx() {
            self.defer_releases.push(v);
        } else {
            self.builder
                .build_call(self.press_release, &[v.into()], "arc_release")
                .unwrap();
        }
    }

    /// Whether release deferral is active: inside the tail spine of the
    /// current function (if arms / let bodies / blocks along the path to the
    /// function's result).
    pub(super) fn in_tail_ctx(&self) -> bool {
        self.arc_enabled && self.in_tail_self_call
    }

    /// Scope marker for release deferral: returns the queue depth at entry.
    /// `restore_defer` then either keeps the releases queued (tail spine
    /// continues) or flushes them at the current position (scope exit).
    pub(super) fn mark_defer(&self) -> usize {
        self.defer_releases.len()
    }

    /// Flush queued releases from `from..` at the current insertion point.
    pub(super) fn flush_deferred_from(&mut self, from: usize) {
        let pending: Vec<IntValue<'ctx>> = self.defer_releases.drain(from..).collect();
        for v in pending {
            self.builder
                .build_call(self.press_release, &[v.into()], "arc_release_flush")
                .unwrap();
        }
    }

    /// Flush every queued release at the current insertion point.
    pub(super) fn flush_deferred(&mut self) {
        self.flush_deferred_from(0);
    }

    /// Flush queued releases by inserting them immediately before the
    /// recorded tail self-call. Used when a scope exit (let binding
    /// release) is compiled *after* the tail self-call was emitted — e.g.
    /// a `let` wrapping an `if` whose arm recurses: the release is queued
    /// at let-exit, in the merge block, but the value it references was
    /// defined before the branch must dominate the call. Inserting before
    /// the recorded instruction (identity match, not a name scan — LLVM
    /// renames repeated call names) keeps TCO. Returns true on insertion.
    pub(super) fn flush_deferred_before_last_self_call(&mut self) -> bool {
        if self.defer_releases.is_empty() {
            return false;
        }
        let call_inst = match self.last_tail_self_call {
            Some(c) => c,
            None => return false,
        };
        let pending: Vec<IntValue<'ctx>> = std::mem::take(&mut self.defer_releases);
        let saved_block = self.builder.get_insert_block().unwrap();
        self.builder.position_before(&call_inst);
        for v in pending {
            self.builder
                .build_call(self.press_release, &[v.into()], "arc_release_tail")
                .unwrap();
        }
        self.builder.position_at_end(saved_block);
        true
    }

    /// True when the arm that just finished ended in the recorded tail
    /// self-call: that instruction's parent block is the current block,
    /// and no call to anything else was emitted after it there. (Parent
    /// equality alone is not enough — a non-tail sibling call in the same
    /// block after an inner self-call must not be mistaken for one.)
    pub(super) fn block_ends_with_tail_self_call(&self) -> bool {
        use inkwell::values::{AsValueRef, InstructionOpcode::Call};
        let call_inst = match self.last_tail_self_call {
            Some(c) => c,
            None => return false,
        };
        let blk = match self.builder.get_insert_block() {
            Some(b) => b,
            None => return false,
        };
        if call_inst.get_parent() != Some(blk) {
            return false;
        }
        // The recorded call must be the block's LAST call (identity via
        // value ref): anything emitted after it in this block means the
        // spine continued past the recursion (e.g. a let-exit release
        // already flushed elsewhere) — don't re-insert.
        let target_ref = call_inst.as_value_ref();
        let mut last_is_tail = false;
        for inst in blk.get_instructions() {
            if inst.get_opcode() == Call {
                last_is_tail = inst.as_value_ref() == target_ref;
            }
        }
        last_is_tail
    }

    /// Back-compat alias used by the let-exit path: true when this block
    /// ends with the recorded tail self-call (see above).
    pub(super) fn cur_block_ends_with_self_call(&self) -> bool {
        self.block_ends_with_tail_self_call()
    }

    /// Does `body` contain a call to `fn_name` in tail position (through
    /// if arms, let bodies, and block tails)? Used to enter the ARC tail
    /// context at function entry.
    pub(super) fn has_tail_self_call(body: &Expr, fn_name: &str) -> bool {
        match body {
            Expr::FunctionCall(c, _) => c == fn_name,
            Expr::Return(e) => Self::has_tail_self_call(e, fn_name),
            Expr::IfCond(_, t, e) => {
                Self::has_tail_self_call(t, fn_name)
                    || e.as_ref()
                        .is_some_and(|e| Self::has_tail_self_call(e, fn_name))
            }
            Expr::Let { body, .. } => Self::has_tail_self_call(body, fn_name),
            Expr::Block(items) => items
                .last()
                .is_some_and(|e| Self::has_tail_self_call(e, fn_name)),
            _ => false,
        }
    }

    /// True when the epilogue retain may be skipped without underflowing a
    /// counted block (see the call site): a direct self-call, or an `if`
    /// whose every arm is either a self-call or provably immediate.
    /// `params` is the *current* function's parameter list; a variable arm
    /// naming anything other than a parameter is treated conservatively
    /// (not skippable), and immediate means number/bool/null literals and
    /// numeric-producing expressions over immediates (arithmetic on
    /// numeric-typed operands — approximated syntactically).
    pub(super) fn epilogue_retain_skippable(body: &Expr, fn_name: &str, params: &[String]) -> bool {
        fn is_self(e: &Expr, f: &str) -> bool {
            matches!(e, Expr::FunctionCall(c, _) if c == f)
        }
        // "No retain owed" arms: number/bool/null literals; arithmetic over
        // such (a number result); and a bare parameter reference — counted
        // parameters are borrowed from the caller, whose slot owns the +1,
        // so returning one needs no extra retain *when the recursion passes
        // the same count through*. NOTE: a parameter arm is skippable only
        // because in a self-recursive `if`, the base case returns a param
        // unchanged on the final frame and the value escapes to the
        // original caller, who counted it — the +1 transfers transitively.
        fn no_retain_owed(e: &Expr, params: &[String]) -> bool {
            match e {
                Expr::Number(_) | Expr::Boolean(_) | Expr::Null => true,
                Expr::Variable(n) => params.iter().any(|p| p == n),
                // Arithmetic over no-retain-owed operands: a number result
                // (immediate) — except `+` on boxed operands could be a
                // Candidate in this codegen; comparisons yield Bool. Treat
                // any BinaryOp whose operands are literals/params as owed
                // only if it could produce a counted value: it cannot —
                // numeric ops produce numbers, comparisons bools.
                Expr::BinaryOp { left, right, .. } => {
                    no_retain_owed(left, params) && no_retain_owed(right, params)
                }
                Expr::Neg(e) => no_retain_owed(e, params),
                Expr::IfCond(_, t, e) => {
                    no_retain_owed(t, params)
                        && e.as_ref().is_none_or(|e| no_retain_owed(e, params))
                }
                _ => false,
            }
        }
        match body {
            Expr::FunctionCall(c, _) if c == fn_name => true,
            Expr::Return(inner) => Self::epilogue_retain_skippable(inner, fn_name, params),
            Expr::IfCond(_, t, e) => {
                let arm_ok = |a: &Expr| is_self(a, fn_name) || no_retain_owed(a, params);
                arm_ok(t) && e.as_ref().is_none_or(|e| arm_ok(e))
            }
            _ => false,
        }
    }

    /// Does this expression produce a fresh owned (+1) boxed value?
    /// Under the §20.3 ownership rules: `arr(...)`, foreign/plugin calls,
    /// and press function calls (returns are owned by convention). String
    /// literals count as owned-but-immortal (release is a no-op for them).
    /// Variables, params, `get`/`set` results and slot loads are borrowed.
    pub(super) fn expr_produces_owned(expr: &Expr) -> bool {
        match expr {
            Expr::String(_)
            | Expr::Object(_)
            | Expr::ForeignCall { .. } => true,
            Expr::FunctionCall(name, _) => !matches!(
                name.as_str(),
                "len"
                    | "get"
                    | "set"
                    | "free"
                    | "spawn"
                    | "join"
                    | "band"
                    | "bor"
                    | "bxor"
                    | "bnot"
                    | "shl"
                    | "shr"
                    | "hash"
            ),
            Expr::Let { body, .. } => Self::expr_produces_owned(body),
            Expr::Block(items) => items.last().is_some_and(Self::expr_produces_owned),
            Expr::IfCond(_, t, e) => {
                Self::expr_produces_owned(t)
                    && e.as_ref().is_some_and(|b| Self::expr_produces_owned(b))
            }
            Expr::Try { body, .. } => Self::expr_produces_owned(body),
            Expr::Return(e) | Expr::Neg(e) => Self::expr_produces_owned(e),
            Expr::Update { .. } => false,
            Expr::Number(_)
            | Expr::Boolean(_)
            | Expr::Null
            | Expr::Variable(_)
            | Expr::Steal { .. }
            | Expr::Use { .. }
            | Expr::TagDef(_)
            | Expr::Import { .. }
            | Expr::Loop { .. }
            | Expr::BinaryOp { .. }
            | Expr::FunctionDef(..)
            | Expr::TaggedFunctionDef { .. } => false,
        }
    }

    /// ARC copies a foreign-owned STR/ERROR result into a press
    /// ARC block (§20/§5.1). Other tags pass through. Null payload (error
    /// without message) passes through — release treats null as no-op, and
    /// `arc_counted_tag` still matches tag ERROR but the press_rt entry
    /// points null-check before touching a header.
    pub(super) fn arc_wrap_foreign_result(&self, v: IntValue<'ctx>, name: &str) -> IntValue<'ctx> {
        if !self.arc_enabled {
            return v;
        }
        let parent = self
            .builder
            .get_insert_block()
            .unwrap()
            .get_parent()
            .unwrap();
        let entry_blk = self.builder.get_insert_block().unwrap();
        let wrap = self
            .ctx
            .append_basic_block(parent.clone(), &format!("{}_arcwrap", name));
        let done = self
            .ctx
            .append_basic_block(parent, &format!("{}_arcdone", name));
        let is_str = self.is_tag(v, value::TAG_STR);
        let is_err = self.is_tag(v, value::TAG_ERROR);
        let either = self
            .builder
            .build_or(is_str, is_err, "arcwrap_tag")
            .unwrap();
        self.builder
            .build_conditional_branch(either, wrap, done)
            .unwrap();
        self.builder.position_at_end(wrap);
        let p = self.payload_ptr(v);
        let is_null = self.builder.build_is_null(p, "arcwrap_null").unwrap();
        let was_err = self.is_tag(v, value::TAG_ERROR);
        let kind = match self
            .builder
            .build_select(
                was_err,
                self.i32.const_int(value::TAG_ERROR as u64, false),
                self.i32.const_int(value::TAG_STR as u64, false),
                "arcwrap_kind",
            )
            .unwrap()
        {
            BasicValueEnum::IntValue(k) => k,
            _ => unreachable!("arcwrap kind is not an i32"),
        };
        let copied = self
            .builder
            .build_call(
                self.press_arc_copy_cstr,
                &[p.into(), kind.into()],
                "arcwrap_copy",
            )
            .unwrap();
        let copied_ptr = match copied.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::PointerValue(cp)) => cp,
            _ => unreachable!("press_arc_copy_cstr did not return a pointer"),
        };
        let copied_bits = self
            .builder
            .build_ptr_to_int(copied_ptr, self.i64, "arcwrap_bits")
            .unwrap();
        let tag = match self
            .builder
            .build_select(
                was_err,
                self.tag_const(value::TAG_ERROR, 0),
                self.tag_const(value::TAG_STR, 0),
                "arcwrap_tagv",
            )
            .unwrap()
        {
            BasicValueEnum::IntValue(t) => t,
            _ => unreachable!("arcwrap tag is not an i64"),
        };
        let wrapped = self
            .builder
            .build_or(tag, copied_bits, "arcwrapped")
            .unwrap();
        // Null payload: keep the original value (no header to read).
        let chosen = self
            .builder
            .build_select(is_null, v, wrapped, "arcwrap_pick")
            .unwrap();
        self.builder.build_unconditional_branch(done).unwrap();
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.i64, "arc_result").unwrap();
        phi.add_incoming(&[(&v, entry_blk), (&chosen, wrap)]);
        phi.as_basic_value().into_int_value()
    }

    /// True when `v` carries a refcounted payload (STR/ARRAY/ERROR).
    /// Must exclude numbers explicitly: a raw tag-nibble compare matches
    /// ordinary f64 bit patterns for some magnitudes.
    pub(super) fn arc_counted_tag(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        let not_num = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                self.builder
                    .build_and(v, self.i64.const_int(value::NAN_MASK, false), "arc_nm")
                    .unwrap(),
                self.i64.const_int(value::NAN_MASK, false),
                "arc_notnum",
            )
            .unwrap();
        let is_str = self.is_tag(v, value::TAG_STR);
        let is_arr = self.is_tag(v, value::TAG_ARRAY);
        let is_obj = self.is_tag(v, value::TAG_OBJECT);
        let is_err = self.is_tag(v, value::TAG_ERROR);
        let a = self.builder.build_or(is_str, is_arr, "arc_t1").unwrap();
        let b = self.builder.build_or(a, is_obj, "arc_t2").unwrap();
        let c = self.builder.build_or(b, is_err, "arc_t3").unwrap();
        self.builder.build_and(not_num, c, "arc_counted").unwrap()
    }
}
