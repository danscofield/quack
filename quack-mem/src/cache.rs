//! Per-core cache of small blocks in front of the buddy allocator.
//!
//! A cached block is free memory owned by one core's [`CorePcp`]. Its first 8 bytes hold a
//! link to the next cached block. The buddy's metadata still marks the block as allocated,
//! so the buddy never merges it (delayed coalescing).
//!
//! This module holds the data structures and list operations only. The refill, drain and
//! locking policy that uses them lives in `Heap`.
//!
//! Every list operation is an `unsafe fn` whose contract is "the caller holds the
//! [`CorePcp`] lock, or otherwise has exclusive access". Invariant failures are reported
//! through return values (`None`, `false`); the caller turns them into the `fatal` hook.
//! Nothing here panics: the lints below deny indexing, unwrap, expect, panic and unchecked
//! arithmetic.
#![deny(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]
use crate::ORDERS;
use crate::ticket::CacheLock;
use crate::GRANULE;
use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
#[cfg(feature = "small-classes")]
use crate::small::{SmallClass, SmallPool};

/// Number of cores with a cache. Equal to `MAX_CORES` in `quack-kernel` (asserted there).
pub const CACHE_CORES: usize = 192;
/// Number of cached orders: orders `0..CACHED_ORDERS` (64 B to 512 B). Recorded from the
/// allocation profile (task 2.2).
pub const CACHED_ORDERS: usize = 4;
/// Failed checks after which a drainer gives up on a cache lock.
pub const DRAIN_SPIN_LIMIT: u32 = 1 << 16;

/// Watermarks of one cached order. `low` is the resting level: a refill fills to `low` and a
/// drain trims to `low`. `high` triggers a drain. An empty list triggers a refill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheParams {
    /// Resting level. A power of two.
    pub low: u16,
    /// A count above this triggers a drain.
    pub high: u16,
}

/// Watermarks per cached order, recorded from the profile run of task 2.2
/// (`bench/2026-12-31-c7g-heap-profile`). Every order takes a 4 KiB chunk (order 6) per refill.
pub const PARAMS: [CacheParams; CACHED_ORDERS] = [
    CacheParams { low: 64, high: 128 }, // 64 B
    CacheParams { low: 32, high: 64 },  // 128 B
    CacheParams { low: 16, high: 32 },  // 256 B
    CacheParams { low: 8, high: 16 },   // 512 B
];

// Compile-time checks (Requirement 3.7). A failure is a build error, never a runtime panic,
// so the panicking constructs are allowed here.
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::cast_possible_truncation
)]
const _: () = {
    // The page order: a cached block may not be larger than a page.
    let mut page_order = 0;
    while (GRANULE << page_order) < crate::PAGE_SIZE {
        page_order += 1;
    }
    assert!(CACHED_ORDERS <= page_order, "cached orders must not exceed the page order");
    let mut k = 0;
    while k < CACHED_ORDERS {
        let p = PARAMS[k];
        assert!(p.low.is_power_of_two(), "low must be a power of two");
        assert!(p.low < p.high, "low must be below high");
        // `high` is a u16, so it fits by construction. The chunk order must be a buddy order.
        assert!(k + (p.low.ilog2() as usize) < ORDERS, "chunk order must be below ORDERS");
        k += 1;
    }
};

/// Size in bytes of a block of cached order `k`. `k` must be below [`CACHED_ORDERS`].
#[must_use]
pub const fn block_size(k: usize) -> usize {
    // `k` is below `CACHED_ORDERS`, so the truncation never loses a bit.
    #[allow(clippy::cast_possible_truncation)]
    let shift = k as u32;
    GRANULE.wrapping_shl(shift)
}

/// A free cached block. Stored in the first 8 bytes of the block.
#[repr(C)]
#[derive(Debug)]
pub struct FreeBlock {
    next: *mut FreeBlock,
}

/// A detached run of blocks of one order, linked head to tail in the order it will be popped.
#[derive(Clone, Copy, Debug)]
pub struct Chain {
    head: *mut FreeBlock,
    tail: *mut FreeBlock,
    len: u32,
}

impl Chain {
    /// A chain with no blocks.
    pub const EMPTY: Self = Self { head: ptr::null_mut(), tail: ptr::null_mut(), len: 0 };

