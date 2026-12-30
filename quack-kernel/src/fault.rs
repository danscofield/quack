//! Fault decoding and reporting for unrecoverable exceptions.
//!
//! The vectors in `arch.rs` call [`report_and_halt`], which prints the fault
//! type, `ESR_EL1`, `FAR_EL1`, and `ELR_EL1` (the program counter of the
//! faulting instruction) on the console and then parks the core in a `wfi` loop.

use core::fmt;

/// Which of the 16 vector entries was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorKind(pub u8);

impl fmt::Display for VectorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let group = match self.0 / 4 {
            0 => "current EL, SP_EL0",
            1 => "current EL, SP_ELx",
            2 => "lower EL, AArch64",
            _ => "lower EL, AArch32",
        };
        let ty = match self.0 % 4 {
            0 => "synchronous",
            1 => "IRQ",
            2 => "FIQ",
            _ => "SError",
        };
        write!(f, "{ty} ({group})")
    }
}

/// Human-readable exception class from `ESR_EL1.EC`.
#[must_use]
pub const fn exception_class_name(ec: u8) -> &'static str {
    match ec {
        0x00 => "unknown reason",
        0x07 => "FP/SIMD access trap",
        0x0E => "illegal execution state",
        0x15 => "SVC (AArch64)",
        0x18 => "trapped system register access",
        0x20 => "instruction abort (lower EL)",
        0x21 => "instruction abort",
        0x22 => "PC alignment fault",
        0x24 => "data abort (lower EL)",
        0x25 => "data abort",
        0x26 => "SP alignment fault",
        0x2F => "SError",
        0x30 | 0x31 => "breakpoint",
        0x32 | 0x33 => "software step",
        0x34 | 0x35 => "watchpoint",
        0x3C => "BRK instruction",
        _ => "other exception",
    }
}

/// Short text for the data/instruction fault status code (`ISS[5:0]`).
#[must_use]
pub const fn fault_status_name(fsc: u8) -> &'static str {
    match fsc {
        0x00..=0x03 => "address size fault",
        0x04..=0x07 => "translation fault",
        0x08..=0x0B => "access flag fault",
        0x0C..=0x0F => "permission fault",
        0x10 => "synchronous external abort",
        0x21 => "alignment fault",
        0x30 => "TLB conflict abort",
        _ => "other fault",
    }
}

/// Snapshot of the exception syndrome registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultInfo {
    /// Vector entry taken.
    pub kind: VectorKind,
    /// `ESR_EL1`.
    pub esr: u64,
    /// `FAR_EL1`.
    pub far: u64,
    /// `ELR_EL1`.
    pub elr: u64,
    /// Core index.
    pub core: usize,
}

impl FaultInfo {
    /// Exception class, `ESR_EL1[31:26]`.
    #[must_use]
    pub const fn ec(&self) -> u8 {
        ((self.esr >> 26) & 0x3F) as u8
    }

    /// Whether `FAR_EL1` holds a meaningful address for this class.
    #[must_use]
    pub const fn far_valid(&self) -> bool {
        matches!(self.ec(), 0x20 | 0x21 | 0x22 | 0x24 | 0x25 | 0x26 | 0x34 | 0x35)
    }
}

impl FaultInfo {
    /// Owner core when this is a data abort whose `FAR_EL1` lies in a guard page.
    #[must_use]
    pub fn stack_overflow(&self, stack_start: usize) -> Option<usize> {
        if !matches!(self.ec(), 0x24 | 0x25) {
            return None;
        }
        let far = usize::try_from(self.far).ok()?;
        crate::percpu::guard_owner(stack_start, far)
    }
}

/// Display wrapper printed by `report_and_halt` for a guard page fault.
#[derive(Debug)]
pub struct StackOverflowReport<'a> {
    info: &'a FaultInfo,
    owner: usize,
}

impl<'a> StackOverflowReport<'a> {
    /// Wraps `info` for a fault in the guard page of core `owner`.
    #[must_use]
    pub const fn new(info: &'a FaultInfo, owner: usize) -> Self {
        Self { info, owner }
    }
}

impl fmt::Display for StackOverflowReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let i = self.info;
        writeln!(
            f,
            "\n*** FATAL: stack overflow on core {} (guard page of core {} hit)",
            i.core, self.owner
        )?;
        writeln!(f, "    FAR_EL1 = {:#018x} (guard page)", i.far)?;
        writeln!(f, "    ELR_EL1 = {:#018x}", i.elr)?;
        writeln!(f, "    ESR_EL1 = {:#018x}", i.esr)?;
        writeln!(f, "    halting core {}", i.core)
    }
}

