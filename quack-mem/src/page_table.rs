//! `AArch64` stage-1 page table builder (4 KiB granule, 48-bit VA, identity mapped).
//!
//! The builder takes a caller-provided pool of tables, so it needs no heap.
//! Tables are referenced by their address, which equals their physical address
//! because the kernel maps RAM with virt == phys.

/// Size of a page and of a translation table.
pub const PAGE_SIZE: u64 = 4096;

const ENTRIES: usize = 512;
const ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;

const VALID: u64 = 1 << 0;
/// Table descriptor at levels 0-2, page descriptor at level 3.
const TABLE_OR_PAGE: u64 = 1 << 1;
const AP_RO: u64 = 1 << 7;
const AF: u64 = 1 << 10;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const SH_OUTER: u64 = 0b10 << 8;
const SH_INNER: u64 = 0b11 << 8;

const ATTR_NORMAL: u64 = 0;
const ATTR_DEVICE: u64 = 1;
const ATTR_WRITE_COMBINE: u64 = 2;

/// Value for `MAIR_EL1` matching the `AttrIndx` values used by this builder:
/// 0 = Normal write-back, 1 = Device-nGnRnE, 2 = Normal non-cacheable.
pub const MAIR_EL1_VALUE: u64 = 0xFF | (0x44 << 16);

/// Requested access permissions for EL1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Perm {
    pub r: bool,
    pub w: bool,
    pub x: bool,
}

impl Perm {
    /// Read-only, executable.
    pub const RX: Self = Self { r: true, w: false, x: true };
    /// Read-only, non-executable.
    pub const RO: Self = Self { r: true, w: false, x: false };
    /// Read-write, non-executable.
    pub const RW: Self = Self { r: true, w: true, x: false };
}

/// Memory type of a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemType {
    Normal,
    Device,
    WriteCombine,
}

/// Errors from [`PageTableBuilder::map`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// The permissions request both write and execute.
    WriteExecute,
    /// Permissions that `AArch64` cannot express (no read access) or device memory with execute.
    InvalidPerm,
    /// Address or length is not page aligned, the length is zero, or the range overflows or exceeds 48 bits.
    BadRange,
    /// Part of the range is already mapped.
    AlreadyMapped,
    /// The table pool is exhausted.
    OutOfTables,
}

/// One 4 KiB translation table.
#[derive(Clone, Debug)]
#[repr(C, align(4096))]
pub struct PageTable {
    entries: [u64; ENTRIES],
}

impl PageTable {
    /// An empty table, for initializing a pool.
    pub const EMPTY: Self = Self { entries: [0; ENTRIES] };
}

impl Default for PageTable {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Builds identity-mapped stage-1 tables inside a caller-provided pool.
/// The first table of the pool is the level-0 root.
#[derive(Debug)]
pub struct PageTableBuilder<'a> {
    pool: &'a mut [PageTable],
    used: usize,
}

impl<'a> PageTableBuilder<'a> {
    /// Creates a builder. Resets every table in `pool` to empty.
    /// Returns `None` if the pool is empty.
    pub fn new(pool: &'a mut [PageTable]) -> Option<Self> {
        if pool.is_empty() {
            return None;
        }
        for t in pool.iter_mut() {
            *t = PageTable::EMPTY;
        }
        Some(Self { pool, used: 1 })
    }

    /// Address of the root table, for `TTBR0_EL1`.
    #[must_use]
    pub fn root_addr(&self) -> u64 {
        self.table_addr(0)
    }

    /// Read-only view of the tables built so far (root first).
    #[must_use]
    pub fn tables(&self) -> &[PageTable] {
        &self.pool[..self.used]
    }

    fn table_addr(&self, idx: usize) -> u64 {
        core::ptr::from_ref(&self.pool[idx]) as usize as u64
    }

    fn table_index(&self, addr: u64) -> usize {
        ((addr - self.table_addr(0)) / PAGE_SIZE) as usize
    }

