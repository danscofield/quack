//! `GICv3` Interrupt Translation Service: pure layer.
//!
//! Register offsets, command encoding, table sizing and LPI layout. Nothing in this module
//! touches hardware, so every function is unit-tested on the host. Field positions follow
//! the Arm GICv3/v4 architecture specification (IHI 0069), chapters "The ITS" and
//! "The GIC Redistributor".

// --- Register offsets (ITS control frame) ---------------------------------------------

/// `GITS_CTLR`: `Enabled` is bit 0, `Quiescent` is bit 31.
pub const GITS_CTLR: u64 = 0x0000;
/// `GITS_CTLR.Enabled`.
pub const GITS_CTLR_ENABLED: u32 = 1;
/// `GITS_CTLR.Quiescent`.
pub const GITS_CTLR_QUIESCENT: u32 = 1 << 31;
/// `GITS_TYPER`.
pub const GITS_TYPER: u64 = 0x0008;
/// `GITS_CBASER`.
pub const GITS_CBASER: u64 = 0x0080;
/// `GITS_CWRITER`: offset in bits 19:5, `Retry` in bit 0.
pub const GITS_CWRITER: u64 = 0x0088;
/// `GITS_CREADR`: offset in bits 19:5, `Stalled` in bit 0.
pub const GITS_CREADR: u64 = 0x0090;
/// `GITS_BASER0`; register `n` is at `GITS_BASER0 + 8 * n`.
pub const GITS_BASER0: u64 = 0x0100;
/// Number of `GITS_BASER` registers.
pub const GITS_BASER_COUNT: usize = 8;
/// `GITS_TRANSLATER` in the translation frame, offset from the ITS base.
pub const GITS_TRANSLATER: u64 = 0x1_0040;
/// Size of the ITS register region (control frame plus translation frame).
pub const ITS_FRAME_SIZE: u64 = 0x2_0000;

/// `GITS_CREADR.Stalled`.
pub const GITS_CREADR_STALLED: u64 = 1;
/// Mask of the queue offset in `GITS_CREADR` and `GITS_CWRITER` (bits 19:5).
pub const GITS_QUEUE_OFFSET_MASK: u64 = 0xF_FFE0;

// `GITS_BASER` fields.
/// `GITS_BASER.Type` for the device table.
pub const BASER_TYPE_DEVICES: u8 = 1;
/// `GITS_BASER.Type` for the collection table.
pub const BASER_TYPE_COLLECTIONS: u8 = 4;

// --- LPI layout -------------------------------------------------------------------------

/// First LPI INTID.
pub const LPI_BASE: u32 = 8192;
/// INTID width used for LPIs: INTIDs 8192..=65535. Linux programs `GICR_PROPBASER.IDbits`
/// from `GICD_TYPER.IDbits`, which is 16 on Graviton; quack does the same.
pub const LPI_ID_BITS: u32 = 16;
/// Alignment of the LPI configuration table (Linux uses 64 KiB).
pub const LPI_CONFIG_ALIGN: usize = 64 * 1024;
/// Size of the LPI configuration table: one byte per LPI.
pub const LPI_CONFIG_BYTES: usize = (1 << LPI_ID_BITS) - LPI_BASE as usize;
/// Size of one LPI pending table.
pub const LPI_PENDING_BYTES: usize = 64 * 1024;
/// Priority used for every LPI.
pub const LPI_PRIORITY: u8 = 0x80;
/// LPI configuration byte: priority 0x80, RES1 bit 1, enable bit 0.
pub const LPI_CONFIG_ENABLE: u8 = 0x83;
/// Size of one ITS command.
pub const CMD_BYTES: usize = 32;

/// `GITS_TYPER` fields the driver uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GitsTyper {
    /// Physical LPIs supported (bit 0).
    pub physical: bool,
    /// ITT entry size in bytes (bits 7:4, plus one).
    pub itt_entry_size: u8,
    /// `EventID` width in bits (bits 12:8, plus one).
    pub event_id_bits: u8,
    /// `DeviceID` width in bits (bits 17:13, plus one).
    pub device_id_bits: u8,
    /// Redistributors are addressed by physical address in commands (bit 19).
    pub pta: bool,
    /// Collection ID width in bits (bits 35:32 plus one when bit 36 is set, else 16).
    pub collection_id_bits: u8,
}

impl GitsTyper {
    /// Decodes a raw `GITS_TYPER` value.
    #[must_use]
    pub fn decode(raw: u64) -> Self {
        let cil = raw >> 36 & 1 != 0;
        Self {
            physical: raw & 1 != 0,
            itt_entry_size: ((raw >> 4 & 0xf) + 1) as u8,
            event_id_bits: ((raw >> 8 & 0x1f) + 1) as u8,
            device_id_bits: ((raw >> 13 & 0x1f) + 1) as u8,
            pta: raw >> 19 & 1 != 0,
            collection_id_bits: if cil { ((raw >> 32 & 0xf) + 1) as u8 } else { 16 },
        }
    }
}

// --- Commands -----------------------------------------------------------------------------

const CMD_INT: u64 = 0x03;
const CMD_SYNC: u64 = 0x05;
const CMD_MAPD: u64 = 0x08;
const CMD_MAPC: u64 = 0x09;
const CMD_MAPTI: u64 = 0x0A;
const CMD_INV: u64 = 0x0C;
const CMD_INVALL: u64 = 0x0D;
const CMD_DISCARD: u64 = 0x0F;

/// `RDbase` field in a command doubleword: bits 51:16.
const RDBASE_MASK: u64 = 0x000F_FFFF_FFFF_0000;
/// ITT address field in MAPD: bits 51:8.
const ITT_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_FF00;
const VALID: u64 = 1 << 63;

