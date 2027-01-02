//! Page tables, physical page allocator, and DMA allocator.
//!
//! The allocator side is a buddy allocator over the usable RAM regions the
//! bootloader reports. RAM is identity mapped, so a block's virtual address
//! equals its physical address. One [`Heap`] backs the Rust global allocator,
//! page requests from the syscall shim, and the [`DmaAllocator`].
#![no_std]
pub mod cache;
pub mod page_table;
pub mod profile;
pub mod small;
pub mod ticket;

#[cfg(test)]
extern crate std;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};
#[cfg(feature = "heap-stats")]
use core::sync::atomic::AtomicU8;
#[cfg(feature = "heap-stats")]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use cache::{
    CACHE_CORES, CACHED_ORDERS, Chain, CacheCounters, CacheStats, CorePcp, DRAIN_SPIN_LIMIT, PARAMS, split_chunk,
};
#[cfg(feature = "small-classes")]
use small::SmallClass;
use ticket::{Ticket, TicketLock};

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
    /// `heap-stats`: owner tags, one byte per [`TAG_PAGE`] bytes from `base`, after the meta
    /// table.
    #[cfg(feature = "heap-stats")]
    tags: usize,
}

/// Bytes covered by one owner tag.
#[cfg(feature = "heap-stats")]
const TAG_PAGE: usize = 4096;
/// Owner tag of a page no refill has covered.
#[cfg(feature = "heap-stats")]
const UNTAGGED: u8 = u8::MAX;

impl ManagedRegion {
    const EMPTY: Self = Self {
        start: 0,
        base: 0,
        limit: 0,
        #[cfg(feature = "heap-stats")]
        tags: 0,
    };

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
    /// Lowest `free_bytes` since `init`: the buddy's peak use is `managed_bytes - min_free`.
    min_free: usize,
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
            min_free: usize::MAX,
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
        #[cfg(feature = "heap-stats")]
        let tags_len = (limit - start) / TAG_PAGE + 1;
        #[cfg(not(feature = "heap-stats"))]
        let tags_len = 0;
        let Some(base) = align_up(start + meta_len + tags_len, GRANULE) else { return };
        if base >= limit {
            return;
        }
        // SAFETY: [start, start + meta_len) lies inside the caller's region.
        unsafe { ptr::write_bytes(ptr::with_exposed_provenance_mut::<u8>(start), 0, meta_len) };
        #[cfg(feature = "heap-stats")]
        // SAFETY: the tag table lies after the meta table and before `base`, inside the region.
        unsafe {
            ptr::write_bytes(ptr::with_exposed_provenance_mut::<u8>(start + meta_len), UNTAGGED, tags_len);
        }
        let region = ManagedRegion {
            start,
            base,
            limit,
            #[cfg(feature = "heap-stats")]
            tags: start + meta_len,
        };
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

    /// Owner-tag byte of the page holding `addr`, or `None` outside every region. Reads only
    /// the region table, which is written during `init` and never afterwards.
    ///
    /// # Safety
    /// `this` points to an initialised allocator; no `add_regions` runs concurrently.
    #[cfg(feature = "heap-stats")]
    unsafe fn tag_slot(this: *const Self, addr: usize) -> Option<*const AtomicU8> {
        // SAFETY: per the contract; only plain reads of the region table.
        let count = unsafe { ptr::addr_of!((*this).count).read() };
        for i in 0..count {
            // SAFETY: `i < count <= MAX_REGIONS`.
            let r = unsafe { ptr::addr_of!((*this).regions).cast::<ManagedRegionDebug>().add(i).read() }.0;
            if addr >= r.base && addr < r.limit {
                let off = (addr - r.base) / TAG_PAGE;
                return Some(ptr::with_exposed_provenance::<AtomicU8>(r.tags + off));
            }
        }
        None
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
    pub(crate) fn order_for(size: usize, align: usize) -> Option<usize> {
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
        self.alloc_order(order)
    }

    /// Allocates one block of exactly `order`. The caller keeps `order` and
    /// passes it to [`Self::free_order`].
    pub(crate) fn alloc_order(&mut self, order: usize) -> Option<NonNull<u8>> {
        if order >= ORDERS {
            return None;
        }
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
        self.min_free = self.min_free.min(self.free_bytes);
        NonNull::new(ptr::with_exposed_provenance_mut::<u8>(addr))
    }

    /// Returns a block to the allocator, merging buddies.
    ///
    /// # Safety
    /// `ptr` must come from [`Self::alloc`] on this allocator with the same
    /// `size` and `align`, and must not be freed twice.
    pub unsafe fn free(&mut self, ptr: NonNull<u8>, size: usize, align: usize) {
        let Some(order) = Self::order_for(size, align) else { return };
        // SAFETY: same contract as `free`; `order` is the one `alloc` used.
        unsafe { self.free_order(ptr, order) };
    }

    /// Returns a block of `order` to the allocator, merging buddies.
    ///
    /// # Safety
    /// `ptr` must come from [`Self::alloc_order`] (or [`Self::alloc`] with an
    /// `order_for` equal to `order`) on this allocator, and must not be freed twice.
    pub(crate) unsafe fn free_order(&mut self, ptr: NonNull<u8>, mut order: usize) {
        if order >= ORDERS {
            return;
        }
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
    /// Lowest value of [`Self::free_bytes`] since the first region was added (block-rounded).
    /// Equal to `free_bytes` when nothing was allocated yet.
    #[must_use]
    pub fn min_free_bytes(&self) -> usize {
        self.min_free.min(self.free_bytes)
    }
    /// Test support: calls `f(addr, order)` for every block on the free lists.
    #[doc(hidden)]
    pub fn for_each_free_block(&self, f: &mut dyn FnMut(usize, usize)) {
        for (order, &head) in self.heads.iter().enumerate() {
            let mut node = head;
            while !node.is_null() {
                f(node.expose_provenance(), order);
                // SAFETY: a node on a free list is a free block holding a valid `Node`.
                node = unsafe { (*node).next };
            }
        }
    }
    /// Test support: calls `f(base, limit)` for every managed region (blocks lie in
    /// `base..limit`).
    #[doc(hidden)]
    pub fn for_each_region(&self, f: &mut dyn FnMut(usize, usize)) {
        for r in self.regions.iter().take(self.count) {
            f(r.0.base, r.0.limit);
        }
    }
}

/// Lock statistics of one core for [`Heap`] (feature `heap-stats`). Times are in the ticks
/// of the clock passed to [`Heap::set_stats_hooks`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Lock acquisitions.
    pub acquires: u64,
    /// Acquisitions that found the lock held or waited for (tickets ahead at arrival).
    pub contended: u64,
    /// Tickets ahead at arrival, summed over acquisitions.
    pub spins: u64,
    /// Ticks spent waiting for the lock.
    pub wait_ticks: u64,
    /// Ticks spent holding the lock.
    pub hold_ticks: u64,
}

/// Cores tracked by the heap statistics. Higher core ids share the last slot.
pub const HEAP_STATS_CORES: usize = 64;

/// Core id and clock used by the heap statistics.
#[cfg(feature = "heap-stats")]
#[derive(Clone, Copy)]
struct StatsHooks {
    core: fn() -> usize,
    now: fn() -> u64,
}

/// Hooks that tell the [`Heap`] which core is calling. Install them once with
/// [`Heap::set_core_hooks`] on the boot core, before any other core allocates.
#[derive(Clone, Copy, Debug)]
pub struct CoreHooks {
    /// Dense id of the calling core once it is online, `None` before (and for cores
    /// without a cache). Must never return `Some` for a core that another core also uses.
    pub online_core: fn() -> Option<usize>,
    /// True while the calling core runs an interrupt handler. Read only with debug assertions
    /// or the `heap-checks` feature.
    pub in_irq: fn() -> bool,
    /// Reports an invariant failure and halts the core. Never returns, never allocates.
    pub fatal: fn(&'static str) -> !,
}

/// Ticket-locked [`PageAllocator`] usable as the `#[global_allocator]`.
///
/// The lock serves cores in arrival order ([`ticket::TicketLock`]). It does not mask interrupts. Do not allocate from an interrupt
/// handler that can preempt an allocation on the same core.
///
/// Once [`Heap::set_core_hooks`] is called, an online core serves allocations and frees of
/// the cached orders (`0..CACHED_ORDERS`) from its own [`CorePcp`] and takes the buddy lock
/// only to refill or drain in batches. A cached block looks allocated to the buddy, so
/// buddies merge again only after the block is drained. Everything else (larger orders,
/// cores that are not online, cores with an id of `CACHE_CORES` or more, and any call
/// before the hooks are installed) goes straight to the buddy. No code path holds a cache
/// lock and the buddy lock at the same time.
///
/// With the `heap-stats` feature and [`Heap::set_stats_hooks`] called, every acquisition
/// records per-core [`HeapStats`]. They are written while the lock is held, so they add no
/// contention of their own.
#[derive(Debug)]
pub struct Heap {
    lock: TicketLock,
    inner: UnsafeCell<PageAllocator>,
    /// Written once by `set_core_hooks` on the boot core before other cores allocate.
    core_hooks: UnsafeCell<Option<CoreHooks>>,
    caches: [CorePcp; CACHE_CORES],
    /// `small-classes`: the shared pool of pieces for cores without a cache (hooks absent,
    /// core not online, id at `CACHE_CORES` or more). See [`Heap::small_alloc_orphan`].
    #[cfg(feature = "small-classes")]
    orphan: CorePcp,
    /// One past the highest cache index that has been used. Bounds the drain loop.
    cores_used: AtomicUsize,
    /// Held by the core that runs the drain of the failure path. Others wait for it.
    drain_lock: AtomicBool,
    /// Number of drains of the failure path that have started (wraps).
    drains_started: AtomicUsize,
    /// `heap-checks`: lowest managed block address and one past the highest, over all
    /// regions. Written by `init`, read without the buddy lock by the link checks.
    #[cfg(feature = "heap-checks")]
    span: (AtomicUsize, AtomicUsize),
    #[cfg(feature = "heap-stats")]
    hooks: UnsafeCell<Option<StatsHooks>>,
    #[cfg(feature = "heap-stats")]
    stats: UnsafeCell<[HeapStats; HEAP_STATS_CORES]>,
    #[cfg(feature = "heap-stats")]
    profiles: [profile::AllocProfile; HEAP_STATS_CORES],
    /// Remote frees per freeing core (owner tags name another core).
    #[cfg(feature = "heap-stats")]
    remote_frees: [AtomicU64; HEAP_STATS_CORES],
}
#[cfg(feature = "heap-stats")]
impl core::fmt::Debug for StatsHooks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("StatsHooks")
    }
}

