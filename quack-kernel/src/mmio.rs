//! Device register accessors that compile to one plain load or store.
//!
//! Hypervisors that emulate devices (the Nitro GIC, PCI ECAM and UART on
//! Graviton, KVM) decode a trapped access from the data abort syndrome. Loads
//! and stores with base writeback, and `ldp`/`stp` pairs, report no syndrome
//! (`ESR_EL1.ISV` = 0), so the hypervisor cannot emulate them and injects a
//! synchronous external abort. `read_volatile`/`write_volatile` leave the
//! instruction choice to LLVM, which may pick those forms, so aarch64 builds
//! use inline asm with a single `[Xn]` addressing mode instead (as Linux
//! `readl`/`writel` do). Other targets (host tests) use volatile accesses.
//!
//! # Safety
//! Every function requires `addr` to be a mapped device register, naturally
//! aligned for the access width, that stays mapped for the call.

macro_rules! accessors {
    ($($read:ident, $write:ident, $t:ty, $ld:literal, $st:literal;)*) => {$(
        /// Reads the register at `addr` with one load of its width.
        ///
        /// # Safety
        /// See the module documentation.
        #[inline(always)]
        #[must_use]
        pub unsafe fn $read(addr: u64) -> $t {
            #[cfg(target_arch = "aarch64")]
            {
                let v: u64;
                // SAFETY: the caller guarantees a mapped, aligned register.
                unsafe { core::arch::asm!($ld, v = out(reg) v, a = in(reg) addr, options(nostack, preserves_flags)) };
                v as $t
            }
            #[cfg(not(target_arch = "aarch64"))]
            // SAFETY: the caller guarantees a mapped, aligned register.
            unsafe { core::ptr::read_volatile(addr as *const $t) }
        }
        /// Writes `v` to the register at `addr` with one store of its width.
        ///
        /// # Safety
        /// See the module documentation.
        #[inline(always)]
        pub unsafe fn $write(addr: u64, v: $t) {
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the caller guarantees a mapped, aligned register.
            unsafe { core::arch::asm!($st, v = in(reg) u64::from(v), a = in(reg) addr, options(nostack, preserves_flags)) };
            #[cfg(not(target_arch = "aarch64"))]
            // SAFETY: the caller guarantees a mapped, aligned register.
            unsafe { core::ptr::write_volatile(addr as *mut $t, v) };
        }
    )*};
}

accessors! {
    read8, write8, u8, "ldrb {v:w}, [{a}]", "strb {v:w}, [{a}]";
    read16, write16, u16, "ldrh {v:w}, [{a}]", "strh {v:w}, [{a}]";
    read32, write32, u32, "ldr {v:w}, [{a}]", "str {v:w}, [{a}]";
    read64, write64, u64, "ldr {v}, [{a}]", "str {v}, [{a}]";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_each_width() {
        let mut cell = [0u64; 1];
        let a = cell.as_mut_ptr() as u64;
        // SAFETY: `a` points at a live, 8-aligned u64.
        unsafe {
            write64(a, 0x1122_3344_5566_7788);
            assert_eq!(read64(a), 0x1122_3344_5566_7788);
            write32(a, 0xAABB_CCDD);
            assert_eq!(read32(a), 0xAABB_CCDD);
            write16(a, 0x1234);
            assert_eq!(read16(a), 0x1234);
            write8(a, 0x5A);
            assert_eq!(read8(a), 0x5A);
        }
    }
}