/// An ITS command.
///
/// `rdbase` holds the field exactly as it sits in the command (bits 51:16, see
/// [`rdbase_field`]). `size_bits` is the raw MAPD `Size` field (`EventID` bits minus one).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmd {
    /// Maps a collection to a redistributor.
    Mapc { icid: u16, rdbase: u64, valid: bool },
    /// Maps a device to its interrupt translation table.
    Mapd { device_id: u32, itt_pa: u64, size_bits: u8, valid: bool },
    /// Maps `(DeviceID, EventID)` to a physical INTID and a collection.
    Mapti { device_id: u32, event_id: u32, pintid: u32, icid: u16 },
    /// Re-reads the LPI configuration of an event.
    Inv { device_id: u32, event_id: u32 },
    /// Re-reads the LPI configuration of every LPI in a collection.
    Invall { icid: u16 },
    /// Raises an event by software.
    Int { device_id: u32, event_id: u32 },
    /// Removes an event mapping and clears its pending state.
    Discard { device_id: u32, event_id: u32 },
    /// Waits until earlier commands are visible to the redistributor.
    Sync { rdbase: u64 },
}

impl Cmd {
    /// Encodes the command as four doublewords. Bits outside the defined fields are zero.
    #[must_use]
    pub fn encode(&self) -> [u64; 4] {
        match *self {
            Self::Mapc { icid, rdbase, valid } => [
                CMD_MAPC,
                0,
                u64::from(icid) | rdbase & RDBASE_MASK | if valid { VALID } else { 0 },
                0,
            ],
            Self::Mapd { device_id, itt_pa, size_bits, valid } => [
                CMD_MAPD | u64::from(device_id) << 32,
                u64::from(size_bits & 0x1f),
                itt_pa & ITT_ADDR_MASK | if valid { VALID } else { 0 },
                0,
            ],
            Self::Mapti { device_id, event_id, pintid, icid } => [
                CMD_MAPTI | u64::from(device_id) << 32,
                u64::from(event_id) | u64::from(pintid) << 32,
                u64::from(icid),
                0,
            ],
            Self::Inv { device_id, event_id } => {
                [CMD_INV | u64::from(device_id) << 32, u64::from(event_id), 0, 0]
            }
            Self::Invall { icid } => [CMD_INVALL, 0, u64::from(icid), 0],
            Self::Int { device_id, event_id } => {
                [CMD_INT | u64::from(device_id) << 32, u64::from(event_id), 0, 0]
            }
            Self::Discard { device_id, event_id } => {
                [CMD_DISCARD | u64::from(device_id) << 32, u64::from(event_id), 0, 0]
            }
            Self::Sync { rdbase } => [CMD_SYNC, 0, rdbase & RDBASE_MASK, 0],
        }
    }

    /// Decodes four doublewords. Returns `None` for an unknown command id.
    #[must_use]
    pub fn decode(w: [u64; 4]) -> Option<Self> {
        let device_id = (w[0] >> 32) as u32;
        let event_id = w[1] as u32;
        Some(match w[0] & 0xff {
            CMD_MAPC => Self::Mapc {
                icid: w[2] as u16,
                rdbase: w[2] & RDBASE_MASK,
                valid: w[2] & VALID != 0,
            },
            CMD_MAPD => Self::Mapd {
                device_id,
                itt_pa: w[2] & ITT_ADDR_MASK,
                size_bits: (w[1] & 0x1f) as u8,
                valid: w[2] & VALID != 0,
            },
            CMD_MAPTI => Self::Mapti { device_id, event_id, pintid: (w[1] >> 32) as u32, icid: w[2] as u16 },
            CMD_INV => Self::Inv { device_id, event_id },
            CMD_INVALL => Self::Invall { icid: w[2] as u16 },
            CMD_INT => Self::Int { device_id, event_id },
            CMD_DISCARD => Self::Discard { device_id, event_id },
            CMD_SYNC => Self::Sync { rdbase: w[2] & RDBASE_MASK },
            _ => return None,
        })
    }
}

/// Command ring bookkeeping: byte offsets, power-of-two size, one slot always free.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CmdRing {
    size: usize,
    write: usize,
}

impl CmdRing {
    /// Creates an empty ring of `size` bytes (a power of two and a multiple of [`CMD_BYTES`]).
    ///
    /// # Panics
    /// Panics when `size` is not a power of two of at least two commands.
    #[must_use]
    pub fn new(size: usize) -> Self {
        assert!(size.is_power_of_two() && size >= 2 * CMD_BYTES, "bad command ring size");
        Self { size, write: 0 }
    }

    /// Reserves the next slot given the hardware read offset and returns its byte offset.
    /// Returns `None` when the ring is full (the slot would catch up with `read`).
    pub fn push(&mut self, read: usize) -> Option<usize> {
        let next = (self.write + CMD_BYTES) % self.size;
        if next == read % self.size {
            return None;
        }
        let slot = self.write;
        self.write = next;
        Some(slot)
    }

    /// Value for `GITS_CWRITER`: the byte offset of the next free slot.
    #[must_use]
    pub fn cwriter(&self) -> u64 {
        self.write as u64
    }

    /// Byte offset of the next free slot.
    #[must_use]
    pub fn write_offset(&self) -> usize {
        self.write
    }

    /// Ring size in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }
}

// --- Tables -----------------------------------------------------------------------------------

/// Page size of an ITS table (`GITS_BASER.Page_Size`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PageSize {
    /// 4 KiB (encoding 0).
    K4,
    /// 16 KiB (encoding 1).
    K16,
    /// 64 KiB (encoding 2).
    K64,
}

