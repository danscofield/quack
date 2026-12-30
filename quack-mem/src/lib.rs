//! Page tables, physical page allocator, and DMA allocator.
//!
//! The allocator side is a buddy allocator over the usable RAM regions the
//! bootloader reports. RAM is identity mapped, so a block's virtual address
//! equals its physical address. One [`Heap`] backs the Rust global allocator,
//! page requests from the syscall shim, and the [`DmaAllocator`].
#![no_std]
pub mod page_table;

#[cfg(test)]
extern crate std;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, Ordering};

/// Size of a page in bytes.
pub const PAGE_SIZE: usize = 4096;
/// Smallest block the buddy allocator hands out. Must hold a [`Node`].
pub const GRANULE: usize = 64;
/// Number of buddy orders. Order `k` blocks are `GRANULE << k` bytes.
const ORDERS: usize = 32;
/// Maximum number of RAM regions the allocator can manage.
pub const MAX_REGIONS: usize = 16;

/// A contiguous range of usable RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    /// Physical (and virtual) start address.
    pub start: usize,
    /// Length in bytes.
    pub len: usize,
}

/// Errors from adding regions to the allocator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// More than [`MAX_REGIONS`] regions were supplied.
    TooManyRegions,
}

/// Intrusive doubly linked free-list node stored in the free block itself.
#[repr(C)]
struct Node {
    prev: *mut Node,
    next: *mut Node,
}

#[derive(Clone, Copy)]
struct ManagedRegion {
    /// Page-agnostic start of the range; meta table lives here.
    start: usize,
    /// First managed block address (after the meta table).
    base: usize,
    /// One past the last managed byte.
    limit: usize,
}

impl ManagedRegion {
    const EMPTY: Self = Self { start: 0, base: 0, limit: 0 };

    /// Meta table: 0 for "not a free block head", `order + 1` for a free head.
    fn meta(&self, addr: usize) -> *mut u8 {
        let idx = (addr - self.start) / GRANULE;
        ptr::with_exposed_provenance_mut::<u8>(self.start + idx)
    }
}

const fn align_up(v: usize, a: usize) -> Option<usize> {
    match v.checked_add(a - 1) {
        Some(x) => Some(x & !(a - 1)),
        None => None,
    }
}

/// Buddy allocator over physical RAM regions.
///
/// Not thread safe; wrap it in [`Heap`] for shared use.
#[derive(Debug)]
pub struct PageAllocator {
    regions: [ManagedRegionDebug; MAX_REGIONS],
    count: usize,
    heads: [*mut Node; ORDERS],
    free_bytes: usize,
    managed_bytes: usize,
}

/// `Debug` shim so `PageAllocator` can derive `Debug` without exposing internals.
#[derive(Clone, Copy)]
struct ManagedRegionDebug(ManagedRegion);

impl core::fmt::Debug for ManagedRegionDebug {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#x}..{:#x}", self.0.base, self.0.limit)
    }
}

// SAFETY: the raw pointers refer to memory owned by the allocator.
unsafe impl Send for PageAllocator {}

