//! Per-core data and stack layout.
//!
//! Each core owns one stack of [`STACK_SIZE`] bytes in the `.stacks` section
//! (see `linker.ld`). `TPIDR_EL1` holds a pointer to the core's [`PerCpu`].

use core::ops::Range;
use core::sync::atomic::AtomicBool;

/// Maximum number of cores. Matches `MAX_CORES` in `linker.ld`.
pub const MAX_CORES: usize = 192;
/// Per-core stack size in bytes. Matches `STACK_SIZE` in `linker.ld`.
///
/// 256 KiB: a QUIC/TLS handshake (`BoringSSL` under quiche) on core 0 overran the
/// earlier 64 KiB into `.bss`, which sits directly below the stacks.
pub const STACK_SIZE: usize = 0x40000;

/// Page size. The guard page is one page.
pub const PAGE_SIZE: usize = 4096;
/// Unmapped guard at the low end of each stack slot.
pub const GUARD_SIZE: usize = PAGE_SIZE;
/// Emergency stack size per core. Matches `ESTACK_SIZE` in `linker.ld`.
pub const ESTACK_SIZE: usize = 0x4000;
/// A sync exception taken with SP below `guard_end + DANGER_MARGIN` runs on the
/// emergency stack. Covers the 800 byte `save_all` frame plus slack.
pub const DANGER_MARGIN: usize = 1024;

const _: () = assert!(STACK_SIZE % PAGE_SIZE == 0 && STACK_SIZE > GUARD_SIZE + DANGER_MARGIN);
const _: () = assert!(STACK_SIZE.is_power_of_two() && ESTACK_SIZE % 16 == 0);

/// Aligns `T` to 128 bytes so per-core entries of an array never share a cache line.
///
/// Graviton cores use 64-byte lines and can prefetch the adjacent line, so 128 bytes keeps
/// neighbouring cores' writes apart (the same choice as crossbeam on aarch64).
#[derive(Debug, Default)]
#[repr(align(128))]
pub struct CachePadded<T>(pub T);
impl<T> CachePadded<T> {
    /// Wraps `value`.
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}
impl<T> core::ops::Deref for CachePadded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
const _: () = assert!(core::mem::align_of::<CachePadded<u8>>() == 128);

/// Data owned by one core.
#[derive(Debug)]
#[repr(C)]
pub struct PerCpu {
    /// Dense core index, 0 for the boot core.
    pub id: usize,
    /// MPIDR affinity bits of this core.
    pub mpidr: u64,
    /// Set once the core has finished its per-core setup.
    pub online: AtomicBool,
}

impl PerCpu {
    const fn new(id: usize) -> Self {
        Self { id, mpidr: 0, online: AtomicBool::new(false) }
    }
}

/// Address of the top (highest, exclusive) of core `core`'s stack, given the
/// start of the stack area.
#[must_use]
pub const fn stack_top(stack_start: usize, core: usize) -> usize {
    stack_start + (core + 1) * STACK_SIZE
}

/// Lowest address of core `core`'s stack slot (its guard page starts here).
#[must_use]
pub const fn slot_base(stack_start: usize, core: usize) -> usize {
    stack_start + core * STACK_SIZE
}

/// The unmapped guard page of core `core`.
#[must_use]
pub const fn guard_range(stack_start: usize, core: usize) -> Range<usize> {
    let base = slot_base(stack_start, core);
    base..base + GUARD_SIZE
}

/// The usable (mapped) part of core `core`'s slot, above the guard page.
#[must_use]
pub const fn usable_range(stack_start: usize, core: usize) -> Range<usize> {
    let base = slot_base(stack_start, core);
    base + GUARD_SIZE..base + STACK_SIZE
}

/// Core whose guard page contains `addr`.
#[must_use]
pub const fn guard_owner(stack_start: usize, addr: usize) -> Option<usize> {
    let off = addr.wrapping_sub(stack_start);
    if off >= MAX_CORES * STACK_SIZE || off % STACK_SIZE >= GUARD_SIZE {
        None
    } else {
        Some(off / STACK_SIZE)
    }
}

/// Core whose slot has `sp` inside its guard page or its danger margin. This is
/// the check that `sync_current` repeats in assembly.
#[must_use]
pub const fn danger_core(stack_start: usize, sp: usize) -> Option<usize> {
    let off = sp.wrapping_sub(stack_start);
    if off >= MAX_CORES * STACK_SIZE || off % STACK_SIZE >= GUARD_SIZE + DANGER_MARGIN {
        None
    } else {
        Some(off / STACK_SIZE)
    }
}

/// Top (exclusive) of core `core`'s emergency stack, given the start of the
/// emergency stack area.
#[must_use]
pub const fn estack_top(estack_start: usize, core: usize) -> usize {
    estack_start + (core + 1) * ESTACK_SIZE
}

