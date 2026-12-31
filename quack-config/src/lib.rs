//! Build configuration parsing and validation.
//!
//! [`BuildConfig::parse`] reads the `quack.toml` format. Every missing or invalid value
//! is reported as a [`ConfigError`] that names the offending field, using the dotted
//! TOML path (for example `server.port`, or `module.mount` for entries of `[[module]]`).

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use toml::{Table, Value};

/// Errors produced while loading or validating `quack.toml`.
#[derive(Debug)]
pub enum ConfigError {
    /// A required value is absent.
    Missing { field: &'static str },
    /// A value is present but unusable (wrong type, out of range, malformed).
    Invalid { field: &'static str, reason: String },
    /// The configuration file could not be read.
    Io { path: PathBuf, source: io::Error },
}

impl ConfigError {
    /// The name of the offending field, or the file path for I/O errors.
    #[must_use]
    pub fn field(&self) -> String {
        match self {
            Self::Missing { field } | Self::Invalid { field, .. } => (*field).to_owned(),
            Self::Io { path, .. } => path.display().to_string(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { field } => write!(f, "missing configuration value `{field}`"),
            Self::Invalid { field, reason } => {
                write!(f, "invalid configuration value `{field}`: {reason}")
            }
            Self::Io { path, source } => {
                write!(f, "cannot read configuration `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Listener and connection settings from `[server]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub port: u16,
    pub max_connections: u32,
    pub idle_timeout: Duration,
    /// Whether the HTTP/3 Retry mechanism is enabled. Defaults to `false` when absent.
    pub retry: bool,
}

/// Where TLS credentials come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsSource {
    /// PEM certificate chain and private key files.
    Files { cert: PathBuf, key: PathBuf },
    /// Generate a self-signed certificate at build time.
    DevSelfSigned,
}

/// One `[[module]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSpec {
    pub name: String,
    pub crate_name: String,
    pub mount: String,
}

/// TCP listener settings from the optional `[tcp]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpConfig {
    pub enabled: bool,
    pub port: u16,
    pub max_connections: u32,
    pub backlog: u16,
    pub rx_buffer_bytes: u32,
    pub tx_buffer_bytes: u32,
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub alt_svc: bool,
    pub alt_svc_max_age_secs: u32,
}

/// Whether the kernel may use NIC interrupts (`[net] interrupts`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InterruptsPolicy {
    /// Use interrupts when every prerequisite holds, otherwise poll.
    #[default]
    Auto,
    /// Always poll.
    Off,
}

/// Network settings from the optional `[net]` table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetConfig {
    pub interrupts: InterruptsPolicy,
}

/// Validated build configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildConfig {
    pub server: ServerConfig,
    pub tcp: TcpConfig,
    pub net: NetConfig,
    pub tls: TlsSource,
    pub content_dir: PathBuf,
    pub log_lines_per_second: u32,
    pub modules: Vec<ModuleSpec>,
}

fn invalid(field: &'static str, reason: impl Into<String>) -> ConfigError {
    ConfigError::Invalid { field, reason: reason.into() }
}

fn table<'a>(
    root: &'a Table,
    key: &str,
    field: &'static str,
) -> Result<&'a Table, ConfigError> {
    match root.get(key) {
        None => Err(ConfigError::Missing { field }),
        Some(Value::Table(t)) => Ok(t),
        Some(_) => Err(invalid(field, "expected a table")),
    }
}

fn get<'a>(t: &'a Table, key: &str, field: &'static str) -> Result<&'a Value, ConfigError> {
    t.get(key).ok_or(ConfigError::Missing { field })
}

fn string(t: &Table, key: &str, field: &'static str) -> Result<String, ConfigError> {
    match get(t, key, field)? {
        Value::String(s) if s.is_empty() => Err(invalid(field, "must not be empty")),
        Value::String(s) => Ok(s.clone()),
        _ => Err(invalid(field, "expected a string")),
    }
}

fn uint<T: TryFrom<i64>>(
    t: &Table,
    key: &str,
    field: &'static str,
    min: i64,
) -> Result<T, ConfigError> {
    let Value::Integer(n) = get(t, key, field)? else {
        return Err(invalid(field, "expected an integer"));
    };
    if *n < min {
        return Err(invalid(field, format!("must be at least {min}")));
    }
    T::try_from(*n).map_err(|_| invalid(field, format!("{n} is out of range")))
}

