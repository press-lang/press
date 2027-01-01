use super::*;
use crate::value::{encode, TAG_NULL, TAG_ARRAY, TAG_OBJECT, PAYLOAD_MASK};

fn counts(payload: *const u8) -> (u32, u32, u16) {
    let h = unsafe { &*header_of(payload) };
    (
        h.strong.load(Ordering::Relaxed),
        h.weak.load(Ordering::Relaxed),
        h.kind,
    )
}

#[test]
fn alloc_starts_at_one() {
    let p = arc_alloc(32, 5);
    assert!(!p.is_null());
    assert_eq!(counts(p), (1, 0, 5));
    arc_release_local(p);
}

#[test]
fn retain_release_balance() {
    let p = arc_alloc(8, 4);
    arc_retain_local(p);
    arc_retain_local(p);
    assert_eq!(counts(p).0, 3);
    arc_release_local(p);
    assert_eq!(counts(p).0, 2);
    arc_release_local(p);
    arc_release_local(p); // frees
}

#[test]
fn immortal_is_noop() {
    let p = arc_alloc(0, 4);
    // Touch the header through the raw pointer for each access: holding a
    // `&mut Header` across the retain/release calls would alias the `&mut`
    // those helpers create (stacked-borrows UB under Miri).
    unsafe { (*(header_of(p) as *mut Header)).flags |= FLAG_IMMORTAL };
    arc_retain_local(p);
    arc_release_local(p);
    assert_eq!(counts(p).0, 1);
    unsafe { (*(header_of(p) as *mut Header)).flags &= !FLAG_IMMORTAL };
    arc_release_local(p);
}

#[test]
fn atomic_matches_local() {
    let p = arc_alloc(16, 5);
    arc_retain_atomic(p);
    assert_eq!(counts(p).0, 2);
    arc_release_atomic(p);
    assert_eq!(counts(p).0, 1);
    arc_release_atomic(p); // frees
}

#[test]
fn null_is_safe() {
    assert!(arc_retain_local(std::ptr::null_mut()).is_null());
    arc_release_local(std::ptr::null_mut());
    arc_release_atomic(std::ptr::null_mut());
}

#[test]
fn deep_release_skips_numbers_and_frees_array() {
    // Array block: [len=2][number 41.0 bits][inner string block]
    let a = arc_alloc(3 * 8, 5); // len slot + 2 elements
    let inner = arc_alloc(4, 4);
    unsafe {
        *(a as *mut i64) = 2;
        *((a as *mut u64).add(1)) = 41.0f64.to_bits();
        *((a as *mut u64).add(2)) = 0x7FF9_0000_0000_0000u64 | (4 << 48) | (inner as u64 & 0xFFFF_FFFF_FFFF);
    }
    // Releasing the array must free the inner string but not chase the
    // number's bits as a tagged pointer.
    arc_release_local(a);
}

#[test]
fn payload_is_zeroed_and_writable() {
    // Kind 7 (cell) is not container-scanned, so writing raw bytes into the
    // payload cannot look like a length header to the cycle scanner.
    let p = arc_alloc(24, 7);
    for i in 0..24 {
        assert_eq!(unsafe { *p.add(i) }, 0);
    }
    unsafe { *p = 42 };
    assert_eq!(unsafe { *p }, 42);
    arc_release_local(p);
}

