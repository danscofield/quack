//! Minimal ACPI lookup for the Serial Port Console Redirection (SPCR) table.
//!
//! The full ACPI parser (MCFG, MADT, FADT, GED) is separate. This module walks
//! RSDP -> XSDT only as far as needed to find the console UART early in boot.

/// UART programming model named by SPCR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UartKind {
    /// ARM PL011 (also the SBSA generic UART subset).
    Pl011,
    /// 16550-compatible.
    Ns16550,
}

/// Console UART described by SPCR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpcrUart {
    /// Register programming model.
    pub kind: UartKind,
    /// Physical (identity-mapped) base address of the register block.
    pub base: u64,
    /// Register access width in bytes (1, 2, 4, or 8) from the GAS access size.
    pub access_bytes: u8,
}

/// Reasons an SPCR table is unusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpcrError {
    /// Shorter than the fixed SPCR layout.
    Truncated,
    /// Signature is not `SPCR`.
    BadSignature,
    /// Table bytes do not sum to zero.
    BadChecksum,
    /// Interface type is not a supported UART.
    UnsupportedInterface(u8),
    /// Base address is not in system memory space, or is zero.
    BadAddress,
}

const SDT_HEADER_LEN: usize = 36;
const SPCR_MIN_LEN: usize = 52;
const GAS_SPACE_SYSTEM_MEMORY: u8 = 0;

fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b)) == 0
}

/// Parses a complete SPCR table.
///
/// # Errors
/// Returns an [`SpcrError`] describing why the table cannot select a UART.
pub fn parse_spcr(table: &[u8]) -> Result<SpcrUart, SpcrError> {
    if table.len() < SPCR_MIN_LEN {
        return Err(SpcrError::Truncated);
    }
    if &table[0..4] != b"SPCR" {
        return Err(SpcrError::BadSignature);
    }
    let declared = u32::from_le_bytes([table[4], table[5], table[6], table[7]]) as usize;
    if declared < SPCR_MIN_LEN || declared > table.len() {
        return Err(SpcrError::Truncated);
    }
    if !checksum_ok(&table[..declared]) {
        return Err(SpcrError::BadChecksum);
    }
    let interface = table[36];
    let kind = match interface {
        // 0x00 16550, 0x01 16550 with DBGP rev1 register interface.
        0x00 | 0x01 => UartKind::Ns16550,
        // 0x03 PL011, 0x0D SBSA 32-bit access only, 0x0E SBSA generic, 0x10 PL011 (SPCR rev 3+).
        0x03 | 0x0D | 0x0E | 0x10 => UartKind::Pl011,
        other => return Err(SpcrError::UnsupportedInterface(other)),
    };
    // Generic Address Structure at offset 40: space, width, offset, access size, address.
    let gas = &table[40..52];
    let space = gas[0];
    let access = gas[3];
    let mut addr = [0u8; 8];
    addr.copy_from_slice(&table[44..52]);
    let base = u64::from_le_bytes(addr);
    if space != GAS_SPACE_SYSTEM_MEMORY || base == 0 {
        return Err(SpcrError::BadAddress);
    }
    let access_bytes = match access {
        2 => 2,
        3 => 4,
        4 => 8,
        // 0 (undefined) and 1 (byte).
        _ => 1,
    };
    Ok(SpcrUart {
        kind,
        base,
        access_bytes,
    })
}

