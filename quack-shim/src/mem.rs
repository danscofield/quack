//! `mmap`, `munmap`, `mremap`, and `brk` over the kernel page allocator.
//!
//! Only anonymous private mappings exist. Pages come from the same buddy
//! allocator as the heap, are zeroed, and are tracked so `munmap` can give back
//! any sub-range without freeing memory the shim does not own.

use crate::sync::SpinLock;
use crate::{EINVAL, ENODEV, ENOMEM, Platform};

/// Page size used for all mappings.
pub const PAGE: usize = 4096;

pub const MAP_FIXED: usize = 0x10;
pub const MAP_ANONYMOUS: usize = 0x20;
pub const MREMAP_MAYMOVE: usize = 1;

/// Maximum number of disjoint tracked mappings.
const MAX_MAPPINGS: usize = 4096;
/// Largest `brk` arena, in pages (must be a power of two). Halved on failure.
const BRK_MAX_PAGES: usize = 4096;
const BRK_MIN_PAGES: usize = 64;

#[derive(Clone, Copy, Debug)]
struct Mapping {
    start: usize,
    pages: usize,
}

impl Mapping {
    const fn end(&self) -> usize {
        self.start + self.pages * PAGE
    }
}

#[derive(Debug)]
struct State {
    maps: [Mapping; MAX_MAPPINGS],
    count: usize,
    brk_base: usize,
    brk_pages: usize,
    brk_cur: usize,
    brk_failed: bool,
}

/// Memory syscall state.
#[derive(Debug)]
pub struct MemState {
    inner: SpinLock<State>,
}

impl Default for MemState {
    fn default() -> Self {
        Self::new()
    }
}

/// Zeroes `len` bytes at `addr`.
///
/// # Safety
/// The range must be owned, writable memory.
unsafe fn zero(addr: usize, len: usize) {
    // SAFETY: forwarded from the caller. RAM is identity mapped.
    unsafe { core::ptr::write_bytes(core::ptr::with_exposed_provenance_mut::<u8>(addr), 0, len) };
}

/// Gives back `[addr, addr + pages * PAGE)` in naturally aligned power-of-two chunks.
///
/// # Safety
/// The range must be owned page-allocator memory that is no longer in use.
unsafe fn free_range<P: Platform + ?Sized>(p: &P, mut addr: usize, mut pages: usize) {
    while pages > 0 {
        let mut chunk = 1usize << pages.ilog2();
        while chunk > 1 && (addr / PAGE) % chunk != 0 {
            chunk >>= 1;
        }
        // SAFETY: the chunk lies inside the caller's range.
        unsafe { p.free_pages(addr, chunk) };
        addr += chunk * PAGE;
        pages -= chunk;
    }
}

/// Allocates exactly `pages` zeroed pages, returning the tail the buddy allocator rounded up.
fn alloc_exact<P: Platform + ?Sized>(p: &P, pages: usize) -> Option<usize> {
    let rounded = pages.checked_next_power_of_two()?;
    let addr = p.alloc_pages(rounded)?;
    // SAFETY: the tail of the block is ours and unused.
    unsafe {
        free_range(p, addr + pages * PAGE, rounded - pages);
        zero(addr, pages * PAGE);
    }
    Some(addr)
}

impl State {
    /// Bytes of `[start, end)` covered by tracked mappings.
    fn covered(&self, start: usize, end: usize) -> usize {
        self.maps[..self.count]
            .iter()
            .map(|m| m.end().min(end).saturating_sub(m.start.max(start)))
            .sum()
    }

    fn insert(&mut self, start: usize, pages: usize) -> bool {
        if self.count == MAX_MAPPINGS {
            return false;
        }
        self.maps[self.count] = Mapping { start, pages };
        self.count += 1;
        true
    }

    /// Removes `[start, end)` from the table and returns it to the allocator.
    /// The range must be fully covered, and the table needs room for a split.
    #[allow(clippy::many_single_char_names)]
    fn remove<P: Platform + ?Sized>(&mut self, p: &P, start: usize, end: usize) {
        let mut i = 0;
        while i < self.count {
            let m = self.maps[i];
            let (lo, hi) = (m.start.max(start), m.end().min(end));
            if lo >= hi {
                i += 1;
                continue;
            }
            // SAFETY: `[lo, hi)` is tracked, so the shim owns it.
            unsafe { free_range(p, lo, (hi - lo) / PAGE) };
            let left = (lo > m.start).then(|| Mapping { start: m.start, pages: (lo - m.start) / PAGE });
            let right = (hi < m.end()).then(|| Mapping { start: hi, pages: (m.end() - hi) / PAGE });
            match (left, right) {
                (Some(l), Some(r)) => {
                    self.maps[i] = l;
                    self.maps[self.count] = r;
                    self.count += 1;
                }
                (Some(x), None) | (None, Some(x)) => self.maps[i] = x,
                (None, None) => {
                    self.count -= 1;
                    self.maps[i] = self.maps[self.count];
                    continue;
                }
            }
            i += 1;
        }
    }
}

