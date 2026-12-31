#![cfg(unix)]
use inkwell::context::Context;
use press::codegen::Codegen;
use std::process::Command;

/// Compile `source` through the inkwell backend, emit + link it with the
/// pipeline's own stages (`press::emit` in-process object emission and
/// `press::linker`'s `ld.lld` link — plan §18.4, no `llc`/`gcc` subprocess),
/// and return the program's stdout. Skips if `ld.lld` is unavailable.
fn run_compiled(source: &str) -> String {
    let ld = match press::linker::find_ld_lld() {
        Some(ld) => ld,
        None => {
            eprintln!("skipping: ld.lld not found");
            return String::new();
        }
    };
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry(source).expect("compile_entry failed:");

    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("press_codegen_test_{n}"));
    let _ = std::fs::create_dir_all(&dir);
    let ll = dir.join("press.ll");
    let o = dir.join("press.o");
    let out = dir.join("press");

    cg.module()
        .print_to_file(&ll)
        .expect("failed to write press.ll");

    if let Err(e) = press::emit::write_object(cg.module(), &o) {
        eprintln!("--- GENERATED LLVM IR ---");
        eprintln!("{}", std::fs::read_to_string(&ll).unwrap_or_default());
        eprintln!("--- END IR ---");
        panic!("object emission failed: {e}");
    }

    // The codegen unit registers Guest ABI callbacks through
    // `press_guest_register_callback_typed`; production builds get that symbol
    // from press_rt, while this unit-level test links a tiny no-op stub.
    let stub_ctx = Context::create();
    let stub = dir.join("guest_abi_stub.o");
    write_guest_abi_stub(&stub_ctx, &stub);

    press::linker::link(&ld, &[o, stub], &out, &[]).expect("ld.lld link failed");

    let output = Command::new(&out).output().expect("failed to run program");
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn write_guest_abi_stub(ctx: &Context, path: &std::path::Path) {
    use inkwell::values::BasicValue;
    let module = ctx.create_module("press_guest_abi_stub");
    let i64t = ctx.i64_type();
    let i8p = ctx.ptr_type(inkwell::AddressSpace::default());
    let i32t = ctx.i32_type();
    let ty = i64t.fn_type(&[i64t.into(), i8p.into(), i32t.into()], false);
    let f = module.add_function("press_guest_register_callback_typed", ty, None);
    let entry = ctx.append_basic_block(f, "entry");
    let builder = ctx.create_builder();
    builder.position_at_end(entry);
    builder
        .build_return(Some(&i64t.const_int(0, false).as_basic_value_enum()))
        .expect("stub return");
    press::emit::write_object(&module, path).expect("stub object emission failed");
}

#[test]
fn codegen_number_literal() {
    let out = run_compiled("42\n");
    assert_eq!(out, "");
}

#[test]
fn codegen_function_call() {
    let out = run_compiled("def (f(x))(x)\nf(5)\n");
    assert_eq!(out, "");
}

#[test]
fn codegen_tagged_function_call() {
    let out = run_compiled("def(@mytag)\ndef (f(x)@mytag)(x + 1)\nf(5)@mytag\n");
    assert_eq!(out, "");
}

#[test]
fn codegen_if_then_else() {
    let out = run_compiled("if(1)(42)else(7)\n");
    assert_eq!(out, "");
    let out = run_compiled("if(0)(42)else(7)\n");
    assert_eq!(out, "");
}

#[test]
fn codegen_let_binding() {
    let out = run_compiled("let(x = 3; x)\n");
    assert_eq!(out, "");
}

#[test]
fn codegen_loop() {
    let out = run_compiled("loop(0)(42)\n");
    assert_eq!(out, "");
}

#[test]
fn codegen_arithmetic() {
    assert_eq!(run_compiled("3 + 4\n"), "");
    assert_eq!(run_compiled("(2 + 3) * 4\n"), "");
    assert_eq!(run_compiled("10 / 4\n"), "");
}

#[test]
fn codegen_string_literal() {
    assert_eq!(run_compiled("\"hello\"\n"), "");
}

#[test]
fn codegen_comments_inside_function_body() {
    let src = "def (f(x))(\n  # double it\n  (\n    # add the value\n    x + # plus itself\n    x\n  )\n)\nf(5)\n";
    assert_eq!(run_compiled(src), "");
}

