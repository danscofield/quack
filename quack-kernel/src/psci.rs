//! PSCI function ids, return codes, and the conduit call.
//!
//! The conduit (HVC or SMC) comes from the FADT `ARM_BOOT_ARCH` flags.
/// Instruction used to enter the PSCI implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conduit {
    /// `hvc #0`.
    Hvc,
    /// `smc #0`.
    Smc,
}
/// `PSCI_VERSION`.
pub const PSCI_VERSION: u32 = 0x8400_0000;
/// `CPU_ON` (SMC64 calling convention).
pub const CPU_ON: u32 = 0xC400_0003;
/// `SYSTEM_OFF`.
pub const SYSTEM_OFF: u32 = 0x8400_0008;
/// Error from a PSCI call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciError {
    /// `NOT_SUPPORTED` (-1).
    NotSupported,
    /// `INVALID_PARAMETERS` (-2).
    InvalidParameters,
    /// `DENIED` (-3).
    Denied,
    /// `ALREADY_ON` (-4).
    AlreadyOn,
    /// `ON_PENDING` (-5).
    OnPending,
    /// `INTERNAL_FAILURE` (-6).
    InternalFailure,
    /// `NOT_PRESENT` (-7).
    NotPresent,
    /// `DISABLED` (-8).
    Disabled,
    /// `INVALID_ADDRESS` (-9).
    InvalidAddress,
    /// Any other negative value.
    Other(i32),
}
/// Converts the value PSCI returns in `x0` (low 32 bits) into a result.
///
/// # Errors
/// Returns the [`PsciError`] for negative values.
pub fn decode(ret: u64) -> Result<u32, PsciError> {
    #[allow(clippy::cast_possible_truncation)]
    let v = ret as u32 as i32;
    if v >= 0 {
        return Ok(v as u32);
    }
    Err(match v {
        -1 => PsciError::NotSupported,
        -2 => PsciError::InvalidParameters,
        -3 => PsciError::Denied,
        -4 => PsciError::AlreadyOn,
        -5 => PsciError::OnPending,
        -6 => PsciError::InternalFailure,
        -7 => PsciError::NotPresent,
        -8 => PsciError::Disabled,
        -9 => PsciError::InvalidAddress,
        o => PsciError::Other(o),
    })
}
/// Issues a PSCI call and returns the raw `x0`.
///
/// # Safety
/// `func` and arguments must form a valid PSCI call for the platform, and the
/// conduit must match the firmware (from the FADT).
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
#[must_use]
pub unsafe fn call(conduit: Conduit, func: u32, a1: u64, a2: u64, a3: u64) -> u64 {
    let mut x0 = u64::from(func);
    // SAFETY: the SMCCC conduit instruction; the callee preserves x4..x30 and
    // may clobber x0..x17 per SMCCC, which `clobber_abi("C")` covers.
    unsafe {
        match conduit {
            Conduit::Hvc => core::arch::asm!("hvc #0", inlateout("x0") x0, in("x1") a1, in("x2") a2, in("x3") a3,
                clobber_abi("C"), options(nostack)),
            Conduit::Smc => core::arch::asm!("smc #0", inlateout("x0") x0, in("x1") a1, in("x2") a2, in("x3") a3,
                clobber_abi("C"), options(nostack)),
        }
    }
    x0
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decodes_return_codes() {
        assert_eq!(decode(0), Ok(0));
        assert_eq!(decode(0x0001_0001), Ok(0x0001_0001));
        assert_eq!(decode(u64::from(-4i32 as u32)), Err(PsciError::AlreadyOn));
        assert_eq!(decode(u64::from(-9i32 as u32)), Err(PsciError::InvalidAddress));
        assert_eq!(decode(u64::from(-42i32 as u32)), Err(PsciError::Other(-42)));
    }
}
