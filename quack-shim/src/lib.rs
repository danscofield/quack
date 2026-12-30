//! Replacement for the musl syscall layer.
//!
//! musl and its C dependencies (BoringSSL) reach the kernel through Linux
//! AArch64 syscall numbers. This crate implements the small subset they need
//! and routes it to kernel services through the [`Platform`] trait: anonymous
//! `mmap`/`munmap`/`mremap`/`brk` from the page allocator, `futex` over a hash
//! table of wait queues with `wfe`/`sev`, `clock_gettime`, `getrandom`,
//! `write` to the console, `exit_group`, and thread-local setup ([`tls`]).
//!
//! There is deliberately no `open`, `openat`, `read`, `stat`, `getdents`, block
//! device, or path call. Every such number returns `ENOSYS`, and `mmap` refuses
//! file-backed mappings with `ENODEV` (requirement 2).
//!
//! The logic is generic over [`Platform`] so it runs in host unit tests. The
//! bare-metal binding and the `quack_syscall` entry point live in `target`
//! (AArch64 Linux target only).
#![cfg_attr(not(test), no_std)]
// The syscall ABI passes everything as machine words, so casts between
// integer widths and signs are inherent.
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap, clippy::doc_markdown)]

pub mod futex;
pub mod mem;
pub mod phdr;
mod sync;
pub mod tls;

#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub mod target;

use futex::{BITSET_ANY, FutexTable};
use mem::MemState;

pub const EPERM: i32 = 1;
pub const EBADF: i32 = 9;
pub const EAGAIN: i32 = 11;
pub const ENOMEM: i32 = 12;
pub const EFAULT: i32 = 14;
pub const ENODEV: i32 = 19;
pub const EINVAL: i32 = 22;
pub const ENOTTY: i32 = 25;
pub const ENOSYS: i32 = 38;
pub const ETIMEDOUT: i32 = 110;

/// Linux AArch64 syscall numbers handled by the shim.
pub mod nr {
    pub const IOCTL: usize = 29;
    pub const WRITE: usize = 64;
    pub const WRITEV: usize = 66;
    pub const EXIT: usize = 93;
    pub const EXIT_GROUP: usize = 94;
    pub const SET_TID_ADDRESS: usize = 96;
    pub const FUTEX: usize = 98;
    pub const SET_ROBUST_LIST: usize = 99;
    pub const SCHED_YIELD: usize = 124;
    pub const SIGALTSTACK: usize = 132;
    pub const RT_SIGACTION: usize = 134;
    pub const RT_SIGPROCMASK: usize = 135;
    pub const CLOCK_GETTIME: usize = 113;
    pub const GETPID: usize = 172;
    pub const GETTID: usize = 178;
    pub const BRK: usize = 214;
    pub const MUNMAP: usize = 215;
    pub const MREMAP: usize = 216;
    pub const MMAP: usize = 222;
    pub const MPROTECT: usize = 226;
    pub const MADVISE: usize = 233;
    pub const GETRANDOM: usize = 278;
}

pub const CLOCK_REALTIME: usize = 0;
pub const CLOCK_MONOTONIC: usize = 1;

const FUTEX_WAIT: usize = 0;
const FUTEX_WAKE: usize = 1;
const FUTEX_REQUEUE: usize = 3;
const FUTEX_CMP_REQUEUE: usize = 4;
const FUTEX_WAIT_BITSET: usize = 9;
const FUTEX_WAKE_BITSET: usize = 10;
const FUTEX_PRIVATE_FLAG: usize = 128;
const FUTEX_CLOCK_REALTIME: usize = 256;

const NSEC_PER_SEC: u64 = 1_000_000_000;

/// Kernel services the shim needs.
pub trait Platform {
    /// Allocates `count` contiguous, page-aligned pages (a power of two).
    fn alloc_pages(&self, count: usize) -> Option<usize>;
    /// Frees pages from [`Self::alloc_pages`], or a naturally aligned
    /// power-of-two sub-block of such an allocation.
    ///
    /// # Safety
    /// The range must be owned and unused.
    unsafe fn free_pages(&self, addr: usize, count: usize);
    /// Nanoseconds since boot, monotonic.
    fn monotonic_ns(&self) -> u64;
    /// Unix time at boot in nanoseconds (0 if unknown).
    fn boot_unix_ns(&self) -> u64;
    /// Writes raw bytes to the console.
    fn console_write(&self, bytes: &[u8]);
    /// Fills `buf` from the CSPRNG. See `quack_kernel::rng::getrandom`.
    ///
    /// # Errors
    /// A positive errno.
    fn getrandom(&self, buf: &mut [u8], flags: u32) -> Result<usize, i32>;
    /// Dense index of the calling core.
    fn core_id(&self) -> usize;
    /// Terminates the program.
    fn exit(&self, code: i32) -> !;
    /// Waits for an event (`wfe`). May return spuriously.
    fn wait_event(&self);
    /// Signals all cores (`sev`).
    fn send_event(&self);
}