impl PageSize {
    /// Size in bytes.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::K4 => 4096,
            Self::K16 => 16 * 1024,
            Self::K64 => 64 * 1024,
        }
    }

    /// The `Page_Size` field value.
    #[must_use]
    pub const fn code(self) -> u64 {
        match self {
            Self::K4 => 0,
            Self::K16 => 1,
            Self::K64 => 2,
        }
    }

    /// Decodes a `Page_Size` field value; the reserved value 3 reads as 64 KiB.
    #[must_use]
    pub const fn from_code(code: u64) -> Self {
        match code & 3 {
            0 => Self::K4,
            1 => Self::K16,
            _ => Self::K64,
        }
    }
}

/// Memory attributes for a table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cacheability {
    /// Normal non-cacheable, non-shareable (used when the GIC is not coherent).
    NonCacheable,
    /// Normal write-back, read/write-allocate, inner shareable.
    WbIs,
}

impl Cacheability {
    /// Inner cacheability field value.
    const fn inner(self) -> u64 {
        match self {
            Self::NonCacheable => 0b001,
            Self::WbIs => 0b111,
        }
    }

    /// Shareability field value.
    const fn shareability(self) -> u64 {
        match self {
            Self::NonCacheable => 0b00,
            Self::WbIs => 0b01,
        }
    }
}

/// Kind of ITS table that lives in a `GITS_BASER`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TableKind {
    /// Device table.
    Devices,
    /// Collection table.
    Collections,
}

/// Maximum number of pages a `GITS_BASER` can describe.
pub const BASER_MAX_PAGES: usize = 256;

/// Sizing result for one `GITS_BASER` table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BaserPlan {
    /// Page size.
    pub page_size: PageSize,
    /// Pages allocated (1..=256). For an indirect table these hold the L1 table.
    pub pages: u16,
    /// One-level indirect table.
    pub indirect: bool,
    /// Entry size in bytes.
    pub entry_size: u8,
}

impl BaserPlan {
    /// Bytes to allocate for the table (the L1 table when indirect).
    #[must_use]
    pub fn bytes(self) -> usize {
        usize::from(self.pages) * self.page_size.bytes()
    }
}

/// Sizes a table of `ids` entries of `entry_size` bytes.
///
/// With `indirect_ok`, uses a two-level table (8-byte L1 entries, one per L2 page) whenever the
/// flat table needs more than one page, as Linux does. Otherwise the table is flat.
/// Returns `None` when neither fits, or for `entry_size` outside 1..=32 or `ids == 0`.
#[must_use]
pub fn plan_table(entry_size: u8, ids: u64, page_size: PageSize, indirect_ok: bool) -> Option<BaserPlan> {
    if !(1..=32).contains(&entry_size) || ids == 0 {
        return None;
    }
    let ps = page_size.bytes() as u64;
    let bytes = ids.checked_mul(u64::from(entry_size))?;
    let flat_pages = bytes.div_ceil(ps);
    if !indirect_ok || flat_pages <= 1 {
        return (flat_pages <= BASER_MAX_PAGES as u64)
            .then_some(BaserPlan { page_size, pages: flat_pages as u16, indirect: false, entry_size });
    }
    let l1_pages = (flat_pages * 8).div_ceil(ps);
    (l1_pages <= BASER_MAX_PAGES as u64).then_some(BaserPlan {
        page_size,
        pages: l1_pages as u16,
        indirect: true,
        entry_size,
    })
}

/// Physical address field of `GITS_BASER` for a page size.
/// 4 KiB and 16 KiB pages hold PA\[47:12\] in bits 47:12. 64 KiB pages hold PA\[47:16\] in bits
/// 47:16 and PA\[51:48\] in bits 15:12.
fn baser_pa(pa: u64, page_size: PageSize) -> u64 {
    match page_size {
        PageSize::K4 => pa & 0x0000_FFFF_FFFF_F000,
        PageSize::K16 => pa & 0x0000_FFFF_FFFF_C000,
        PageSize::K64 => (pa & 0x0000_FFFF_FFFF_0000) | (pa >> 48 & 0xf) << 12,
    }
}

/// Encodes a `GITS_BASER` write: `Valid`, `Indirect`, cacheability, shareability, page size,
/// `Size` (pages minus one) and the physical address. `Type` and `Entry_Size` are read-only
/// and left zero.
#[must_use]
pub fn encode_baser(plan: BaserPlan, pa: u64, cache: Cacheability) -> u64 {
    VALID
        | u64::from(plan.indirect) << 62
        | cache.inner() << 59
        | cache.shareability() << 10
        | plan.page_size.code() << 8
        | u64::from(plan.pages.saturating_sub(1) & 0xff)
        | baser_pa(pa, plan.page_size)
}

/// Encodes `GITS_CBASER`: `Valid`, cacheability, shareability, PA\[51:12\] and `Size`
/// (4 KiB pages minus one).
#[must_use]
pub fn encode_cbaser(pa: u64, pages: u8, cache: Cacheability) -> u64 {
    VALID
        | cache.inner() << 59
        | cache.shareability() << 10
        | (pa & 0x000F_FFFF_FFFF_F000)
        | u64::from(pages.saturating_sub(1))
}

/// Encodes `GICR_PROPBASER`: `IDbits` (bits minus one), inner cacheability, shareability and
/// PA\[51:12\].
#[must_use]
pub fn encode_propbaser(pa: u64, id_bits: u32, cache: Cacheability) -> u64 {
    u64::from(id_bits.saturating_sub(1) & 0x1f)
        | cache.inner() << 7
        | cache.shareability() << 10
        | (pa & 0x000F_FFFF_FFFF_F000)
}

