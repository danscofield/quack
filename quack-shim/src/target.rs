//! Bare-metal binding of the shim to the kernel. AArch64 Linux target only.

use crate::{Platform, Shim, ticks_to_ns};
use core::arch::asm;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU64, Ordering};
use quack_boot::{BootInfo, FLAG_RTC_VALID};
use quack_kernel::console::CONSOLE;
use quack_kernel::mm::HEAP;
use quack_kernel::{fault, kprintln, rng};

static FREQ_HZ: AtomicU64 = AtomicU64::new(0);
static COUNTER_AT_INIT: AtomicU64 = AtomicU64::new(0);
static BOOT_UNIX_NS: AtomicU64 = AtomicU64::new(0);

/// [`Platform`] backed by the kernel's heap, console, CSPRNG, and generic timer.
#[derive(Clone, Copy, Debug, Default)]
pub struct KernelPlatform;

fn counter() -> u64 {
    let v: u64;
    // SAFETY: reads the virtual counter. `isb` orders it against earlier loads.
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

fn counter_freq() -> u64 {
    let v: u64;
    // SAFETY: reading CNTFRQ_EL0 has no side effects.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Records the clock origin and wall-clock time. Call once on the boot core
/// before the first `clock_gettime`.
pub fn init(boot_info: &BootInfo) {
    FREQ_HZ.store(counter_freq(), Ordering::Relaxed);
    COUNTER_AT_INIT.store(counter(), Ordering::Relaxed);
    let unix = if boot_info.flags & FLAG_RTC_VALID != 0 { boot_info.unix_time_at_boot } else { 0 };
    BOOT_UNIX_NS.store(unix.saturating_mul(1_000_000_000), Ordering::Relaxed);
}

/// Makes the generic timer raise a `wfe` event every ~50 µs on the calling
/// core, so timed futex waits notice their deadline. Call on every core.
pub fn enable_event_stream() {
    let ticks = (FREQ_HZ.load(Ordering::Relaxed) / 20_000).max(1);
    let bit = u64::from(ticks.ilog2().min(15));
    let cntkctl: u64;
    // SAFETY: reading CNTKCTL_EL1 has no side effects.
    unsafe { asm!("mrs {}, cntkctl_el1", out(reg) cntkctl, options(nomem, nostack, preserves_flags)) };
    // EVNTEN (bit 2) on, EVNTDIR (bit 3) = 0 (0 to 1 transitions), EVNTI in bits 7:4.
    let v = (cntkctl & !0xfc) | (bit << 4) | (1 << 2);
    // SAFETY: only configures the event stream.
    unsafe { asm!("msr cntkctl_el1, {}", "isb", in(reg) v, options(nomem, nostack, preserves_flags)) };
}

impl Platform for KernelPlatform {
    fn alloc_pages(&self, count: usize) -> Option<usize> {
        HEAP.alloc_pages(count).map(|p| p.as_ptr().expose_provenance())
    }

    unsafe fn free_pages(&self, addr: usize, count: usize) {
        if let Some(p) = NonNull::new(ptr::with_exposed_provenance_mut::<u8>(addr)) {
            // SAFETY: forwarded from the caller.
            unsafe { HEAP.free_pages(p, count) };
        }
    }

    fn monotonic_ns(&self) -> u64 {
        ticks_to_ns(counter().wrapping_sub(COUNTER_AT_INIT.load(Ordering::Relaxed)), FREQ_HZ.load(Ordering::Relaxed))
    }

    fn boot_unix_ns(&self) -> u64 {
        BOOT_UNIX_NS.load(Ordering::Relaxed)
    }

    fn console_write(&self, bytes: &[u8]) {
        CONSOLE.write_bytes(bytes);
    }

    fn getrandom(&self, buf: &mut [u8], flags: u32) -> Result<usize, i32> {
        rng::getrandom(buf, flags)
    }

    fn core_id(&self) -> usize {
        let p: usize;
        // SAFETY: TPIDR_EL1 holds the core's `PerCpu` pointer (set during bring-up),
        // whose first field is the dense core id.
        unsafe {
            asm!("mrs {}, tpidr_el1", out(reg) p, options(nomem, nostack, preserves_flags));
            if p == 0 { 0 } else { *(p as *const usize) }
        }
    }

    fn exit(&self, code: i32) -> ! {
        kprintln!("quack: exit_group({code})");
        fault::halt()
    }

    fn wait_event(&self) {
        // SAFETY: `wfe` has no memory effects.
        unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) };
    }

    fn send_event(&self) {
        // SAFETY: `dsb ish` publishes the preceding stores, then `sev` wakes all cores.
        unsafe { asm!("dsb ish", "sev", options(nomem, nostack, preserves_flags)) };
    }
}

/// The global syscall layer.
pub static SHIM: Shim<KernelPlatform> = Shim::new(KernelPlatform);

/// Entry point that replaces musl's `svc #0` path: `number` is the Linux
/// AArch64 syscall number and `a0..a5` are its arguments. Returns the result or `-errno`.
///
/// # Safety
/// Pointer arguments must be valid for the named syscall.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quack_syscall(
    number: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    // SAFETY: forwarded from the caller.
    unsafe { SHIM.syscall(number, [a0, a1, a2, a3, a4, a5]) }
}