/// Converts counter ticks at `freq_hz` to nanoseconds without overflow.
#[must_use]
pub fn ticks_to_ns(ticks: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    u64::try_from(u128::from(ticks) * u128::from(NSEC_PER_SEC) / u128::from(freq_hz)).unwrap_or(u64::MAX)
}

/// The syscall layer.
#[derive(Debug)]
pub struct Shim<P> {
    platform: P,
    futex: FutexTable,
    mem: MemState,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IoVec {
    base: usize,
    len: usize,
}

fn ret(r: Result<usize, i32>) -> isize {
    match r {
        Ok(v) => v as isize,
        Err(e) => -(e as isize),
    }
}

impl<P: Platform> Shim<P> {
    /// Creates a shim over `platform`.
    #[must_use]
    pub const fn new(platform: P) -> Self {
        Self { platform, futex: FutexTable::new(), mem: MemState::new() }
    }

    /// The underlying platform.
    pub const fn platform(&self) -> &P {
        &self.platform
    }

    /// Dispatches a raw Linux AArch64 syscall. Returns the result, or `-errno`.
    ///
    /// # Safety
    /// Pointer arguments must be valid for the named syscall, as for a real kernel
    /// entry from trusted code in the single kernel address space.
    pub unsafe fn syscall(&self, number: usize, a: [usize; 6]) -> isize {
        // SAFETY: forwarded from the caller for every pointer-taking arm.
        unsafe {
            match number {
                nr::WRITE => ret(self.write(a[0], a[1], a[2])),
                nr::WRITEV => ret(self.writev(a[0], a[1], a[2])),
                nr::EXIT | nr::EXIT_GROUP => self.platform.exit(a[0] as i32),
                nr::MMAP => ret(self.mem.mmap(&self.platform, a[0], a[1], a[3])),
                nr::MUNMAP => ret(self.mem.munmap(&self.platform, a[0], a[1]).map(|()| 0)),
                nr::MREMAP => ret(self.mem.mremap(&self.platform, a[0], a[1], a[2], a[3])),
                nr::BRK => self.mem.brk(&self.platform, a[0]) as isize,
                nr::FUTEX => ret(self.futex_syscall(a)),
                nr::CLOCK_GETTIME => ret(self.clock_gettime(a[0], a[1] as *mut u8)),
                nr::GETRANDOM => ret(self.getrandom(a[0], a[1], a[2])),
                nr::SET_TID_ADDRESS | nr::GETTID => self.platform.core_id() as isize + 1,
                nr::GETPID => 1,
                nr::SCHED_YIELD => {
                    core::hint::spin_loop();
                    0
                }
                // Accepted and ignored: one address space, no signals, no
                // per-page protection beyond the kernel's W^X policy.
                nr::SET_ROBUST_LIST
                | nr::SIGALTSTACK
                | nr::RT_SIGACTION
                | nr::MPROTECT
                | nr::MADVISE => 0,
                // libunwind probes address readability with `how = ~0` and expects `-1`.
                nr::RT_SIGPROCMASK => {
                    if matches!(a[0] as u32, 0..=2) { 0 } else { -(EINVAL as isize) }
                }
                // stdio probes the console with TIOCGWINSZ; it is not a terminal.
                nr::IOCTL => -(ENOTTY as isize),
                _ => -(ENOSYS as isize),
            }
        }
    }

    /// `write` to stdout or stderr, which are the console.
    ///
    /// # Errors
    /// `EBADF` for other descriptors, `EFAULT` for a null buffer.
    ///
    /// # Safety
    /// `buf` must be readable for `len` bytes.
    pub unsafe fn write(&self, fd: usize, buf: usize, len: usize) -> Result<usize, i32> {
        if fd != 1 && fd != 2 {
            return Err(EBADF);
        }
        if len == 0 {
            return Ok(0);
        }
        if buf == 0 {
            return Err(EFAULT);
        }
        // SAFETY: guaranteed by the caller.
        let bytes = unsafe { core::slice::from_raw_parts(core::ptr::with_exposed_provenance::<u8>(buf), len) };
        self.platform.console_write(bytes);
        Ok(len)
    }

    /// # Safety
    /// `iov` must point to `count` readable `iovec`s with readable buffers.
    unsafe fn writev(&self, fd: usize, iov: usize, count: usize) -> Result<usize, i32> {
        if fd != 1 && fd != 2 {
            return Err(EBADF);
        }
        if count > 1024 {
            return Err(EINVAL);
        }
        if count > 0 && iov == 0 {
            return Err(EFAULT);
        }
        let mut total = 0usize;
        for i in 0..count {
            // SAFETY: guaranteed by the caller.
            let v = unsafe { core::ptr::with_exposed_provenance::<IoVec>(iov).add(i).read_unaligned() };
            // SAFETY: guaranteed by the caller.
            total = total.checked_add(unsafe { self.write(fd, v.base, v.len)? }).ok_or(EINVAL)?;
        }
        Ok(total)
    }