/// Encodes `GICR_PENDBASER`: inner cacheability, shareability, PA\[51:16\] and `PTZ` (bit 62).
#[must_use]
pub fn encode_pendbaser(pa: u64, cache: Cacheability, ptz: bool) -> u64 {
    cache.inner() << 7
        | cache.shareability() << 10
        | (pa & 0x000F_FFFF_FFFF_0000)
        | u64::from(ptz) << 62
}

/// Bytes of one interrupt translation table: `2^event_id_bits` entries of `itt_entry_size`.
#[must_use]
pub fn itt_bytes(event_id_bits: u8, itt_entry_size: u8) -> usize {
    (1usize << event_id_bits) * usize::from(itt_entry_size)
}

/// The LPI owned by `core`.
#[must_use]
pub fn lpi_for_core(core: usize) -> u32 {
    LPI_BASE + core as u32
}

/// First LPI used by the per-core self-test, above every queue LPI (at most 32 queue pairs).
pub const SELFTEST_LPI_BASE: u32 = LPI_BASE + 64;

/// The LPI `core`'s self-test raises. It never equals a queue LPI, so the self-test's `MAPTI`
/// and `DISCARD` do not touch the mapping of a real device event. It stays inside the first 128
/// LPIs, the range a hypervisor may restrict guests to (`GICD_TYPER.num_LPIs`), so cores 64 apart
/// share one; self-tests of such cores may then see each other's LPI and fail, never pass falsely.
#[must_use]
pub fn selftest_lpi_for_core(core: usize) -> u32 {
    SELFTEST_LPI_BASE + (core % 64) as u32
}

/// The `EventID` of `core`'s self-test: above every queue event, distinct per core, so
/// concurrent self-tests never map the same event. The ITT holds `2 * pairs + 1` events.
#[must_use]
pub fn selftest_event(pairs: usize, core: usize) -> u32 {
    (pairs + 1 + core) as u32
}

/// The `EventID` of queue pair `pair`: its MSI-X vector index. Vector 0 is the admin queue.
#[must_use]
pub fn event_for_pair(pair: usize) -> u32 {
    pair as u32 + 1
}

/// The `RDbase` field of a command, positioned at bits 51:16. With `GITS_TYPER.PTA` set it is
/// the redistributor physical address, otherwise the processor number.
#[must_use]
pub fn rdbase_field(pta: bool, rd_phys: u64, proc_number: u32) -> u64 {
    if pta {
        rd_phys & RDBASE_MASK
    } else {
        u64::from(proc_number) << 16 & RDBASE_MASK
    }
}

// --- Driver ---------------------------------------------------------------------------------

/// Upper bound for every wait on the ITS (quiescence, command completion): 100 ms.
pub const ITS_TIMEOUT_US: u64 = 100_000;

/// Queue address field of `GITS_CBASER`: bits 51:12.
const CBASER_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// `GITS_BASER.Indirect`.
const BASER_INDIRECT: u64 = 1 << 62;
/// Shareability field of `GITS_BASER`, `GITS_CBASER`: bits 11:10.
const SHAREABILITY_SHIFT: u32 = 10;
/// Command queue size: one 4 KiB page, 128 commands.
/// Command queue size and alignment: 64 KiB, as Linux uses. The architecture requires a 64 KiB
/// aligned queue; KVM's virtual ITS clears `GITS_CBASER` bits 15:12, so a queue that is only
/// 4 KiB aligned is read from the wrong address.
const QUEUE_BYTES: usize = 64 * 1024;
const QUEUE_ALIGN: usize = 64 * 1024;

/// A zeroed, identity-mapped DMA allocation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DmaRegion {
    /// Physical address.
    pub pa: u64,
    /// Virtual address the CPU uses to access the region.
    pub virt: usize,
    /// Length in bytes.
    pub len: usize,
}

/// Hardware access of the ITS driver: MMIO at offsets from the ITS base, DMA memory, cache
/// maintenance and a clock. The target implements it with real registers, tests with a
/// software ITS.
pub trait ItsHw {
    /// Reads a 32-bit register at `its_off`.
    fn read32(&self, its_off: u64) -> u32;
    /// Reads a 64-bit register at `its_off`.
    fn read64(&self, its_off: u64) -> u64;
    /// Writes a 32-bit register at `its_off`.
    fn write32(&self, its_off: u64, v: u32);
    /// Writes a 64-bit register at `its_off`.
    fn write64(&self, its_off: u64, v: u64);
    /// Allocates zeroed, identity-mapped memory.
    fn dma_alloc(&self, len: usize, align: usize) -> Option<DmaRegion>;
    /// Cleans the data cache for `[addr, addr + len)` (`dc cvac` plus `dsb`). Called only when
    /// the ITS is not coherent.
    fn clean(&self, addr: u64, len: usize);
    /// Microseconds from a monotonic clock.
    fn now_us(&self) -> u64;
    /// Orders earlier normal-memory writes before later device writes (`dsb sy` on the target).
    fn barrier(&self) {
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    }
    /// Called with each command as it is written to the queue (debug logging hook).
    fn log_cmd(&self, _cmd: &Cmd, _words: [u64; 4]) {}
}

/// Errors of the ITS driver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ItsError {
    /// The ITS has no device table.
    NoDeviceTable,
    /// A table (or an ID or event width) does not fit the ITS limits.
    TableTooLarge,
    /// No page size was accepted for a table.
    PageSize,
    /// DMA allocation failed.
    AllocFailed,
    /// The ITS did not quiesce or consume the commands within 100 ms.
    QueueTimeout,
    /// `GITS_CREADR.Stalled` is set.
    QueueStalled,
    /// `GITS_CBASER` reads back a different queue address than the one programmed.
    QueueAddress,
    /// The command queue has no free slot.
    QueueFull,
    /// `GITS_TYPER` does not report physical LPI support.
    BadTyper,
}

