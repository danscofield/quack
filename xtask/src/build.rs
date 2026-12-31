//! `cargo xtask build`: validate the configuration, generate sources, build the kernel
//! and the UEFI stub, and report sizes (Requirements 12.1, 12.2, 12.6, 12.7).
use crate::cli::{Opts, run, workspace_root};
use crate::{content, modules, package};
use quack_config::BuildConfig;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Target triple of the kernel ELF.
pub const KERNEL_TARGET: &str = "aarch64-unknown-linux-musl";
/// Target triple of the UEFI stub.
pub const BOOT_TARGET: &str = "aarch64-unknown-uefi";
/// Default location of the produced EFI binary.
pub const DEFAULT_EFI: &str = "target/quack/BOOTAA64.EFI";

/// `RUSTFLAGS` for the kernel: the reproducibility flags, the linker script, and a static
/// link through `rust-lld` without the musl start files (`_start` is the kernel's).
///
/// `self_contained` is the toolchain's `lib/rustlib/<target>/lib/self-contained` directory,
/// which holds musl's `libc.a` and `libunwind.a`. `extra_lib_dirs` are searched too; the
/// C++ runtime that `BoringSSL` needs (`libstdc++.a`, or `libc++` and `libc++abi` under that
/// name) must be in one of them (`QUACK_TARGET_LIB_DIRS`).
#[must_use]
pub fn kernel_rustflags(
    workspace: &Path,
    cargo_home: Option<&Path>,
    self_contained: &Path,
    extra_lib_dirs: &[PathBuf],
) -> String {
    let mut s = format!(
        "{} -C linker=rust-lld -C linker-flavor=ld.lld -C link-self-contained=no \
         -C relocation-model=static -C link-arg=--no-dynamic-linker -C link-arg=-L{}",
        package::rustflags(workspace, cargo_home),
        self_contained.display()
    );
    for d in extra_lib_dirs {
        write!(s, " -C link-arg=-L{}", d.display()).unwrap();
    }
    write!(s, " -C link-arg=-T{}", workspace.join("quack-kernel/linker.ld").display()).unwrap();
    s
}

/// Kernel load address for images built with the `qemu` feature. Under edk2 on QEMU `virt`,
/// the firmware's allocations and the loaded `BOOTAA64.EFI` occupy the low 128 MiB of RAM
/// (where the default address lies), so the QEMU image is linked higher.
pub const QEMU_KERNEL_BASE: u64 = 0x6000_0000;

/// The kernel load address: `QUACK_KERNEL_BASE` (hex or decimal) if set, else
/// [`QEMU_KERNEL_BASE`] when `features` include `qemu`, else the linker-script default.
///
/// # Errors
/// Names `QUACK_KERNEL_BASE` when it is not a 2 MiB aligned number.
pub fn kernel_base(env: Option<&str>, features: Option<&str>) -> Result<Option<u64>, String> {
    if let Some(v) = env {
        let n = v
            .strip_prefix("0x")
            .map_or_else(|| v.parse::<u64>().ok(), |h| u64::from_str_radix(h, 16).ok())
            .filter(|n| n % (2 << 20) == 0)
            .ok_or_else(|| format!("invalid value `QUACK_KERNEL_BASE`: `{v}` is not a 2 MiB aligned address"))?;
        return Ok(Some(n));
    }
    let qemu = features.is_some_and(|f| f.split([',', ' ']).any(|x| x == "qemu"));
    Ok(qemu.then_some(QEMU_KERNEL_BASE))
}

/// Cargo arguments enabling the comma- or space-separated `features` (none when empty).
#[must_use]
pub fn feature_args(features: Option<&str>) -> Vec<String> {
    match features.map(str::trim) {
        Some(f) if !f.is_empty() => vec!["--features".to_owned(), f.to_owned()],
        _ => Vec::new(),
    }
}

/// The toolchain's self-contained musl directory for [`KERNEL_TARGET`].
fn self_contained_dir(ws: &Path) -> Result<PathBuf, String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let sysroot = crate::cli::capture(Command::new(rustc).current_dir(ws).args(["--print", "sysroot"]))?;
    let dir = PathBuf::from(sysroot).join("lib/rustlib").join(KERNEL_TARGET).join("lib/self-contained");
    if dir.join("libc.a").is_file() {
        Ok(dir)
    } else {
        Err(format!("no musl libc.a in {} (run `rustup target add {KERNEL_TARGET}`)", dir.display()))
    }
}

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
}