impl Default for PageAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl PageAllocator {
    /// An allocator with no memory.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            regions: [ManagedRegionDebug(ManagedRegion::EMPTY); MAX_REGIONS],
            count: 0,
            heads: [ptr::null_mut(); ORDERS],
            free_bytes: 0,
            managed_bytes: 0,
        }
    }

    /// Adds usable RAM regions. Part of each region holds allocator metadata
    /// (one byte per [`GRANULE`]). Regions too small to manage are skipped.
    ///
    /// # Errors
    /// [`InitError::TooManyRegions`] if the region table would overflow. No
    /// region is added in that case.
    ///
    /// # Safety
    /// Every region must be readable and writable RAM, not overlap another
    /// region or any memory in use, and stay valid and otherwise unused for the
    /// allocator's lifetime.
    pub unsafe fn add_regions(&mut self, regions: &[Region]) -> Result<(), InitError> {
        if self.count + regions.len() > MAX_REGIONS {
            return Err(InitError::TooManyRegions);
        }
        for r in regions {
            // SAFETY: forwarded from the caller's contract.
            unsafe { self.add_region(*r) };
        }
        Ok(())
    }

    /// # Safety
    /// See [`Self::add_regions`].
    unsafe fn add_region(&mut self, r: Region) {
        let Some(start) = align_up(r.start, GRANULE) else { return };
        let Some(end) = r.start.checked_add(r.len) else { return };
        let limit = end & !(GRANULE - 1);
        if limit <= start {
            return;
        }
        let meta_len = (limit - start) / GRANULE;
        let Some(base) = align_up(start + meta_len, GRANULE) else { return };
        if base >= limit {
            return;
        }
        // SAFETY: [start, start + meta_len) lies inside the caller's region.
        unsafe { ptr::write_bytes(ptr::with_exposed_provenance_mut::<u8>(start), 0, meta_len) };
        let region = ManagedRegion { start, base, limit };
        self.regions[self.count] = ManagedRegionDebug(region);
        self.count += 1;
        self.managed_bytes += limit - base;

        let mut addr = base;
        while addr < limit {
            let mut k = ORDERS - 1;
            loop {
                let size = GRANULE << k;
                if addr % size == 0 && addr.checked_add(size).is_some_and(|e| e <= limit) {
                    break;
                }
                k -= 1;
            }
            // SAFETY: the block is inside the managed range and unused.
            unsafe { self.push(&region, k, addr) };
            self.free_bytes += GRANULE << k;
            addr += GRANULE << k;
        }
    }

    fn region_of(&self, addr: usize) -> Option<ManagedRegion> {
        self.regions[..self.count]
            .iter()
            .map(|r| r.0)
            .find(|r| addr >= r.base && addr < r.limit)
    }

    /// # Safety
    /// `addr` is an unused block of `order` inside `region`.
    unsafe fn push(&mut self, region: &ManagedRegion, order: usize, addr: usize) {
        let node = ptr::with_exposed_provenance_mut::<Node>(addr);
        let head = self.heads[order];
        // SAFETY: the block is free, so we own its memory; `head` is a free node.
        unsafe {
            node.write(Node { prev: ptr::null_mut(), next: head });
            if !head.is_null() {
                (*head).prev = node;
            }
            region.meta(addr).write(u8::try_from(order + 1).unwrap_or(u8::MAX));
        }
        self.heads[order] = node;
    }

    /// # Safety
    /// `addr` is a free block head of `order` inside `region`.
    unsafe fn remove(&mut self, region: &ManagedRegion, order: usize, addr: usize) {
        let node = ptr::with_exposed_provenance_mut::<Node>(addr);
        // SAFETY: `node` is a linked free node, so it and its neighbours are valid.
        unsafe {
            let Node { prev, next } = node.read();
            if prev.is_null() {
                self.heads[order] = next;
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            region.meta(addr).write(0);
        }
    }

    /// Order of the smallest block satisfying `size` and `align`.
    fn order_for(size: usize, align: usize) -> Option<usize> {
        let bytes = size.max(align).max(1);
        let granules = bytes.div_ceil(GRANULE).checked_next_power_of_two()?;
        let order = granules.trailing_zeros() as usize;
        (order < ORDERS).then_some(order)
    }

    /// Allocates `size` bytes aligned to `align` (a power of two). The block is
    /// physically contiguous. Returns `None` when no block fits.
    pub fn alloc(&mut self, size: usize, align: usize) -> Option<NonNull<u8>> {
        if !align.is_power_of_two() {
            return None;
        }
        let order = Self::order_for(size, align)?;
        let mut k = (order..ORDERS).find(|&k| !self.heads[k].is_null())?;
        let addr = self.heads[k] as usize;
        let region = self.region_of(addr)?;
        // SAFETY: `addr` is the head of the order-`k` free list.
        unsafe { self.remove(&region, k, addr) };
        while k > order {
            k -= 1;
            // SAFETY: the upper half of the split block is unused.
            unsafe { self.push(&region, k, addr + (GRANULE << k)) };
        }
        self.free_bytes -= GRANULE << order;
        NonNull::new(ptr::with_exposed_provenance_mut::<u8>(addr))
    }

    /// Returns a block to the allocator, merging buddies.
    ///
    /// # Safety
    /// `ptr` must come from [`Self::alloc`] on this allocator with the same
    /// `size` and `align`, and must not be freed twice.
    pub unsafe fn free(&mut self, ptr: NonNull<u8>, size: usize, align: usize) {
        let Some(mut order) = Self::order_for(size, align) else { return };
        let mut addr = ptr.as_ptr().expose_provenance();
        let Some(region) = self.region_of(addr) else { return };
        self.free_bytes += GRANULE << order;
        while order + 1 < ORDERS {
            let size = GRANULE << order;
            let buddy = addr ^ size;
            if buddy < region.base || buddy + size > region.limit {
                break;
            }
            // SAFETY: `buddy` is inside the region, so its meta byte is readable.
            if unsafe { region.meta(buddy).read() } != u8::try_from(order + 1).unwrap_or(u8::MAX) {
                break;
            }
            // SAFETY: the meta byte says `buddy` heads a free block of `order`.
            unsafe { self.remove(&region, order, buddy) };
            addr = addr.min(buddy);
            order += 1;
        }
        // SAFETY: the (merged) block is unused and inside the region.
        unsafe { self.push(&region, order, addr) };
    }

    /// Allocates `count` contiguous, page-aligned pages.
    pub fn alloc_pages(&mut self, count: usize) -> Option<NonNull<u8>> {
        self.alloc(count.checked_mul(PAGE_SIZE)?, PAGE_SIZE)
    }

    /// Frees pages from [`Self::alloc_pages`].
    ///
    /// # Safety
    /// Same contract as [`Self::free`], with the same `count`.
    pub unsafe fn free_pages(&mut self, ptr: NonNull<u8>, count: usize) {
        // SAFETY: forwarded; `count * PAGE_SIZE` did not overflow when allocated.
        unsafe { self.free(ptr, count.wrapping_mul(PAGE_SIZE), PAGE_SIZE) };
    }

    /// Bytes currently free (block-rounded).
    #[must_use]
    pub fn free_bytes(&self) -> usize {
        self.free_bytes
    }

    /// Bytes under management, excluding metadata.
    #[must_use]
    pub fn managed_bytes(&self) -> usize {
        self.managed_bytes
    }
}

