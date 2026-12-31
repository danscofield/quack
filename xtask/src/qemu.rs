//! `cargo xtask qemu`: boot the disk image under edk2 on an emulated Neoverse-N1
//! (Requirement 12.4).
//!
//! # Debugging
//!
//! `cargo xtask qemu --gdb 1234` starts QEMU with a gdb stub on `tcp::1234` and the CPU halted
//! at reset (`-gdb tcp::1234 -S`); nothing runs until a debugger attaches and continues.
//!
//! - LLDB: `lldb target/aarch64-unknown-linux-musl/release/quack-kernel`, then
//!   `gdb-remote localhost:1234`.
//! - GDB: `aarch64-elf-gdb target/aarch64-unknown-linux-musl/release/quack-kernel`, then
//!   `target remote :1234`.
//!
//! That ELF (built by `cargo xtask build`) has the symbols; the release profile keeps line
//! tables only, so function names and lines work but locals do not. Early boot runs in edk2
//! before the loader places the kernel, so a software breakpoint set on a kernel address up front
//! is lost: use `hbreak _start` (LLDB: `breakpoint set --hardware -n _start`) and continue.
//! Each vCPU is one thread in the stub (`--cores N` gives N threads, thread 1 is core 0). The
//! port is fixed per run, so run one session at a time.
use crate::cli::{Opts, run, workspace_root};
use std::path::{Path, PathBuf};
use std::process::Command;

const FIRMWARE_CANDIDATES: &[&str] = &[
    "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
    "/usr/local/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/AAVMF/AAVMF_CODE.fd",
    "/usr/share/qemu-efi-aarch64/QEMU_EFI.fd",
];

/// Builds the `qemu-system-aarch64` argument list. The guest port is forwarded over UDP (QUIC) and
/// TCP (HTTP/1.1 and HTTP/2). `gdb` adds a gdb stub and halts the CPU at reset.
#[must_use]
pub fn qemu_args(firmware: &Path, image: &Path, cores: u32, port: u16, gdb: Option<u16>) -> Vec<String> {
    let s = |x: &str| x.to_owned();
    let mut args = vec![
        // The kernel drives a GICv3; QEMU's `virt` defaults to a GICv2.
        s("-M"),
        s("virt,gic-version=3"),
        s("-cpu"),
        s("neoverse-n1"),
        s("-smp"),
        cores.to_string(),
        s("-m"),
        s("1G"),
        s("-bios"),
        firmware.display().to_string(),
        s("-drive"),
        format!("file={},format=raw,if=virtio", image.display()),
        s("-netdev"),
        format!("user,id=net0,hostfwd=udp::{port}-:{port},hostfwd=tcp::{port}-:{port}"),
        s("-device"),
        // Modern-only (device id 0x1041), which is what `quack-virtio-net` drives.
        s("virtio-net-pci,netdev=net0,disable-legacy=on"),
        // Entropy for edk2's EFI_RNG_PROTOCOL, which seeds the kernel CSPRNG: the
        // emulated Neoverse-N1 has no RNDR.
        s("-device"),
        s("virtio-rng-pci"),
        // Serial on stdio (the monitor is multiplexed on it, so `system_powerdown` works).
        s("-nographic"),
    ];
    if let Some(p) = gdb {
        // Gdb stub on `p`, CPU stopped at reset until the debugger continues.
        args.extend([s("-gdb"), format!("tcp::{p}"), s("-S")]);
    }
    args
}

/// Validates a numeric option, naming the option and value on failure.
///
/// # Errors
/// Returns a message naming the option.
pub fn parse_num<T: std::str::FromStr + PartialOrd + Default>(name: &str, v: &str) -> Result<T, String> {
    match v.parse::<T>() {
        Ok(n) if n > T::default() => Ok(n),
        _ => Err(format!("invalid value `--{name}`: `{v}` is not a positive integer")),
    }
}

