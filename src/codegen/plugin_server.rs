use super::*;
use inkwell::values::BasicMetadataValueEnum;

/// Build the export table and serve the plugin protocol from `main`. Called
/// only when `rho.list` has `"plugins": true`.
impl<'ctx> Codegen<'ctx> {
    pub fn set_plugin_server(&mut self, server: PluginServer) {
        self.plugin_server = Some(server);
    }

    fn build_plugin_export_wrapper(
        &mut self,
        index: usize,
        name: &str,
        arity: usize,
    ) -> Result<FunctionValue<'ctx>, String> {
        let target = self.functions.get(name).cloned().ok_or_else(|| {
            format!("plugin function `{name}` is not defined in the press source")
        })?;
        let wrapper_name = format!("press_plugin_export_{index}");
        let wrapper_ty = self
            .i64
            .fn_type(&[self.i8_ptr.into(), self.i32.into()], false);
        let wrapper = self
            .module
            .add_function(&wrapper_name, wrapper_ty, Some(Linkage::Private));
        let saved = self.builder.get_insert_block();
        let entry = self.ctx.append_basic_block(wrapper, "entry");
        self.builder.position_at_end(entry);
        let args_ptr = match wrapper.get_nth_param(0) {
            Some(BasicValueEnum::PointerValue(p)) => p,
            _ => return Err("plugin export argument is not a pointer".into()),
        };
        let numeric = self.numeric_functions.get(name).copied().unwrap_or(false);
        let mut args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::with_capacity(arity);
        for i in 0..arity {
            let idx = self.i64.const_int(i as u64, false);
            let slot = unsafe {
                self.builder
                    .build_in_bounds_gep(self.i64, args_ptr, &[idx], "export_arg")
            }
            .map_err(|e| e.to_string())?;
            let raw = self
                .builder
                .build_load(self.i64, slot, "export_val")
                .map_err(|e| e.to_string())?
                .into_int_value();
            if numeric {
                args.push(self.val_to_float(raw).into());
            } else {
                args.push(raw.into());
            }
        }
        let call = self
            .builder
            .build_call(target, &args, "export_call")
            .map_err(|e| e.to_string())?;
        let out = match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::FloatValue(f)) => self.num_bits(f),
            ValueKind::Basic(BasicValueEnum::IntValue(i)) => i,
            _ => {
                return Err(format!(
                    "plugin function `{name}` returned an unexpected value"
                ))
            }
        };
        self.builder
            .build_return(Some(&out))
            .map_err(|e| e.to_string())?;
        if let Some(block) = saved {
            self.builder.position_at_end(block);
        }
        Ok(wrapper)
    }

    pub(super) fn compile_plugin_server_entry(
        &mut self,
        server: &PluginServer,
    ) -> Result<IntValue<'ctx>, String> {
        let arities: HashMap<String, usize> = self
            .analysis
            .as_ref()
            .map(|a| {
                a.fn_defs
                    .iter()
                    .map(|(name, params, _)| (name.clone(), params.len()))
                    .collect()
            })
            .unwrap_or_default();
        let entry_ty = self.ctx.struct_type(
            &[
                self.i8_ptr.into(),
                self.i32.into(),
                self.i32.into(),
                self.i8_ptr.into(),
            ],
            false,
        );
        let mut entries: Vec<StructValue<'ctx>> = Vec::with_capacity(server.functions.len());
        for (index, name) in server.functions.iter().enumerate() {
            let arity = *arities.get(name).ok_or_else(|| {
                format!("plugin function `{name}` is not defined in the press source")
            })?;
            let wrapper = self.build_plugin_export_wrapper(index, name, arity)?;
            let name_ptr = self.string_ptr(name);
            entries.push(entry_ty.const_named_struct(&[
                name_ptr.into(),
                self.i32.const_int(arity as u64, false).into(),
                self.i32.const_int(0, false).into(),
                wrapper.as_global_value().as_pointer_value().into(),
            ]));
        }
        if entries.is_empty() {
            return Err("plugin build has no exported functions".to_string());
        }
        let table_ty = entry_ty.array_type(entries.len() as u32);
        let table = self
            .module
            .add_global(table_ty, None, "press_plugin_exports");
        table.set_initializer(&entry_ty.const_array(&entries));
        table.set_constant(true);
        table.set_linkage(Linkage::Private);

        let serve_ty = self.i32.fn_type(
            &[
                self.i8_ptr.into(),
                self.i8_ptr.into(),
                self.i8_ptr.into(),
                self.i32.into(),
            ],
            false,
        );
        let serve = match self.module.get_function("press_plugin_serve") {
            Some(f) => f,
            None => self
                .module
                .add_function("press_plugin_serve", serve_ty, None),
        };
        let tag_ptr = self.string_ptr(&server.tag);
        let version_ptr = self.string_ptr(&server.version);
        let call = self
            .builder
            .build_call(
                serve,
                &[
                    tag_ptr.into(),
                    version_ptr.into(),
                    table.as_pointer_value().into(),
                    self.i32.const_int(entries.len() as u64, false).into(),
                ],
                "plugin_serve",
            )
            .map_err(|e| e.to_string())?;
        let out = match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(i)) => i,
            _ => return Err("press_plugin_serve did not return an integer".to_string()),
        };
        Ok(out)
    }
}