// SAFETY: all access to `inner` goes through the ticket lock.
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
        Self {
            lock: TicketLock::new(),
            inner: UnsafeCell::new(PageAllocator::new()),
            core_hooks: UnsafeCell::new(None),
            // The heap is a static, so this array is built at compile time, not on a stack.
            #[allow(clippy::large_stack_arrays)]
            caches: [const { CorePcp::new() }; CACHE_CORES],
            #[cfg(feature = "small-classes")]
            orphan: CorePcp::new(),
            cores_used: AtomicUsize::new(0),
            drain_lock: AtomicBool::new(false),
            drains_started: AtomicUsize::new(0),
            #[cfg(feature = "heap-checks")]
            span: (AtomicUsize::new(0), AtomicUsize::new(0)),
            #[cfg(feature = "heap-stats")]
            hooks: UnsafeCell::new(None),
            #[cfg(feature = "heap-stats")]
            stats: UnsafeCell::new(
                [HeapStats { acquires: 0, contended: 0, spins: 0, wait_ticks: 0, hold_ticks: 0 }; HEAP_STATS_CORES],
            ),
            #[cfg(feature = "heap-stats")]
            profiles: [const { profile::AllocProfile::new() }; HEAP_STATS_CORES],
            #[cfg(feature = "heap-stats")]
            remote_frees: [const { AtomicU64::new(0) }; HEAP_STATS_CORES],
        }
    }

    /// Takes a ticket and spins until it is served. `ahead` counts the tickets waiting or
    /// holding at arrival.
    fn lock(&self) -> Ticket {
        self.lock.lock()
    }
    #[cfg(not(feature = "heap-stats"))]
    fn with<R>(&self, f: impl FnOnce(&mut PageAllocator) -> R) -> R {
        let ticket = self.lock();
        // SAFETY: the lock gives exclusive access.
        let r = f(unsafe { &mut *self.inner.get() });
        self.lock.unlock(ticket);
        r
    }

    #[cfg(feature = "heap-stats")]
    fn with<R>(&self, f: impl FnOnce(&mut PageAllocator) -> R) -> R {
        // SAFETY: `hooks` is written once by `set_stats_hooks` before other cores allocate.
        let hooks = unsafe { *self.hooks.get() };
        let t0 = hooks.map_or(0, |h| (h.now)());
        let ticket = self.lock();
        let spins = u64::from(ticket.ahead);
        let t1 = hooks.map_or(0, |h| (h.now)());
        // SAFETY: the lock gives exclusive access.
        let r = f(unsafe { &mut *self.inner.get() });
        if let Some(h) = hooks {
            let t2 = (h.now)();
            // SAFETY: the lock is still held, so this core has exclusive access to the table.
            let s = unsafe { &mut (*self.stats.get())[(h.core)().min(HEAP_STATS_CORES - 1)] };
            s.acquires += 1;
            s.contended += u64::from(spins != 0);
            s.spins += spins;
            s.wait_ticks += t1.saturating_sub(t0);
            s.hold_ticks += t2.saturating_sub(t1);
        }
        self.lock.unlock(ticket);
        r
    }

    /// Enables the per-core lock statistics with a core id and a clock (feature `heap-stats`;
    /// does nothing without it). Call once on the boot core before any other core allocates.
    #[allow(unused_variables, clippy::unused_self)]
    pub fn set_stats_hooks(&self, core: fn() -> usize, now: fn() -> u64) {
        #[cfg(feature = "heap-stats")]
        {
            let ticket = self.lock();
            // SAFETY: the lock is held, and no other core allocates yet.
            unsafe { *self.hooks.get() = Some(StatsHooks { core, now }) };
            self.lock.unlock(ticket);
        }
    }

    /// Lock statistics of `core`. All zero without the `heap-stats` feature.
    #[must_use]
    #[allow(unused_variables, clippy::unused_self)]
    pub fn core_stats(&self, core: usize) -> HeapStats {
        #[cfg(feature = "heap-stats")]
        {
            let ticket = self.lock();
            // SAFETY: the lock gives exclusive access to the table.
            let s = unsafe { (*self.stats.get())[core.min(HEAP_STATS_CORES - 1)] };
            self.lock.unlock(ticket);
            s
        }
        #[cfg(not(feature = "heap-stats"))]
        HeapStats::default()
    }

    /// Allocation profile of `core` (counts by block order and small size). All zero without
    /// the `heap-stats` feature. Cores above [`HEAP_STATS_CORES`] share the last slot.
    #[must_use]
    #[allow(unused_variables, clippy::unused_self)]
    pub fn profile(&self, core: usize) -> profile::ProfileSnapshot {
        #[cfg(feature = "heap-stats")]
        return self.profiles[core.min(HEAP_STATS_CORES - 1)].snapshot();
        #[cfg(not(feature = "heap-stats"))]
        profile::ProfileSnapshot::default()
    }

    /// Frees on `core` of cached-order blocks whose page was last refilled by another core
    /// (feature `heap-stats`; approximate, see the owner tags). Zero without the feature.
    /// Cores above [`HEAP_STATS_CORES`] share the last slot.
    #[must_use]
    #[allow(unused_variables, clippy::unused_self)]
    pub fn remote_frees(&self, core: usize) -> u64 {
        #[cfg(feature = "heap-stats")]
        return self.remote_frees[core.min(HEAP_STATS_CORES - 1)].load(Ordering::Relaxed);
        #[cfg(not(feature = "heap-stats"))]
        0
    }

    /// Snapshot of the cache counters of `core`. `remote_frees` and the tick totals are zero
    /// without `heap-stats`. A core without a cache reads as all zero. Counters are read with
    /// relaxed loads, so a snapshot of a running core is approximate.
    #[must_use]
    pub fn cache_stats(&self, core: usize) -> CacheStats {
        let Some(c) = self.caches.get(core) else { return CacheStats::default() };
        let r = |a: &core::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let k = &c.counters;
        CacheStats {
            hits: r(&k.hits),
            misses: r(&k.misses),
            cached_frees: r(&k.cached_frees),
            refills: r(&k.refills),
            drains: r(&k.drains),
            drain_all_blocks: r(&k.drain_all_blocks),
            direct_allocs: r(&k.direct_allocs),
            direct_frees: r(&k.direct_frees),
            remote_frees: self.remote_frees(core),
            refill_ticks: r(&k.refill_ticks),
            drain_ticks: r(&k.drain_ticks),
            cached_bytes: c.cached_bytes(),
            pooled_bytes: c.pooled_bytes(),
        }
    }
    /// Current tick from the stats clock, or 0 before the hooks are set.
    #[cfg(feature = "heap-stats")]
    fn ticks(&self) -> u64 {
        // SAFETY: `hooks` is written once by `set_stats_hooks` before other cores allocate.
        unsafe { *self.hooks.get() }.map_or(0, |h| (h.now)())
    }
    /// Tags the pages of a refill chunk of `len` bytes with `core`.
    #[cfg(feature = "heap-stats")]
    fn tag_chunk(&self, core: usize, chunk: NonNull<u8>, len: usize) {
        let tag = u8::try_from(core).unwrap_or(UNTAGGED - 1).min(UNTAGGED - 1);
        let first = chunk.as_ptr() as usize;
        let mut a = first;
        while a < first + len {
            // SAFETY: the region table is fixed after `init`.
            if let Some(t) = unsafe { PageAllocator::tag_slot(self.inner.get(), a) } {
                // SAFETY: `t` is a byte of a region's tag table.
                unsafe { (*t).store(tag, Ordering::Relaxed) };
            }
            a = (a & !(TAG_PAGE - 1)) + TAG_PAGE;
        }
    }

    /// Counts a remote free when the page of `p` is tagged with a core other than `core`.
    #[cfg(feature = "heap-stats")]
    fn note_remote_free(&self, core: usize, p: NonNull<u8>) {
        // SAFETY: the region table is fixed after `init`.
        let Some(t) = (unsafe { PageAllocator::tag_slot(self.inner.get(), p.as_ptr() as usize) }) else { return };
        // SAFETY: `t` is a byte of a region's tag table.
        let tag = unsafe { (*t).load(Ordering::Relaxed) };
        if tag != UNTAGGED && usize::from(tag) != core {
            let c = &self.remote_frees[core.min(HEAP_STATS_CORES - 1)];
            c.store(c.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
        }
    }

    /// Profile slot of the calling core, once the stats hooks are set.
    #[cfg(feature = "heap-stats")]
    fn profile_slot(&self) -> Option<&profile::AllocProfile> {
        // SAFETY: `hooks` is written once by `set_stats_hooks` before other cores allocate.
        let hooks = unsafe { *self.hooks.get() }?;
        Some(&self.profiles[(hooks.core)().min(HEAP_STATS_CORES - 1)])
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
        let r = self.with(|a| unsafe { a.add_regions(regions) });
        #[cfg(feature = "heap-checks")]
        self.with(|a| {
            let managed = a.regions.iter().take(a.count).map(|r| r.0);
            let lo = managed.clone().map(|r| r.base).min().unwrap_or(0);
            let hi = managed.map(|r| r.limit).max().unwrap_or(0);
            self.span.0.store(lo, Ordering::Relaxed);
            self.span.1.store(hi, Ordering::Relaxed);
        });
        r
    }

    /// Allocates `count` contiguous pages, for `mmap` and `brk`.
    /// A failed attempt drains every core cache and retries once.
    pub fn alloc_pages(&self, count: usize) -> Option<NonNull<u8>> {
        self.alloc_direct(count.checked_mul(PAGE_SIZE)?, PAGE_SIZE)
    }

    /// Frees pages from [`Self::alloc_pages`].
    ///
    /// # Safety
    /// See [`PageAllocator::free_pages`].
    pub unsafe fn free_pages(&self, ptr: NonNull<u8>, count: usize) {
        // SAFETY: forwarded from the caller's contract.
        self.with(|a| unsafe { a.free_pages(ptr, count) });
    }

    /// Bytes currently free: the buddy's free bytes plus the bytes held in core caches and
    /// small-class pools.
    /// Approximate while other cores run (their counters are read without a lock).
    #[must_use]
    pub fn free_bytes(&self) -> usize {
        self.with(|a| a.free_bytes()).wrapping_add(self.cached_bytes()).wrapping_add(self.pooled_bytes())
    }
    /// Buddy memory use in one lock hold: `(managed, in use, peak in use)` in bytes. "In use"
    /// counts every block the buddy handed out, including blocks now held in core caches and
    /// small-class pools. The peak is the high-water mark since `init`.
    #[must_use]
    pub fn buddy_usage(&self) -> (usize, usize, usize) {
        self.with(|a| {
            let m = a.managed_bytes();
            (m, m.saturating_sub(a.free_bytes()), m.saturating_sub(a.min_free_bytes()))
        })
    }
    /// Bytes held in the small-class pools (16 B and 32 B pieces), summed over every core
    /// that has used a cache. Counted apart from [`Self::cached_bytes`]. Always 0 without
    /// the `small-classes` feature.
    #[must_use]
    pub fn pooled_bytes(&self) -> usize {
        let hi = self.cores_used.load(Ordering::Relaxed).min(CACHE_CORES);
        let n = self.caches.iter().take(hi).fold(0usize, |n, c| n.wrapping_add(c.pooled_bytes()));
        #[cfg(feature = "small-classes")]
        let n = n.wrapping_add(self.orphan.pooled_bytes());
        n
    }

    /// Bytes held in the core caches, summed over every core that has used a cache.
    #[must_use]
    pub fn cached_bytes(&self) -> usize {
        let hi = self.cores_used.load(Ordering::Relaxed).min(CACHE_CORES);
        self.caches.iter().take(hi).fold(0usize, |n, c| n.wrapping_add(c.cached_bytes()))
    }

    /// Test support: the buddy's free blocks as `(addr, order)`. Blocks held in core caches
    /// or small-class pools are not listed. Takes the buddy lock.
    #[doc(hidden)]
    pub fn for_each_free_block(&self, f: &mut dyn FnMut(usize, usize)) {
        self.with(|a| a.for_each_free_block(f));
    }
    /// Test support: the managed regions as `(base, limit)`. Takes the buddy lock.
    #[doc(hidden)]
    pub fn for_each_region(&self, f: &mut dyn FnMut(usize, usize)) {
        self.with(|a| a.for_each_region(f));
    }
    /// Installs the core hooks. Call once on the boot core, after [`Self::init`], before any
    /// other core allocates. Until then every allocation goes straight to the buddy.
    pub fn set_core_hooks(&self, hooks: CoreHooks) {
        // SAFETY: called once before other cores allocate, so nothing reads it concurrently.
        unsafe { *self.core_hooks.get() = Some(hooks) };
    }

    fn core_hooks(&self) -> Option<CoreHooks> {
        // SAFETY: written once by `set_core_hooks` before other cores allocate.
        unsafe { *self.core_hooks.get() }
    }

    /// Cache index of the calling core: hooks installed, the core is online, and its id is
    /// below `CACHE_CORES`. Records the high-water mark of used caches.
    fn cache_core(&self) -> Option<usize> {
        let core = (self.core_hooks()?.online_core)()?;
        if core >= CACHE_CORES {
            return None;
        }
        if core >= self.cores_used.load(Ordering::Relaxed) {
            self.cores_used.fetch_max(core.wrapping_add(1), Ordering::Relaxed);
        }
        Some(core)
    }

    /// True while `core` is inside a Heap operation. The kernel panic hook halts if it is,
    /// before the panic machinery allocates its payload. Covers the operations of cores
    /// with a cache; `alloc_pages`, `free_pages` and DMA calls are not tracked.
    #[must_use]
    pub fn in_allocator(&self, core: usize) -> bool {
        self.caches.get(core).is_some_and(|c| c.in_alloc.load(Ordering::Relaxed) != 0)
    }

    /// Marks the start of a Heap operation on `core`. With debug assertions or `heap-checks`,
    /// calls `fatal` if the core runs an interrupt handler or re-enters the allocator.
    #[inline]
    fn enter(&self, core: usize) {
        let Some(c) = self.caches.get(core) else { return };
        let depth = c.enter_depth();
        #[cfg(any(debug_assertions, feature = "heap-checks"))]
        if let Some(h) = self.core_hooks() {
            if (h.in_irq)() {
                (h.fatal)("heap: cache path inside irq_entry");
            }
            if depth > 1 {
                (h.fatal)("heap: reentered allocator");
            }
        }
        #[cfg(not(any(debug_assertions, feature = "heap-checks")))]
        let _ = depth;
    }

    /// Marks the end of a Heap operation on `core`.
    #[inline]
    fn exit(&self, core: usize) {
        if let Some(c) = self.caches.get(core) {
            c.exit_depth();
        }
    }

    /// `heap-checks`: a cached block must be aligned to its size and lie inside the span of
    /// the managed regions. Checked before the block's own link is read, so a corrupted
    /// link is caught when it becomes a list head, before it is dereferenced.
    #[cfg(feature = "heap-checks")]
    fn link_ok(&self, p: NonNull<u8>, k: usize) -> bool {
        let addr = p.as_ptr().addr();
        addr % cache::block_size(k) == 0
            && addr >= self.span.0.load(Ordering::Relaxed)
            && addr < self.span.1.load(Ordering::Relaxed)
    }

    /// Reports an invariant failure through the `fatal` hook. Only reachable from the cache
    /// path, which exists only once the hooks are installed.
    #[cold]
    fn fatal(&self, msg: &'static str) -> ! {
        match self.core_hooks() {
            Some(h) => (h.fatal)(msg),
            None => loop {
                core::hint::spin_loop();
            },
        }
    }

    /// Buddy allocation with the failure path: if the buddy has no block, drain every core
    /// cache and retry once. Holds no cache lock and no buddy lock between the steps, so
    /// the caller must hold neither. Used by `alloc_pages`, the DMA allocator, uncached
    /// orders, cores without a cache and failed refills.
    fn alloc_direct(&self, size: usize, align: usize) -> Option<NonNull<u8>> {
        if let Some(p) = self.with(|a| a.alloc(size, align)) {
            return Some(p);
        }
        // A request the buddy can never serve (bad alignment, too large) gains nothing from
        // a drain.
        if !align.is_power_of_two() || PageAllocator::order_for(size, align).is_none() {
            return None;
        }
        // Read after the failure: a drain that started later has seen every block cached
        // at its start, which includes every block cached at our failure.
        let seen = self.drains_started.load(Ordering::Acquire);
        loop {
            if !self.drain_lock.swap(true, Ordering::Acquire) {
                self.drains_started.fetch_add(1, Ordering::Release);
                self.drain_all();
                self.drain_lock.store(false, Ordering::Release);
                break;
            }
            // Wait for the drain in progress instead of starting a second one.
            while self.drain_lock.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
            // A drain that started after our failure covers our blocks. One that was
            // already running may have missed blocks cached later: drain again.
            if self.drains_started.load(Ordering::Acquire) != seen {
                break;
            }
        }
        self.with(|a| a.alloc(size, align))
    }

    /// Returns every cached block to the buddy and reports how many blocks went back.
    ///
    /// Each cache is locked with a bounded spin ([`DRAIN_SPIN_LIMIT`]) and skipped if the lock
    /// is not taken. The lists are detached under the cache lock, which is released before
    /// the buddy lock is taken, once per cache. The caller must hold neither lock, so it
    /// may be the owner of the cache it drains.
    pub fn drain_all(&self) -> usize {
        let hi = self.cores_used.load(Ordering::Relaxed).min(CACHE_CORES);
        let mut n = 0usize;
        // Pieces left over in the core pools after their own Regroup. They are collected in
        // these local pools (no lock needed) and regrouped together in the orphan pool, so a
        // group split across cores is recovered. At most one cache lock is held at a time.
        #[cfg(feature = "small-classes")]
        let mut loose = [small::SmallPool::new(), small::SmallPool::new()];
        for c in self.caches.iter().take(hi) {
            if !c.lock.try_lock_bounded(DRAIN_SPIN_LIMIT) {
                continue;
            }
            // Small classes: Regroup first, so the returned blocks leave with the lists.
            #[cfg(feature = "small-classes")]
            for (class, acc) in [SmallClass::C16, SmallClass::C32].into_iter().zip(loose.iter_mut()) {
                // SAFETY: the cache lock is held.
                unsafe {
                    c.small_regroup(class);
                    c.small_take_all(class, acc);
                }
            }
            // SAFETY: the cache lock is held.
            let chains = unsafe { c.detach_all() };
            let blocks = chains.iter().fold(0u64, |t, ch| t.wrapping_add(u64::from(ch.len())));
            // Written under the cache lock, so writers are serialized.
            CacheCounters::bump(&c.counters.drain_all_blocks, blocks);
            c.lock.unlock();
            if blocks != 0 {
                self.free_chains(chains);
                n = n.wrapping_add(usize::try_from(blocks).unwrap_or(usize::MAX));
            }
        }
        #[cfg(feature = "small-classes")]
        {
            n = n.wrapping_add(self.drain_orphan(&mut loose));
        }
        n
    }
    /// Moves the `loose` pieces into the orphan pool, regroups it and returns every complete
    /// block to the buddy. Pieces that do not complete a group stay in the orphan pool.
    /// Returns the number of blocks returned. The orphan lock is released before the buddy
    /// lock is taken.
    #[cfg(feature = "small-classes")]
    fn drain_orphan(&self, loose: &mut [small::SmallPool; 2]) -> usize {
        let o = &self.orphan;
        o.lock.lock();
        for (class, acc) in [SmallClass::C16, SmallClass::C32].into_iter().zip(loose.iter_mut()) {
            // SAFETY: the orphan lock is held; the loose pieces are free and unlisted.
            unsafe {
                while let Some(piece) = acc.pop() {
                    let _ = o.small_push(class, piece);
                }
                o.small_regroup(class);
            }
        }
        // SAFETY: the orphan lock is held.
        let chains = unsafe { o.detach_all() };
        let blocks = chains.iter().fold(0u64, |t, ch| t.wrapping_add(u64::from(ch.len())));
        o.lock.unlock();
        if blocks != 0 {
            self.free_chains(chains);
        }
        usize::try_from(blocks).unwrap_or(usize::MAX)
    }
    /// Takes the largest chunk the buddy has, up to `low` blocks of order `k`, halving on
    /// failure down to one block. Returns the chunk and `s` with `2^s` blocks in it.
    fn refill_chunk(&self, k: usize) -> Option<(NonNull<u8>, usize)> {
        let want = PARAMS.get(k)?.low.ilog2() as usize;
        self.with(|a| {
            (0..=want).rev().find_map(|s| a.alloc_order(k.wrapping_add(s)).map(|p| (p, s)))
        })
    }

    /// Returns a detached chain of blocks of order `k` to the buddy under one lock hold.
    fn free_chain(&self, chain: Chain, k: usize) {
        self.with(|a| self.free_chain_locked(a, chain, k));
    }

    /// Returns one chain per cached order to the buddy under one lock hold.
    fn free_chains(&self, chains: [Chain; CACHED_ORDERS]) {
        self.with(|a| {
            for (k, chain) in chains.into_iter().enumerate() {
                self.free_chain_locked(a, chain, k);
            }
        });
    }

    /// Frees the blocks of `chain` (order `k`) into `a`, which the caller has locked.
    #[cfg_attr(not(feature = "heap-checks"), allow(clippy::unused_self))]
    fn free_chain_locked(&self, a: &mut PageAllocator, mut chain: Chain, k: usize) {
        // Each link is read before its block is handed to `free_order`.
        while let Some(p) = chain.head() {
            #[cfg(feature = "heap-checks")]
            if !self.link_ok(p, k) {
                self.fatal("heap: corrupted cache link");
            }
            // SAFETY: the chain's blocks are free blocks of order `k` owned by the caller;
            // the head was just validated.
            unsafe { chain.pop_front() };
            // SAFETY: the block came from the buddy with this order and is freed once.
            unsafe { a.free_order(p, k) };
        }
    }

    /// Cached allocation of order `k` on `core`: hit, or refill and then serve.
    fn cache_alloc(&self, core: usize, k: usize, size: usize, align: usize) -> Option<NonNull<u8>> {
        let c = self.caches.get(core)?;
        c.lock.lock();
        #[cfg(feature = "heap-checks")]
        // SAFETY: the cache lock is held.
        let popped = unsafe { c.pop_checked(k, |p| self.link_ok(p, k)) };
        #[cfg(not(feature = "heap-checks"))]
        // SAFETY: the cache lock is held.
        let popped = Ok::<_, NonNull<u8>>(unsafe { c.pop(k) });
        c.lock.unlock();
        let Ok(hit) = popped else { self.fatal("heap: corrupted cache link") };
        if let Some(p) = hit {
            CacheCounters::bump(&c.counters.hits, 1);
            return Some(p);
        }
        CacheCounters::bump(&c.counters.misses, 1);
        #[cfg(feature = "heap-stats")]
        let t0 = self.ticks();

        // No lock is held while the buddy is used, and the chunk is split outside it.
        let Some((chunk, s)) = self.refill_chunk(k) else {
            CacheCounters::bump(&c.counters.direct_allocs, 1);
            return self.alloc_direct(size, align);
        };
        // SAFETY: the chunk is `2^s` free blocks of order `k`, owned by this core until pushed.
        let Some((first, rest)) = (unsafe { split_chunk(chunk, s, k) }) else {
            self.fatal("heap: refill chunk too large");
        };
        #[cfg(feature = "heap-stats")]
        self.tag_chunk(core, chunk, GRANULE << k.wrapping_add(s));
        c.lock.lock();
        // SAFETY: the cache lock is held; the blocks belong to no other list.
        let ok = unsafe { c.push_chain(k, rest) };
        c.lock.unlock();
        if !ok {
            self.fatal("heap: refill into an uncached order");
        }
        CacheCounters::bump(&c.counters.refills, 1);
        #[cfg(feature = "heap-stats")]
        CacheCounters::bump(&c.counters.refill_ticks, self.ticks().wrapping_sub(t0));
        Some(first)
    }

    /// Small-class allocation on `core`: pop a piece, or take an order-0 block through the
    /// order-0 cache path, carve it and pop. No lock is held across the order-0 path.
    #[cfg(feature = "small-classes")]
    fn small_alloc(&self, core: usize, class: SmallClass) -> Option<NonNull<u8>> {
        let c = self.caches.get(core)?;
        c.lock.lock();
        // SAFETY: the cache lock is held.
        let hit = unsafe { c.small_pop(class) };
        c.lock.unlock();
        if hit.is_some() {
            return hit;
        }
        let block = self.cache_alloc(core, 0, GRANULE, GRANULE)?;
        c.lock.lock();
        // SAFETY: the cache lock is held; the block is free and belongs to no list.
        let piece = unsafe { c.small_carve_pop(block, class) };
        c.lock.unlock();
        piece
    }
    /// Small-class free on `core`. Above the pool cap, runs Regroup, which returns complete
    /// groups to the order-0 list; that list drains above `high` like any other free, after
    /// the cache lock is released.
    #[cfg(feature = "small-classes")]
    fn small_free(&self, core: usize, class: SmallClass, p: NonNull<u8>) {
        if let Some(c) = self.caches.get(core) {
            self.small_free_in(c, false, class, p);
        }
    }
    /// Small-class allocation for a core without a cache.
    ///
    /// A layout of at most 32 bytes is always served as a piece carved from an order-0
    /// block, on every core. The free side cannot tell from the layout whether a block was
    /// carved, so a small layout must never be a whole block (freeing it as a piece would
    /// leak the other 48 bytes) and a piece must never reach the buddy as a block (its
    /// siblings may be live). Cores without a cache use the shared orphan pool, under its
    /// own lock. The order-0 block comes straight from the buddy, with no lock held.
    #[cfg(feature = "small-classes")]
    fn small_alloc_orphan(&self, class: SmallClass) -> Option<NonNull<u8>> {
        let c = &self.orphan;
        c.lock.lock();
        // SAFETY: the orphan lock is held.
        let hit = unsafe { c.small_pop(class) };
        c.lock.unlock();
        if hit.is_some() {
            return hit;
        }
        let block = self.alloc_direct(GRANULE, GRANULE)?;
        c.lock.lock();
        // SAFETY: the orphan lock is held; the block is free and belongs to no list.
        let piece = unsafe { c.small_carve_pop(block, class) };
        c.lock.unlock();
        piece
    }
    /// Small-class free into the pool of `c`: the cache of a core, or (`orphan`) the shared
    /// orphan pool. Any core may free any piece into the orphan pool, whichever core
    /// allocated it. Complete groups found by Regroup go to the order-0 list of `c`. A core
    /// cache drains that list above `high`. The orphan pool never serves order-0 blocks,
    /// so it hands every regrouped block to the buddy.
    #[cfg(feature = "small-classes")]
    fn small_free_in(&self, c: &CorePcp, orphan: bool, class: SmallClass, p: NonNull<u8>) {
        let Some(params) = PARAMS.first() else { return };
        c.lock.lock();
        // SAFETY: the cache lock is held; `p` is a free piece of `class` owned by the caller.
        let regroup = unsafe { c.small_push(class, p) };
        let mut chain = Chain::EMPTY;
        // SAFETY: the cache lock is held.
        if regroup && unsafe { c.small_regroup(class) } != 0 {
            // SAFETY: the cache lock is held.
            let count = unsafe { c.count(0) };
            if orphan {
                // SAFETY: the cache lock is held.
                chain = unsafe { c.detach(0, count) };
            } else if count > u32::from(params.high) {
                // SAFETY: the cache lock is held.
                chain = unsafe { c.detach(0, count.saturating_sub(u32::from(params.low))) };
            }
        }
        c.lock.unlock();
        if !chain.is_empty() {
            // The buddy lock is taken only after the cache lock is released.
            self.free_chain(chain, 0);
            CacheCounters::bump(&c.counters.drains, 1);
        }
    }
    /// Cached free of a block of order `k` on `core`, draining above `high`.
    fn cache_free(&self, core: usize, k: usize, p: NonNull<u8>) {
        let (Some(c), Some(params)) = (self.caches.get(core), PARAMS.get(k)) else {
            self.fatal("heap: free into an uncached order");
        };
        #[cfg(feature = "heap-stats")]
        self.note_remote_free(core, p);
        c.lock.lock();
        // SAFETY: the cache lock is held; `p` is a free block of order `k` owned by the caller.
        let pushed = unsafe { c.push(k, p) };
        // SAFETY: the cache lock is held.
        let count = unsafe { c.count(k) };
        let over = count > u32::from(params.high);
        let chain = if over {
            // SAFETY: the cache lock is held.
            unsafe { c.detach(k, count.saturating_sub(u32::from(params.low))) }
        } else {
            Chain::EMPTY
        };
        c.lock.unlock();
        if !pushed {
            self.fatal("heap: free into an uncached order");
        }
        CacheCounters::bump(&c.counters.cached_frees, 1);
        if !chain.is_empty() {
            // The buddy lock is taken only after the cache lock is released.
            #[cfg(feature = "heap-stats")]
            let t0 = self.ticks();
            self.free_chain(chain, k);
            CacheCounters::bump(&c.counters.drains, 1);
            #[cfg(feature = "heap-stats")]
            CacheCounters::bump(&c.counters.drain_ticks, self.ticks().wrapping_sub(t0));
        }
    }
}

