//! Pure memory-layout logic for MMU and heap setup (host-testable).
use quack_boot::{MemoryRegion, MemoryRegionKind};
use core::fmt;
use quack_mem::page_table::MapError;
use quack_mem::{MAX_REGIONS, Region};

use crate::percpu::{GUARD_SIZE, MAX_CORES, STACK_SIZE};

const MIB2: u64 = 2 << 20;
const GIB: u64 = 1 << 30;
const GIB512: u64 = 512 << 30;

/// Converts `Usable` entries of the boot memory map into allocator regions.
///
/// Empty entries are skipped. At most [`MAX_REGIONS`] regions are written to
/// `out`; the return value is the number written.
pub fn usable_regions(map: &[MemoryRegion], out: &mut [Region; MAX_REGIONS]) -> usize {
    let mut n = 0;
    for r in map {
        if r.kind != MemoryRegionKind::Usable || r.len == 0 || n == MAX_REGIONS {
            continue;
        }
        // Shrink to whole pages so the allocator and page tables agree.
        let start = r.start.next_multiple_of(4096);
        let end = (r.start.saturating_add(r.len)) & !4095;
        if let (Ok(start), Ok(len)) = (usize::try_from(start), usize::try_from(end.saturating_sub(start))) {
            if len != 0 {
                out[n] = Region { start, len };
                n += 1;
            }
        }
    }
    n
}

/// Upper bound on the translation tables needed to map a range of `len`
/// bytes at any page-aligned address (excluding the root).
#[must_use]
pub const fn tables_for_range(len: u64) -> u64 {
    len.div_ceil(MIB2) + 1 + len.div_ceil(GIB) + 1 + len.div_ceil(GIB512) + 1
}

/// Upper bound on the table pool size, including the root, for the given
/// range lengths.
#[must_use]
pub fn pool_tables(lens: impl IntoIterator<Item = u64>) -> u64 {
    1 + lens.into_iter().map(tables_for_range).sum::<u64>()
}

/// Index of the largest region, or `None` if `regions` is empty.
#[must_use]
pub fn largest(regions: &[Region]) -> Option<usize> {
    regions.iter().enumerate().max_by_key(|(_, r)| r.len).map(|(i, _)| i)
}

/// Finds `len` bytes (a multiple of 4 KiB) for the page-table pool inside `regions`, avoiding
/// every 4 KiB page listed in `avoid` (sorted ascending). The firmware's live translation
/// tables sit in memory the map reports as usable, and the kernel runs on them while it
/// builds its own, so the pool must not overwrite them.
///
/// Tries region `prefer` first, then the others in order, taking the lowest fitting
/// address. Returns `(region index, start)`.
#[must_use]
pub fn place_pool(regions: &[Region], prefer: usize, len: u64, avoid: &[u64]) -> Option<(usize, u64)> {
    let order = core::iter::once(prefer).chain((0..regions.len()).filter(move |&i| i != prefer));
    for i in order {
        let r = regions.get(i)?;
        let end = r.start as u64 + r.len as u64;
        let mut c = r.start as u64;
        while c.checked_add(len).is_some_and(|e| e <= end) {
            // The first avoided page at or after `c`.
            let k = avoid.partition_point(|&p| p < c);
            match avoid.get(k) {
                Some(&p) if p < c + len => c = p + 4096,
                _ => return Some((i, c)),
            }
        }
    }
    None
}

/// `[start, end)` minus the guard pages of all [`MAX_CORES`] stack slots, as
/// ascending, non-empty `(start, end)` segments.
///
/// With page-aligned `start`, `end` and `stack_start`, every segment is page-aligned.
/// Guards outside the range are ignored; a guard that overlaps a bound trims it.
pub fn data_segments(start: u64, end: u64, stack_start: u64) -> impl Iterator<Item = (u64, u64)> {
    let mut cur = start;
    let mut core = 0usize;
    core::iter::from_fn(move || {
        while cur < end && core < MAX_CORES {
            let g = stack_start + (core * STACK_SIZE) as u64;
            let g_end = g + GUARD_SIZE as u64;
            core += 1;
            if g_end <= cur {
                continue;
            }
            if g >= end {
                core = MAX_CORES;
                break;
            }
            let seg = (cur, g);
            cur = g_end;
            if seg.0 < seg.1 {
                return Some(seg);
            }
        }
        if cur < end {
            let seg = (cur, end);
            cur = end;
            return Some(seg);
        }
        None
    })
}

