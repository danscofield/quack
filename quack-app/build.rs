//! Makes the generated sources and the server settings available to the crate.
//!
//! `cargo xtask build` writes `modules.rs`, `content.rs`, and `tls.rs` into a directory
//! (`QUACK_GENERATED_DIR`, default `<workspace>/generated`). This script includes each of
//! them from `OUT_DIR`, or writes a minimal stand-in when a file is missing so the crate
//! still compiles (without content or credentials). The server and log settings come
//! from `quack.toml` (`QUACK_CONFIG`, default `<workspace>/quack.toml`) or built-in defaults.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const STUB_MODULES: &str = "\
use quack_service::ServiceModule;
pub fn modules() -> ::alloc::vec::Vec<::alloc::boxed::Box<dyn ServiceModule>> {
    ::alloc::vec![::alloc::boxed::Box::new(quack_stats::module())]
}
";
const STUB_CONTENT: &str = "\
use quack_static::{Resource, StaticStore};
static RESOURCES: [Resource; 0] = [];
pub static STORE: StaticStore = StaticStore { resources: &RESOURCES };
";
const STUB_TLS: &str = "\
pub static CERT_CHAIN_PEM: &[u8] = &[];
pub static KEY_PEM: &[u8] = &[];
";

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().expect("workspace root").to_path_buf();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-env-changed=QUACK_GENERATED_DIR");
    println!("cargo:rerun-if-env-changed=QUACK_CONFIG");
    let gen_dir = std::env::var_os("QUACK_GENERATED_DIR").map_or_else(|| root.join("generated"), PathBuf::from);
    for (name, stub) in [("modules.rs", STUB_MODULES), ("content.rs", STUB_CONTENT), ("tls.rs", STUB_TLS)] {
        let src = gen_dir.join(name);
        println!("cargo:rerun-if-changed={}", src.display());
        let text = if src.is_file() {
            format!("include!({:?});\n", src.display().to_string())
        } else {
            stub.to_owned()
        };
        std::fs::write(out.join(name), text).expect("write generated include");
    }
    let cfg_path = std::env::var_os("QUACK_CONFIG").map_or_else(|| root.join("quack.toml"), PathBuf::from);
    println!("cargo:rerun-if-changed={}", cfg_path.display());
    std::fs::write(out.join("config.rs"), render_config(&cfg_path)).expect("write config.rs");
}

fn render_config(path: &Path) -> String {
    let (port, max_conn, idle, retry, lps, tcp, net) = if path.is_file() {
        let c = quack_config::BuildConfig::load(path).unwrap_or_else(|e| panic!("{e}"));
        (c.server.port, u64::from(c.server.max_connections), c.server.idle_timeout.as_secs(), c.server.retry, c.log_lines_per_second, c.tcp, c.net)
    } else {
        // Same defaults as `quack_config` uses for an absent `[tcp]` table and `server` values.
        let tcp = quack_config::TcpConfig {
            enabled: false,
            port: 443,
            max_connections: 1024,
            backlog: 16,
            rx_buffer_bytes: 65536,
            tx_buffer_bytes: 65536,
            handshake_timeout: std::time::Duration::from_secs(10),
            idle_timeout: std::time::Duration::from_secs(30),
            alt_svc: true,
            alt_svc_max_age_secs: 86400,
        };
        (443, 10_000, 30, true, 200, tcp, quack_config::NetConfig::default())
    };
    let interrupts = match net.interrupts {
        quack_config::InterruptsPolicy::Auto => "auto",
        quack_config::InterruptsPolicy::Off => "off",
    };
    let mut s = String::new();
    let _ = writeln!(s, "pub const PORT: u16 = {port};");
    let _ = writeln!(s, "pub const MAX_CONNECTIONS: usize = {max_conn};");
    let _ = writeln!(s, "pub const IDLE_TIMEOUT_SECS: u64 = {idle};");
    let _ = writeln!(s, "pub const RETRY: bool = {retry};");
    let _ = writeln!(s, "pub const LOG_LINES_PER_SECOND: u32 = {lps};");
    let _ = writeln!(s, "pub const TCP_ENABLED: bool = {};", tcp.enabled);
    let _ = writeln!(s, "pub const TCP_PORT: u16 = {};", tcp.port);
    let _ = writeln!(s, "pub const TCP_MAX_CONNECTIONS: usize = {};", tcp.max_connections);
    let _ = writeln!(s, "pub const TCP_BACKLOG: usize = {};", tcp.backlog);
    let _ = writeln!(s, "pub const TCP_RX_BUFFER_BYTES: usize = {};", tcp.rx_buffer_bytes);
    let _ = writeln!(s, "pub const TCP_TX_BUFFER_BYTES: usize = {};", tcp.tx_buffer_bytes);
    let _ = writeln!(s, "pub const TCP_HANDSHAKE_TIMEOUT_SECS: u64 = {};", tcp.handshake_timeout.as_secs());
    let _ = writeln!(s, "pub const TCP_IDLE_TIMEOUT_SECS: u64 = {};", tcp.idle_timeout.as_secs());
    let _ = writeln!(s, "pub const ALT_SVC: bool = {};", tcp.alt_svc);
    let _ = writeln!(s, "pub const ALT_SVC_MAX_AGE_SECS: u32 = {};", tcp.alt_svc_max_age_secs);
    let _ = writeln!(s, "pub const NET_INTERRUPTS: &str = {interrupts:?};");
    s
}