fn cargo(ws: &Path, flags: &str, epoch: u64, generated: &Path, extra_env: &[(&str, &Path)]) -> Command {
    let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    c.current_dir(ws)
        .env("RUSTFLAGS", flags)
        .env("SOURCE_DATE_EPOCH", epoch.to_string())
        .env("QUACK_GENERATED_DIR", generated);
    for (k, v) in extra_env {
        c.env(k, v);
    }
    c
}

/// Estimated per-connection TLS and HTTP buffer cost beyond the smoltcp buffers (design.md).
pub const TCP_CONN_OVERHEAD_BYTES: u64 = 48 * 1024;
/// Core count assumed for the budget when `--cores` is not given. The build does not know the
/// target instance's core count (the kernel discovers it at boot), so this matches the design's
/// 2-core example.
pub const DEFAULT_BUDGET_CORES: u64 = 2;
/// TCP memory budget in bytes: `(rx + tx + 48 KiB) * (max_connections + backlog * cores)`
/// (Requirement 6.4).
#[must_use]
pub fn tcp_memory_budget(tcp: &quack_config::TcpConfig, cores: u64) -> u64 {
    let per_conn = u64::from(tcp.rx_buffer_bytes) + u64::from(tcp.tx_buffer_bytes) + TCP_CONN_OVERHEAD_BYTES;
    per_conn * (u64::from(tcp.max_connections) + u64::from(tcp.backlog) * cores)
}
/// One-line report of the TCP memory budget, or `None` when TCP is disabled.
#[must_use]
pub fn tcp_budget_line(tcp: &quack_config::TcpConfig, cores: u64) -> Option<String> {
    tcp.enabled.then(|| {
        let b = tcp_memory_budget(tcp, cores);
        #[allow(clippy::cast_precision_loss)]
        let mib = b as f64 / (1024.0 * 1024.0);
        format!("tcp memory budget: {b} bytes ({mib:.1} MiB) assuming {cores} cores\n")
    })
}
/// Loads and validates the configuration, naming the offending value on failure.
///
/// # Errors
/// Returns the configuration error text.
pub fn load_config(path: &Path) -> Result<BuildConfig, String> {
    BuildConfig::load(path).map_err(|e| e.to_string())
}