    /// Number of blocks.
    #[must_use]
    pub const fn len(&self) -> u32 {
        self.len
    }

    /// True if the chain holds no block.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// First block, or `None` for an empty chain.
    #[must_use]
    pub fn head(&self) -> Option<NonNull<u8>> {
        NonNull::new(self.head.cast())
    }

    /// Removes and returns the first block.
    ///
    /// # Safety
    /// Every block of the chain must be valid, 8-byte aligned, writable memory.
    pub unsafe fn pop_front(&mut self) -> Option<NonNull<u8>> {
        let head = NonNull::new(self.head)?;
        // SAFETY: the caller guarantees the chain's blocks are valid.
        let next = unsafe { head.as_ptr().read().next };
        self.head = next;
        self.len = self.len.saturating_sub(1);
        if next.is_null() {
            self.tail = ptr::null_mut();
            self.len = 0;
        }
        Some(head.cast())
    }
}

/// Builds an ascending chain of `count` blocks of order `k`, starting at `start`.
///
/// Each block's link is written once. The last link is null. Returns [`Chain::EMPTY`] for
/// `count == 0`.
///
/// # Safety
/// `start..start + count * block_size(k)` must be writable memory owned by the caller, with
/// `start` aligned to 8 bytes, and no other reference into it.
#[must_use]
pub unsafe fn link_blocks(start: NonNull<u8>, count: u32, k: usize) -> Chain {
    if count == 0 {
        return Chain::EMPTY;
    }
    let size = block_size(k);
    let head: *mut FreeBlock = start.as_ptr().cast();
    let mut cur = head;
    let mut i = 1;
    while i < count {
        let next: *mut FreeBlock = cur.cast::<u8>().wrapping_add(size).cast();
        // SAFETY: `cur` lies inside the caller's region and is 8-byte aligned.
        unsafe { cur.write(FreeBlock { next }) };
        cur = next;
        i = i.saturating_add(1);
    }
    // SAFETY: as above, for the last block.
    unsafe { cur.write(FreeBlock { next: ptr::null_mut() }) };
    Chain { head, tail: cur, len: count }
}

/// Splits a chunk of `2^s` blocks of order `k` starting at `chunk`. Returns the first block
/// and a chain of the remaining `2^s - 1` blocks, in ascending address order, so successive
/// pops walk the chunk sequentially. `None` if `s` is too large to count.
///
/// # Safety
/// As for [`link_blocks`], over the whole chunk of `2^s` blocks.
#[must_use]
pub unsafe fn split_chunk(chunk: NonNull<u8>, s: usize, k: usize) -> Option<(NonNull<u8>, Chain)> {
    let total = 1u32.checked_shl(u32::try_from(s).ok()?).filter(|&t| t != 0)?;
    let rest_start = NonNull::new(chunk.as_ptr().wrapping_add(block_size(k)))?;
    // SAFETY: the rest of the chunk is writable and owned by the caller.
    let rest = unsafe { link_blocks(rest_start, total.saturating_sub(1), k) };
    Some((chunk, rest))
}

/// A singly linked stack of free blocks of one order.
#[derive(Debug)]
struct OrderList {
    head: *mut FreeBlock,
    count: u32,
}

impl OrderList {
    const EMPTY: Self = Self { head: ptr::null_mut(), count: 0 };
}

/// Single-writer event counters. Updated with a relaxed load and store, never a
/// read-modify-write, and never with a fence or a clock read on the hit path.
///
/// The owning core is the only writer of every field except `drain_all_blocks`. `drain_all`
/// runs on any core, so it writes `drain_all_blocks` only while it holds this cache's lock,
/// which serializes its writers. The owner never writes that field. Readers use relaxed loads
/// and may see a value that is slightly behind.
#[derive(Debug, Default)]
pub struct CacheCounters {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub cached_frees: AtomicU64,
    pub refills: AtomicU64,
    pub drains: AtomicU64,
    pub drain_all_blocks: AtomicU64,
    pub direct_allocs: AtomicU64,
    pub direct_frees: AtomicU64,
    /// Ticks spent in refills, lock wait included (`heap-stats` only, else zero).
    pub refill_ticks: AtomicU64,
    /// Ticks spent in drains above `high`, lock wait included (`heap-stats` only, else zero).
    pub drain_ticks: AtomicU64,
}

