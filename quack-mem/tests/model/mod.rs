//! Host test harness for `Heap` (spec heap-pcp, task 9.1): a reference model of live blocks,
//! simulated cores, an operation generator and the canonical free decomposition.
//!
//! Use it from a test file with `mod model;`. A test builds a [`Harness`], feeds it
//! [`Op`]s from [`ops_strategy`] through [`Harness::apply`] (which checks placement, content,
//! and failure completeness on every step), and ends with [`Harness::free_all_and_check`].
//!
//! Model rules that keep the checks sound:
//! - Blocks are freed on any core and online state changes freely. Under `small-classes` a layout
//!   of 32 bytes or less is always a piece, so a free on a core without a cache goes to the shared
//!   orphan pool and never to the buddy as a block.
//! - A block occupies the aligned buddy block of its order (`order_for(size, align)`), so two
//!   small pieces may share a 64-byte granule but nothing else shares one.
//! - The canonical decomposition and the "no free block" check hold when no block is cached,
//!   so [`Harness::apply`] checks the decomposition after every `DrainAll`, and the failure
//!   check uses only the live set (a failed allocation has already drained every cache).
#![allow(
    dead_code,
    clippy::cast_possible_truncation,
    clippy::missing_panics_doc,
    clippy::must_use_candidate
)]

use proptest::prelude::*;
use quack_mem::{CoreHooks, DmaAllocator, DmaBuf, GRANULE, Heap, PAGE_SIZE, Region};
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;

/// Simulated cores `0..NCORES` used by [`Op`]s.
pub const NCORES: usize = 4;
/// Default arena size: small, so that exhaustion and fragmentation occur.
pub const ARENA_BYTES: usize = 128 << 10;

std::thread_local! {
    static CORE: Cell<usize> = const { Cell::new(0) };
    static ONLINE: Cell<u64> = const { Cell::new(0) };
}

/// `CoreHooks::online_core`: the thread's simulated core, if its bit is set in the online mask.
fn online_core() -> Option<usize> {
    let c = CORE.with(Cell::get);
    (ONLINE.with(Cell::get) >> c & 1 == 1).then_some(c)
}
fn in_irq() -> bool {
    false
}
fn fatal(msg: &'static str) -> ! {
    panic!("{msg}")
}
/// Hooks over the thread-local core id and online mask.
pub const HOOKS: CoreHooks = CoreHooks {
    online_core,
    in_irq,
    fatal,
};

/// Sets the simulated core of the calling thread and which cores are online (bit `i` = core
/// `i`). For multi-threaded tests: call once per thread.
pub fn set_thread_core(core: usize, online_mask: u64) {
    CORE.with(|c| c.set(core));
    ONLINE.with(|o| o.set(online_mask));
}

/// Aligned, zero-initialised-by-nobody memory for a heap.
struct Arena {
    p: *mut u8,
    layout: Layout,
}
impl Arena {
    fn new(len: usize) -> Self {
        let layout = Layout::from_size_align(len, 1 << 16).unwrap();
        // SAFETY: non-zero size.
        let p = unsafe { std::alloc::alloc(layout) };
        assert!(!p.is_null());
        Self { p, layout }
    }
}
impl Drop for Arena {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.p, self.layout) };
    }
}

/// How a live block was obtained (and must be returned).
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// `GlobalAlloc::alloc` with the block's size and align.
    Heap,
    /// `Heap::alloc_pages(count)`.
    Pages(usize),
    /// `DmaAllocator::alloc`.
    Dma(DmaBuf),
}

/// A live block of the model.
#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub addr: usize,
    pub size: usize,
    pub align: usize,
    pub fill: u8,
    pub kind: Kind,
    /// Core that allocated it.
    pub home: usize,
}

/// One operation. Cores are `0..NCORES`.
#[derive(Clone, Debug)]
pub enum Op {
    Alloc {
        core: usize,
        size: usize,
        align: usize,
    },
    /// Frees live block `pick % live.len()` on `core` (no-op when nothing is live).
    Free {
        core: usize,
        pick: usize,
    },
    DrainAll {
        core: usize,
    },
    AllocPages {
        core: usize,
        count: usize,
    },
    Dma {
        core: usize,
        len: usize,
        align: usize,
    },
    SetOnline {
        core: usize,
        online: bool,
    },
}

/// What an applied operation did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Allocated(usize),
    /// The heap returned no block, and no aligned free block of that order exists.
    Exhausted,
    Freed,
    Drained(usize),
    /// Nothing to do (no live block, or the model rule forbade it).
    Skipped,
    OnlineChanged,
}

