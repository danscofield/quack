//! Property 1 of spec heap-pcp: live blocks are valid and intact.
#![allow(clippy::missing_panics_doc)]

mod model;

use model::{Harness, ops_strategy};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    // Feature: heap-pcp, Property 1: Live blocks are valid and intact
    // **Validates: Requirements 3.4, 3.5, 3.6, 5.5**
    #[test]
    fn live_blocks_are_valid_and_intact(ops in ops_strategy(150)) {
        let mut h = Harness::new();
        for (i, op) in ops.iter().enumerate() {
            // `apply` checks placement, alignment, disjointness and contents after each op.
            if let Err(e) = h.apply(op) {
                return Err(TestCaseError::fail(format!("op #{i} {op:?}: {e}")));
            }
            // Re-check after frees and online changes too.
            if let Err(e) = h.check_live() {
                return Err(TestCaseError::fail(format!("after op #{i} {op:?}: {e}")));
            }
        }
    }
}
