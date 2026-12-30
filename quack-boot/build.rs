//! Stages the kernel ELF for `include_bytes!`.
//!
//! `cargo xtask build` sets `QUACK_KERNEL_ELF` to the built `quack-kernel`
//! binary. When it is unset (for example under `cargo check`), an empty payload
//! is staged and the stub reports a malformed-ELF error at boot.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=QUACK_KERNEL_ELF");
    let out =
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo")).join("kernel.elf");
    match env::var_os("QUACK_KERNEL_ELF") {
        Some(path) => {
            println!("cargo:rerun-if-changed={}", PathBuf::from(&path).display());
            fs::copy(&path, &out).expect("failed to copy QUACK_KERNEL_ELF");
        }
        None => fs::write(&out, []).expect("failed to write empty kernel payload"),
    }
}
