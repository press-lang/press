use super::*;
impl<'ctx> Codegen<'ctx> {
    pub fn new(ctx: &'ctx Context) -> Self {
        Self::with_runtime(ctx, true)
    }

    /// Per-unit constructor (plan §19.3): `owns_runtime` units define the
    /// runtime surface; other units only declare it.
    pub fn with_runtime(ctx: &'ctx Context, owns_runtime: bool) -> Self {
        let module = ctx.create_module("press");
        let builder = ctx.create_builder();
        let i32 = ctx.i32_type();
        let i64 = ctx.i64_type();
        let i8 = ctx.i8_type();
        let i8_ptr = ctx.ptr_type(AddressSpace::default());
        let f64 = ctx.f64_type();
        let void = ctx.void_type();
        let i1 = ctx.bool_type();

        let printf_ty = i32.fn_type(&[i8_ptr.into()], true);
        let printf = module.add_function("printf", printf_ty, None);
        let strcmp_ty = i32.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let strcmp_fn = module.add_function("strcmp", strcmp_ty, None);
        let strlen_ty = i64.fn_type(&[i8_ptr.into()], false);
        let strlen_fn = module.add_function("strlen", strlen_ty, None);

        // Value ABI: every runtime entry point speaks press_val (i64).
        let retain_ty = i64.fn_type(&[i64.into()], false);
        let press_retain = module.add_function("press_retain", retain_ty, None);
        let release_ty = void.fn_type(&[i64.into()], false);
        let press_release = module.add_function("press_release", release_ty, None);
        // ARC slow paths in press_rt (plan §20.2): allocate a headered block,
        // and mode-specific retain/release on a payload pointer. Declared in
        // every unit; defined by press_rt and linked unconditionally (ARC is forced).
        let arc_alloc_ty = i8_ptr.fn_type(&[i64.into(), i32.into()], false);
        let press_arc_alloc = module.add_function("press_arc_alloc", arc_alloc_ty, None);
        let arc_retain_ty = i8_ptr.fn_type(&[i8_ptr.into()], false);
        let press_retain_local = module.add_function("press_retain_local", arc_retain_ty, None);
        let press_retain_atomic = module.add_function("press_retain_atomic", arc_retain_ty, None);
        let arc_release_ty = void.fn_type(&[i8_ptr.into()], false);
        let press_release_local = module.add_function("press_release_local", arc_release_ty, None);
        let press_release_atomic =
            module.add_function("press_release_atomic", arc_release_ty, None);
        // Boundary copy (§20/§5.1): shim/plugin strings are foreign-owned
        // process-lifetime buffers; they are copied into press
        // blocks before generated code may refcount them.
        let arc_copy_ty = i8_ptr.fn_type(&[i8_ptr.into(), i32.into()], false);
        let press_arc_copy_cstr = module.add_function("press_arc_copy_cstr", arc_copy_ty, None);
        let value_copy_ty = i64.fn_type(&[i64.into()], false);
        let press_value_copy = module.add_function("press_value_copy", value_copy_ty, None);
        let truthy_ty = i1.fn_type(&[i64.into()], false);
        let press_truthy = module.add_function("press_truthy", truthy_ty, None);
        let steal_ty = i64.fn_type(
            &[i8_ptr.into(), i8_ptr.into(), i8_ptr.into(), i64.into()],
            false,
        );
        let press_steal = module.add_function("press_steal", steal_ty, None);
        // Part 6, step 1: one exported symbol, plus a per-callsite cache slot
        // (i64*) so repeat calls skip repeated resolution work. The slot holds
        // 0 until first resolution, then a non-zero cookie (later: the shim fn).
        let cache_slot_ty = i64.ptr_type(AddressSpace::default());
        let foreign_ty = i64.fn_type(
            &[
                i8_ptr.into(),
                i8_ptr.into(),
                i8_ptr.into(),
                i64.into(),
                cache_slot_ty.into(),
            ],
            false,
        );
        let press_foreign = module.add_function("press_foreign", foreign_ty, None);
        // Plugin host runtime: `press_plugin_call(tag, fn, args, argc)` and
        // `press_plugin_register_callback(name, fn)`. Declared unconditionally;
        // unreferenced, they cost nothing and never need the plugin object.
        let plugin_call_ty = i64.fn_type(
            &[i8_ptr.into(), i8_ptr.into(), i8_ptr.into(), i32.into()],
            false,
        );
        let press_plugin_call = module.add_function("press_plugin_call", plugin_call_ty, None);
        let plugin_register_ty = void.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let press_plugin_register =
            module.add_function("press_plugin_register_callback", plugin_register_ty, None);
        // Bridge-call counter (Part 4 acceptance): tallies press_foreign calls.
        let calls_global = module.add_global(i64, None, "press_foreign_calls");
        calls_global.set_visibility(GlobalVisibility::Hidden);
        if owns_runtime {
            calls_global.set_initializer(&i64.const_int(0, false));
        }
        let count_ty = i64.fn_type(&[], false);
        let press_foreign_count = module.add_function("press_foreign_count", count_ty, None);
        // Heap helpers for native arrays (Part 4). Layout: [len:i64][data: press_val * len].
        let malloc_ty = i8_ptr.fn_type(&[i64.into()], false);
        let malloc_fn = module.add_function("malloc", malloc_ty, None);
        let calloc_ty = i8_ptr.fn_type(&[i64.into(), i64.into()], false);
        let calloc_fn = module.add_function("calloc", calloc_ty, None);
        let free_ty = void.fn_type(&[i8_ptr.into()], false);
        let free_fn = module.add_function("free", free_ty, None);
        let realloc_ty = i8_ptr.fn_type(&[i8_ptr.into(), i64.into()], false);
        let realloc_fn = module.add_function("realloc", realloc_ty, None);
        let arr_free_ty = i64.fn_type(&[i64.into()], false);
        let press_arr_free = module.add_function("press_arr_free", arr_free_ty, None);
        let arr_alloc_ty = i64.fn_type(&[i64.into()], false);
        let press_arr_alloc = module.add_function("press_arr_alloc", arr_alloc_ty, None);
        let arr_len_ty = i64.fn_type(&[i64.into()], false);
        let press_arr_len = module.add_function("press_arr_len", arr_len_ty, None);
        let arr_get_ty = i64.fn_type(&[i64.into(), i64.into()], false);
        let press_arr_get = module.add_function("press_arr_get", arr_get_ty, None);
        let arr_set_ty = i64.fn_type(&[i64.into(), i64.into(), i64.into()], false);
        let press_arr_set = module.add_function("press_arr_set", arr_set_ty, None);
        let gc_ty = i64.fn_type(&[], false);
        let press_gc_tidy = module.add_function("press_gc_tidy", gc_ty, None);
        let hash_ty = f64.fn_type(&[i64.into()], false);
        let press_hash = module.add_function("press_hash", hash_ty, None);
        // POSIX threads; `-pthread` is passed at link time.
        let pthread_create_ty = i32.fn_type(
            &[i8_ptr.into(), i8_ptr.into(), i8_ptr.into(), i8_ptr.into()],
            false,
        );
        let pthread_create = module.add_function("pthread_create", pthread_create_ty, None);
        let pthread_join_ty = i32.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let pthread_join = module.add_function("pthread_join", pthread_join_ty, None);
        // Windows threads (`spawn` on Windows): CreateThread, wait, close.
        let create_thread_ty = i8_ptr.fn_type(
            &[
                i8_ptr.into(),
                i64.into(),
                i8_ptr.into(),
                i8_ptr.into(),
                i32.into(),
                i8_ptr.into(),
            ],
            false,
        );
        let create_thread = module.add_function("CreateThread", create_thread_ty, None);
        let wait_object_ty = i32.fn_type(&[i8_ptr.into(), i32.into()], false);
        let wait_object = module.add_function("WaitForSingleObject", wait_object_ty, None);
        let close_handle_ty = i32.fn_type(&[i8_ptr.into()], false);
        let close_handle = module.add_function("CloseHandle", close_handle_ty, None);

        // Part 6 step 2: bake the registry's shim bindings into this module.
        // Each getter is extern_weak, so linking no shim object is valid.
        let specs = crate::abi::shim_specs();
        let entry_ty = ctx.struct_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let getter_ty = i8_ptr.fn_type(&[], false);
        let mut getters: HashMap<String, FunctionValue<'ctx>> = HashMap::new();
        for spec in &specs {
            if !getters.contains_key(&spec.getter) {
                let getter = module.add_function(&spec.getter, getter_ty, None);
                // Linkage stays external weak (a missing shim resolves to
                // null at link time); visibility is the default.
                getter
                    .as_global_value()
                    .set_visibility(GlobalVisibility::Default);
                getter.set_linkage(Linkage::ExternalWeak);
                getters.insert(spec.getter.clone(), getter);
            }
        }
        let mut shim_entries: Vec<StructValue<'ctx>> = Vec::new();
        for (i, spec) in specs.iter().enumerate() {
            let lang = module.add_global(
                i8.array_type(spec.language.len() as u32 + 1),
                None,
                &format!("shim_lang_{i}"),
            );
            lang.set_visibility(GlobalVisibility::Hidden);
            let bytes: Vec<IntValue<'ctx>> = spec
                .language
                .as_bytes()
                .iter()
                .chain(std::iter::once(&0))
                .map(|b| i8.const_int(*b as u64, false))
                .collect();
            if owns_runtime {
                lang.set_initializer(&i8.const_array(&bytes));
            }
            lang.set_constant(true);
            let getter = getters[&spec.getter].as_global_value().as_pointer_value();
            shim_entries.push(
                entry_ty.const_named_struct(&[lang.as_pointer_value().into(), getter.into()]),
            );
        }
        while shim_entries.len() < specs.len().max(1) {
            shim_entries.push(entry_ty.const_zero());
        }
        let table_ty = entry_ty.array_type(specs.len().max(1) as u32);
        let shim_table = module.add_global(table_ty, None, "press_shim_table");
        if owns_runtime {
            shim_table.set_initializer(&entry_ty.const_array(&shim_entries));
            shim_table.set_linkage(Linkage::Private);
        } else {
            // Declaration only: unit 0 defines the table. (The resolver
            // body is built only there, so nothing here references it.)
            shim_table.set_visibility(GlobalVisibility::Hidden);
        }
        shim_table.set_constant(true);
        let resolver_ty = i8_ptr.fn_type(&[i8_ptr.into(), i8_ptr.into()], false);
        let shim_resolve = module.add_function("press_shim_resolve", resolver_ty, None);
        shim_resolve.set_linkage(Linkage::Private);

        let mut cg = Codegen {
            ctx,
            module,
            builder,
            i32,
            i64,
            i8,
            i8_ptr,
            f64,
            i1,
            printf,
            strcmp_fn,
            strlen_fn,
            press_retain,
            press_release,
            press_arc_alloc,
            press_retain_local,
            press_retain_atomic,
            press_release_local,
            press_release_atomic,
            press_arc_copy_cstr,
            press_value_copy,
            press_truthy,
            press_steal,
            press_foreign,
            press_foreign_count,
            press_plugin_call,
            press_plugin_register,
            uses_plugins: false,
            declared_functions: Vec::new(),
            plugins: HashMap::new(),
            plugin_server: None,
            shim_table,
            shim_resolve,
            foreign_calls: calls_global,
            malloc_fn,
            calloc_fn,
            free_fn,
            realloc_fn,
            press_arr_free,
            pthread_create,
            pthread_join,
            create_thread,
            wait_object,
            close_handle,
            thread_thunks: HashMap::new(),
            function_bodies: HashMap::new(),
            function_arity: HashMap::new(),
            press_arr_alloc,
            press_arr_len,
            press_arr_get,
            press_arr_set,
            press_hash,
            press_gc_tidy,
            foreign_cache: HashMap::new(),
            strings: HashMap::new(),
            functions: HashMap::new(),
            named_values: HashMap::new(),
            mutable_slots: HashMap::new(),
            entry_block: None,
            param_kinds: HashMap::new(),
            function_returns: HashMap::new(),
            numeric_functions: HashMap::new(),
            stolen_languages: BTreeSet::new(),
            tagged_functions: BTreeSet::new(),
            untagged_functions: BTreeSet::new(),
            current_fn: None,
            import_stack: Vec::new(),
            analysis: None,
            owns_runtime,
            arc_enabled: false,
            arc_atomic: false,
            defer_releases: Vec::new(),
            in_tail_self_call: false,
            last_tail_self_call: None,
        };
        if owns_runtime {
            // press_retain/press_release bodies are built in apply_analysis,
            // once ARC is fixed (no-op vs real, §20).
            cg.build_press_hash_body();
            cg.build_press_truthy_body();
            cg.build_press_steal_body();
            cg.build_press_shim_resolve_body(specs.len());
            cg.build_press_foreign_body();
            cg.build_press_foreign_count_body();
            // press_arr_alloc/set bodies are ARC-sensitive (headered alloc;
            // element retain/release) and are built in apply_analysis.
            cg.build_press_arr_len_body();
            cg.build_press_arr_get_body();
            cg.localize_defined_symbols();
        }
        cg
    }

