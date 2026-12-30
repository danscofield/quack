//! UEFI stub that loads the embedded kernel ELF and calls `ExitBootServices`.
//!
//! The pure logic (the [`BootInfo`] hand-off, memory map conversion, ELF
//! parsing, and RTC conversion) lives in this library so it can be tested on
//! the host. The UEFI application is `src/main.rs`.
//!
//! `quack-mem` defines its own `Region { start, len }`. The kernel converts
//! [`MemoryRegion`]s of kind [`MemoryRegionKind::Usable`] into that type.
#![no_std]

pub mod elf;
pub mod time;

/// `BootInfo::flags` bit: `rng_seed` came from `EFI_RNG_PROTOCOL`.
pub const FLAG_RNG_SEED_VALID: u32 = 1 << 0;
/// `BootInfo::flags` bit: `unix_time_at_boot` came from a valid RTC reading.
pub const FLAG_RTC_VALID: u32 = 1 << 1;

/// `EFI_MEMORY_TYPE` values the stub reads or assigns.
pub mod efi_type {
    /// `EfiLoaderCode`.
    pub const LOADER_CODE: u32 = 1;
    /// `EfiLoaderData`.
    pub const LOADER_DATA: u32 = 2;
    /// `EfiBootServicesCode`.
    pub const BOOT_SERVICES_CODE: u32 = 3;
    /// `EfiBootServicesData`.
    pub const BOOT_SERVICES_DATA: u32 = 4;
    /// `EfiConventionalMemory`.
    pub const CONVENTIONAL: u32 = 7;
    /// `EfiACPIReclaimMemory`.
    pub const ACPI_RECLAIM: u32 = 9;
    /// `EfiACPIMemoryNVS`.
    pub const ACPI_NVS: u32 = 10;
    /// `EfiMemoryMappedIO`.
    pub const MMIO: u32 = 11;
    /// `EfiMemoryMappedIOPortSpace`.
    pub const MMIO_PORT_SPACE: u32 = 12;
    /// OS-defined type for the loaded kernel image.
    pub const KERNEL_IMAGE: u32 = 0x8000_0001;
    /// OS-defined type for `BootInfo`, its region table, and the final UEFI memory map.
    pub const BOOT_DATA: u32 = 0x8000_0002;
}

/// What a [`MemoryRegion`] may be used for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum MemoryRegionKind {
    /// Free RAM (conventional memory and reclaimed boot services memory).
    Usable = 0,
    /// Firmware, runtime services, unusable, or unknown memory. Never touch.
    Reserved = 1,
    /// Device address space.
    Mmio = 2,
    /// ACPI tables. Reclaimable only after the kernel has parsed them.
    Acpi = 3,
    /// The stub's own code and data. Reclaimable once `BootInfo` is no longer read.
    Loader = 4,
    /// The loaded kernel image (see `BootInfo::image_base`).
    KernelImage = 5,
    /// `BootInfo`, its region table, and the UEFI memory map buffer.
    BootData = 6,
}

impl MemoryRegionKind {
    /// Classifies a raw `EFI_MEMORY_TYPE`.
    #[must_use]
    pub const fn from_efi_type(ty: u32) -> Self {
        match ty {
            efi_type::CONVENTIONAL
            | efi_type::BOOT_SERVICES_CODE
            | efi_type::BOOT_SERVICES_DATA => Self::Usable,
            efi_type::MMIO | efi_type::MMIO_PORT_SPACE => Self::Mmio,
            efi_type::ACPI_RECLAIM | efi_type::ACPI_NVS => Self::Acpi,
            efi_type::LOADER_CODE | efi_type::LOADER_DATA => Self::Loader,
            efi_type::KERNEL_IMAGE => Self::KernelImage,
            efi_type::BOOT_DATA => Self::BootData,
            _ => Self::Reserved,
        }
    }
}

/// A physical address range and its kind. Page aligned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct MemoryRegion {
    /// Physical start address.
    pub start: u64,
    /// Length in bytes.
    pub len: u64,
    /// How the range may be used.
    pub kind: MemoryRegionKind,
}

