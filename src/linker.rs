//! Linking without a C compiler driver (plan §18.2 stage 5).
//!
//! `rho build` and `press_bench` link the generated objects with `ld.lld`
//! directly. The CRT objects and runtime libraries that `gcc` used to supply
//! are located by searching the standard library directories — press never
//! invokes `gcc`/`cc` to find them. Link order mirrors the historical
//! `gcc -no-pie` invocation: `crt1 crti crtbegin [objects] libgcc libgcc_s
//! libc libgcc libgcc_s crtend crtn` with the host dynamic linker.
//!
//! The Linux emulation (`-flavor gnu -m elf_*`) is the only one press
//! commits to (plan P7). On macOS and Windows `find_ld_lld()` additionally
//! probes the common LLVM installations, and `link()` dispatches to
//! platform-specific argument layouts; if the host's toolchain cannot be
//! located the build stops naming the missing tool, as on Linux.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Locate `ld.lld`: PATH first, then `$LLVM_SYS_211_PREFIX/bin`.
/// Probing `--version` keeps a broken stub off the default path.
pub fn find_ld_lld() -> Option<PathBuf> {
    if probe_ld_lld(&PathBuf::from("ld.lld")) {
        return Some(PathBuf::from("ld.lld"));
    }
    #[cfg(target_os = "macos")]
    if probe_ld_lld(&PathBuf::from("ld64.lld")) {
        return Some(PathBuf::from("ld64.lld"));
    }
    if let Ok(prefix) = std::env::var("LLVM_SYS_211_PREFIX") {
        let path = Path::new(&prefix).join("bin").join(ld_lld_name());
        if probe_ld_lld(&path) {
            return Some(path);
        }
        // Homebrew LLVM may ship ld64.lld without ld.lld.
        if cfg!(target_os = "macos") {
            let alt = Path::new(&prefix).join("bin").join("ld64.lld");
            if probe_ld_lld(&alt) {
                return Some(alt);
            }
        }
    }
    // Distro layout: /usr/lib/llvm-<major>/bin/ld.lld with no PATH entry
    // and no prefix var (the §18 exit removed the C-driver fallback, so
    // discovery must not depend on the caller's environment).
    if let Ok(entries) = std::fs::read_dir("/usr/lib") {
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("llvm-"))
            })
            .map(|p| p.join("bin").join(ld_lld_name()))
            .filter(|p| p.is_file())
            .collect();
        candidates.sort();
        // Prefer the newest LLVM directory (highest major sorts last
        // lexicographically for the common llvm-21 shape; take any hit).
        if let Some(path) = candidates.into_iter().next() {
            if probe_ld_lld(&path) {
                return Some(path);
            }
        }
    }
    // Platform-specific fallback locations (no-op on Linux unless the file
    // happens to exist).
    for extra in ld_lld_extra_locations() {
        if probe_ld_lld(&extra) {
            return Some(extra);
        }
    }
    None
}

/// Probe a candidate `ld.lld` (or `lld-link.exe` on Windows) by running it
/// with `--version`; a broken stub on PATH must not be silently used.
fn probe_ld_lld(path: &Path) -> bool {
    Command::new(path)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The linker driver name for the host: `ld.lld` on Unix-like hosts,
/// `lld-link.exe` on Windows (which also understands `-flavor link` args).
fn ld_lld_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "lld-link.exe"
    } else {
        "ld.lld"
    }
}

/// Additional places to look for the linker on hosts whose standard layout
/// press does not commit to. Probed only by existence, so this is a no-op on
/// Linux.
fn ld_lld_extra_locations() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        out.push(PathBuf::from(
            "/Library/Developer/CommandLineTools/usr/bin/ld.lld",
        ));
        out.push(PathBuf::from("/usr/local/opt/llvm/bin/ld.lld"));
        out.push(PathBuf::from("/opt/homebrew/bin/ld.lld"));
    }
    if cfg!(target_os = "windows") {
        if let Ok(prefix) = std::env::var("LLVM_SYS_211_PREFIX") {
            out.push(Path::new(&prefix).join("bin").join("ld.lld.exe"));
        }
        out.push(PathBuf::from("C:\\Program Files\\LLVM\\bin\\ld.lld.exe"));
    }
    out
}

