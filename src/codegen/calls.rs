use super::*;
use inkwell::values::BasicMetadataValueEnum;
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
        let arity = self.function_arity.get(name).copied().unwrap_or(0);
        let numeric = self.numeric_functions.get(name).copied().unwrap_or(false);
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
        // The argument block is `[result: press_val][arg0..argN-1]`.
        let block = match self
            .builder
            .build_bit_cast(raw, self.i64.ptr_type(AddressSpace::default()), "thread_block")
            .map_err(|e| e.to_string())?
        {
            BasicValueEnum::PointerValue(p) => p,
            _ => return Err("thread argument block is not a pointer".into()),
        };
        let mut call_args: Vec<BasicMetadataValueEnum> = Vec::new();
        let mut loaded_args: Vec<IntValue<'ctx>> = Vec::new();
        for i in 0..arity {
            let slot = unsafe {
                self.builder
                    .build_in_bounds_gep(
                        self.i64,
                        block,
                        &[self.i64.const_int((1 + i) as u64, false)],
                        "thread_arg_slot",
                    )
                    .map_err(|e| e.to_string())?
            };
            let boxed = self
                .builder
                .build_load(self.i64, slot, "thread_arg")
                .map_err(|e| e.to_string())?
                .into_int_value();
            loaded_args.push(boxed);
            if numeric {
                let f = self
                    .builder
                    .build_bit_cast(boxed, self.f64, "thread_argf")
                    .map_err(|e| e.to_string())?
                    .into_float_value();
                call_args.push(f.into());
            } else {
                call_args.push(boxed.into());
            }
        }
        let call = self
            .builder
            .build_call(target, &call_args, "thread_call")
            .map_err(|e| e.to_string())?;
        // Store the target's return value in the block for `join`.
        let result_bits = match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::FloatValue(f)) => self
                .builder
                .build_bit_cast(f, self.i64, "thread_retf")
                .map_err(|e| e.to_string())?
                .into_int_value(),
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => self.i64.const_int(0, false),
        };
        self.builder
            .build_store(block, result_bits)
            .map_err(|e| e.to_string())?;
        if self.arc_enabled {
            for arg in loaded_args {
                self.emit_release(arg);
            }
        }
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

    /// `spawn(f, a, b, ...)` / `join(handle)`. The handle is a `TAG_CELL`
    /// payload that owns a small malloc block: space for the thread id
    /// followed by a pointer to the argument/result block. The thread copies
    /// its arguments in and stores its return value there; `join` waits and
    /// returns that value. State is shared by passing an array; `join` is the
    /// synchronization point.
    pub(super) fn compile_thread_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        match name {
            "spawn" => {
                if args.is_empty() {
                    return Err("spawn() expects a press function name as its first argument".into());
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
                let arity = self.function_arity.get(&fname).copied().unwrap_or(0);
                let given = args.len() - 1;
                if arity != given {
                    return Err(format!(
                        "spawn(): target `{}` takes {} argument(s), got {}",
                        fname, arity, given
                    ));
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
                // Argument/result block: [result][arg0..argN-1].
                let block_bytes = 8 * (1 + arity as u64);
                let block_ptr = self.malloc_bytes(block_bytes)?;
                let block = match self
                    .builder
                    .build_bit_cast(
                        block_ptr,
                        self.i64.ptr_type(AddressSpace::default()),
                        "spawn_block",
                    )
                    .map_err(|e| e.to_string())?
                {
                    BasicValueEnum::PointerValue(p) => p,
                    _ => return Err("spawn block is not a pointer".into()),
                };
                for (i, a) in args.iter().skip(1).enumerate() {
                    let r = self.compile_expr(a)?;
                    let boxed = self.as_boxed(r);
                    // No aliasing: the thread gets its own deep copy.
                    let boxed = if self.arc_enabled {
                        self.emit_copy_boxed(boxed)
                    } else {
                        boxed
                    };
                    let slot = unsafe {
                        self.builder
                            .build_in_bounds_gep(
                                self.i64,
                                block,
                                &[self.i64.const_int((1 + i) as u64, false)],
                                "spawn_arg_slot",
                            )
                            .map_err(|e| e.to_string())?
                    };
                    self.builder
                        .build_store(slot, boxed)
                        .map_err(|e| e.to_string())?;
                }
                // Handle block: 64 bytes for the thread id, then the argument
                // block pointer.
                let out_ptr = self.malloc_bytes(72)?;
                let out_words = match self
                    .builder
                    .build_bit_cast(
                        out_ptr,
                        self.i64.ptr_type(AddressSpace::default()),
                        "spawn_out_words",
                    )
                    .map_err(|e| e.to_string())?
                {
                    BasicValueEnum::PointerValue(p) => p,
                    _ => return Err("spawn handle block is not a pointer".into()),
                };
                let block_bits = self
                    .builder
                    .build_ptr_to_int(block_ptr, self.i64, "spawn_block_bits")
                    .map_err(|e| e.to_string())?;
                let block_slot = unsafe {
                    self.builder
                        .build_in_bounds_gep(
                            self.i64,
                            out_words,
                            &[self.i64.const_int(8, false)],
                            "spawn_block_slot",
                        )
                        .map_err(|e| e.to_string())?
                };
                self.builder
                    .build_store(block_slot, block_bits)
                    .map_err(|e| e.to_string())?;
                let thunk = self.thread_thunk(&fname)?;
                let thunk_ptr = thunk.as_global_value().as_pointer_value();
                let null = self.i8_ptr.const_null();
                if cfg!(target_os = "windows") {
                    let handle = self
                        .builder
                        .build_call(
                            self.create_thread,
                            &[
                                null.into(),
                                self.i64.const_int(0, false).into(),
                                thunk_ptr.into(),
                                block_ptr.into(),
                                self.i32.const_int(0, false).into(),
                                null.into(),
                            ],
                            "CreateThread",
                        )
                        .map_err(|e| e.to_string())?;
                    let hval = match handle.try_as_basic_value() {
                        ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
                        _ => return Err("CreateThread did not return a handle".into()),
                    };
                    let hbits = self
                        .builder
                        .build_ptr_to_int(hval, self.i64, "thread_handle_bits")
                        .map_err(|e| e.to_string())?;
                    self.builder
                        .build_store(out_words, hbits)
                        .map_err(|e| e.to_string())?;
                } else {
                    self.builder
                        .build_call(
                            self.pthread_create,
                            &[
                                out_ptr.into(),
                                null.into(),
                                thunk_ptr.into(),
                                block_ptr.into(),
                            ],
                            "pthread_create",
                        )
                        .map_err(|e| e.to_string())?;
                }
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
                let pred_blk = self.builder.get_insert_block().unwrap();
                let is_thread = self.is_tag(handle, value::TAG_CELL);
                self.builder
                    .build_conditional_branch(is_thread, join_blk, done)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(join_blk);
                let p = self.payload_ptr(handle);
                let out_words = match self
                    .builder
                    .build_bit_cast(
                        p,
                        self.i64.ptr_type(AddressSpace::default()),
                        "join_out_words",
                    )
                    .map_err(|e| e.to_string())?
                {
                    BasicValueEnum::PointerValue(q) => q,
                    _ => return Err("join handle is not a pointer".into()),
                };
                if cfg!(target_os = "windows") {
                    let hbits = self
                        .builder
                        .build_load(self.i64, out_words, "join_handle_bits")
                        .map_err(|e| e.to_string())?
                        .into_int_value();
                    let hval = self
                        .builder
                        .build_int_to_ptr(hbits, self.i8_ptr, "join_handle")
                        .map_err(|e| e.to_string())?;
                    let null = self.i8_ptr.const_null();
                    self.builder
                        .build_call(
                            self.wait_object,
                            &[hval.into(), self.i32.const_int(0xFFFF_FFFF, false).into()],
                            "WaitForSingleObject",
                        )
                        .map_err(|e| e.to_string())?;
                    self.builder
                        .build_call(self.close_handle, &[hval.into()], "CloseHandle")
                        .map_err(|e| e.to_string())?;
                    let _ = null;
                } else {
                    // pthread_join takes the pthread_t by value while
                    // pthread_create takes a pointer to it; both are one
                    // machine word on every supported host, so load the
                    // stored value and pass its bits through the
                    // pointer-typed parameter.
                    let tid = self
                        .builder
                        .build_load(self.i64, out_words, "thread_tid")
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
                }
                // Take the result out of the argument block and free it.
                let block_slot = unsafe {
                    self.builder
                        .build_in_bounds_gep(
                            self.i64,
                            out_words,
                            &[self.i64.const_int(8, false)],
                            "join_block_slot",
                        )
                        .map_err(|e| e.to_string())?
                };
                let block_bits = self
                    .builder
                    .build_load(self.i64, block_slot, "join_block_bits")
                    .map_err(|e| e.to_string())?
                    .into_int_value();
                let block_i8 = self
                    .builder
                    .build_int_to_ptr(block_bits, self.i8_ptr, "join_block_i8")
                    .map_err(|e| e.to_string())?;
                let block = self
                    .builder
                    .build_int_to_ptr(
                        block_bits,
                        self.i64.ptr_type(AddressSpace::default()),
                        "join_block",
                    )
                    .map_err(|e| e.to_string())?;
                let result = self
                    .builder
                    .build_load(self.i64, block, "join_result")
                    .map_err(|e| e.to_string())?
                    .into_int_value();
                self.builder
                    .build_call(self.free_fn, &[block_i8.into()], "thread_free_args")
                    .map_err(|e| e.to_string())?;
                self.builder
                    .build_call(self.free_fn, &[p.into()], "thread_free")
                    .map_err(|e| e.to_string())?;
                let done_from_join = self.builder.get_insert_block().unwrap();
                self.builder
                    .build_unconditional_branch(done)
                    .map_err(|e| e.to_string())?;
                self.builder.position_at_end(done);
                let phi = self
                    .builder
                    .build_phi(self.i64, "join_value")
                    .map_err(|e| e.to_string())?;
                let null_const = self.tag_const(value::TAG_NULL, 0);
                phi.add_incoming(&[(&result, done_from_join), (&null_const, pred_blk)]);
                let val = phi.as_basic_value().into_int_value();
                Ok(Repr::Boxed(val))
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

    /// `host_callback(name)`: ask the host to run a zero-argument Press
    /// function while a plugin export is in flight (the pressUI frame loop).
    pub(super) fn compile_host_callback(&mut self, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        if args.len() != 1 {
            return Err(format!(
                "host_callback() takes 1 arg, got {}",
                args.len()
            ));
        }
        let r = self.compile_expr(&args[0])?;
        let value = self.as_boxed(r);
        let callback_ty = self.i64.fn_type(&[self.i64.into()], false);
        let callback = self
            .module
            .get_function("press_plugin_host_callback_value")
            .unwrap_or_else(|| {
                self.module
                    .add_function("press_plugin_host_callback_value", callback_ty, None)
            });
        let call = self
            .builder
            .build_call(callback, &[value.into()], "host_callback")
            .map_err(|e| e.to_string())?;
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => Ok(Repr::Boxed(v)),
            _ => Err("press_plugin_host_callback_value did not return a press_val".to_string()),
        }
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

    /// Old name kept so the standard-library builtins live beside the other
    /// call lowering. Math builtins lower to LLVM intrinsics and selects.
    pub(super) fn compile_math_builtin(&mut self, name: &str, args: &[Expr]) -> Result<Repr<'ctx>, String> {
        let arity = if matches!(name, "min" | "max") { 2 } else { 1 };
        if args.len() != arity {
            return Err(format!("{}() takes {} arg(s), got {}", name, arity, args.len()));
        }
        let mut vals = Vec::new();
        for a in args {
            let r = self.compile_expr(a)?;
            vals.push(self.as_num(r));
        }
        let out = match name {
            "min" | "max" => {
                let cmp = if name == "min" {
                    FloatPredicate::OLT
                } else {
                    FloatPredicate::OGT
                };
                let cond = self
                    .builder
                    .build_float_compare(cmp, vals[0], vals[1], "math_cmp")
                    .map_err(|e| e.to_string())?;
                let picked = self
                    .builder
                    .build_select(
                        cond,
                        BasicValueEnum::FloatValue(vals[0]),
                        BasicValueEnum::FloatValue(vals[1]),
                        "math_pick",
                    )
                    .map_err(|e| e.to_string())?;
                match picked {
                    BasicValueEnum::FloatValue(v) => v,
                    _ => return Err(format!("{}() produced a non-number", name)),
                }
            }
            _ => {
                let intrinsic = match name {
                    "sqrt" => "llvm.sqrt.f64",
                    "abs" => "llvm.fabs.f64",
                    "floor" => "llvm.floor.f64",
                    "ceil" => "llvm.ceil.f64",
                    _ => unreachable!(),
                };
                let f = self.f64_intrinsic(intrinsic);
                let call = self
                    .builder
                    .build_call(f, &[vals[0].into()], "math_call")
                    .map_err(|e| e.to_string())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::FloatValue(v)) => v,
                    _ => return Err(format!("{}() did not return a number", name)),
                }
            }
        };
        Ok(Repr::Num(out))
    }

    fn f64_intrinsic(&mut self, name: &str) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(name) {
            return f;
        }
        let ty = self.f64.fn_type(&[self.f64.into()], false);
        self.module.add_function(name, ty, None)
    }

    fn extern_i64_fn(
        &mut self,
        name: &str,
        params: &[inkwell::types::BasicMetadataTypeEnum<'ctx>],
    ) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(name) {
            return f;
        }
        let ty = self.i64.fn_type(params, false);
        self.module.add_function(name, ty, None)
    }

    /// String builtins call the runtime helpers in `press_rt`
    /// (`press_builtin_str_*`). All string values are shared ARC blocks owned
    /// by the result, so callers release fresh temporary arguments after the
    /// call.
    pub(super) fn compile_string_builtin(
        &mut self,
        name: &str,
        args: &[Expr],
    ) -> Result<Repr<'ctx>, String> {
        let want = match name {
            "str_concat" | "str_contains" | "str_starts" | "str_ends" => 2,
            "str_substr" => 3,
            _ => 1,
        };
        if args.len() != want {
            return Err(format!("{}() takes {} arg(s), got {}", name, want, args.len()));
        }
        let mut call_args: Vec<BasicMetadataValueEnum> = Vec::new();
        let mut owned_args: Vec<IntValue<'ctx>> = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let r = self.compile_expr(a)?;
            if name == "str_substr" && i > 0 {
                call_args.push(self.as_num(r).into());
            } else {
                let b = self.as_boxed(r);
                call_args.push(b.into());
                if self.arc_enabled && Self::expr_produces_owned(a) {
                    owned_args.push(b);
                }
            }
        }
        let runtime_name = match name {
            "str_concat" => "press_builtin_str_concat",
            "str_upper" => "press_builtin_str_upper",
            "str_lower" => "press_builtin_str_lower",
            "str_trim" => "press_builtin_str_trim",
            "str_contains" => "press_builtin_str_contains",
            "str_starts" => "press_builtin_str_starts",
            "str_ends" => "press_builtin_str_ends",
            "str_substr" => "press_builtin_str_substr",
            _ => unreachable!(),
        };
        let fnv = match name {
            "str_substr" => {
                self.extern_i64_fn(runtime_name, &[self.i64.into(), self.f64.into(), self.f64.into()])
            }
            "str_concat" | "str_contains" | "str_starts" | "str_ends" => {
                self.extern_i64_fn(runtime_name, &[self.i64.into(), self.i64.into()])
            }
            _ => self.extern_i64_fn(runtime_name, &[self.i64.into()]),
        };
        let call = self
            .builder
            .build_call(fnv, &call_args, "str_call")
            .map_err(|e| e.to_string())?;
        let value = match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => return Err(format!("{}() did not return a press value", name)),
        };
        if self.arc_enabled {
            for b in owned_args {
                self.emit_release(b);
            }
        }
        Ok(Repr::Boxed(value))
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

    /// Generate Guest ABI callback trampolines for Press functions.
    ///
    /// A callback id is the stable FNV-1a hash of the function name. The
    /// trampoline adapts the Guest ABI's `(press_val * args, argc)` convention
    /// to the Press function's numeric or boxed ABI. The runtime checks the
    /// arity before invoking the trampoline, so it can read exactly the
    /// declared number of argument slots.
    pub(super) fn register_guest_callbacks(&mut self) -> Result<(), String> {
        if !self.owns_runtime {
            return Ok(());
        }
        let register_ty = self.i64.fn_type(
            &[
                self.i64.into(),
                self.i8_ptr.into(),
                self.i32.into(),
            ],
            false,
        );
        let register = self
            .module
            .get_function("press_guest_register_callback_typed")
            .unwrap_or_else(|| {
                self.module
                    .add_function("press_guest_register_callback_typed", register_ty, None)
            });
        let callback_ty = self.i64.fn_type(&[self.i64.ptr_type(AddressSpace::default()).into(), self.i32.into()], false);
        let names = self.declared_functions.clone();
        for (index, name) in names.iter().enumerate() {
            if name == "main" {
                continue;
            }
            let Some(target) = self.functions.get(name).cloned() else {
                continue;
            };
            let arity = self.function_arity.get(name).copied().unwrap_or(0);
            let numeric = self.numeric_functions.get(name).copied().unwrap_or(false);
            let sanitized: String = name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
                .collect();
            let wrapper_name = format!("press_guest_callback_{index}_{sanitized}");
            let wrapper = self.hidden_callback_fn(&wrapper_name, callback_ty);
            let saved = self.builder.get_insert_block();
            let entry = self.ctx.append_basic_block(wrapper, "entry");
            self.builder.position_at_end(entry);
            let params = wrapper.get_params();
            let args = params[0].into_pointer_value();
            let mut call_args: Vec<BasicMetadataValueEnum> = Vec::with_capacity(arity);
            for arg_index in 0..arity {
                let slot = unsafe {
                    self.builder
                        .build_gep(
                            self.i64,
                            args,
                            &[self.i64.const_int(arg_index as u64, false).into()],
                            "guest_cb_arg_slot",
                        )
                        .map_err(|e| e.to_string())?
                };
                let raw = self
                    .builder
                    .build_load(self.i64, slot, "guest_cb_arg")
                    .map_err(|e| e.to_string())?
                    .into_int_value();
                if numeric {
                    let number = self
                        .builder
                        .build_bit_cast(raw, self.f64, "guest_cb_number")
                        .map_err(|e| e.to_string())?
                        .into_float_value();
                    call_args.push(number.into());
                } else {
                    let copied = self.emit_copy_boxed(raw);
                    call_args.push(copied.into());
                }
            }
            let call = self
                .builder
                .build_call(target, &call_args, "guest_cb_call")
                .map_err(|e| e.to_string())?;
            let result = match call.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::FloatValue(v)) => self
                    .builder
                    .build_bit_cast(v, self.i64, "guest_cb_result")
                    .map_err(|e| e.to_string())?
                    .into_int_value(),
                ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
                _ => return Err("guest callback target did not return a value".into()),
            };
            self.builder
                .build_return(Some(&result.as_basic_value_enum()))
                .map_err(|e| e.to_string())?;
            if let Some(block) = saved {
                self.builder.position_at_end(block);
            }
            let fp = self
                .builder
                .build_pointer_cast(
                    wrapper.as_global_value().as_pointer_value(),
                    self.i8_ptr,
                    "guest_cb_fp",
                )
                .map_err(|e| e.to_string())?;
            self.builder
                .build_call(
                    register,
                    &[
                        self.i64
                            .const_int(crate::guest_abi::callback_id(name), false)
                            .into(),
                        fp.into(),
                        self.i32.const_int(arity as u64, false).into(),
                    ],
                    "guest_cb_register",
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn hidden_callback_fn(
        &self,
        name: &str,
        ty: inkwell::types::FunctionType<'ctx>,
    ) -> FunctionValue<'ctx> {
        let f = self.module.add_function(name, ty, None);
        f.as_global_value()
            .set_visibility(GlobalVisibility::Hidden);
        f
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
