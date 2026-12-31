//! Datagram socket abstraction used by the QUIC server, with an implementation over
//! `quack_net::UdpSocket`.
use core::net::{IpAddr, Ipv4Addr, SocketAddr};

use quack_net::{NetDevice, UdpError, UdpSocket};

/// Why a socket operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketError {
    /// The datagram did not fit the receive buffer and was discarded.
    Truncated,
    /// The destination cannot be reached (no route, or not an IPv4 address).
    Unaddressable,
    /// The socket is closed. The server stops when it sees this.
    Closed,
}

impl core::fmt::Display for SocketError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Truncated => "datagram truncated",
            Self::Unaddressable => "destination unaddressable",
            Self::Closed => "socket closed",
        })
    }
}

impl core::error::Error for SocketError {}

/// An async, single-task UDP socket. Futures are not required to be `Send`.
///
/// `recv_from` must be cancel safe: dropping the future before it completes must not lose
/// a datagram.
#[allow(async_fn_in_trait)]
pub trait DatagramSocket {
    /// Wait for a datagram and copy it into `buf`.
    ///
    /// # Errors
    /// [`SocketError::Truncated`] when the datagram exceeded `buf`, [`SocketError::Closed`]
    /// when the socket is gone.
    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), SocketError>;

    /// Send one datagram, waiting while the transmit queue is full.
    ///
    /// # Errors
    /// [`SocketError::Unaddressable`] or [`SocketError::Closed`].
    async fn send_to(&self, buf: &[u8], dst: SocketAddr) -> Result<(), SocketError>;

    /// Optionally deliver validated UDP payloads synchronously while the NIC
    /// owns the slot. A false callback result leaves the packet untouched for
    /// `recv_from`. The callback must not call back into this socket.
    fn install_direct(&self, _handler: impl FnMut(&mut [u8], SocketAddr, SocketAddr) -> bool + 'static) -> bool {
        false
    }

    /// Reserve room for a datagram to `dst`. Return false without calling
    /// `fill` to use `send_to` instead. A zero length cancels the reservation.
    fn try_send_direct(&self, _dst: SocketAddr, _max: usize, _fill: &mut dyn FnMut(&mut [u8]) -> usize) -> bool {
        false
    }

    /// The local IP address packets are received on.
    fn local_ip(&self) -> IpAddr;
}

impl<D: NetDevice> DatagramSocket for UdpSocket<D> {
    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), SocketError> {
        UdpSocket::recv_from(self, buf)
            .await
            .map(|(n, from)| (n, SocketAddr::V4(from)))
            .map_err(map_err)
    }

    async fn send_to(&self, buf: &[u8], dst: SocketAddr) -> Result<(), SocketError> {
        match dst {
            SocketAddr::V4(dst) => UdpSocket::send_to(self, buf, dst).await.map_err(map_err),
            SocketAddr::V6(_) => Err(SocketError::Unaddressable),
        }
    }

    fn install_direct(&self, mut handler: impl FnMut(&mut [u8], SocketAddr, SocketAddr) -> bool + 'static) -> bool {
        UdpSocket::install_direct(self, move |buf, from, to| handler(buf, from.into(), to.into()))
    }

    fn try_send_direct(&self, dst: SocketAddr, max: usize, fill: &mut dyn FnMut(&mut [u8]) -> usize) -> bool {
        let SocketAddr::V4(dst) = dst else { return false };
        UdpSocket::try_send_direct(self, dst, max, fill)
    }

    fn local_ip(&self) -> IpAddr {
        IpAddr::V4(self.local_ipv4().unwrap_or(Ipv4Addr::UNSPECIFIED))
    }
}

const fn map_err(e: UdpError) -> SocketError {
    match e {
        UdpError::Truncated => SocketError::Truncated,
        UdpError::Unaddressable => SocketError::Unaddressable,
        UdpError::Closed => SocketError::Closed,
    }
}
