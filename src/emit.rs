//! In-process object emission (plan §18.2 stage 4).
//!
//! Replaces the `llc -O2 -relocation-model=static -filetype=obj` subprocess
//! that `rho build` and `press_bench` used to run: the module is optimised
//! with the new pass manager (`default<O2>`) and written as a native object by
//! an in-process `TargetMachine`. `rho` therefore does not need `llc` on PATH.
//!
//! The `RHO_TOOLCHAIN=legacy` subprocess path was retired at the §18
//! exit: `rho build` needs neither `llc` nor a C driver any more.

use inkwell::module::Module;
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::{
    CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine,
};
use inkwell::OptimizationLevel;
use std::path::Path;
use std::sync::Once;

static INIT: Once = Once::new();

/// Initialise every LLVM target once per process. Cheap and idempotent.
fn initialize_targets() {
    INIT.call_once(|| Target::initialize_all(&InitializationConfig::default()));
}

/// Optimise `module` with `default<O2>` and write a native object to `path`.
///
/// The relocation model matches the previous `llc` invocation (`static`), so
/// the `-no-pie` link step below it is unchanged. The target is the host
/// triple: press is Linux x86-64/aarch64 only (plan P7).
pub fn write_object(module: &Module, path: &Path) -> Result<(), String> {
    initialize_targets();
    let triple = TargetMachine::get_default_triple();
    let triple_name = triple.as_str().to_string_lossy().into_owned();
    let target = Target::from_triple(&triple).map_err(|e| {
        format!(
            "no LLVM target for {}: {}",
            triple_name,
            e.to_string_lossy()
        )
    })?;
    let machine = target
        .create_target_machine(
            &triple,
            "",
            "",
            OptimizationLevel::Aggressive,
            RelocMode::Static,
            CodeModel::Default,
        )
        .ok_or_else(|| format!("cannot create a TargetMachine for {}", triple_name))?;
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    module
        .run_passes("default<O2>", &machine, PassBuilderOptions::create())
        .map_err(|e| format!("optimisation passes failed: {}", e.to_string_lossy()))?;
    machine
        .write_to_file(module, FileType::Object, path)
        .map_err(|e| format!("object emission failed: {}", e.to_string_lossy()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use inkwell::context::Context;

    #[test]
    fn writes_a_native_object() {
        let ctx = Context::create();
        let module = ctx.create_module("emit_test");
        let i64t = ctx.i64_type();
        let fnty = i64t.fn_type(&[], false);
        let f = module.add_function("answer", fnty, None);
        let bb = ctx.append_basic_block(f, "entry");
        let builder = ctx.create_builder();
        builder.position_at_end(bb);
        builder
            .build_return(Some(&i64t.const_int(42, false)))
            .unwrap();

        let path = std::env::temp_dir().join(format!(
            "press_emit_test_{}_{}.o",
            std::process::id(),
            module.get_name().to_string_lossy()
        ));
        write_object(&module, &path).expect("write_object failed");
        let bytes = std::fs::read(&path).expect("object file missing");
        assert!(bytes.len() > 16, "object file is empty");
        // ELF magic: press targets Linux x86-64/aarch64 only (plan P7).
        assert_eq!(&bytes[..4], b"\x7fELF", "not an ELF object");
        let _ = std::fs::remove_file(&path);
    }
}