fn core_strategy() -> impl Strategy<Value = usize> {
    0..NCORES
}
/// Sizes from 1 byte to 40000 (a third of the default arena).
pub fn size_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![6 => 1usize..=64, 3 => 65usize..=1024, 2 => 1025usize..=8192, 1 => 8193usize..=40_000]
}
pub fn align_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![5 => Just(1usize), 3 => Just(8usize), 2 => Just(16usize), 1 => Just(64usize), 1 => Just(PAGE_SIZE)]
}
/// One random operation.
pub fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        10 => (core_strategy(), size_strategy(), align_strategy())
            .prop_map(|(core, size, align)| Op::Alloc { core, size, align }),
        10 => (core_strategy(), any::<usize>()).prop_map(|(core, pick)| Op::Free { core, pick }),
        1 => core_strategy().prop_map(|core| Op::DrainAll { core }),
        1 => (core_strategy(), 1usize..=8).prop_map(|(core, count)| Op::AllocPages { core, count }),
        1 => (core_strategy(), 1usize..=16_384, align_strategy()).prop_map(|(core, len, align)| Op::Dma { core, len, align }),
        1 => (core_strategy(), any::<bool>()).prop_map(|(core, online)| Op::SetOnline { core, online }),
    ]
}
/// A sequence of up to `max_len` random operations.
pub fn ops_strategy(max_len: usize) -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op_strategy(), 0..=max_len)
}

/// Order of the buddy block for a request (mirrors the allocator's `order_for`).
pub fn order_for(size: usize, align: usize) -> Option<usize> {
    let granules = size
        .max(align)
        .max(1)
        .div_ceil(GRANULE)
        .checked_next_power_of_two()?;
    let order = granules.trailing_zeros() as usize;
    (order < 32).then_some(order)
}
fn block_bytes(order: usize) -> usize {
    GRANULE << order
}

/// The canonical free decomposition of `regions` (`(base, limit)` pairs) when the granules in
/// `occupied` (`(start, len)` ranges, multiples of `GRANULE`) are in use and nothing else is:
/// the maximal aligned free blocks, as sorted `(addr, order)`. This is what the buddy's free
/// lists hold once every merge that can happen has happened.
pub fn canonical_free(
    regions: &[(usize, usize)],
    occupied: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for &(base, limit) in regions {
        let n = (limit - base) / GRANULE;
        let mut free = vec![true; n];
        for &(s, len) in occupied {
            for a in (s..s + len).step_by(GRANULE) {
                if a >= base && a < limit {
                    free[(a - base) / GRANULE] = false;
                }
            }
        }
        let mut i = 0;
        while i < n {
            if !free[i] {
                i += 1;
                continue;
            }
            let addr = base + i * GRANULE;
            let mut k = 0;
            // Largest aligned, in-region, fully free block starting here.
            while k + 1 < 32 {
                let size = block_bytes(k + 1);
                let len = size / GRANULE;
                if addr % size == 0 && addr + size <= limit && free[i..i + len].iter().all(|&f| f) {
                    k += 1;
                } else {
                    break;
                }
            }
            out.push((addr, k));
            i += 1 << k;
        }
    }
    out.sort_unstable();
    out
}

/// Reference model plus the heap under test.
pub struct Harness {
    pub heap: Box<Heap>,
    _arena: Arena,
    /// Managed `(base, limit)` ranges.
    pub regions: Vec<(usize, usize)>,
    /// Free lists right after `init`, sorted `(addr, order)`.
    pub initial: Vec<(usize, usize)>,
    pub live: Vec<Block>,
    /// Bit `i` set: core `i` is online.
    pub online: u64,
    seq: usize,
}

impl Harness {
    /// A heap over a fresh arena of `ARENA_BYTES`, hooks installed, all `NCORES` cores online.
    pub fn new() -> Self {
        Self::with_arena(ARENA_BYTES)
    }

    /// As [`Self::new`] with an arena of `bytes`.
    pub fn with_arena(bytes: usize) -> Self {
        let arena = Arena::new(bytes);
        let heap = Box::new(Heap::new());
        // SAFETY: the arena is exclusively ours and outlives the heap (field order).
        unsafe {
            heap.init(&[Region {
                start: arena.p as usize,
                len: bytes,
            }])
            .unwrap();
        }
        heap.set_core_hooks(HOOKS);
        let mut regions = Vec::new();
        heap.for_each_region(&mut |b, l| regions.push((b, l)));
        let mut h = Self {
            heap,
            _arena: arena,
            regions,
            initial: Vec::new(),
            live: Vec::new(),
            online: (1 << NCORES) - 1,
            seq: 0,
        };
        h.initial = h.actual_free();
        set_thread_core(0, h.online);
        h
    }

