//! Property 4 of spec heap-pcp: watermark hysteresis bounds buddy lock takes.
//!
//! One core, one cached order, ample memory. Layouts are larger than 32 bytes, so the
//! small-class pools (feature `small-classes`) are never involved.
#![allow(clippy::missing_panics_doc)]
mod model;
use model::{Harness, NCORES, set_thread_core};
use proptest::prelude::*;
use quack_mem::cache::{CACHED_ORDERS, PARAMS, block_size};
use std::alloc::{GlobalAlloc, Layout};

/// Big enough for several hundred live blocks of 512 B plus their refill chunks.
const ARENA: usize = 1 << 20;

/// A layout of cached order `k`, with `extra` (0 or 1) picking the smallest size that is
/// still of order `k`, or the largest.
fn layout(k: usize, largest: bool) -> Layout {
    let size = if largest || k == 0 { block_size(k) } else { block_size(k - 1) + 1 };
    Layout::from_size_align(size, 8).unwrap()
}

struct Run {
    h: Harness,
    core: usize,
    k: usize,
    live: Vec<usize>,
    /// Operations actually executed (allocations and frees of a live block).
    n: u64,
}

impl Run {
    fn new(core: usize, k: usize) -> Self {
        let h = Harness::with_arena(ARENA);
        set_thread_core(core, h.online);
        Self { h, core, k, live: Vec::new(), n: 0 }
    }
    fn alloc(&mut self, largest: bool) {
        set_thread_core(self.core, self.h.online);
        let l = layout(self.k, largest);
        // SAFETY: valid non-zero-size layout.
        let p = unsafe { self.h.heap.alloc(l) };
        assert!(!p.is_null(), "arena exhausted: the property needs ample memory");
        self.live.push(p as usize);
        self.n += 1;
    }
    /// Frees the live block `pick % len`, if any. Uses the layout of the largest size class
    /// member when the block was allocated as such, so `largest` must match the allocation.
    fn free(&mut self, pick: usize, largest: bool) {
        if self.live.is_empty() {
            return;
        }
        set_thread_core(self.core, self.h.online);
        let p = self.live.swap_remove(pick % self.live.len());
        // SAFETY: allocated by `alloc` with a layout of this order and freed once.
        unsafe { self.h.heap.dealloc(p as *mut u8, layout(self.k, largest)) };
        self.n += 1;
    }
    fn takes(&self) -> u64 {
        let s = self.h.heap.cache_stats(self.core);
        assert_eq!(s.direct_allocs, 0, "a refill failed");
        s.refills + s.drains
    }
    fn count(&self) -> usize {
        self.h.heap.cache_stats(self.core).cached_bytes / block_size(self.k)
    }
    fn check(&self) -> Result<(), String> {
        let p = PARAMS[self.k];
        let m = u64::from(p.low.min(p.high - p.low));
        let bound = 1 + self.n / m;
        let takes = self.takes();
        if takes <= bound {
            Ok(())
        } else {
            Err(format!("order {}: {takes} takes after {} ops, bound {bound} (low {}, high {})", self.k, self.n, p.low, p.high))
        }
    }
}

/// One segment of a workload: a run of allocations or frees, or an alternation.
#[derive(Clone, Debug)]
enum Seg {
    Allocs(usize),
    Frees(usize),
    /// `n` pairs of alloc then free.
    AllocFree(usize),
    /// `n` pairs of free then alloc.
    FreeAlloc(usize),
    Random(Vec<(bool, usize)>),
}

fn seg_strategy() -> impl Strategy<Value = Seg> {
    prop_oneof![
        3 => (1usize..=300).prop_map(Seg::Allocs),
        3 => (1usize..=300).prop_map(Seg::Frees),
        2 => (1usize..=100).prop_map(Seg::AllocFree),
        2 => (1usize..=100).prop_map(Seg::FreeAlloc),
        2 => prop::collection::vec((any::<bool>(), any::<usize>()), 1..=150).prop_map(Seg::Random),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    // Feature: heap-pcp, Property 4: Watermark hysteresis bounds buddy lock takes
    // **Validates: Requirements 3.1, 3.2, 4.5**
    #[test]
    fn hysteresis_bounds_buddy_lock_takes(
        k in 0..CACHED_ORDERS,
        core in 0..NCORES,
        largest in any::<bool>(),
        segs in prop::collection::vec(seg_strategy(), 1..=12),
    ) {
        let mut r = Run::new(core, k);
        for seg in &segs {
            match seg {
                Seg::Allocs(n) => (0..*n).for_each(|_| r.alloc(largest)),
                Seg::Frees(n) => (0..*n).for_each(|i| r.free(i.wrapping_mul(7), largest)),
                Seg::AllocFree(n) => for i in 0..*n { r.alloc(largest); r.free(i, largest); },
                Seg::FreeAlloc(n) => for i in 0..*n { r.free(i, largest); r.alloc(largest); },
                Seg::Random(v) => for &(a, pick) in v {
                    if a { r.alloc(largest) } else { r.free(pick, largest) }
                },
            }
            r.check().map_err(TestCaseError::fail)?;
        }
    }
}

/// Adversarial: a core that oscillates at `high` (count stays at `high`, then `high - 1`) and
/// around an empty list takes no buddy lock after the first refill and the first drain.
#[test]
fn oscillation_at_the_boundaries_is_bounded() {
    for (k, p) in PARAMS.iter().copied().enumerate() {
        let (low, high) = (usize::from(p.low), usize::from(p.high));
        let mut r = Run::new(0, k);
        // Around empty: drain the list to zero, then alternate alloc/free across the boundary.
        for _ in 0..3 * high {
            r.alloc(true);
        }
        while r.count() > 0 {
            r.alloc(true);
        }
        let base = r.takes();
        for _ in 0..500 {
            r.free(0, true); // count 0 -> 1
            r.alloc(true); // count 1 -> 0
        }
        assert_eq!(r.takes(), base, "order {k}: oscillation around empty took the buddy");
        // Around high: free up to exactly `high`, then alternate across `high - 1 / high`.
        while r.count() < high {
            r.free(0, true);
        }
        assert_eq!(r.count(), high, "order {k}");
        let base = r.takes();
        for _ in 0..500 {
            r.alloc(true); // high -> high - 1
            r.free(0, true); // high - 1 -> high
        }
        assert_eq!(r.takes(), base, "order {k}: oscillation at high took the buddy");
        // One free above `high` drains once, to `low`, and the next oscillation is free again.
        r.free(0, true);
        assert_eq!(r.takes(), base + 1, "order {k}: drain above high");
        assert_eq!(r.count(), low, "order {k}: drain leaves `low`");
        r.check().unwrap();
    }
}

/// Worst case for the bound: the maximal number of takes is reached by net runs of exactly
/// `min(low, high - low)` operations. A ramp up and down many times stays within the bound.
#[test]
fn ramps_across_both_watermarks_stay_within_the_bound() {
    for (k, p) in PARAMS.iter().copied().enumerate() {
        let mut r = Run::new(1, k);
        for _ in 0..20 {
            for _ in 0..3 * usize::from(p.high) {
                r.alloc(false);
            }
            while !r.live.is_empty() {
                r.free(0, false);
            }
            r.check().unwrap();
        }
    }
}