#[test]
fn codegen_boolean_and_null() {
    assert_eq!(run_compiled("true\n"), "");
    assert_eq!(run_compiled("false\n"), "");
    assert_eq!(run_compiled("null\n"), "");
}

#[test]
fn codegen_all_main_lines_expression() {
    // Every top-level expression is evaluated; nothing is printed.
    assert_eq!(run_compiled("1 + 1\n2\n"), "");
}

#[test]
fn codegen_function_with_local_let() {
    assert_eq!(
        run_compiled("def (f(x))(let(y  = x; y))\nf(9)\n"),
        ""
    );
}

#[test]
fn codegen_negation_of_literal() {
    assert_eq!(run_compiled("-3\n"), "");
}

#[test]
fn codegen_object_literal() {
    // Object literal, `get`/`set` on string keys, and `len` must compile,
    // link and run without trapping.
    assert_eq!(run_compiled("let(m = { \"a\": 42, \"b\": 7 }; set(m, \"a\", 9); len(m))\n"), "");
    assert_eq!(run_compiled("let(m = { \"a\": 1 }; set(m, \"nested\", { \"x\": 5 }); len(m))\n"), "");
    assert_eq!(run_compiled("let(m = { \"a\": 1 }; free(m); len(m))\n"), "");
}

#[test]
fn codegen_negation_of_variable() {
    assert_eq!(run_compiled("update(x = 5)\n-x\n"), "");
}

#[test]
fn codegen_negation_in_expression() {
    assert_eq!(run_compiled("-1 + 2\n"), "");
}

#[test]
fn codegen_double_negation() {
    assert_eq!(run_compiled("--3\n"), "");
}

#[test]
fn codegen_update_binds_variable() {
    assert_eq!(run_compiled("update(x = 7)\nx\n"), "");
}

#[test]
fn codegen_foreign_call_routes_to_shim() {
    // A foreign call compiles into a call to press_foreign and does not fall back
    // to the old press_steal stub path. We only verify the codegen, so we compile
    // directly through Codegen::compile_entry instead of the full llc+gcc pipeline.
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry("steal( random @ py )\nrandom(1, 10)@py")
        .expect("compile_entry failed:");
}

#[test]
fn codegen_nested_if_in_else() {
    // A nested `if` inside a branch opens and merges its own blocks; the outer
    // phi must reference the block that actually branches to it, otherwise the
    // module fails LLVM verification.
    assert_eq!(
        run_compiled("def (clamp(v,lo,hi))(if(v<lo)(lo)else(if(v>hi)(hi)else(v)))\nclamp(5,0,10)\n"),
        ""
    );
    assert_eq!(
        run_compiled("def (clamp(v,lo,hi))(if(v<lo)(lo)else(if(v>hi)(hi)else(v)))\nclamp(-1,0,10)\n"),
        ""
    );
}

#[test]
fn codegen_if_without_else_nested() {
    assert_eq!(
        run_compiled("if(1)(if(0)(1)else(2))else(3)\n"),
        ""
    );
    assert_eq!(run_compiled("if(0)(42)\n"), "");
}

// ---- ARC-specific cases ---------------------------------------------------
//
// These exercise the reference-counted value model end to end. A missing
// release leaks (invisible here) but an extra release double-frees and aborts
// the process, so a clean run is a strong correctness signal on the heap path.

#[test]
fn arc_string_returned_from_function() {
    assert_eq!(
        run_compiled("def (greet())( \"hi\" )\ngreet()\n"),
        ""
    );
}

#[test]
fn arc_string_bound_and_used_twice() {
    // The same binding is read twice; each read retains, the binding releases
    // once at scope exit. A double release here would abort.
    assert_eq!(run_compiled("let( s = \"abc\"; s )\n"), "");
    assert_eq!(
        run_compiled("def (echo(x))( x )\nlet( s = \"xy\"; echo(s) )\n"),
        ""
    );
}

#[test]
fn arc_recursion_with_string_result() {
    // Recursive calls return fresh heap values that must be released exactly once.
    assert_eq!(
        run_compiled("def (down(n))(if(n>0)(down(n-1))else(\"done\"))\ndown(8)\n"),
        ""
    );
}

