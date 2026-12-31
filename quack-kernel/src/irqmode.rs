//! Interrupt mode selection: the `Policy` from `quack.toml`, the results of each bring-up
//! stage (`Probe`), and the pure `select_mode` that reports the first failing stage.

use core::fmt;

/// `[net] interrupts` from `quack.toml`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    Auto,
    Off,
}

/// Why a core or the device polls instead of using interrupts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FallbackReason {
    Disabled,
    NicHasNoInterrupts,
    NoIts,
    NoLpiSupport,
    LpisPreEnabled,
    NoIort,
    NoIortMapping,
    ItsInitFailed,
    TooFewVectors,
    DeviceRejected,
    AttachFailed,
    SelfTestFailed,
    LostInterrupts,
}

impl fmt::Display for FallbackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "disabled by config",
            Self::NicHasNoInterrupts => "nic has no interrupts",
            Self::NoIts => "no ITS in MADT",
            Self::NoLpiSupport => "no LPI support",
            Self::LpisPreEnabled => "LPIs enabled by firmware",
            Self::NoIort => "no IORT",
            Self::NoIortMapping => "no IORT mapping",
            Self::ItsInitFailed => "ITS init failed",
            Self::TooFewVectors => "too few MSI-X vectors",
            Self::DeviceRejected => "device rejected routing",
            Self::AttachFailed => "attach failed",
            Self::SelfTestFailed => "self-test failed",
            Self::LostInterrupts => "lost interrupts",
        })
    }
}

/// I/O wake-up mode of a core.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IrqMode {
    Interrupt,
    Poll(FallbackReason),
}

impl fmt::Display for IrqMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interrupt => f.write_str("interrupt"),
            Self::Poll(r) => write!(f, "poll ({r})"),
        }
    }
}

/// Outcome of the IORT lookup for the NIC's requester id.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IortResult {
    /// The ITS `DeviceID` for the NIC.
    Present(u32),
    /// No IORT table.
    Absent,
    /// An IORT exists but does not map the NIC to an ITS.
    Unmapped,
}

/// Results of each stage. A stage that did not run (an earlier one failed) is `true`;
/// its outcome cannot matter because `select_mode` reports the first failure.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::struct_excessive_bools)] // one flag per bring-up stage, by design
pub struct Probe {
    pub policy: Policy,
    pub nic_has_interrupts: bool,
    pub its_in_madt: bool,
    pub lpi_capable: bool,
    pub lpis_firmware_enabled: bool,
    pub iort: IortResult,
    pub its_init_ok: bool,
    pub msix_vectors: u16,
    pub pairs: u16,
    pub device_route_ok: bool,
    pub attach_ok: bool,
    pub selftest_ok: bool,
}

/// Pick the mode. Checks run in a fixed order; the first failure supplies the reason.
/// The NIC capability check is last so that the ITS stages are reported first.
#[must_use]
pub fn select_mode(p: &Probe) -> IrqMode {
    use FallbackReason::{
        AttachFailed, Disabled, DeviceRejected, ItsInitFailed, LpisPreEnabled, NicHasNoInterrupts,
        NoIort, NoIortMapping, NoIts, NoLpiSupport, SelfTestFailed, TooFewVectors,
    };
    let poll = IrqMode::Poll;
    if p.policy == Policy::Off {
        return poll(Disabled);
    }
    if !p.its_in_madt {
        return poll(NoIts);
    }
    if !p.lpi_capable {
        return poll(NoLpiSupport);
    }
    if p.lpis_firmware_enabled {
        return poll(LpisPreEnabled);
    }
    match p.iort {
        IortResult::Absent => return poll(NoIort),
        IortResult::Unmapped => return poll(NoIortMapping),
        IortResult::Present(_) => {}
    }
    if !p.its_init_ok {
        return poll(ItsInitFailed);
    }
    if u32::from(p.msix_vectors) < u32::from(p.pairs) + 1 {
        return poll(TooFewVectors);
    }
    if !p.device_route_ok {
        return poll(DeviceRejected);
    }
    if !p.attach_ok {
        return poll(AttachFailed);
    }
    if !p.selftest_ok {
        return poll(SelfTestFailed);
    }
    if !p.nic_has_interrupts {
        return poll(NicHasNoInterrupts);
    }
    IrqMode::Interrupt
}
