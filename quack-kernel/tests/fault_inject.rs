//! QEMU fault-injection tests (Requirements 1.5, 3.4, 3.5, 7.6, 7.7).
//!
//! For each trigger the test builds the image with `quack-kernel/fault-inject` and
//! `QUACK_FAULT_INJECT=<trigger>`, boots it under edk2 on `qemu-system-aarch64`, captures
//! the serial Console, and checks it against `Trigger::expectation`. Halting triggers must
//! leave the guest running but silent. The task-panic trigger must keep the executor alive.
//!
//! The tests skip (printing `SKIPPED: <reason>`) when `qemu-system-aarch64`, the edk2
//! firmware, or a build configuration is missing. Point `QUACK_CONFIG` at a `quack.toml`
//! (default: `quack.toml` in the workspace root) and `QUACK_EDK2` at the firmware if needed.
//! Run with `cargo test -p quack-kernel --features fault-inject --test fault_inject`.
//!
//! # Debugging
//!
//! Set `QUACK_GDB=1` (port 1234) or `QUACK_GDB=<port>` to start QEMU with a gdb stub and the CPU
//! halted at reset (`-gdb tcp::<port> -S`). The test prints the attach instructions, waits for
//! the debugger without the boot timeout or the quiet-period check, and inherits QEMU's stderr
//! (so a port already in use is visible). `cargo xtask qemu --gdb 1234` does the same outside
//! the tests.
//!
//! ```text
//! . scripts/cross-env.sh && QUACK_GDB=1 QUACK_CONFIG=$PWD/xtask/smoke/quack.toml \
//!   cargo test -p quack-kernel --features fault-inject --test fault_inject \
//!   -- --test-threads=1 allocation_failure_reports_and_halts --nocapture
//! ```
//!
//! - LLDB: `lldb target/aarch64-unknown-linux-musl/release/quack-kernel`, then
//!   `gdb-remote localhost:1234`.
//! - GDB: `aarch64-elf-gdb target/aarch64-unknown-linux-musl/release/quack-kernel`, then
//!   `target remote :1234`.
//!
//! That ELF has the symbols (release profile: line tables only, so function names and lines
//! work, locals do not). The CPU is in edk2 at reset and the kernel is loaded later, so a
//! software breakpoint on a kernel address is lost: use `hbreak _start` (LLDB:
//! `breakpoint set --hardware -n _start`) and continue. Each vCPU is one thread in the stub
//! (`-smp N` gives N threads, thread 1 is core 0). Every run uses the same port, so run one
//! trigger at a time by naming it after `--`, with `--test-threads=1`.
use quack_kernel::inject::{ENV, Trigger};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOOT_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a halted guest must stay silent.
const QUIET: Duration = Duration::from_secs(3);

const FIRMWARE: &[&str] = &[
    "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
    "/usr/local/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/AAVMF/AAVMF_CODE.fd",
    "/usr/share/qemu-efi-aarch64/QEMU_EFI.fd",
];

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace root").to_path_buf()
}

fn on_path(prog: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(prog).is_file()))
}

/// Everything the QEMU run needs, or the reason to skip.
struct Env {
    firmware: PathBuf,
    config: PathBuf,
}

fn environment() -> Result<Env, String> {
    if !on_path("qemu-system-aarch64") {
        return Err("qemu-system-aarch64 not found in PATH".into());
    }
    let firmware = std::env::var_os("QUACK_EDK2")
        .map(PathBuf::from)
        .or_else(|| FIRMWARE.iter().map(PathBuf::from).find(|p| p.is_file()))
        .filter(|p| p.is_file())
        .ok_or("edk2 aarch64 firmware not found (set QUACK_EDK2)")?;
    let config = std::env::var_os("QUACK_CONFIG").map_or_else(|| workspace().join("quack.toml"), PathBuf::from);
    if !config.is_file() {
        return Err(format!("build configuration {} not found (set QUACK_CONFIG)", config.display()));
    }
    Ok(Env { firmware, config })
}

/// Runs `cargo xtask <args>` with the trigger armed. A failure here is a test failure.
fn xtask(args: &[&str], trigger: Trigger) {
    let status = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(workspace())
        .arg("xtask")
        .args(args)
        .env(ENV, trigger.name())
        // `qemu` selects the virtio-net backend and the QEMU kernel base.
        .env("QUACK_KERNEL_FEATURES", "qemu,fault-inject")
        .status()
        .expect("cannot run cargo xtask");
    assert!(status.success(), "cargo xtask {args:?} failed for {}", trigger.name());
}

fn build_image(env: &Env, trigger: Trigger) -> PathBuf {
    let dir = workspace().join("target/quack-inject").join(trigger.name());
    std::fs::create_dir_all(&dir).expect("create output dir");
    let (efi, img) = (dir.join("BOOTAA64.EFI"), dir.join("quack.img"));
    xtask(&["build", "--config", env.config.to_str().expect("utf-8"), "--out", efi.to_str().expect("utf-8")], trigger);
    xtask(&["package", efi.to_str().expect("utf-8"), img.to_str().expect("utf-8")], trigger);
    img
}

