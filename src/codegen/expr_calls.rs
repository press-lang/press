use super::*;
impl<'ctx> Codegen<'ctx> {
    pub(super) fn compile_function_call(
        &mut self,
        name: &str,
        args: &[Expr],
    ) -> Result<Repr<'ctx>, String> {
        self.compile_function_call_with_tag(name, args, false)
    }

    pub(super) fn compile_function_call_with_tag(
        &mut self,
        name: &str,
        args: &[Expr],
        explicit_tag: bool,
    ) -> Result<Repr<'ctx>, String> {
        if matches!(name, "spawn" | "join") {
            return self.compile_thread_builtin(name, args);
        }
        if matches!(name, "tidy" | "gc") {
            return self.compile_tidy_builtin(args);
        }
        if name == "host_callback" {
            return self.compile_host_callback(args);
        }
        // Native array builtins are lowered directly, no foreign call.
        if matches!(name, "arr" | "len" | "get" | "set" | "free") {
            return self.compile_array_builtin(name, args);
        }
        if matches!(
            name,
            "band" | "bor" | "bxor" | "bnot" | "shl" | "shr" | "hash"
        ) {
            return self.compile_int_builtin(name, args);
        }
        // Press standard library: math and string operations.
        if matches!(name, "sqrt" | "abs" | "floor" | "ceil" | "min" | "max") {
            return self.compile_math_builtin(name, args);
        }
        if matches!(
            name,
            "str_concat"
                | "str_upper"
                | "str_lower"
                | "str_trim"
                | "str_contains"
                | "str_starts"
                | "str_ends"
                | "str_substr"
        ) {
            return self.compile_string_builtin(name, args);
        }
        if !explicit_tag && !self.untagged_functions.contains(name) {
            if let Some((tag, _)) = self.tagged_functions.iter().find(|(_, f)| f == name) {
                return Err(format!(
                    "`{}` is defined under `@{}`; call it as `{}(...)@{}`",
                    name, tag, name, tag
                ));
            }
        }
        let fv = self
            .functions
            .get(name)
            .ok_or_else(|| format!("unknown function: {}", name))?
            .clone();
        let numeric = self.numeric_functions.get(name).copied().unwrap_or(false);
        let mut arg_vals = Vec::new();
        let mut fresh_args: Vec<IntValue<'ctx>> = Vec::new();
        // Arguments are not in tail position: release deferral exits
        // for their compilation, then resumes. (A nested self-call
        // in an argument is not the tail call.)
        let arg_tail = std::mem::replace(&mut self.in_tail_self_call, false);
        for a in args {
            let repr = self.compile_expr(a)?;
            let boxed = self.as_boxed(repr);
            // No aliasing: pass a deep copy of every boxed argument. The
            // callee borrows the copy; release it after the call (and release
            // the original temporary when it was fresh).
            if self.arc_enabled && !numeric {
                let owned = Self::expr_produces_owned(a);
                let pass = self.emit_copy_boxed(boxed);
                fresh_args.push(pass);
                if owned {
                    fresh_args.push(boxed);
                }
                arg_vals.push(pass.into());
            } else if numeric {
                arg_vals.push(self.as_num(repr).into());
            } else {
                arg_vals.push(boxed.into());
            }
        }
        self.in_tail_self_call = arg_tail;
        // Tail self-call: everything queued along the spine (let
        // bindings, discards) must be released *before* recursing,
        // or the call would pin a frame. Flush now, in arg-eval order
        // (arg releases queue behind spine releases — order among
        // independent blocks does not matter).
        let is_self_tail =
            self.in_tail_ctx() && self.current_fn.as_deref() == Some(name);
        if is_self_tail {

            self.flush_deferred();
        }
        let call = self
            .builder
            .build_call(fv, &arg_vals, &format!("call_{}", name))
            .map_err(|e| format!("call {}: {}", name, e))?;
        if is_self_tail {
            // Record the exact instruction so scope exits compiled
            // after this call can insert their releases before it
            // instead of after it (name scans miss renamed calls).
            // `try_as_basic_value` yields `Basic` for value-returning
            // calls; the instruction wraps the same LLVMValueRef.
            use inkwell::values::AsValueRef;
            self.last_tail_self_call = Some(unsafe {
                inkwell::values::InstructionValue::new(call.as_value_ref())
            });

        }
        for fresh in fresh_args {
            self.emit_release(fresh);
        }
        // Marking internal calls tailable lets recursive numeric
        // functions run in constant stack space.
        call.set_tail_call(true);
        match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::FloatValue(v)) => Ok(Repr::Num(v)),
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => {
                match self.function_returns.get(name).copied() {
                    Some(ReprKind::Bool) | Some(ReprKind::Boxed) => Ok(Repr::Boxed(v)),
                    _ => Ok(Repr::Candidate(v)),
                }
            }
            _ => Err("function did not return a press_val".into()),
        }
    }

    pub(super) fn compile_steal(
        &mut self,
        library: &str,
        language: &str,
        command: Option<&str>,
    ) -> Result<Repr<'ctx>, String> {
        let lib_ptr = self.string_ptr(library);
        let lang_ptr = self.string_ptr(language);
        let (cmd_ptr, cmd_len) = match command {
            Some(cmd) => (
                self.string_ptr(cmd),
                self.i64.const_int(cmd.len() as u64, false),
            ),
            None => (self.i8_ptr.const_null(), self.i64.const_int(0, false)),
        };
        Ok(Repr::Boxed(
            self.call_press_steal(lib_ptr, lang_ptr, cmd_ptr, cmd_len),
        ))
    }

    pub(super) fn compile_foreign_call(
        &mut self,
        function: &str,
        args: &[Expr],
        language: &str,
    ) -> Result<Repr<'ctx>, String> {
        // A tagged Press function defined with `def (name()@tag)(body)` is
        // called the same way as a foreign function, but runs Press code.
        if self
            .tagged_functions
            .contains(&(language.to_string(), function.to_string()))
        {
            return self.compile_function_call_with_tag(function, args, true);
        }
        if self.untagged_functions.contains(function) {
            return Err(format!(
                "`{}` has no tag; call it without `@{}`",
                function, language
            ));
        }
        let func_ptr = self.string_ptr(function);
        let lang_ptr = self.string_ptr(language);
        let mut vals = Vec::new();
        for a in args {
            let repr = self.compile_expr(a)?;
            vals.push(self.as_boxed(repr));
        }
        let (args_ptr, argc) = if vals.is_empty() {
            (self.i8_ptr.const_null(), self.i64.const_int(0, false))
        } else {
            // alloca [N x i64]; GEP over the array type with (0, i).
            let arr_ty = self.i64.array_type(vals.len() as u32);
            let array = self.builder.build_alloca(arr_ty, "foreign_args").unwrap();
            let zero = self.i64.const_int(0, false);
            for (i, v) in vals.iter().enumerate() {
                let idx = self.i64.const_int(i as u64, false);
                let slot = unsafe {
                    self.builder.build_in_bounds_gep(
                        arr_ty,
                        array,
                        &[zero, idx],
                        "arg_slot",
                    )
                }
                .unwrap();
                self.builder.build_store(slot, *v).unwrap();
            }
            let bytes = self
                .builder
                .build_bit_cast(array, self.i8_ptr, "foreign_bytes")
                .unwrap();
            let bytes = match bytes {
                BasicValueEnum::PointerValue(p) => p,
                _ => unreachable!(),
            };
            (bytes, self.i64.const_int(vals.len() as u64, false))
        };
        if let Some(target) = self.plugins.get(&language.to_ascii_lowercase()).cloned() {
            // Installed plugin: dispatch through the plugin host runtime
            // instead of the weak-shim table. The manifest is the
            // contract, so calling an undeclared function is a build
            // error rather than a runtime surprise.
            if !target.functions.iter().any(|f| f == function) {
                return Err(format!(
                    "plugin `{}` does not export `{}`; it declares {}",
                    language,
                    function,
                    target.functions.join(", ")
                ));
            }
            self.uses_plugins = true;
            return Ok(Repr::Boxed(
                self.call_press_plugin(lang_ptr, func_ptr, args_ptr, argc),
            ));
        }
        // A shim-backed language must be declared with `steal(... @ lang)`
        // before any of its functions may be called.
        if crate::ecosystem::resolve_language(language)
            .map(|def| def.shim.is_some())
            .unwrap_or(false)
            && !self
                .stolen_languages
                .contains(&crate::resolve::language_key(language))
        {
            return Err(format!(
                "foreign call `{}()@{}` requires a steal first: add `steal( lib @ {} )` before use",
                function, language, language
            ));
        }
        let cache_key = format!("{}#{}", language, function);
        Ok(Repr::Boxed(self.call_press_foreign(
            func_ptr, lang_ptr, args_ptr, argc, &cache_key,
        )))
    }

    pub(super) fn compile_import(&mut self, module: &str) -> Result<Repr<'ctx>, String> {
        let module_path = std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(format!("{}.pressl", module));
        let canonical = module_path
            .canonicalize()
            .unwrap_or(module_path.clone())
            .to_string_lossy()
            .to_string();
        if self.import_stack.contains(&canonical) {
            return Err(format!(
                "circular import detected: {} -> {}",
                self.import_stack.join(" -> "),
                canonical
            ));
        }
        if !module_path.exists() {
            return Err(format!(
                "module '{}' not found at {}",
                module,
                module_path.display()
            ));
        }
        self.import_stack.push(canonical);
        let source = std::fs::read_to_string(&module_path)
            .map_err(|e| format!("failed to read module '{}': {}", module, e))?;
        let mut env = crate::parser::Environment {
            variables: HashMap::new(),
            functions: HashMap::new(),
            tags: Default::default(),
            tagged_functions: Default::default(),
        };
        for line in crate::parser::logical_lines(&source) {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || !crate::parser::is_def_start(line) {
                continue;
            }
            let (expr, _) = crate::parser::parse_def(line, 0, &mut env)
                .map_err(|e| format!("parse error in imported def '{}': {}", module, e))?;
            match expr {
                Expr::FunctionDef(name, params, body) => {
                    self.untagged_functions.insert(name.clone());
                    self.declare_function(&name, &params)?;
                    self.compile_function_body(&name, &params, &body)?;
                }
                Expr::TaggedFunctionDef {
                    tag,
                    name,
                    params,
                    body,
                } => {
                    self.tagged_functions.insert((tag, name.clone()));
                    self.declare_function(&name, &params)?;
                    self.compile_function_body(&name, &params, &body)?;
                }
                Expr::TagDef(_) => {}
                _ => {}
            }
        }
        self.import_stack.pop();
        Ok(Repr::Boxed(self.tag_const(value::TAG_NULL, 0)))
    }
}