#[derive(Clone, Copy, Debug)]
struct Table {
    kind: TableKind,
    plan: BaserPlan,
    region: DmaRegion,
}

/// `GICv3` ITS driver.
#[derive(Debug)]
pub struct ItsDriver<H: ItsHw> {
    hw: H,
    typer: GitsTyper,
    queue: DmaRegion,
    ring: CmdRing,
    coherent: bool,
    tables: [Option<Table>; GITS_BASER_COUNT],
    max_device_id: u32,
}

impl<H: ItsHw> ItsDriver<H> {
    /// Initializes the ITS: disables it, waits for quiescence, programs the device and collection
    /// tables and the command queue, then enables it last. The device table covers
    /// `max_device_id`, the collection table covers [`MAX_CORES`](crate::percpu::MAX_CORES).
    ///
    /// Call once, on the boot core, before any secondary core runs. On `Err`, `GITS_CTLR.Enabled`
    /// is clear.
    ///
    /// # Errors
    /// See [`ItsError`].
    pub fn init(hw: H, max_device_id: u32) -> Result<Self, ItsError> {
        let typer = GitsTyper::decode(hw.read64(GITS_TYPER));
        if !typer.physical {
            return Err(ItsError::BadTyper);
        }
        if u32::from(typer.device_id_bits) < 32 && u64::from(max_device_id) >= 1 << typer.device_id_bits {
            return Err(ItsError::TableTooLarge);
        }
        // Like Linux, cover every DeviceID the ITS supports (capped at 2^20 entries).
        let max_device_id = max_device_id.max(((1u64 << typer.device_id_bits.min(20)) - 1) as u32);
        hw.write32(GITS_CTLR, hw.read32(GITS_CTLR) & !GITS_CTLR_ENABLED);
        wait(&hw, || hw.read32(GITS_CTLR) & GITS_CTLR_QUIESCENT != 0)?;

        let mut coherent = true;
        let mut tables = [None; GITS_BASER_COUNT];
        let mut have_devices = false;
        for (n, slot) in tables.iter_mut().enumerate() {
            let reg = GITS_BASER0 + 8 * n as u64;
            let b = hw.read64(reg);
            let (kind, ids, indirect_ok) = match (b >> 56 & 7) as u8 {
                BASER_TYPE_DEVICES => (TableKind::Devices, u64::from(max_device_id) + 1, true),
                BASER_TYPE_COLLECTIONS => (TableKind::Collections, crate::percpu::MAX_CORES as u64, false),
                _ => continue,
            };
            let entry_size = ((b >> 48 & 0x1f) + 1) as u8;
            let (plan, region, rb) = program_baser(&hw, reg, entry_size, ids, indirect_ok)?;
            coherent &= rb >> SHAREABILITY_SHIFT & 3 != 0;
            have_devices |= kind == TableKind::Devices;
            *slot = Some(Table { kind, plan, region });
        }
        if !have_devices {
            return Err(ItsError::NoDeviceTable);
        }

        let queue = hw.dma_alloc(QUEUE_BYTES, QUEUE_ALIGN).ok_or(ItsError::AllocFailed)?;
        hw.write64(GITS_CBASER, encode_cbaser(queue.pa, (QUEUE_BYTES / 4096) as u8, Cacheability::WbIs));
        // The ITS must read commands from the memory the driver writes them to.
        if hw.read64(GITS_CBASER) & CBASER_ADDR_MASK != queue.pa & CBASER_ADDR_MASK {
            return Err(ItsError::QueueAddress);
        }
        coherent &= hw.read64(GITS_CBASER) >> SHAREABILITY_SHIFT & 3 != 0;
        hw.write64(GITS_CWRITER, 0);

        if !coherent {
            hw.clean(queue.pa, queue.len);
            for t in tables.iter().flatten() {
                hw.clean(t.region.pa, t.region.len);
            }
        }
        hw.barrier();
        hw.write32(GITS_CTLR, hw.read32(GITS_CTLR) | GITS_CTLR_ENABLED);
        Ok(Self {
            hw,
            typer,
            queue,
            ring: CmdRing::new(QUEUE_BYTES),
            coherent,
            tables,
            max_device_id,
        })
    }

    /// Physical address of the command queue the driver writes.
    #[must_use]
    pub fn queue_pa(&self) -> u64 {
        self.queue.pa
    }

    /// The decoded `GITS_TYPER`.
    #[must_use]
    pub fn typer(&self) -> GitsTyper {
        self.typer
    }

    /// Debug: treat the ITS as non-coherent from now on (clean every command, ITT, and table
    /// entry), and clean the queue and tables written so far.
    pub fn force_cache_maintenance(&mut self) {
        self.coherent = false;
        self.hw.clean(self.queue.pa, self.queue.len);
        for t in self.tables.iter().flatten() {
            self.hw.clean(t.region.pa, t.region.len);
        }
    }

    /// Whether the ITS reads its tables and queue coherently (no cache cleaning needed).
    #[must_use]
    pub fn coherent(&self) -> bool {
        self.coherent
    }

    /// Access to the hardware, for the owner's other register accesses.
    #[must_use]
    pub fn hw(&self) -> &H {
        &self.hw
    }

