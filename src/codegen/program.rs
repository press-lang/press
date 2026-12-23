use super::*;
impl<'ctx> Codegen<'ctx> {
    pub fn apply_analysis(&mut self, analysis: Analysis) {
        self.function_bodies = analysis.function_bodies.clone();
        self.function_arity = analysis.function_arity.clone();
        self.param_kinds = analysis.param_kinds.clone();
        self.function_returns = analysis.function_returns.clone();
        self.numeric_functions = analysis.numeric_functions.clone();
        self.stolen_languages = analysis.stolen_languages.clone();
        self.tagged_functions = analysis.tagged_functions.clone();
        self.untagged_functions = analysis.untagged_functions.clone();
        self.arc_atomic = analysis.arc_atomic;
        self.analysis = Some(analysis);
        // Retain/release and array alloc/set bodies depend on the ARC flag
        // (§20): no-ops/plain when off (byte-identical to the pre-ARC
        // compiler), real when on. Only the owning unit defines them.
        if self.owns_runtime && self.press_arr_alloc.count_basic_blocks() == 0 {
            self.build_press_arr_alloc_body();
            self.build_press_arr_set_body();
        }
        if self.owns_runtime && self.press_retain.count_basic_blocks() == 0 {
            if self.arc_enabled {
                self.build_press_retain_body_arc();
                self.build_press_release_body_arc();
            } else {
                self.build_press_retain_body();
                self.build_press_release_body();
            }
        }
    }

    /// Enable ARC (plan §20) for this unit. Must be called before any
    /// lowering; the atomic-mode decision comes from the analysis when it
    /// has been applied.
    pub fn set_arc(&mut self, enabled: bool) {
        self.arc_enabled = enabled;
        if let Some(a) = &self.analysis {
            self.arc_atomic = a.arc_atomic;
        }
    }

    /// Whether this unit emits ARC retain/release.
    pub fn arc_enabled(&self) -> bool {
        self.arc_enabled
    }

    /// Declare every function of the analysis in this unit's module.
    /// Functions owned by other units become plain declarations here; this
    /// unit's own functions are declared for later body lowering.
    pub fn declare_all_functions(&mut self) -> Result<(), String> {
        let defs = self
            .analysis
            .as_ref()
            .map(|a| a.fn_defs.clone())
            .unwrap_or_default();
        for (name, params, _) in &defs {
            self.declare_function(name, params)?;
        }
        Ok(())
    }

