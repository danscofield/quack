use core::fmt;
use core::net::SocketAddrV4;

use tokio::io::{AsyncRead, AsyncWrite};

/// Why `accept` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptError {
    /// The listener is closed and will not yield more connections.
    Closed,
    /// A single pending connection failed; accepting may continue.
    Failed,
}

impl fmt::Display for AcceptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("listener closed"),
            Self::Failed => f.write_str("accept failed"),
        }
    }
}

impl core::error::Error for AcceptError {}

/// What the server needs from a listener: `quack_net::TcpListener` on the target, an
/// in-memory listener of `tokio::io::DuplexStream`s in host tests.
#[allow(
    async_fn_in_trait,
    reason = "the server is single-threaded, so no Send bound is wanted"
)]
pub trait Listener {
    /// The accepted connection type.
    type Stream: AsyncRead + AsyncWrite + Unpin + 'static;

    /// Wait for the next established connection and its peer address.
    async fn accept(&mut self) -> Result<(Self::Stream, SocketAddrV4), AcceptError>;
    /// Turn away a connection the server will not serve (the core is at its limit).
    ///
    /// The default drops the stream. Network listeners override this to send a reset.
    fn refuse(&mut self, stream: Self::Stream) {
        drop(stream);
    }
}