fn boolean(t: &Table, key: &str, field: &'static str) -> Result<Option<bool>, ConfigError> {
    match t.get(key) {
        None => Ok(None),
        Some(Value::Boolean(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid(field, "expected a boolean")),
    }
}

fn parse_server(root: &Table) -> Result<ServerConfig, ConfigError> {
    let t = table(root, "server", "server")?;
    let port: u16 = uint(t, "port", "server.port", 1)?;
    let max_connections: u32 = uint(t, "max_connections", "server.max_connections", 1)?;
    let secs: u64 = uint(t, "idle_timeout_secs", "server.idle_timeout_secs", 1)?;
    let retry = boolean(t, "retry", "server.retry")?.unwrap_or(false);
    Ok(ServerConfig { port, max_connections, idle_timeout: Duration::from_secs(secs), retry })
}

/// Reads an optional integer in `min..=max`, returning `default` when absent.
fn opt_uint(
    t: &Table,
    key: &str,
    field: &'static str,
    range: (i64, i64),
    default: i64,
) -> Result<i64, ConfigError> {
    match t.get(key) {
        None => Ok(default),
        Some(Value::Integer(n)) if (range.0..=range.1).contains(n) => Ok(*n),
        Some(Value::Integer(_)) => {
            Err(invalid(field, format!("must be between {} and {}", range.0, range.1)))
        }
        Some(_) => Err(invalid(field, "expected an integer")),
    }
}

fn parse_tcp(root: &Table, server: &ServerConfig) -> Result<TcpConfig, ConfigError> {
    let empty = Table::new();
    let t = match root.get("tcp") {
        None => &empty,
        Some(Value::Table(t)) => t,
        Some(_) => return Err(invalid("tcp", "expected a table")),
    };
    let enabled = boolean(t, "enabled", "tcp.enabled")?.unwrap_or(false);
    let alt_svc = boolean(t, "alt_svc", "tcp.alt_svc")?.unwrap_or(true);
    let port = opt_uint(t, "port", "tcp.port", (1, 65535), i64::from(server.port))?;
    let max_connections =
        opt_uint(t, "max_connections", "tcp.max_connections", (1, 65535), 1024)?;
    let backlog = opt_uint(t, "backlog", "tcp.backlog", (1, 256), 16)?;
    let rx = opt_uint(t, "rx_buffer_bytes", "tcp.rx_buffer_bytes", (4096, 1_048_576), 65536)?;
    let tx = opt_uint(t, "tx_buffer_bytes", "tcp.tx_buffer_bytes", (4096, 1_048_576), 65536)?;
    let handshake =
        opt_uint(t, "handshake_timeout_secs", "tcp.handshake_timeout_secs", (1, 300), 10)?;
    let idle_default = i64::try_from(server.idle_timeout.as_secs()).unwrap_or(3600).min(3600);
    let idle = opt_uint(t, "idle_timeout_secs", "tcp.idle_timeout_secs", (1, 3600), idle_default)?;
    let max_age = opt_uint(
        t,
        "alt_svc_max_age_secs",
        "tcp.alt_svc_max_age_secs",
        (0, 2_147_483_647),
        86400,
    )?;
    // Every value was range-checked above, so the narrowing conversions cannot fail.
    Ok(TcpConfig {
        enabled,
        port: u16::try_from(port).unwrap_or(u16::MAX),
        max_connections: u32::try_from(max_connections).unwrap_or(u32::MAX),
        backlog: u16::try_from(backlog).unwrap_or(u16::MAX),
        rx_buffer_bytes: u32::try_from(rx).unwrap_or(u32::MAX),
        tx_buffer_bytes: u32::try_from(tx).unwrap_or(u32::MAX),
        handshake_timeout: Duration::from_secs(u64::try_from(handshake).unwrap_or(0)),
        idle_timeout: Duration::from_secs(u64::try_from(idle).unwrap_or(0)),
        alt_svc,
        alt_svc_max_age_secs: u32::try_from(max_age).unwrap_or(u32::MAX),
    })
}

fn parse_net(root: &Table) -> Result<NetConfig, ConfigError> {
    let t = match root.get("net") {
        None => return Ok(NetConfig::default()),
        Some(Value::Table(t)) => t,
        Some(_) => return Err(invalid("net", "expected a table")),
    };
    let interrupts = match t.get("interrupts") {
        None => InterruptsPolicy::Auto,
        Some(Value::String(s)) if s == "auto" => InterruptsPolicy::Auto,
        Some(Value::String(s)) if s == "off" => InterruptsPolicy::Off,
        Some(_) => return Err(invalid("net.interrupts", "expected \"auto\" or \"off\"")),
    };
    Ok(NetConfig { interrupts })
}

fn parse_tls(root: &Table) -> Result<TlsSource, ConfigError> {
    let t = table(root, "tls", "tls")?;
    let dev = boolean(t, "dev_self_signed", "tls.dev_self_signed")?.unwrap_or(false);
    if dev {
        if t.contains_key("cert") {
            return Err(invalid("tls.cert", "conflicts with dev_self_signed = true"));
        }
        if t.contains_key("key") {
            return Err(invalid("tls.key", "conflicts with dev_self_signed = true"));
        }
        return Ok(TlsSource::DevSelfSigned);
    }
    let cert = string(t, "cert", "tls.cert")?;
    let key = string(t, "key", "tls.key")?;
    Ok(TlsSource::Files { cert: cert.into(), key: key.into() })
}

fn parse_modules(root: &Table) -> Result<Vec<ModuleSpec>, ConfigError> {
    let list = match root.get("module") {
        None => return Err(ConfigError::Missing { field: "module" }),
        Some(Value::Array(a)) => a,
        Some(_) => return Err(invalid("module", "expected an array of tables")),
    };
    if list.is_empty() {
        return Err(ConfigError::Missing { field: "module" });
    }
    let mut out: Vec<ModuleSpec> = Vec::with_capacity(list.len());
    for entry in list {
        let Value::Table(t) = entry else {
            return Err(invalid("module", "expected a table"));
        };
        let name = string(t, "name", "module.name")?;
        let crate_name = string(t, "crate", "module.crate")?;
        let mount = string(t, "mount", "module.mount")?;
        if !mount.starts_with('/') {
            return Err(invalid("module.mount", format!("`{mount}` must start with `/`")));
        }
        if out.iter().any(|m| m.name == name) {
            return Err(invalid("module.name", format!("duplicate module name `{name}`")));
        }
        out.push(ModuleSpec { name, crate_name, mount });
    }
    Ok(out)
}

impl BuildConfig {
    /// Parses and validates the text of a `quack.toml`.
    ///
    /// # Errors
    /// Returns [`ConfigError::Missing`] or [`ConfigError::Invalid`] naming the first
    /// offending field. Syntax errors are reported against the field `quack.toml`.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let root = Table::from_str(text).map_err(|e| invalid("quack.toml", e.to_string()))?;
        let server = parse_server(&root)?;
        let tcp = parse_tcp(&root, &server)?;
        let net = parse_net(&root)?;
        let tls = parse_tls(&root)?;
        let content = table(&root, "content", "content")?;
        let content_dir = PathBuf::from(string(content, "dir", "content.dir")?);
        let log = table(&root, "log", "log")?;
        let log_lines_per_second = uint(log, "lines_per_second", "log.lines_per_second", 1)?;
        let modules = parse_modules(&root)?;
        Ok(Self { server, tcp, net, tls, content_dir, log_lines_per_second, modules })
    }

    /// Reads and parses the file at `path`.
    ///
    /// # Errors
    /// Returns [`ConfigError::Io`] if the file cannot be read, otherwise as [`Self::parse`].
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|source| ConfigError::Io { path: path.to_owned(), source })?;
        Self::parse(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
[server]
port = 443
max_connections = 10000
idle_timeout_secs = 30
retry = true
[tls]
cert = "certs/server.pem"
key = "certs/server.key"
[content]
dir = "site/"
[log]
lines_per_second = 200
[[module]]
name = "static"
crate = "quack-static"
mount = "/"
[[module]]
name = "stats"
crate = "quack-stats"
mount = "/_quack"
"#;

    #[test]
    fn parses_design_example() {
        let c = BuildConfig::parse(GOOD).unwrap();
        assert_eq!(c.server.port, 443);
        assert_eq!(c.server.idle_timeout, Duration::from_secs(30));
        assert!(c.server.retry);
        assert_eq!(c.modules.len(), 2);
        assert_eq!(c.modules[1].mount, "/_quack");
        assert!(matches!(c.tls, TlsSource::Files { .. }));
    }

    #[test]
    fn dev_self_signed() {
        let text = GOOD.replace("cert = \"certs/server.pem\"\nkey = \"certs/server.key\"", "dev_self_signed = true");
        assert_eq!(BuildConfig::parse(&text).unwrap().tls, TlsSource::DevSelfSigned);
    }

    fn field_of(text: &str) -> String {
        BuildConfig::parse(text).unwrap_err().field()
    }

    #[test]
    fn missing_values_name_the_field() {
        assert_eq!(field_of(&GOOD.replace("port = 443\n", "")), "server.port");
        assert_eq!(field_of(&GOOD.replace("dir = \"site/\"\n", "")), "content.dir");
        assert_eq!(field_of(&GOOD.replace("key = \"certs/server.key\"\n", "")), "tls.key");
    }

    #[test]
    fn invalid_values_name_the_field() {
        assert_eq!(field_of(&GOOD.replace("port = 443", "port = 70000")), "server.port");
        assert_eq!(field_of(&GOOD.replace("port = 443", "port = \"x\"")), "server.port");
        assert_eq!(field_of(&GOOD.replace("mount = \"/_quack\"", "mount = \"x\"")), "module.mount");
        assert_eq!(field_of(&GOOD.replace("lines_per_second = 200", "lines_per_second = 0")), "log.lines_per_second");
        assert_eq!(field_of("not toml ="), "quack.toml");
    }

    #[test]
    fn absent_tcp_table_uses_defaults() {
        let t = BuildConfig::parse(GOOD).unwrap().tcp;
        assert!(!t.enabled);
        assert_eq!(t.port, 443);
        assert_eq!(t.idle_timeout, Duration::from_secs(30));
        assert_eq!((t.max_connections, t.backlog), (1024, 16));
        assert_eq!((t.rx_buffer_bytes, t.tx_buffer_bytes), (65536, 65536));
        assert_eq!(t.handshake_timeout, Duration::from_secs(10));
        assert!(t.alt_svc);
        assert_eq!(t.alt_svc_max_age_secs, 86400);
    }

    #[test]
    fn tcp_values_parse_and_invalid_ones_name_the_field() {
        let with = |body: &str| format!("{GOOD}\n[tcp]\n{body}\n");
        let t = BuildConfig::parse(&with("enabled = true\nport = 8443\nbacklog = 256")).unwrap().tcp;
        assert!(t.enabled);
        assert_eq!((t.port, t.backlog), (8443, 256));
        for (body, field) in [
            ("enabled = 1", "tcp.enabled"),
            ("port = 0", "tcp.port"),
            ("max_connections = 65536", "tcp.max_connections"),
            ("backlog = 257", "tcp.backlog"),
            ("rx_buffer_bytes = 4095", "tcp.rx_buffer_bytes"),
            ("tx_buffer_bytes = \"x\"", "tcp.tx_buffer_bytes"),
            ("handshake_timeout_secs = 301", "tcp.handshake_timeout_secs"),
            ("idle_timeout_secs = 3601", "tcp.idle_timeout_secs"),
            ("alt_svc = \"yes\"", "tcp.alt_svc"),
            ("alt_svc_max_age_secs = 2147483648", "tcp.alt_svc_max_age_secs"),
        ] {
            assert_eq!(field_of(&with(body)), field, "{body}");
        }
    }

    #[test]
    fn missing_file_is_io_error() {
        let e = BuildConfig::load(Path::new("/nonexistent/quack.toml")).unwrap_err();
        assert!(matches!(e, ConfigError::Io { .. }));
    }
}