impl CacheCounters {
    const fn new() -> Self {
        Self {
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            cached_frees: AtomicU64::new(0),
            refills: AtomicU64::new(0),
            drains: AtomicU64::new(0),
            drain_all_blocks: AtomicU64::new(0),
            direct_allocs: AtomicU64::new(0),
            direct_frees: AtomicU64::new(0),
            refill_ticks: AtomicU64::new(0),
            drain_ticks: AtomicU64::new(0),
        }
    }

    /// Adds `n` to `counter`. Single writer: the owning core.
    pub fn bump(counter: &AtomicU64, n: u64) {
        counter.store(counter.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed);
    }
}

/// Plain snapshot of one core's cache counters, from `Heap::cache_stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Cached-order allocations served from the list.
    pub hits: u64,
    /// Cached-order allocations that found the list empty.
    pub misses: u64,
    /// Frees pushed onto the list.
    pub cached_frees: u64,
    /// Refills that completed.
    pub refills: u64,
    /// Drains above the high watermark.
    pub drains: u64,
    /// Blocks removed from this cache by `drain_all`, by any core.
    pub drain_all_blocks: u64,
    /// Allocations that bypassed the cache.
    pub direct_allocs: u64,
    /// Frees that bypassed the cache.
    pub direct_frees: u64,
    /// Frees of blocks tagged with another core. Zero without `heap-stats`.
    pub remote_frees: u64,
    /// Ticks in refills. Zero without `heap-stats`.
    pub refill_ticks: u64,
    /// Ticks in drains. Zero without `heap-stats`.
    pub drain_ticks: u64,
    /// Bytes currently cached.
    pub cached_bytes: usize,
    /// Bytes held in the small-class pools (always 0 without `small-classes`). Counted
    /// apart from `cached_bytes`.
    pub pooled_bytes: usize,
}
/// The cache of one core: a lock, a nesting depth, one list per cached order and counters.
#[repr(align(128))]
#[derive(Debug)]
pub struct CorePcp {
    /// Taken by the owner on every cached operation, by drainers with a bounded spin.
    pub lock: CacheLock,
    /// Nesting depth of Heap operations on this core (panic hook, `heap-checks`).
    pub in_alloc: AtomicU8,
    lists: UnsafeCell<[OrderList; CACHED_ORDERS]>,
    /// Written under `lock`, read by anyone.
    cached_bytes: AtomicUsize,
    /// `small-classes`: the 16 B and 32 B pools (index from `small_index`), under `lock`.
    #[cfg(feature = "small-classes")]
    small: UnsafeCell<[SmallPool; 2]>,
    /// `small-classes`: bytes held in the pools. Written under `lock`, read by anyone.
    #[cfg(feature = "small-classes")]
    pooled_bytes: AtomicUsize,
    /// Event counters.
    pub counters: CacheCounters,
}

// SAFETY: the lists are only touched through `unsafe` methods that require the lock; every
// other field is atomic.
unsafe impl Sync for CorePcp {}
// SAFETY: the raw pointers point into memory owned by the cache, not into thread-local state.
unsafe impl Send for CorePcp {}

const _: () = assert!(core::mem::align_of::<CorePcp>() == 128);
#[cfg(not(feature = "heap-stats"))]
const _: () = assert!(core::mem::size_of::<CorePcp>() <= 256);

impl Default for CorePcp {
    fn default() -> Self {
        Self::new()
    }
}

