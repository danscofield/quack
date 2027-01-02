//! Small size classes (16 B and 32 B) carved from order-0 blocks.
//!
//! A free piece is a free block of its class size. Its first 8 bytes hold a link to the next
//! piece, so a piece needs no more than 8 bytes and both classes fit. The link node is the
//! same single pointer as `cache::FreeBlock` (a singly linked stack). The class of a piece
//! comes from the layout at free time, so pieces carry no header.
//!
//! Pieces never merge back by themselves. [`SmallPool::regroup`] copies the piece addresses
//! into a fixed array on the stack, sorts them, and hands every complete aligned group of
//! pieces (a whole order-0 block) to the caller, which puts it back in the order-0 cache.
//! It does not allocate.
//!
//! This module holds the data structures and list operations only. Refill, locking and the
//! order-0 cache path live in `Heap`. Every list operation is an `unsafe fn` whose contract
//! is "the caller has exclusive access to the pool" (it holds the core's cache lock).
//! Nothing here panics: the lints below deny indexing, unwrap, expect, panic and unchecked
//! arithmetic.
#![deny(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]
use crate::GRANULE;
use core::ptr::{self, NonNull};

/// A pool holding more than this many pieces triggers [`SmallPool::regroup`]
/// (see [`SmallPool::needs_regroup`]). Starting assumption from the design.
pub const SMALL_POOL_CAP: u32 = 1024;

/// Most pieces one regroup pass examines. The pass uses a stack array of this many
/// addresses (8.5 KiB on 64-bit). Pieces of a longer pool beyond this count stay in the pool
/// untouched and are looked at by a later pass. Larger than [`SMALL_POOL_CAP`], so a pool
/// that has just crossed the cap is examined in full.
pub const REGROUP_MAX: usize = 1088;

/// A size class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmallClass {
    /// 16-byte pieces, 4 per order-0 block.
    C16,
    /// 32-byte pieces, 2 per order-0 block.
    C32,
}

/// Bytes per piece of the 16 B class.
const SIZE_16: usize = 16;
/// Bytes per piece of the 32 B class.
const SIZE_32: usize = 32;

const _: () = {
    // A link must fit in the smallest piece, and a group must fill an order-0 block exactly.
    assert!(core::mem::size_of::<*mut u8>() <= SIZE_16);
    assert!(GRANULE % SIZE_16 == 0 && GRANULE % SIZE_32 == 0);
    assert!(SMALL_POOL_CAP as usize <= REGROUP_MAX);
};

impl SmallClass {
    /// The class for a layout, or `None` if the layout is not small: the 16 B class when
    /// `max(size, align) <= 16`, the 32 B class when it is at most 32.
    #[must_use]
    pub fn for_layout(size: usize, align: usize) -> Option<Self> {
        let need = size.max(align);
        if need <= SIZE_16 {
            Some(Self::C16)
        } else if need <= SIZE_32 {
            Some(Self::C32)
        } else {
            None
        }
    }

    /// Piece size in bytes. Pieces are aligned to this size.
    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::C16 => SIZE_16,
            Self::C32 => SIZE_32,
        }
    }

    /// Pieces per order-0 block.
    #[must_use]
    pub const fn pieces(self) -> usize {
        match self {
            Self::C16 => GRANULE / SIZE_16,
            Self::C32 => GRANULE / SIZE_32,
        }
    }
}

/// A free piece. Stored in the first 8 bytes of the piece.
#[repr(C)]
#[derive(Debug)]
struct Piece {
    next: *mut Piece,
}

/// A singly linked stack of free pieces of one class (per core, per class).
#[derive(Debug)]
pub struct SmallPool {
    head: *mut Piece,
    count: u32,
    /// `count` above this value asks for a regroup. Starts at [`SMALL_POOL_CAP`]. After a
    /// pass that leaves many incomplete groups it is raised, so the next pass waits until the
    /// pool has grown again instead of running on every free.
    trigger: u32,
}

impl Default for SmallPool {
    fn default() -> Self {
        Self::new()
    }
}

impl SmallPool {
    /// An empty pool.
    #[must_use]
    pub const fn new() -> Self {
        Self { head: ptr::null_mut(), count: 0, trigger: SMALL_POOL_CAP }
    }

    /// Number of pieces in the pool.
    #[must_use]
    pub const fn len(&self) -> u32 {
        self.count
    }

    /// True if the pool holds no piece.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// True if the pool holds more than [`SMALL_POOL_CAP`] pieces and has grown past the
    /// level left by the previous regroup.
    #[must_use]
    pub const fn needs_regroup(&self) -> bool {
        self.count > self.trigger
    }

