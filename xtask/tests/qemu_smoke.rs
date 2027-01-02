//! QEMU smoke test (task 17.1): boots the image with 1 and 4 cores and checks the boot
//! line, the DHCP lease, an HTTP/3 request through a host `quiche-client`, and shutdown
//! through `system_powerdown`.
//!
//! Also sends `curl --http1.1` and `curl --http2` requests over the forwarded TCP port and checks
//! status 200 and the `Alt-Svc` header (skipped when `curl` is missing or lacks HTTP/2).
//!
//! Requirements 1.1, 1.4, 1.6, 7.1, 7.4, 7.5, 8.1, 9.3, 11.4.
//!
//! Run with `cargo test -p xtask --test qemu_smoke -- --nocapture`. The test skips with a
//! message when `qemu-system-aarch64`, the edk2 firmware, or (on non-aarch64-Linux hosts)
//! `zig` for cross-compiling is missing. Without a `quiche-client` (`QUACK_QUICHE_CLIENT` or
//! on `PATH`) only the HTTP/3 step is skipped. `QUACK_SMOKE_IMAGE` uses a prebuilt image
//! (built with `QUACK_KERNEL_FEATURES=qemu,heap-checks`) instead of building one.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PORT: u16 = 8443;
const BOOT_TIMEOUT: Duration = Duration::from_secs(240);
const FIRMWARE: &[&str] = &[
    "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
    "/usr/local/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/AAVMF/AAVMF_CODE.fd",
    "/usr/share/qemu-efi-aarch64/QEMU_EFI.fd",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

fn firmware() -> Option<PathBuf> {
    if let Ok(f) = std::env::var("QUACK_EDK2") {
        return Some(PathBuf::from(f)).filter(|p| p.is_file());
    }
    FIRMWARE.iter().map(PathBuf::from).find(|p| p.is_file())
}

/// Builds and packages the QEMU image, returning its path, or the reason it cannot be built.
fn image() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("QUACK_SMOKE_IMAGE") {
        return Ok(PathBuf::from(p));
    }
    let native = cfg!(all(target_arch = "aarch64", target_os = "linux"));
    if !native && on_path("zig").is_none() {
        return Err("`zig` not found; it is needed to cross-compile BoringSSL for aarch64-linux-musl".into());
    }
    let ws = root();
    let xtask = env!("CARGO_BIN_EXE_xtask");
    let out = ws.join("target/quack");
    let efi = out.join("BOOTAA64.EFI");
    let img = out.join("quack.img");
    let build = format!(
        "{}'{xtask}' build --config xtask/smoke/quack.toml --out '{}' && '{xtask}' package '{}' '{}'",
        if native { "" } else { ". scripts/cross-env.sh && " },
        efi.display(),
        efi.display(),
        img.display()
    );
    let status = Command::new("bash")
        .arg("-c")
        .arg(build)
        .current_dir(&ws)
        .env("QUACK_KERNEL_FEATURES", "qemu,heap-checks")
        .status()
        .map_err(|e| format!("cannot run bash: {e}"))?;
    if status.success() { Ok(img) } else { Err(format!("image build failed with {status}")) }
}

struct Guest {
    child: Child,
    out: Arc<Mutex<String>>,
}

impl Guest {
    fn start(image: &Path, firmware: &Path, cores: u32) -> Guest {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xtask"));
        // Own process group, so `Drop` can stop QEMU (a child of `xtask`) along with `xtask`.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd
            .args(["qemu", "--cores", &cores.to_string(), "--port", &PORT.to_string()])
            .args(["--image", &image.display().to_string(), "--firmware", &firmware.display().to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn xtask qemu");
        let out = Arc::new(Mutex::new(String::new()));
        let pipes: [Box<dyn Read + Send>; 2] =
            [Box::new(child.stdout.take().unwrap()), Box::new(child.stderr.take().unwrap())];
        for mut p in pipes {
            let out = Arc::clone(&out);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = p.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    out.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            });
        }
        Guest { child, out }
    }

    fn console(&self) -> String {
        self.out.lock().unwrap().clone()
    }

    /// Waits until the console contains `needle` and returns the matching line.
    fn expect(&mut self, needle: &str, timeout: Duration) -> String {
        let end = Instant::now() + timeout;
        loop {
            let text = self.console();
            if let Some(line) = text.lines().find(|l| l.contains(needle)) {
                return line.to_owned();
            }
            if let Ok(Some(st)) = self.child.try_wait() {
                panic!("QEMU exited ({st}) before `{needle}` appeared; console:\n{text}");
            }
            assert!(Instant::now() < end, "timed out waiting for `{needle}`; console:\n{text}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Sends `system_powerdown` through the monitor multiplexed on stdio (Ctrl-A c) and
    /// waits for QEMU to exit.
    fn powerdown(&mut self, timeout: Duration) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(b"\x01c").unwrap();
        stdin.write_all(b"system_powerdown\n").unwrap();
        stdin.flush().unwrap();
        let end = Instant::now() + timeout;
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                assert!(st.success(), "QEMU exited with {st}; console:\n{}", self.console());
                return;
            }
            assert!(Instant::now() < end, "guest did not power off; console:\n{}", self.console());
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.child.id())])
            .stderr(Stdio::null())
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn quiche_client() -> Option<PathBuf> {
    std::env::var_os("QUACK_QUICHE_CLIENT").map(PathBuf::from).or_else(|| on_path("quiche-client"))
}

