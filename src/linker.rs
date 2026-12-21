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
    if let Ok(prefix) = std::env::var("LLVM_SYS_211_PREFIX") {
        let path = Path::new(&prefix).join("bin").join(ld_lld_name());
        if probe_ld_lld(&path) {
            return Some(path);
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

/// Add every `<root>/<triple>/<version>` directory, newest GCC major first.
/// Fedora keeps its CRT and libgcc in /usr/lib64 and /usr/lib/gcc/<triple>/<version>,
/// Arch in /usr/lib and /usr/lib/gcc/<triple>/<version>, and the version (16 on
/// current releases) changes independently of this source tree.
fn push_gcc_dirs(dirs: &mut Vec<PathBuf>, roots: &[&str]) {
    let mut versions: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(triples) = fs::read_dir(root) else {
            continue;
        };
        for triple in triples.flatten() {
            let triple_path = triple.path();
            if !triple_path.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&triple_path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    versions.push(path);
                }
            }
        }
    }
    let major = |p: &Path| -> u32 {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.split('.').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    versions.sort_by(|a, b| major(b).cmp(&major(a)).then_with(|| b.cmp(a)));
    versions.dedup();
    dirs.extend(versions);
}

/// Library directories for the host triple, most specific first. The Linux
/// entries are the only ones press commits to (plan P7); macOS and Windows
/// entries are best-effort fallbacks so a locally installed toolchain can be
/// found without a compiler driver.
fn library_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    dirs.push(PathBuf::from("/usr/lib/x86_64-linux-gnu"));
    #[cfg(target_arch = "aarch64")]
    dirs.push(PathBuf::from("/usr/lib/aarch64-linux-gnu"));
    dirs.extend([
        // Fedora/RHEL install the 64-bit CRT and runtime libraries here.
        PathBuf::from("/usr/lib64"),
        PathBuf::from("/lib64"),
        PathBuf::from("/usr/lib"),
        PathBuf::from("/lib"),
    ]);
    // GCC's target directories differ per distro: x86_64-linux-gnu on Debian
    // and Ubuntu, x86_64-redhat-linux on Fedora, x86_64-pc-linux-gnu on Arch.
    push_gcc_dirs(
        &mut dirs,
        &["/usr/lib/gcc", "/usr/lib64/gcc", "/lib/gcc", "/lib64/gcc"],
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
    // Windows: MSVC-style library directories.
    if cfg!(target_os = "windows") {
        dirs.push(PathBuf::from("C:\\Program Files\\Microsoft Visual Studio\\Lib"));
        dirs.push(PathBuf::from("C:\\Program Files (x86)\\Windows Kits\\10\\Lib"));
    }
    // A user-supplied sysroot prefix (cross builds, local toolchains).
    if let Ok(sysroot) = std::env::var("PRESS_SYSROOT") {
        let base = PathBuf::from(sysroot);
        let mut sysroot_dirs = vec![
            base.join("usr/lib/x86_64-linux-gnu"),
            base.join("usr/lib/aarch64-linux-gnu"),
            base.join("lib/x86_64-linux-gnu"),
            base.join("lib/aarch64-linux-gnu"),
            base.join("usr/lib64"),
            base.join("lib64"),
            base.join("usr/lib"),
            base.join("lib"),
        ];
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
            push_gcc_dirs(&mut sysroot_dirs, &[root_str]);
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

/// Linux: `crt1 crti crtbegin`, `libgcc libgcc_s libc`, `crtend crtn`.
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
    Ok(CrtSet {
        head: find(&["crt1.o", "crti.o", "crtbegin.o"])?,
        tail: find(&["crtend.o", "crtn.o"])?,
        libs: find(&["libgcc.a", "libgcc_s.so.1", "libc.so"])?,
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
    for name in ["kernel32.lib", "libcmt.lib", "oldnames.lib"] {
        if let Some(p) = find_in_dirs(name) {
            libs.push(p);
        }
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

/// `ld.lld -flavor gnu` arguments matching the historical `gcc -no-pie`
/// link on this host. The emulation string and `-m` flag are the two
/// arch-specific choices (P7).
fn gnu_link_args(crt: &CrtSet, objects: &[PathBuf], out: &Path) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let (emulation, dynamic_linker) = {
        #[cfg(target_arch = "aarch64")]
        {
            ("elf_aarch64", "/lib/ld-linux-aarch64.so.1")
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            ("elf_x86_64", "/lib64/ld-linux-x86-64.so.2")
        }
    };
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
    for flag in expand_driver_flags(ldflags) {
        args.push(OsString::from(flag));
    }
    args.push(OsString::from("-lSystem"));
    args
}

/// macOS link: Mach-O `ld64.lld` driver with the SDK sysroot and `-lSystem`.
/// Best effort: untested on CI (Linux hosts only).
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
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let version = std::env::var("PRESS_MACOS_VERSION").unwrap_or_else(|_| "11.0".to_string());
    let args = macho_link_args(objects, out, ldflags, arch, &version, sysroot.as_deref());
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
    use std::ffi::OsString;
    let mut args: Vec<OsString> = vec![
        OsString::from("/nologo"),
        OsString::from("/MACHINE:X64"),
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

/// Windows link: `lld-link.exe` with MSVC-style arguments; best effort
/// (untested on CI, which runs Linux hosts only).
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
                assert_eq!(crt.libs.len(), 3);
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
    }

    #[test]
    fn windows_args_map_gcc_lib_flags_to_lld_link() {
        let args = windows_link_args(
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