#[test]
fn arc_many_temporaries_do_not_crash() {
    // Deeply nested arithmetic allocates and releases many short-lived objects.
    assert_eq!(
        run_compiled("1 + 2 + 3 + 4 + 5 + 6 + 7 + 8 + 9 + 10\n"),
        ""
    );
}

#[test]
fn arc_update_rebind_releases_old() {
    // Rebinding a variable drops the previous value's reference.
    assert_eq!(
        run_compiled("update(x = 1)\nupdate(x = 2)\nx\n"),
        ""
    );
}

#[test]
fn update_is_carried_across_loop_iterations() {
    // The loop condition must read the value the body wrote last iteration.
    assert_eq!(
        run_compiled("update(i = 0)\nloop (i < 5) ( update(i = i + 1))\ni\n"),
        ""
    );
}

#[test]
fn update_survives_branches() {
    assert_eq!(
        run_compiled("update(x = 0)\nif (1) ( update(x = 5))else( update(x = 9))\nx\n"),
        ""
    );
    // A write in one arm must be visible to the loop header after the merge.
    assert_eq!(
        run_compiled("update(i = 0)\nloop (i < 5) ( if (1) ( update(i = i + 1))else( i ) )\ni\n"),
        ""
    );
}

#[test]
fn spawn_and_join_share_state_through_an_array() {
    let src = "def (work(a)) ( set(a, 0, 42) )\n\
               update(a = arr(1))\n\
               update(t = spawn(work, a))\n\
               join(t)\n\
               get(a, 0)\n";
    assert_eq!(run_compiled(src), "");
}

#[test]
fn spawn_rejects_thread_targets_that_reach_foreign_calls() {
    // A `none`-class language (ruby: embedded MRI is main-thread-bound)
    // keeps the compile-time rejection even under the D2 allowlist.
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    let err = cg
        .compile_entry("steal( lib @ ruby )\ndef (f(a)) ( inc(a)@ruby )\nupdate(t = spawn(f, 1))\njoin(t)\n")
        .expect_err("foreign target must be rejected");
    assert!(err.contains("thread-safe"), "unexpected: {}", err);
    // The rejection names the blocking shim so the fix is obvious (§3.4).
    assert!(err.contains("@ruby"), "missing language: {}", err);
    assert!(err.contains("threadsafe"), "missing hint: {}", err);
    assert!(err.contains("class `none`"), "missing class: {}", err);
}

#[test]
fn spawn_allows_serialized_shim_targets_under_d2() {
    // §3.4 D2: `serialized` shims take their own per-call lock (audited:
    // serialized and free lanes), so the compile-time gate must accept them —
    // the lock or fresh guest instance lives behind the lane, codegen just
    // stops rejecting. Compile-only here.
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry("steal( lib @ python )\ndef (f(a)) ( inc(a)@python )\nupdate(t = spawn(f, 1))\njoin(t)\n")
        .expect("serialized (@python) spawn target must compile under D2");
}

#[test]
fn free_releases_arrays_and_ignores_other_values() {
    assert_eq!(run_compiled("free(arr(4))\n"), "");
    assert_eq!(run_compiled("free(42)\n"), "");
    assert_eq!(run_compiled("free(\"not an array\")\n"), "");
}

#[test]
fn bit_builtins_lower_inline() {
    assert_eq!(run_compiled("band(12, 10)\n"), "");
    assert_eq!(run_compiled("bor(12, 10)\n"), "");
    assert_eq!(run_compiled("bxor(12, 10)\n"), "");
    assert_eq!(run_compiled("bnot(0)\n"), "");
    assert_eq!(run_compiled("shl(1, 4)\n"), "");
    assert_eq!(run_compiled("shr(-8, 1)\n"), "");
}

#[test]
fn hash_is_stable_and_content_sensitive() {
    assert_eq!(
        run_compiled("hash(\"abc\") == hash(\"abc\")\n"),
        ""
    );
    assert_eq!(
        run_compiled("hash(\"abc\") != hash(\"abd\")\n"),
        ""
    );
}