/// Runs the build and returns the path of `BOOTAA64.EFI`.
///
/// # Errors
/// Returns a message on invalid configuration or any build step failure.
pub fn build(args: Vec<String>) -> Result<PathBuf, String> {
    let opts = Opts::parse(args, &["config", "out", "cores"])?;
    let ws = workspace_root();
    let cfg_path = PathBuf::from(opts.get("config").unwrap_or("quack.toml"));
    let cfg = load_config(&cfg_path)?;
    let base = cfg_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let epoch = package::source_date_epoch()?;
    let generated = ws.join("generated");
    let abs_generated = std::fs::canonicalize(ws).map_err(|e| e.to_string())?.join("generated");

    // Generate sources.
    modules::generate(&cfg, base, &generated)?;
    let content_dir = base.join(&cfg.content_dir);
    if !content_dir.is_dir() {
        return Err(format!(
            "invalid configuration value `content.dir`: `{}` is not a directory",
            cfg.content_dir.display()
        ));
    }
    let entries = content::generate(&content_dir, &generated)
        .map_err(|e| format!("content.dir `{}`: {e}", cfg.content_dir.display()))?;

    // Kernel: the `quack-kernel` binary of `quack-app` links the kernel, the shim, and the
    // application. `QUACK_KERNEL_FEATURES` selects `quack-app` features (`qemu`, `fault-inject`).
    let home = cargo_home();
    let extra: Vec<PathBuf> =
        std::env::var_os("QUACK_TARGET_LIB_DIRS").map(|v| std::env::split_paths(&v).collect()).unwrap_or_default();
    let features = std::env::var("QUACK_KERNEL_FEATURES").ok();
    let mut kflags = kernel_rustflags(ws, home.as_deref(), &self_contained_dir(ws)?, &extra);
    if let Some(base) = kernel_base(std::env::var("QUACK_KERNEL_BASE").ok().as_deref(), features.as_deref())? {
        write!(kflags, " -C link-arg=--defsym=__kernel_base={base:#x}").unwrap();
    }
    let abs_cfg = std::fs::canonicalize(&cfg_path).map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    run(cargo(ws, &kflags, epoch, &abs_generated, &[("QUACK_CONFIG", &abs_cfg)])
        .args(["build", "--release", "--target", KERNEL_TARGET, "-p", "quack-app", "--bin", "quack-kernel"])
        .args(feature_args(features.as_deref())))?;
    let elf = ws.join("target").join(KERNEL_TARGET).join("release/quack-kernel");
    if !elf.is_file() {
        return Err(format!("kernel build produced no ELF at {}", elf.display()));
    }

    // UEFI stub with the kernel embedded.
    let bflags = package::rustflags(ws, home.as_deref());
    run(cargo(ws, &bflags, epoch, &abs_generated, &[("QUACK_KERNEL_ELF", &elf)])
        .args(["build", "--release", "--target", BOOT_TARGET, "-p", "quack-boot", "--bin", "quack-boot"]))?;
    let built = ws.join("target").join(BOOT_TARGET).join("release/quack-boot.efi");
    let out = opts.get("out").map_or_else(|| ws.join(DEFAULT_EFI), PathBuf::from);
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::copy(&built, &out).map_err(|e| format!("{}: {e}", built.display()))?;

    let size = std::fs::metadata(&out).map_err(|e| e.to_string())?.len();
    let report = package::size_report(&entries, size).map_err(|e| e.to_string())?;
    print!("{}", report.render());
    let cores: u64 = opts.get("cores").map_or(Ok(DEFAULT_BUDGET_CORES), |v| {
        v.parse().ok().filter(|c| *c > 0).ok_or_else(|| format!("invalid value for --cores: `{v}`"))
    })?;
    if let Some(line) = tcp_budget_line(&cfg.tcp, cores) {
        print!("{line}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_flags_carry_linker_script_and_remap() {
        let f = kernel_rustflags(Path::new("/w"), None, Path::new("/sc"), &[PathBuf::from("/cxx")]);
        assert!(f.contains("--remap-path-prefix=/w=/quack"));
        for want in ["-C linker=rust-lld", "-C link-self-contained=no", "-C link-arg=-L/sc", "-C link-arg=-L/cxx"] {
            assert!(f.contains(want), "{want}: {f}");
        }
        assert!(f.ends_with("-C link-arg=-T/w/quack-kernel/linker.ld"));
    }

    #[test]
    fn tcp_budget_formula() {
        let mut t = BuildConfig::parse(
            "[server]\nport=1\nmax_connections=1\nidle_timeout_secs=1\n[tls]\ndev_self_signed=true\n\
             [content]\ndir=\"s\"\n[log]\nlines_per_second=1\n[[module]]\nname=\"a\"\ncrate=\"a\"\nmount=\"/\"\n",
        )
        .unwrap()
        .tcp;
        assert!(tcp_budget_line(&t, 2).is_none());
        t.enabled = true;
        // Defaults: (64 + 64 + 48) KiB * (1024 + 16 * 2) = 176 KiB * 1056.
        assert_eq!(tcp_memory_budget(&t, 2), 176 * 1024 * 1056);
        assert!(tcp_budget_line(&t, 2).unwrap().contains("181.5 MiB"));
        assert_eq!(tcp_memory_budget(&t, 4), 176 * 1024 * 1088);
    }
    #[test]
    fn feature_args_pass_through() {
        assert!(feature_args(None).is_empty());
        assert!(feature_args(Some(" ")).is_empty());
        assert_eq!(feature_args(Some("fault-inject")), ["--features", "fault-inject"]);
    }
    #[test]
    fn kernel_base_selection() {
        assert_eq!(kernel_base(None, None), Ok(None));
        assert_eq!(kernel_base(None, Some("fault-inject")), Ok(None));
        assert_eq!(kernel_base(None, Some("qemu,fault-inject")), Ok(Some(QEMU_KERNEL_BASE)));
        assert_eq!(kernel_base(Some("0x50000000"), Some("qemu")), Ok(Some(0x5000_0000)));
        assert!(kernel_base(Some("0x50001000"), None).unwrap_err().contains("QUACK_KERNEL_BASE"));
        assert!(kernel_base(Some("zz"), None).is_err());
    }
    #[test]
    fn invalid_config_names_the_value() {
        let dir = std::env::temp_dir().join(format!("xtask-build-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("quack.toml");
        std::fs::write(
            &p,
            "[server]\nport=0\nmax_connections=1\nidle_timeout_secs=1\n[tls]\ndev_self_signed=true\n\
             [content]\ndir=\"s\"\n[log]\nlines_per_second=1\n[[module]]\nname=\"a\"\ncrate=\"a\"\nmount=\"/\"\n",
        )
        .unwrap();
        let e = build(vec!["--config".into(), p.display().to_string()]).unwrap_err();
        assert!(e.contains("server.port"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