    /// Pushes one piece.
    ///
    /// # Safety
    /// `piece` must be the start of `class.size()` writable bytes, aligned to 8, owned by the
    /// caller and not in use or in any list. The caller has exclusive access to the pool.
    pub unsafe fn push(&mut self, piece: NonNull<u8>) {
        let p: *mut Piece = piece.as_ptr().cast();
        // SAFETY: the caller guarantees the piece is writable, aligned and unused.
        unsafe { p.write(Piece { next: self.head }) };
        self.head = p;
        self.count = self.count.saturating_add(1);
    }

    /// Pops the most recently pushed piece.
    ///
    /// # Safety
    /// Every piece in the pool must be valid, 8-byte aligned, writable memory, and the caller
    /// has exclusive access to the pool.
    pub unsafe fn pop(&mut self) -> Option<NonNull<u8>> {
        let head = NonNull::new(self.head)?;
        // SAFETY: the caller guarantees the pool's pieces are valid.
        self.head = unsafe { head.as_ptr().read().next };
        self.count = self.count.saturating_sub(1);
        if self.head.is_null() {
            self.count = 0;
        }
        Some(head.cast())
    }

    /// Carves the order-0 block at `block` into pieces of `class` and pushes them, so that
    /// successive pops return them in ascending address order.
    ///
    /// # Safety
    /// `block` must be the start of `GRANULE` writable bytes, aligned to `GRANULE`, owned by
    /// the caller and not in use or in any list. The caller has exclusive access to the pool.
    pub unsafe fn carve(&mut self, block: NonNull<u8>, class: SmallClass) {
        let mut i = class.pieces();
        while i > 0 {
            i = i.saturating_sub(1);
            let off = i.saturating_mul(class.size());
            // `off` is below `GRANULE`, inside the caller's block.
            let piece = block.as_ptr().wrapping_add(off);
            if let Some(piece) = NonNull::new(piece) {
                // SAFETY: the piece lies inside the caller's block, aligned to its size.
                unsafe { self.push(piece) };
            }
        }
    }

    /// Returns every complete aligned group of pieces of `class` to the caller and keeps the
    /// rest. Calls `give` once per group with the address of the order-0 block the group
    /// fills. The block's contents are unspecified (stale piece links).
    ///
    /// Examines at most [`REGROUP_MAX`] pieces, taken from the top of the stack; the others
    /// stay where they are. Returns the number of groups given. No heap allocation: the
    /// addresses go into an array on the stack.
    ///
    /// # Safety
    /// Every piece in the pool must be a valid piece of `class`: aligned to its size, 8-byte
    /// aligned, writable memory, no duplicates. The caller has exclusive access to the pool.
    /// `give` must not touch this pool.
    #[inline(never)]
    pub unsafe fn regroup(&mut self, class: SmallClass, mut give: impl FnMut(NonNull<u8>)) -> u32 {
        let mut buf = [0usize; REGROUP_MAX];
        let mut n = 0usize;
        // The pool's tail (pieces beyond REGROUP_MAX) stays linked; only the examined head
        // part is detached, then the kept pieces are pushed back on top of it.
        while let Some(slot) = buf.get_mut(n) {
            // SAFETY: the caller guarantees the pool's pieces are valid.
            let Some(p) = (unsafe { self.pop() }) else { break };
            *slot = p.as_ptr().expose_provenance();
            n = n.saturating_add(1);
        }
        let Some(found) = buf.get_mut(..n) else { return 0 };
        found.sort_unstable();

        let pieces = class.pieces();
        let size = class.size();
        let mut groups = 0u32;
        let mut kept = 0usize;
        let mut i = 0usize;
        while i < n {
            let complete = match found.get(i) {
                Some(&base) if base % GRANULE == 0 => (1..pieces).all(|j| {
                    found.get(i.saturating_add(j)).copied()
                        == base.checked_add(j.saturating_mul(size))
                }),
                _ => false,
            };
            if complete {
                if let Some(&base) = found.get(i) {
                    if let Some(block) = NonNull::new(ptr::with_exposed_provenance_mut::<u8>(base)) {
                        give(block);
                        groups = groups.saturating_add(1);
                    }
                }
                i = i.saturating_add(pieces);
            } else {
                if let Some(&a) = found.get(i) {
                    if let Some(slot) = found.get_mut(kept) {
                        *slot = a;
                    }
                }
                kept = kept.saturating_add(1);
                i = i.saturating_add(1);
            }
        }
        // Push the kept pieces back, highest address first, so pops ascend.
        let mut k = kept;
        while k > 0 {
            k = k.saturating_sub(1);
            if let Some(&a) = found.get(k) {
                if let Some(piece) = NonNull::new(ptr::with_exposed_provenance_mut::<u8>(a)) {
                    // SAFETY: the piece was in this pool, so it is valid and unused.
                    unsafe { self.push(piece) };
                }
            }
        }
        // Wait for the pool to grow by a quarter of the cap before the next pass.
        self.trigger = SMALL_POOL_CAP.max(self.count.saturating_add(SMALL_POOL_CAP / 4));
        groups
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::arithmetic_side_effects,
    clippy::undocumented_unsafe_blocks
)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::alloc::{Layout, alloc, dealloc};
    use std::collections::BTreeSet;
    use std::vec::Vec;