/// Spin-locked [`PageAllocator`] usable as the `#[global_allocator]`.
///
/// The lock does not mask interrupts. Do not allocate from an interrupt
/// handler that can preempt an allocation on the same core.
#[derive(Debug)]
pub struct Heap {
    lock: AtomicBool,
    inner: UnsafeCell<PageAllocator>,
}

// SAFETY: all access to `inner` goes through the spin lock.
unsafe impl Sync for Heap {}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

impl Heap {
    /// An empty heap. Allocation fails until [`Self::init`] runs.
    #[must_use]
    pub const fn new() -> Self {
        Self { lock: AtomicBool::new(false), inner: UnsafeCell::new(PageAllocator::new()) }
    }

    fn with<R>(&self, f: impl FnOnce(&mut PageAllocator) -> R) -> R {
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the lock gives exclusive access.
        let r = f(unsafe { &mut *self.inner.get() });
        self.lock.store(false, Ordering::Release);
        r
    }

    /// Gives the heap its memory.
    ///
    /// # Errors
    /// See [`PageAllocator::add_regions`].
    ///
    /// # Safety
    /// See [`PageAllocator::add_regions`].
    pub unsafe fn init(&self, regions: &[Region]) -> Result<(), InitError> {
        // SAFETY: forwarded from the caller's contract.
        self.with(|a| unsafe { a.add_regions(regions) })
    }

    /// Allocates `count` contiguous pages, for `mmap` and `brk`.
    pub fn alloc_pages(&self, count: usize) -> Option<NonNull<u8>> {
        self.with(|a| a.alloc_pages(count))
    }

    /// Frees pages from [`Self::alloc_pages`].
    ///
    /// # Safety
    /// See [`PageAllocator::free_pages`].
    pub unsafe fn free_pages(&self, ptr: NonNull<u8>, count: usize) {
        // SAFETY: forwarded from the caller's contract.
        self.with(|a| unsafe { a.free_pages(ptr, count) });
    }

    /// Bytes currently free.
    #[must_use]
    pub fn free_bytes(&self) -> usize {
        self.with(|a| a.free_bytes())
    }
}

