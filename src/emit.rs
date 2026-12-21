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
    CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine, TargetTriple,
};
use inkwell::OptimizationLevel;
use std::path::Path;
use std::sync::Once;

static INIT: Once = Once::new();

/// Initialise every LLVM target once per process. Cheap and idempotent.
fn initialize_targets() {
    INIT.call_once(|| Target::initialize_all(&InitializationConfig::default()));
}

/// The target triple for generated objects and the linker: `PRESS_TARGET`
/// when set (for example `i686-unknown-linux-gnu` for a 32-bit build on a
/// 64-bit host), otherwise the host triple.
pub fn target_triple() -> String {
    if let Ok(value) = std::env::var("PRESS_TARGET") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    let host = TargetMachine::get_default_triple();
    host.as_str().to_string_lossy().into_owned()
}

/// Architecture family of a triple: `x86`, `x86_64`, `aarch64`, or the
/// leading component when it is none of those.
pub fn triple_arch(triple: &str) -> &str {
    let first = triple.split('-').next().unwrap_or("");
    match first {
        "x86_64" | "amd64" => "x86_64",
        "i386" | "i486" | "i586" | "i686" | "x86" => "x86",
        "aarch64" | "arm64" => "aarch64",
        other => other,
    }
}

/// Operating-system family of a triple: `linux`, `macos`, `windows`, or the
/// host OS when the triple does not name one.
pub fn triple_os(triple: &str) -> &str {
    let lower = triple.to_ascii_lowercase();
    if lower.contains("windows") {
        "windows"
    } else if lower.contains("apple") || lower.contains("darwin") || lower.contains("macos") {
        "macos"
    } else if lower.contains("linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Optimise `module` with `default<O2>` and write a native object to `path`
/// for the target triple from [`target_triple`].
pub fn write_object(module: &Module, path: &Path) -> Result<(), String> {
    initialize_targets();
    let triple_name = target_triple();
    let triple = TargetTriple::create(&triple_name);
    let target = Target::from_triple(&triple).map_err(|e| {
        format!(
            "no LLVM target for {}: {}",
            triple_name,
            e.to_string_lossy()
        )
    })?;
    // Mach-O on arm64 requires position-independent code; ELF and COFF use
    // the static relocation model the -no-pie link step expects.
    let reloc = if triple_os(&triple_name) == "macos" {
        RelocMode::PIC
    } else {
        RelocMode::Static
    };
    let machine = target
        .create_target_machine(
            &triple,
            "",
            "",
            OptimizationLevel::Aggressive,
            reloc,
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
        // Object magic depends on the target OS.
        match triple_os(&target_triple()) {
            "macos" => assert!(
                matches!(&bytes[..4], [0xcf, 0xfa, 0xed, 0xfe] | [0xfe, 0xed, 0xfa, 0xce] | [0xca, 0xfe, 0xba, 0xbe]),
                "not a Mach-O object"
            ),
            "windows" => assert!(
                matches!(&bytes[..2], [0x64, 0x86] | [0x4c, 0x01] | [0x64, 0xaa]),
                "not a COFF object"
            ),
            _ => assert_eq!(&bytes[..4], b"\x7fELF", "not an ELF object"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn triples_map_to_arch_and_os() {
        assert_eq!(triple_arch("i686-unknown-linux-gnu"), "x86");
        assert_eq!(triple_arch("x86_64-unknown-linux-gnu"), "x86_64");
        assert_eq!(triple_arch("aarch64-apple-darwin"), "aarch64");
        assert_eq!(triple_os("x86_64-apple-darwin"), "macos");
        assert_eq!(triple_os("x86_64-pc-windows-msvc"), "windows");
        assert_eq!(triple_os("i686-unknown-linux-gnu"), "linux");
    }
}
