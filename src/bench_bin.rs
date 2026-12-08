use press::codegen::Codegen;
use inkwell::context::Context;
use std::env;
use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    // Walk up from the binary location to find the project root
    let mut dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    while !dir.join("Cargo.toml").exists() {
        dir = dir.parent().unwrap().to_path_buf();
    }
    dir
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: press_bench <source.pressl> <output_dir>");
        std::process::exit(1);
    }
    let src_path = PathBuf::from(&args[1]);
    let out_dir = PathBuf::from(&args[2]);
    
    // Ensure absolute paths
    let src_path = if src_path.is_absolute() { src_path } else { repo_root().join(src_path) };
    let out_dir = if out_dir.is_absolute() { out_dir } else { repo_root().join(out_dir) };
    
    fs::create_dir_all(&out_dir).expect("cannot create output dir");
    
    let src = fs::read_to_string(&src_path).expect("cannot read source");
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry(&src).expect("compile_entry failed");
    
    let ll = out_dir.join("press.ll");
    let s = out_dir.join("press.s");
    let out = out_dir.join("press_bin");
    
    cg.module().print_to_file(&ll).expect("failed to write LL");
    println!("LLVM IR written to: {}", ll.display());
    
    // llc
    let llc_status = std::process::Command::new("llc")
        .args(["-O2", "-relocation-model=static", ll.to_str().unwrap(), "-o", s.to_str().unwrap()])
        .status()
        .expect("llc failed");
    if !llc_status.success() {
        eprintln!("llc failed");
        std::process::exit(1);
    }
    println!("Assembly written to: {}", s.display());
    
    // gcc
    let gcc_status = std::process::Command::new("gcc")
        .args([s.to_str().unwrap(), "-o", out.to_str().unwrap(), "-O2", "-no-pie"])
        .status()
        .expect("gcc failed");
    if !gcc_status.success() {
        eprintln!("gcc failed");
        std::process::exit(1);
    }
    println!("Binary written to: {}", out.display());
    println!("BIN={}", out.display());
}
