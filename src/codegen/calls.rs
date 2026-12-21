use super::*;
impl<'ctx> Codegen<'ctx> {
    /// Define `press_arr_free` now (owning unit, when the analysis found a
    /// `free(...)` call). Other units leave it declared.
    pub fn prepare_free_helper(&mut self) {
        if self.press_arr_free.count_basic_blocks() == 0 {
            let saved = self.builder.get_insert_block();
            self.build_press_arr_free_body();
            if let Some(block) = saved {
                self.builder.position_at_end(block);
            }
        }
    }

    /// Build (once) the C-ABI trampoline that a pthread runs: take the boxed
    /// argument, call the target with the ABI it was declared with, free the
    /// argument box, return null.
    /// Build (owning unit) or declare (other units) the trampoline for
    /// `name`. Only unit 0 defines it — a duplicate hidden definition in
    /// two objects is a link error (§19.3 option A, verified).
    pub fn prepare_thread_thunk(&mut self, name: &str) -> Result<FunctionValue<'ctx>, String> {
        self.thread_thunk(name)
    }

    pub(super) fn thread_thunk(&mut self, name: &str) -> Result<FunctionValue<'ctx>, String> {
        if let Some(thunk) = self.thread_thunks.get(name).copied() {
            return Ok(thunk);
        }
        if !self.owns_runtime {
            // Declare-only: unit 0 defines this trampoline.
            let thunk_ty = self.i8_ptr.fn_type(&[self.i8_ptr.into()], false);
            let thunk = self
                .module
                .add_function(&format!("press_thread_{}", name), thunk_ty, None);
            if !self.functions.contains_key(name) {
                return Err(format!("spawn(): unknown function `{}`", name));
            }
            self.thread_thunks.insert(name.to_string(), thunk);
            return Ok(thunk);
        }
        let target = self
            .functions
            .get(name)
            .cloned()
            .ok_or_else(|| format!("spawn(): unknown function `{}`", name))?;
        let thunk_ty = self.i8_ptr.fn_type(&[self.i8_ptr.into()], false);
        let thunk = self
            .module
            .add_function(&format!("press_thread_{}", name), thunk_ty, None);
        let saved = self.builder.get_insert_block();
        let entry = self.ctx.append_basic_block(thunk, "entry");
        self.builder.position_at_end(entry);
        let raw = match thunk.get_nth_param(0) {
            Some(BasicValueEnum::PointerValue(p)) => p,
            _ => return Err("thread thunk argument is not a pointer".into()),
        };
        let boxed = self
            .builder
            .build_load(self.i64, raw, "thread_arg")
            .map_err(|e| e.to_string())?
            .into_int_value();
        if self.numeric_functions.get(name).copied().unwrap_or(false) {
            let f = self
                .builder
                .build_bit_cast(boxed, self.f64, "thread_argf")
                .map_err(|e| e.to_string())?
                .into_float_value();
            self.builder
                .build_call(target, &[f.into()], "thread_call")
                .map_err(|e| e.to_string())?;
        } else {
            self.builder
                .build_call(target, &[boxed.into()], "thread_call")
                .map_err(|e| e.to_string())?;
        }
        if self.arc_enabled {
            self.emit_release(boxed);
        }
        self.builder
            .build_call(self.free_fn, &[raw.into()], "thread_free_arg")
            .map_err(|e| e.to_string())?;
        let null = self.i8_ptr.const_null();
        self.builder
            .build_return(Some(&null.as_basic_value_enum()))
            .map_err(|e| e.to_string())?;
        if let Some(block) = saved {
            self.builder.position_at_end(block);
        }
        self.thread_thunks.insert(name.to_string(), thunk);
        Ok(thunk)
    }

    /// `spawn(f, arg)` / `join(handle)`. Handles are `TAG_CELL` payloads that
    /// own a small malloc block holding the `pthread_t`. State is shared by
    /// passing an array; `join` is the synchronization point.
    pub(super) fn compile_thread_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        match name {
            "spawn" => {
                if cfg!(target_os = "windows") {
                    return Err(
                        "spawn() is not supported on Windows yet (pthreads are not available)"
                            .to_string(),
                    );
                }
                if args.len() != 2 {
                    return Err(format!("spawn() takes 2 args, got {}", args.len()));
                }
                let fname = match &args[0] {
                    Expr::Variable(n) => n.clone(),
                    _ => {
                        return Err(
                            "spawn() expects a press function name as its first argument".into(),
                        )
                    }
                };
                if !self.functions.contains_key(&fname) {
                    return Err(format!("spawn(): unknown function `{}`", fname));
                }
                if self.function_arity.get(&fname).copied().unwrap_or(0) != 1 {
                    return Err("spawn(): target must take exactly one argument".into());
                }
                if let Some(body) = self.function_bodies.get(&fname).cloned() {
                    if let Some(lang) =
                        expr_first_foreign(&body, &self.function_bodies, &mut BTreeSet::new())
                    {
                        // §3.4 / D2: serialized shims take their own lock on
                        // every call (the Lua shim's `Mutex<Runtime>`), so a
                        // spawn fan-out over them is race-free. `none` and
                        // unknown languages keep the compile-time rejection;
                        // `free` (wasm per-instance) is only safe once the
                        // shim actually instantiates per thread, which no
                        // shim yet does — rejected until then. Never a race.
                        let thread_class = crate::ecosystem::resolve_language(&lang)
                            .map(|def| def.thread_class().to_string())
                            .unwrap_or_else(|_| "none".to_string());
                        if thread_class != "serialized" && thread_class != "free" {
                            return Err(format!(
                                "spawn(): `{}` reaches a foreign call (@{}); shims are process-global and not thread-safe (threadsafe class `{thread_class}` in ecosystems/{}.toml; serialized and free lanes are allowed, others are rejected)",
                                fname, lang, lang
                            ));
                        }
                        if self.arc_enabled {
                            // Foreign results cross the boundary as copies
                            // under ARC; spawned threads sharing the shim
                            // still serialize on its lock. Nothing extra to
                            // emit here — the lock lives in the shim.
                        }
                    }
                }
                let r = self.compile_expr(&args[1])?;
                let boxed = self.as_boxed(r);
                // No aliasing: the thread gets its own deep copy.
                let boxed = if self.arc_enabled {
                    self.emit_copy_boxed(boxed)
                } else {
                    boxed
                };
                let arg_ptr = self.malloc_bytes(8)?;
                self.builder
                    .build_store(arg_ptr, boxed)
                    .map_err(|e| e.to_string())?;
                // 64 bytes is comfortably larger than pthread_t on every
                // supported host.
                let out_ptr = self.malloc_bytes(64)?;
                let thunk = self.thread_thunk(&fname)?;
                let thunk_ptr = thunk.as_global_value().as_pointer_value();
                let null = self.i8_ptr.const_null();
                self.builder
                    .build_call(
                        self.pthread_create,
                        &[
                            out_ptr.into(),
                            null.into(),
                            thunk_ptr.into(),
                            arg_ptr.into(),
                        ],
                        "pthread_create",
                    )
                    .map_err(|e| e.to_string())?;
                let bits = self
                    .builder
                    .build_ptr_to_int(out_ptr, self.i64, "thread_bits")
                    .map_err(|e| e.to_string())?;
                Ok(Repr::Boxed(self.val_tagged(value::TAG_CELL, bits)))
            }
            "join" => {
                if args.len() != 1 {
                    return Err(format!("join() takes 1 arg, got {}", args.len()));
                }
                let r = self.compile_expr(&args[0])?;
                let handle = self.as_boxed(r);
                let func = self
                    .builder
                    .get_insert_block()
                    .unwrap()
                    .get_parent()
                    .unwrap();
                let join_blk = self.ctx.append_basic_block(func.clone(), "thread_join");
                let done = self.ctx.append_basic_block(func, "thread_done");
                let is_thread = self.is_tag(handle, value::TAG_CELL);
                self.builder
                    .build_conditional_branch(is_thread, join_blk, done)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(join_blk);
                let p = self.payload_ptr(handle);
                // pthread_join takes the pthread_t by value while
                // pthread_create takes a pointer to it; both are one machine
                // word on every supported host, so load the stored value and
                // pass its bits through the pointer-typed parameter.
                let tid = self
                    .builder
                    .build_load(self.i64, p, "thread_tid")
                    .map_err(|e| e.to_string())?
                    .into_int_value();
                let tid_ptr = self
                    .builder
                    .build_int_to_ptr(tid, self.i8_ptr, "thread_tid_ptr")
                    .map_err(|e| e.to_string())?;
                let null = self.i8_ptr.const_null();
                self.builder
                    .build_call(
                        self.pthread_join,
                        &[tid_ptr.into(), null.into()],
                        "pthread_join",
                    )
                    .map_err(|e| e.to_string())?;
                self.builder
                    .build_call(self.free_fn, &[p.into()], "thread_free")
                    .map_err(|e| e.to_string())?;
                self.builder
                    .build_unconditional_branch(done)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(done);
                Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0)))
            }
            _ => unreachable!(),
        }
    }

    /// Integer/bits builtins. press still has one numeric type (`f64`), so
    /// these truncate to `i64`, operate, and convert back; values beyond
    /// 2^53 are not exact. `hash` returns 53 bits so the result is exact.
    pub(super) fn compile_int_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        let arity = match name {
            "bnot" | "hash" => 1,
            _ => 2,
        };
        if args.len() != arity {
            return Err(format!(
                "{}() takes {} arg(s), got {}",
                name,
                arity,
                args.len()
            ));
        }
        if name == "hash" {
            let r = self.compile_expr(&args[0])?;
            let v = self.as_boxed(r);
            let call = self
                .builder
                .build_call(self.press_hash, &[v.into()], "hash")
                .map_err(|e| e.to_string())?;
            return match call.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::FloatValue(f)) => Ok(Repr::Num(f)),
                _ => Err("press_hash did not return a number".into()),
            };
        }
        let mut ints = Vec::with_capacity(args.len());
        for a in args {
            let r = self.compile_expr(a)?;
            let f = self.as_num(r);
            ints.push(
                self.builder
                    .build_float_to_signed_int(f, self.i64, "toint")
                    .map_err(|e| e.to_string())?,
            );
        }
        let result = match name {
            "band" => self
                .builder
                .build_and(ints[0], ints[1], "band")
                .map_err(|e| e.to_string())?,
            "bor" => self
                .builder
                .build_or(ints[0], ints[1], "bor")
                .map_err(|e| e.to_string())?,
            "bxor" => self
                .builder
                .build_xor(ints[0], ints[1], "bxor")
                .map_err(|e| e.to_string())?,
            "bnot" => self
                .builder
                .build_not(ints[0], "bnot")
                .map_err(|e| e.to_string())?,
            "shl" | "shr" => {
                // LLVM treats a shift >= bit width as poison; keep it in range.
                let n = self
                    .builder
                    .build_and(ints[1], self.i64.const_int(63, false), "shift_mask")
                    .map_err(|e| e.to_string())?;
                if name == "shl" {
                    self.builder
                        .build_left_shift(ints[0], n, "shl")
                        .map_err(|e| e.to_string())?
                } else {
                    self.builder
                        .build_right_shift(ints[0], n, true, "shr")
                        .map_err(|e| e.to_string())?
                }
            }
            _ => unreachable!(),
        };
        Ok(Repr::Num(
            self.builder
                .build_signed_int_to_float(result, self.f64, "fromint")
                .map_err(|e| e.to_string())?,
        ))
    }

    pub(super) fn compile_tidy_builtin(&mut self, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        if !args.is_empty() {
            return Err("tidy() takes no arguments".to_string());
        }
        let call = self
            .builder
            .build_call(self.press_gc_tidy, &[], "gc_tidy")
            .map_err(|e| e.to_string())?;
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
            _ => Err("press_gc_tidy did not return a press_val".to_string()),
        }
    }

    pub(super) fn compile_array_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        match name {
            "arr" => {
                if args.len() != 1 {
                    return Err(format!("arr() takes 1 arg, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let n = self.as_boxed(r0);
                let call = self
                    .builder
                    .build_call(self.press_arr_alloc, &[n.into()], "arr_alloc")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_alloc did not return a press_val".into()),
                }
            }
            "len" => {
                if args.len() != 1 {
                    return Err(format!("len() takes 1 arg, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                let call = self
                    .builder
                    .build_call(self.press_arr_len, &[a.into()], "arr_len")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => {
                        Ok(Repr::Num(self.val_to_float(v)))
                    }
                    _ => Err("press_arr_len did not return a press_val".into()),
                }
            }
            "get" => {
                if args.len() != 2 {
                    return Err(format!("get() takes 2 args, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                let r1 = self.compile_expr(&args[1])?;
                let i = self.as_boxed(r1);
                let call = self
                    .builder
                    .build_call(self.press_arr_get, &[a.into(), i.into()], "arr_get")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_get did not return a press_val".into()),
                }
            }
            "free" => {
                if args.len() != 1 {
                    return Err(format!("free() takes 1 arg, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                // Emit the helper only for programs that call `free`; an
                // unconditional body would put `free` into every binary and
                // make the heap-free arithmetic IR assertion meaningless.
                if self.owns_runtime && self.press_arr_free.count_basic_blocks() == 0 {
                    let saved = self.builder.get_insert_block();
                    self.build_press_arr_free_body();
                    if let Some(block) = saved {
                        self.builder.position_at_end(block);
                    }
                }
                let call = self
                    .builder
                    .build_call(self.press_arr_free, &[a.into()], "arr_free")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_free did not return a press_val".into()),
                }
            }
            "set" => {
                if args.len() != 3 {
                    return Err(format!("set() takes 3 args, got {}", args.len()));
                }
                let r0 = self.compile_expr(&args[0])?;
                let a = self.as_boxed(r0);
                let r1 = self.compile_expr(&args[1])?;
                let i = self.as_boxed(r1);
                let r2 = self.compile_expr(&args[2])?;
                let v_orig = self.as_boxed(r2);
                let orig_owned = Self::expr_produces_owned(&args[2]);
                // No aliasing: store a deep copy of the value.
                let v = if self.arc_enabled {
                    self.emit_copy_boxed(v_orig)
                } else {
                    v_orig
                };
                let call = self
                    .builder
                    .build_call(
                        self.press_arr_set,
                        &[a.into(), i.into(), v.into()],
                        "arr_set",
                    )
                    .map_err(|e| e.to_string())?;
                // press_arr_set retains the value for the slot; release our
                // fresh copy reference (and the original temporary if fresh).
                if self.arc_enabled {
                    self.emit_release(v);
                    if orig_owned {
                        self.emit_release(v_orig);
                    }
                }
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
                    _ => Err("press_arr_set did not return a press_val".into()),
                }
            }
            _ => unreachable!(),
        }
    }

    /// Declare which plugin tags this project may call. Must be set before
    /// `compile_entry` so bare `name(args)@tag` calls lower through the plugin
    /// runtime.
    pub fn set_plugins(&mut self, targets: Vec<PluginTarget>) {
        for target in targets {
            self.plugins.insert(target.tag.to_ascii_lowercase(), target);
        }
    }

    /// Whether any call in this program goes to a plugin rather than a shim.
    pub fn uses_plugins(&self) -> bool {
        self.uses_plugins
    }

    pub(super) fn call_press_plugin(
        &mut self,
        tag: PointerValue<'ctx>,
        func: PointerValue<'ctx>,
        args: PointerValue<'ctx>,
        argc: IntValue<'ctx>,
    ) -> IntValue<'ctx> {
        // Plugin tags fully bypass the shim cache: there is no function pointer
        // to cache, the work is a round trip to another process.
        let argc32 = self
            .builder
            .build_int_truncate(argc, self.i32, "plugin_argc")
            .unwrap();
        let call = self
            .builder
            .build_call(
                self.press_plugin_call,
                &[tag.into(), func.into(), args.into(), argc32.into()],
                "plugin_call",
            )
            .unwrap();
        let raw = match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_plugin_call did not return a press_val"),
        };
        self.arc_wrap_foreign_result(raw, "plugin")
    }

    /// Every zero-argument function with the uniform `press_val` ABI becomes a
    /// plugin callback target. A separate process cannot `dlsym` a Press
    /// function, so the host needs its own name table; functions with the
    /// unboxed numeric ABI cannot be called and are skipped.
    pub(super) fn register_plugin_callbacks(&mut self) {
        for name in self.declared_functions.clone() {
            let numeric = self.numeric_functions.get(&name).copied().unwrap_or(false);
            let has_params = self
                .function_arity
                .get(&name)
                .copied()
                .unwrap_or(usize::MAX)
                != 0;
            if numeric || has_params {
                continue;
            }
            let Some(fv) = self.functions.get(&name).cloned() else {
                continue;
            };
            let name_ptr = self.string_ptr(&name);
            let fn_ptr = self
                .builder
                .build_pointer_cast(
                    fv.as_global_value().as_pointer_value(),
                    self.i8_ptr,
                    "plugin_cb",
                )
                .unwrap();
            self.builder
                .build_call(
                    self.press_plugin_register,
                    &[name_ptr.into(), fn_ptr.into()],
                    "",
                )
                .ok();
        }
    }

    pub(super) fn call_press_foreign(
        &mut self,
        func: PointerValue<'ctx>,
        lang: PointerValue<'ctx>,
        args: PointerValue<'ctx>,
        argc: IntValue<'ctx>,
        cache_key: &str,
    ) -> IntValue<'ctx> {
        let slot = self.foreign_cache_slot(cache_key);
        let call = self
            .builder
            .build_call(
                self.press_foreign,
                &[
                    func.into(),
                    lang.into(),
                    args.into(),
                    argc.into(),
                    slot.into(),
                ],
                "foreign",
            )
            .unwrap();
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => unreachable!("press_foreign did not return a press_val"),
        }
    }

    /// Per-callsite cache slot for one `language#function` key (Part 6,
    /// step 1). Each distinct foreign target gets its own private global so
    /// resolution work happens once per site, not once per call.
    pub(super) fn foreign_cache_slot(&mut self, key: &str) -> PointerValue<'ctx> {
        if let Some(g) = self.foreign_cache.get(key) {
            return g.as_pointer_value();
        }
        let sanitized: String = key
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect();
        let name = format!("fcache_{}_{}", sanitized, self.foreign_cache.len());
        let g = self.module.add_global(self.i64, None, &name);
        g.set_initializer(&self.i64.const_int(crate::abi::CACHE_EMPTY, false));
        g.set_linkage(inkwell::module::Linkage::Private);
        let ptr = g.as_pointer_value();
        self.foreign_cache.insert(key.to_string(), g);
        ptr
    }
}
