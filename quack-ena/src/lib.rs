//! ENA driver over a Hal trait.
//!
//! Register offsets, admin opcodes and descriptor layouts are transcribed from
//! `amzn-drivers/kernel/linux/common/ena_com` (`ena_regs_defs.h`,
//! `ena_admin_defs.h`, `ena_eth_io_defs.h`, `ena_common_defs.h`) and
//! `kernel/linux/ena/ena_pci_id_tbl.h`. Wire structures are little-endian, which
//! holds for every supported target (aarch64 Linux/UEFI and the x86-64 and
//! aarch64 hosts that run the tests).
#![cfg_attr(not(test), no_std)]
// Hardware descriptors pack wide values into narrow fields by design (address splits, masked
// indices), and the structs mirror the C field names.
#![allow(
    clippy::cast_possible_truncation,
    clippy::struct_field_names,
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools
)]

#[cfg(not(target_endian = "little"))]
compile_error!("ENA wire structures are little-endian; big-endian targets are unsupported");

extern crate alloc;

pub mod admin;
pub mod device;
mod diag;
pub mod hal;
pub mod io;
pub mod msix;
#[cfg(feature = "ena-probe")]
mod probe;
pub mod queue;
pub mod regs;
pub mod wire;

#[cfg(any(test, feature = "mock"))]
pub mod mock;
#[cfg(test)]
mod prop_rx;

pub use device::MsiTarget;
pub use device::{
    DeviceAttributes, EnaConfig, EnaDevice, LlqSettings, PciFunction, Placement, QueueLimits,
    QueuePairInfo, RingInfo, RssInfo,
};
pub use hal::{DmaBuf, Hal, Instant};
pub use msix::{MsixInfo, RouteError, RouteInfo};
pub use queue::{ENA_POLL_BUDGET, EnaCounters, QueuePair, RxQueueState, TxFull};

/// Initialization failure reported to the `Kernel_Runtime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnaError {
    /// The PCI function is not an ENA device.
    NoDevice,
    /// The device did not respond within the timeout at `step`.
    Timeout { step: InitStep },
    /// The device rejected a required admin command with completion `status`.
    DeviceError { step: InitStep, status: u32 },
    /// The device lacks a capability the driver needs.
    Unsupported(&'static str),
}

impl core::fmt::Display for EnaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EnaError::NoDevice => f.write_str("no ENA device"),
            EnaError::Timeout { step } => write!(f, "ENA init timeout at step {step:?}"),
            EnaError::DeviceError { step, status } => {
                write!(
                    f,
                    "ENA init failed at step {step:?}: device status {status}"
                )
            }
            EnaError::Unsupported(what) => write!(f, "ENA unsupported: {what}"),
        }
    }
}

/// Initialization steps, in order. `EnaError::Timeout { step }` carries one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum InitStep {
    /// Identify the device and read registers (readless MMIO read path).
    Probe,
    /// Write `DEV_CTL.reset` and poll `DEV_STS.reset_in_progress`.
    Reset,
    /// Check readiness, program `AQ_BASE`, `ACQ_BASE`, caps and the AENQ.
    AdminQueue,
    /// `GET_FEATURE` / `SET_FEATURE` for attributes, MTU, queue limits, host info, AENQ.
    Features,
    /// Negotiate LLQ header size and entry layout.
    Llq,
    /// `CREATE_CQ` / `CREATE_SQ` for each tx and rx pair.
    CreateQueues,
    /// RSS hash function and indirection table.
    Rss,
}

impl InitStep {
    /// Every step, in execution order.
    pub const ALL: [InitStep; 7] = [
        InitStep::Probe,
        InitStep::Reset,
        InitStep::AdminQueue,
        InitStep::Features,
        InitStep::Llq,
        InitStep::CreateQueues,
        InitStep::Rss,
    ];
}