impl CorePcp {
    /// An empty cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            lock: CacheLock::new(),
            in_alloc: AtomicU8::new(0),
            lists: UnsafeCell::new([OrderList::EMPTY; CACHED_ORDERS]),
            cached_bytes: AtomicUsize::new(0),
            #[cfg(feature = "small-classes")]
            small: UnsafeCell::new([const { SmallPool::new() }; 2]),
            #[cfg(feature = "small-classes")]
            pooled_bytes: AtomicUsize::new(0),
            counters: CacheCounters::new(),
        }
    }

    /// Raises the nesting depth of Heap operations and returns the new depth. Single
    /// writer (the owning core): a relaxed load and store, no read-modify-write.
    pub fn enter_depth(&self) -> u8 {
        let d = self.in_alloc.load(Ordering::Relaxed).wrapping_add(1);
        self.in_alloc.store(d, Ordering::Relaxed);
        d
    }

    /// Lowers the nesting depth. Never goes below 0.
    pub fn exit_depth(&self) {
        let d = self.in_alloc.load(Ordering::Relaxed).saturating_sub(1);
        self.in_alloc.store(d, Ordering::Relaxed);
    }

    /// Bytes held in this cache (relaxed read).
    #[must_use]
    pub fn cached_bytes(&self) -> usize {
        self.cached_bytes.load(Ordering::Relaxed)
    }

    /// Bytes held in the small-class pools of this core (relaxed read). Always 0 without
    /// `small-classes`.
    #[must_use]
    #[cfg_attr(not(feature = "small-classes"), allow(clippy::unused_self))]
    pub fn pooled_bytes(&self) -> usize {
        #[cfg(feature = "small-classes")]
        return self.pooled_bytes.load(Ordering::Relaxed);
        #[cfg(not(feature = "small-classes"))]
        0
    }
    /// Number of blocks in the list of order `k`; 0 for an invalid `k`.
    ///
    /// # Safety
    /// The caller holds the lock or has exclusive access.
    #[must_use]
    pub unsafe fn count(&self, k: usize) -> u32 {
        // SAFETY: the caller has exclusive access to the lists.
        unsafe { (*self.lists.get()).get(k).map_or(0, |l| l.count) }
    }

    fn add_bytes(&self, k: usize, n: u32) {
        let bytes = block_size(k).wrapping_mul(usize::try_from(n).unwrap_or(0));
        let cur = self.cached_bytes.load(Ordering::Relaxed);
        self.cached_bytes.store(cur.wrapping_add(bytes), Ordering::Relaxed);
    }

    fn sub_bytes(&self, k: usize, n: u32) {
        let bytes = block_size(k).wrapping_mul(usize::try_from(n).unwrap_or(0));
        let cur = self.cached_bytes.load(Ordering::Relaxed);
        self.cached_bytes.store(cur.wrapping_sub(bytes), Ordering::Relaxed);
    }

    /// Pushes one block onto the list of order `k`. Returns `false` if `k` is not cached.
    ///
    /// # Safety
    /// The caller holds the lock. `p` is a free block of order `k`, aligned to its size, and
    /// owned by no other list or by the buddy.
    pub unsafe fn push(&self, k: usize, p: NonNull<u8>) -> bool {
        // SAFETY: the caller holds the lock.
        let Some(list) = (unsafe { (*self.lists.get()).get_mut(k) }) else { return false };
        let block: *mut FreeBlock = p.as_ptr().cast();
        // SAFETY: `p` is a free block owned by the caller, at least 8 bytes, aligned.
        unsafe { block.write(FreeBlock { next: list.head }) };
        list.head = block;
        list.count = list.count.saturating_add(1);
        self.add_bytes(k, 1);
        true
    }

    /// Pops the most recently pushed block of order `k`.
    ///
    /// # Safety
    /// The caller holds the lock.
    pub unsafe fn pop(&self, k: usize) -> Option<NonNull<u8>> {
        // SAFETY: the caller holds the lock.
        let list = unsafe { (*self.lists.get()).get_mut(k)? };
        let head = NonNull::new(list.head)?;
        // SAFETY: a listed block is free memory owned by this cache.
        list.head = unsafe { head.as_ptr().read().next };
        list.count = list.count.saturating_sub(1);
        self.sub_bytes(k, 1);
        Some(head.cast())
    }

    /// Like [`Self::pop`], but `valid` inspects the head block's address before the block is
    /// read.
    ///
    /// # Errors
    /// `Err(head)` if the head failed the check. The list is left unchanged.
    ///
    /// # Safety
    /// The caller holds the lock.
    pub unsafe fn pop_checked(
        &self,
        k: usize,
        valid: impl FnOnce(NonNull<u8>) -> bool,
    ) -> Result<Option<NonNull<u8>>, NonNull<u8>> {
        // SAFETY: the caller holds the lock.
        let Some(list) = (unsafe { (*self.lists.get()).get(k) }) else { return Ok(None) };
        let Some(head) = NonNull::new(list.head) else { return Ok(None) };
        if !valid(head.cast()) {
            return Err(head.cast());
        }
        // SAFETY: the caller holds the lock.
        Ok(unsafe { self.pop(k) })
    }

    /// Pushes a whole chain in O(1): the chain's tail links to the current head. Returns
    /// `false` (and leaves the list unchanged) if `k` is not cached.
    ///
    /// # Safety
    /// The caller holds the lock. Every block of `chain` is a free block of order `k`, owned
    /// by no other list.
    pub unsafe fn push_chain(&self, k: usize, chain: Chain) -> bool {
        // SAFETY: the caller holds the lock.
        let Some(list) = (unsafe { (*self.lists.get()).get_mut(k) }) else { return false };
        if chain.is_empty() {
            return true;
        }
        // SAFETY: the tail is a block of the chain, owned by the caller.
        unsafe { chain.tail.write(FreeBlock { next: list.head }) };
        list.head = chain.head;
        list.count = list.count.saturating_add(chain.len);
        self.add_bytes(k, chain.len);
        true
    }

    /// Cuts the first `n` blocks off the list of order `k` and returns them as a chain. If the
    /// list holds fewer than `n`, the chain holds them all.
    ///
    /// # Safety
    /// The caller holds the lock.
    pub unsafe fn detach(&self, k: usize, n: u32) -> Chain {
        // SAFETY: the caller holds the lock.
        let Some(list) = (unsafe { (*self.lists.get()).get_mut(k) }) else { return Chain::EMPTY };
        let n = n.min(list.count);
        if n == 0 {
            return Chain::EMPTY;
        }
        let head = list.head;
        let mut tail = head;
        let mut i = 1;
        while i < n {
            // SAFETY: the list holds at least `n` blocks, each free memory owned by this cache.
            tail = unsafe { tail.read().next };
            i = i.saturating_add(1);
        }
        // SAFETY: `tail` is the n-th block of the list.
        let rest = unsafe { tail.read().next };
        // SAFETY: cutting the link; the block is owned by this cache.
        unsafe { tail.write(FreeBlock { next: ptr::null_mut() }) };
        list.head = rest;
        list.count = list.count.saturating_sub(n);
        self.sub_bytes(k, n);
        Chain { head, tail, len: n }
    }

    /// Detaches every list. Afterwards every count and `cached_bytes` are 0.
    ///
    /// # Safety
    /// The caller holds the lock.
    pub unsafe fn detach_all(&self) -> [Chain; CACHED_ORDERS] {
        let mut out = [Chain::EMPTY; CACHED_ORDERS];
        for (k, slot) in out.iter_mut().enumerate() {
            // SAFETY: the caller holds the lock.
            *slot = unsafe { self.detach(k, u32::MAX) };
        }
        out
    }
}

