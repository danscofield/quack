//! TCP server: TLS, HTTP/1.1 and HTTP/2 over `quack-net`, with `Alt-Svc`.
#![no_std]
extern crate alloc;
extern crate std;

mod alt_svc;
mod conn;
mod drain;
mod exec;
mod io;
mod listener;
mod rt;
mod server;
mod stats;
mod tls;

use core::time::Duration;

use quack_net::TcpBuffers;

pub use alt_svc::{AltSvcLayer, AltSvcService};
pub use conn::{ConnContext, GuardBody, serve_connection};
pub use drain::TcpDrainHandle;
pub use exec::LocalExec;
pub use io::NetStream;
pub use listener::{AcceptError, Listener};
pub use rt::{TokioIo, TokioTimer};
pub use server::{RunError, TcpServer};
pub use stats::TcpStats;
pub use tls::{
    ALPN_H2, ALPN_HTTP11, AcceptorError, HandshakeError, HttpVersion, accept_tls, build_acceptor,
    select_alpn,
};

/// The `Alt-Svc` advertisement added to TCP responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltSvc {
    /// UDP port of the QUIC server, advertised as `h3=":<quic_port>"`.
    pub quic_port: u16,
    /// Freshness lifetime in seconds, advertised as `ma=<max_age_secs>`.
    pub max_age_secs: u32,
}

/// Configuration of the TCP server on one core.
#[derive(Debug, Clone)]
pub struct TcpServerConfig {
    /// TCP port to listen on.
    pub port: u16,
    /// Most simultaneous connections on this core.
    pub max_connections: usize,
    /// Number of pending handshakes the listener can hold.
    pub backlog: usize,
    /// Per-connection smoltcp buffer sizes.
    pub buffers: TcpBuffers,
    /// Time allowed for the TLS handshake.
    pub handshake_timeout: Duration,
    /// Time a connection may sit without a request before it is closed.
    pub idle_timeout: Duration,
    /// Same value as QUIC's `max_streams_bidi`.
    pub max_concurrent_streams: u32,
    /// Largest accepted request header block (16 KiB by default).
    pub max_header_bytes: usize,
    /// `None` disables the `Alt-Svc` header.
    pub alt_svc: Option<AltSvc>,
}