/// Text of the fatal message for a failed mapping. Pure, so a host test can check it.
#[derive(Debug)]
pub struct MapFailure<'a> {
    pub what: &'a str,
    pub start: u64,
    pub len: u64,
    pub err: MapError,
}

impl fmt::Display for MapFailure<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot map {} {:#x}+{:#x}: {:?}", self.what, self.start, self.len, self.err)
    }
}

/// Text of the fatal message for a guard page found mapped after the tables were built.
#[derive(Debug)]
pub struct GuardMapped {
    pub addr: u64,
    pub core: usize,
}

impl fmt::Display for GuardMapped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stack guard page {:#x} of core {} is mapped", self.addr, self.core)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_mem::page_table::{MemType, PageTable, PageTableBuilder, Perm};

    fn mr(start: u64, len: u64, kind: MemoryRegionKind) -> MemoryRegion {
        MemoryRegion { start, len, kind }
    }

    #[test]
    fn converts_only_usable_regions() {
        let map = [
            mr(0x4000_0000, 0x20_0000, MemoryRegionKind::Reserved),
            mr(0x4020_0000, 0x10_0000, MemoryRegionKind::KernelImage),
            mr(0x4030_0000, 0x1000_0000, MemoryRegionKind::Usable),
            mr(0x5000_0000, 0, MemoryRegionKind::Usable),
            mr(0x6000_0000, 0x2000, MemoryRegionKind::Usable),
        ];
        let mut out = [Region { start: 0, len: 0 }; MAX_REGIONS];
        let n = usable_regions(&map, &mut out);
        assert_eq!(n, 2);
        assert_eq!(out[0], Region { start: 0x4030_0000, len: 0x1000_0000 });
        assert_eq!(out[1], Region { start: 0x6000_0000, len: 0x2000 });
    }

    #[test]
    fn region_count_is_capped() {
        let map = [mr(0x1000, 0x1000, MemoryRegionKind::Usable); MAX_REGIONS + 3];
        let mut out = [Region { start: 0, len: 0 }; MAX_REGIONS];
        assert_eq!(usable_regions(&map, &mut out), MAX_REGIONS);
    }

    #[test]
    fn pool_bound_is_sufficient_for_unaligned_ranges() {
        let ranges: [(u64, u64); 4] = [
            (0x4020_0000, 0x1000),
            (0x4020_1000, 0x2000),
            (0x4040_0000, 0x4000_0000 + 0x3000),
            (0xFF_FFFF_F000, 0x2000),
        ];
        let n = pool_tables(ranges.iter().map(|r| r.1)) as usize;
        let mut pool = std::vec![PageTable::EMPTY; n];
        let mut b = PageTableBuilder::new(&mut pool).unwrap();
        for (s, l) in ranges {
            b.map(s, l, Perm::RW, MemType::Normal).unwrap();
        }
    }

    #[test]
    fn pool_skips_firmware_tables() {
        let r = [Region { start: 0x1000, len: 0x3000 }, Region { start: 0x10_0000, len: 0x10_0000 }];
        // Free run in the preferred region.
        assert_eq!(place_pool(&r, 1, 0x4000, &[]), Some((1, 0x10_0000)));
        // Avoided pages push the pool past them.
        assert_eq!(place_pool(&r, 1, 0x4000, &[0x10_1000, 0x10_5000]), Some((1, 0x10_6000)));
        // Falls back to another region when the preferred one has no gap.
        let avoid: std::vec::Vec<u64> = (0x10_0000..0x20_0000).step_by(0x2000).collect();
        assert_eq!(place_pool(&r, 1, 0x2000, &avoid), Some((0, 0x1000)));
        assert_eq!(place_pool(&r, 1, 0x4000, &avoid), None);
    }