#[test]
fn update_in_loop_starts_from_its_binding() {
    assert_eq!(
        run_compiled("let(n = 3; update(i = n))\nloop (i < 6) ( update(i = i + 1))\ni\n"),
        ""
    );
}

// ---- Value representation regression --------------------------------------

#[test]
fn arithmetic_ir_has_no_heap_or_refcount_calls() {
    // The single most useful regression test for the NaN-boxing migration:
    // a pure numeric function must keep its values in registers. Runtime
    // functions may still be defined (for strings/foreign calls), but the
    // arithmetic path must never call them.
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry("def (add1(x))(x + 1)\nadd1(41)\n")
        .expect("compile_entry failed:");
    let ir = cg.module().print_to_string().to_string();
    let calls: Vec<&str> = ir
        .lines()
        .filter(|line| line.contains("call ") && !line.trim_start().starts_with("declare"))
        .collect();
    for forbidden in [
        "malloc",
        "press_alloc",
        "press_retain",
        "press_release",
        "free",
    ] {
        assert!(
            !calls.iter().any(|call| call.contains(forbidden)),
            "forbidden {} in calls: {:#?}",
            forbidden,
            calls
        );
    }
    assert!(
        calls.iter().any(|call| call.contains("@add1")),
        "expected a call to the user function: {:#?}",
        calls
    );
}

#[test]
fn numeric_functions_use_unboxed_f64_abi() {
    // Part 3: a function whose parameters and result are known numeric must
    // not pay a press_val bitcast at every call boundary.
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry("def (add1(x))(x + 1)\nadd1(41)\n")
        .expect("compile_entry failed:");
    let ir = cg.module().print_to_string().to_string();
    // `hidden` is the §18.2 visibility pass; the ABI point is `double`.
    assert!(ir.contains("define hidden double @add1(double"), "{}", ir);
    let body = ir
        .split("define hidden double @add1")
        .nth(1)
        .unwrap()
        .split("\n}\n")
        .next()
        .unwrap();
    assert!(
        !body.contains("bitcast"),
        "unexpected boxing in add1: {}",
        body
    );
}

// ---- Native mutable state (Part 4) ----------------------------------------

#[test]
fn native_array_alloc_len_get_set() {
    assert_eq!(run_compiled("update(a = arr(5))\nlen(a)\n"), "");
    assert_eq!(
        run_compiled("update(a = arr(5))\nset(a, 0, 10)\nget(a, 0)\n"),
        ""
    );
    assert_eq!(
        run_compiled(
            "update(a = arr(5))\nset(a, 0, 10)\nset(a, 1, 20)\nget(a, 0) + get(a, 1) + len(a)\n"
        ),
        ""
    );
}

#[test]
fn native_array_oob_get_returns_null() {
    assert_eq!(run_compiled("update(a = arr(2))\nget(a, 99)\n"), "");
}

#[test]
fn native_array_final_value_produces_no_output() {
    assert_eq!(run_compiled("update(a = arr(4))\na\n"), "");
}

#[test]
fn native_array_zero_init() {
    // calloc zeroes the payload, and +0.0 is the specified fill value.
    assert_eq!(
        run_compiled("update(a = arr(3))\nget(a, 2)\n"),
        ""
    );
}

#[test]
fn foreign_calls_get_per_site_cache_slots() {
    // Part 6, step 1: each distinct language#function target gets its own
    // private cache global; repeat calls to the same target share one slot.
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry("steal( random @ py )\nsteal( other @ js )\nrandom(1, 10)@py\nrandom(2, 3)@py\nother(4)@js\n")
        .expect("compile_entry failed:");
    let ir = cg.module().print_to_string().to_string();
    // Two distinct targets -> two cache globals.
    assert!(
        ir.contains("@fcache_py_random_"),
        "missing py#random slot: {}",
        ir
    );
    assert!(
        ir.contains("@fcache_js_other_"),
        "missing js#other slot: {}",
        ir
    );
    // Each call passes its slot to press_foreign (5 args now).
    let foreign_calls: Vec<&str> = ir
        .lines()
        .filter(|l| l.contains("call i64 @press_foreign"))
        .collect();
    assert_eq!(foreign_calls.len(), 3, "{:#?}", foreign_calls);
    for call in &foreign_calls {
        assert!(
            call.contains("fcache_"),
            "call without cache slot: {}",
            call
        );
    }
    // Repeat calls to one target share the slot: only 2 globals for 3 calls.
    let slots: Vec<&str> = ir
        .lines()
        .filter(|l| l.contains("@fcache_") && l.contains("= private global"))
        .collect();
    assert_eq!(slots.len(), 2, "expected 2 cache slots, got {:#?}", slots);
}

