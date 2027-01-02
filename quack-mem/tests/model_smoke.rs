//! Smoke test of the model harness (`tests/model/mod.rs`). The property tests live in
//! their own files.
mod model;

use model::{Harness, Op, Outcome, canonical_free, ops_strategy};
use proptest::prelude::*;

#[test]
fn canonical_of_an_untouched_region_is_the_initial_free_list() {
    let h = Harness::new();
    assert_eq!(h.canonical(), h.initial);
    assert!(h.check_canonical().is_ok());
}

#[test]
fn canonical_merges_around_an_occupied_granule() {
    // One region of 8 granules at an 8-granule aligned address, first granule used.
    let base = 64 * 8 * 1000;
    let got = canonical_free(&[(base, base + 64 * 8)], &[(base, 64)]);
    assert_eq!(got, vec![(base + 64, 0), (base + 128, 1), (base + 256, 2)]);
}

#[test]
fn exhaustion_is_reported_and_recovery_holds() {
    let mut h = Harness::with_arena(64 << 10);
    let mut n = 0;
    loop {
        let op = Op::Alloc { core: n % 2, size: 4000, align: 8 };
        match h.apply(&op).unwrap() {
            Outcome::Allocated(_) => n += 1,
            Outcome::Exhausted => break,
            o => panic!("unexpected {o:?}"),
        }
    }
    assert!(n > 0);
    h.free_all_and_check().unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// Harness self-check: random sequences keep the model consistent and recover.
    #[test]
    fn random_sequences_pass_the_model_checks(ops in ops_strategy(300)) {
        let mut h = Harness::new();
        for op in &ops {
            h.apply(op).map_err(|e| TestCaseError::fail(format!("{op:?}: {e}")))?;
        }
        h.check_live().map_err(TestCaseError::fail)?;
        h.free_all_and_check().map_err(TestCaseError::fail)?;
    }
}