/// Parses `QUACK_GDB`: unset or empty is no debugger, `1` is the conventional port 1234, and
/// 1 to 65535 is that port.
fn gdb_port(var: Option<&str>) -> Result<Option<u16>, String> {
    match var {
        None | Some("") => Ok(None),
        Some("1") => Ok(Some(1234)),
        Some(v) => match v.parse::<u16>() {
            Ok(p) if p > 0 => Ok(Some(p)),
            _ => Err(format!("invalid QUACK_GDB `{v}`: expected 1 or a port from 1 to 65535")),
        },
    }
}
fn gdb_from_env() -> Option<u16> {
    gdb_port(std::env::var("QUACK_GDB").ok().as_deref()).unwrap_or_else(|e| panic!("{e}"))
}
struct Guest {
    child: Child,
    console: Arc<Mutex<Vec<u8>>>,
}

impl Guest {
    fn boot(env: &Env, image: &Path, cores: u32, gdb: Option<u16>) -> Self {
        let mut cmd = Command::new("qemu-system-aarch64");
        cmd
            // Same machine as `cargo xtask qemu`: the kernel drives a GICv3, and edk2 needs
            // virtio-rng to seed the kernel CSPRNG.
            .args(["-M", "virt,gic-version=3", "-cpu", "neoverse-n1", "-m", "1G", "-no-reboot"])
            .arg("-smp")
            .arg(cores.to_string())
            .arg("-bios")
            .arg(&env.firmware)
            .arg("-drive")
            .arg(format!("file={},format=raw,if=virtio", image.display()))
            .args(["-netdev", "user,id=net0", "-device", "virtio-net-pci,netdev=net0,disable-legacy=on"])
            .args(["-device", "virtio-rng-pci"])
            .args(["-display", "none", "-monitor", "none", "-serial", "stdio"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if let Some(p) = gdb {
            // Stub on `p`, CPU stopped at reset; keep stderr so QEMU errors (port in use) show.
            cmd.args(["-gdb", &format!("tcp::{p}"), "-S"]).stderr(Stdio::inherit());
        } else {
            cmd.stderr(Stdio::null());
        }
        let mut child = cmd
            .spawn()
            .expect("cannot start qemu-system-aarch64");
        let console = Arc::new(Mutex::new(Vec::new()));
        let (mut out, sink) = (child.stdout.take().expect("piped stdout"), Arc::clone(&console));
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().expect("console lock").extend_from_slice(&buf[..n]);
            }
        });
        Self { child, console }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.console.lock().expect("console lock")).into_owned()
    }

    fn len(&self) -> usize {
        self.console.lock().expect("console lock").len()
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_trigger(trigger: Trigger, cores: u32) {
    let env = match environment() {
        Ok(e) => e,
        Err(why) => {
            eprintln!("SKIPPED: fault injection `{}`: {why}", trigger.name());
            return;
        }
    };
    let expect = trigger.expectation();
    let gdb = gdb_from_env();
    let mut guest = Guest::boot(&env, &build_image(&env, trigger), cores, gdb);
    if let Some(p) = gdb {
        eprintln!(
            "QEMU is halted at reset, waiting for a debugger on localhost:{p} ({}).\n  \
             lldb target/aarch64-unknown-linux-musl/release/quack-kernel  ->  gdb-remote localhost:{p}\n  \
             aarch64-elf-gdb target/aarch64-unknown-linux-musl/release/quack-kernel  ->  target remote :{p}\n\
             Use `hbreak _start` for early boot, then continue. Timeouts are off.",
            trigger.name()
        );
    }
    // Wait for the Console to satisfy the expectation.
    let start = Instant::now();
    while expect.check(&guest.text()).is_err() {
        assert!(guest.alive(), "guest exited before the expected output ({}):\n{}", trigger.name(), guest.text());
        assert!(gdb.is_some() || start.elapsed() < BOOT_TIMEOUT, "timed out ({}): {}\n{}", trigger.name(), expect.check(&guest.text()).unwrap_err(), guest.text());
        std::thread::sleep(Duration::from_millis(100));
    }
    // Halting means the guest stays up and prints nothing more. QEMU runs with `-no-reboot`,
    // so a reset or power-off would end the process.
    if gdb.is_some() {
        return;
    }
    let before = guest.len();
    std::thread::sleep(QUIET);
    assert!(guest.alive(), "guest exited after {} (halt expected, not reset or power-off)", trigger.name());
    let text = guest.text();
    expect.check(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    if expect.halts {
        assert_eq!(guest.len(), before, "Console output continued after a halt ({}):\n{text}", trigger.name());
    }
}

#[test]
fn data_abort_reports_address_and_halts() {
    run_trigger(Trigger::DataAbort, 1);
}

#[test]
fn allocation_failure_reports_and_halts() {
    run_trigger(Trigger::AllocFailure, 1);
}

#[test]
fn task_panic_ends_only_the_task() {
    run_trigger(Trigger::TaskPanic, 1);
}

#[test]
fn stack_overflow_reports_and_halts() {
    // Two cores, so the boot core overflows while a secondary core is up (Requirement 4.2).
    run_trigger(Trigger::StackOverflow, 2);
}

#[test]
fn kernel_panic_reports_and_halts() {
    run_trigger(Trigger::KernelPanic, 1);
}

#[test]
fn gdb_port_parsing() {
    assert_eq!(gdb_port(None), Ok(None));
    assert_eq!(gdb_port(Some("")), Ok(None));
    assert_eq!(gdb_port(Some("1")), Ok(Some(1234)));
    assert_eq!(gdb_port(Some("5555")), Ok(Some(5555)));
    assert_eq!(gdb_port(Some("65535")), Ok(Some(65535)));
    for bad in ["0", "65536", "abc", "-1", " 1"] {
        assert!(gdb_port(Some(bad)).unwrap_err().contains("QUACK_GDB"), "{bad}");
    }
}