    /// Bytes under management.
    pub fn managed_bytes(&self) -> usize {
        self.regions.iter().map(|&(b, l)| l - b).sum()
    }

    /// The buddy's free blocks, sorted `(addr, order)` (cached blocks are not listed).
    pub fn actual_free(&self) -> Vec<(usize, usize)> {
        let mut v = Vec::new();
        self.heap.for_each_free_block(&mut |a, k| v.push((a, k)));
        v.sort_unstable();
        v
    }

    fn occupied(&self) -> Vec<(usize, usize)> {
        self.live
            .iter()
            .map(|b| {
                let size = block_bytes(order_for(b.size, b.align).unwrap());
                (b.addr & !(size - 1), size)
            })
            .collect()
    }

    /// Canonical decomposition of the managed regions given the live set.
    pub fn canonical(&self) -> Vec<(usize, usize)> {
        canonical_free(&self.regions, &self.occupied())
    }

    /// True if an aligned, fully free block of `order` exists, computed from the live set.
    pub fn free_block_exists(&self, order: usize) -> bool {
        self.canonical().iter().any(|&(_, k)| k >= order)
    }

    /// Buddy free lists equal the canonical decomposition. Valid when no block is cached.
    pub fn check_canonical(&self) -> Result<(), String> {
        let (want, got) = (self.canonical(), self.actual_free());
        if want == got {
            Ok(())
        } else {
            Err(format!(
                "free lists differ from canonical\n want {want:x?}\n got  {got:x?}"
            ))
        }
    }

    /// Every live block is in a region, aligned, disjoint from the others, and holds its fill.
    pub fn check_live(&self) -> Result<(), String> {
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for b in &self.live {
            let end = b.addr + b.size;
            if !self
                .regions
                .iter()
                .any(|&(lo, hi)| b.addr >= lo && end <= hi)
            {
                return Err(format!(
                    "{b:x?} outside the managed regions {:x?}",
                    self.regions
                ));
            }
            if b.addr % b.align != 0 {
                return Err(format!("{b:x?} misaligned"));
            }
            // SAFETY: the block is live, `size` bytes, and was filled by the model.
            let bytes = unsafe { std::slice::from_raw_parts(b.addr as *const u8, b.size) };
            if let Some(i) = bytes.iter().position(|&x| x != b.fill) {
                return Err(format!(
                    "{b:x?} content changed at offset {i}: {:#x}",
                    bytes[i]
                ));
            }
            spans.push((b.addr, end));
        }
        spans.sort_unstable();
        if let Some([a, b]) = spans
            .windows(2)
            .map(|w| [w[0], w[1]])
            .find(|[a, b]| a.1 > b.0)
        {
            return Err(format!("live blocks overlap: {a:x?} and {b:x?}"));
        }
        Ok(())
    }

    fn enter(&mut self, core: usize) {
        set_thread_core(core, self.online);
    }

    fn register(
        &mut self,
        addr: usize,
        size: usize,
        align: usize,
        kind: Kind,
        home: usize,
    ) -> Result<(), String> {
        self.seq += 1;
        let fill = u8::try_from(self.seq % 251).unwrap() + 1;
        // SAFETY: the block is `size` bytes and exclusively ours.
        unsafe { std::ptr::write_bytes(addr as *mut u8, fill, size) };
        self.live.push(Block {
            addr,
            size,
            align,
            fill,
            kind,
            home,
        });
        self.check_live()
    }

    fn failed(&self, size: usize, align: usize) -> Result<Outcome, String> {
        if let Some(order) = order_for(size, align) {
            if self.free_block_exists(order) {
                return Err(format!(
                    "allocation of {size} align {align} failed but a free order-{order} block exists"
                ));
            }
        }
        Ok(Outcome::Exhausted)
    }