/// Deterministic generator for the model test below.
fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Plan §20.5.1: random retain/release/store/free sequences checked
/// against a plain integer model, with fixed seeds so a failure repeats.
/// This local generator predates the `proptest` adoption (licence review:
/// `press.wiki/Dependency-Licence-Review.md`); it stays as the fast, fully
/// deterministic regression, and the `proptest` cases below cover the
/// same property with shrinkable random inputs.
#[test]
fn random_retain_release_matches_model() {
    const SEEDS: [u64; 3] = [
        0x1234_5678_9abc_def1,
        0xdead_beef_cafe_babe,
        0x0f0f_1e1e_2d2d_3c3c,
    ];
    for seed in SEEDS {
        let mut state = seed;
        let mut p = arc_alloc(16, 5);
        let mut expected = 1u32;
        for step in 0..2000 {
            match xorshift(&mut state) % 4 {
                0 => {
                    arc_retain_local(p);
                    expected += 1;
                }
                1 => {
                    // Release, then allocate a fresh block when the last
                    // reference goes away (a freed pointer is never reused).
                    arc_release_local(p);
                    expected -= 1;
                    if expected == 0 {
                        p = arc_alloc(16, 5);
                        expected = 1;
                    }
                }
                2 => {
                    arc_retain_local(p);
                    arc_retain_local(p);
                    expected += 2;
                }
                _ => {}
            }
            if xorshift(&mut state) % 4 == 2 {
                while expected > 1 {
                    arc_release_local(p);
                    expected -= 1;
                }
            }
            let h = unsafe { &*header_of(p) };
            assert_eq!(
                h.strong.load(Ordering::Relaxed),
                expected,
                "seed {seed:#x} step {step}: strong count drifted from the model"
            );
        }
        // Drop every remaining reference so the run leaves no live block
        // behind for the leak report to mention.
        while expected > 1 {
            arc_release_local(p);
            expected -= 1;
        }
        arc_release_local(p);
    }
}