    /// An arena of `blocks` order-0 blocks, aligned to `GRANULE`.
    struct Arena {
        base: NonNull<u8>,
        layout: Layout,
    }
    impl Arena {
        fn new(blocks: usize) -> Self {
            let layout = Layout::from_size_align(blocks * GRANULE, GRANULE).unwrap();
            Self { base: NonNull::new(unsafe { alloc(layout) }).unwrap(), layout }
        }
        fn block(&self, i: usize) -> NonNull<u8> {
            NonNull::new(self.base.as_ptr().wrapping_add(i * GRANULE)).unwrap()
        }
        fn at(&self, off: usize) -> NonNull<u8> {
            NonNull::new(self.base.as_ptr().wrapping_add(off)).unwrap()
        }
    }
    impl Drop for Arena {
        fn drop(&mut self) {
            unsafe { dealloc(self.base.as_ptr(), self.layout) };
        }
    }

    fn pop_all(pool: &mut SmallPool) -> Vec<usize> {
        let mut v = Vec::new();
        while let Some(p) = unsafe { pool.pop() } {
            v.push(p.as_ptr() as usize);
        }
        v
    }

    #[test]
    fn class_is_chosen_by_larger_of_size_and_align() {
        use SmallClass::{C16, C32};
        assert_eq!(SmallClass::for_layout(1, 1), Some(C16));
        assert_eq!(SmallClass::for_layout(16, 16), Some(C16));
        assert_eq!(SmallClass::for_layout(8, 16), Some(C16));
        assert_eq!(SmallClass::for_layout(17, 1), Some(C32));
        assert_eq!(SmallClass::for_layout(32, 8), Some(C32));
        // align larger than size
        assert_eq!(SmallClass::for_layout(8, 32), Some(C32));
        assert_eq!(SmallClass::for_layout(1, 32), Some(C32));
        assert_eq!(SmallClass::for_layout(33, 1), None);
        assert_eq!(SmallClass::for_layout(8, 64), None);
    }

    #[test]
    fn carve_gives_aligned_ascending_pieces() {
        let a = Arena::new(1);
        for class in [SmallClass::C16, SmallClass::C32] {
            let mut pool = SmallPool::new();
            unsafe { pool.carve(a.block(0), class) };
            assert_eq!(pool.len(), class.pieces() as u32);
            let got = pop_all(&mut pool);
            let base = a.block(0).as_ptr() as usize;
            let want: Vec<usize> = (0..class.pieces()).map(|j| base + j * class.size()).collect();
            assert_eq!(got, want);
            assert!(got.iter().all(|p| p % class.size() == 0));
            assert!(pool.is_empty());
        }
    }