impl MemState {
    /// An empty state.
    #[must_use]
    #[allow(clippy::large_stack_arrays)] // const-evaluated into a static
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(State {
                maps: [Mapping { start: 0, pages: 0 }; MAX_MAPPINGS],
                count: 0,
                brk_base: 0,
                brk_pages: 0,
                brk_cur: 0,
                brk_failed: false,
            }),
        }
    }

    /// Anonymous `mmap`. Returns the address or a positive errno.
    ///
    /// # Errors
    /// `EINVAL` for bad arguments, `ENODEV` for file mappings, `ENOMEM` when out of memory.
    pub fn mmap<P: Platform + ?Sized>(&self, p: &P, addr: usize, len: usize, flags: usize) -> Result<usize, i32> {
        if len == 0 {
            return Err(EINVAL);
        }
        if flags & MAP_ANONYMOUS == 0 {
            return Err(ENODEV);
        }
        let pages = len.checked_add(PAGE - 1).ok_or(ENOMEM)? / PAGE;
        let mut st = self.inner.lock();
        if flags & MAP_FIXED != 0 {
            // Only replacing part of an existing anonymous mapping is possible.
            let end = addr.checked_add(pages * PAGE).ok_or(EINVAL)?;
            if addr % PAGE != 0 {
                return Err(EINVAL);
            }
            if st.covered(addr, end) != end - addr {
                return Err(ENOMEM);
            }
            // SAFETY: the range is tracked, so we own it.
            unsafe { zero(addr, end - addr) };
            return Ok(addr);
        }
        let base = alloc_exact(p, pages).ok_or(ENOMEM)?;
        if !st.insert(base, pages) {
            // SAFETY: just allocated, never handed out.
            unsafe { free_range(p, base, pages) };
            return Err(ENOMEM);
        }
        Ok(base)
    }

    /// `munmap` of any page-aligned range inside tracked mappings.
    ///
    /// # Errors
    /// `EINVAL` for unaligned or unowned ranges, `ENOMEM` if the table cannot split.
    pub fn munmap<P: Platform + ?Sized>(&self, p: &P, addr: usize, len: usize) -> Result<(), i32> {
        if addr % PAGE != 0 || len == 0 {
            return Err(EINVAL);
        }
        let end = addr.checked_add(len.div_ceil(PAGE) * PAGE).ok_or(EINVAL)?;
        let mut st = self.inner.lock();
        if st.covered(addr, end) != end - addr {
            return Err(EINVAL);
        }
        if st.count + 1 >= MAX_MAPPINGS {
            return Err(ENOMEM);
        }
        st.remove(p, addr, end);
        Ok(())
    }

    /// `mremap` that shrinks in place or moves.
    ///
    /// # Errors
    /// `EINVAL` for bad ranges or flags, `ENOMEM` when moving is not allowed or fails.
    pub fn mremap<P: Platform + ?Sized>(
        &self,
        p: &P,
        old: usize,
        old_len: usize,
        new_len: usize,
        flags: usize,
    ) -> Result<usize, i32> {
        if old % PAGE != 0 || old_len == 0 || new_len == 0 {
            return Err(EINVAL);
        }
        let old_pages = old_len.div_ceil(PAGE);
        let new_pages = new_len.checked_add(PAGE - 1).ok_or(ENOMEM)? / PAGE;
        if new_pages <= old_pages {
            if new_pages < old_pages {
                self.munmap(p, old + new_pages * PAGE, (old_pages - new_pages) * PAGE)?;
            }
            return Ok(old);
        }
        if flags & MREMAP_MAYMOVE == 0 || flags & !MREMAP_MAYMOVE != 0 {
            return Err(ENOMEM);
        }
        let mut st = self.inner.lock();
        if st.covered(old, old + old_pages * PAGE) != old_pages * PAGE {
            return Err(EINVAL);
        }
        if st.count + 2 >= MAX_MAPPINGS {
            return Err(ENOMEM);
        }
        let new = alloc_exact(p, new_pages).ok_or(ENOMEM)?;
        // SAFETY: `old` is tracked and `new` is freshly allocated; they do not overlap.
        unsafe {
            core::ptr::copy_nonoverlapping(
                core::ptr::with_exposed_provenance::<u8>(old),
                core::ptr::with_exposed_provenance_mut::<u8>(new),
                old_pages * PAGE,
            );
        }
        st.insert(new, new_pages);
        st.remove(p, old, old + old_pages * PAGE);
        Ok(new)
    }

    /// `brk`. Returns the new break, or the current one if the request cannot be met.
    /// `brk(0)` returns the current break, or 0 if no arena could be reserved.
    pub fn brk<P: Platform + ?Sized>(&self, p: &P, requested: usize) -> usize {
        let mut st = self.inner.lock();
        if st.brk_base == 0 && !st.brk_failed {
            let mut pages = BRK_MAX_PAGES;
            while pages >= BRK_MIN_PAGES {
                if let Some(base) = p.alloc_pages(pages) {
                    st.brk_base = base;
                    st.brk_cur = base;
                    st.brk_pages = pages;
                    break;
                }
                pages /= 2;
            }
            st.brk_failed = st.brk_base == 0;
        }
        if st.brk_base == 0 {
            return 0;
        }
        let limit = st.brk_base + st.brk_pages * PAGE;
        if requested < st.brk_base || requested > limit {
            return st.brk_cur;
        }
        if requested > st.brk_cur {
            // SAFETY: `[brk_cur, requested)` is inside our arena.
            unsafe { zero(st.brk_cur, requested - st.brk_cur) };
        }
        st.brk_cur = requested;
        requested
    }
}