    /// Maps `[start, start + len)` with virt == phys.
    ///
    /// # Errors
    /// See [`MapError`]. On error, no page of the failing request is guaranteed
    /// unmapped, but write+execute is rejected before any table is touched.
    pub fn map(&mut self, start: u64, len: u64, perm: Perm, mem: MemType) -> Result<(), MapError> {
        let attrs = Self::attributes(perm, mem)?;
        if len == 0 || start % PAGE_SIZE != 0 || len % PAGE_SIZE != 0 {
            return Err(MapError::BadRange);
        }
        let end = start.checked_add(len).ok_or(MapError::BadRange)?;
        if end > (1 << 48) {
            return Err(MapError::BadRange);
        }
        // Check for overlap first so a failed request leaves existing mappings intact.
        let mut addr = start;
        while addr < end {
            if self.is_mapped(addr) {
                return Err(MapError::AlreadyMapped);
            }
            addr += PAGE_SIZE;
        }
        let mut addr = start;
        while addr < end {
            self.map_page(addr, attrs)?;
            addr += PAGE_SIZE;
        }
        Ok(())
    }

    fn attributes(perm: Perm, mem: MemType) -> Result<u64, MapError> {
        if perm.w && perm.x {
            return Err(MapError::WriteExecute);
        }
        if !perm.r || (mem == MemType::Device && perm.x) {
            return Err(MapError::InvalidPerm);
        }
        let (attr_idx, sh) = match mem {
            MemType::Normal => (ATTR_NORMAL, SH_INNER),
            MemType::Device => (ATTR_DEVICE, SH_OUTER),
            MemType::WriteCombine => (ATTR_WRITE_COMBINE, SH_INNER),
        };
        let mut d = VALID | TABLE_OR_PAGE | AF | sh | (attr_idx << 2) | UXN;
        if !perm.w {
            d |= AP_RO;
        }
        if !perm.x {
            d |= PXN;
        }
        Ok(d)
    }

    fn indices(addr: u64) -> [usize; 4] {
        [
            ((addr >> 39) & 0x1FF) as usize,
            ((addr >> 30) & 0x1FF) as usize,
            ((addr >> 21) & 0x1FF) as usize,
            ((addr >> 12) & 0x1FF) as usize,
        ]
    }

    fn is_mapped(&self, addr: u64) -> bool {
        let idx = Self::indices(addr);
        let mut t = 0;
        for &i in &idx[..3] {
            let d = self.pool[t].entries[i];
            if d & VALID == 0 {
                return false;
            }
            t = self.table_index(d & ADDR_MASK);
        }
        self.pool[t].entries[idx[3]] & VALID != 0
    }

    fn map_page(&mut self, addr: u64, attrs: u64) -> Result<(), MapError> {
        let idx = Self::indices(addr);
        let mut t = 0;
        for &i in &idx[..3] {
            let d = self.pool[t].entries[i];
            t = if d & VALID == 0 {
                if self.used == self.pool.len() {
                    return Err(MapError::OutOfTables);
                }
                let n = self.used;
                self.used += 1;
                let desc = (self.table_addr(n) & ADDR_MASK) | VALID | TABLE_OR_PAGE;
                self.pool[t].entries[i] = desc;
                n
            } else {
                self.table_index(d & ADDR_MASK)
            };
        }
        self.pool[t].entries[idx[3]] = (addr & ADDR_MASK) | attrs;
        Ok(())
    }

