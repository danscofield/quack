//! Allocation profile of the global heap: counts by block order and by small request size.
//!
//! One [`AllocProfile`] per core, with a single writer (the owning core), so updates are a
//! relaxed load and a relaxed store, with no atomic read-modify-write and no lock. The
//! [`crate::Heap`] updates it only with the `heap-stats` feature.

use core::sync::atomic::{AtomicU64, Ordering};

/// Order buckets: orders `0..=10` individually, order 11 and above together.
pub const ORDER_BUCKETS: usize = 12;

/// Size buckets for order-0 allocations: 1 to 8, 9 to 16, 17 to 32 and 33 to 64 bytes.
pub const SIZE_BUCKETS: usize = 4;

/// Plain copy of an [`AllocProfile`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileSnapshot {
    /// Allocations by block order (last bucket: order 11 and above).
    pub allocs: [u64; ORDER_BUCKETS],
    /// Frees by block order (last bucket: order 11 and above).
    pub frees: [u64; ORDER_BUCKETS],
    /// Order-0 allocations by requested size: 1 to 8, 9 to 16, 17 to 32, 33 to 64 bytes.
    pub sizes: [u64; SIZE_BUCKETS],
}

/// Per-core allocation counters. Written only by the owning core.
#[derive(Debug)]
pub struct AllocProfile {
    allocs: [AtomicU64; ORDER_BUCKETS],
    frees: [AtomicU64; ORDER_BUCKETS],
    sizes: [AtomicU64; SIZE_BUCKETS],
}

impl Default for AllocProfile {
    fn default() -> Self {
        Self::new()
    }
}

/// Single-writer increment: relaxed load, then relaxed store.
fn bump(c: &AtomicU64) {
    c.store(c.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
}

/// Bucket of an order: orders 11 and above share the last one. `None` (too large for the
/// buddy) counts with them.
fn order_bucket(order: Option<usize>) -> usize {
    order.map_or(ORDER_BUCKETS - 1, |k| k.min(ORDER_BUCKETS - 1))
}

/// Bucket of a request of `size` bytes (at most 64): 1 to 8, 9 to 16, 17 to 32, 33 to 64.
/// Size 0 counts with 1 to 8.
fn size_bucket(size: usize) -> usize {
    match size {
        0..=8 => 0,
        9..=16 => 1,
        17..=32 => 2,
        _ => 3,
    }
}

impl AllocProfile {
    /// A profile with all counters at zero.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            allocs: [const { AtomicU64::new(0) }; ORDER_BUCKETS],
            frees: [const { AtomicU64::new(0) }; ORDER_BUCKETS],
            sizes: [const { AtomicU64::new(0) }; SIZE_BUCKETS],
        }
    }

    /// Counts an allocation of `size` bytes served from a block of `order`.
    /// Call only from the owning core.
    pub fn record_alloc(&self, size: usize, order: Option<usize>) {
        bump(&self.allocs[order_bucket(order)]);
        if order == Some(0) {
            bump(&self.sizes[size_bucket(size)]);
        }
    }

    /// Counts a free of a block of `order`. Call only from the owning core.
    pub fn record_free(&self, order: Option<usize>) {
        bump(&self.frees[order_bucket(order)]);
    }

    /// Copies the counters (relaxed reads, callable from any core).
    #[must_use]
    pub fn snapshot(&self) -> ProfileSnapshot {
        let mut s = ProfileSnapshot::default();
        for (d, c) in s.allocs.iter_mut().zip(&self.allocs) {
            *d = c.load(Ordering::Relaxed);
        }
        for (d, c) in s.frees.iter_mut().zip(&self.frees) {
            *d = c.load(Ordering::Relaxed);
        }
        for (d, c) in s.sizes.iter_mut().zip(&self.sizes) {
            *d = c.load(Ordering::Relaxed);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_by_order_and_size() {
        let p = AllocProfile::new();
        p.record_alloc(8, Some(0));
        p.record_alloc(0, Some(0));
        p.record_alloc(16, Some(0));
        p.record_alloc(32, Some(0));
        p.record_alloc(64, Some(0));
        p.record_alloc(100, Some(1));
        p.record_alloc(1 << 20, Some(11));
        p.record_alloc(usize::MAX, None);
        p.record_free(Some(0));
        p.record_free(Some(10));
        p.record_free(Some(15));
        let s = p.snapshot();
        assert_eq!(s.allocs[0], 5);
        assert_eq!(s.allocs[1], 1);
        assert_eq!(s.allocs[11], 2);
        assert_eq!(s.sizes, [2, 1, 1, 1]);
        assert_eq!(s.sizes.iter().sum::<u64>(), s.allocs[0]);
        assert_eq!((s.frees[0], s.frees[10], s.frees[11]), (1, 1, 1));
    }
}