/// Hand-off structure passed to the kernel entry point in `x0` (a pointer).
///
/// The kernel entry has signature `extern "C" fn(&'static BootInfo) -> !`.
/// The stub and kernel are built by the same toolchain, so the slice layout is
/// shared.
#[derive(Debug)]
#[repr(C)]
pub struct BootInfo {
    /// Usable RAM, reserved, and MMIO regions in ascending address order.
    pub memory_map: &'static [MemoryRegion],
    /// Physical address of the ACPI RSDP, or 0 when firmware provided none.
    pub acpi_rsdp: u64,
    /// Seed for the CSPRNG. Valid only if [`FLAG_RNG_SEED_VALID`] is set.
    pub rng_seed: [u8; 32],
    /// Seconds since the Unix epoch at boot. Valid only if [`FLAG_RTC_VALID`] is set.
    pub unix_time_at_boot: u64,
    /// Physical start of the kernel image.
    pub image_base: u64,
    /// Length of the kernel image in bytes.
    pub image_len: u64,
    /// `FLAG_*` bits.
    pub flags: u32,
}

/// Accumulates [`MemoryRegion`]s, merging neighbors of the same kind.
#[derive(Debug)]
pub struct RegionWriter<'a> {
    out: &'a mut [MemoryRegion],
    len: usize,
}

/// The output slice of a [`RegionWriter`] is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionsFull;

impl<'a> RegionWriter<'a> {
    /// Writes into `out`.
    pub fn new(out: &'a mut [MemoryRegion]) -> Self {
        Self { out, len: 0 }
    }

    /// Appends `[start, start + len)` of `kind`, merging with the previous region
    /// when it is the same kind and contiguous. Empty ranges are ignored.
    ///
    /// # Errors
    /// Returns [`RegionsFull`] if a new entry is needed and there is no room.
    pub fn push(
        &mut self,
        start: u64,
        len: u64,
        kind: MemoryRegionKind,
    ) -> Result<(), RegionsFull> {
        if len == 0 {
            return Ok(());
        }
        if let Some(last) = self.out[..self.len].last_mut() {
            if last.kind == kind && last.start + last.len == start {
                last.len += len;
                return Ok(());
            }
        }
        let slot = self.out.get_mut(self.len).ok_or(RegionsFull)?;
        *slot = MemoryRegion { start, len, kind };
        self.len += 1;
        Ok(())
    }

    /// Number of regions written.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether no region has been written.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: MemoryRegion = MemoryRegion {
        start: 0,
        len: 0,
        kind: MemoryRegionKind::Reserved,
    };

    #[test]
    fn classifies_efi_types() {
        assert_eq!(
            MemoryRegionKind::from_efi_type(efi_type::CONVENTIONAL),
            MemoryRegionKind::Usable
        );
        assert_eq!(
            MemoryRegionKind::from_efi_type(efi_type::BOOT_SERVICES_DATA),
            MemoryRegionKind::Usable
        );
        assert_eq!(
            MemoryRegionKind::from_efi_type(efi_type::LOADER_DATA),
            MemoryRegionKind::Loader
        );
        assert_eq!(
            MemoryRegionKind::from_efi_type(efi_type::MMIO),
            MemoryRegionKind::Mmio
        );
        assert_eq!(
            MemoryRegionKind::from_efi_type(5),
            MemoryRegionKind::Reserved
        );
        assert_eq!(
            MemoryRegionKind::from_efi_type(0x8000_0001),
            MemoryRegionKind::KernelImage
        );
    }

    #[test]
    fn writer_merges_contiguous_same_kind() {
        let mut buf = [EMPTY; 4];
        let mut w = RegionWriter::new(&mut buf);
        w.push(0x1000, 0x1000, MemoryRegionKind::Usable).unwrap();
        w.push(0x2000, 0x1000, MemoryRegionKind::Usable).unwrap();
        w.push(0x3000, 0x1000, MemoryRegionKind::Acpi).unwrap();
        w.push(0x8000, 0x1000, MemoryRegionKind::Acpi).unwrap();
        w.push(0x9000, 0, MemoryRegionKind::Mmio).unwrap();
        assert_eq!(w.len(), 3);
        assert_eq!(
            buf[0],
            MemoryRegion {
                start: 0x1000,
                len: 0x2000,
                kind: MemoryRegionKind::Usable
            }
        );
    }

    #[test]
    fn writer_reports_full() {
        let mut buf = [EMPTY; 1];
        let mut w = RegionWriter::new(&mut buf);
        w.push(0, 0x1000, MemoryRegionKind::Usable).unwrap();
        assert_eq!(
            w.push(0x4000, 0x1000, MemoryRegionKind::Usable),
            Err(RegionsFull)
        );
    }
}