/// Add every `<root>/<triple>/<version>` directory for `arch`, newest GCC
/// major first. Fedora keeps its CRT and libgcc in /usr/lib64 and
/// /usr/lib/gcc/<triple>/<version>, Arch in /usr/lib and
/// /usr/lib/gcc/<triple>/<version>, and Debian's gcc-multilib keeps 32-bit
/// libraries in a `32` subdirectory of the 64-bit triple's version directory.
fn push_gcc_dirs(dirs: &mut Vec<PathBuf>, roots: &[&str], arch: &str) {
    let mut versions: Vec<PathBuf> = Vec::new();
    let triple_matches = |triple_name: &str| -> bool {
        match arch {
            "x86" => triple_name.starts_with("i386")
                || triple_name.starts_with("i486")
                || triple_name.starts_with("i586")
                || triple_name.starts_with("i686"),
            "x86_64" => triple_name.starts_with("x86_64"),
            "aarch64" => triple_name.starts_with("aarch64"),
            _ => true,
        }
    };
    for root in roots {
        let Ok(triples) = fs::read_dir(root) else {
            continue;
        };
        for triple in triples.flatten() {
            let triple_path = triple.path();
            if !triple_path.is_dir() {
                continue;
            }
            let triple_name = triple_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let Ok(entries) = fs::read_dir(&triple_path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                if triple_matches(&triple_name) {
                    versions.push(path.clone());
                }
                // Debian/Ubuntu gcc-multilib: <64-bit triple>/<version>/32.
                if arch == "x86" {
                    let multilib = path.join("32");
                    if multilib.is_dir() {
                        versions.push(multilib);
                    }
                }
            }
        }
    }
    let major = |p: &Path| -> u32 {
        p.parent()
            .and_then(|p| p.file_name())
            .or_else(|| p.file_name())
            .and_then(|n| n.to_str())
            .and_then(|n| n.split('.').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    versions.sort_by(|a, b| major(b).cmp(&major(a)).then_with(|| b.cmp(a)));
    versions.dedup();
    dirs.extend(versions);
}

/// Multiarch and 32/64-bit library roots for one target architecture.
fn arch_library_dirs(base: &Path, arch: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |rel: &str| {
        let path = if base.as_os_str().is_empty() {
            PathBuf::from(format!("/{rel}"))
        } else {
            base.join(rel)
        };
        out.push(path);
    };
    match arch {
        "x86" => {
            push("usr/lib/i386-linux-gnu");
            push("lib/i386-linux-gnu");
            push("usr/lib32");
            push("lib32");
        }
        "x86_64" => {
            push("usr/lib/x86_64-linux-gnu");
            push("lib/x86_64-linux-gnu");
            push("usr/lib64");
            push("lib64");
        }
        "aarch64" => {
            push("usr/lib/aarch64-linux-gnu");
            push("lib/aarch64-linux-gnu");
            push("usr/lib64");
            push("lib64");
        }
        _ => {
            push("usr/lib64");
            push("lib64");
        }
    }
    out
}

/// MSVC library directories for `arch`, found through `LIB`, `vswhere`, and
/// the Windows Kits layout so `lld-link` can find the CRT without a developer
/// command prompt.
fn windows_msvc_dirs(arch: &str) -> Vec<PathBuf> {
    let arch_dir = match arch {
        "x86" => "x86",
        "aarch64" => "arm64",
        _ => "x64",
    };
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(lib_env) = std::env::var("LIB") {
        out.extend(std::env::split_paths(&lib_env));
    }
    let vswhere = PathBuf::from(
        r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe",
    );
    if vswhere.is_file() {
        if let Ok(o) = Command::new(&vswhere)
            .args(["-latest", "-products", "*", "-property", "installationPath"])
            .output()
        {
            if o.status.success() {
                let vs = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
                if let Ok(entries) = fs::read_dir(vs.join("VC/Tools/MSVC")) {
                    let mut versions: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .collect();
                    versions.sort();
                    versions.reverse();
                    for v in versions {
                        out.push(v.join("lib").join(arch_dir));
                    }
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(r"C:\Program Files (x86)\Windows Kits\10\Lib") {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for v in versions {
            for sub in ["ucrt", "um"] {
                out.push(v.join(sub).join(arch_dir));
            }
        }
    }
    out
}

/// Library directories for the target triple, most specific first. The Linux
/// entries cover x86-64, aarch64 and i386; macOS and Windows entries let a
/// locally installed toolchain be found without a compiler driver.
fn library_dirs() -> Vec<PathBuf> {
    let triple = crate::emit::target_triple();
    let arch = crate::emit::triple_arch(&triple).to_string();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let root = Path::new("");
    dirs.extend(arch_library_dirs(root, &arch));
    dirs.push(PathBuf::from("/usr/lib"));
    dirs.push(PathBuf::from("/lib"));
    // GCC's target directories differ per distro: x86_64-linux-gnu on Debian
    // and Ubuntu, x86_64-redhat-linux on Fedora, x86_64-pc-linux-gnu on Arch.
    push_gcc_dirs(
        &mut dirs,
        &["/usr/lib/gcc", "/usr/lib64/gcc", "/lib/gcc", "/lib64/gcc"],
        &arch,
    );
    // macOS: the SDK keeps crt1.o and libSystem under the CommandLineTools
    // SDK; /usr/lib holds them on older systems.
    if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/usr/lib"));
        if let Ok(entries) = fs::read_dir("/Library/Developer/CommandLineTools/SDKs") {
            for sdk in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
                dirs.push(sdk.join("usr/lib"));
            }
        }
        dirs.push(PathBuf::from("/usr/local/lib"));
    }
    // Windows: MSVC and Windows SDK library directories.
    if cfg!(target_os = "windows") {
        dirs.extend(windows_msvc_dirs(&arch));
    }
    // A user-supplied sysroot prefix (cross builds, local toolchains).
    if let Ok(sysroot) = std::env::var("PRESS_SYSROOT") {
        let base = PathBuf::from(sysroot);
        let mut sysroot_dirs = arch_library_dirs(&base, &arch);
        sysroot_dirs.push(base.join("usr/lib"));
        sysroot_dirs.push(base.join("lib"));
        let gcc_roots = [
            base.join("usr/lib/gcc"),
            base.join("usr/lib64/gcc"),
            base.join("lib/gcc"),
            base.join("lib64/gcc"),
        ];
        for root in &gcc_roots {
            let Some(root_str) = root.to_str() else {
                continue;
            };
            push_gcc_dirs(&mut sysroot_dirs, &[root_str], &arch);
        }
        sysroot_dirs.extend(dirs);
        dirs = sysroot_dirs;
    }
    dirs
}

fn find_in_dirs(name: &str) -> Option<PathBuf> {
    library_dirs()
        .iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The CRT set and runtime libraries, in link order. `head` is
/// `crt1 crti crtbegin`, `libs` the runtime archives/shared objects,
/// `tail` is `crtend crtn`.
pub struct CrtSet {
    pub head: Vec<PathBuf>,
    pub libs: Vec<PathBuf>,
    pub tail: Vec<PathBuf>,
}

pub fn crt_objects() -> Result<CrtSet, String> {
    if cfg!(target_os = "linux") {
        return linux_crt_objects();
    }
    if cfg!(target_os = "macos") {
        return macos_crt_objects();
    }
    if cfg!(target_os = "windows") {
        return windows_crt_objects();
    }
    Err("press does not support linking on this host".to_string())
}

/// Linux: `crt1 crti crtbegin`, `libgcc libgcc_s libc libm`, `crtend crtn`.
fn linux_crt_objects() -> Result<CrtSet, String> {
    let find = |names: &[&str]| -> Result<Vec<PathBuf>, String> {
        let mut out = Vec::new();
        for name in names {
            match find_in_dirs(name) {
                Some(p) => out.push(p),
                None => return Err(format!("cannot locate {name} in {}", search_summary())),
            }
        }
        Ok(out)
    };
    let mut libs = find(&["libgcc.a", "libgcc_s.so.1", "libc.so"])?;
    // libm is optional at the CRT level: lowered WASM modules (QuickJS and
    // other C-based runtimes) call math intrinsics such as nearbyint that
    // glibc keeps in libm. Older/minimal systems that fold libm into libc
    // still link without it.
    if let Some(libm) = find_in_dirs("libm.so").or_else(|| find_in_dirs("libm.so.6")) {
        libs.push(libm);
    }
    Ok(CrtSet {
        head: find(&["crt1.o", "crti.o", "crtbegin.o"])?,
        tail: find(&["crtend.o", "crtn.o"])?,
        libs,
    })
}

/// macOS SDK root, if one can be found: `PRESS_SYSROOT`, `xcrun`, or the
/// usual CommandLineTools / Xcode locations. Used for `-syslibroot` and to
/// locate `libSystem`.
fn macos_sysroot() -> Option<PathBuf> {
    if let Ok(s) = std::env::var("PRESS_SYSROOT") {
        if Path::new(&s).is_dir() {
            return Some(PathBuf::from(s));
        }
    }
    if let Ok(out) = Command::new("xcrun").args(["--show-sdk-path"]).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() && Path::new(&s).is_dir() {
                return Some(PathBuf::from(s));
            }
        }
    }
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from("/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"),
        PathBuf::from("/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"),
    ];
    if let Ok(entries) = fs::read_dir("/Library/Developer/CommandLineTools/SDKs") {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("MacOSX")) {
                candidates.push(p);
            }
        }
    }
    candidates.into_iter().find(|p| p.is_dir())
}

