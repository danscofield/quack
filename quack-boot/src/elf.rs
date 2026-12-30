//! Minimal ELF64 little-endian `ET_EXEC` aarch64 parser for the kernel payload.

const EI_NIDENT: usize = 16;
const ET_EXEC: u16 = 2;
const EM_AARCH64: u16 = 183;
const PT_LOAD: u32 = 1;
const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;

/// Why an ELF payload was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    /// File is shorter than a structure it must contain.
    Truncated,
    /// Magic, class, endianness, type, or machine is not ELF64 LE aarch64 `ET_EXEC`.
    BadHeader,
    /// Program header table has an unexpected entry size or lies outside the file.
    BadProgramHeaders,
    /// A `PT_LOAD` segment is inconsistent (sizes, bounds, overlap, or wrap).
    BadSegment,
    /// There is no `PT_LOAD` segment, or the entry point is outside all of them.
    BadEntry,
}

impl ElfError {
    /// Short message for the UEFI console.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Truncated => "kernel ELF is truncated",
            Self::BadHeader => "kernel ELF header is not ELF64 LE aarch64 ET_EXEC",
            Self::BadProgramHeaders => "kernel ELF program headers are invalid",
            Self::BadSegment => "kernel ELF has an invalid PT_LOAD segment",
            Self::BadEntry => "kernel ELF entry point is not inside a loaded segment",
        }
    }
}

/// One `PT_LOAD` segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    /// Physical load address (`p_paddr`).
    pub paddr: u64,
    /// Bytes to copy to `paddr`. The remaining `memsz - data.len()` bytes are zeroed.
    pub data: &'a [u8],
    /// Size in memory.
    pub memsz: u64,
}

/// A validated ELF image.
#[derive(Clone, Copy, Debug)]
pub struct Elf<'a> {
    bytes: &'a [u8],
    entry: u64,
    phoff: usize,
    phnum: usize,
}

fn u16_at(b: &[u8], o: usize) -> Result<u16, ElfError> {
    let s = b.get(o..o + 2).ok_or(ElfError::Truncated)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}
