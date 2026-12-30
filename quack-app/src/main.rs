//! The kernel ELF. Linking this binary pulls in the kernel entry (`_start` in
//! `quack-kernel`), the syscall shim, and the application (`quack_app_init`).
//!
//! `cargo xtask build` links it with `quack-kernel/linker.ld` and without the musl start
//! files, so `_start` is the kernel's. On the host it is an empty program.
#![cfg_attr(all(target_arch = "aarch64", target_os = "linux"), no_main)]

#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
use quack_app as _;
#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
use quack_kernel as _;
#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
use quack_shim as _;

#[cfg(not(all(target_arch = "aarch64", target_os = "linux")))]
fn main() {}