    /// `MAPD` with a fresh interrupt translation table of `2^event_bits` events (no `SYNC`, as in
    /// Linux). For a two-level device table the second-level page is allocated first.
    ///
    /// # Errors
    /// [`ItsError::TableTooLarge`] when the `DeviceID` or event width exceeds what the ITS or the
    /// table supports, [`ItsError::AllocFailed`], or a queue error.
    pub fn map_device(&mut self, device_id: u32, event_bits: u8) -> Result<(), ItsError> {
        if device_id > self.max_device_id || event_bits == 0 || event_bits > self.typer.event_id_bits {
            return Err(ItsError::TableTooLarge);
        }
        self.ensure_l2(device_id)?;
        let len = itt_bytes(event_bits, self.typer.itt_entry_size).max(256);
        let itt = self.hw.dma_alloc(len, 256).ok_or(ItsError::AllocFailed)?;
        // The ITT has no shareability field, so its attributes are implementation defined.
        // Like Linux (`its_create_device`), always clean it to the point of coherency.
        self.hw.clean(itt.pa, itt.len);
        // Like Linux, MAPD is not followed by SYNC: it targets no redistributor.
        self.submit(&[Cmd::Mapd { device_id, itt_pa: itt.pa, size_bits: event_bits - 1, valid: true }])
    }

    /// `MAPC` for collection `icid`, `INVALL` (as Linux does), then `SYNC` to `rdbase`.
    ///
    /// # Errors
    /// A queue error.
    pub fn map_collection(&mut self, icid: u16, rdbase: u64) -> Result<(), ItsError> {
        self.submit(&[Cmd::Mapc { icid, rdbase, valid: true }, Cmd::Invall { icid }, Cmd::Sync { rdbase }])
    }

    /// `MAPTI`: maps `(device_id, event)` to `lpi` in collection `icid`. The caller follows with
    /// [`invalidate`](Self::invalidate), which ends the group with `SYNC`.
    ///
    /// # Errors
    /// A queue error.
    pub fn map_event(&mut self, device_id: u32, event: u32, lpi: u32, icid: u16) -> Result<(), ItsError> {
        self.submit(&[Cmd::Mapti { device_id, event_id: event, pintid: lpi, icid }])
    }

    /// `INV` then `SYNC` to `rdbase`.
    ///
    /// # Errors
    /// A queue error.
    pub fn invalidate(&mut self, device_id: u32, event: u32, rdbase: u64) -> Result<(), ItsError> {
        self.submit(&[Cmd::Inv { device_id, event_id: event }, Cmd::Sync { rdbase }])
    }

    /// `INT` then `SYNC` to `rdbase`.
    ///
    /// # Errors
    /// A queue error.
    pub fn raise(&mut self, device_id: u32, event: u32, rdbase: u64) -> Result<(), ItsError> {
        self.submit(&[Cmd::Int { device_id, event_id: event }, Cmd::Sync { rdbase }])
    }

    /// `DISCARD` then `SYNC` to `rdbase`.
    ///
    /// # Errors
    /// A queue error.
    pub fn discard(&mut self, device_id: u32, event: u32, rdbase: u64) -> Result<(), ItsError> {
        self.submit(&[Cmd::Discard { device_id, event_id: event }, Cmd::Sync { rdbase }])
    }

    /// Makes sure the second-level page that holds `device_id` exists when the device table is
    /// two-level.
    fn ensure_l2(&mut self, device_id: u32) -> Result<(), ItsError> {
        let Some(t) = self.tables.iter().flatten().find(|t| t.kind == TableKind::Devices) else {
            return Err(ItsError::NoDeviceTable);
        };
        if !t.plan.indirect {
            return Ok(());
        }
        let per_page = (t.plan.page_size.bytes() / usize::from(t.plan.entry_size)) as u64;
        let idx = u64::from(device_id) / per_page;
        if idx * 8 + 8 > t.region.len as u64 {
            return Err(ItsError::TableTooLarge);
        }
        let entry = (t.region.virt + idx as usize * 8) as *mut u64;
        // SAFETY: `entry` lies inside the L1 table allocated by `dma_alloc` (checked above).
        if unsafe { entry.read_volatile() } & VALID != 0 {
            return Ok(());
        }
        let page = t.plan.page_size.bytes();
        let l2 = self.hw.dma_alloc(page, page).ok_or(ItsError::AllocFailed)?;
        // SAFETY: as above; the L1 table is owned by this driver.
        unsafe { entry.write_volatile(VALID | l2.pa & 0x000F_FFFF_FFFF_F000) };
        if !self.coherent {
            self.hw.clean(l2.pa, l2.len);
            self.hw.clean(t.region.pa + idx * 8, 8);
        }
        Ok(())
    }

    /// Writes `cmds` to the queue, advances `GITS_CWRITER`, and waits for `GITS_CREADR` to catch
    /// up (at most 100 ms). Callers end each group with `SYNC`.
    fn submit(&mut self, cmds: &[Cmd]) -> Result<(), ItsError> {
        let creadr = self.hw.read64(GITS_CREADR);
        if creadr & GITS_CREADR_STALLED != 0 {
            return Err(ItsError::QueueStalled);
        }
        let read = (creadr & GITS_QUEUE_OFFSET_MASK) as usize;
        let mut ring = self.ring;
        for c in cmds {
            let off = ring.push(read).ok_or(ItsError::QueueFull)?;
            let slot = (self.queue.virt + off) as *mut u64;
            let words = c.encode();
            self.hw.log_cmd(c, words);
            for (i, w) in words.into_iter().enumerate() {
                // SAFETY: `off` is a slot offset inside the queue allocation, 32-byte aligned,
                // and the ring never hands out a slot the ITS has not consumed yet.
                unsafe { slot.add(i).write_volatile(w) };
            }
            if !self.coherent {
                self.hw.clean(self.queue.pa + off as u64, CMD_BYTES);
            }
        }
        self.ring = ring;
        self.hw.barrier();
        self.hw.write64(GITS_CWRITER, ring.cwriter());
        let target = ring.cwriter();
        wait(&self.hw, || {
            let r = self.hw.read64(GITS_CREADR);
            r & GITS_CREADR_STALLED != 0 || r & GITS_QUEUE_OFFSET_MASK == target
        })?;
        if self.hw.read64(GITS_CREADR) & GITS_CREADR_STALLED != 0 {
            return Err(ItsError::QueueStalled);
        }
        Ok(())
    }
}

