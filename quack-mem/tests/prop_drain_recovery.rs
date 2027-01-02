//! Property 2 of spec heap-pcp: drain restores the canonical buddy state.
#![allow(clippy::missing_panics_doc)]
mod model;
use model::{Harness, Op, ops_strategy};
use proptest::prelude::*;
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    // Feature: heap-pcp, Property 2: Drain restores the canonical buddy state
    // **Validates: Requirements 6.5, 6.8, 9.5**
    #[test]
    fn drain_restores_canonical_buddy_state(
        ops in ops_strategy(150),
        drain_core in 0..model::NCORES,
    ) {
        let mut h = Harness::new();
        for (i, op) in ops.iter().enumerate() {
            if let Err(e) = h.apply(op) {
                return Err(TestCaseError::fail(format!("op #{i} {op:?}: {e}")));
            }
        }
        // Final drain with the live set as left by the sequence.
        if let Err(e) = h.apply(&Op::DrainAll { core: drain_core }) {
            return Err(TestCaseError::fail(format!("final drain: {e}")));
        }
        prop_assert_eq!(h.heap.cached_bytes(), 0);
        // Pieces may stay pooled only in incomplete groups: each holds a live piece and at
        // most three free 16 B pieces beside it.
        prop_assert!(h.heap.pooled_bytes() <= 48 * h.live.len(),
            "pooled {} with {} live blocks", h.heap.pooled_bytes(), h.live.len());
        prop_assert_eq!(h.actual_free(), h.canonical());
        // Free everything: the free lists return to the initial state.
        if let Err(e) = h.free_all_and_check() {
            return Err(TestCaseError::fail(format!("free all: {e}")));
        }
    }
}