impl fmt::Display for FaultInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "\n*** FATAL: {} on core {}", self.kind, self.core)?;
        write!(f, "    {}", exception_class_name(self.ec()))?;
        if matches!(self.ec(), 0x20 | 0x21 | 0x24 | 0x25) {
            write!(f, ", {}", fault_status_name((self.esr & 0x3F) as u8))?;
            if matches!(self.ec(), 0x24 | 0x25) {
                let wnr = (self.esr >> 6) & 1 == 1;
                write!(f, " on {}", if wnr { "write" } else { "read" })?;
            }
        }
        writeln!(f)?;
        writeln!(f, "    ESR_EL1 = {:#018x}", self.esr)?;
        if self.far_valid() {
            writeln!(f, "    FAR_EL1 = {:#018x}", self.far)?;
        } else {
            writeln!(f, "    FAR_EL1 = {:#018x} (not valid for this class)", self.far)?;
        }
        writeln!(f, "    ELR_EL1 = {:#018x}", self.elr)?;
        writeln!(f, "    halting core {}", self.core)
    }
}

/// Prints `info` on the console, bypassing its lock, and parks the core.
pub fn report_and_halt(info: &FaultInfo) -> ! {
    match info.stack_overflow(stack_start()) {
        Some(owner) => crate::console::CONSOLE
            .write_fmt_fault(format_args!("{}", StackOverflowReport::new(info, owner))),
        None => crate::console::CONSOLE.write_fmt_fault(format_args!("{info}")),
    }
    halt()
}

/// Address of the first per-core stack slot.
#[cfg(all(target_arch = "aarch64", not(test)))]
fn stack_start() -> usize {
    unsafe extern "C" {
        static __stack_start: u8;
    }
    core::ptr::addr_of!(__stack_start) as usize
}

/// Host builds have no linker symbol; no address is a guard page.
#[cfg(any(not(target_arch = "aarch64"), test))]
fn stack_start() -> usize {
    usize::MAX
}