/// Index of a class in the pool array.
#[cfg(feature = "small-classes")]
const fn small_index(class: SmallClass) -> usize {
    match class {
        SmallClass::C16 => 0,
        SmallClass::C32 => 1,
    }
}
#[cfg(feature = "small-classes")]
impl CorePcp {
    fn add_pooled(&self, n: usize) {
        let cur = self.pooled_bytes.load(Ordering::Relaxed);
        self.pooled_bytes.store(cur.wrapping_add(n), Ordering::Relaxed);
    }
    fn sub_pooled(&self, n: usize) {
        let cur = self.pooled_bytes.load(Ordering::Relaxed);
        self.pooled_bytes.store(cur.wrapping_sub(n), Ordering::Relaxed);
    }
    /// Number of pieces in the pool of `class`.
    ///
    /// # Safety
    /// The caller holds the lock or has exclusive access.
    #[must_use]
    pub unsafe fn small_len(&self, class: SmallClass) -> u32 {
        // SAFETY: the caller has exclusive access to the pools.
        unsafe { (*self.small.get()).get(small_index(class)).map_or(0, SmallPool::len) }
    }
    /// Pops a piece of `class`.
    ///
    /// # Safety
    /// The caller holds the lock.
    pub unsafe fn small_pop(&self, class: SmallClass) -> Option<NonNull<u8>> {
        // SAFETY: the caller holds the lock, so the pools are exclusively ours.
        let pool = unsafe { (*self.small.get()).get_mut(small_index(class))? };
        // SAFETY: pooled pieces are valid free memory owned by this cache.
        let piece = unsafe { pool.pop() }?;
        self.sub_pooled(class.size());
        Some(piece)
    }
    /// Pushes a freed piece of `class`. Returns true if the pool now asks for a regroup.
    ///
    /// # Safety
    /// The caller holds the lock. `piece` is a free, unlisted piece of `class`, aligned to
    /// its size.
    pub unsafe fn small_push(&self, class: SmallClass, piece: NonNull<u8>) -> bool {
        // SAFETY: the caller holds the lock.
        let Some(pool) = (unsafe { (*self.small.get()).get_mut(small_index(class)) }) else { return false };
        // SAFETY: the caller owns the piece.
        unsafe { pool.push(piece) };
        self.add_pooled(class.size());
        pool.needs_regroup()
    }
    /// Carves the order-0 `block` into pieces of `class`, pools them and pops one for the
    /// caller.
    ///
    /// # Safety
    /// The caller holds the lock. `block` is a free, unlisted order-0 block.
    pub unsafe fn small_carve_pop(&self, block: NonNull<u8>, class: SmallClass) -> Option<NonNull<u8>> {
        // SAFETY: the caller holds the lock.
        let pool = unsafe { (*self.small.get()).get_mut(small_index(class))? };
        // SAFETY: the caller owns the block.
        unsafe { pool.carve(block, class) };
        self.add_pooled(GRANULE);
        // SAFETY: the pieces were just carved from valid memory.
        let piece = unsafe { pool.pop() }?;
        self.sub_pooled(class.size());
        Some(piece)
    }
    /// Moves every piece of the pool of `class` into `acc`, a pool the caller owns alone.
    ///
    /// # Safety
    /// The caller holds the lock.
    pub unsafe fn small_take_all(&self, class: SmallClass, acc: &mut SmallPool) {
        // SAFETY: the caller holds the lock, so the pools are exclusively ours.
        let Some(pool) = (unsafe { (*self.small.get()).get_mut(small_index(class)) }) else { return };
        // SAFETY: pooled pieces are valid free memory; `acc` is exclusively the caller's.
        while let Some(piece) = unsafe { pool.pop() } {
            // SAFETY: the piece left the pool, so it is free, valid and in no list.
            unsafe { acc.push(piece) };
            self.sub_pooled(class.size());
        }
    }
    /// Runs Regroup on the pool of `class`: every complete group goes to the order-0 list
    /// of this cache. Returns the number of blocks returned. Does not drain the order-0
    /// list; the caller checks it against `high` after.
    ///
    /// Never inlined, so that the stack array of the pass exists only while it runs.
    ///
    /// # Safety
    /// The caller holds the lock.
    #[inline(never)]
    pub unsafe fn small_regroup(&self, class: SmallClass) -> u32 {
        // SAFETY: the caller holds the lock.
        let Some(pool) = (unsafe { (*self.small.get()).get_mut(small_index(class)) }) else { return 0 };
        // SAFETY: pooled pieces are valid pieces of `class`; the callback touches only the
        // order-0 list, not the pools.
        let groups = unsafe {
            pool.regroup(class, |block| {
                // SAFETY: the group filled a whole free order-0 block, now unlisted.
                let _ = self.push(0, block);
            })
        };
        self.sub_pooled(usize::try_from(groups).unwrap_or(0).wrapping_mul(GRANULE));
        groups
    }
}
#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::undocumented_unsafe_blocks
)]
mod tests {
    use super::*;
    use std::alloc::{Layout, alloc, dealloc};