    #[test]
    fn data_segments_skip_every_guard() {
        let s = 0x4010_0000u64;
        let end = s + (MAX_CORES * STACK_SIZE) as u64 + 0x3000;
        let segs: std::vec::Vec<_> = data_segments(s - 0x2000, end, s).collect();
        assert_eq!(segs.len(), MAX_CORES + 1);
        assert_eq!(segs[0], (s - 0x2000, s));
        assert_eq!(segs[1], (s + GUARD_SIZE as u64, s + STACK_SIZE as u64));
        assert_eq!(segs[MAX_CORES], (s + ((MAX_CORES - 1) * STACK_SIZE + GUARD_SIZE) as u64, end));
        // No guards in range: one segment.
        assert_eq!(data_segments(0x1000, 0x5000, s).collect::<std::vec::Vec<_>>(), [(0x1000, 0x5000)]);
        // Range entirely inside a guard: nothing.
        assert_eq!(data_segments(s, s + GUARD_SIZE as u64, s).count(), 0);
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        const PAGE: u64 = 4096;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            // Feature: stack-guard-pages, Property 2
            // Mapped segments partition the data range minus guards.
            // **Validates: Requirements 2.1, 2.2, 2.3**
            #[test]
            fn segments_partition_range_minus_guards(
                stack_page in 0u64..20_000,
                start_page in 0u64..30_000,
                len_pages in 0u64..30_000,
            ) {
                let stack_start = stack_page * PAGE;
                let start = start_page * PAGE;
                let end = start + len_pages * PAGE;
                let segs: std::vec::Vec<(u64, u64)> = data_segments(start, end, stack_start).collect();

                let guards: std::vec::Vec<(u64, u64)> = (0..MAX_CORES)
                    .map(|n| {
                        let g = stack_start + (n * STACK_SIZE) as u64;
                        (g, g + GUARD_SIZE as u64)
                    })
                    .collect();

                // Page-aligned, non-empty, inside the range.
                for &(s, e) in &segs {
                    prop_assert_eq!(s % PAGE, 0);
                    prop_assert_eq!(e % PAGE, 0);
                    prop_assert!(s < e);
                    prop_assert!(start <= s && e <= end);
                }
                // Ascending and pairwise disjoint.
                for w in segs.windows(2) {
                    prop_assert!(w[0].1 <= w[1].0);
                }
                // No segment intersects any guard page.
                for &(s, e) in &segs {
                    for &(gs, ge) in &guards {
                        prop_assert!(e <= gs || ge <= s, "segment {:#x}..{:#x} hits guard {:#x}", s, e, gs);
                    }
                }
                // Every non-guard page of the range is covered exactly once: segments are
                // disjoint and inside the range, so the page counts must match.
                let guard_pages_in_range = guards
                    .iter()
                    .filter(|&&(gs, ge)| start <= gs && ge <= end)
                    .count() as u64
                    * (GUARD_SIZE as u64 / PAGE);
                let covered: u64 = segs.iter().map(|&(s, e)| (e - s) / PAGE).sum();
                prop_assert_eq!(covered, len_pages - guard_pages_in_range);
            }
        }
    }

    #[test]
    fn map_failure_message_names_the_failing_range() {
        use std::string::ToString;
        // One table is the root only, so the first mapping needs more tables than the pool has.
        let mut pool = std::vec![PageTable::EMPTY; 1];
        let mut b = PageTableBuilder::new(&mut pool).unwrap();
        let s = 0x4010_0000u64;
        let end = s + (MAX_CORES * STACK_SIZE) as u64 + 0x3000;
        let (seg, seg_end) = data_segments(s - 0x2000, end, s).next().unwrap();
        let err = b.map(seg, seg_end - seg, Perm::RW, MemType::Normal).unwrap_err();
        assert_eq!(err, MapError::OutOfTables);
        let msg = MapFailure { what: "kernel data", start: seg, len: seg_end - seg, err }.to_string();
        assert_eq!(msg, "cannot map kernel data 0x400fe000+0x2000: OutOfTables");
    }
    #[test]
    fn guard_mapped_message_names_address_and_core() {
        use std::string::ToString;
        let msg = GuardMapped { addr: 0x4010_0000, core: 3 }.to_string();
        assert_eq!(msg, "stack guard page 0x40100000 of core 3 is mapped");
    }
    #[test]
    fn largest_picks_biggest() {
        let r = [Region { start: 0, len: 1 }, Region { start: 9, len: 5 }, Region { start: 20, len: 2 }];
        assert_eq!(largest(&r), Some(1));
        assert_eq!(largest(&[]), None);
    }
}
