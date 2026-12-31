//! ACPI table parsing: MCFG, MADT, FADT, and the Generic Event Device (GED).
//!
//! The parsers are pure functions over table bytes and are unit-tested on the
//! host. [`discover`] walks RSDP -> XSDT and feeds each table to
//! [`AcpiInfo::absorb`]. SPCR is handled early by [`crate::spcr`], before the MMU
//! setup.
//!
//! GED lives in AML, not in a fixed table. This module does not interpret AML.
//! It finds the `ACPI0013` device `_HID` in the DSDT and SSDTs and reads the
//! Extended Interrupt descriptor of the device's `_CRS`, which is the only
//! thing the power-button path needs.
use crate::iort::Iort;
use crate::percpu::MAX_CORES;
use crate::psci::Conduit;
/// Maximum ECAM windows (PCI segments) recorded.
pub const MAX_ECAM: usize = 8;
/// Maximum GIC redistributor ranges recorded.
pub const MAX_GICR: usize = 8;
/// Maximum GIC ITS structures recorded.
pub const MAX_ITS: usize = 4;
const SDT_HEADER_LEN: usize = 36;
/// Reasons a table is rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpiError {
    /// Shorter than its header or fixed layout, or the declared length is wrong.
    Truncated,
    /// Signature differs from the expected one.
    BadSignature,
    /// Bytes do not sum to zero.
    BadChecksum,
}
/// One ECAM window from MCFG.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EcamRegion {
    /// Physical base of bus `start_bus` configuration space.
    pub base: u64,
    /// PCI segment group.
    pub segment: u16,
    /// First bus decoded by the window.
    pub start_bus: u8,
    /// Last bus decoded by the window.
    pub end_bus: u8,
}
impl EcamRegion {
    /// Size of the window in bytes (1 MiB per bus).
    #[must_use]
    pub fn len(&self) -> u64 {
        (u64::from(self.end_bus) - u64::from(self.start_bus) + 1) << 20
    }
    /// True when the window covers no buses (never produced by the parser).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.end_bus < self.start_bus
    }
}
/// A GIC redistributor discovery range from MADT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GicrRange {
    /// Physical base.
    pub base: u64,
    /// Length in bytes.
    pub len: u64,
}
/// A GIC ITS structure (type 0x0F) from MADT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ItsInfo {
    /// ITS identifier (matches the IORT ITS group identifiers).
    pub id: u32,
    /// Physical base of the 128 KiB ITS frame.
    pub base: u64,
}
/// Interrupt controller and core data from MADT.
#[derive(Clone, Debug)]
pub struct Madt {
    /// GIC distributor base, 0 when absent.
    pub gicd: u64,
    /// `GICv3` redistributor ranges (GICR structures).
    pub gicr: [GicrRange; MAX_GICR],
    /// Number of valid entries in `gicr`.
    pub gicr_count: usize,
    /// GIC ITS structures.
    pub its: [ItsInfo; MAX_ITS],
    /// Number of valid entries in `its`.
    pub its_count: usize,
    /// MPIDR of each enabled core, in MADT order (boot core is not necessarily first).
    pub mpidr: [u64; MAX_CORES],
    /// Number of valid entries in `mpidr`.
    pub core_count: usize,
}
impl Madt {
    const fn empty() -> Self {
        Self { gicd: 0, gicr: [GicrRange { base: 0, len: 0 }; MAX_GICR], gicr_count: 0, its: [ItsInfo { id: 0, base: 0 }; MAX_ITS], its_count: 0, mpidr: [0; MAX_CORES], core_count: 0 }
    }
    /// Valid redistributor ranges.
    #[must_use]
    pub fn gicr_ranges(&self) -> &[GicrRange] {
        &self.gicr[..self.gicr_count]
    }
    /// Valid GIC ITS structures.
    #[must_use]
    pub fn its_list(&self) -> &[ItsInfo] {
        &self.its[..self.its_count]
    }
    /// MPIDR values of enabled cores.
    #[must_use]
    pub fn cores(&self) -> &[u64] {
        &self.mpidr[..self.core_count]
    }
}
/// Data from FADT that the kernel uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fadt {
    /// PSCI conduit from `ARM_BOOT_ARCH`, `None` when not PSCI compliant.
    pub psci: Option<Conduit>,
    /// DSDT physical address (`X_DSDT`, else `DSDT`), 0 when absent.
    pub dsdt: u64,
}
/// Generic Event Device interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ged {
    /// Global system interrupt (GIC INTID).
    pub gsiv: u32,
    /// True for edge-triggered, false for level-sensitive.
    pub edge: bool,
}
/// Everything the kernel learns from ACPI.
#[derive(Clone, Debug)]
pub struct AcpiInfo {
    /// ECAM windows from MCFG.
    pub ecam: [EcamRegion; MAX_ECAM],
    /// Number of valid entries in `ecam`.
    pub ecam_count: usize,
    /// MADT contents, if the table was present.
    pub madt: Option<Madt>,
    /// FADT contents, if the table was present.
    pub fadt: Option<Fadt>,
    /// GED interrupt, if found.
    pub ged: Option<Ged>,
    /// Parsed IORT (None when the table is absent or unusable).
    pub iort: Option<Iort>,
    /// Why the IORT was rejected, when it was present but unusable.
    pub iort_error: Option<crate::iort::IortError>,
}
impl AcpiInfo {
    /// An empty result.
    #[must_use]
    pub const fn new() -> Self {
        Self { ecam: [EcamRegion { base: 0, segment: 0, start_bus: 0, end_bus: 0 }; MAX_ECAM], ecam_count: 0, madt: None, fadt: None, ged: None, iort: None, iort_error: None }
    }
    /// Valid ECAM windows.
    #[must_use]
    pub fn ecam_regions(&self) -> &[EcamRegion] {
        &self.ecam[..self.ecam_count]
    }
    /// Parses `table` when it is MCFG, MADT, FADT, or an SSDT, and records the result.
    /// Other tables are ignored. A table that fails validation is skipped and
    /// its error returned.
    ///
    /// # Errors
    /// Returns the [`AcpiError`] of a recognised table that is invalid.
    pub fn absorb(&mut self, table: &[u8]) -> Result<(), AcpiError> {
        match table.get(0..4) {
            Some(b"MCFG") => {
                self.ecam_count = parse_mcfg(table, &mut self.ecam)?;
            }
            Some(b"APIC") => self.madt = Some(parse_madt(table)?),
            Some(b"FACP") => self.fadt = Some(parse_fadt(table)?),
            Some(b"SSDT") => self.absorb_aml(table),
            // An unusable IORT leaves `iort` as None; the interrupt path then falls back to polling.
            Some(b"IORT") => match Iort::parse(table) {
                Ok(i) => self.iort = Some(i),
                Err(e) => self.iort_error = Some(e),
            },
            _ => {}
        }
        Ok(())
    }
    /// Scans AML bytes (DSDT or SSDT, header included) for a GED and keeps the first found.
    pub fn absorb_aml(&mut self, table: &[u8]) {
        if self.ged.is_none() {
            self.ged = find_ged(table);
        }
    }
}
impl Default for AcpiInfo {
    fn default() -> Self {
        Self::new()
    }
}
fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}
/// Validates the SDT header: minimum length, declared length, and checksum.
/// Returns the table trimmed to its declared length.
fn validate(table: &[u8], min_len: usize) -> Result<&[u8], AcpiError> {
    if table.len() < SDT_HEADER_LEN {
        return Err(AcpiError::Truncated);
    }
    let declared = rd32(table, 4) as usize;
    if declared < min_len.max(SDT_HEADER_LEN) || declared > table.len() {
        return Err(AcpiError::Truncated);
    }
    let t = &table[..declared];
    if t.iter().fold(0u8, |a, b| a.wrapping_add(*b)) != 0 {
        return Err(AcpiError::BadChecksum);
    }
    Ok(t)
}
/// Parses MCFG into `out` and returns the number of windows stored.
///
/// Entries beyond `out.len()` and entries with `end_bus < start_bus` are dropped.
///
/// # Errors
/// See [`AcpiError`].
pub fn parse_mcfg(table: &[u8], out: &mut [EcamRegion]) -> Result<usize, AcpiError> {
    if table.get(0..4) != Some(&b"MCFG"[..]) {
        return Err(AcpiError::BadSignature);
    }
    let t = validate(table, 44)?;
    let mut n = 0;
    for e in t[44..].chunks_exact(16) {
        let r = EcamRegion { base: rd64(e, 0), segment: rd16(e, 8), start_bus: e[10], end_bus: e[11] };
        if r.is_empty() || r.base == 0 || n == out.len() {
            continue;
        }
        out[n] = r;
        n += 1;
    }
    Ok(n)
}
/// Parses MADT: GICD, GICR, GIC ITS, and enabled GICC (for MPIDR) structures.
///
/// # Errors
/// See [`AcpiError`].
pub fn parse_madt(table: &[u8]) -> Result<Madt, AcpiError> {
    if table.get(0..4) != Some(&b"APIC"[..]) {
        return Err(AcpiError::BadSignature);
    }
    let t = validate(table, 44)?;
    let mut m = Madt::empty();
    let mut off = 44;
    while off + 2 <= t.len() {
        let (ty, len) = (t[off], t[off + 1] as usize);
        if len < 2 || off + len > t.len() {
            return Err(AcpiError::Truncated);
        }
        let e = &t[off..off + len];
        match ty {
            // GICC: flags at 12 (bit 0 enabled), MPIDR at 68.
            0x0B if len >= 76 => {
                if rd32(e, 12) & 1 != 0 && m.core_count < MAX_CORES {
                    m.mpidr[m.core_count] = rd64(e, 68);
                    m.core_count += 1;
                }
            }
            // GICD: base at 8.
            0x0C if len >= 24 => m.gicd = rd64(e, 8),
            // GICR: base at 4, length at 12.
            0x0E if len >= 16 && m.gicr_count < MAX_GICR => {
                m.gicr[m.gicr_count] = GicrRange { base: rd64(e, 4), len: u64::from(rd32(e, 12)) };
                m.gicr_count += 1;
            }
            // GIC ITS: ITS id at 4, base at 8.
            0x0F if len >= 20 && m.its_count < MAX_ITS => {
                m.its[m.its_count] = ItsInfo { id: rd32(e, 4), base: rd64(e, 8) };
                m.its_count += 1;
            }
            _ => {}
        }
        off += len;
    }
    Ok(m)
}
/// Parses the FADT fields the kernel needs.
///
/// # Errors
/// See [`AcpiError`].
pub fn parse_fadt(table: &[u8]) -> Result<Fadt, AcpiError> {
    if table.get(0..4) != Some(&b"FACP"[..]) {
        return Err(AcpiError::BadSignature);
    }
    let t = validate(table, 44)?;
    let mut dsdt = if t.len() >= 44 { u64::from(rd32(t, 40)) } else { 0 };
    if t.len() >= 148 {
        let x = rd64(t, 140);
        if x != 0 {
            dsdt = x;
        }
    }
    // ARM_BOOT_ARCH at 129: bit 0 PSCI_COMPLIANT, bit 1 PSCI_USE_HVC.
    let psci = if t.len() >= 131 {
        let arch = rd16(t, 129);
        match (arch & 1 != 0, arch & 2 != 0) {
            (false, _) => None,
            (true, true) => Some(Conduit::Hvc),
            (true, false) => Some(Conduit::Smc),
        }
    } else {
        None
    };
    Ok(Fadt { psci, dsdt })
}
/// Finds a GED (`_HID` "ACPI0013") in AML and reads its first Extended Interrupt
/// descriptor (tag `0x89`) from the bytes that follow.
#[must_use]
pub fn find_ged(aml: &[u8]) -> Option<Ged> {
    const HID: &[u8; 8] = b"ACPI0013";
    const WINDOW: usize = 256;
    let mut from = 0;
    while let Some(p) = aml.get(from..)?.windows(HID.len()).position(|w| w == HID) {
        let start = from + p + HID.len();
        let end = (start + WINDOW).min(aml.len());
        if let Some(g) = extended_irq(&aml[start..end]) {
            return Some(g);
        }
        from = start;
    }
    None
}
/// Extended Interrupt descriptor: `0x89`, length (u16), flags, count, then `count` u32 values.
/// Flags bit 0 consumer, bit 1 edge (1) or level (0).
fn extended_irq(b: &[u8]) -> Option<Ged> {
    for i in 0..b.len().saturating_sub(8) {
        if b[i] != 0x89 {
            continue;
        }
        let len = rd16(b, i + 1) as usize;
        let count = b[i + 4] as usize;
        if count >= 1 && len == 2 + 4 * count && i + 3 + len <= b.len() {
            let gsiv = rd32(b, i + 5);
            // Only SPIs (32..1020) can come from a GED.
            if (32..1020).contains(&gsiv) {
                return Some(Ged { gsiv, edge: b[i + 3] & 2 != 0 });
            }
        }
    }
    None
}
fn le32(p: u64) -> u32 {
    // SAFETY: callers pass an address of a readable SDT header.
    let h = unsafe { core::slice::from_raw_parts(p as *const u8, 8) };
    rd32(h, 4)
}
/// Reads the table at `addr` using the length in its own header.
///
/// # Safety
/// `addr` must point at a readable SDT whose declared length is readable.
unsafe fn table_at(addr: u64) -> &'static [u8] {
    // SAFETY: forwarded.
    unsafe { core::slice::from_raw_parts(addr as *const u8, le32(addr) as usize) }
}
/// Walks RSDP -> XSDT and parses MCFG, MADT, FADT, DSDT, and SSDTs.
///
/// Invalid individual tables are skipped. Returns `None` when the RSDP or XSDT is unusable.
///
/// # Safety
/// `rsdp` must be 0 or the address of an RSDP, and every table reachable from
/// it must be mapped and readable (ACPI memory is mapped read-only by `mm::init`).
#[must_use]
pub unsafe fn discover(rsdp: u64) -> Option<AcpiInfo> {
    if rsdp == 0 {
        return None;
    }
    // SAFETY: caller guarantees a revision 2 RSDP of 36 bytes.
    let r = unsafe { core::slice::from_raw_parts(rsdp as *const u8, 36) };
    if &r[0..8] != b"RSD PTR " || r[15] < 2 || r[..20].iter().fold(0u8, |a, b| a.wrapping_add(*b)) != 0 {
        return None;
    }
    let xsdt_addr = rd64(r, 24);
    if xsdt_addr == 0 {
        return None;
    }
    // SAFETY: caller guarantees reachable tables are readable.
    let xsdt = validate(unsafe { table_at(xsdt_addr) }, SDT_HEADER_LEN).ok()?;
    if &xsdt[0..4] != b"XSDT" {
        return None;
    }
    let mut info = AcpiInfo::new();
    for e in xsdt[SDT_HEADER_LEN..].chunks_exact(8) {
        let addr = rd64(e, 0);
        if addr != 0 {
            // SAFETY: caller guarantees reachable tables are readable.
            let _ = info.absorb(unsafe { table_at(addr) });
        }
    }
    if let Some(f) = info.fadt {
        if f.dsdt != 0 {
            // SAFETY: the FADT names the DSDT, which is in ACPI memory.
            let dsdt = unsafe { table_at(f.dsdt) };
            if dsdt.get(0..4) == Some(&b"DSDT"[..]) {
                info.absorb_aml(dsdt);
            }
        }
    }
    Some(info)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn finish(mut t: Vec<u8>) -> Vec<u8> {
        let n = t.len() as u32;
        t[4..8].copy_from_slice(&n.to_le_bytes());
        t[9] = 0;
        let sum = t.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        t[9] = 0u8.wrapping_sub(sum);
        t
    }
    fn header(sig: [u8; 4], body_len: usize) -> Vec<u8> {
        let mut t = vec![0u8; SDT_HEADER_LEN + body_len];
        t[0..4].copy_from_slice(&sig);
        t
    }
    #[test]
    fn mcfg_entries() {
        let mut t = header(*b"MCFG", 8 + 16);
        let e = &mut t[44..60];
        e[0..8].copy_from_slice(&0x4010_0000u64.to_le_bytes());
        e[8..10].copy_from_slice(&3u16.to_le_bytes());
        e[10] = 0;
        e[11] = 0x1F;
        let t = finish(t);
        let mut out = [EcamRegion::default(); 2];
        assert_eq!(parse_mcfg(&t, &mut out), Ok(1));
        assert_eq!(out[0], EcamRegion { base: 0x4010_0000, segment: 3, start_bus: 0, end_bus: 0x1F });
        assert_eq!(out[0].len(), 32 << 20);
        let mut bad = t.clone();
        bad[50] ^= 1;
        assert_eq!(parse_mcfg(&bad, &mut out), Err(AcpiError::BadChecksum));
        assert_eq!(parse_mcfg(&t[..20], &mut out), Err(AcpiError::Truncated));
    }
    #[test]
    fn madt_gic_and_cores() {
        let mut t = header(*b"APIC", 8);
        let mut gicc = [0u8; 80];
        gicc[0] = 0x0B;
        gicc[1] = 80;
        gicc[12] = 1;
        gicc[68..76].copy_from_slice(&0x0001_0000u64.to_le_bytes());
        let mut disabled = gicc;
        disabled[12] = 0;
        let mut gicd = [0u8; 24];
        gicd[0] = 0x0C;
        gicd[1] = 24;
        gicd[8..16].copy_from_slice(&0x3000_0000u64.to_le_bytes());
        let mut gicr = [0u8; 16];
        gicr[0] = 0x0E;
        gicr[1] = 16;
        gicr[4..12].copy_from_slice(&0x3010_0000u64.to_le_bytes());
        gicr[12..16].copy_from_slice(&0x20_0000u32.to_le_bytes());
        for e in [&gicc[..], &disabled[..], &gicd[..], &gicr[..]] {
            t.extend_from_slice(e);
        }
        let m = parse_madt(&finish(t)).unwrap();
        assert_eq!(m.gicd, 0x3000_0000);
        assert_eq!(m.gicr_ranges(), &[GicrRange { base: 0x3010_0000, len: 0x20_0000 }]);
        assert_eq!(m.cores(), &[0x0001_0000]);
    }
    #[test]
    fn madt_its_structures() {
        let its = |id: u32, base: u64| {
            let mut e = [0u8; 20];
            e[0] = 0x0F;
            e[1] = 20;
            e[4..8].copy_from_slice(&id.to_le_bytes());
            e[8..16].copy_from_slice(&base.to_le_bytes());
            e
        };
        let mut t = header(*b"APIC", 8);
        for i in 0..=(MAX_ITS as u32) {
            t.extend_from_slice(&its(i, 0x3020_0000 + u64::from(i) * 0x2_0000));
        }
        let mut short = its(9, 1);
        short[1] = 12;
        t.extend_from_slice(&short[..12]);
        let m = parse_madt(&finish(t)).unwrap();
        assert_eq!(m.its_list().len(), MAX_ITS);
        assert_eq!(m.its_list()[0], ItsInfo { id: 0, base: 0x3020_0000 });
        assert_eq!(m.its_list()[3].id, 3);
        let m = parse_madt(&finish(header(*b"APIC", 8))).unwrap();
        assert!(m.its_list().is_empty());
    }
    #[test]
    fn madt_bad_entry_length() {
        let mut t = header(*b"APIC", 8);
        t.extend_from_slice(&[0x0C, 0]);
        assert_eq!(parse_madt(&finish(t)).unwrap_err(), AcpiError::Truncated);
    }
    fn fadt(arm: u16, dsdt: u32, x_dsdt: u64) -> Vec<u8> {
        let mut t = header(*b"FACP", 148 - SDT_HEADER_LEN);
        t[40..44].copy_from_slice(&dsdt.to_le_bytes());
        t[129..131].copy_from_slice(&arm.to_le_bytes());
        t[140..148].copy_from_slice(&x_dsdt.to_le_bytes());
        finish(t)
    }
    #[test]
    fn fadt_conduit_and_dsdt() {
        assert_eq!(parse_fadt(&fadt(3, 0x1000, 0x2000)).unwrap(), Fadt { psci: Some(Conduit::Hvc), dsdt: 0x2000 });
        assert_eq!(parse_fadt(&fadt(1, 0x1000, 0)).unwrap(), Fadt { psci: Some(Conduit::Smc), dsdt: 0x1000 });
        assert_eq!(parse_fadt(&fadt(2, 0, 0)).unwrap().psci, None);
    }
    #[test]
    fn ged_interrupt_from_aml() {
        let mut aml = vec![0x5B, 0x82, 0x20, b'G', b'E', b'D', b'0', 0x08, b'_', b'H', b'I', b'D', 0x0D];
        aml.extend_from_slice(b"ACPI0013");
        aml.extend_from_slice(&[0, 0x08, b'_', b'C', b'R', b'S', 0x11, 0x0B, 0x0A, 0x08]);
        aml.extend_from_slice(&[0x89, 0x06, 0x00, 0x03, 0x01]);
        aml.extend_from_slice(&0x29u32.to_le_bytes());
        assert_eq!(find_ged(&aml), Some(Ged { gsiv: 0x29, edge: true }));
        assert_eq!(find_ged(b"no device here"), None);
        let mut info = AcpiInfo::new();
        info.absorb_aml(&aml);
        assert!(info.ged.is_some());
    }
    #[test]
    fn absorb_dispatches_by_signature() {
        let mut info = AcpiInfo::new();
        assert_eq!(info.absorb(&fadt(3, 0, 0)), Ok(()));
        assert!(info.fadt.is_some());
        assert_eq!(info.absorb(b"HPET"), Ok(()));
        let mut bad = fadt(3, 0, 0);
        bad[9] ^= 1;
        assert_eq!(info.absorb(&bad), Err(AcpiError::BadChecksum));
    }
}
