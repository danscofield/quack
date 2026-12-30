//! Synthetic ELF program headers for the auxiliary vector.
//!
//! The UEFI stub loads only the `PT_LOAD` segments, so the image's own program header table
//! is not in memory. musl's static `dl_iterate_phdr` reports the table named by `AT_PHDR`,
//! `AT_PHENT`, and `AT_PHNUM`, and libunwind uses it to find the code range and the
//! `PT_GNU_EH_FRAME` header for a return address. Without it, unwinding stops at the first
//! frame with `_URC_END_OF_STACK` and a panic cannot reach `catch_unwind`.
//!
//! [`unwind_phdrs`] builds the minimal table for that lookup. It has no `PT_TLS`, so musl's
//! `__init_tls` keeps its built-in block, and no `PT_PHDR` or `PT_DYNAMIC`, so the load bias
//! is 0 (the image is linked at its run address).
use core::ops::Range;
/// `PT_LOAD`.
pub const PT_LOAD: u32 = 1;
/// `PT_GNU_EH_FRAME`.
pub const PT_GNU_EH_FRAME: u32 = 0x6474_e550;
/// `PF_X`.
pub const PF_X: u32 = 1;
/// `PF_R`.
pub const PF_R: u32 = 4;
/// Auxiliary vector key for the program header table address.
pub const AT_PHDR: usize = 3;
/// Auxiliary vector key for the size of one program header.
pub const AT_PHENT: usize = 4;
/// Auxiliary vector key for the number of program headers.
pub const AT_PHNUM: usize = 5;
/// An `Elf64_Phdr`. Field names follow the ELF specification.
#[allow(clippy::struct_field_names)]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elf64Phdr {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_paddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
    pub p_align: u64,
}
impl Elf64Phdr {
    const fn segment(p_type: u32, p_flags: u32, r: &Range<usize>, p_align: u64) -> Self {
        let len = r.end.saturating_sub(r.start) as u64;
        Self { p_type, p_flags, p_offset: 0, p_vaddr: r.start as u64, p_paddr: r.start as u64, p_filesz: len, p_memsz: len, p_align }
    }
}
/// `AT_PHENT` for [`Elf64Phdr`].
pub const PHENT: usize = core::mem::size_of::<Elf64Phdr>();
/// Program headers for libunwind: one `PT_LOAD` covering `code` (text and read-only data,
/// which contains `.eh_frame`) and a `PT_GNU_EH_FRAME` for the `.eh_frame_hdr` section at
/// `eh_frame_hdr`.
#[must_use]
pub const fn unwind_phdrs(code: Range<usize>, eh_frame_hdr: Range<usize>) -> [Elf64Phdr; 2] {
    [
        Elf64Phdr::segment(PT_LOAD, PF_R | PF_X, &code, 0x1000),
        Elf64Phdr::segment(PT_GNU_EH_FRAME, PF_R, &eh_frame_hdr, 4),
    ]
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout_matches_elf64_phdr() {
        assert_eq!(PHENT, 56);
        assert_eq!(core::mem::offset_of!(Elf64Phdr, p_vaddr), 16);
        assert_eq!(core::mem::offset_of!(Elf64Phdr, p_memsz), 40);
    }
    #[test]
    fn unwind_phdrs_cover_code_and_header() {
        let [load, eh] = unwind_phdrs(0x6000_0000..0x602e_c5e8, 0x602e_3054..0x602e_c5e8);
        assert_eq!((load.p_type, load.p_vaddr, load.p_memsz), (PT_LOAD, 0x6000_0000, 0x2e_c5e8));
        assert_eq!(load.p_flags, PF_R | PF_X);
        assert_eq!((eh.p_type, eh.p_vaddr, eh.p_memsz), (PT_GNU_EH_FRAME, 0x602e_3054, 0x9594));
        assert_eq!(load.p_filesz, load.p_memsz);
    }
    #[test]
    #[allow(clippy::reversed_empty_ranges)]
    fn empty_or_reversed_range_has_zero_size() {
        let [load, _] = unwind_phdrs(0x2000..0x1000, 0..0);
        assert_eq!(load.p_memsz, 0);
    }
}