// SAFETY: blocks come from a locked buddy allocator, never overlap while live,
// and are aligned to at least `layout.align()`.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.with(|a| a.alloc(layout.size(), layout.align()))
            .map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        if let Some(nn) = NonNull::new(p) {
            // SAFETY: `GlobalAlloc` guarantees `p` came from `alloc` with `layout`.
            self.with(|a| unsafe { a.free(nn, layout.size(), layout.align()) });
        }
    }
}

/// A physically contiguous, zeroed buffer for device DMA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaBuf {
    /// CPU address.
    pub virt: NonNull<u8>,
    /// Bus address the device uses.
    pub phys: u64,
    /// Length in bytes, as requested.
    pub len: usize,
    /// Alignment the buffer was allocated with.
    pub align: usize,
}

/// Hands out [`DmaBuf`]s from a [`Heap`].
///
/// RAM is identity mapped, so `phys == virt`. The ENA device is cache coherent
/// on Nitro; the driver issues barriers before doorbells.
#[derive(Clone, Copy, Debug)]
pub struct DmaAllocator<'a> {
    heap: &'a Heap,
}

impl<'a> DmaAllocator<'a> {
    /// Creates a DMA allocator over `heap`.
    #[must_use]
    pub const fn new(heap: &'a Heap) -> Self {
        Self { heap }
    }

    /// Allocates `len` zeroed bytes aligned to `align` (a power of two).
    #[must_use]
    pub fn alloc(&self, len: usize, align: usize) -> Option<DmaBuf> {
        let virt = self.heap.with(|a| a.alloc(len, align))?;
        // SAFETY: the block is at least `len` bytes and exclusively ours.
        unsafe { ptr::write_bytes(virt.as_ptr(), 0, len) };
        Some(DmaBuf { virt, phys: virt.as_ptr().expose_provenance() as u64, len, align })
    }