fn u32_at(b: &[u8], o: usize) -> Result<u32, ElfError> {
    let s = b.get(o..o + 4).ok_or(ElfError::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn u64_at(b: &[u8], o: usize) -> Result<u64, ElfError> {
    let s = b.get(o..o + 8).ok_or(ElfError::Truncated)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

impl<'a> Elf<'a> {
    /// Parses and validates `bytes`.
    ///
    /// # Errors
    /// Returns an [`ElfError`] describing the first problem found.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ElfError> {
        if bytes.len() < EHDR_SIZE {
            return Err(ElfError::Truncated);
        }
        // Magic, EI_CLASS = ELFCLASS64, EI_DATA = ELFDATA2LSB, EI_VERSION = 1.
        if bytes[..4] != *b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 || bytes[6] != 1 {
            return Err(ElfError::BadHeader);
        }
        if u16_at(bytes, EI_NIDENT)? != ET_EXEC || u16_at(bytes, EI_NIDENT + 2)? != EM_AARCH64 {
            return Err(ElfError::BadHeader);
        }
        let entry = u64_at(bytes, 24)?;
        let phoff = usize::try_from(u64_at(bytes, 32)?).map_err(|_| ElfError::BadProgramHeaders)?;
        let phentsize = usize::from(u16_at(bytes, 54)?);
        let phnum = usize::from(u16_at(bytes, 56)?);
        if phentsize != PHDR_SIZE {
            return Err(ElfError::BadProgramHeaders);
        }
        let table_end = phnum
            .checked_mul(PHDR_SIZE)
            .and_then(|n| n.checked_add(phoff))
            .ok_or(ElfError::BadProgramHeaders)?;
        if table_end > bytes.len() {
            return Err(ElfError::BadProgramHeaders);
        }
        let elf = Self {
            bytes,
            entry,
            phoff,
            phnum,
        };
        elf.validate()?;
        Ok(elf)
    }

    /// Entry point address.
    #[must_use]
    pub const fn entry(&self) -> u64 {
        self.entry
    }

    /// Iterates the `PT_LOAD` segments. Infallible because [`Elf::parse`] validated them.
    pub fn segments(&self) -> impl Iterator<Item = Segment<'a>> + '_ {
        (0..self.phnum).filter_map(|i| self.segment(i).ok().flatten())
    }

    /// Lowest and one-past-highest physical address covered by loaded segments.
    #[must_use]
    pub fn span(&self) -> (u64, u64) {
        self.segments().fold((u64::MAX, 0), |(lo, hi), s| {
            (lo.min(s.paddr), hi.max(s.paddr + s.memsz))
        })
    }

    fn segment(&self, i: usize) -> Result<Option<Segment<'a>>, ElfError> {
        let o = self.phoff + i * PHDR_SIZE;
        if u32_at(self.bytes, o)? != PT_LOAD {
            return Ok(None);
        }
        let offset = u64_at(self.bytes, o + 8)?;
        let paddr = u64_at(self.bytes, o + 24)?;
        let filesz = u64_at(self.bytes, o + 32)?;
        let memsz = u64_at(self.bytes, o + 40)?;
        let end = offset.checked_add(filesz).ok_or(ElfError::BadSegment)?;
        if filesz > memsz || paddr.checked_add(memsz).is_none() {
            return Err(ElfError::BadSegment);
        }
        let data = usize::try_from(offset)
            .ok()
            .zip(usize::try_from(end).ok())
            .and_then(|(a, b)| self.bytes.get(a..b))
            .ok_or(ElfError::BadSegment)?;
        Ok(Some(Segment { paddr, data, memsz }))
    }

    fn validate(&self) -> Result<(), ElfError> {
        let mut count = 0usize;
        let mut entry_ok = false;
        for i in 0..self.phnum {
            let Some(a) = self.segment(i)? else { continue };
            count += 1;
            if a.memsz == 0 {
                continue;
            }
            entry_ok |= (a.paddr..a.paddr + a.memsz).contains(&self.entry);
            for j in 0..i {
                if let Some(b) = self.segment(j)? {
                    if b.memsz != 0 && a.paddr < b.paddr + b.memsz && b.paddr < a.paddr + a.memsz {
                        return Err(ElfError::BadSegment);
                    }
                }
            }
        }
        if count == 0 || !entry_ok {
            return Err(ElfError::BadEntry);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn build(segs: &[(u64, &[u8], u64)], entry: u64) -> Vec<u8> {
        let mut v = std::vec![0u8; EHDR_SIZE + PHDR_SIZE * segs.len()];
        v[..4].copy_from_slice(b"\x7fELF");
        v[4] = 2;
        v[5] = 1;
        v[6] = 1;
        v[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        v[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
        v[24..32].copy_from_slice(&entry.to_le_bytes());
        v[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes());
        v[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        v[56..58].copy_from_slice(&(segs.len() as u16).to_le_bytes());
        for (i, (paddr, data, memsz)) in segs.iter().enumerate() {
            let o = EHDR_SIZE + i * PHDR_SIZE;
            let off = v.len() as u64;
            v[o..o + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
            v[o + 8..o + 16].copy_from_slice(&off.to_le_bytes());
            v[o + 24..o + 32].copy_from_slice(&paddr.to_le_bytes());
            v[o + 32..o + 40].copy_from_slice(&(data.len() as u64).to_le_bytes());
            v[o + 40..o + 48].copy_from_slice(&memsz.to_le_bytes());
            v.extend_from_slice(data);
        }
        v
    }

    #[test]
    fn parses_two_segments() {
        let img = build(
            &[(0x4000_0000, &[1, 2, 3], 0x1000), (0x4001_0000, &[9], 0x20)],
            0x4000_0000,
        );
        let elf = Elf::parse(&img).unwrap();
        assert_eq!(elf.entry(), 0x4000_0000);
        assert_eq!(elf.span(), (0x4000_0000, 0x4001_0020));
        let s: Vec<_> = elf.segments().collect();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].data, &[1, 2, 3]);
        assert_eq!(s[1].memsz, 0x20);
    }

    #[test]
    fn rejects_empty_and_garbage() {
        assert_eq!(Elf::parse(&[]).unwrap_err(), ElfError::Truncated);
        assert_eq!(Elf::parse(&[0u8; 64]).unwrap_err(), ElfError::BadHeader);
    }

    #[test]
    fn rejects_entry_outside_segments() {
        let img = build(&[(0x4000_0000, &[1], 0x10)], 0x5000_0000);
        assert_eq!(Elf::parse(&img).unwrap_err(), ElfError::BadEntry);
    }

    #[test]
    fn rejects_overlap_and_filesz_over_memsz() {
        let img = build(
            &[(0x4000_0000, &[1], 0x100), (0x4000_0080, &[1], 0x100)],
            0x4000_0000,
        );
        assert_eq!(Elf::parse(&img).unwrap_err(), ElfError::BadSegment);
        let img = build(&[(0x4000_0000, &[1, 2, 3], 2)], 0x4000_0000);
        assert_eq!(Elf::parse(&img).unwrap_err(), ElfError::BadSegment);
    }

    #[test]
    fn rejects_segment_data_outside_file() {
        let mut img = build(&[(0x4000_0000, &[1, 2], 0x10)], 0x4000_0000);
        img.truncate(img.len() - 1);
        assert_eq!(Elf::parse(&img).unwrap_err(), ElfError::BadSegment);
    }
}