/// Runs QEMU until the guest exits.
///
/// # Errors
/// Returns a message on invalid options, a missing firmware or image, or a QEMU failure.
pub fn qemu(args: Vec<String>) -> Result<(), String> {
    let opts = Opts::parse(args, &["image", "firmware", "cores", "port", "gdb"])?;
    let cores: u32 = opts.get("cores").map_or(Ok(1), |v| parse_num("cores", v))?;
    let port: u16 = opts.get("port").map_or(Ok(443), |v| parse_num("port", v))?;
    let gdb: Option<u16> = opts.get("gdb").map(|v| parse_num("gdb", v)).transpose()?;
    let image = opts
        .get("image")
        .map_or_else(|| workspace_root().join("target/quack/quack.img"), PathBuf::from);
    if !image.is_file() {
        return Err(format!("invalid value `--image`: `{}` does not exist (run `cargo xtask package`)", image.display()));
    }
    let firmware = match opts.get("firmware").map(str::to_owned).or_else(|| std::env::var("QUACK_EDK2").ok()) {
        Some(f) => PathBuf::from(f),
        None => FIRMWARE_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
            .ok_or("no edk2 aarch64 firmware found; pass `--firmware` or set QUACK_EDK2")?,
    };
    if !firmware.is_file() {
        return Err(format!("invalid value for edk2 firmware: `{}` does not exist", firmware.display()));
    }
    run(Command::new("qemu-system-aarch64").args(qemu_args(&firmware, &image, cores, port, gdb)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_select_machine_firmware_and_nic() {
        let a = qemu_args(Path::new("/fw.fd"), Path::new("/i.img"), 4, 8443, None).join(" ");
        for f in ["-M virt,gic-version=3", "-cpu neoverse-n1", "-smp 4", "-bios /fw.fd", "virtio-net-pci", "virtio-rng-pci", "hostfwd=udp::8443-:8443", "hostfwd=tcp::8443-:8443", "-nographic"] {
            assert!(a.contains(f), "{f}");
        }
    }

    #[test]
    fn args_gdb_stub_waits_for_debugger() {
        let args = |g| qemu_args(Path::new("/fw.fd"), Path::new("/i.img"), 1, 443, g);
        let a = args(Some(1234)).join(" ");
        assert!(a.contains("-gdb tcp::1234") && a.contains("-S"), "{a}");
        assert!(args(Some(5555)).join(" ").contains("tcp::5555"));
        let none = args(None);
        assert!(!none.iter().any(|x| x == "-gdb" || x == "-S"));
    }
    #[test]
    fn bad_gdb_ports_are_rejected() {
        for bad in ["0", "99999"] {
            let e = qemu(vec!["--gdb".into(), bad.into()]).unwrap_err();
            assert!(e.contains("--gdb") && e.contains(bad), "{e}");
        }
    }
    /// Test-local copy of the argument list before `--gdb` support: the oracle for preservation.
    fn baseline_args(firmware: &Path, image: &Path, cores: u32, port: u16) -> Vec<String> {
        [
            "-M",
            "virt,gic-version=3",
            "-cpu",
            "neoverse-n1",
            "-smp",
            &cores.to_string(),
            "-m",
            "1G",
            "-bios",
            &firmware.display().to_string(),
            "-drive",
            &format!("file={},format=raw,if=virtio", image.display()),
            "-netdev",
            &format!("user,id=net0,hostfwd=udp::{port}-:{port},hostfwd=tcp::{port}-:{port}"),
            "-device",
            "virtio-net-pci,netdev=net0,disable-legacy=on",
            "-device",
            "virtio-rng-pci",
            "-nographic",
        ]
        .iter()
        .map(|x| (*x).to_owned())
        .collect()
    }

    proptest::proptest! {
        /// Feature: fault-inject-failures, Property 2: Preservation (`qemu_args` without a gdb port; the
        /// baseline gained the TCP forward in tcp-alt-svc 7.1)
        ///
        /// **Validates: Requirements 3.4**
        #[test]
        fn qemu_args_match_baseline(cores in 1u32..=u32::MAX, port in 1u16..=u16::MAX) {
            let (fw, img) = (Path::new("/fw.fd"), Path::new("/i.img"));
            let args = qemu_args(fw, img, cores, port, None);
            proptest::prop_assert_eq!(&args, &baseline_args(fw, img, cores, port));
            proptest::prop_assert!(!args.iter().any(|a| a == "-S" || a == "-gdb"));
        }
    }

    #[test]
    fn bad_numbers_are_named() {
        assert_eq!(parse_num::<u32>("cores", "4"), Ok(4));
        assert!(parse_num::<u32>("cores", "0").unwrap_err().contains("`0`"));
        assert!(parse_num::<u16>("port", "99999").unwrap_err().contains("--port"));
    }
}