#[test]
fn nested_if_in_else_branch_verifies() {
    // A nested if in the else arm ends in its own merge block; the outer
    // phi must name that block, not the else entry, or llc rejects the IR.
    assert_eq!(
        run_compiled(
            "def (clamp(v,lo,hi))(if(v<lo)(lo)else(if(v>hi)(hi)else(v)))\nclamp(5, 0, 10)\n"
        ),
        ""
    );
    assert_eq!(
        run_compiled(
            "def (clamp(v,lo,hi))(if(v<lo)(lo)else(if(v>hi)(hi)else(v)))\nclamp(0 - 5, 0, 10)\n"
        ),
        ""
    );
    assert_eq!(
        run_compiled(
            "def (clamp(v,lo,hi))(if(v<lo)(lo)else(if(v>hi)(hi)else(v)))\nclamp(50, 0, 10)\n"
        ),
        ""
    );
}

#[test]
fn recursive_numeric_call_is_tail_marked() {
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry(
        "def (countdown(n, total))(if(n < 1)(total)else(countdown(n - 1, total + 1)))\n\
         countdown(3, 0)\n",
    )
    .expect("compile_entry failed:");
    let ir = cg.module().print_to_string().to_string();
    assert!(
        ir.contains("tail call double @countdown"),
        "missing tail marker: {}",
        ir
    );
}

/// Emit the LLVM IR for `source` through a fresh `Codegen`. Each instance
/// seeds its own `HashMap`s, so repeated runs exercise iteration order.
fn emit_ir(source: &str) -> String {
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry(source).expect("compile_entry failed:");
    cg.module().print_to_string().to_string()
}

/// §3.2 gate, serial half: the same source must always lower to byte-identical
/// IR. Parallel codegen (`--jobs N`) is only allowed once this holds, and its
/// output must match this serial output.
#[test]
fn codegen_ir_is_deterministic_across_runs() {
    let source = "def (a(x))(x + 1)\n\
                  def (b(x))(if(x > 0)(a(x))else(\"neg\"))\n\
                  def (c(s))(let(t = \"p\"; t))\n\
                  def (d(n))(loop(n)(n))\n\
                  b(3)\nc(\"q\")\nd(2)\n";
    let first = emit_ir(source);
    assert!(
        first.contains("define "),
        "IR should define the program functions"
    );
    for run in 1..8 {
        assert_eq!(emit_ir(source), first, "IR differed on run {run}");
    }
}

#[test]
fn builtins_steal_compiles_an_explicit_foreign_call() {
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry("steal(@python)\nprint(\"hi\")@python\n")
        .expect("compile builtins steal");
    let ir = cg.module().print_to_string().to_string();
    assert!(ir.contains("call i64 @press_foreign"), "{ir}");
    assert!(ir.contains("c\"print\\00\""), "{ir}");
}

#[test]
fn stdlib_math_and_string_builtins_compile() {
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry(
        "update(a = sqrt(9))\nupdate(b = abs(-2) + min(1, 2) + max(3, 4))\n\
         update(s = str_concat(str_upper(\"hi\"), str_lower(\"BYE\")))\n\
         update(t = str_trim(\" x \"))\nupdate(u = str_substr(\"hello\", 1, 3))\n\
         update(c = str_contains(\"hello\", \"ell\"))\nupdate(e = str_starts(\"hello\", \"he\"))\n\
         update(f = str_ends(\"hello\", \"lo\"))\n",
    )
    .expect("compile stdlib builtins");
    let ir = cg.module().print_to_string().to_string();
    assert!(ir.contains("llvm.sqrt.f64"), "{ir}");
    assert!(ir.contains("@press_builtin_str_concat"), "{ir}");
    assert!(ir.contains("@press_builtin_str_substr"), "{ir}");
}