/// Finds the SPCR table in memory reachable from the RSDP and parses it.
///
/// Returns `None` when there is no RSDP, no XSDT, no SPCR, or the table is
/// invalid. The kernel then runs without a console.
///
/// # Safety
/// `rsdp` must be 0 or the address of an ACPI RSDP, and every table address
/// reachable from it must be readable. UEFI identity-maps ACPI memory, which
/// holds until the MMU setup replaces the tables.
#[must_use]
pub unsafe fn find_spcr(rsdp: u64) -> Option<SpcrUart> {
    if rsdp == 0 {
        return None;
    }
    // SAFETY: caller guarantees `rsdp` points at an RSDP (36 bytes for rev 2).
    let rsdp_bytes = unsafe { core::slice::from_raw_parts(rsdp as *const u8, 36) };
    if &rsdp_bytes[0..8] != b"RSD PTR " || rsdp_bytes[15] < 2 || !checksum_ok(&rsdp_bytes[0..20]) {
        return None;
    }
    let mut xsdt_addr = [0u8; 8];
    xsdt_addr.copy_from_slice(&rsdp_bytes[24..32]);
    let xsdt = u64::from_le_bytes(xsdt_addr);
    if xsdt == 0 {
        return None;
    }
    // SAFETY: caller guarantees reachable tables are readable.
    let xsdt_len = unsafe { read_sdt_len(xsdt) };
    if xsdt_len < SDT_HEADER_LEN {
        return None;
    }
    // SAFETY: length was just read from the table's own header.
    let xsdt_bytes = unsafe { core::slice::from_raw_parts(xsdt as *const u8, xsdt_len) };
    if &xsdt_bytes[0..4] != b"XSDT" || !checksum_ok(xsdt_bytes) {
        return None;
    }
    for entry in xsdt_bytes[SDT_HEADER_LEN..].chunks_exact(8) {
        let mut a = [0u8; 8];
        a.copy_from_slice(entry);
        let addr = u64::from_le_bytes(a);
        if addr == 0 {
            continue;
        }
        // SAFETY: caller guarantees reachable tables are readable.
        let len = unsafe { read_sdt_len(addr) };
        // SAFETY: length comes from the table header.
        let bytes = unsafe { core::slice::from_raw_parts(addr as *const u8, len) };
        if bytes.len() >= 4 && &bytes[0..4] == b"SPCR" {
            return parse_spcr(bytes).ok();
        }
    }
    None
}

/// # Safety
/// `addr` must point at a readable SDT header.
unsafe fn read_sdt_len(addr: u64) -> usize {
    // SAFETY: caller guarantees an SDT header is readable at `addr`.
    let h = unsafe { core::slice::from_raw_parts(addr as *const u8, 8) };
    u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(interface: u8, space: u8, access: u8, base: u64) -> [u8; 80] {
        let mut t = [0u8; 80];
        t[0..4].copy_from_slice(b"SPCR");
        t[4..8].copy_from_slice(&80u32.to_le_bytes());
        t[36] = interface;
        t[40] = space;
        t[43] = access;
        t[44..52].copy_from_slice(&base.to_le_bytes());
        let sum = t.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        t[9] = 0u8.wrapping_sub(sum);
        t
    }

    #[test]
    fn selects_pl011() {
        let t = table(0x03, 0, 3, 0x0900_0000);
        assert_eq!(
            parse_spcr(&t),
            Ok(SpcrUart { kind: UartKind::Pl011, base: 0x0900_0000, access_bytes: 4 })
        );
    }

    #[test]
    fn selects_16550() {
        let t = table(0x00, 0, 1, 0x1000_0000);
        let u = parse_spcr(&t).unwrap();
        assert_eq!(u.kind, UartKind::Ns16550);
        assert_eq!(u.access_bytes, 1);
    }

    #[test]
    fn rejects_bad_tables() {
        let mut t = table(0x03, 0, 3, 0x0900_0000);
        t[60] ^= 1;
        assert_eq!(parse_spcr(&t), Err(SpcrError::BadChecksum));
        assert_eq!(parse_spcr(&t[..20]), Err(SpcrError::Truncated));
        assert_eq!(
            parse_spcr(&table(0x02, 0, 1, 1)),
            Err(SpcrError::UnsupportedInterface(2))
        );
        assert_eq!(parse_spcr(&table(0x03, 1, 1, 1)), Err(SpcrError::BadAddress));
        assert_eq!(parse_spcr(&table(0x03, 0, 1, 0)), Err(SpcrError::BadAddress));
    }
}
