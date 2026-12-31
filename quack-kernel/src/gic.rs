//! `GICv3` register layout and redistributor lookup (pure, host-tested).
//! The hardware programming is in [`crate::platform`].
/// Distributor control register.
pub const GICD_CTLR: u64 = 0x0000;
/// `GICD_CTLR.EnableGrp1NS`.
pub const GICD_CTLR_ENABLE_GRP1_NS: u32 = 1 << 1;
/// `GICD_CTLR` bit 0: `EnableGrp1` in the Non-secure view, `EnableGrp0` when `DS` is 1. Linux
/// always sets it together with bit 1.
pub const GICD_CTLR_ENABLE_G1: u32 = 1;
/// `GICD_CTLR.ARE_NS`.
pub const GICD_CTLR_ARE_NS: u32 = 1 << 4;
/// `GICD_CTLR.RWP`.
pub const GICD_CTLR_RWP: u32 = 1 << 31;
/// Size of the distributor register frame.
pub const GICD_SIZE: u64 = 0x1_0000;
/// Redistributor `GICR_TYPER` offset.
pub const GICR_TYPER: u64 = 0x08;
/// Redistributor `GICR_WAKER` offset.
pub const GICR_WAKER: u64 = 0x14;
/// `GICR_WAKER.ProcessorSleep`.
pub const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
/// `GICR_WAKER.ChildrenAsleep`.
pub const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;
/// Offset of the SGI/PPI frame inside a redistributor.
pub const GICR_SGI_FRAME: u64 = 0x1_0000;
/// Group register for SGIs and PPIs (in the SGI frame).
pub const GICR_IGROUPR0: u64 = 0x080;
/// Set-enable register for SGIs and PPIs.
pub const GICR_ISENABLER0: u64 = 0x100;
const GICR_TYPER_VLPIS: u64 = 1 << 1;
const GICR_TYPER_LAST: u64 = 1 << 4;
const FRAME: u64 = 0x2_0000;
/// First SPI interrupt id.
pub const SPI_BASE: u32 = 32;
/// Interrupt id of the EL1 physical timer (PPI 14).
pub const TIMER_INTID: u32 = 30;
/// Interrupt ids at or above this are spurious.
pub const SPURIOUS: u32 = 1020;
/// First LPI interrupt id.
pub const LPI_BASE: u32 = 8192;
/// Redistributor `GICR_CTLR` offset.
pub const GICR_CTLR: u64 = 0x00;
/// `GICR_CTLR.EnableLPIs`.
pub const GICR_CTLR_ENABLE_LPIS: u32 = 1 << 0;
/// `GICR_CTLR.RWP`.
pub const GICR_CTLR_RWP: u32 = 1 << 3;
/// Redistributor `GICR_PROPBASER` offset.
pub const GICR_PROPBASER: u64 = 0x70;
/// Redistributor `GICR_PENDBASER` offset.
pub const GICR_PENDBASER: u64 = 0x78;
/// Distributor `GICD_TYPER` offset.
pub const GICD_TYPER: u64 = 0x04;
/// `GICD_TYPER.LPIS` (bit 17): the GIC supports LPIs.
pub const GICD_TYPER_LPIS: u32 = 1 << 17;
/// `GICD_TYPER.IDbits` shift (bits 23:19).
pub const GICD_TYPER_ID_BITS_SHIFT: u32 = 19;
/// `GICD_TYPER.IDbits` mask, applied after the shift.
pub const GICD_TYPER_ID_BITS_MASK: u32 = 0x1F;
/// `GICR_TYPER.PLPIs` (bit 0): the redistributor supports physical LPIs.
pub const GICR_TYPER_PLPIS: u64 = 1 << 0;
/// `GICR_TYPER.Processor_Number` shift (bits 23:8).
pub const GICR_TYPER_PROC_NUM_SHIFT: u32 = 8;
/// `GICR_TYPER.Processor_Number` mask, applied after the shift.
pub const GICR_TYPER_PROC_NUM_MASK: u64 = 0xFFFF;
/// Interrupt id width in bits reported by `GICD_TYPER` (`IDbits` + 1).
#[must_use]
pub const fn gicd_id_bits(typer: u32) -> u32 {
    ((typer >> GICD_TYPER_ID_BITS_SHIFT) & GICD_TYPER_ID_BITS_MASK) + 1
}
/// Processor number of a redistributor from its `GICR_TYPER`.
#[must_use]
pub const fn gicr_processor_number(typer: u64) -> u16 {
    ((typer >> GICR_TYPER_PROC_NUM_SHIFT) & GICR_TYPER_PROC_NUM_MASK) as u16
}
/// Class of an acknowledged interrupt id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntKind {
    /// Ids 1020 to 1023: no interrupt pending.
    Spurious,
    /// The EL1 physical timer.
    Timer,
    /// The GED SPI.
    Ged,
    /// A message-based LPI (8192 and up).
    Lpi,
    /// Anything else.
    Other,
}
/// Classifies an interrupt id read from `ICC_IAR1_EL1`.
#[must_use]
pub const fn classify_intid(id: u32, ged_gsiv: u32) -> IntKind {
    if id >= SPURIOUS && id <= 1023 {
        IntKind::Spurious
    } else if id == TIMER_INTID {
        IntKind::Timer
    } else if id == ged_gsiv {
        IntKind::Ged
    } else if id >= LPI_BASE {
        IntKind::Lpi
    } else {
        IntKind::Other
    }
}
/// `GICD_IGROUPR<n>` offset for `intid`.
#[must_use]
pub const fn igroupr(intid: u32) -> u64 {
    0x080 + 4 * (intid as u64 / 32)
}
/// `GICD_ISENABLER<n>` offset for `intid`.
#[must_use]
pub const fn isenabler(intid: u32) -> u64 {
    0x100 + 4 * (intid as u64 / 32)
}
/// `GICD_IPRIORITYR` byte offset for `intid` (also used in the SGI frame for PPIs).
#[must_use]
pub const fn ipriorityr(intid: u32) -> u64 {
    0x400 + intid as u64
}
/// `GICD_ICFGR<n>` offset for `intid`.
#[must_use]
pub const fn icfgr(intid: u32) -> u64 {
    0xC00 + 4 * (intid as u64 / 16)
}
/// Bit in `GICD_ICFGR<n>` that selects edge triggering for `intid`.
#[must_use]
pub const fn icfgr_edge_bit(intid: u32) -> u32 {
    1 << (2 * (intid % 16) + 1)
}
/// `GICD_IROUTER<n>` offset for SPI `intid`.
#[must_use]
pub const fn irouter(intid: u32) -> u64 {
    0x6000 + 8 * intid as u64
}
/// Packs MPIDR affinity fields as `Aff3.Aff2.Aff1.Aff0` into 32 bits, the
/// layout of `GICR_TYPER[63:32]`.
#[must_use]
pub const fn affinity(mpidr: u64) -> u32 {
    (((mpidr >> 32) & 0xFF) << 24 | ((mpidr >> 16) & 0xFF) << 16 | ((mpidr >> 8) & 0xFF) << 8 | (mpidr & 0xFF)) as u32
}
/// `GICD_IROUTER` value that targets the core with this MPIDR.
#[must_use]
pub const fn irouter_value(mpidr: u64) -> u64 {
    mpidr & 0xFF_00FF_FFFF
}
/// Finds the redistributor frame of the core with `mpidr` in a contiguous
/// range, walking `GICR_TYPER` of each frame through `typer`.
///
/// Returns the base of the RD frame. Stops at the `Last` bit or the range end.
pub fn find_redistributor(base: u64, len: u64, mpidr: u64, typer: impl Fn(u64) -> u64) -> Option<u64> {
    let want = affinity(mpidr);
    let mut frame = base;
    while frame + FRAME <= base + len {
        let t = typer(frame + GICR_TYPER);
        if (t >> 32) as u32 == want {
            return Some(frame);
        }
        if t & GICR_TYPER_LAST != 0 {
            return None;
        }
        // GICv4 adds a VLPI frame pair.
        frame += if t & GICR_TYPER_VLPIS != 0 { 2 * FRAME } else { FRAME };
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn register_offsets() {
        assert_eq!(isenabler(33), 0x104);
        assert_eq!(igroupr(64), 0x88);
        assert_eq!(ipriorityr(40), 0x428);
        assert_eq!(icfgr(33), 0xC08);
        assert_eq!(icfgr_edge_bit(33), 1 << 3);
        assert_eq!(irouter(32), 0x6100);
    }
    #[test]
    fn classifies_intids() {
        assert_eq!(classify_intid(1019, 40), IntKind::Other);
        assert_eq!(classify_intid(1020, 40), IntKind::Spurious);
        assert_eq!(classify_intid(1023, 40), IntKind::Spurious);
        assert_eq!(classify_intid(30, 40), IntKind::Timer);
        assert_eq!(classify_intid(40, 40), IntKind::Ged);
        assert_eq!(classify_intid(8191, 40), IntKind::Other);
        assert_eq!(classify_intid(8192, 40), IntKind::Lpi);
        assert_eq!(gicd_id_bits(0x0F << GICD_TYPER_ID_BITS_SHIFT), 16);
        assert_eq!(gicr_processor_number(0x0003_0000_0000 | (5 << 8)), 5);
    }
    #[test]
    fn affinity_packing() {
        let mpidr = 0x1_8001_0203u64;
        assert_eq!(affinity(mpidr), 0x0101_0203);
        assert_eq!(irouter_value(mpidr), (1 << 32) | 0x0001_0203);
    }
    #[test]
    fn finds_redistributor_by_affinity() {
        // Frames at base + 0x20000 * i, cores with Aff0 = 0, 1, 2 (last).
        let typers = |addr: u64| -> u64 {
            let i = (addr - GICR_TYPER - 0x1000_0000) / FRAME;
            (i << 32) | if i == 2 { GICR_TYPER_LAST } else { 0 }
        };
        assert_eq!(find_redistributor(0x1000_0000, 3 * FRAME, 1, typers), Some(0x1000_0000 + FRAME));
        assert_eq!(find_redistributor(0x1000_0000, 3 * FRAME, 2, typers), Some(0x1000_0000 + 2 * FRAME));
        assert_eq!(find_redistributor(0x1000_0000, 3 * FRAME, 3, typers), None);
    }
    #[test]
    fn vlpi_frames_double_the_stride() {
        let typers = |addr: u64| -> u64 {
            let i = (addr - GICR_TYPER - 0x2000_0000) / (2 * FRAME);
            (i << 32) | GICR_TYPER_VLPIS | if i == 1 { GICR_TYPER_LAST } else { 0 }
        };
        assert_eq!(find_redistributor(0x2000_0000, 4 * FRAME, 1, typers), Some(0x2000_0000 + 2 * FRAME));
    }
}