    /// Lower the bodies of `names` (a partition unit) into this module.
    /// Names must have been declared by `declare_all_functions`.
    pub fn compile_unit_bodies(&mut self, names: &[String]) -> Result<(), String> {
        let defs: Vec<(String, Vec<String>, Expr)> = names
            .iter()
            .filter_map(|n| {
                self.analysis
                    .as_ref()
                    .and_then(|a| a.fn_defs.iter().find(|(name, _, _)| name == n))
                    .map(|(name, params, body)| (name.clone(), params.clone(), body.clone()))
            })
            .collect();
        // Deterministic: bodies are lowered in sorted-name order regardless
        // of the order the caller listed them (plan §19.3).
        let mut defs = defs;
        defs.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, params, body) in &defs {
            self.compile_function_body(name, params, body)?;
        }
        Ok(())
    }

    /// Lower the program body: callback registration, then the top-level
    /// expressions into `main`. Only the unit that synthesized `main`
    /// (unit 0) calls this; it also runs the visibility pass.
    pub fn compile_main_body(&mut self) -> Result<(), String> {
        let main = self.functions.get("main").unwrap().clone();
        let main_entry = self.ctx.append_basic_block(main.clone(), "entry");
        self.builder.position_at_end(main_entry);
        self.entry_block = Some(main_entry);
        // Register Guest ABI callbacks before any guest can call back into
        // this program. Trampolines are emitted only by the owning unit; the
        // other partition units keep declarations for their target functions.
        self.register_guest_callbacks()?;
        // Callback names must be in the host table before any call can ask the
        // plugin to invoke one, so this runs ahead of the program body.
        if !self.plugins.is_empty() {
            self.register_plugin_callbacks();
        }
        let body_lines = self
            .analysis
            .as_ref()
            .map(|a| a.body_lines.clone())
            .unwrap_or_default();
        self.builder.position_at_end(main_entry);
        if !body_lines.is_empty() {
            // Top-level expressions run for their effects; output comes only
            // from stolen languages.
            for expr in body_lines.iter() {
                self.compile_expr(expr)?;
            }
        }
        let exit_code = if let Some(server) = self.plugin_server.clone() {
            self.compile_plugin_server_entry(&server)?
        } else {
            self.i32.const_int(0, false)
        };
        let mainexit = self.ctx.append_basic_block(main.clone(), "mainexit");
        self.builder.build_unconditional_branch(mainexit).unwrap();
        self.builder.position_at_end(mainexit);
        self.builder
            .build_return(Some(&exit_code.as_basic_value_enum()))
            .ok();
        self.entry_block = None;
        Ok(())
    }

    /// Synthesize `main` if the user did not define one (unit 0 only).
    pub fn ensure_main(&mut self) {
        if self.functions.get("main").is_none() {
            let ft = self.i32.fn_type(&[], false);
            let fv = self.module.add_function("main", ft, None);
            self.functions.insert("main".to_string(), fv);
        }
    }

    /// Serial whole-program entry point (tests and `--codegen-units 1`):
    /// analyse, declare, lower every body, then `main`.
    pub fn compile_entry(&mut self, source: &str) -> Result<(), String> {
        let analysis = Analysis::analyze(source)?;
        self.apply_analysis(analysis);
        self.declare_all_functions()?;
        self.ensure_main();
        let names: Vec<String> = self
            .analysis
            .as_ref()
            .unwrap()
            .fn_defs
            .iter()
            .map(|(n, _, _)| n.clone())
            .collect();
        // Owning unit (this is the serial path): define the spawn
        // trampolines and the free helper the analysis found uses for.
        let targets = self
            .analysis
            .as_ref()
            .map(|a| a.spawn_targets.clone())
            .unwrap_or_default();
        for t in &targets {
            self.prepare_thread_thunk(t)?;
        }
        if self.analysis.as_ref().is_some_and(|a| a.uses_free)
            && self.press_arr_free.count_basic_blocks() == 0
        {
            self.build_press_arr_free_body();
        }
        self.compile_unit_bodies(&names)?;
        self.compile_main_body()?;
        self.localize_defined_symbols();
        Ok(())
    }

    pub(super) fn declare_function(
        &mut self,
        name: &str,
        params: &[String],
    ) -> Result<FunctionValue<'ctx>, String> {
        if let Some(fv) = self.functions.get(name) {
            if fv.count_basic_blocks() > 0 {
                return Err(format!("duplicate definition of function `{}`", name));
            }
            return Ok(fv.clone());
        }
        // Internal numeric functions use an unboxed f64 ABI; everything else
        // keeps the uniform press_val (i64) ABI used at foreign boundaries.
        // The decision comes from the whole-program analysis (plan §19.3);
        // fall back to computing it from the seeded tables for the serial
        // path where analysis was installed by `apply_analysis`.
        let numeric = self
            .numeric_functions
            .get(name)
            .copied()
            .unwrap_or_else(|| {
                self.function_returns.get(name) == Some(&ReprKind::Num)
                    && params.iter().enumerate().all(|(i, _)| {
                        self.param_kinds
                            .get(name)
                            .and_then(|v| v.get(i))
                            .copied()
                            .unwrap_or(ReprKind::Num)
                            == ReprKind::Num
                    })
            });
        self.numeric_functions.insert(name.to_string(), numeric);
        if !self.declared_functions.iter().any(|n| n == name) {
            self.declared_functions.push(name.to_string());
        }
        let ft = if numeric {
            let pt_meta: Vec<BasicMetadataTypeEnum<'ctx>> =
                params.iter().map(|_| self.f64.into()).collect();
            self.f64.fn_type(&pt_meta, false)
        } else {
            let pt_meta: Vec<BasicMetadataTypeEnum<'ctx>> =
                params.iter().map(|_| self.i64.into()).collect();
            self.i64.fn_type(&pt_meta, false)
        };
        let fv = self.module.add_function(name, ft, None);
        // §18.2: everything except `main` is hidden, replacing
        // `objcopy --localize-hidden` on shim objects for press's own code.
        if name != "main" {}
        self.functions.insert(name.to_string(), fv.clone());
        Ok(fv)
    }

    pub(super) fn compile_function_body(
        &mut self,
        name: &str,
        params: &[String],
        body: &Expr,
    ) -> Result<(), String> {
        let fv = self.functions.get(name).unwrap().clone();
        let entry = self.ctx.append_basic_block(fv, "entry");
        self.builder.position_at_end(entry);
        // Slots are per-function SSA values; never reuse the caller's map.
        let saved_entry = self.entry_block.replace(entry);
        let saved_slots = std::mem::take(&mut self.mutable_slots);
        let numeric = self.numeric_functions.get(name).copied().unwrap_or(false);
        let saved_current = self.current_fn.replace(name.to_string());
        let mut saved: Vec<(String, Option<Repr<'ctx>>)> = Vec::new();
        for i in 0..fv.count_params() as usize {
            let repr = match fv.get_nth_param(i as u32) {
                Some(BasicValueEnum::FloatValue(v)) => Repr::Num(v),
                Some(BasicValueEnum::IntValue(v)) => {
                    let kind = self
                        .param_kinds
                        .get(name)
                        .and_then(|v| v.get(i))
                        .copied()
                        .unwrap_or(ReprKind::Num);
                    match kind {
                        ReprKind::Num => Repr::Candidate(v),
                        ReprKind::Bool | ReprKind::Boxed => Repr::Boxed(v),
                    }
                }
                _ => return Err(format!("missing param {}", i)),
            };
            let pname = &params[i];
            let prev = self.named_values.insert(pname.clone(), repr);
            saved.push((pname.clone(), prev));
        }
        // Tail spine (§20.3/TCO): if this body has a self-call in tail
        // position, enter tail context so releases along the spine queue
        // and flush before that call. Save/restore around the body.
        let saved_tail = self.in_tail_self_call;
        let saved_queue = std::mem::take(&mut self.defer_releases);
        let saved_tail_call = self.last_tail_self_call.take();
        if self.arc_enabled && Self::has_tail_self_call(body, name) {
            self.in_tail_self_call = true;
        }
        let body_val = self.compile_expr(body)?;
        self.in_tail_self_call = saved_tail;
        self.last_tail_self_call = saved_tail_call;
        // Anything still queued here dominated no self-call (the spine ended
        // in a value, not a recursion): flush at the epilogue.
        self.flush_deferred();
        self.defer_releases = saved_queue;
        // §20.3 rule 3: the epilogue transfers ownership to the caller.
        // Skipped only where sound: (a) the body is a direct self-call —
        // the callee frame performs the transfer; (b) an `if` whose
        // non-self-call arm is provably immediate or a parameter (see
        // `epilogue_retain_skippable` for the exact rules). Elsewhere the
        // retain stays: it must not sit after a tail-recursive call
        // (constant-stack recursion is a language property), but a borrowed
        // counted value returned through an `if` still owes the caller +1.
        let skip_retain = Self::epilogue_retain_skippable(body, name, params);
        if self.arc_enabled && !numeric && !Self::expr_produces_owned(body) && !skip_retain {
            self.emit_retain(self.as_boxed(body_val));
        }
        self.function_returns
            .insert(name.to_string(), body_val.kind());
        let result = if numeric {
            self.as_num(body_val).as_basic_value_enum()
        } else {
            self.as_boxed(body_val).as_basic_value_enum()
        };
        self.builder
            .build_return(Some(&result))
            .map_err(|e| format!("return: {}", e))?;
        self.current_fn = saved_current;
        self.mutable_slots = saved_slots;
        self.entry_block = saved_entry;
        for (pname, prev) in saved {
            match prev {
                Some(p) => {
                    self.named_values.insert(pname, p);
                }
                None => {
                    self.named_values.remove(&pname);
                }
            }
        }
        Ok(())
    }

    /// Compile an expression, keeping numeric values as raw `f64` registers
    /// until they must cross an ABI boundary. No retain/release or heap calls
    /// are emitted on the numeric path.
    /// Allocate (once) or look up the entry-block slot backing `name`.
    pub(super) fn slot_for(&mut self, name: &str) -> Result<PointerValue<'ctx>, String> {
        if let Some(slot) = self.mutable_slots.get(name).copied() {
            return Ok(slot);
        }
        let entry = self
            .entry_block
            .ok_or_else(|| format!("update {} outside a function", name))?;
        let saved = self.builder.get_insert_block();
        match entry.get_first_instruction() {
            Some(first) => self.builder.position_before(&first),
            None => self.builder.position_at_end(entry),
        }
        let slot = self
            .builder
            .build_alloca(self.i64, "slot")
            .map_err(|e| format!("alloca {}: {}", name, e))?;
        if let Some(block) = saved {
            self.builder.position_at_end(block);
        }
        self.mutable_slots.insert(name.to_string(), slot);
        Ok(slot)
    }

    pub(super) fn slot_load(&self, slot: PointerValue<'ctx>) -> Result<Repr<'ctx>, String> {
        match self.builder.build_load(self.i64, slot, "slotval") {
            Ok(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
            Ok(_) => Err("mutable slot is not an i64".into()),
            Err(e) => Err(format!("slot load: {}", e)),
        }
    }
}