/// Polls `done` until it holds or [`ITS_TIMEOUT_US`] has passed.
fn wait<H: ItsHw>(hw: &H, mut done: impl FnMut() -> bool) -> Result<(), ItsError> {
    let start = hw.now_us();
    loop {
        if done() {
            return Ok(());
        }
        if hw.now_us().saturating_sub(start) >= ITS_TIMEOUT_US {
            return Err(ItsError::QueueTimeout);
        }
        core::hint::spin_loop();
    }
}

/// Allocates and programs one `GITS_BASER`, trying 64 KiB, 16 KiB, then 4 KiB pages until the
/// readback keeps the written page size (and the indirect bit when the plan needs it).
/// Returns the plan, the allocation, and the readback.
fn program_baser<H: ItsHw>(
    hw: &H,
    reg: u64,
    entry_size: u8,
    ids: u64,
    indirect_ok: bool,
) -> Result<(BaserPlan, DmaRegion, u64), ItsError> {
    let mut err = ItsError::PageSize;
    for ps in [PageSize::K64, PageSize::K16, PageSize::K4] {
        let Some(plan) = plan_table(entry_size, ids, ps, indirect_ok) else {
            err = ItsError::TableTooLarge;
            continue;
        };
        let region = hw.dma_alloc(plan.bytes(), ps.bytes()).ok_or(ItsError::AllocFailed)?;
        hw.write64(reg, encode_baser(plan, region.pa, Cacheability::WbIs));
        let rb = hw.read64(reg);
        if PageSize::from_code(rb >> 8) != ps {
            err = ItsError::PageSize;
            continue;
        }
        if plan.indirect && rb & BASER_INDIRECT == 0 {
            err = ItsError::TableTooLarge;
            continue;
        }
        return Ok((plan, region, rb));
    }
    Err(err)
}