    #[test]
    fn push_pop_is_lifo_and_counts() {
        let a = Arena::new(1);
        let mut pool = SmallPool::new();
        assert!(unsafe { pool.pop() }.is_none());
        unsafe {
            pool.push(a.at(0));
            pool.push(a.at(16));
        }
        assert_eq!(pool.len(), 2);
        assert_eq!(unsafe { pool.pop() }, Some(a.at(16)));
        assert_eq!(unsafe { pool.pop() }, Some(a.at(0)));
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn cap_triggers_regroup_request() {
        let a = Arena::new(300);
        let mut pool = SmallPool::new();
        // One piece per block (offset 0 of every block): never a complete group.
        for i in 0..300 {
            unsafe { pool.push(a.block(i)) };
        }
        assert!(!pool.needs_regroup());
        let b = Arena::new(1100);
        let mut pool = SmallPool::new();
        for i in 0..=SMALL_POOL_CAP as usize {
            unsafe { pool.push(b.block(i)) };
        }
        assert!(pool.needs_regroup());
        let groups = unsafe { pool.regroup(SmallClass::C16, |_| panic!("no complete group")) };
        assert_eq!(groups, 0);
        assert_eq!(pool.len(), SMALL_POOL_CAP + 1);
        // Nothing was freed, so the next request waits for growth.
        assert!(!pool.needs_regroup());
    }

    #[test]
    fn regroup_returns_complete_groups_and_keeps_incomplete() {
        for class in [SmallClass::C16, SmallClass::C32] {
            let a = Arena::new(3);
            let mut pool = SmallPool::new();
            // Block 0 and 2 complete; block 1 missing its last piece.
            unsafe {
                pool.carve(a.block(0), class);
                pool.carve(a.block(2), class);
                pool.carve(a.block(1), class);
                let missing = a.at(GRANULE + (class.pieces() - 1) * class.size());
                let mut rest = Vec::new();
                while let Some(p) = pool.pop() {
                    if p != missing {
                        rest.push(p);
                    }
                }
                for p in rest {
                    pool.push(p);
                }
            }
            let mut given = Vec::new();
            let n = unsafe { pool.regroup(class, |b| given.push(b.as_ptr() as usize)) };
            let base = a.block(0).as_ptr() as usize;
            assert_eq!(n, 2);
            assert_eq!(given, [base, base + 2 * GRANULE]);
            let kept = pop_all(&mut pool);
            let want: Vec<usize> = (0..class.pieces() - 1).map(|j| base + GRANULE + j * class.size()).collect();
            assert_eq!(kept, want);
        }
    }

    #[test]
    fn regroup_ignores_pieces_of_different_blocks_that_look_adjacent() {
        // Pieces at 16-byte offsets 48 and 64 are adjacent but belong to different blocks.
        let a = Arena::new(2);
        let mut pool = SmallPool::new();
        unsafe {
            pool.push(a.at(48));
            pool.push(a.at(64));
            pool.push(a.at(80));
            pool.push(a.at(96));
        }
        let n = unsafe { pool.regroup(SmallClass::C16, |_| panic!("no complete group")) };
        assert_eq!(n, 0);
        assert_eq!(pool.len(), 4);
    }

    #[test]
    fn regroup_examines_at_most_regroup_max_pieces() {
        let blocks = REGROUP_MAX / 4 + 10;
        let a = Arena::new(blocks);
        let mut pool = SmallPool::new();
        for i in 0..blocks {
            unsafe { pool.carve(a.block(i), SmallClass::C16) };
        }
        let total = pool.len();
        let mut given = 0u32;
        let n = unsafe { pool.regroup(SmallClass::C16, |_| given += 1) };
        assert_eq!(n, given);
        assert_eq!(n as usize, REGROUP_MAX / 4);
        assert_eq!(pool.len(), total - n * 4);
    }

    proptest! {
        /// Regroup returns exactly the blocks whose pieces are all present, and keeps every
        /// other piece.
        #[test]
        fn regroup_gives_exactly_the_complete_blocks(
            present in proptest::collection::vec(any::<bool>(), 64 * 4),
            c32 in any::<bool>(),
        ) {
            let class = if c32 { SmallClass::C32 } else { SmallClass::C16 };
            let a = Arena::new(64);
            let base = a.block(0).as_ptr() as usize;
            let mut pool = SmallPool::new();
            let mut want_pieces = BTreeSet::new();
            for blk in 0..64 {
                for j in 0..class.pieces() {
                    if present[blk * 4 + j] {
                        let off = blk * GRANULE + j * class.size();
                        unsafe { pool.push(a.at(off)) };
                        want_pieces.insert(base + off);
                    }
                }
            }
            let mut given = BTreeSet::new();
            let n = unsafe { pool.regroup(class, |b| { given.insert(b.as_ptr() as usize); }) };
            let want_given: BTreeSet<usize> = (0..64)
                .filter(|blk| (0..class.pieces()).all(|j| present[blk * 4 + j]))
                .map(|blk| base + blk * GRANULE)
                .collect();
            prop_assert_eq!(&given, &want_given);
            prop_assert_eq!(n as usize, want_given.len());
            let kept: BTreeSet<usize> = pop_all(&mut pool).into_iter().collect();
            let mut expect = want_pieces;
            for g in &want_given {
                for j in 0..class.pieces() {
                    expect.remove(&(g + j * class.size()));
                }
            }
            prop_assert_eq!(kept, expect);
        }
    }
}
