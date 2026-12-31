//! MSI-X setup for the ENA function.
//!
//! Linux (`ena_enable_msix_and_set_admin_interrupts`), FreeBSD and the other reference drivers
//! enable MSI-X after the device attributes, AENQ and LLQ are configured and before any queue
//! exists, and they pass a real vector in every `CREATE_CQ`. Vector 0 serves the admin queue and
//! the AENQ; I/O queue pair `i` uses vector `i + 1` (`ENA_IO_IRQ_IDX`). c7g rejects every
//! `CREATE_CQ` with status 6 while MSI-X is off, so quack does the same setup even though it
//! polls.
//!
//! Quack has no interrupt handler, so nothing may ever be delivered:
//!
//! - every table entry is programmed with the vector control mask bit set and stays masked,
//! - the message address of every entry points at a private 4 KiB page in host memory (the
//!   "sink") instead of the interrupt controller, so a message that escaped masking would write
//!   four bytes of the vector number into that page and not reach the GIC or ITS,
//! - the driver never writes a CQ interrupt unmask register, so the device does not signal CQ
//!   events at all.
//!
//! `INTx` is disabled in the command register, as `pci_alloc_irq_vectors` does.

use crate::PciFunction;
use crate::diag::ena_log;
use crate::hal::{DmaBuf, Hal};

/// PCI configuration space offsets.
const PCI_COMMAND: u16 = 0x04;
const PCI_CAP_PTR: u16 = 0x34;
/// Status register bit 4 (capabilities list), in the upper half of the dword at `PCI_COMMAND`.
const PCI_STATUS_CAP_LIST: u32 = 1 << 20;
/// Command register: `INTx` disable.
const PCI_COMMAND_INTX_DISABLE: u32 = 1 << 10;
/// Capability ID of MSI-X.
const CAP_ID_MSIX: u8 = 0x11;
/// Longest capability list walked, which also stops a looping list.
const MAX_CAPS: usize = 48;
/// Message control (upper half of the capability's first dword).
const MC_TABLE_SIZE_MASK: u32 = 0x7ff;
const MC_FUNCTION_MASK: u32 = 1 << 14;
const MC_ENABLE: u32 = 1 << 15;
/// Table entry: address low, address high, data, vector control.
const ENTRY_SIZE: usize = 16;
const ENTRY_VECTOR_CONTROL: usize = 12;
const VECTOR_CONTROL_MASKED: u32 = 1;
/// Size of the sink page that absorbs a message that escapes masking.
const SINK_SIZE: usize = 4096;

/// Where the MSI-X structures of a function are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsixInfo {
    /// Offset of the capability in configuration space.
    pub cap_offset: u16,
    /// Number of table entries (vectors) the device offers.
    pub table_size: u16,
    pub table_bar: u8,
    pub table_offset: u32,
    pub pba_bar: u8,
    pub pba_offset: u32,
}

/// MSI-X enabled with every vector masked.
#[derive(Debug)]
pub struct Msix {
    info: MsixInfo,
    /// Keeps the message target page allocated for the device lifetime.
    sink: DmaBuf,
}

/// Why MSI-X routing failed. The table is back to masked at the sink in every case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteError {
    /// The function has no usable MSI-X capability.
    NoMsix,
    /// Entry 0 plus one entry per pair are needed.
    TooFewVectors { needed: usize, have: usize },
    /// A table entry did not read back as written.
    Readback { entry: usize },
}

/// Result of a successful routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteInfo {
    /// Entries `1..=vectors` are routed.
    pub vectors: u16,
    /// Message address written to them.
    pub address: u64,
}

/// Find the MSI-X capability of the function and check its table and PBA lie inside their BARs.
fn find<H: Hal>(hal: &H, pci: PciFunction) -> Result<MsixInfo, &'static str> {
    if hal.pci_config_read32(0) & 0xffff != u32::from(pci.vendor_id) {
        return Err("no PCI configuration space access");
    }
    if hal.pci_config_read32(PCI_COMMAND) & PCI_STATUS_CAP_LIST == 0 {
        return Err("no capability list");
    }
    let mut ptr = (hal.pci_config_read32(PCI_CAP_PTR) & 0xfc) as u16;
    let mut cap = None;
    for _ in 0..MAX_CAPS {
        if ptr < 0x40 {
            break;
        }
        let d = hal.pci_config_read32(ptr);
        if d & 0xff == u32::from(CAP_ID_MSIX) {
            cap = Some((ptr, d >> 16));
            break;
        }
        ptr = ((d >> 8) & 0xfc) as u16;
    }
    let Some((cap_offset, mc)) = cap else {
        return Err("no MSI-X capability");
    };
    let table = hal.pci_config_read32(cap_offset + 4);
    let pba = hal.pci_config_read32(cap_offset + 8);
    let table_size = (mc & MC_TABLE_SIZE_MASK) as u16 + 1;
    let info = MsixInfo {
        cap_offset,
        table_size,
        table_bar: (table & 7) as u8,
        table_offset: table & !7,
        pba_bar: (pba & 7) as u8,
        pba_offset: pba & !7,
    };
    let table_end = u64::from(info.table_offset) + u64::from(table_size) * ENTRY_SIZE as u64;
    let pba_end = u64::from(info.pba_offset) + u64::from(table_size).div_ceil(64) * 8;
    if info.table_bar > 5 || info.pba_bar > 5 {
        return Err("table or PBA in a reserved BAR");
    }
    if table_end > hal.bar_size(info.table_bar) || pba_end > hal.bar_size(info.pba_bar) {
        return Err("table or PBA outside the mapped BAR");
    }
    Ok(info)
}