#[cfg(test)]
pub mod fake;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_offsets_match_the_architecture() {
        assert_eq!(GITS_CTLR, 0x0);
        assert_eq!(GITS_TYPER, 0x8);
        assert_eq!(GITS_CBASER, 0x80);
        assert_eq!(GITS_CWRITER, 0x88);
        assert_eq!(GITS_CREADR, 0x90);
        assert_eq!(GITS_BASER0, 0x100);
        assert_eq!(GITS_TRANSLATER, 0x10040);
        assert_eq!(GITS_CTLR_QUIESCENT, 0x8000_0000);
        assert_eq!(BASER_TYPE_DEVICES, 1);
        assert_eq!(BASER_TYPE_COLLECTIONS, 4);
        assert_eq!(LPI_CONFIG_BYTES, 65536 - 8192);
        assert_eq!(LPI_CONFIG_ENABLE, LPI_PRIORITY | 0b10 | 1);
    }

    #[test]
    fn typer_fields() {
        // Physical, ITT entry 8 bytes (7), ID_bits 16 (15), Devbits 20 (19), PTA, CIL with 16 bits.
        let raw = 1 | 7 << 4 | 15 << 8 | 19 << 13 | 1 << 19 | 1 << 36 | 15 << 32;
        let t = GitsTyper::decode(raw);
        assert!(t.physical && t.pta);
        assert_eq!((t.itt_entry_size, t.event_id_bits, t.device_id_bits), (8, 16, 20));
        assert_eq!(t.collection_id_bits, 16);
        let t = GitsTyper::decode(1 | 3 << 32);
        assert!(!t.pta);
        assert_eq!(t.collection_id_bits, 16, "CIL clear means 16 bits regardless of CIDbits");
        assert_eq!(GitsTyper::decode(1 << 36 | 7 << 32).collection_id_bits, 8);
        assert!(!GitsTyper::decode(0).physical);
    }

    #[test]
    fn command_layouts() {
        let rd = rdbase_field(true, 0x1234_5678_0000, 0);
        assert_eq!(
            Cmd::Mapc { icid: 3, rdbase: rd, valid: true }.encode(),
            [0x09, 0, 1 << 63 | 0x1234_5678_0000 | 3, 0]
        );
        assert_eq!(
            Cmd::Mapd { device_id: 0x58, itt_pa: 0x4000_1100, size_bits: 4, valid: true }.encode(),
            [0x08 | 0x58 << 32, 4, 1 << 63 | 0x4000_1100, 0]
        );
        assert_eq!(
            Cmd::Mapti { device_id: 0x58, event_id: 2, pintid: 8193, icid: 1 }.encode(),
            [0x0A | 0x58 << 32, 2 | 8193 << 32, 1, 0]
        );
        assert_eq!(Cmd::Inv { device_id: 5, event_id: 6 }.encode(), [0x0C | 5 << 32, 6, 0, 0]);
        assert_eq!(Cmd::Invall { icid: 9 }.encode(), [0x0D, 0, 9, 0]);
        assert_eq!(Cmd::Int { device_id: 5, event_id: 6 }.encode(), [0x03 | 5 << 32, 6, 0, 0]);
        assert_eq!(Cmd::Discard { device_id: 5, event_id: 6 }.encode(), [0x0F | 5 << 32, 6, 0, 0]);
        assert_eq!(Cmd::Sync { rdbase: 2 << 16 }.encode(), [0x05, 0, 2 << 16, 0]);
    }

    #[test]
    fn commands_round_trip() {
        let cmds = [
            Cmd::Mapc { icid: 0xffff, rdbase: rdbase_field(false, 0, 31), valid: false },
            Cmd::Mapd { device_id: u32::MAX, itt_pa: 0x000F_FFFF_FFFF_FF00, size_bits: 31, valid: true },
            Cmd::Mapti { device_id: 1, event_id: u32::MAX, pintid: 16383, icid: 7 },
            Cmd::Inv { device_id: 1, event_id: 2 },
            Cmd::Invall { icid: 4 },
            Cmd::Int { device_id: 1, event_id: 0 },
            Cmd::Discard { device_id: 1, event_id: 0 },
            Cmd::Sync { rdbase: rdbase_field(true, 0x0800_0000, 0) },
        ];
        for c in cmds {
            assert_eq!(Cmd::decode(c.encode()), Some(c));
        }
        assert_eq!(Cmd::decode([0x7f, 0, 0, 0]), None);
    }

    #[test]
    fn ring_keeps_one_slot_free() {
        let mut r = CmdRing::new(4096);
        let mut n = 0;
        while r.push(0).is_some() {
            n += 1;
        }
        assert_eq!(n, 4096 / CMD_BYTES - 1);
        assert_eq!(r.cwriter(), (4096 - CMD_BYTES) as u64);
        // Consuming one slot frees exactly one, and the write offset wraps.
        assert_eq!(r.push(CMD_BYTES), Some(4096 - CMD_BYTES));
        assert_eq!(r.cwriter(), 0);
        assert_eq!(r.push(CMD_BYTES), None);
    }

    #[test]
    fn selftest_events_are_distinct_and_above_queue_events() {
        let pairs = 4;
        let events: Vec<u32> = (0..pairs).map(|c| selftest_event(pairs, c)).collect();
        assert_eq!(events, [5, 6, 7, 8]);
        assert!(events.iter().all(|&e| e > event_for_pair(pairs - 1)));
        // They fit the `2 * pairs + 1` events the ITT is sized for.
        assert!(events.iter().all(|&e| (e as usize) < 2 * pairs + 1));
    }

    #[test]
    fn table_plans() {
        let p = plan_table(8, 0x10000, PageSize::K64, false).unwrap();
        assert_eq!((p.pages, p.indirect), (8, false));
        assert_eq!(plan_table(8, 1, PageSize::K4, false).unwrap().pages, 1);
        // 2^24 devices of 8 bytes: 2048 pages of 64 KiB flat, so indirect with 2048 * 8 bytes of L1.
        assert_eq!(plan_table(8, 1 << 24, PageSize::K64, false), None);
        let p = plan_table(8, 1 << 24, PageSize::K64, true).unwrap();
        assert!(p.indirect);
        assert_eq!(p.pages, 1);
        assert_eq!(plan_table(0, 1, PageSize::K4, true), None);
        assert_eq!(plan_table(8, 0, PageSize::K4, true), None);
    }

    #[test]
    fn baser_encoding() {
        let plan = BaserPlan { page_size: PageSize::K64, pages: 8, indirect: false, entry_size: 8 };
        let v = encode_baser(plan, 0x4001_0000, Cacheability::WbIs);
        assert_eq!(v >> 63, 1);
        assert_eq!(v >> 62 & 1, 0);
        assert_eq!(v >> 59 & 7, 7);
        assert_eq!(v >> 10 & 3, 1);
        assert_eq!(v >> 8 & 3, 2);
        assert_eq!(v & 0xff, 7);
        assert_eq!(v & 0x0000_FFFF_FFFF_0000, 0x4001_0000);
        // PA[51:48] lands in bits 15:12 for 64 KiB pages.
        let v = encode_baser(plan, 0x000A_0000_4001_0000, Cacheability::WbIs);
        assert_eq!(v >> 12 & 0xf, 0xA);
        let plan = BaserPlan { page_size: PageSize::K4, pages: 1, indirect: true, entry_size: 8 };
        let v = encode_baser(plan, 0x4000_3000, Cacheability::NonCacheable);
        assert_eq!((v >> 62 & 1, v >> 59 & 7, v >> 10 & 3, v >> 8 & 3, v & 0xff), (1, 1, 0, 0, 0));
        assert_eq!(v & 0xFFFF_FFFF_F000, 0x4000_3000);
    }

    #[test]
    fn cbaser_propbaser_pendbaser_encoding() {
        let v = encode_cbaser(0x4000_2000, 1, Cacheability::WbIs);
        assert_eq!(v, 1 << 63 | 7 << 59 | 1 << 10 | 0x4000_2000);
        let v = encode_propbaser(0x4000_4000, LPI_ID_BITS, Cacheability::WbIs);
        assert_eq!(v, 0xf | 7 << 7 | 1 << 10 | 0x4000_4000);
        let v = encode_pendbaser(0x4001_0000, Cacheability::WbIs, true);
        assert_eq!(v, 1 << 62 | 7 << 7 | 1 << 10 | 0x4001_0000);
        assert_eq!(encode_pendbaser(0x4001_0000, Cacheability::NonCacheable, false) >> 62 & 1, 0);
    }

    #[test]
    fn assignments_and_rdbase() {
        assert_eq!(itt_bytes(3, 8), 64);
        assert_eq!(lpi_for_core(0), 8192);
        assert_eq!(lpi_for_core(31), 8223);
        assert_eq!(event_for_pair(0), 1);
        assert_eq!(rdbase_field(true, 0x0A00_1234_5678_9ABC, 3), 0x0000_1234_5678_0000);
        assert_eq!(rdbase_field(false, 0x1234_0000, 5), 5 << 16);
    }
}