    /// A 4 KiB, 4 KiB-aligned arena.
    struct Arena(NonNull<u8>);
    impl Arena {
        fn new() -> Self {
            let l = Layout::from_size_align(4096, 4096).unwrap();
            Self(NonNull::new(unsafe { alloc(l) }).unwrap())
        }
    }
    impl Drop for Arena {
        fn drop(&mut self) {
            unsafe { dealloc(self.0.as_ptr(), Layout::from_size_align(4096, 4096).unwrap()) };
        }
    }

    fn drain_addrs(mut c: Chain) -> std::vec::Vec<usize> {
        let mut v = std::vec::Vec::new();
        while let Some(p) = unsafe { c.pop_front() } {
            v.push(p.as_ptr() as usize);
        }
        v
    }

    #[test]
    fn corepcp_layout() {
        assert_eq!(align_of::<CorePcp>(), 128);
        #[cfg(not(feature = "heap-stats"))]
        assert!(size_of::<CorePcp>() <= 256);
    }

    #[test]
    fn push_pop_is_lifo_and_tracks_bytes() {
        let a = Arena::new();
        let c = CorePcp::new();
        let base = a.0.as_ptr();
        unsafe {
            assert!(c.pop(0).is_none());
            for i in 0..3 {
                assert!(c.push(1, NonNull::new(base.add(i * 128)).unwrap()));
            }
            assert_eq!(c.count(1), 3);
            assert_eq!(c.cached_bytes(), 3 * 128);
            assert_eq!(c.pop(1).unwrap().as_ptr(), base.add(256));
            assert_eq!(c.pop(1).unwrap().as_ptr(), base.add(128));
            assert_eq!(c.count(1), 1);
            assert_eq!(c.cached_bytes(), 128);
            assert!(!c.push(CACHED_ORDERS, a.0));
            assert!(c.pop(CACHED_ORDERS).is_none());
        }
    }