    /// Applies `op` to the heap and the model, and checks: placement, alignment, disjointness
    /// and contents of every live block after an allocation; failure completeness after a
    /// `None`; zeroed DMA memory; the canonical decomposition after `DrainAll`.
    pub fn apply(&mut self, op: &Op) -> Result<Outcome, String> {
        match *op {
            Op::Alloc { core, size, align } => {
                self.enter(core);
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: valid non-zero-size layout.
                let p = unsafe { self.heap.alloc(layout) };
                if p.is_null() {
                    return self.failed(size, align);
                }
                self.register(p as usize, size, align, Kind::Heap, core)?;
                Ok(Outcome::Allocated(p as usize))
            }
            Op::AllocPages { core, count } => {
                self.enter(core);
                let Some(p) = self.heap.alloc_pages(count) else {
                    return self.failed(count * PAGE_SIZE, PAGE_SIZE);
                };
                let addr = p.as_ptr() as usize;
                self.register(addr, count * PAGE_SIZE, PAGE_SIZE, Kind::Pages(count), core)?;
                Ok(Outcome::Allocated(addr))
            }
            Op::Dma { core, len, align } => {
                self.enter(core);
                let Some(buf) = DmaAllocator::new(&self.heap).alloc(len, align) else {
                    return self.failed(len, align);
                };
                // SAFETY: the buffer is `len` bytes and ours.
                if unsafe { std::slice::from_raw_parts(buf.virt.as_ptr(), len) }
                    .iter()
                    .any(|&b| b != 0)
                {
                    return Err("DMA buffer is not zeroed".into());
                }
                let addr = buf.virt.as_ptr() as usize;
                self.register(addr, len, align, Kind::Dma(buf), core)?;
                Ok(Outcome::Allocated(addr))
            }
            Op::Free { core, pick } => {
                if self.live.is_empty() {
                    return Ok(Outcome::Skipped);
                }
                let i = pick % self.live.len();
                let b = self.live[i];
                self.check_live()?;
                self.enter(core);
                self.release(b);
                self.live.swap_remove(i);
                Ok(Outcome::Freed)
            }
            Op::DrainAll { core } => {
                self.enter(core);
                let n = self.heap.drain_all();
                if self.heap.cached_bytes() != 0 {
                    return Err(format!(
                        "{} bytes still cached after drain_all",
                        self.heap.cached_bytes()
                    ));
                }
                self.check_canonical()?;
                Ok(Outcome::Drained(n))
            }
            Op::SetOnline { core, online } => {
                if online {
                    self.online |= 1 << core;
                } else {
                    self.online &= !(1 << core);
                }
                Ok(Outcome::OnlineChanged)
            }
        }
    }

    /// Returns a block to the heap through the API it came from, on the current core.
    fn release(&self, b: Block) {
        match b.kind {
            Kind::Heap => {
                let layout = Layout::from_size_align(b.size, b.align).unwrap();
                // SAFETY: allocated with this layout and not yet freed.
                unsafe { self.heap.dealloc(b.addr as *mut u8, layout) };
            }
            Kind::Pages(count) => {
                // SAFETY: from `alloc_pages(count)`, not yet freed.
                unsafe {
                    self.heap
                        .free_pages(std::ptr::NonNull::new(b.addr as *mut u8).unwrap(), count);
                }
            }
            // SAFETY: from `DmaAllocator::alloc` on this heap, not yet freed.
            Kind::Dma(buf) => unsafe { DmaAllocator::new(&self.heap).free(buf) },
        }
    }

    /// Frees every live block, drains every cache, and checks recovery: the free lists equal
    /// the initial ones and `free_bytes() == managed_bytes()` with nothing cached or pooled.
    pub fn free_all_and_check(&mut self) -> Result<(), String> {
        self.check_live()?;
        while let Some(b) = self.live.pop() {
            self.enter(0);
            self.release(b);
        }
        self.enter(0);
        self.heap.drain_all();
        if self.heap.cached_bytes() != 0 || self.heap.pooled_bytes() != 0 {
            return Err(format!(
                "cached {} pooled {} after full drain",
                self.heap.cached_bytes(),
                self.heap.pooled_bytes()
            ));
        }
        if self.heap.free_bytes() != self.managed_bytes() {
            return Err(format!(
                "free_bytes {} != managed_bytes {}",
                self.heap.free_bytes(),
                self.managed_bytes()
            ));
        }
        let got = self.actual_free();
        if got != self.initial {
            return Err(format!(
                "free lists differ from initial\n want {:x?}\n got  {got:x?}",
                self.initial
            ));
        }
        self.check_canonical()
    }
}

impl Default for Harness {
    fn default() -> Self {
        Self::new()
    }
}