/// Masks all interrupts and waits forever.
pub fn halt() -> ! {
    loop {
        #[cfg(all(target_arch = "aarch64", not(test)))]
        // SAFETY: masking DAIF and `wfi` have no memory effects.
        unsafe {
            core::arch::asm!("msr daifset, #0xf", "wfi", options(nomem, nostack));
        }
        #[cfg(any(not(target_arch = "aarch64"), test))]
        core::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_abort_report_has_all_registers() {
        // EC=0x25 (data abort, same EL), WnR=1, DFSC=0x05 (translation fault level 1).
        let info = FaultInfo {
            kind: VectorKind(4),
            esr: (0x25 << 26) | (1 << 25) | (1 << 6) | 0x05,
            far: 0xdead_beef,
            elr: 0x4020_1234,
            core: 3,
        };
        let s = format!("{info}");
        assert!(s.contains("synchronous (current EL, SP_ELx) on core 3"), "{s}");
        assert!(s.contains("data abort, translation fault on write"), "{s}");
        assert!(s.contains("ESR_EL1"), "{s}");
        assert!(s.contains("FAR_EL1 = 0x00000000deadbeef"), "{s}");
        assert!(s.contains("ELR_EL1 = 0x0000000040201234"), "{s}");
    }

    #[test]
    fn guard_fault_is_classified_and_reported() {
        use crate::percpu::STACK_SIZE;
        let base = 0x4000_0000usize;
        let esr = (0x25 << 26) | 0x07;
        let mk = |far: usize, core, esr| FaultInfo {
            kind: VectorKind(4),
            esr,
            far: far as u64,
            elr: 0x1234,
            core,
        };
        let hit = mk(base + 2 * STACK_SIZE + 8, 3, esr);
        assert_eq!(hit.stack_overflow(base), Some(2));
        let s = format!("{}", StackOverflowReport::new(&hit, 2));
        assert!(s.contains("stack overflow on core 3 (guard page of core 2 hit)"), "{s}");
        assert!(s.contains("halting core 3") && s.contains("ELR_EL1") && s.contains("ESR_EL1"), "{s}");
        assert_eq!(mk(base + STACK_SIZE - 8, 0, esr).stack_overflow(base), None);
        assert_eq!(mk(base + 8, 0, 0x3C << 26).stack_overflow(base), None);
    }

    #[test]
    fn far_flagged_invalid_for_brk() {
        let info = FaultInfo { kind: VectorKind(4), esr: 0x3C << 26, far: 0, elr: 0x10, core: 0 };
        assert!(!info.far_valid());
        assert!(format!("{info}").contains("not valid"));
    }

    mod prop_report {
        use super::*;
        use crate::percpu::{guard_range, MAX_CORES};
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            // Feature: stack-guard-pages, Property 3: Overflow report content
            // **Validates: Requirements 3.1, 3.2, 3.3**
            #[test]
            fn overflow_report_content(
                stack_start in (0usize..0x1_0000_0000usize).prop_map(|p| p & !0xFFF),
                owner in 0..MAX_CORES,
                guard_off in 0usize..crate::percpu::GUARD_SIZE,
                core in 0..MAX_CORES,
                ec in prop::sample::select(vec![0x24u64, 0x25]),
                iss in 0u64..(1 << 25),
                elr in any::<u64>(),
            ) {
                let far = guard_range(stack_start, owner).start + guard_off;
                let info = FaultInfo {
                    kind: VectorKind(4),
                    esr: (ec << 26) | iss,
                    far: far as u64,
                    elr,
                    core,
                };
                prop_assert_eq!(info.stack_overflow(stack_start), Some(owner));
                let s = format!("{}", StackOverflowReport::new(&info, owner));
                prop_assert!(s.contains("stack overflow"), "{}", s);
                prop_assert!(s.contains(&format!("guard page of core {owner} hit")), "{}", s);
                prop_assert!(s.contains(&format!("{:#018x}", far as u64)), "{}", s);
                prop_assert!(s.contains(&format!("{elr:#018x}")), "{}", s);
                prop_assert!(s.contains(&format!("stack overflow on core {core} ")), "{}", s);
                prop_assert!(s.contains(&format!("halting core {core}")), "{}", s);
            }
        }
    }

    mod prop_non_guard {
        use super::*;
        use crate::percpu::{guard_owner, MAX_CORES, STACK_SIZE};
        use proptest::prelude::*;

        /// Mirrors the report selection in `report_and_halt`.
        fn render(info: &FaultInfo, stack_start: usize) -> String {
            match info.stack_overflow(stack_start) {
                Some(owner) => format!("{}", StackOverflowReport::new(info, owner)),
                None => format!("{info}"),
            }
        }

        fn info(esr: u64, far: u64, elr: u64, core: usize, kind: u8) -> FaultInfo {
            FaultInfo { kind: VectorKind(kind), esr, far, elr, core }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            // Feature: stack-guard-pages, Property 4: Non-guard faults are reported as before
            // **Validates: Requirements 3.5**
            #[test]
            fn far_outside_guards_is_reported_as_before(
                start_pages in 0usize..1024,
                far_off in prop_oneof![
                    0usize..(MAX_CORES + 2) * STACK_SIZE,
                    any::<usize>(),
                ],
                ec in prop_oneof![Just(0x24u64), Just(0x25u64)],
                iss in 0u64..(1 << 25),
                elr in any::<u64>(),
                core in 0usize..MAX_CORES,
                kind in 0u8..16,
            ) {
                let start = start_pages * STACK_SIZE;
                let far = start.wrapping_add(far_off);
                prop_assume!(guard_owner(start, far).is_none());
                let i = info((ec << 26) | iss, far as u64, elr, core, kind);
                prop_assert_eq!(i.stack_overflow(start), None);
                let s = render(&i, start);
                prop_assert_eq!(&s, &format!("{i}"));
                prop_assert!(!s.contains("stack overflow"));
            }

            // Feature: stack-guard-pages, Property 4: Non-guard faults are reported as before
            // **Validates: Requirements 3.5**
            #[test]
            fn non_data_abort_is_reported_as_before(
                start_pages in 0usize..1024,
                far_off in 0usize..(MAX_CORES + 2) * STACK_SIZE,
                ec in (0u64..0x40).prop_filter("not a data abort", |e| !matches!(e, 0x24 | 0x25)),
                iss in 0u64..(1 << 25),
                elr in any::<u64>(),
                core in 0usize..MAX_CORES,
                kind in 0u8..16,
            ) {
                // FAR may point into a guard page; the class alone rules out an overflow report.
                let start = start_pages * STACK_SIZE;
                let i = info((ec << 26) | iss, (start + far_off) as u64, elr, core, kind);
                prop_assert_eq!(i.stack_overflow(start), None);
                let s = render(&i, start);
                prop_assert_eq!(&s, &format!("{i}"));
                prop_assert!(!s.contains("stack overflow"));
            }
        }
    }
}