    #[test]
    fn split_chunk_is_ascending_and_aligned() {
        let a = Arena::new();
        let base = a.0.as_ptr() as usize;
        // Order 0, chunk of 64 blocks (4 KiB).
        let (first, rest) = unsafe { split_chunk(a.0, 6, 0) }.unwrap();
        assert_eq!(first.as_ptr() as usize, base);
        assert_eq!(rest.len(), 63);
        let addrs = drain_addrs(rest);
        let want: std::vec::Vec<usize> = (1..64).map(|i| base + i * 64).collect();
        assert_eq!(addrs, want);
        // Order 3 blocks are 512 B: 8 per chunk.
        let (_, rest) = unsafe { split_chunk(a.0, 3, 3) }.unwrap();
        assert_eq!(drain_addrs(rest), (1..8).map(|i| base + i * 512).collect::<std::vec::Vec<_>>());
        // A single block has an empty rest.
        assert!(unsafe { split_chunk(a.0, 0, 0) }.unwrap().1.is_empty());
    }

    #[test]
    fn push_chain_then_detach_cuts_exactly_n() {
        let a = Arena::new();
        let base = a.0.as_ptr() as usize;
        let c = CorePcp::new();
        unsafe {
            let (first, rest) = split_chunk(a.0, 6, 0).unwrap();
            assert!(c.push_chain(0, rest));
            assert_eq!(c.count(0), 63);
            assert_eq!(c.cached_bytes(), 63 * 64);
            assert_eq!(c.pop(0).unwrap().as_ptr() as usize, base + 64);
            assert!(c.push(0, first));
            // List is now [base, base+128, base+192, ...].
            let chain = c.detach(0, 10);
            assert_eq!(chain.len(), 10);
            assert_eq!(c.count(0), 53);
            assert_eq!(c.cached_bytes(), 53 * 64);
            let addrs = drain_addrs(chain);
            assert_eq!(addrs.len(), 10);
            assert_eq!(addrs[0], base);
            assert_eq!(addrs[1], base + 128);
            // The cut is clean: the rest still pops in order.
            assert_eq!(c.pop(0).unwrap().as_ptr() as usize, base + 64 * 11);
            // Asking for more than held returns what is there.
            assert_eq!(c.detach(0, 1000).len(), 52);
            assert_eq!(c.count(0), 0);
            assert!(c.detach(0, 5).is_empty());
        }
    }

    #[test]
    fn detach_all_empties_every_list() {
        let a = Arena::new();
        let c = CorePcp::new();
        let base = a.0.as_ptr();
        unsafe {
            assert!(c.push(0, NonNull::new(base).unwrap()));
            assert!(c.push(2, NonNull::new(base.add(256)).unwrap()));
            assert!(c.push(2, NonNull::new(base.add(512)).unwrap()));
            let chains = c.detach_all();
            let lens: std::vec::Vec<u32> = chains.iter().map(Chain::len).collect();
            assert_eq!(lens, [1, 0, 2, 0]);
            for k in 0..CACHED_ORDERS {
                assert_eq!(c.count(k), 0);
            }
            assert_eq!(c.cached_bytes(), 0);
        }
    }
}
