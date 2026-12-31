//! Kernel runtime: entry, exceptions, MMU, `GICv3`, timer, PSCI, ACPI, PCI, console, executor glue.
//!
//! This crate implements the boot path up to a working console:
//! stack and per-core setup ([`percpu`]), exception vectors and fault reports
//! ([`fault`]), UART drivers selected from the ACPI SPCR table ([`console`],
//! [`spcr`]), and the boot banner ([`banner`]). Platform bring-up covers ACPI
//! ([`acpi`]), PCI ECAM ([`pci`]), `GICv3` ([`gic`]), the timer ([`timer`]), PSCI
//! ([`psci`]), and power-button shutdown ([`shutdown`]), wired together by
//! `platform` on the bare-metal target. The assembly entry points are
//! compiled only for the bare-metal target; everything else is plain Rust and
//! unit-tested on the host.
#![cfg_attr(not(test), no_std)]
// The kernel targets 64-bit aarch64 only, and its register, table-index and ACPI code
// converts between fixed-width integers deliberately. Mask or range checks are at the
// call sites; short names follow the hardware manuals (b/d/f, a-d, gicc/gicd/gicr).
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    clippy::similar_names
)]
#![cfg_attr(all(target_arch = "aarch64", target_os = "linux", not(test)), feature(alloc_error_hook))]

pub mod acpi;
pub mod banner;
pub mod console;
pub mod executor;
pub mod fault;
pub mod gic;
pub mod its;
pub mod iort;
pub mod irqmode;
#[cfg(feature = "fault-inject")]
pub mod inject;
pub mod memmap;
pub mod mmio;
pub mod nic;
pub mod pci;
pub mod percpu;
pub mod psci;
pub mod rng;
pub mod shutdown;
pub mod spcr;
pub mod timer;

#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
mod arch;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub mod irq;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub mod mm;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub mod platform;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub mod runtime;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
extern crate alloc;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
extern crate std;

/// Prints formatted text on the console.
#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => { $crate::console::CONSOLE.write_fmt(format_args!($($arg)*)) };
}

/// Prints formatted text and a newline on the console.
#[macro_export]
macro_rules! kprintln {
    () => { $crate::kprint!("\n") };
    ($($arg:tt)*) => { $crate::console::CONSOLE.write_fmt(format_args!("{}\n", format_args!($($arg)*))) };
}

/// The image version printed in the boot banner.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