/// Plan §20.5.1 with `proptest` (licence reviewed, see
/// `press.wiki/Dependency-Licence-Review.md`): block sizing model. `aux` must
/// round the payload up to 16-byte units, the payload must be zeroed, and
/// a fresh block starts at strong=1/weak=0 with the requested kind.
/// A deterministic seed keeps failures reproducible (plan §20.5).
#[cfg(not(loom))]
#[test]
fn prop_block_sizing_matches_model() {
    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    let mut runner =
        TestRunner::new_with_rng(Config::with_cases(512), TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    runner
        .run(&(0usize..=4096, any::<u16>()), |(size, kind)| {
            let p = arc_alloc(size, kind);
            prop_assert!(!p.is_null(), "arc_alloc({size}) returned null");
            let units = (size + HEADER_SIZE - 1) / HEADER_SIZE;
            let expected_bytes = (units + 1) * HEADER_SIZE;
            let (strong, weak, got_kind) = counts(p);
            let zeroed = (0..size).all(|i| unsafe { *p.add(i) == 0 });
            let got_bytes = unsafe { block_bytes(p) };
            arc_release_local(p);
            prop_assert!(
                got_bytes == expected_bytes,
                "block_bytes for size {}: got {}, want {}",
                size,
                got_bytes,
                expected_bytes
            );
            prop_assert_eq!((strong, weak, got_kind), (1, 0, kind));
            prop_assert!(zeroed, "payload for size {size} was not zeroed");
            Ok(())
        })
        .expect("block sizing property failed");
}

/// Plan §20.5.1 with `proptest`: random retain/release sequences checked
/// against a plain integer model (the shrinkable counterpart of the
/// fixed-seed `random_retain_release_matches_model` above). When the last
/// reference goes away a fresh block replaces it, so a freed pointer is
/// never reused.
#[cfg(not(loom))]
#[test]
fn prop_retain_release_sequences_match_model() {
    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    let mut runner =
        TestRunner::new_with_rng(Config::with_cases(256), TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let strategy = (
        1usize..=64,
        any::<u16>(),
        proptest::collection::vec(any::<bool>(), 0..256),
    );
    runner
        .run(&strategy, |(size, kind, ops)| {
            let mut p = arc_alloc(size, kind);
            prop_assert!(!p.is_null());
            let mut expected = 1u32;
            for retain in ops {
                if retain {
                    arc_retain_local(p);
                    expected += 1;
                } else {
                    arc_release_local(p);
                    expected -= 1;
                    if expected == 0 {
                        p = arc_alloc(size, kind);
                        expected = 1;
                    }
                }
                prop_assert_eq!(counts(p).0, expected);
            }
            while expected > 1 {
                arc_release_local(p);
                expected -= 1;
            }
            arc_release_local(p);
            Ok(())
        })
        .expect("retain/release sequence property failed");
}

/// Plan §20.5.2: loom model-checks the ATOMIC protocol — concurrent
/// retain/release pairs must never free the block early or lose a count,
/// across the interleavings loom explores. Run with:
/// `RUSTFLAGS="--cfg loom" cargo test --lib loom_`
/// (the std-thread tests are cfg'd out under loom; std threads are not
/// intercepted by the loom scheduler).
#[cfg(loom)]
#[test]
fn loom_atomic_retain_release_protocol() {
    loom::model(|| {
        let p = arc_alloc(16, 5);
        let addr = p as usize;
        let mut handles = Vec::new();
        for _ in 0..3 {
            handles.push(loom::thread::spawn(move || {
                let q = addr as *mut u8;
                arc_retain_atomic(q);
                arc_release_atomic(q);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            counts(p).0,
            1,
            "loom threads must leave exactly one reference"
        );
        arc_release_atomic(p);
    });
}

/// ATOMIC mode under real threads (§20.2): concurrent retain/release
/// pairs must leave the original single reference intact.
#[cfg(not(loom))]
#[test]
fn atomic_counts_survive_threads() {
    let p = arc_alloc(16, 5);
    let addr = p as usize;
    let threads: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(move || {
                let p = addr as *mut u8;
                for _ in 0..1000 {
                    arc_retain_atomic(p);
                    arc_release_atomic(p);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().expect("retain/release thread panicked");
    }
    assert_eq!(counts(p).0, 1, "threads must leave exactly one reference");
    arc_release_atomic(p);
}

/// Leak-report bookkeeping (§20.4): a live block is recorded, a freed one
/// is dropped from the table.
#[cfg(feature = "press-arc-leak")]
#[test]
fn leak_tracker_follows_live_blocks() {
    let before = leak::live_count();
    let a = arc_alloc(32, 5);
    let b = arc_alloc(8, 4);
    assert_eq!(leak::live_count(), before + 2);
    arc_release_local(b);
    assert_eq!(leak::live_count(), before + 1);
    arc_retain_local(a);
    assert_eq!(leak::live_count(), before + 1, "retain must not add a block");
    arc_release_local(a);
    arc_release_local(a);
    assert_eq!(leak::live_count(), before);
}

/// `tidy()` runtime entry point: one mark-sweep pass. A pure cycle with no
/// external root is reclaimed; a cycle held by an external root survives.
#[test]
fn gc_tidy_reclaims_pure_cycle_and_keeps_reachable() {
    // Pure two-block cycle: strong 1 each, one internal ref each.
    let a = arc_alloc(2 * 8, TAG_ARRAY as u16);
    let b = arc_alloc(2 * 8, TAG_ARRAY as u16);
    unsafe {
        *(a as *mut i64) = 1;
        *(b as *mut i64) = 1;
        *((a as *mut u64).add(1)) = encode(TAG_ARRAY, b as u64 & PAYLOAD_MASK);
        *((b as *mut u64).add(1)) = encode(TAG_ARRAY, a as u64 & PAYLOAD_MASK);
    }
    assert!(is_tracked(a) && is_tracked(b));
    assert_eq!(press_gc_tidy(), encode(TAG_NULL, 0) as i64);
    assert!(!is_tracked(a), "tidy() must reclaim a pure cycle");
    assert!(!is_tracked(b));

    // root -> c -> d -> c, with c kept by an external reference.
    let root = arc_alloc(2 * 8, TAG_ARRAY as u16);
    let c = arc_alloc(2 * 8, TAG_ARRAY as u16);
    let d = arc_alloc(2 * 8, TAG_ARRAY as u16);
    unsafe {
        *(root as *mut i64) = 1;
        *(c as *mut i64) = 1;
        *(d as *mut i64) = 1;
        *((root as *mut u64).add(1)) = encode(TAG_ARRAY, c as u64 & PAYLOAD_MASK);
        *((c as *mut u64).add(1)) = encode(TAG_ARRAY, d as u64 & PAYLOAD_MASK);
        *((d as *mut u64).add(1)) = encode(TAG_ARRAY, c as u64 & PAYLOAD_MASK);
    }
    // The manual stores do not retain; hold c with an extra strong reference
    // so it has an external root above its internal reference count.
    arc_retain_local(c);
    press_gc_tidy();
    assert!(is_tracked(root), "root survives");
    assert!(is_tracked(c), "c survives (external root)");
    assert!(is_tracked(d), "d survives (reachable from c)");

    // Drop the root block; its deep release removes the root's reference
    // to c, leaving c/d as a pure cycle for the collector.
    arc_release_local(root);
    press_gc_tidy();
    assert!(!is_tracked(c), "tidy() reclaims c once the root is gone");
    assert!(!is_tracked(d), "tidy() reclaims d once the root is gone");
}

/// §20.6: a pure two-block cycle with no external root is reclaimed.
#[test]
fn cycle_reclaim_frees_pure_cycle() {
    // a -> b -> a, strong count 1 each, one internal ref each.
    let a = arc_alloc(2 * 8, TAG_ARRAY as u16); // len + 1 element
    let b = arc_alloc(2 * 8, TAG_ARRAY as u16);
    unsafe {
        *(a as *mut i64) = 1;
        *(b as *mut i64) = 1;
        // a[0] = tag(b), b[0] = tag(a)
        let tag_b = encode(TAG_ARRAY, b as u64 & PAYLOAD_MASK);
        let tag_a = encode(TAG_ARRAY, a as u64 & PAYLOAD_MASK);
        *((a as *mut u64).add(1)) = tag_b;
        *((b as *mut u64).add(1)) = tag_a;
    }
    // Both blocks are tracked. Their strong count (1 each) equals their
    // internal reference count (1 each) — pure cycle.
    collect_cycles();
    // Both must have been freed: strong count is now 0 (released by deep
    // element release during collection).
    assert!(!is_tracked(a), "a should be freed");
    assert!(!is_tracked(b), "b should be freed");
}

/// §20.6: a cycle reachable from an external root survives reclaim.
#[test]
fn cycle_reclaim_preserves_reachable_cycle() {
    // root -> a -> b -> a; root holds a, so both survive.
    let root = arc_alloc(2 * 8, TAG_ARRAY as u16);
    let a = arc_alloc(2 * 8, TAG_ARRAY as u16);
    let b = arc_alloc(2 * 8, TAG_ARRAY as u16);
    unsafe {
        *(root as *mut i64) = 1;
        *(a as *mut i64) = 1;
        *(b as *mut i64) = 1;
        // root[0] = tag(a), a[0] = tag(b), b[0] = tag(a)
        let tag_a = encode(TAG_ARRAY, a as u64 & PAYLOAD_MASK);
        let tag_b = encode(TAG_ARRAY, b as u64 & PAYLOAD_MASK);
        *((root as *mut u64).add(1)) = tag_a;
        *((a as *mut u64).add(1)) = tag_b;
        *((b as *mut u64).add(1)) = tag_a;
    }
    // root owns a reference to a (storing an element retains it), so a has
    // an external strong count above its internal reference.
    arc_retain_local(a);
    collect_cycles();
    assert!(is_tracked(root), "root survives");
    assert!(is_tracked(a), "a survives (root holds it)");
    assert!(is_tracked(b), "b survives (a holds it)");
    assert_eq!(counts(a).0, 2, "a keeps the root reference");

    // Drop root: now a (strong 1, internal ref from b == 1) and b (strong 1,
    // internal ref from a == 1) are a pure cycle — collectible.
    arc_release_local(root);
    collect_cycles();
    assert!(!is_tracked(a), "a freed after root dropped");
    assert!(!is_tracked(b), "b freed after root dropped");
}

/// §20.6: an object cycle also gets reclaimed.
#[test]
fn cycle_reclaim_frees_object_cycle() {
    // objA -> objB -> objA via "next" key
    let obj_a = arc_alloc(3 * 8, TAG_OBJECT as u16); // count, cap, table
    let obj_b = arc_alloc(3 * 8, TAG_OBJECT as u16);
    unsafe {
        // objA["next"] = tag(objB); objB["next"] = tag(objA)
        let tag_b = encode(TAG_OBJECT, obj_b as u64 & PAYLOAD_MASK);
        let tag_a = encode(TAG_OBJECT, obj_a as u64 & PAYLOAD_MASK);
        let table_a = crate::arc::object_table_alloc(1);
        let table_b = crate::arc::object_table_alloc(1);
        // payload: [count][cap][table]; table: [key0][value0]
        *(obj_a as *mut i64) = 1;
        *((obj_a as *mut u64).add(1)) = 1;
        *((obj_a as *mut u64).add(2)) = table_a as u64;
        *table_a = 0; // key is a number (immediate)
        *table_a.add(1) = tag_b;
        *(obj_b as *mut i64) = 1;
        *((obj_b as *mut u64).add(1)) = 1;
        *((obj_b as *mut u64).add(2)) = table_b as u64;
        *table_b = 0;
        *table_b.add(1) = tag_a;
    }
    collect_cycles();
    assert!(!is_tracked(obj_a), "obj_a freed");
    assert!(!is_tracked(obj_b), "obj_b freed");
}

/// §20.6: reclaim does not free blocks still held by an external reference.
#[test]
fn cycle_reclaim_does_not_free_externally_held_block() {
    let a = arc_alloc(16, TAG_ARRAY as u16);
    unsafe { *(a as *mut i64) = 0; } // empty array
    // a has strong count 1 from us; no internal refs; not collectible.
    collect_cycles();
    assert!(is_tracked(a), "externally held block survives");
    assert_eq!(counts(a).0, 1, "externally held block keeps its count");
    arc_release_local(a);
}

/// Automatic cycle reclamation: once enough allocations happen, the next
/// allocation triggers reclaim without any user call, and pure cycles are
/// freed.
// Automatic collection (`maybe_collect_cycles` and `CYCLE_COLLECT_INTERVAL`)
// is disabled under loom, so this test does not exist there.
#[cfg(not(loom))]
#[test]
fn cycle_reclaim_runs_automatically() {
    let a = arc_alloc(2 * 8, TAG_ARRAY as u16);
    let b = arc_alloc(2 * 8, TAG_ARRAY as u16);
    unsafe {
        *(a as *mut i64) = 1;
        *(b as *mut i64) = 1;
        *((a as *mut u64).add(1)) = encode(TAG_ARRAY, b as u64 & PAYLOAD_MASK);
        *((b as *mut u64).add(1)) = encode(TAG_ARRAY, a as u64 & PAYLOAD_MASK);
    }
    // Cross the automatic trigger interval with short-lived dummy blocks.
    // The interval counter is global, so another test may reset it mid-run;
    // allow a few intervals before requiring the cycle to be gone.
    for _ in 0..(CYCLE_COLLECT_INTERVAL * 4) {
        let p = arc_alloc(8, TAG_ARRAY as u16);
        unsafe { *(p as *mut i64) = 0; }
        arc_release_local(p);
    }
    assert!(!is_tracked(a), "automatic reclaim frees cycle block a");
    assert!(!is_tracked(b), "automatic reclaim frees cycle block b");
}