    pub fn module(&self) -> &Module<'ctx> {
        &self.module
    }

    /// §18.2 visibility: every symbol this module *defines* is hidden except
    /// `main`, so the linked executable exports nothing of press's own —
    /// the IR-level replacement for `objcopy --localize-hidden`. External
    /// declarations (libc, the weak shim getters, plugin host entry points)
    /// keep default visibility: a hidden *undefined* symbol cannot bind.
    pub fn localize_defined_symbols(&self) {
        for func in self.module.get_functions() {
            if func.get_name().to_string_lossy() == "main" {
                continue;
            }
            // A symbol with private/internal linkage must keep default
            // visibility — LLVM rejects `private hidden` outright.
            if func.get_linkage() == Linkage::Private || func.get_linkage() == Linkage::Internal {
                continue;
            }
            if func.count_basic_blocks() > 0 {
                func.as_global_value()
                    .set_visibility(GlobalVisibility::Hidden);
            }
        }
        // press_arr_free is defined lazily; handle whatever exists now and
        // again at the end of compile_entry via this same pass.
    }

    // ---- Static representation inference ----------------------------------

    pub(super) fn join_kinds(a: ReprKind, b: ReprKind) -> ReprKind {
        if a == b {
            a
        } else {
            ReprKind::Boxed
        }
    }

    pub(super) fn infer_kind(&self, expr: &Expr, env: &HashMap<String, ReprKind>) -> ReprKind {
        // Free helper with this unit's live tables (mutable slots matter
        // during lowering; empty during analysis).
        let mutable: HashMap<String, ()> =
            self.mutable_slots.keys().map(|k| (k.clone(), ())).collect();
        infer_kind(&self.function_returns, expr, env, &mutable)
    }

    // ---- Value encoding helpers -------------------------------------------

    /// Constant press_val for a tag with a constant integer payload.
    pub(super) fn tag_const(&self, tag: u64, payload: u64) -> IntValue<'ctx> {
        self.i64.const_int(value::encode(tag, payload), false)
    }

    /// Constant for the 4-bit tag field used by the runtime switch.
    pub(super) fn tag_bits_const(&self, tag: u64) -> IntValue<'ctx> {
        self.i64.const_int(((tag + 8) & 0x000F) as u64, false)
    }

    /// Extract the inline f64 from a press_val. The caller must have checked
    /// `is_number` when the value may be tagged.
    pub(super) fn val_to_float(&self, v: IntValue<'ctx>) -> FloatValue<'ctx> {
        let f = self.builder.build_bit_cast(v, self.f64, "num").unwrap();
        match f {
            BasicValueEnum::FloatValue(f) => f,
            _ => unreachable!(),
        }
    }

    /// Bit pattern of an unboxed number. Arithmetic keeps values as `f64`
    /// until they escape, so no per-operation tag check is needed here.
    pub(super) fn num_bits(&self, fv: FloatValue<'ctx>) -> IntValue<'ctx> {
        match self
            .builder
            .build_bit_cast(fv, self.i64, "num_bits")
            .unwrap()
        {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        }
    }

    /// Convert an internal representation to the f64 used by arithmetic.
    /// A number press_val already holds the f64 bits, so a bitcast recovers
    /// it exactly; tagged values bitcast to some NaN, which propagates as
    /// NaN through arithmetic. Runtime callers (e.g. `get()` on a numeric
    //  array) therefore stay numeric without a tag check on this path.
    pub(super) fn as_num(&self, r: Repr<'ctx>) -> FloatValue<'ctx> {
        match r {
            Repr::Num(f) => f,
            Repr::Candidate(v) | Repr::Boxed(v) => self.val_to_float(v),
            Repr::Bool(c) => {
                let f = self
                    .builder
                    .build_unsigned_int_to_float(c, self.f64, "bool_num")
                    .unwrap();
                f
            }
        }
    }

    /// The single coercion point where an unboxed value becomes a `press_val`.
    pub(super) fn as_boxed(&self, r: Repr<'ctx>) -> IntValue<'ctx> {
        match r {
            Repr::Num(f) => self.num_bits(f),
            Repr::Bool(c) => self.bool_val(c),
            Repr::Boxed(v) | Repr::Candidate(v) => v,
        }
    }

    /// Coerce a representation to an i1 boolean value.
    pub(super) fn as_bool(&self, r: Repr<'ctx>) -> IntValue<'ctx> {
        match r {
            Repr::Bool(c) => c,
            Repr::Num(f) => self
                .builder
                .build_float_compare(FloatPredicate::UNE, f, self.f64.const_float(0.0), "bool")
                .unwrap(),
            Repr::Candidate(v) => self.as_bool(Repr::Num(self.val_to_float(v))),
            Repr::Boxed(v) => self.call_truthy(v),
        }
    }

    /// Lower a condition to i1 without boxing when the value is already
    /// numeric or boolean.
    pub(super) fn as_cond(&self, r: Repr<'ctx>) -> IntValue<'ctx> {
        match r {
            Repr::Bool(c) => c,
            Repr::Num(f) => self
                .builder
                .build_float_compare(
                    FloatPredicate::UNE,
                    f,
                    self.f64.const_float(0.0),
                    "num_truthy",
                )
                .unwrap(),
            Repr::Candidate(v) => self.as_cond(Repr::Num(self.val_to_float(v))),
            Repr::Boxed(v) => self.call_truthy(v),
        }
    }

    /// Tag an integer payload (already ptrtoint'd, if a pointer).
    pub(super) fn val_tagged(&self, tag: u64, payload: IntValue<'ctx>) -> IntValue<'ctx> {
        let masked = self
            .builder
            .build_and(
                payload,
                self.i64.const_int(value::PAYLOAD_MASK, false),
                "payload",
            )
            .unwrap();
        self.builder
            .build_or(masked, self.tag_const(tag, 0), "tagged")
            .unwrap()
    }

    /// String literal: the bytes live in a read-only global; the payload is
    /// the low 48 bits of its address. ARC (§20.1) the global
    /// carries a 16-byte immortal header (strong=1, IMMORTAL) and the
    /// payload points past it, so retain/release never write `.rodata`.
    pub(super) fn val_string(&mut self, s: &str) -> IntValue<'ctx> {
        if self.arc_enabled {
            return self.val_string_arc(s);
        }
        let p = self.string_ptr(s);
        let bits = self
            .builder
            .build_ptr_to_int(p, self.i64, "str_bits")
            .unwrap();
        self.val_tagged(value::TAG_STR, bits)
    }

    pub(super) fn val_string_arc(&mut self, s: &str) -> IntValue<'ctx> {
        let key = format!("arcstr:{}", s);
        if let Some(g) = self.strings.get(&key) {
            let base = g.as_pointer_value();
            let payload = unsafe {
                self.builder.build_in_bounds_gep(
                    self.i8,
                    base,
                    &[self.i64.const_int(value::ARC_HEADER_SIZE as u64, false)],
                    "arc_str_payload",
                )
            }
            .unwrap();
            let bits = self
                .builder
                .build_ptr_to_int(payload, self.i64, "arc_str_bits")
                .unwrap();
            return self.val_tagged(value::TAG_STR, bits);
        }
        // [strong=1][weak=0][kind=TAG_STR][flags=IMMORTAL][aux=units][bytes\0]
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&(value::TAG_STR as u16).to_le_bytes());
        bytes.extend_from_slice(&value::ARC_FLAG_IMMORTAL.to_le_bytes());
        let aux = ((s.len() + 1 + 15) / 16) as u32;
        bytes.extend_from_slice(&aux.to_le_bytes());
        bytes.extend_from_slice(s.as_bytes());
        bytes.push(0);
        let arr_ty = self.i8.array_type(bytes.len() as u32);
        let name = format!("arcstr_{}", self.strings.len());
        let g = self.module.add_global(arr_ty, None, &name);
        let init: Vec<_> = bytes
            .iter()
            .map(|b| self.i8.const_int(*b as u64, false))
            .collect();
        g.set_initializer(&self.i8.const_array(&init));
        g.set_linkage(Linkage::Private);
        g.set_constant(true);
        self.strings.insert(key, g);
        // Fresh global: recurse once through the cache-hit path.
        self.val_string_arc(s)
    }

    /// `(v & NAN_MASK) != NAN_MASK` — one AND and one compare.
    pub(super) fn is_number(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        let masked = self
            .builder
            .build_and(v, self.i64.const_int(value::NAN_MASK, false), "isnum_mask")
            .unwrap();
        self.builder
            .build_int_compare(
                IntPredicate::NE,
                masked,
                self.i64.const_int(value::NAN_MASK, false),
                "is_number",
            )
            .unwrap()
    }

    pub(super) fn tag_bits(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        let shifted = self
            .builder
            .build_right_shift(v, self.i64.const_int(48, false), false, "tag_shift")
            .unwrap();
        self.builder
            .build_and(shifted, self.i64.const_int(0x000F, false), "tag_bits")
            .unwrap()
    }

    pub(super) fn is_tag(&self, v: IntValue<'ctx>, tag: u64) -> IntValue<'ctx> {
        let tagged = self.builder.build_not(self.is_number(v), "tagged").unwrap();
        let tag_eq = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                self.tag_bits(v),
                self.tag_bits_const(tag),
                "tag_eq",
            )
            .unwrap();
        self.builder.build_and(tagged, tag_eq, "is_tag").unwrap()
    }

    pub(super) fn payload(&self, v: IntValue<'ctx>) -> IntValue<'ctx> {
        self.builder
            .build_and(v, self.i64.const_int(value::PAYLOAD_MASK, false), "payload")
            .unwrap()
    }

    pub(super) fn payload_ptr(&self, v: IntValue<'ctx>) -> PointerValue<'ctx> {
        self.builder
            .build_int_to_ptr(self.payload(v), self.i8_ptr, "payload_ptr")
            .unwrap()
    }

    pub(super) fn bool_val(&self, cmp: IntValue<'ctx>) -> IntValue<'ctx> {
        let result = self
            .builder
            .build_select(
                cmp,
                self.tag_const(value::TAG_BOOL_TRUE, 0),
                self.tag_const(value::TAG_BOOL_FALSE, 0),
                "bool_val",
            )
            .unwrap();
        match result {
            BasicValueEnum::IntValue(v) => v,
            _ => unreachable!(),
        }
    }

    pub(super) fn string_ptr(&mut self, s: &str) -> PointerValue<'ctx> {
        if let Some(g) = self.strings.get(s) {
            return g.as_pointer_value();
        }
        let g = self
            .builder
            .build_global_string_ptr(s, &format!("str_{}", self.strings.len()))
            .expect("build_global_string_ptr failed");
        self.strings.insert(s.to_string(), g);
        g.as_pointer_value()
    }
}
