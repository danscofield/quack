//! Thread-local storage setup for AArch64 (TLS variant 1).
//!
//! `TPIDR_EL0` points at a 16-byte thread control block. The `PT_TLS` image
//! follows at the first offset aligned to the segment's alignment.

/// Size of the AArch64 thread control block before the TLS data.
pub const TCB_SIZE: usize = 16;

/// A `PT_TLS` segment.
#[derive(Clone, Copy, Debug)]
pub struct TlsTemplate {
    /// Initialization image (`.tdata`).
    pub image: *const u8,
    /// Bytes in `.tdata`.
    pub image_len: usize,
    /// Bytes in `.tdata` plus `.tbss`.
    pub mem_len: usize,
    /// Required alignment, a power of two (0 is treated as 1).
    pub align: usize,
}

/// Memory needed for one thread block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlsLayout {
    /// Bytes to allocate.
    pub size: usize,
    /// Alignment of the allocation, and of the thread pointer.
    pub align: usize,
    /// Offset of the TLS data from the thread pointer.
    pub data_offset: usize,
}

impl TlsTemplate {
    /// Computes the block layout, or `None` on overflow or a bad alignment.
    #[must_use]
    pub fn layout(&self) -> Option<TlsLayout> {
        let a = self.align.max(1);
        if !a.is_power_of_two() || self.image_len > self.mem_len {
            return None;
        }
        let data_offset = TCB_SIZE.checked_next_multiple_of(a)?;
        Some(TlsLayout { size: data_offset.checked_add(self.mem_len)?, align: a.max(TCB_SIZE), data_offset })
    }

    /// Fills `block` and returns the thread pointer to store in `TPIDR_EL0`.
    ///
    /// # Safety
    /// `block` must be writable for `layout().size` bytes, aligned to
    /// `layout().align`, and outlive the thread. `image` must be readable for `image_len`.
    #[must_use]
    pub unsafe fn instantiate(&self, block: *mut u8) -> Option<usize> {
        let l = self.layout()?;
        // SAFETY: the caller guarantees the block and image.
        unsafe {
            core::ptr::write_bytes(block, 0, l.size);
            core::ptr::copy_nonoverlapping(self.image, block.add(l.data_offset), self.image_len);
        }
        Some(block.expose_provenance())
    }
}

/// Sets the calling core's thread pointer.
///
/// # Safety
/// `tp` must come from [`TlsTemplate::instantiate`] and stay valid.
#[cfg(all(target_arch = "aarch64", not(test)))]
pub unsafe fn set_thread_pointer(tp: usize) {
    // SAFETY: only writes TPIDR_EL0, which the kernel uses for TLS alone.
    unsafe { core::arch::asm!("msr tpidr_el0, {}", in(reg) tp, options(nomem, nostack, preserves_flags)) };
}

/// Reads the calling core's thread pointer.
#[cfg(all(target_arch = "aarch64", not(test)))]
#[must_use]
pub fn thread_pointer() -> usize {
    let tp: usize;
    // SAFETY: reading TPIDR_EL0 has no side effects.
    unsafe { core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp, options(nomem, nostack, preserves_flags)) };
    tp
}
