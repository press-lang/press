//! Target-initialization helpers, in Rust (plan §18 spike C).
//!
//! LLVM's C header defines `LLVMInitializeAll*`/`LLVMInitializeNative*` as
//! `static inline` functions over the per-target `LLVMInitialize<Name>*`
//! symbols (see `llvm-c/Target.h` in the pinned LLVM 21). The upstream
//! llvm-sys crate wrapped them in a tiny C file compiled with `cc`
//! (`wrappers/target.c`); press's own pipeline must not need a C compiler
//! (§18), so the expansions are written out here in Rust instead.
//!
//! Verified against the pinned libLLVM 21 on this platform: every
//! per-target symbol below is exported (`nm -D libLLVM.so`, spike C).
//! Target lists mirror LLVM 21's `llvm/Config/{Targets,AsmPrinters,
//! AsmParsers,Disassemblers}.def`. When bumping the pinned LLVM,
//! regenerate from those `.def` files.
//!
//! The `LLVM_Initialize*` names keep the old vendors' spelling: inkwell
//! and press call them through `llvm_sys::target`.

use crate::LLVMBool;

// Per-target initializers, exported by libLLVM.
extern "C" {
    fn LLVMInitializeAArch64TargetInfo();
    fn LLVMInitializeAMDGPUTargetInfo();
    fn LLVMInitializeARMTargetInfo();
    fn LLVMInitializeAVRTargetInfo();
    fn LLVMInitializeBPFTargetInfo();
    fn LLVMInitializeHexagonTargetInfo();
    fn LLVMInitializeLanaiTargetInfo();
    fn LLVMInitializeLoongArchTargetInfo();
    fn LLVMInitializeMipsTargetInfo();
    fn LLVMInitializeMSP430TargetInfo();
    fn LLVMInitializeNVPTXTargetInfo();
    fn LLVMInitializePowerPCTargetInfo();
    fn LLVMInitializeRISCVTargetInfo();
    fn LLVMInitializeSparcTargetInfo();
    fn LLVMInitializeSPIRVTargetInfo();
    fn LLVMInitializeSystemZTargetInfo();
    fn LLVMInitializeVETargetInfo();
    fn LLVMInitializeWebAssemblyTargetInfo();
    fn LLVMInitializeX86TargetInfo();
    fn LLVMInitializeXCoreTargetInfo();
    fn LLVMInitializeM68kTargetInfo();
    fn LLVMInitializeXtensaTargetInfo();
    fn LLVMInitializeAArch64Target();
    fn LLVMInitializeAMDGPUTarget();
    fn LLVMInitializeARMTarget();
    fn LLVMInitializeAVRTarget();
    fn LLVMInitializeBPFTarget();
    fn LLVMInitializeHexagonTarget();
    fn LLVMInitializeLanaiTarget();
    fn LLVMInitializeLoongArchTarget();
    fn LLVMInitializeMipsTarget();
    fn LLVMInitializeMSP430Target();
    fn LLVMInitializeNVPTXTarget();
    fn LLVMInitializePowerPCTarget();
    fn LLVMInitializeRISCVTarget();
    fn LLVMInitializeSparcTarget();
    fn LLVMInitializeSPIRVTarget();
    fn LLVMInitializeSystemZTarget();
    fn LLVMInitializeVETarget();
    fn LLVMInitializeWebAssemblyTarget();
    fn LLVMInitializeX86Target();
    fn LLVMInitializeXCoreTarget();
    fn LLVMInitializeM68kTarget();
    fn LLVMInitializeXtensaTarget();
    fn LLVMInitializeAArch64TargetMC();
    fn LLVMInitializeAMDGPUTargetMC();
    fn LLVMInitializeARMTargetMC();
    fn LLVMInitializeAVRTargetMC();
    fn LLVMInitializeBPFTargetMC();
    fn LLVMInitializeHexagonTargetMC();
    fn LLVMInitializeLanaiTargetMC();
    fn LLVMInitializeLoongArchTargetMC();
    fn LLVMInitializeMipsTargetMC();
    fn LLVMInitializeMSP430TargetMC();
    fn LLVMInitializeNVPTXTargetMC();
    fn LLVMInitializePowerPCTargetMC();
    fn LLVMInitializeRISCVTargetMC();
    fn LLVMInitializeSparcTargetMC();
    fn LLVMInitializeSPIRVTargetMC();
    fn LLVMInitializeSystemZTargetMC();
    fn LLVMInitializeVETargetMC();
    fn LLVMInitializeWebAssemblyTargetMC();
    fn LLVMInitializeX86TargetMC();
    fn LLVMInitializeXCoreTargetMC();
    fn LLVMInitializeM68kTargetMC();
    fn LLVMInitializeXtensaTargetMC();
    fn LLVMInitializeAArch64AsmPrinter();
    fn LLVMInitializeAMDGPUAsmPrinter();
    fn LLVMInitializeARMAsmPrinter();
    fn LLVMInitializeAVRAsmPrinter();
    fn LLVMInitializeBPFAsmPrinter();
    fn LLVMInitializeHexagonAsmPrinter();
    fn LLVMInitializeLanaiAsmPrinter();
    fn LLVMInitializeLoongArchAsmPrinter();
    fn LLVMInitializeMipsAsmPrinter();
    fn LLVMInitializeMSP430AsmPrinter();
    fn LLVMInitializeNVPTXAsmPrinter();
    fn LLVMInitializePowerPCAsmPrinter();
    fn LLVMInitializeRISCVAsmPrinter();
    fn LLVMInitializeSparcAsmPrinter();
    fn LLVMInitializeSPIRVAsmPrinter();
    fn LLVMInitializeSystemZAsmPrinter();
    fn LLVMInitializeVEAsmPrinter();
    fn LLVMInitializeWebAssemblyAsmPrinter();
    fn LLVMInitializeX86AsmPrinter();
    fn LLVMInitializeXCoreAsmPrinter();
    fn LLVMInitializeM68kAsmPrinter();
    fn LLVMInitializeXtensaAsmPrinter();
    fn LLVMInitializeAArch64AsmParser();
    fn LLVMInitializeAMDGPUAsmParser();
    fn LLVMInitializeARMAsmParser();
    fn LLVMInitializeAVRAsmParser();
    fn LLVMInitializeBPFAsmParser();
    fn LLVMInitializeHexagonAsmParser();
    fn LLVMInitializeLanaiAsmParser();
    fn LLVMInitializeLoongArchAsmParser();
    fn LLVMInitializeMipsAsmParser();
    fn LLVMInitializeMSP430AsmParser();
    fn LLVMInitializePowerPCAsmParser();
    fn LLVMInitializeRISCVAsmParser();
    fn LLVMInitializeSparcAsmParser();
    fn LLVMInitializeSystemZAsmParser();
    fn LLVMInitializeVEAsmParser();
    fn LLVMInitializeWebAssemblyAsmParser();
    fn LLVMInitializeX86AsmParser();
    fn LLVMInitializeM68kAsmParser();
    fn LLVMInitializeXtensaAsmParser();
    fn LLVMInitializeAArch64Disassembler();
    fn LLVMInitializeAMDGPUDisassembler();
    fn LLVMInitializeARMDisassembler();
    fn LLVMInitializeAVRDisassembler();
    fn LLVMInitializeBPFDisassembler();
    fn LLVMInitializeHexagonDisassembler();
    fn LLVMInitializeLanaiDisassembler();
    fn LLVMInitializeLoongArchDisassembler();
    fn LLVMInitializeMipsDisassembler();
    fn LLVMInitializeMSP430Disassembler();
    fn LLVMInitializePowerPCDisassembler();
    fn LLVMInitializeRISCVDisassembler();
    fn LLVMInitializeSparcDisassembler();
    fn LLVMInitializeSystemZDisassembler();
    fn LLVMInitializeVEDisassembler();
    fn LLVMInitializeWebAssemblyDisassembler();
    fn LLVMInitializeX86Disassembler();
    fn LLVMInitializeXCoreDisassembler();
    fn LLVMInitializeM68kDisassembler();
    fn LLVMInitializeXtensaDisassembler();
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeAllTargetInfos() {
        unsafe { LLVMInitializeAArch64TargetInfo() }
        unsafe { LLVMInitializeAMDGPUTargetInfo() }
        unsafe { LLVMInitializeARMTargetInfo() }
        unsafe { LLVMInitializeAVRTargetInfo() }
        unsafe { LLVMInitializeBPFTargetInfo() }
        unsafe { LLVMInitializeHexagonTargetInfo() }
        unsafe { LLVMInitializeLanaiTargetInfo() }
        unsafe { LLVMInitializeLoongArchTargetInfo() }
        unsafe { LLVMInitializeMipsTargetInfo() }
        unsafe { LLVMInitializeMSP430TargetInfo() }
        unsafe { LLVMInitializeNVPTXTargetInfo() }
        unsafe { LLVMInitializePowerPCTargetInfo() }
        unsafe { LLVMInitializeRISCVTargetInfo() }
        unsafe { LLVMInitializeSparcTargetInfo() }
        unsafe { LLVMInitializeSPIRVTargetInfo() }
        unsafe { LLVMInitializeSystemZTargetInfo() }
        unsafe { LLVMInitializeVETargetInfo() }
        unsafe { LLVMInitializeWebAssemblyTargetInfo() }
        unsafe { LLVMInitializeX86TargetInfo() }
        unsafe { LLVMInitializeXCoreTargetInfo() }
        unsafe { LLVMInitializeM68kTargetInfo() }
        unsafe { LLVMInitializeXtensaTargetInfo() }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeAllTargets() {
        unsafe { LLVMInitializeAArch64Target() }
        unsafe { LLVMInitializeAMDGPUTarget() }
        unsafe { LLVMInitializeARMTarget() }
        unsafe { LLVMInitializeAVRTarget() }
        unsafe { LLVMInitializeBPFTarget() }
        unsafe { LLVMInitializeHexagonTarget() }
        unsafe { LLVMInitializeLanaiTarget() }
        unsafe { LLVMInitializeLoongArchTarget() }
        unsafe { LLVMInitializeMipsTarget() }
        unsafe { LLVMInitializeMSP430Target() }
        unsafe { LLVMInitializeNVPTXTarget() }
        unsafe { LLVMInitializePowerPCTarget() }
        unsafe { LLVMInitializeRISCVTarget() }
        unsafe { LLVMInitializeSparcTarget() }
        unsafe { LLVMInitializeSPIRVTarget() }
        unsafe { LLVMInitializeSystemZTarget() }
        unsafe { LLVMInitializeVETarget() }
        unsafe { LLVMInitializeWebAssemblyTarget() }
        unsafe { LLVMInitializeX86Target() }
        unsafe { LLVMInitializeXCoreTarget() }
        unsafe { LLVMInitializeM68kTarget() }
        unsafe { LLVMInitializeXtensaTarget() }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeAllTargetMCs() {
        unsafe { LLVMInitializeAArch64TargetMC() }
        unsafe { LLVMInitializeAMDGPUTargetMC() }
        unsafe { LLVMInitializeARMTargetMC() }
        unsafe { LLVMInitializeAVRTargetMC() }
        unsafe { LLVMInitializeBPFTargetMC() }
        unsafe { LLVMInitializeHexagonTargetMC() }
        unsafe { LLVMInitializeLanaiTargetMC() }
        unsafe { LLVMInitializeLoongArchTargetMC() }
        unsafe { LLVMInitializeMipsTargetMC() }
        unsafe { LLVMInitializeMSP430TargetMC() }
        unsafe { LLVMInitializeNVPTXTargetMC() }
        unsafe { LLVMInitializePowerPCTargetMC() }
        unsafe { LLVMInitializeRISCVTargetMC() }
        unsafe { LLVMInitializeSparcTargetMC() }
        unsafe { LLVMInitializeSPIRVTargetMC() }
        unsafe { LLVMInitializeSystemZTargetMC() }
        unsafe { LLVMInitializeVETargetMC() }
        unsafe { LLVMInitializeWebAssemblyTargetMC() }
        unsafe { LLVMInitializeX86TargetMC() }
        unsafe { LLVMInitializeXCoreTargetMC() }
        unsafe { LLVMInitializeM68kTargetMC() }
        unsafe { LLVMInitializeXtensaTargetMC() }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeAllAsmPrinters() {
        unsafe { LLVMInitializeAArch64AsmPrinter() }
        unsafe { LLVMInitializeAMDGPUAsmPrinter() }
        unsafe { LLVMInitializeARMAsmPrinter() }
        unsafe { LLVMInitializeAVRAsmPrinter() }
        unsafe { LLVMInitializeBPFAsmPrinter() }
        unsafe { LLVMInitializeHexagonAsmPrinter() }
        unsafe { LLVMInitializeLanaiAsmPrinter() }
        unsafe { LLVMInitializeLoongArchAsmPrinter() }
        unsafe { LLVMInitializeMipsAsmPrinter() }
        unsafe { LLVMInitializeMSP430AsmPrinter() }
        unsafe { LLVMInitializeNVPTXAsmPrinter() }
        unsafe { LLVMInitializePowerPCAsmPrinter() }
        unsafe { LLVMInitializeRISCVAsmPrinter() }
        unsafe { LLVMInitializeSparcAsmPrinter() }
        unsafe { LLVMInitializeSPIRVAsmPrinter() }
        unsafe { LLVMInitializeSystemZAsmPrinter() }
        unsafe { LLVMInitializeVEAsmPrinter() }
        unsafe { LLVMInitializeWebAssemblyAsmPrinter() }
        unsafe { LLVMInitializeX86AsmPrinter() }
        unsafe { LLVMInitializeXCoreAsmPrinter() }
        unsafe { LLVMInitializeM68kAsmPrinter() }
        unsafe { LLVMInitializeXtensaAsmPrinter() }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeAllAsmParsers() {
        unsafe { LLVMInitializeAArch64AsmParser() }
        unsafe { LLVMInitializeAMDGPUAsmParser() }
        unsafe { LLVMInitializeARMAsmParser() }
        unsafe { LLVMInitializeAVRAsmParser() }
        unsafe { LLVMInitializeBPFAsmParser() }
        unsafe { LLVMInitializeHexagonAsmParser() }
        unsafe { LLVMInitializeLanaiAsmParser() }
        unsafe { LLVMInitializeLoongArchAsmParser() }
        unsafe { LLVMInitializeMipsAsmParser() }
        unsafe { LLVMInitializeMSP430AsmParser() }
        unsafe { LLVMInitializePowerPCAsmParser() }
        unsafe { LLVMInitializeRISCVAsmParser() }
        unsafe { LLVMInitializeSparcAsmParser() }
        unsafe { LLVMInitializeSystemZAsmParser() }
        unsafe { LLVMInitializeVEAsmParser() }
        unsafe { LLVMInitializeWebAssemblyAsmParser() }
        unsafe { LLVMInitializeX86AsmParser() }
        unsafe { LLVMInitializeM68kAsmParser() }
        unsafe { LLVMInitializeXtensaAsmParser() }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeAllDisassemblers() {
        unsafe { LLVMInitializeAArch64Disassembler() }
        unsafe { LLVMInitializeAMDGPUDisassembler() }
        unsafe { LLVMInitializeARMDisassembler() }
        unsafe { LLVMInitializeAVRDisassembler() }
        unsafe { LLVMInitializeBPFDisassembler() }
        unsafe { LLVMInitializeHexagonDisassembler() }
        unsafe { LLVMInitializeLanaiDisassembler() }
        unsafe { LLVMInitializeLoongArchDisassembler() }
        unsafe { LLVMInitializeMipsDisassembler() }
        unsafe { LLVMInitializeMSP430Disassembler() }
        unsafe { LLVMInitializePowerPCDisassembler() }
        unsafe { LLVMInitializeRISCVDisassembler() }
        unsafe { LLVMInitializeSparcDisassembler() }
        unsafe { LLVMInitializeSystemZDisassembler() }
        unsafe { LLVMInitializeVEDisassembler() }
        unsafe { LLVMInitializeWebAssemblyDisassembler() }
        unsafe { LLVMInitializeX86Disassembler() }
        unsafe { LLVMInitializeXCoreDisassembler() }
        unsafe { LLVMInitializeM68kDisassembler() }
        unsafe { LLVMInitializeXtensaDisassembler() }
}

/// Initialize the native target (compile-time `target_arch`).
/// Returns 1 on failure (no native target for this arch), as in C.
#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeNativeTarget() -> LLVMBool {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { LLVMInitializeX86TargetInfo() };
        unsafe { LLVMInitializeX86Target() };
        unsafe { LLVMInitializeX86TargetMC() };
        0
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { LLVMInitializeAArch64TargetInfo() };
        unsafe { LLVMInitializeAArch64Target() };
        unsafe { LLVMInitializeAArch64TargetMC() };
        0
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        1
    }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeNativeAsmParser() -> LLVMBool {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { LLVMInitializeX86AsmParser() };
        0
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { LLVMInitializeAArch64AsmParser() };
        0
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        1
    }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeNativeAsmPrinter() -> LLVMBool {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { LLVMInitializeX86AsmPrinter() };
        0
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { LLVMInitializeAArch64AsmPrinter() };
        0
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        1
    }
}

#[cfg(not(feature = "disable-alltargets-init"))]
#[no_mangle]
pub unsafe extern "C" fn LLVM_InitializeNativeDisassembler() -> LLVMBool {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { LLVMInitializeX86Disassembler() };
        0
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { LLVMInitializeAArch64Disassembler() };
        0
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        1
    }
}