impl Msix {
    /// Enable MSI-X with every vector masked. Returns `None` (after logging why) when the
    /// function has no usable MSI-X capability. The driver then creates CQs without a vector.
    pub(crate) fn enable<H: Hal>(hal: &H, pci: PciFunction) -> Option<Self> {
        let info = match find(hal, pci) {
            Ok(i) => i,
            Err(why) => {
                ena_log!(hal, "MSI-X: unavailable ({why}); CQs get no vector");
                return None;
            }
        };
        let sink = hal.dma_alloc(SINK_SIZE, 4096);
        // Set Enable and Function Mask together, so nothing can be delivered while the table
        // is written.
        write_message_control(hal, info.cap_offset, |mc| mc | MC_ENABLE | MC_FUNCTION_MASK);
        let table = |i: usize, field: usize| info.table_offset as usize + i * ENTRY_SIZE + field;
        for i in 0..usize::from(info.table_size) {
            let w = |field, v| hal.mmio_write32(info.table_bar, table(i, field), v);
            w(ENTRY_VECTOR_CONTROL, VECTOR_CONTROL_MASKED);
            w(0, sink.phys as u32);
            w(4, (sink.phys >> 32) as u32);
            w(8, i as u32);
            w(ENTRY_VECTOR_CONTROL, VECTOR_CONTROL_MASKED);
        }
        // `pci_alloc_irq_vectors` also turns INTx off. Write only the command half: the status
        // half of the dword is write-one-to-clear.
        let cmd = hal.pci_config_read32(PCI_COMMAND) & 0xffff;
        hal.pci_config_write32(PCI_COMMAND, cmd | PCI_COMMAND_INTX_DISABLE);
        let all_masked = (0..usize::from(info.table_size)).all(|i| {
            hal.mmio_read32(info.table_bar, table(i, ENTRY_VECTOR_CONTROL)) & VECTOR_CONTROL_MASKED
                != 0
        });
        // Linux clears Function Mask once the table is written and unmasks vectors one at a time
        // in `request_irq`. Quack never unmasks a vector, so the per-vector masks are enough.
        // If any read back as unmasked, keep the function-wide mask as well.
        if all_masked {
            write_message_control(hal, info.cap_offset, |mc| mc & !MC_FUNCTION_MASK);
        }
        let mc = hal.pci_config_read32(info.cap_offset) >> 16;
        ena_log!(
            hal,
            "MSI-X: capability at {:#x}, {} vector(s), table BAR{}+{:#x}, PBA BAR{}+{:#x}; \
             message control {mc:#06x} (enabled {}, function mask {}), {} entries masked, \
             message target {:#x}, INTx off",
            info.cap_offset,
            info.table_size,
            info.table_bar,
            info.table_offset,
            info.pba_bar,
            info.pba_offset,
            u8::from(mc & MC_ENABLE != 0),
            u8::from(mc & MC_FUNCTION_MASK != 0),
            if all_masked { "all" } else { "NOT all" },
            sink.phys,
        );
        Some(Self { info, sink })
    }

    /// Unmask the first `count` table entries (the admin vector and the I/O vectors), as Linux's
    /// `request_irq` does before `CREATE_CQ`. Their messages still target the private sink page
    /// and no CQ interrupt unmask register is written. Only the `ena-probe` matrix uses this.
    pub(crate) fn unmask<H: Hal>(&self, hal: &H, count: usize) {
        let count = count.min(usize::from(self.info.table_size));
        for i in 0..count {
            let off = self.info.table_offset as usize + i * ENTRY_SIZE + ENTRY_VECTOR_CONTROL;
            hal.mmio_write32(self.info.table_bar, off, 0);
        }
        ena_log!(
            hal,
            "MSI-X: {count} table entries unmasked (message target {:#x})",
            self.sink.phys
        );
    }