fn macos_lib_system_in(root: &Path) -> Option<PathBuf> {
    let lib = root.join("usr/lib");
    for name in ["libSystem.tbd", "libSystem.dylib"] {
        let p = lib.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// macOS: no CRT object pair is needed by the Mach-O driver (the program's
/// `_main` is the entry point); only `libSystem` is linked. Returned in
/// `libs` as the SDK's `libSystem.tbd`/`.dylib`.
fn macos_crt_objects() -> Result<CrtSet, String> {
    let sysroot = macos_sysroot();
    let lib_system = sysroot
        .as_deref()
        .and_then(macos_lib_system_in)
        .or_else(|| find_in_dirs("libSystem.tbd"))
        .or_else(|| find_in_dirs("libSystem.dylib"))
        .ok_or_else(|| format!("cannot locate libSystem in {}", search_summary()))?;
    Ok(CrtSet {
        head: Vec::new(),
        tail: Vec::new(),
        libs: vec![lib_system],
    })
}

/// Windows: no CRT object files are strictly required by lld-link; link
/// against the import libraries that can be found.
fn windows_crt_objects() -> Result<CrtSet, String> {
    let mut libs = Vec::new();
    for name in [
        "kernel32.lib",
        "libcmt.lib",
        "oldnames.lib",
        "ucrt.lib",
        "legacy_stdio_definitions.lib",
    ] {
        if let Some(p) = find_in_dirs(name) {
            libs.push(p);
        }
    }
    if libs.is_empty() {
        return Err(format!(
            "cannot locate MSVC runtime libraries (set LIB or install Visual Studio Build Tools); searched {}",
            search_summary()
        ));
    }
    Ok(CrtSet {
        head: Vec::new(),
        tail: Vec::new(),
        libs,
    })
}

fn search_summary() -> String {
    library_dirs()
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// ELF emulation and dynamic linker for a target architecture.
fn linux_link_layout(arch: &str) -> (&'static str, &'static str) {
    match arch {
        "x86" => ("elf_i386", "/lib/ld-linux.so.2"),
        "aarch64" => ("aarch64linux", "/lib/ld-linux-aarch64.so.1"),
        _ => ("elf_x86_64", "/lib64/ld-linux-x86-64.so.2"),
    }
}

/// `ld.lld -flavor gnu` arguments matching the historical `gcc -no-pie`
/// link on this host. The emulation string and `-m` flag are the two
/// arch-specific choices (P7).
fn gnu_link_args(crt: &CrtSet, objects: &[PathBuf], out: &Path) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let triple = crate::emit::target_triple();
    let (emulation, dynamic_linker) = linux_link_layout(crate::emit::triple_arch(&triple));
    let mut args: Vec<OsString> = [
        "-flavor",
        "gnu",
        "--build-id",
        "--eh-frame-hdr",
        "-m",
        emulation,
        "--hash-style=gnu",
        "--as-needed",
        "-dynamic-linker",
        dynamic_linker,
        "-z",
        "relro",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    args.extend(crt.head.iter().map(|p| p.as_os_str().to_owned()));
    args.extend(objects.iter().map(|p| p.as_os_str().to_owned()));
    // The second (libgcc, libgcc_s) pair resolves symbols libc pulled in —
    // the same group gcc passes around the objects.
    for name in ["libgcc.a", "libgcc_s.so.1"] {
        args.push(
            crt.libs
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
                .map(|p| p.as_os_str().to_owned())
                .unwrap_or_else(|| OsString::from(name)),
        );
    }
    args.extend(crt.libs.iter().map(|p| p.as_os_str().to_owned()));
    for name in ["libgcc.a", "libgcc_s.so.1"] {
        args.push(
            crt.libs
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
                .map(|p| p.as_os_str().to_owned())
                .unwrap_or_else(|| OsString::from(name)),
        );
    }
    args.extend(crt.tail.iter().map(|p| p.as_os_str().to_owned()));
    args.push(OsString::from("-o"));
    args.push(out.as_os_str().to_owned());
    args
}

/// Link `objects` into `out` with the host's LLD driver. Returns Err naming
/// the missing tool when `ld.lld`/`lld-link.exe` or the CRT set cannot be
/// located. Extra `-l*`/`-L*` flags (shim libraries) are appended after the
/// objects, exactly as the old driver link did. gcc-driver `-Wl,a,b` flags
/// (found in older registry entries) are expanded to plain linker arguments,
/// since `ld.lld` itself rejects the `-Wl,` form.
pub fn link(
    ld_path: &Path,
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
) -> Result<(), String> {
    if cfg!(target_os = "linux") {
        return linux_link(ld_path, objects, out, ldflags);
    }
    if cfg!(target_os = "macos") {
        return macos_link(ld_path, objects, out, ldflags);
    }
    if cfg!(target_os = "windows") {
        return windows_link(ld_path, objects, out, ldflags);
    }
    Err("press does not support linking on this host".to_string())
}

/// Linux link: `-flavor gnu` with the glibc CRT set and the host dynamic
/// linker.
fn linux_link(
    ld_path: &Path,
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
) -> Result<(), String> {
    let crt = crt_objects()?;
    let mut cmd = Command::new(ld_path);
    cmd.args(gnu_link_args(&crt, objects, out));
    for flag in expand_driver_flags(ldflags) {
        cmd.arg(flag);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("ld.lld invocation failed: {e}"))?;
    if !status.success() {
        return Err("ld.lld link failed".to_string());
    }
    Ok(())
}

/// ld64.lld driver name: `ld64.lld` is the Mach-O LLD driver. `ld.lld`
/// also accepts `-flavor darwin`; probe both.
fn find_macho_lld() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![PathBuf::from("ld64.lld")];
    if let Ok(prefix) = std::env::var("LLVM_SYS_211_PREFIX") {
        candidates.push(Path::new(&prefix).join("bin").join("ld64.lld"));
    }
    for extra in [
        "/Library/Developer/CommandLineTools/usr/bin/ld64.lld",
        "/usr/local/opt/llvm/bin/ld64.lld",
        "/opt/homebrew/bin/ld64.lld",
        "/opt/homebrew/opt/llvm/bin/ld64.lld",
    ] {
        candidates.push(PathBuf::from(extra));
    }
    // Homebrew keeps versioned LLVM formulae under opt/llvm@<major>.
    for opt in ["/opt/homebrew/opt", "/usr/local/opt"] {
        if let Ok(entries) = fs::read_dir(opt) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("llvm") {
                    candidates.push(entry.path().join("bin").join("ld64.lld"));
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir("/usr/lib") {
        let mut llvm: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("llvm-")))
            .map(|p| p.join("bin").join("ld64.lld"))
            .filter(|p| p.is_file())
            .collect();
        llvm.sort();
        candidates.extend(llvm);
    }
    candidates.into_iter().find(|p| probe_ld_lld(p))
}

/// Build the `ld64.lld` argument list for a Mach-O executable. `arch` is
/// `arm64` or `x86_64`; `sysroot` adds `-syslibroot`; `-lSystem` is added
/// after the objects so libc symbols resolve.
fn macho_link_args(
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
    arch: &str,
    min_version: &str,
    sysroot: Option<&Path>,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let mut args: Vec<OsString> = [
        "-flavor",
        "darwin",
        "-arch",
        arch,
        "-platform_version",
        "macos",
        min_version,
        min_version,
        "-e",
        "_main",
        "-o",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    args.push(out.as_os_str().to_owned());
    if let Some(root) = sysroot {
        args.push(OsString::from("-syslibroot"));
        args.push(root.as_os_str().to_owned());
        args.push(OsString::from("-L"));
        args.push(root.join("usr/lib").into_os_string());
    }
    args.extend(objects.iter().map(|p| p.as_os_str().to_owned()));
    // ld64.lld rejects undefined symbols even when the object marks the
    // reference weak (the ELF linkers accept extern_weak). The shim getters
    // are extern_weak by design (§18: a shim that was not linked resolves to
    // null), so whitelist each getter as a runtime lookup instead of
    // weakening error detection for every symbol with -undefined.
    let mut seen: Vec<String> = Vec::new();
    for spec in crate::abi::shim_specs() {
        if !seen.contains(&spec.getter) {
            seen.push(spec.getter.clone());
            args.push(OsString::from("-U"));
            args.push(OsString::from(format!("_{}", spec.getter)));
        }
    }
    for flag in expand_driver_flags(ldflags) {
        args.push(OsString::from(flag));
    }
    args.push(OsString::from("-lSystem"));
    args
}

/// macOS link: Mach-O `ld64.lld` driver with the SDK sysroot and `-lSystem`.
fn macos_link(
    _ld_path: &Path,
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
) -> Result<(), String> {
    let driver = find_macho_lld()
        .ok_or_else(|| "cannot locate ld64.lld for Mach-O linking".to_string())?;
    let sysroot = macos_sysroot();
    if macos_crt_objects().is_err() && sysroot.is_none() {
        return Err(format!(
            "cannot locate libSystem or a macOS SDK (set PRESS_SYSROOT); searched {}",
            search_summary()
        ));
    }
    let triple = crate::emit::target_triple();
    let arch = match crate::emit::triple_arch(&triple) {
        "aarch64" => "arm64",
        "x86" => "i386",
        _ => "x86_64",
    };
    let version = std::env::var("PRESS_MACOS_VERSION").unwrap_or_else(|_| "11.0".to_string());
    let mut args = macho_link_args(objects, out, ldflags, arch, &version, sysroot.as_deref());
    // The dedicated `ld64.lld` driver does not take the `-flavor darwin`
    // prefix that `ld.lld` uses to select Mach-O mode.
    if driver
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("ld64"))
    {
        args.drain(0..2);
    }
    let status = Command::new(&driver)
        .args(&args)
        .status()
        .map_err(|e| format!("ld64.lld invocation failed: {e}"))?;
    if !status.success() {
        return Err("ld64.lld link failed".to_string());
    }
    Ok(())
}

/// Build the `lld-link` (COFF) argument list for a Windows x64 console
/// executable. gcc-style flags from ecosystem files (`-lfoo`, `-Ldir`) are
/// mapped to `foo.lib` / `/LIBPATH:`; other flags pass through.
fn windows_link_args(
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
    lib_dirs: &[PathBuf],
) -> Vec<std::ffi::OsString> {
    let triple = crate::emit::target_triple();
    windows_link_args_for(
        crate::emit::triple_arch(&triple),
        objects,
        out,
        ldflags,
        lib_dirs,
    )
}

fn windows_link_args_for(
    arch: &str,
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
    lib_dirs: &[PathBuf],
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let machine = match arch {
        "x86" => "X86",
        "aarch64" => "ARM64",
        _ => "X64",
    };
    let mut args: Vec<OsString> = vec![
        OsString::from("/nologo"),
        OsString::from(format!("/MACHINE:{machine}")),
        OsString::from("/SUBSYSTEM:CONSOLE"),
        OsString::from("/ENTRY:mainCRTStartup"),
    ];
    args.push(OsString::from(format!("/OUT:{}", out.display())));
    for dir in lib_dirs {
        args.push(OsString::from(format!("/LIBPATH:{}", dir.display())));
    }
    args.extend(objects.iter().map(|p| p.as_os_str().to_owned()));
    for flag in expand_driver_flags(ldflags) {
        if let Some(lib) = flag.strip_prefix("-l") {
            args.push(OsString::from(format!("{lib}.lib")));
        } else if let Some(dir) = flag.strip_prefix("-L") {
            args.push(OsString::from(format!("/LIBPATH:{dir}")));
        } else {
            args.push(OsString::from(flag));
        }
    }
    args
}

/// Windows link: `lld-link.exe` with MSVC-style arguments and the CRT/MSVC
/// library directories found by [`windows_msvc_dirs`].
fn windows_link(
    ld_path: &Path,
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
) -> Result<(), String> {
    let crt = crt_objects()?;
    let mut lib_dirs = library_dirs();
    if let Ok(lib_env) = std::env::var("LIB") {
        lib_dirs.extend(std::env::split_paths(&lib_env));
    }
    let mut args = windows_link_args(objects, out, ldflags, &lib_dirs);
    for p in crt.head.iter().chain(crt.libs.iter()).chain(crt.tail.iter()) {
        args.push(p.as_os_str().to_owned());
    }
    let status = Command::new(ld_path)
        .args(&args)
        .status()
        .map_err(|e| format!("linker invocation failed: {e}"))?;
    if !status.success() {
        return Err("linker link failed".to_string());
    }
    Ok(())
}

/// Expand gcc-driver `-Wl,a,b,c` flags into plain linker arguments.
/// Other flags pass through unchanged.
pub fn expand_driver_flags(flags: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(flags.len());
    for flag in flags {
        if let Some(rest) = flag.strip_prefix("-Wl,") {
            out.extend(
                rest.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
        } else {
            out.push(flag.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wl_flags_expand_to_linker_args() {
        let flags = vec![
            "-ljvm".to_string(),
            "-Wl,-rpath,/opt/jdk/lib/server".to_string(),
            "-Wl,--as-needed".to_string(),
        ];
        assert_eq!(
            expand_driver_flags(&flags),
            vec![
                "-ljvm".to_string(),
                "-rpath".to_string(),
                "/opt/jdk/lib/server".to_string(),
                "--as-needed".to_string()
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn crt_search_covers_the_host_library_dirs() {
        // Linux CRT discovery test; macOS and Windows use their own paths.
        if cfg!(target_arch = "x86_64") || cfg!(target_arch = "aarch64") {
            if std::path::Path::new("/usr/lib").exists() {
                let crt = crt_objects().expect("CRT set should be locatable");
                assert_eq!(crt.head.len(), 3);
                assert_eq!(crt.tail.len(), 2);
                // libgcc/libgcc_s/libc, plus optional libm when the host
                // keeps math symbols in a separate library.
                assert!((3..=4).contains(&crt.libs.len()), "{:?}", crt.libs);
                for p in crt
                    .head
                    .iter()
                    .chain(crt.tail.iter())
                    .chain(crt.libs.iter())
                {
                    assert!(p.is_file(), "{} should exist", p.display());
                }
            }
        }
    }

    #[test]
    fn macho_args_use_darwin_flavor_entry_and_libsystem() {
        let args = macho_link_args(
            &[PathBuf::from("prog.o")],
            Path::new("press"),
            &[],
            "arm64",
            "11.0",
            Some(Path::new("/sdk")),
        );
        let text: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = |needle: &str| text.iter().position(|a| a == needle).expect(needle);
        assert_eq!(text[pos("-flavor") + 1], "darwin");
        assert_eq!(text[pos("-arch") + 1], "arm64");
        assert_eq!(text[pos("-syslibroot") + 1], "/sdk");
        assert!(pos("prog.o") < pos("-lSystem"));
        assert_eq!(text[pos("-o") + 1], "press");
        // Extern-weak shim getters must be whitelisted: ld64.lld rejects
        // undefined weak references otherwise. `-U` takes the symbol as a
        // separate argument.
        assert!(text.contains(&"-U".to_string()));
        assert!(text.contains(&"_press_shim_python".to_string()));
    }

    #[test]
    fn windows_args_map_gcc_lib_flags_to_lld_link() {
        // Pin the arch so the assertion is about flag mapping, not about the
        // host triple (macOS runners would otherwise see /MACHINE:ARM64).
        let args = windows_link_args_for(
            "x86_64",
            &[PathBuf::from("prog.o")],
            Path::new("press.exe"),
            &[
                "-ljvm".to_string(),
                "-Lopt/jdk".to_string(),
                "-Wl,/DEBUG".to_string(),
            ],
            &[PathBuf::from("C:/libs")],
        );
        let text: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(text.contains(&"/MACHINE:X64".to_string()));
        assert!(text.contains(&"/SUBSYSTEM:CONSOLE".to_string()));
        assert!(text.contains(&"/OUT:press.exe".to_string()));
        assert!(text.contains(&"/LIBPATH:C:/libs".to_string()));
        assert!(text.contains(&"jvm.lib".to_string()));
        assert!(text.contains(&"/LIBPATH:opt/jdk".to_string()));
        assert!(text.contains(&"/DEBUG".to_string()));
    }

    #[test]
    fn i386_link_layout_uses_elf_i386_and_ld_linux_so_2() {
        assert_eq!(linux_link_layout("x86"), ("elf_i386", "/lib/ld-linux.so.2"));
        assert_eq!(
            linux_link_layout("x86_64"),
            ("elf_x86_64", "/lib64/ld-linux-x86-64.so.2")
        );
        assert_eq!(
            linux_link_layout("aarch64"),
            ("aarch64linux", "/lib/ld-linux-aarch64.so.1")
        );
    }

    #[test]
    fn i386_and_x86_windows_args_pick_the_right_machine() {
        let out = Path::new("press.exe");
        let x86 = windows_link_args_for("x86", &[PathBuf::from("prog.o")], out, &[], &[]);
        let text: Vec<String> = x86
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(text.contains(&"/MACHINE:X86".to_string()));
        let arm = windows_link_args_for("aarch64", &[PathBuf::from("prog.o")], out, &[], &[]);
        let text: Vec<String> = arm
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(text.contains(&"/MACHINE:ARM64".to_string()));
    }

    #[test]
    fn x86_library_dirs_prefer_32_bit_roots() {
        let base = Path::new("");
        let dirs = arch_library_dirs(base, "x86");
        let text: Vec<String> = dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        assert_eq!(text[0], "/usr/lib/i386-linux-gnu");
        assert!(text.contains(&"/usr/lib32".to_string()));
        assert!(!text.iter().any(|d| d.contains("64")));
    }

    #[test]
    fn gnu_args_put_objects_between_crtbegin_and_crtend() {
        let crt = CrtSet {
            head: vec![
                PathBuf::from("crt1.o"),
                PathBuf::from("crti.o"),
                PathBuf::from("crtbegin.o"),
            ],
            tail: vec![PathBuf::from("crtend.o"), PathBuf::from("crtn.o")],
            libs: vec![
                PathBuf::from("/usr/lib/libgcc.a"),
                PathBuf::from("/usr/lib/libgcc_s.so.1"),
                PathBuf::from("/usr/lib/libc.so"),
            ],
        };
        let args = gnu_link_args(&crt, &[PathBuf::from("prog.o")], Path::new("press"));
        let text: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = |needle: &str| text.iter().position(|a| a == needle).expect(needle);
        assert!(pos("crtbegin.o") < pos("prog.o"));
        assert!(pos("prog.o") < pos("/usr/lib/libgcc.a"));
        assert!(pos("crtend.o") < pos("crtn.o"));
        assert_eq!(text[text.len() - 2], "-o");
        assert_eq!(text[text.len() - 1], "press");
    }
}
