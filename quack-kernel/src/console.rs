//! Console: PL011 and 16550 UART drivers behind a spin lock.
//!
//! Writes are best-effort. If a UART never reports space, the byte is dropped
//! rather than hanging the kernel.

use crate::spcr::{SpcrUart, UartKind};
use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

/// Byte sink for a serial device.
pub trait Uart {
    /// Writes `bytes`, translating `\n` to `\r\n`. Best-effort.
    fn write(&mut self, bytes: &[u8]);
}

/// Poll attempts per byte before the byte is dropped.
const SPIN_LIMIT: u32 = 1_000_000;

/// ARM PL011 UART. Firmware has already programmed baud rate and enabled it.
#[derive(Debug)]
pub struct Pl011 {
    base: usize,
}

impl Pl011 {
    const DR: usize = 0x00;
    const FR: usize = 0x18;
    const FR_TXFF: u32 = 1 << 5;

    /// # Safety
    /// `base` must be the mapped register block of a PL011 that stays mapped.
    #[must_use]
    pub const unsafe fn new(base: usize) -> Self {
        Self { base }
    }

    fn put(&mut self, b: u8) {
        for _ in 0..SPIN_LIMIT {
            // SAFETY: `new` guarantees `base` maps the PL011 registers.
            let fr = unsafe { core::ptr::read_volatile((self.base + Self::FR) as *const u32) };
            if fr & Self::FR_TXFF == 0 {
                // SAFETY: as above.
                unsafe { core::ptr::write_volatile((self.base + Self::DR) as *mut u32, u32::from(b)) };
                return;
            }
        }
    }
}

impl Uart for Pl011 {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                self.put(b'\r');
            }
            self.put(b);
        }
    }
}

/// 16550-compatible UART.
#[derive(Debug)]
pub struct Ns16550 {
    base: usize,
    /// Register stride in bytes, equal to the access width.
    stride: usize,
}

impl Ns16550 {
    const THR: usize = 0;
    const LSR: usize = 5;
    const LSR_THRE: u32 = 1 << 5;

    /// # Safety
    /// `base` must be the mapped register block of a 16550 that stays mapped.
    /// `access_bytes` is the register width (1 or 4 are the usual values).
    #[must_use]
    pub const unsafe fn new(base: usize, access_bytes: u8) -> Self {
        let stride = if access_bytes == 0 { 1 } else { access_bytes as usize };
        Self { base, stride }
    }

    fn read(&self, reg: usize) -> u32 {
        let addr = self.base + reg * self.stride;
        // SAFETY: `new` guarantees the block is mapped; width matches the SPCR access size.
        unsafe {
            match self.stride {
                1 => u32::from(core::ptr::read_volatile(addr as *const u8)),
                2 => u32::from(core::ptr::read_volatile(addr as *const u16)),
                _ => core::ptr::read_volatile(addr as *const u32),
            }
        }
    }

    fn write_reg(&mut self, reg: usize, v: u8) {
        let addr = self.base + reg * self.stride;
        // SAFETY: as in `read`.
        unsafe {
            match self.stride {
                1 => core::ptr::write_volatile(addr as *mut u8, v),
                2 => core::ptr::write_volatile(addr as *mut u16, u16::from(v)),
                _ => core::ptr::write_volatile(addr as *mut u32, u32::from(v)),
            }
        }
    }

    fn put(&mut self, b: u8) {
        for _ in 0..SPIN_LIMIT {
            if self.read(Self::LSR) & Self::LSR_THRE != 0 {
                self.write_reg(Self::THR, b);
                return;
            }
        }
    }
}

impl Uart for Ns16550 {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                self.put(b'\r');
            }
            self.put(b);
        }
    }
}

/// The UART chosen at runtime.
#[derive(Debug)]
enum Device {
    Pl011(Pl011),
    Ns16550(Ns16550),
}

impl Uart for Device {
    fn write(&mut self, bytes: &[u8]) {
        match self {
            Self::Pl011(d) => d.write(bytes),
            Self::Ns16550(d) => d.write(bytes),
        }
    }
}

/// Spin-locked global console. Silent until [`Console::init`] succeeds.
#[derive(Debug)]
pub struct Console {
    locked: AtomicBool,
    dev: UnsafeCell<Option<Device>>,
}

// SAFETY: all access to `dev` happens under `locked` (or in the fault path,
// which deliberately bypasses the lock on a halting core).
unsafe impl Sync for Console {}

/// The kernel console.
pub static CONSOLE: Console = Console::new();

struct Adapter<'a>(&'a mut Device);

impl fmt::Write for Adapter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.write(s.as_bytes());
        Ok(())
    }
}

impl Console {
    const fn new() -> Self {
        Self { locked: AtomicBool::new(false), dev: UnsafeCell::new(None) }
    }

    /// Selects and installs the UART described by SPCR.
    ///
    /// # Safety
    /// The SPCR base address must be mapped and remain mapped.
    pub unsafe fn init(&self, uart: SpcrUart) {
        // SAFETY: forwarded from the caller.
        let dev = unsafe {
            match uart.kind {
                UartKind::Pl011 => Device::Pl011(Pl011::new(uart.base as usize)),
                UartKind::Ns16550 => {
                    Device::Ns16550(Ns16550::new(uart.base as usize, uart.access_bytes))
                }
            }
        };
        self.lock();
        // SAFETY: lock held.
        unsafe { *self.dev.get() = Some(dev) };
        self.unlock();
    }

    fn lock(&self) {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }

    /// Writes formatted text under the lock. Does nothing without a UART.
    pub fn write_fmt(&self, args: fmt::Arguments<'_>) {
        use fmt::Write as _;
        self.lock();
        // SAFETY: lock held.
        if let Some(dev) = unsafe { (*self.dev.get()).as_mut() } {
            let _ = Adapter(dev).write_fmt(args);
        }
        self.unlock();
    }

    /// Writes raw bytes under the lock. Does nothing without a UART.
    pub fn write_bytes(&self, bytes: &[u8]) {
        self.lock();
        // SAFETY: lock held.
        if let Some(dev) = unsafe { (*self.dev.get()).as_mut() } {
            dev.write(bytes);
        }
        self.unlock();
    }

    /// Writes without taking the lock, for fault reporting on a core that
    /// will halt. Output may interleave with another core's, which is
    /// acceptable because the alternative is deadlock when the fault happened
    /// while the lock was held.
    pub fn write_fmt_fault(&self, args: fmt::Arguments<'_>) {
        use fmt::Write as _;
        // SAFETY: a halting core may race with other writers. UART register
        // writes are volatile and cannot cause memory unsafety.
        if let Some(dev) = unsafe { (*self.dev.get()).as_mut() } {
            let _ = Adapter(dev).write_fmt(args);
        }
    }
}
