//! Property 3 of spec heap-pcp: allocation fails only when no aligned free block exists.
//!
//! The generator fills the small arena with bursts of small allocations on several cores, frees
//! most of them on other cores (so blocks sit in caches), then issues large requests through
//! `GlobalAlloc`, `alloc_pages` and DMA. `Harness::apply` checks every `None` against the live
//! set alone, so a failure caused by cached blocks is reported.
#![allow(clippy::missing_panics_doc)]
mod model;
use model::{Harness, NCORES, Op, align_strategy, ops_strategy};
use proptest::prelude::*;

fn burst() -> impl Strategy<Value = Vec<Op>> {
    let alloc = (0..NCORES, prop_oneof![1usize..=64, 65usize..=2048, 2049usize..=8192], align_strategy())
        .prop_map(|(core, size, align)| Op::Alloc { core, size, align });
    let free = (0..NCORES, any::<usize>()).prop_map(|(core, pick)| Op::Free { core, pick });
    (prop::collection::vec(alloc, 20..=120), prop::collection::vec(free, 10..=120))
        .prop_map(|(mut a, f)| {
            a.extend(f);
            a
        })
}

fn large() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..NCORES, 4usize..=32).prop_map(|(core, count)| Op::AllocPages { core, count }),
        (0..NCORES, 1usize << 12..=96 << 10, align_strategy()).prop_map(|(core, len, align)| Op::Dma { core, len, align }),
        (0..NCORES, 1usize << 12..=96 << 10, align_strategy()).prop_map(|(core, size, align)| Op::Alloc { core, size, align }),
    ]
}

fn scenario() -> impl Strategy<Value = Vec<Op>> {
    (prop::collection::vec(burst(), 1..=3), prop::collection::vec(large(), 1..=12), ops_strategy(40)).prop_map(
        |(bursts, big, tail)| {
            let mut v: Vec<Op> = bursts.into_iter().flatten().collect();
            v.extend(big);
            v.extend(tail);
            v
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]
    // Feature: heap-pcp, Property 3: Allocation fails only when no aligned free block exists
    // **Validates: Requirements 6.2, 6.3, 6.4, 6.10**
    #[test]
    fn failure_only_without_free_block(ops in scenario()) {
        let mut h = Harness::new();
        for (i, op) in ops.iter().enumerate() {
            // `apply` checks each `Exhausted` against the canonical decomposition of the live set.
            if let Err(e) = h.apply(op) {
                return Err(TestCaseError::fail(format!("op #{i} {op:?}: {e}")));
            }
        }
        if let Err(e) = h.free_all_and_check() {
            return Err(TestCaseError::fail(e));
        }
    }
}