    /// Returns the level-3 descriptor for `addr`, or `None` if unmapped.
    #[must_use]
    pub fn descriptor(&self, addr: u64) -> Option<u64> {
        if !self.is_mapped(addr) {
            return None;
        }
        let idx = Self::indices(addr);
        let mut t = 0;
        for &i in &idx[..3] {
            t = self.table_index(self.pool[t].entries[i] & ADDR_MASK);
        }
        Some(self.pool[t].entries[idx[3]])
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn pool(n: usize) -> Vec<PageTable> {
        std::vec![PageTable::EMPTY; n]
    }

    #[test]
    fn rejects_write_execute() {
        let mut p = pool(8);
        let mut b = PageTableBuilder::new(&mut p).unwrap();
        let wx = Perm { r: true, w: true, x: true };
        assert_eq!(b.map(0x1000, 0x1000, wx, MemType::Normal), Err(MapError::WriteExecute));
        assert!(b.descriptor(0x1000).is_none());
    }

    #[test]
    fn text_rodata_data_descriptors() {
        let mut p = pool(8);
        let mut b = PageTableBuilder::new(&mut p).unwrap();
        b.map(0x4000_0000, 0x1000, Perm::RX, MemType::Normal).unwrap();
        b.map(0x4000_1000, 0x1000, Perm::RO, MemType::Normal).unwrap();
        b.map(0x4000_2000, 0x1000, Perm::RW, MemType::Normal).unwrap();
        let text = b.descriptor(0x4000_0000).unwrap();
        let ro = b.descriptor(0x4000_1000).unwrap();
        let rw = b.descriptor(0x4000_2000).unwrap();
        assert_eq!(text & 0b11, 0b11);
        assert_ne!(text & AP_RO, 0);
        assert_eq!(text & PXN, 0);
        assert_ne!(ro & PXN, 0);
        assert_ne!(ro & AP_RO, 0);
        assert_eq!(rw & AP_RO, 0);
        assert_ne!(rw & PXN, 0);
        assert_ne!(text & UXN, 0);
        assert_eq!(text & ADDR_MASK, 0x4000_0000);
    }

    #[test]
    fn device_memory_attributes_and_no_execute() {
        let mut p = pool(8);
        let mut b = PageTableBuilder::new(&mut p).unwrap();
        b.map(0x1000_0000, 0x1000, Perm::RW, MemType::Device).unwrap();
        let d = b.descriptor(0x1000_0000).unwrap();
        assert_eq!((d >> 2) & 0b111, ATTR_DEVICE);
        assert_eq!(
            b.map(0x1000_1000, 0x1000, Perm::RX, MemType::Device),
            Err(MapError::InvalidPerm)
        );
    }

    #[test]
    fn range_errors() {
        let mut p = pool(2);
        let mut b = PageTableBuilder::new(&mut p).unwrap();
        assert_eq!(b.map(0x10, 0x1000, Perm::RO, MemType::Normal), Err(MapError::BadRange));
        assert_eq!(b.map(0x1000, 0, Perm::RO, MemType::Normal), Err(MapError::BadRange));
        assert_eq!(b.map(0x0, 0x1000, Perm::RO, MemType::Normal), Err(MapError::OutOfTables));
    }

    #[test]
    fn overlap_and_unmapped() {
        let mut p = pool(8);
        let mut b = PageTableBuilder::new(&mut p).unwrap();
        b.map(0x2000, 0x2000, Perm::RW, MemType::Normal).unwrap();
        assert_eq!(b.map(0x3000, 0x2000, Perm::RO, MemType::Normal), Err(MapError::AlreadyMapped));
        assert!(b.descriptor(0x4000).is_none());
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        fn mem_type() -> impl Strategy<Value = MemType> {
            prop_oneof![Just(MemType::Normal), Just(MemType::Device), Just(MemType::WriteCombine)]
        }

        fn request() -> impl Strategy<Value = (u64, u64, Perm, MemType)> {
            // Small page indices so some requests overlap; any r/w/x combination.
            (0u64..64, 1u64..8, any::<(bool, bool, bool)>(), mem_type())
                .prop_map(|(page, n, (r, w, x), m)| (page * PAGE_SIZE, n * PAGE_SIZE, Perm { r, w, x }, m))
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            // Feature: quack-unikernel, Property 1: Page mappings are never writable and executable
            // **Validates: Requirements 3.1**
            #[test]
            fn page_mappings_never_writable_and_executable(
                reqs in proptest::collection::vec(request(), 1..16)
            ) {
                let mut p = pool(16);
                let mut b = PageTableBuilder::new(&mut p).unwrap();
                let mut text_pages = Vec::new();
                for (start, len, perm, mem) in reqs {
                    let res = b.map(start, len, perm, mem);
                    if perm.w && perm.x {
                        prop_assert_eq!(res, Err(MapError::WriteExecute));
                    }
                    if res.is_ok() && perm == Perm::RX && mem != MemType::Device {
                        text_pages.extend((0..len / PAGE_SIZE).map(|i| start + i * PAGE_SIZE));
                    }
                }
                for page in 0..80u64 {
                    if let Some(d) = b.descriptor(page * PAGE_SIZE) {
                        let writable = d & AP_RO == 0;
                        let executable = d & PXN == 0 || d & UXN == 0;
                        prop_assert!(!(writable && executable), "page {page} is W+X: {d:#x}");
                    }
                }
                for addr in text_pages {
                    let d = b.descriptor(addr).unwrap();
                    prop_assert!(d & PXN == 0 && d & AP_RO != 0, "text page {addr:#x} bad: {d:#x}");
                }
            }
        }
    }
}