    /// Releases a buffer.
    ///
    /// # Safety
    /// `buf` must come from [`Self::alloc`] on the same heap, must not be freed
    /// twice, and the device must no longer access it.
    pub unsafe fn free(self, buf: DmaBuf) {
        // SAFETY: forwarded from the caller's contract.
        self.heap.with(|a| unsafe { a.free(buf.virt, buf.len, buf.align) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{alloc as sys_alloc, dealloc as sys_dealloc};
    use std::vec::Vec;

    struct Arena {
        p: *mut u8,
        layout: Layout,
    }

    impl Arena {
        fn new(len: usize) -> Self {
            let layout = Layout::from_size_align(len, 1 << 20).unwrap();
            // SAFETY: non-zero size.
            let p = unsafe { sys_alloc(layout) };
            assert!(!p.is_null());
            Self { p, layout }
        }
        fn region(&self, off: usize, len: usize) -> Region {
            Region { start: self.p as usize + off, len }
        }
    }

    impl Drop for Arena {
        fn drop(&mut self) {
            // SAFETY: allocated in `new` with this layout.
            unsafe { sys_dealloc(self.p, self.layout) };
        }
    }

    #[test]
    fn alloc_is_aligned_and_disjoint_and_restores_capacity() {
        let arena = Arena::new(1 << 20);
        let mut a = PageAllocator::new();
        // SAFETY: the arena is exclusively ours.
        unsafe { a.add_regions(&[arena.region(0, 1 << 20)]).unwrap() };
        let initial = a.free_bytes();
        assert_eq!(initial, a.managed_bytes());
        let mut live: Vec<(usize, usize, usize)> = Vec::new();
        for (size, align) in [(1, 1), (100, 64), (4096, 4096), (5000, 8192), (64, 16384), (33, 1)] {
            let p = a.alloc(size, align).unwrap().as_ptr() as usize;
            assert_eq!(p % align, 0);
            for &(q, qs, _) in &live {
                assert!(p + size <= q || q + qs <= p);
            }
            live.push((p, size, align));
        }
        for (p, size, align) in live {
            // SAFETY: allocated above with these parameters.
            unsafe { a.free(NonNull::new(p as *mut u8).unwrap(), size, align) };
        }
        assert_eq!(a.free_bytes(), initial);
    }

    #[test]
    fn coalesces_back_to_large_block() {
        let arena = Arena::new(1 << 20);
        let mut a = PageAllocator::new();
        // SAFETY: the arena is exclusively ours.
        unsafe { a.add_regions(&[arena.region(0, 1 << 20)]).unwrap() };
        let big = (1 << 20) / 2;
        let ptrs: Vec<_> = (0..64).map(|_| a.alloc(GRANULE, 1).unwrap()).collect();
        for p in ptrs {
            // SAFETY: allocated above.
            unsafe { a.free(p, GRANULE, 1) };
        }
        let p = a.alloc(big - PAGE_SIZE * 2, 1).expect("merged block");
        // SAFETY: allocated above.
        unsafe { a.free(p, big - PAGE_SIZE * 2, 1) };
    }

    #[test]
    fn exhaustion_returns_none() {
        let arena = Arena::new(1 << 16);
        let mut a = PageAllocator::new();
        // SAFETY: the arena is exclusively ours.
        unsafe { a.add_regions(&[arena.region(0, 1 << 16)]).unwrap() };
        assert!(a.alloc(1 << 17, 1).is_none());
        assert!(a.alloc(8, 3).is_none());
        assert!(PageAllocator::new().alloc(8, 8).is_none());
    }

    #[test]
    fn multiple_regions_and_too_many() {
        let arena = Arena::new(1 << 20);
        let mut a = PageAllocator::new();
        let rs = [arena.region(0, 1 << 18), arena.region(1 << 19, (1 << 18) + 5)];
        // SAFETY: disjoint ranges inside the arena.
        unsafe { a.add_regions(&rs).unwrap() };
        let total = a.managed_bytes();
        let p = a.alloc_pages(16).unwrap();
        let q = a.alloc_pages(16).unwrap();
        assert_ne!(p, q);
        // SAFETY: allocated above.
        unsafe {
            a.free_pages(p, 16);
            a.free_pages(q, 16);
        }
        assert_eq!(a.free_bytes(), total);
        let many = [Region { start: 0, len: 0 }; MAX_REGIONS + 1];
        // SAFETY: empty regions are never touched.
        assert_eq!(unsafe { a.add_regions(&many) }, Err(InitError::TooManyRegions));
    }

    mod allocator_integrity {
        use super::*;
        use proptest::prelude::*;

        const ARENA: usize = 1 << 20;

        #[derive(Clone, Debug)]
        enum Op {
            Heap { size: usize, align_shift: u32 },
            Dma { len: usize, align_shift: u32 },
            Free(usize),
        }

        fn op() -> impl Strategy<Value = Op> {
            prop_oneof![
                3 => (1usize..=16384, 0u32..=14).prop_map(|(size, align_shift)| Op::Heap { size, align_shift }),
                2 => (1usize..=16384, 0u32..=14).prop_map(|(len, align_shift)| Op::Dma { len, align_shift }),
                3 => any::<usize>().prop_map(Op::Free),
            ]
        }

        enum Live {
            Heap(NonNull<u8>, Layout),
            Dma(DmaBuf),
        }

        impl Live {
            fn range(&self) -> (usize, usize) {
                match self {
                    Live::Heap(p, l) => (p.as_ptr() as usize, l.size()),
                    #[allow(clippy::cast_possible_truncation)] // test-only; host is 64-bit
                    Live::Dma(b) => (b.phys as usize, b.len),
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            /// Feature: quack-unikernel, Property 2: Allocator integrity
            ///
            /// **Validates: Requirements 3.2, 3.3**
            #[test]
            fn allocator_integrity(ops in proptest::collection::vec(op(), 1..80)) {
                let arena = Arena::new(ARENA);
                let heap = Heap::new();
                // SAFETY: the arena is exclusively ours.
                unsafe { heap.init(&[arena.region(0, ARENA)]).unwrap() };
                let lo = arena.p as usize;
                let hi = lo + ARENA;
                let dma = DmaAllocator::new(&heap);
                let initial = heap.free_bytes();
                let mut live: Vec<Live> = Vec::new();

                for op in ops {
                    let new = match op {
                        Op::Heap { size, align_shift } => {
                            let layout = Layout::from_size_align(size, 1 << align_shift).unwrap();
                            // SAFETY: non-zero size layout.
                            let p = unsafe { heap.alloc(layout) };
                            NonNull::new(p).map(|p| Live::Heap(p, layout))
                        }
                        Op::Dma { len, align_shift } => {
                            dma.alloc(len, 1 << align_shift).map(Live::Dma)
                        }
                        Op::Free(i) => {
                            if !live.is_empty() {
                                let item = live.swap_remove(i % live.len());
                                // SAFETY: allocated above with the same parameters, freed once.
                                unsafe {
                                    match item {
                                        Live::Heap(p, l) => heap.dealloc(p.as_ptr(), l),
                                        Live::Dma(b) => dma.free(b),
                                    }
                                }
                            }
                            None
                        }
                    };
                    let Some(new) = new else { continue };
                    let (addr, len) = new.range();
                    let align = match &new {
                        Live::Heap(_, l) => l.align(),
                        Live::Dma(b) => b.align,
                    };
                    prop_assert_eq!(addr % align, 0, "alignment");
                    prop_assert!(addr >= lo && addr + len <= hi, "outside managed range");
                    if let Live::Dma(b) = &new {
                        prop_assert_eq!(b.phys, b.virt.as_ptr() as u64);
                        // SAFETY: the buffer is `len` bytes and ours.
                        let s = unsafe { core::slice::from_raw_parts(b.virt.as_ptr(), b.len) };
                        prop_assert!(s.iter().all(|&x| x == 0), "DMA buffer not zeroed");
                    }
                    for other in &live {
                        let (q, ql) = other.range();
                        prop_assert!(addr + len <= q || q + ql <= addr, "overlap");
                    }
                    live.push(new);
                }

                for item in live {
                    // SAFETY: allocated above with the same parameters, freed once.
                    unsafe {
                        match item {
                            Live::Heap(p, l) => heap.dealloc(p.as_ptr(), l),
                            Live::Dma(b) => dma.free(b),
                        }
                    }
                }
                prop_assert_eq!(heap.free_bytes(), initial);
            }
        }
    }

    #[test]
    fn heap_global_alloc_and_dma() {
        let arena = Arena::new(1 << 20);
        let heap = Heap::new();
        let layout = Layout::from_size_align(24, 8).unwrap();
        // SAFETY: not initialised, so this must fail cleanly.
        assert!(unsafe { heap.alloc(layout) }.is_null());
        // SAFETY: the arena is exclusively ours.
        unsafe { heap.init(&[arena.region(0, 1 << 20)]).unwrap() };
        let before = heap.free_bytes();
        // SAFETY: valid layout; freed with the same layout.
        unsafe {
            let p = heap.alloc(layout);
            assert!(!p.is_null());
            heap.dealloc(p, layout);
        }
        let dma = DmaAllocator::new(&heap);
        let buf = dma.alloc(8192, 4096).unwrap();
        assert_eq!(buf.phys % 4096, 0);
        assert_eq!(buf.phys, buf.virt.as_ptr() as u64);
        // SAFETY: the buffer is 8192 bytes and ours.
        assert!(unsafe { core::slice::from_raw_parts(buf.virt.as_ptr(), 8192) }.iter().all(|&b| b == 0));
        // SAFETY: allocated above, device not involved.
        unsafe { dma.free(buf) };
        assert_eq!(heap.free_bytes(), before);
    }

    mod size_limit {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            /// Feature: fault-inject-failures, Property 2: Preservation (allocator size limit)
            ///
            /// **Validates: Requirements 3.1, 3.5**
            #[test]
            fn oversized_requests_fail_and_leave_state_unchanged(
                size in (GRANULE << 32)..=usize::MAX,
                align_shift in 0u32..usize::BITS,
            ) {
                let arena = Arena::new(1 << 16);
                let mut a = PageAllocator::new();
                // SAFETY: the arena is exclusively ours.
                unsafe { a.add_regions(&[arena.region(0, 1 << 16)]).unwrap() };
                let before = a.free_bytes();
                prop_assert!(a.alloc(size, 1usize << align_shift).is_none());
                prop_assert_eq!(a.free_bytes(), before);
            }
        }
    }
}