fn http3_get(client: &Path) -> String {
    let out = Command::new(client)
        .args(["--no-verify", "--wire-version", "1", &format!("https://127.0.0.1:{PORT}/site/")])
        .output()
        .expect("run quiche-client");
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// Parsed `curl -i` response: protocol version, status code, and the `Alt-Svc` header value.
#[derive(Debug, PartialEq, Eq)]
struct Reply {
    version: String,
    status: u16,
    alt_svc: Option<String>,
}
/// Parses the head of `curl -i` output (`HTTP/2 200`, `HTTP/1.1 200 OK`, then headers).
fn parse_reply(text: &str) -> Option<Reply> {
    let mut lines = text.lines();
    let mut first = lines.next()?.split_whitespace();
    let version = first.next()?.strip_prefix("HTTP/")?.to_owned();
    let status = first.next()?.parse().ok()?;
    let alt_svc = lines
        .take_while(|l| !l.trim().is_empty())
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("alt-svc")))
        .map(|(_, v)| v.trim().to_owned());
    Some(Reply { version, status, alt_svc })
}
fn curl_supports_http2() -> bool {
    Command::new("curl")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("HTTP2"))
}
/// Requests `/site/` over TCP with the given curl version flag; the dev certificate is self-signed.
fn tcp_get(flag: &str) -> Result<Reply, String> {
    let out = Command::new("curl")
        .args(["-sk", "-i", "--max-time", "20", flag, &format!("https://127.0.0.1:{PORT}/site/")])
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    parse_reply(&text).ok_or_else(|| format!("curl {flag} gave no HTTP response (status {}):\n{text}", out.status))
}
/// Requirement 9.3: one HTTP/1.1 and one HTTP/2 request, each with status 200 and the Alt-Svc value
/// for the smoke config (`h3` on the QUIC port, default max-age).
fn check_tcp() {
    let alt = format!("h3=\":{PORT}\"; ma=86400");
    for (flag, version) in [("--http1.1", "1.1"), ("--http2", "2")] {
        let r = tcp_get(flag).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(r.version, version, "{flag}: {r:?}");
        assert_eq!(r.status, 200, "{flag}: {r:?}");
        assert_eq!(r.alt_svc.as_deref(), Some(alt.as_str()), "{flag}: {r:?}");
    }
}
#[test]
fn parses_curl_reply_head() {
    let r = parse_reply("HTTP/2 200 \r\nalt-svc: h3=\":8443\"; ma=86400\r\n\r\nbody").unwrap();
    assert_eq!(r, Reply { version: "2".into(), status: 200, alt_svc: Some("h3=\":8443\"; ma=86400".into()) });
    let r = parse_reply("HTTP/1.1 404 Not Found\r\nServer: x\r\n\r\nAlt-Svc: no").unwrap();
    assert_eq!((r.status, r.alt_svc), (404, None));
    assert!(parse_reply("").is_none());
}
#[test]
fn boots_serves_http3_and_powers_off() {
    if on_path("qemu-system-aarch64").is_none() {
        eprintln!("SKIP qemu_smoke: qemu-system-aarch64 not found on PATH");
        return;
    }
    let Some(fw) = firmware() else {
        eprintln!("SKIP qemu_smoke: no edk2 aarch64 firmware found (set QUACK_EDK2)");
        return;
    };
    let img = match image() {
        Ok(i) => i,
        Err(e) => {
            eprintln!("SKIP qemu_smoke: {e}");
            return;
        }
    };
    let client = quiche_client();
    if client.is_none() {
        eprintln!("NOTE qemu_smoke: no quiche-client (set QUACK_QUICHE_CLIENT); skipping the HTTP/3 request");
    }
    for cores in [1u32, 4] {
        eprintln!("qemu_smoke: booting with {cores} core(s)");
        let mut g = Guest::start(&img, &fw, cores);
        // Requirement 1.4: boot line with version and time since reset.
        let boot = g.expect("since reset", BOOT_TIMEOUT);
        assert!(boot.contains("quack ") && boot.contains(" booted, "), "boot line: {boot}");
        // Requirement 7.1: the executor runs on every core.
        g.expect(&format!("{cores} core(s) present"), BOOT_TIMEOUT);
        // Requirement 8.1 (setup): DHCP lease.
        let lease = g.expect("dhcp: lease ", BOOT_TIMEOUT);
        assert!(lease.contains("10.0.2."), "lease: {lease}");
        g.expect("listening on udp/", BOOT_TIMEOUT);
        // Requirement 9.3: the image enables `[tcp]`.
        g.expect("listening on tcp/", BOOT_TIMEOUT);
        if on_path("curl").is_some() && curl_supports_http2() {
            check_tcp();
        } else {
            eprintln!("NOTE qemu_smoke: curl with HTTP/2 not found; skipping the TCP requests");
        }
        // Requirements 8.1, 11.4: handshake and static content over HTTP/3.
        if let Some(c) = &client {
            let body = http3_get(c);
            assert!(body.contains("quack smoke test"), "HTTP/3 response:\n{body}\nconsole:\n{}", g.console());
        }
        // Requirements 1.6, 7.4, 7.5: power button, drain, power off.
        g.powerdown(Duration::from_secs(60));
    }
}
