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
    let (port, max_conn, idle, retry, lps) = if path.is_file() {
        let c = quack_config::BuildConfig::load(path).unwrap_or_else(|e| panic!("{e}"));
        (c.server.port, u64::from(c.server.max_connections), c.server.idle_timeout.as_secs(), c.server.retry, c.log_lines_per_second)
    } else {
        (443, 10_000, 30, true, 200)
    };
    let mut s = String::new();
    let _ = writeln!(s, "pub const PORT: u16 = {port};");
    let _ = writeln!(s, "pub const MAX_CONNECTIONS: usize = {max_conn};");
    let _ = writeln!(s, "pub const IDLE_TIMEOUT_SECS: u64 = {idle};");
    let _ = writeln!(s, "pub const RETRY: bool = {retry};");
    let _ = writeln!(s, "pub const LOG_LINES_PER_SECOND: u32 = {lps};");
    s
}