/// Per-core data slots, indexed by core id.
pub static PERCPU: [PerCpu; MAX_CORES] = {
    let mut i = 0;
    let mut out = [const { PerCpu::new(0) }; MAX_CORES];
    while i < MAX_CORES {
        out[i] = PerCpu::new(i);
        i += 1;
    }
    out
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacks_are_disjoint_and_ordered() {
        assert_eq!(stack_top(0x1000, 0), 0x1000 + STACK_SIZE);
        assert_eq!(stack_top(0x1000, 1) - stack_top(0x1000, 0), STACK_SIZE);
        assert_eq!(PERCPU[5].id, 5);
    }

    #[test]
    fn stack_size_is_256_kib() {
        assert_eq!(STACK_SIZE, 256 * 1024);
    }

    #[test]
    fn stack_top_is_slot_base_plus_stack_size() {
        for (start, n) in [(0x1000, 0), (0x1000, 1), (0x4000_0000, 7)] {
            assert_eq!(stack_top(start, n), slot_base(start, n) + STACK_SIZE);
        }
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        // Feature: stack-guard-pages, Property 1: Guard layout round trip
        // **Validates: Requirements 1.1, 1.2, 1.4**
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn guard_layout_round_trip(
                stack_start in 0usize..(1 << 40),
                core in 0usize..MAX_CORES,
                g_off in 0usize..GUARD_SIZE,
                u_off in 0usize..(STACK_SIZE - GUARD_SIZE),
            ) {
                let base = slot_base(stack_start, core);
                let guard = guard_range(stack_start, core);
                let usable = usable_range(stack_start, core);

                prop_assert_eq!(guard.clone(), base..base + GUARD_SIZE);
                prop_assert_eq!(usable.clone(), base + GUARD_SIZE..base + STACK_SIZE);
                prop_assert_eq!(guard.end, usable.start);
                prop_assert_eq!(usable.end, stack_top(stack_start, core));

                prop_assert_eq!(guard_owner(stack_start, guard.start + g_off), Some(core));
                prop_assert_eq!(guard_owner(stack_start, guard.end - 1), Some(core));
                prop_assert_eq!(guard_owner(stack_start, usable.start + u_off), None);
                prop_assert_eq!(guard_owner(stack_start, usable.end - 1), None);
            }

            #[test]
            fn guard_owner_implies_in_guard_range(
                stack_start in 0usize..(1 << 40),
                addr in 0usize..(1 << 41),
            ) {
                if let Some(n) = guard_owner(stack_start, addr) {
                    prop_assert!(n < MAX_CORES);
                    prop_assert!(guard_range(stack_start, n).contains(&addr));
                }
            }
        }

        // Feature: stack-guard-pages, Property 5: Emergency stack selection
        // **Validates: Requirements 4.1, 4.3, 4.4**
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn danger_core_selection(
                stack_start in 0usize..(1 << 40),
                core in 0usize..MAX_CORES,
                off in 0usize..STACK_SIZE,
                below in 1usize..(1 << 20),
                above in 0usize..(1 << 20),
            ) {
                let sp = slot_base(stack_start, core) + off;
                let expected = (off < GUARD_SIZE + DANGER_MARGIN).then_some(core);
                prop_assert_eq!(danger_core(stack_start, sp), expected);

                // Outside the stack area on either side.
                let area_end = stack_start + MAX_CORES * STACK_SIZE;
                prop_assert_eq!(danger_core(stack_start, area_end + above), None);
                if let Some(lo) = stack_start.checked_sub(below) {
                    prop_assert_eq!(danger_core(stack_start, lo), None);
                }
            }

            #[test]
            fn estacks_disjoint_and_outside_stack_area(
                stack_start in 0usize..(1 << 40),
                gap in 0usize..(1 << 20),
                place_above in any::<bool>(),
                a in 0usize..MAX_CORES,
                b in 0usize..MAX_CORES,
            ) {
                let area_end = stack_start + MAX_CORES * STACK_SIZE;
                let total = MAX_CORES * ESTACK_SIZE;
                let below = stack_start.checked_sub(total + gap);
                let estack_start = match below {
                    Some(s) if !place_above => s,
                    _ => area_end + gap,
                };
                let estack_area = estack_start..estack_top(estack_start, MAX_CORES - 1);
                prop_assert!(estack_area.start >= area_end || estack_area.end <= stack_start);

                let ra = estack_top(estack_start, a) - ESTACK_SIZE..estack_top(estack_start, a);
                let rb = estack_top(estack_start, b) - ESTACK_SIZE..estack_top(estack_start, b);
                if a != b {
                    prop_assert!(ra.end <= rb.start || rb.end <= ra.start);
                }
                prop_assert!(ra.start >= estack_area.start && ra.end <= estack_area.end);
                // An emergency stack pointer never reads as a danger zone.
                prop_assert_eq!(danger_core(stack_start, ra.start), None);
                prop_assert_eq!(danger_core(stack_start, ra.end - 1), None);
            }
        }
    }
}