    /// Reads the clock into the `timespec` at `out`.
    ///
    /// # Errors
    /// `EINVAL` for an unsupported clock, `EFAULT` for a null pointer.
    ///
    /// # Safety
    /// `out` must be writable for a `timespec` (16 bytes).
    pub unsafe fn clock_gettime(&self, clock: usize, out: *mut u8) -> Result<usize, i32> {
        if out.is_null() {
            return Err(EFAULT);
        }
        let ns = match clock {
            // MONOTONIC, PROCESS/THREAD_CPUTIME, MONOTONIC_RAW, *_COARSE, BOOTTIME.
            1..=7 => self.platform.monotonic_ns(),
            CLOCK_REALTIME => self.platform.boot_unix_ns().saturating_add(self.platform.monotonic_ns()),
            _ => return Err(EINVAL),
        };
        let ts = Timespec { sec: (ns / NSEC_PER_SEC) as i64, nsec: (ns % NSEC_PER_SEC) as i64 };
        // SAFETY: guaranteed by the caller.
        unsafe { out.cast::<Timespec>().write_unaligned(ts) };
        Ok(0)
    }

    /// # Safety
    /// `buf` must be writable for `len` bytes.
    unsafe fn getrandom(&self, buf: usize, len: usize, flags: usize) -> Result<usize, i32> {
        if len == 0 {
            return Ok(0);
        }
        if buf == 0 {
            return Err(EFAULT);
        }
        let flags = u32::try_from(flags).map_err(|_| EINVAL)?;
        // SAFETY: guaranteed by the caller.
        let out = unsafe { core::slice::from_raw_parts_mut(core::ptr::with_exposed_provenance_mut::<u8>(buf), len) };
        self.platform.getrandom(out, flags)
    }

    /// Converts a `timespec` pointer to nanoseconds.
    ///
    /// # Safety
    /// `ts` must be readable for a `timespec`.
    unsafe fn read_timespec(ts: usize) -> Result<u64, i32> {
        // SAFETY: guaranteed by the caller.
        let t = unsafe { core::ptr::with_exposed_provenance::<Timespec>(ts).read_unaligned() };
        if t.sec < 0 || !(0..NSEC_PER_SEC as i64).contains(&t.nsec) {
            return Err(EINVAL);
        }
        Ok((t.sec as u64).saturating_mul(NSEC_PER_SEC).saturating_add(t.nsec as u64))
    }

    /// # Safety
    /// Pointers must be valid for the futex operation in `a[1]`.
    unsafe fn futex_syscall(&self, a: [usize; 6]) -> Result<usize, i32> {
        let [uaddr, op, val, arg4, uaddr2, val3] = a;
        let realtime = op & FUTEX_CLOCK_REALTIME != 0;
        let cmd = op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
        let val32 = val as u32;
        match cmd {
            FUTEX_WAIT | FUTEX_WAIT_BITSET => {
                let (bitset, deadline) = if cmd == FUTEX_WAIT {
                    // SAFETY: a non-null timeout points to a `timespec`.
                    let d = if arg4 == 0 { None } else { Some(self.platform.monotonic_ns().saturating_add(unsafe { Self::read_timespec(arg4)? })) };
                    (BITSET_ANY, d)
                } else {
                    let d = if arg4 == 0 {
                        None
                    } else {
                        // SAFETY: as above. The timeout is an absolute time.
                        let abs = unsafe { Self::read_timespec(arg4)? };
                        Some(if realtime { abs.saturating_sub(self.platform.boot_unix_ns()) } else { abs })
                    };
                    (val3 as u32, d)
                };
                // SAFETY: `uaddr` is a readable futex word.
                unsafe { self.futex.wait(&self.platform, uaddr as *const u32, val32, bitset, deadline) }.map(|()| 0)
            }
            FUTEX_WAKE => Ok(self.futex.wake(&self.platform, uaddr, val32.min(i32::MAX as u32), BITSET_ANY) as usize),
            FUTEX_WAKE_BITSET => {
                if val3 as u32 == 0 {
                    return Err(EINVAL);
                }
                Ok(self.futex.wake(&self.platform, uaddr, val32.min(i32::MAX as u32), val3 as u32) as usize)
            }
            FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
                let expected = (cmd == FUTEX_CMP_REQUEUE).then_some(val3 as u32);
                // SAFETY: `uaddr` is a readable futex word when checked.
                unsafe {
                    self.futex.requeue(&self.platform, uaddr, val32, (arg4 as u32).min(i32::MAX as u32), uaddr2, expected)
                }
                .map(|n| n as usize)
            }
            _ => Err(ENOSYS),
        }
    }
}

#[cfg(test)]
mod tests;