// SAFETY: blocks come from a locked buddy allocator or a per-core cache of blocks taken from
// it, never overlap while live, and are aligned to at least `layout.align()`.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let (size, align) = (layout.size(), layout.align());
        let order = PageAllocator::order_for(size, align);
        #[cfg(feature = "heap-stats")]
        if let Some(p) = self.profile_slot() {
            p.record_alloc(size, order);
        }
        let core = self.cache_core();
        if let Some(core) = core {
            self.enter(core);
        }
        #[cfg(feature = "small-classes")]
        let small = SmallClass::for_layout(size, align);
        let block = match (core, order) {
            #[cfg(feature = "small-classes")]
            _ if small.is_some() => small.and_then(|class| match core {
                Some(core) => self.small_alloc(core, class),
                None => self.small_alloc_orphan(class),
            }),
            (Some(core), Some(k)) if k < CACHED_ORDERS => self.cache_alloc(core, k, size, align),
            _ => {
                if let Some(c) = core.and_then(|i| self.caches.get(i)) {
                    CacheCounters::bump(&c.counters.direct_allocs, 1);
                }
                self.alloc_direct(size, align)
            }
        };
        if let Some(core) = core {
            self.exit(core);
        }
        block.map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let Some(nn) = NonNull::new(p) else { return };
        let (size, align) = (layout.size(), layout.align());
        let order = PageAllocator::order_for(size, align);
        #[cfg(feature = "heap-stats")]
        if let Some(pr) = self.profile_slot() {
            pr.record_free(order);
        }
        let core = self.cache_core();
        if let Some(core) = core {
            self.enter(core);
        }
        #[cfg(feature = "small-classes")]
        let small = SmallClass::for_layout(size, align);
        match (core, order) {
            // Never to the buddy as a block: the piece may share its order-0 block.
            #[cfg(feature = "small-classes")]
            _ if small.is_some() => {
                if let Some(class) = small {
                    match core {
                        Some(core) => self.small_free(core, class, nn),
                        None => self.small_free_in(&self.orphan, true, class, nn),
                    }
                }
            }
            (Some(core), Some(k)) if k < CACHED_ORDERS => self.cache_free(core, k, nn),
            _ => {
                if let Some(c) = core.and_then(|i| self.caches.get(i)) {
                    CacheCounters::bump(&c.counters.direct_frees, 1);
                }
                // SAFETY: `GlobalAlloc` guarantees `p` came from `alloc` with `layout`.
                self.with(|a| unsafe { a.free(nn, size, align) });
            }
        }
        if let Some(core) = core {
            self.exit(core);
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
        let virt = self.heap.alloc_direct(len, align)?;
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
        assert_eq!(a.min_free_bytes(), initial);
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

    #[allow(clippy::undocumented_unsafe_blocks)] // single-threaded tests over a private arena
    mod core_cache {
        use super::*;
        use core::cell::Cell;

        std::thread_local! {
            static CORE: Cell<Option<usize>> = const { Cell::new(None) };
        }
        fn online() -> Option<usize> {
            CORE.with(Cell::get)
        }
        std::thread_local! {
            static IRQ: Cell<bool> = const { Cell::new(false) };
        }
        fn no_irq() -> bool {
            false
        }
        fn irq_flag() -> bool {
            IRQ.with(Cell::get)
        }
        /// The panic message of `f`, or `None` if it returned.
        fn panic_msg(f: impl FnOnce()) -> Option<std::string::String> {
            let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).err()?;
            err.downcast_ref::<std::string::String>().cloned()
        }
        fn fatal(msg: &'static str) -> ! {
            panic!("{msg}")
        }
        fn set_core(c: Option<usize>) {
            CORE.with(|x| x.set(c));
        }
        const HOOKS: CoreHooks = CoreHooks { online_core: online, in_irq: no_irq, fatal };

        fn heap_over(arena: &Arena) -> Heap {
            let heap = Heap::new();
            // SAFETY: the arena is exclusively ours.
            unsafe { heap.init(&[arena.region(0, 1 << 20)]).unwrap() };
            set_core(None);
            heap
        }
        fn buddy_free(h: &Heap) -> usize {
            h.with(|a| a.free_bytes())
        }
        fn l(size: usize, align: usize) -> Layout {
            Layout::from_size_align(size, align).unwrap()
        }
        fn load(c: &core::sync::atomic::AtomicU64) -> u64 {
            c.load(Ordering::Relaxed)
        }

        #[test]
        fn miss_refills_low_blocks_then_hits_without_the_buddy_lock() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            let initial = heap.free_bytes();
            heap.set_core_hooks(HOOKS);
            set_core(Some(2));
            let lay = l(48, 8);
            // SAFETY: valid layouts, freed with the same layout.
            let p = unsafe { heap.alloc(lay) };
            assert!(!p.is_null());
            let c = &heap.caches[2];
            assert_eq!((load(&c.counters.misses), load(&c.counters.refills)), (1, 1));
            // One 4 KiB chunk left the buddy: 64 blocks, one handed out, 63 cached.
            assert_eq!(heap.cached_bytes(), 63 * GRANULE);
            assert_eq!(buddy_free(&heap), initial - PAGE_SIZE);
            assert_eq!(heap.cores_used.load(Ordering::Relaxed), 3);
            let before = buddy_free(&heap);
            let q = unsafe { heap.alloc(lay) };
            // Ascending order from the chunk.
            assert_eq!(q as usize, p as usize + GRANULE);
            assert_eq!(load(&c.counters.hits), 1);
            assert_eq!(buddy_free(&heap), before);
            // Frees stay in the cache, no buddy change.
            unsafe {
                heap.dealloc(q, lay);
                heap.dealloc(p, lay);
            }
            assert_eq!(load(&c.counters.cached_frees), 2);
            assert_eq!(buddy_free(&heap), before);
            assert_eq!(heap.free_bytes(), initial);
        }

        #[test]
        fn drain_all_returns_every_cached_block_to_the_buddy() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            let managed = heap.with(|a| a.managed_bytes());
            heap.set_core_hooks(HOOKS);
            let lay = l(64, 64);
            for core in [0, 3] {
                set_core(Some(core));
                let p = unsafe { heap.alloc(lay) };
                unsafe { heap.dealloc(p, lay) };
            }
            assert_eq!(heap.cached_bytes(), 2 * PAGE_SIZE);
            assert_ne!(buddy_free(&heap), managed);
            assert_eq!(heap.drain_all(), 2 * 64);
            assert_eq!(heap.cached_bytes(), 0);
            assert_eq!(buddy_free(&heap), managed);
            assert_eq!(heap.free_bytes(), managed);
            assert_eq!(load(&heap.caches[0].counters.drain_all_blocks), 64);
            assert_eq!(load(&heap.caches[3].counters.drain_all_blocks), 64);
        }

        #[test]
        fn drain_all_on_empty_caches_returns_zero() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            assert_eq!(heap.drain_all(), 0);
            heap.set_core_hooks(HOOKS);
            set_core(Some(1));
            let p = unsafe { heap.alloc(l(64, 64)) };
            assert!(!p.is_null());
            assert_eq!(heap.drain_all(), 63);
            assert_eq!(heap.drain_all(), 0);
            unsafe { heap.dealloc(p, l(64, 64)) };
        }

        /// One run of the scenario with `spacers` pages taken first. `None` if the page next
        /// to the cached chunk is not a whole free page (it overlaps the tables at the region start).
        fn own_cache_scenario(spacers: usize) -> Option<()> {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            let managed = heap.with(|a| a.managed_bytes());
            heap.set_core_hooks(HOOKS);
            set_core(Some(0));
            let spacers: Vec<_> = (0..spacers).map(|_| heap.with(|a| a.alloc_pages(1)).unwrap()).collect();
            let lay = l(64, 64);
            let p = unsafe { heap.alloc(lay) };
            unsafe { heap.dealloc(p, lay) };
            assert_eq!(heap.cached_bytes(), PAGE_SIZE);
            // Take every 64-byte block the buddy has, then give back the page next to the cached one.
            let mut held = Vec::new();
            while let Some(b) = heap.with(|a| a.alloc_order(0)) {
                held.push(b);
            }
            let twin = (p as usize & !(PAGE_SIZE - 1)) ^ PAGE_SIZE;
            let (back, held): (Vec<_>, Vec<_>) =
                held.into_iter().partition(|b| b.as_ptr() as usize & !(PAGE_SIZE - 1) == twin);
            if back.len() != 64 {
                return None;
            }
            for b in back {
                unsafe { heap.with(|a| a.free_order(b, 0)) };
            }
            // The buddy alone has no two-page block: the other half sits in the cache.
            assert!(heap.with(|a| a.alloc_pages(2)).is_none());
            let two = heap.alloc_pages(2).expect("served after the drain");
            assert_eq!(heap.cached_bytes(), 0);
            assert_eq!(load(&heap.caches[0].counters.drain_all_blocks), 64);
            unsafe { heap.free_pages(two, 2) };
            for s in spacers {
                unsafe { heap.free_pages(s, 1) };
            }
            for b in held {
                unsafe { heap.with(|a| a.free_order(b, 0)) };
            }
            assert_eq!(heap.free_bytes(), managed);
            Some(())
        }

        #[test]
        fn failure_path_drains_the_callers_own_cache_and_retries() {
            assert!((0..8).any(|n| own_cache_scenario(n).is_some()), "no usable chunk position");
        }

        #[test]
        fn dma_and_global_alloc_recover_through_the_failure_path() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            set_core(Some(0));
            let lay = l(64, 64);
            let p = unsafe { heap.alloc(lay) };
            unsafe { heap.dealloc(p, lay) };
            let managed = heap.with(|a| a.managed_bytes());
            // Take everything else, so only the cached chunk is left.
            let mut held = Vec::new();
            while let Some(b) = heap.with(|a| a.alloc_order(0)) {
                held.push(b);
            }
            assert_eq!(buddy_free(&heap), 0);
            assert_eq!(heap.cached_bytes(), PAGE_SIZE);
            // An uncached order (1 KiB) fails in the buddy and succeeds after the drain.
            let dma = DmaAllocator::new(&heap).alloc(1024, 1024).expect("dma after drain");
            assert_eq!(heap.cached_bytes(), 0);
            unsafe { DmaAllocator::new(&heap).free(dma) };
            let g = unsafe { heap.alloc(l(2048, 8)) };
            assert!(!g.is_null());
            unsafe { heap.dealloc(g, l(2048, 8)) };
            // Genuine exhaustion: nothing cached, nothing free.
            let g = heap.with(|a| a.alloc(PAGE_SIZE, PAGE_SIZE));
            assert!(g.is_some());
            let all = heap.with(|a| a.alloc(PAGE_SIZE, PAGE_SIZE));
            assert!(all.is_none());
            assert!(heap.alloc_pages(1).is_none());
            for b in held {
                unsafe { heap.with(|a| a.free_order(b, 0)) };
            }
            unsafe { heap.free_pages(g.unwrap(), 1) };
            assert_eq!(heap.free_bytes(), managed);
        }

        #[test]
        fn drain_all_skips_a_cache_whose_lock_is_held() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            let lay = l(64, 64);
            for core in [0, 1] {
                set_core(Some(core));
                let p = unsafe { heap.alloc(lay) };
                unsafe { heap.dealloc(p, lay) };
            }
            heap.caches[0].lock.lock();
            // Core 0 is skipped after the bounded spin; core 1 is drained.
            assert_eq!(heap.drain_all(), 64);
            assert_eq!(heap.caches[0].cached_bytes(), PAGE_SIZE);
            assert_eq!(heap.caches[1].cached_bytes(), 0);
            heap.caches[0].lock.unlock();
            assert_eq!(heap.drain_all(), 64);
            assert_eq!(heap.cached_bytes(), 0);
        }

        #[test]
        fn free_above_high_drains_to_low_in_one_batch() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            set_core(Some(0));
            let lay = l(64, 64);
            let p = PARAMS[0];
            let n = usize::from(p.high) + 1;
            let blocks: Vec<*mut u8> = (0..n).map(|_| unsafe { heap.alloc(lay) }).collect();
            assert!(blocks.iter().all(|b| !b.is_null()));
            let c = &heap.caches[0];
            let refills = load(&c.counters.refills);
            for b in blocks {
                unsafe { heap.dealloc(b, lay) };
            }
            // SAFETY: single-threaded test.
            let count = unsafe { c.count(0) };
            assert!(count <= u32::from(p.high));
            assert!(load(&c.counters.drains) >= 1);
            assert_eq!(c.cached_bytes(), count as usize * GRANULE);
            assert_eq!(load(&c.counters.refills), refills);
            assert_eq!(heap.free_bytes(), heap.with(|a| a.managed_bytes()));
        }

        #[test]
        fn refill_halves_chunk_on_a_fragmented_buddy() {
            let arena = Arena::new(1 << 16);
            let heap = Heap::new();
            // SAFETY: the arena is exclusively ours.
            unsafe { heap.init(&[arena.region(0, 1 << 16)]).unwrap() };
            // Take every block as order 2 (256 B), then free every other one: the buddy
            // holds only isolated order-2 blocks, so no order-6 chunk exists.
            let mut pinned = Vec::new();
            while let Some(p) = heap.with(|a| a.alloc_order(2)) {
                pinned.push(p);
            }
            for p in pinned.iter().step_by(2) {
                // SAFETY: allocated above as order 2, freed once.
                heap.with(|a| unsafe { a.free_order(*p, 2) });
            }
            assert!(heap.with(|a| a.alloc_order(3)).is_none());
            heap.set_core_hooks(HOOKS);
            set_core(Some(0));
            // SAFETY: valid layout.
            let p = unsafe { heap.alloc(l(64, 64)) };
            assert!(!p.is_null());
            // The chunk was halved from 64 blocks to the 4 that fit in one order-2 block.
            assert_eq!(heap.caches[0].cached_bytes(), 3 * GRANULE);
            assert_eq!(load(&heap.caches[0].counters.refills), 1);
        }

        #[test]
        fn uncached_orders_and_offline_cores_bypass_the_cache() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            let initial = heap.free_bytes();
            // No hooks installed: direct.
            let lay = l(64, 64);
            unsafe {
                let p = heap.alloc(lay);
                assert!(!p.is_null());
                assert_eq!(buddy_free(&heap), initial - 64);
                heap.dealloc(p, lay);
            }
            assert_eq!(buddy_free(&heap), initial);
            assert_eq!(heap.cores_used.load(Ordering::Relaxed), 0);
            heap.set_core_hooks(HOOKS);
            // Hooks present, core offline: direct.
            unsafe {
                let p = heap.alloc(lay);
                assert_eq!(buddy_free(&heap), initial - 64);
                heap.dealloc(p, lay);
            }
            // Core id at CACHE_CORES: direct.
            set_core(Some(CACHE_CORES));
            unsafe {
                let p = heap.alloc(lay);
                assert_eq!(buddy_free(&heap), initial - 64);
                heap.dealloc(p, lay);
            }
            assert_eq!(heap.cached_bytes(), 0);
            assert_eq!(heap.cores_used.load(Ordering::Relaxed), 0);
            // Online, but order 4 (1 KiB) is uncached.
            set_core(Some(1));
            let big = l(1024, 8);
            unsafe {
                let p = heap.alloc(big);
                assert_eq!(buddy_free(&heap), initial - 1024);
                assert_eq!(load(&heap.caches[1].counters.direct_allocs), 1);
                assert_eq!(load(&heap.caches[1].counters.misses), 0);
                heap.dealloc(p, big);
            }
            assert_eq!(buddy_free(&heap), initial);
            assert_eq!(heap.cached_bytes(), 0);
            // A large align maps to a larger order: 16 bytes at align 1024 is uncached.
            let al = l(16, 1024);
            unsafe {
                let p = heap.alloc(al);
                assert_eq!(p as usize % 1024, 0);
                assert_eq!(heap.cached_bytes(), 0);
                heap.dealloc(p, al);
            }
        }

        #[test]
        fn block_freed_on_another_core_lands_in_that_cache() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            let lay = l(200, 8);
            set_core(Some(0));
            let p = unsafe { heap.alloc(lay) };
            set_core(Some(1));
            unsafe { heap.dealloc(p, lay) };
            // SAFETY: single-threaded test.
            unsafe {
                assert_eq!(heap.caches[1].count(2), 1);
                // Core 0 refilled 16 blocks of order 2 and handed one out.
                assert_eq!(heap.caches[0].count(2), 15);
            }
            assert_eq!(heap.caches[1].cached_bytes(), 256);
            assert_eq!(heap.cores_used.load(Ordering::Relaxed), 2);
        }
        #[test]
        fn cache_stats_match_a_sequence_of_operations() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            set_core(Some(1));
            assert_eq!(heap.cache_stats(1), CacheStats::default());
            let lay = l(48, 8);
            let big = l(4096, 8);
            // SAFETY: valid layouts, freed with the same layout.
            unsafe {
                let a = heap.alloc(lay); // miss + refill
                let b = heap.alloc(lay); // hit
                let d = heap.alloc(big); // direct
                heap.dealloc(d, big); // direct free
                heap.dealloc(a, lay);
                heap.dealloc(b, lay);
            }
            let s = heap.cache_stats(1);
            assert_eq!((s.hits, s.misses, s.refills), (1, 1, 1));
            assert_eq!((s.cached_frees, s.drains), (2, 0));
            assert_eq!((s.direct_allocs, s.direct_frees, s.drain_all_blocks), (1, 1, 0));
            assert_eq!(s.cached_bytes, 64 * 64);
            // Freeing past `high` drains once.
            let blocks: std::vec::Vec<_> = (0..130).map(|_| unsafe { heap.alloc(lay) }).collect();
            for p in blocks {
                unsafe { heap.dealloc(p, lay) };
            }
            assert!(heap.cache_stats(1).drains >= 1);
            // drain_all (from another core) counts the removed blocks on the drained cache.
            set_core(Some(3));
            let cached = heap.cache_stats(1).cached_bytes / 64;
            assert_eq!(heap.drain_all(), cached);
            let s = heap.cache_stats(1);
            assert_eq!((s.drain_all_blocks, s.cached_bytes), (cached as u64, 0));
            assert_eq!(heap.cache_stats(3).drain_all_blocks, 0);
            // Out-of-range cores read as zero.
            assert_eq!(heap.cache_stats(CACHE_CORES), CacheStats::default());
            #[cfg(not(feature = "heap-stats"))]
            assert_eq!((s.remote_frees, s.refill_ticks, s.drain_ticks), (0, 0, 0));
        }
        #[cfg(feature = "heap-stats")]
        #[test]
        fn refill_and_drain_ticks_accumulate_only_on_the_slow_paths() {
            use core::sync::atomic::AtomicU64 as T;
            static CLOCK: T = T::new(0);
            fn now() -> u64 {
                CLOCK.fetch_add(10, Ordering::Relaxed)
            }
            fn core0() -> usize {
                0
            }
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            heap.set_stats_hooks(core0, now);
            set_core(Some(0));
            let lay = l(48, 8);
            // SAFETY: valid layouts, freed with the same layout.
            let p = unsafe { heap.alloc(lay) };
            let s = heap.cache_stats(0);
            assert_eq!((s.refills, s.drain_ticks), (1, 0));
            // The refill spans at least the buddy lock's own clock reads.
            assert!(s.refill_ticks >= 20);
            let clock = CLOCK.load(Ordering::Relaxed);
            let q = unsafe { heap.alloc(lay) }; // hit: no clock read
            assert_eq!(heap.cache_stats(0).refill_ticks, s.refill_ticks);
            assert_eq!(CLOCK.load(Ordering::Relaxed), clock);
            unsafe {
                heap.dealloc(p, lay);
                heap.dealloc(q, lay);
            }
            assert_eq!(heap.cache_stats(0).drain_ticks, 0);
        }
        #[cfg(feature = "heap-stats")]
        #[test]
        fn remote_frees_count_on_the_freeing_core_only() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            let lay = l(200, 8);
            set_core(Some(0));
            let p = unsafe { heap.alloc(lay) };
            let q = unsafe { heap.alloc(lay) };
            // Owner tag after the refill on core 0.
            let tag = unsafe { (*PageAllocator::tag_slot(heap.inner.get(), p as usize).unwrap()).load(Ordering::Relaxed) };
            assert_eq!(tag, 0);
            // Same-core free counts nothing.
            unsafe { heap.dealloc(q, lay) };
            assert_eq!((heap.remote_frees(0), heap.remote_frees(1)), (0, 0));
            set_core(Some(1));
            unsafe { heap.dealloc(p, lay) };
            assert_eq!((heap.remote_frees(0), heap.remote_frees(1)), (0, 1));
        }

        #[cfg(feature = "heap-stats")]
        #[test]
        fn untagged_page_counts_no_remote_free() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            let lay = l(200, 8);
            // Block taken straight from the buddy (core offline), freed on core 1.
            let p = unsafe { heap.alloc(lay) };
            set_core(Some(1));
            unsafe { heap.dealloc(p, lay) };
            assert_eq!(heap.remote_frees(1), 0);
        }

        #[cfg(feature = "small-classes")]
        mod small_classes {
            use super::*;
            use crate::small::SmallClass;

            fn pool_len(h: &Heap, core: usize, class: SmallClass) -> u32 {
                // SAFETY: single-threaded test, nobody else holds the lock.
                unsafe { h.caches[core].small_len(class) }
            }

            #[test]
            fn sizes_up_to_16_come_from_c16_and_17_to_32_from_c32() {
                let arena = Arena::new(1 << 20);
                let heap = heap_over(&arena);
                let initial = heap.free_bytes();
                heap.set_core_hooks(HOOKS);
                set_core(Some(0));
                // 8 B and 16 B share the 16 B class: four consecutive pieces of one block.
                let pa = unsafe { heap.alloc(l(8, 1)) } as usize;
                let pb = unsafe { heap.alloc(l(16, 16)) } as usize;
                assert_eq!(pb, pa + 16);
                assert_eq!(pa % 16, 0);
                assert_eq!(pool_len(&heap, 0, SmallClass::C16), 2);
                assert_eq!(pool_len(&heap, 0, SmallClass::C32), 0);
                // 17..=32 B use the 32 B class: two pieces per block.
                let pc = unsafe { heap.alloc(l(17, 1)) } as usize;
                let pd = unsafe { heap.alloc(l(32, 8)) } as usize;
                assert_eq!(pc % 32, 0);
                assert_eq!(pd, pc + 32);
                assert_eq!(pool_len(&heap, 0, SmallClass::C32), 0);
                // Alignment above the size selects the bigger class.
                let pe = unsafe { heap.alloc(l(8, 32)) } as usize;
                assert_eq!(pe % 32, 0);
                assert_eq!(pool_len(&heap, 0, SmallClass::C32), 1);
                assert_eq!(pool_len(&heap, 0, SmallClass::C16), 2);
                // Pooled bytes are counted apart from cached bytes, and free_bytes has both.
                assert_eq!(heap.pooled_bytes(), 2 * 16 + 32);
                let live = 16 + 16 + 32 + 32 + 32;
                assert_eq!(heap.free_bytes(), initial - live);
                assert_eq!(heap.cached_bytes() + heap.pooled_bytes() + buddy_free(&heap), initial - live);
                assert_eq!(heap.cache_stats(0).pooled_bytes, heap.pooled_bytes());
                // Larger layouts are not small.
                let pf = unsafe { heap.alloc(l(33, 1)) };
                assert!(!pf.is_null());
                assert_eq!(heap.pooled_bytes(), 2 * 16 + 32);
                for (p, lay) in [(pa, l(8, 1)), (pb, l(16, 16)), (pc, l(17, 1)), (pd, l(32, 8)), (pe, l(8, 32))] {
                    unsafe { heap.dealloc(p as *mut u8, lay) };
                }
                unsafe { heap.dealloc(pf, l(33, 1)) };
                assert_eq!(heap.free_bytes(), initial);
            }

            #[test]
            fn free_returns_the_piece_to_the_freeing_cores_pool() {
                let arena = Arena::new(1 << 20);
                let heap = heap_over(&arena);
                heap.set_core_hooks(HOOKS);
                set_core(Some(0));
                let p = unsafe { heap.alloc(l(24, 8)) };
                assert_eq!(pool_len(&heap, 0, SmallClass::C32), 1);
                set_core(Some(1));
                unsafe { heap.dealloc(p, l(24, 8)) };
                assert_eq!(pool_len(&heap, 1, SmallClass::C32), 1);
                assert_eq!(pool_len(&heap, 0, SmallClass::C32), 1);
                assert_eq!(heap.caches[1].pooled_bytes(), 32);
                assert_eq!(heap.caches[0].pooled_bytes(), 32);
                // Core 1 now serves the piece it received.
                assert_eq!(unsafe { heap.alloc(l(24, 8)) }, p);
            }

            #[test]
            fn piece_freed_on_a_core_without_a_cache_never_reaches_the_buddy_as_a_block() {
                let arena = Arena::new(1 << 20);
                let heap = heap_over(&arena);
                let managed = heap.with(|a| a.managed_bytes());
                heap.set_core_hooks(HOOKS);
                set_core(Some(0));
                let lay = l(16, 16);
                let ps: std::vec::Vec<_> = (0..4).map(|_| unsafe { heap.alloc(lay) }).collect();
                // Core 0 goes offline. Freeing one piece must not free the whole 64 B block.
                set_core(None);
                unsafe { heap.dealloc(ps[0], lay) };
                let mut blocks = std::vec::Vec::new();
                heap.for_each_free_block(&mut |a, o| blocks.push((a, o)));
                let p = ps[1] as usize;
                assert!(blocks.iter().all(|&(a, o)| p < a || p >= a + (GRANULE << o)), "live piece inside a free block");
                // Nothing handed out overlaps the live pieces.
                let more: std::vec::Vec<_> = (0..64).map(|_| unsafe { heap.alloc(lay) }).collect();
                assert!(more.iter().all(|m| !ps[1..].contains(m)));
                for m in more {
                    unsafe { heap.dealloc(m, lay) };
                }
                // The others come back on core 3 and on core 0 again: the group regroups.
                unsafe { heap.dealloc(ps[1], lay) };
                set_core(Some(3));
                unsafe { heap.dealloc(ps[2], lay) };
                set_core(Some(0));
                unsafe { heap.dealloc(ps[3], lay) };
                heap.drain_all();
                assert_eq!(heap.pooled_bytes() + heap.cached_bytes(), 0);
                assert_eq!(buddy_free(&heap), managed);
            }
            #[test]
            fn small_layout_allocated_without_a_cache_is_a_piece_and_frees_on_any_core() {
                let arena = Arena::new(1 << 20);
                let heap = heap_over(&arena);
                let managed = heap.with(|a| a.managed_bytes());
                heap.set_core_hooks(HOOKS);
                // Core offline: served from the orphan pool, a piece of a carved block.
                set_core(None);
                let lay = l(32, 32);
                let a = unsafe { heap.alloc(lay) };
                let b = unsafe { heap.alloc(lay) };
                assert_eq!(b as usize, a as usize + 32);
                assert_eq!(heap.pooled_bytes(), 0);
                set_core(Some(2));
                unsafe { heap.dealloc(a, lay) };
                set_core(Some(CACHE_CORES));
                unsafe { heap.dealloc(b, lay) };
                // Pieces split over two pools regroup when drain_all gathers them.
                heap.drain_all();
                assert_eq!(heap.pooled_bytes() + heap.cached_bytes(), 0);
                assert_eq!(buddy_free(&heap), managed);
            }
            #[test]
            fn pool_above_the_cap_regroups_into_the_order0_cache_and_drain_all_empties_it() {
                let arena = Arena::new(1 << 20);
                let heap = heap_over(&arena);
                let managed = heap.with(|a| a.managed_bytes());
                heap.set_core_hooks(HOOKS);
                set_core(Some(0));
                let lay = l(16, 16);
                let n = 1100usize;
                let ptrs: std::vec::Vec<_> = (0..n).map(|_| unsafe { heap.alloc(lay) }).collect();
                assert!(ptrs.iter().all(|p| !p.is_null()));
                assert_eq!(pool_len(&heap, 0, SmallClass::C16), 0);
                let cap = crate::small::SMALL_POOL_CAP as usize;
                for p in &ptrs[..cap] {
                    unsafe { heap.dealloc(*p, lay) };
                }
                // At the cap: no regroup yet.
                assert_eq!(pool_len(&heap, 0, SmallClass::C16) as usize, cap);
                let order0 = unsafe { heap.caches[0].count(0) };
                unsafe { heap.dealloc(ptrs[cap], lay) };
                // Regroup returned every complete group (256 blocks) and kept the one piece.
                assert_eq!(pool_len(&heap, 0, SmallClass::C16), 1);
                assert_eq!(heap.pooled_bytes(), 16);
                let after = unsafe { heap.caches[0].count(0) };
                assert!(after != order0, "regrouped blocks went to the order-0 cache (or drained from it)");
                for p in &ptrs[cap + 1..] {
                    unsafe { heap.dealloc(*p, lay) };
                }
                assert_eq!(heap.free_bytes(), managed);
                assert_eq!(heap.pooled_bytes(), pool_len(&heap, 0, SmallClass::C16) as usize * 16);
                // Everything left is complete groups: drain_all returns it all to the buddy.
                assert!(heap.drain_all() > 0);
                assert_eq!(heap.pooled_bytes(), 0);
                assert_eq!(heap.cached_bytes(), 0);
                assert_eq!(buddy_free(&heap), managed);
            }

            #[test]
            fn drain_all_keeps_incomplete_groups_and_counts_pooled_bytes() {
                let arena = Arena::new(1 << 20);
                let heap = heap_over(&arena);
                let managed = heap.with(|a| a.managed_bytes());
                heap.set_core_hooks(HOOKS);
                set_core(Some(0));
                let lay = l(16, 16);
                let ps: std::vec::Vec<_> = (0..3).map(|_| unsafe { heap.alloc(lay) }).collect();
                assert_eq!(heap.pooled_bytes(), 16);
                // 63 cached order-0 blocks go back; the lone pooled piece has live siblings.
                assert_eq!(heap.drain_all(), 63);
                assert_eq!(heap.pooled_bytes(), 16);
                assert_eq!(heap.free_bytes(), managed - 3 * 16);
                for p in ps {
                    unsafe { heap.dealloc(p, lay) };
                }
                assert_eq!(heap.pooled_bytes(), 64);
                assert_eq!(heap.free_bytes(), managed);
                // The whole block is now free: Regroup returns it, drain_all sends it on.
                assert_eq!(heap.drain_all(), 1);
                assert_eq!(heap.pooled_bytes(), 0);
                assert_eq!(buddy_free(&heap), managed);
            }
        }
        #[test]
        fn in_allocator_is_set_only_inside_an_operation() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            set_core(Some(3));
            let lay = l(64, 8);
            assert!(!heap.in_allocator(3));
            let p = unsafe { heap.alloc(lay) };
            assert!(!heap.in_allocator(3));
            heap.enter(3);
            assert!(heap.in_allocator(3));
            heap.exit(3);
            assert!(!heap.in_allocator(3));
            assert!(!heap.in_allocator(CACHE_CORES));
            unsafe { heap.dealloc(p, lay) };
            assert!(!heap.in_allocator(3));
        }

        #[test]
        fn fatal_is_called_when_the_cache_path_runs_in_irq() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(CoreHooks { in_irq: irq_flag, ..HOOKS });
            set_core(Some(0));
            let lay = l(64, 8);
            let msg = panic_msg(|| {
                IRQ.with(|f| f.set(true));
                unsafe { heap.alloc(lay) };
            });
            IRQ.with(|f| f.set(false));
            assert_eq!(msg.as_deref(), Some("heap: cache path inside irq_entry"));
        }

        #[test]
        fn fatal_is_called_on_reentry() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            heap.enter(1);
            let msg = panic_msg(|| heap.enter(1));
            assert_eq!(msg.as_deref(), Some("heap: reentered allocator"));
        }

        #[cfg(feature = "heap-checks")]
        #[test]
        fn corrupted_cache_link_is_caught_before_the_block_is_handed_out() {
            let arena = Arena::new(1 << 20);
            let heap = heap_over(&arena);
            heap.set_core_hooks(HOOKS);
            set_core(Some(0));
            let lay = l(64, 8);
            unsafe {
                let first = heap.alloc(lay);
                // The refill left the next block at `first + 64` as the list head. A
                // use-after-free write smashes its link.
                first.add(64).cast::<usize>().write_unaligned(0x1234_5678);
                assert_eq!(heap.alloc(lay), first.add(64));
            }
            let msg = panic_msg(|| unsafe {
                heap.alloc(lay);
            });
            assert_eq!(msg.as_deref(), Some("heap: corrupted cache link"));
        }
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