    /// Point entries `1..=pairs` at `address` with data equal to the entry index and unmask them.
    /// Entry 0 and the entries beyond `pairs` stay masked at the sink.
    ///
    /// Each entry is written masked first, then address and data, then unmasked. Every entry is
    /// read back afterwards. On any mismatch the whole table goes back to masked at the sink and
    /// the first bad entry is reported.
    pub(crate) fn route_io_vectors<H: Hal>(
        &self,
        hal: &H,
        pairs: usize,
        address: u64,
    ) -> Result<(), RouteError> {
        let have = usize::from(self.info.table_size);
        if pairs + 1 > have {
            return Err(RouteError::TooFewVectors {
                needed: pairs + 1,
                have,
            });
        }
        // Start from a known state, whatever an earlier route left.
        self.unroute(hal);
        for i in 1..=pairs {
            let w = |field, v| hal.mmio_write32(self.info.table_bar, self.entry(i, field), v);
            w(ENTRY_VECTOR_CONTROL, VECTOR_CONTROL_MASKED);
            w(0, address as u32);
            w(4, (address >> 32) as u32);
            w(8, i as u32);
            w(ENTRY_VECTOR_CONTROL, 0);
        }
        let bad = (0..have).find(|&i| {
            let r = |field| hal.mmio_read32(self.info.table_bar, self.entry(i, field));
            let (want_addr, want_ctl) = if (1..=pairs).contains(&i) {
                (address, 0)
            } else {
                (self.sink.phys, VECTOR_CONTROL_MASKED)
            };
            let got = u64::from(r(0)) | u64::from(r(4)) << 32;
            got != want_addr
                || r(8) != i as u32
                || r(ENTRY_VECTOR_CONTROL) & VECTOR_CONTROL_MASKED != want_ctl
        });
        if let Some(entry) = bad {
            self.unroute(hal);
            ena_log!(
                hal,
                "MSI-X: routing readback mismatch at entry {entry}; all entries masked at the sink again"
            );
            return Err(RouteError::Readback { entry });
        }
        ena_log!(
            hal,
            "MSI-X: entries 1..={pairs} routed to {address:#x} and unmasked"
        );
        Ok(())
    }

    /// Put every entry back to masked, aimed at the sink, with data equal to its index.
    pub(crate) fn unroute<H: Hal>(&self, hal: &H) {
        for i in 0..usize::from(self.info.table_size) {
            let w = |field, v| hal.mmio_write32(self.info.table_bar, self.entry(i, field), v);
            w(ENTRY_VECTOR_CONTROL, VECTOR_CONTROL_MASKED);
            w(0, self.sink.phys as u32);
            w(4, (self.sink.phys >> 32) as u32);
            w(8, i as u32);
        }
    }

    /// BAR offset of `field` of table entry `i`.
    fn entry(&self, i: usize, field: usize) -> usize {
        self.info.table_offset as usize + i * ENTRY_SIZE + field
    }

    /// Location and size of the structures.
    #[must_use]
    pub fn info(&self) -> &MsixInfo {
        &self.info
    }

    /// Queue pairs the table can serve: vector 0 is for the admin queue and pair `i` uses vector
    /// `i + 1`. At least one, because a pair may share vector 0 when the table has a single entry.
    #[must_use]
    pub fn max_pairs(&self) -> usize {
        (usize::from(self.info.table_size) - 1).max(1)
    }

    /// Vector of queue pair `pair` (`ENA_IO_IRQ_IDX`), shared by its tx and rx CQ.
    #[must_use]
    pub fn vector_for_pair(&self, pair: usize) -> u32 {
        (pair + 1).min(usize::from(self.info.table_size) - 1) as u32
    }

    /// First 32 pending bits of the PBA. A set bit means the device raised that vector while it
    /// was masked.
    #[must_use]
    pub(crate) fn pending<H: Hal>(&self, hal: &H) -> u32 {
        hal.mmio_read32(self.info.pba_bar, self.info.pba_offset as usize)
    }

    /// Message target page; messages that escape masking land here.
    #[must_use]
    pub fn sink(&self) -> DmaBuf {
        self.sink
    }
}

/// Read-modify-write the message control half of the capability's first dword.
fn write_message_control<H: Hal>(hal: &H, cap: u16, f: impl FnOnce(u32) -> u32) {
    let d = hal.pci_config_read32(cap);
    let mc = f(d >> 16) & 0xffff;
    hal.pci_config_write32(cap, mc << 16 | (d & 0xffff));
}

/// Mask every table entry of the function again, whatever state an earlier attempt left. Does
/// nothing when the function has no usable MSI-X capability.
#[cfg(feature = "ena-probe")]
pub(crate) fn mask_all<H: Hal>(hal: &H, pci: PciFunction) {
    let Ok(info) = find(hal, pci) else { return };
    for i in 0..usize::from(info.table_size) {
        let off = info.table_offset as usize + i * ENTRY_SIZE + ENTRY_VECTOR_CONTROL;
        hal.mmio_write32(info.table_bar, off, VECTOR_CONTROL_MASKED);
    }
}
