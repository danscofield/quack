//! Hardware abstraction used by the ENA driver: MMIO, DMA memory, clock, barriers.

use core::time::Duration;

/// Physically contiguous DMA memory. The kernel maps RAM identity, so `phys == virt` there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaBuf {
    /// CPU-visible address.
    pub virt: *mut u8,
    /// Device-visible address.
    pub phys: u64,
    /// Length in bytes.
    pub len: usize,
}

/// Monotonic timestamp in nanoseconds since an arbitrary epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant(u64);

impl Instant {
    /// Build from a nanosecond count.
    #[must_use]
    pub const fn from_nanos(ns: u64) -> Self {
        Self(ns)
    }

    /// Nanoseconds since the epoch.
    #[must_use]
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Time elapsed from `earlier` to `self`, zero if `earlier` is later.
    #[must_use]
    pub const fn saturating_duration_since(self, earlier: Instant) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// `self + d`, saturating at `u64::MAX` nanoseconds.
    #[must_use]
    pub fn saturating_add(self, d: Duration) -> Instant {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        Instant(self.0.saturating_add(ns))
    }
}

/// Everything the driver needs from the platform.
///
/// Methods take `&self`; implementations use interior mutability where needed.
pub trait Hal {
    /// 32-bit MMIO read from `bar` (0 = registers, 2 = LLQ memory) at byte offset `off`.
    fn mmio_read32(&self, bar: u8, off: usize) -> u32;
    /// 32-bit MMIO write.
    fn mmio_write32(&self, bar: u8, off: usize, v: u32);
    /// Copy `data` to `bar` starting at byte offset `off` (a multiple of 4), for LLQ entries in
    /// BAR2. The default issues 32-bit writes in increasing order and zero-pads a partial final
    /// word. Platforms with a write-combining mapping should override it with wider stores.
    fn mmio_write_block(&self, bar: u8, off: usize, data: &[u8]) {
        for (i, chunk) in data.chunks(4).enumerate() {
            let mut w = [0u8; 4];
            w[..chunk.len()].copy_from_slice(chunk);
            self.mmio_write32(bar, off + i * 4, u32::from_le_bytes(w));
        }
    }
    /// 32-bit read of the ENA function's PCI configuration space at byte offset `off` (a multiple
    /// of 4, below 4096). The default reports no configuration space (all ones), which makes the
    /// driver skip MSI-X setup.
    fn pci_config_read32(&self, _off: u16) -> u32 {
        u32::MAX
    }
    /// 32-bit write to the ENA function's PCI configuration space.
    fn pci_config_write32(&self, _off: u16, _v: u32) {}
    /// Size in bytes of the mapped memory BAR `bar` (0 to 5), 0 when it is absent or unmapped.
    /// The driver checks that the MSI-X table and PBA fit inside the BAR before touching them.
    fn bar_size(&self, _bar: u8) -> u64 {
        0
    }
    /// Allocate zeroed, physically contiguous DMA memory.
    fn dma_alloc(&self, len: usize, align: usize) -> DmaBuf;
    /// Monotonic clock.
    fn now(&self) -> Instant;
    /// Block for at least `d`.
    fn sleep(&self, d: Duration);
    /// Order prior writes to DMA memory before a following doorbell write (`dsb` on aarch64).
    fn barrier_write(&self);
    /// Diagnostic line from initialization: values read, choices made, and the register and
    /// completion state behind any failure. The default discards it.
    fn log(&self, _args: core::fmt::Arguments<'_>) {}
}
