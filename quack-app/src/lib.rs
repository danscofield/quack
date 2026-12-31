//! Generated main that links configured modules and embeds content.
//!
//! The kernel calls [`quack_app_init`](app::quack_app_init) on the boot core once the
//! console, memory, interrupts, and PCI are ready. The application then brings up the
//! rest in this order: NIC, cores (per-core runtimes and network stacks), DHCP, modules,
//! and the QUIC server.
//!
//! 1. `quack_app_init` creates the logger and stats registry, initializes the NIC (ENA,
//!    or virtio-net with the `qemu` feature), and registers the executor hooks.
//! 2. The kernel starts the secondary cores. Each core's `per_core_init` sets up TLS and
//!    builds that core's network stack over its own queue pair, which starts DHCP.
//! 3. Each core's root future waits for an address, builds the router from the generated
//!    modules, and runs a QUIC server on the configured port.
//!
//! Only the counter mirroring in [`stats`] is plain Rust and tested on the host. The rest
//! builds for the bare-metal target only.
#![cfg_attr(not(test), no_std)]
extern crate alloc;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
extern crate std;

pub mod drain;
pub mod stats;

#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub mod app;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
mod device;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
mod poller;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
mod tls;
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test), feature = "qemu"))]
mod virtio;

/// Sources written by `cargo xtask build` (or stand-ins when absent), and server settings.
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
mod generated {
    pub mod modules {
        include!(concat!(env!("OUT_DIR"), "/modules.rs"));
    }
    pub mod content {
        include!(concat!(env!("OUT_DIR"), "/content.rs"));
    }
    pub mod tls {
        include!(concat!(env!("OUT_DIR"), "/tls.rs"));
    }
    pub mod config {
        include!(concat!(env!("OUT_DIR"), "/config.rs"));
    }
}
