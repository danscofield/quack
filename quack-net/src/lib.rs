//! smoltcp wrapper and async UDP socket.
//!
//! [`NetStack`] drives a smoltcp `Interface` over any [`NetDevice`]. Received frames are
//! validated and counted before smoltcp sees them, so every frame ends up in exactly one of
//! the `rx_*` counters of [`NetCounters`].
#![cfg_attr(not(test), no_std)]
extern crate alloc;

mod direct;
#[cfg(any(test, feature = "mock"))]
pub mod mem;
#[cfg(any(test, feature = "mock"))]
pub mod link;
mod tcp_io;

pub use tcp_io::{TCP_DEAD_PEER_TIMEOUT, TcpBuffers, TcpError, TcpListener, TcpStream};

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::future::poll_fn;
use core::net::{Ipv4Addr, SocketAddrV4};
use core::task::{Poll, Waker};
use core::time::Duration as CoreDuration;

use smoltcp::iface::{
    Config, Interface, PollIngressSingleResult, PollResult as IfacePollResult, SocketHandle, SocketSet,
};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, tcp, udp};
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    HardwareAddress, Icmpv4Packet, IpAddress, IpCidr, IpEndpoint, IpProtocol, Ipv4Cidr, Ipv4Packet,
    TcpPacket, UdpPacket,
};

pub use smoltcp::time::{Duration, Instant};

/// Length of an Ethernet header, which smoltcp counts as part of the device MTU.
const ETHERNET_HEADER_LEN: usize = 14;
/// Frames pulled from the device per `poll_rx` call.
const RX_BUDGET: usize = 64;
/// DHCP backoff bounds in seconds (Requirement 6.6).
const DHCP_BACKOFF_MIN_SECS: u64 = 1;
const DHCP_BACKOFF_MAX_SECS: u64 = 64;
/// UDP client port, used to accept DHCP replies before an address is configured.
const DHCP_CLIENT_PORT: u16 = 68;
const UDP_PACKETS: usize = 32;
const UDP_BYTES: usize = 64 * 1024;

/// The device has no free transmit descriptors or buffers right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxFull;

/// Object-safe access to a TX slot. Same contract as [`NetDevice::try_send_with`].
pub type Transmit<'a> = dyn FnMut(usize, &mut dyn FnMut(&mut [u8])) -> Result<(), TxFull> + 'a;
/// A borrowed RX frame and the disjoint TX queue for synchronous replies.
/// Return false to stop after this frame, leaving subsequent frames on the device.
pub type Receive<'a> = dyn FnMut(&mut [u8], &mut Transmit<'_>) -> bool + 'a;

/// A layer 2 device the stack runs over.
pub trait NetDevice {
    /// The hardware address of the device.
    fn mac(&self) -> [u8; 6];
    /// The IP MTU, excluding the 14 byte Ethernet header.
    fn mtu(&self) -> usize;
    /// Queue one frame for transmission. The device copies it.
    ///
    /// # Errors
    /// Returns [`TxFull`] when the frame cannot be queued yet.
    fn try_send(&mut self, frame: &[u8]) -> Result<(), TxFull> {
        self.try_send_with(frame.len(), &mut |out| out.copy_from_slice(frame))
    }
    /// Call `fill` exactly once with a reserved frame, then submit it. The caller
    /// must initialize all `len` bytes; the storage may contain a previous packet.
    ///
    /// # Errors
    /// Returns [`TxFull`] without calling `fill` if no slot is available.
    fn try_send_with(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<(), TxFull> {
        self.try_send_variable(len, &mut |out| {
            fill(out);
            len
        })
    }
    /// Reserve `max_len` bytes and submit only the prefix returned by `fill`.
    /// Returning zero or more than `max_len` cancels the reservation. `Ok`
    /// means `fill` ran exactly once, including when it cancelled.
    ///
    /// # Errors
    /// Returns [`TxFull`] without calling `fill` if unavailable.
    fn try_send_variable(
        &mut self,
        max_len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> usize,
    ) -> Result<(), TxFull>;
    /// Process up to `budget` completions. The frame is valid until `sink` returns.
    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize;
    /// Receive without sending immediate replies.
    fn poll_rx(&mut self, budget: usize, sink: &mut dyn FnMut(&[u8])) -> usize {
        self.poll_rx_with_tx(budget, &mut |frame, _| {
            sink(frame);
            true
        })
    }
    /// Whether the device raises an interrupt when frames arrive. False by default.
    fn irq_capable(&self) -> bool {
        false
    }
    /// Unmask the device's receive interrupt so the next frame raises it. No-op by default.
    fn arm_irq(&mut self) {}
}

/// Delay before DHCP retry number `attempt` (zero based): 1 s doubling up to 64 s.
#[must_use]
pub fn dhcp_backoff(attempt: u32) -> CoreDuration {
    let secs = if attempt >= 6 {
        DHCP_BACKOFF_MAX_SECS
    } else {
        (DHCP_BACKOFF_MIN_SECS << attempt).min(DHCP_BACKOFF_MAX_SECS)
    };
    CoreDuration::from_secs(secs)
}

/// Frame and drop counters. Every received frame increments `rx_frames` and exactly one of
/// `rx_accepted`, `rx_filtered`, and the `rx_dropped_*` counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetCounters {
    /// Frames pulled from the device.
    pub rx_frames: u64,
    /// Frames handed to smoltcp or the direct UDP receiver.
    pub rx_accepted: u64,
    /// Valid frames not addressed to this stack (MAC, IP, or protocol filtering).
    pub rx_filtered: u64,
    /// Frames with an invalid checksum or a malformed header.
    pub rx_dropped_net: u64,
    /// IPv4 datagrams larger than the MTU.
    pub rx_dropped_oversize: u64,
    /// IPv4 fragments, which are not reassembled.
    pub rx_dropped_fragment: u64,
    /// IPv4 TCP segments with an invalid checksum.
    pub rx_dropped_tcp: u64,
    /// Frames sent to the device.
    pub tx_frames: u64,
    /// Times the device reported [`TxFull`] and the frame was held back.
    pub tx_stalled: u64,
    /// UDP datagrams consumed directly in an RX slot (subset of `rx_accepted`).
    pub udp_rx_direct: u64,
    /// UDP datagrams generated directly in a TX slot (subset of `tx_frames`).
    pub udp_tx_direct: u64,
    /// UDP payload bytes consumed directly in an RX slot. The stack copies none of them.
    pub udp_rx_direct_bytes: u64,
    /// UDP payload bytes generated directly in a TX slot. The stack copies none of them.
    pub udp_tx_direct_bytes: u64,
    /// UDP payload bytes received through a smoltcp socket. Each is copied twice: from the
    /// frame into the socket buffer, then into the caller's buffer.
    pub udp_rx_buffered_bytes: u64,
    /// UDP payload bytes sent through a smoltcp socket. Each is copied twice: from the caller's
    /// buffer into the socket buffer, then into the frame.
    pub udp_tx_buffered_bytes: u64,
}

/// UDP payload length of an accepted IPv4 UDP frame, from the UDP length field (frames may
/// carry Ethernet padding). Zero when the header does not fit.
fn udp_payload_len(frame: &[u8]) -> u64 {
    let ihl = frame.get(14).map_or(0, |b| usize::from(b & 0xf) * 4);
    let at = 14 + ihl + 4;
    frame
        .get(at..at + 2)
        .map_or(0, |b| u64::from(u16::from_be_bytes([b[0], b[1]]).saturating_sub(8)))
}

impl NetCounters {
    /// Frames discarded for any reason.
    #[must_use]
    pub fn rx_dropped(&self) -> u64 {
        self.rx_dropped_net
            + self.rx_dropped_oversize
            + self.rx_dropped_fragment
            + self.rx_dropped_tcp
    }
}

/// Address configuration obtained from DHCP (or set statically).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Cidr,
    pub router: Option<Ipv4Addr>,
    pub dns_servers: Vec<Ipv4Addr>,
}

/// Result of [`NetStack::poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollResult {
    /// When `poll` should run again if nothing arrives sooner.
    pub next_deadline: Option<Instant>,
    /// Socket state may have changed, so sockets should be checked.
    pub sockets_changed: bool,
    /// The interface address was replaced or removed; the QUIC server must drain.
    pub address_changed: bool,
}

/// Handle to a UDP socket owned by a [`NetStack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpSocketHandle(SocketHandle);

/// Errors from [`NetStack::udp_bind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindError {
    /// Port zero or otherwise unusable.
    Invalid,
    /// Another socket already owns the port.
    InUse,
}

/// Errors from [`NetStack::udp_recv_from`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecvError {
    /// No datagram is queued.
    Empty,
    /// The datagram did not fit the buffer.
    Truncated,
    /// The handle does not refer to a UDP socket.
    BadHandle,
}

/// Errors from [`NetStack::udp_send_to`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The socket send queue is full; retry after the next poll.
    BufferFull,
    /// No route or source address for the destination.
    Unaddressable,
    /// The handle does not refer to a UDP socket.
    BadHandle,
}

type LogSink = Box<dyn FnMut(&str)>;
/// Borrows each accepted ARP reply (see [`NetStack::set_arp_reply_tap`]).
type ArpTap = Box<dyn FnMut(&[u8])>;
/// Wakers of the tasks waiting on one socket.
#[derive(Debug, Default)]
struct Waiter {
    rx: Option<Waker>,
    tx: Option<Waker>,
    /// A task blocked in `TcpListener::accept`, registered on every pool socket.
    accept: Option<Waker>,
}

/// IPv4/UDP/ICMP/ARP/DHCP network stack over a [`NetDevice`].
pub struct NetStack<D: NetDevice> {
    device: D,
    iface: Interface,
    sockets: SocketSet<'static>,
    dhcp: Option<SocketHandle>,
    direct: Option<direct::Direct>,
    forwarded_arp: VecDeque<Arc<[u8]>>,
    pending_tx: Vec<u8>,
    counters: NetCounters,
    lease: Option<Lease>,
    dhcp_attempt: u32,
    dhcp_deadline: Instant,
    waiters: Vec<(SocketHandle, Waiter)>,
    /// TCP sockets whose owner is gone, kept until smoltcp reports them `Closed`.
    orphans: Vec<SocketHandle>,
    log: Option<LogSink>,
    arp_tap: Option<ArpTap>,
    mac: EthernetAddress,
    mtu: usize,
}

impl<D: NetDevice> core::fmt::Debug for NetStack<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NetStack")
            .field("counters", &self.counters)
            .field("lease", &self.lease)
            .field("dhcp_attempt", &self.dhcp_attempt)
            .finish_non_exhaustive()
    }
}

impl<D: NetDevice> NetStack<D> {
    /// Create the stack and start DHCP. Call once the link is ready.
    ///
    /// `random_seed` seeds smoltcp's TCP initial sequence numbers and ephemeral ports. Take it
    /// from the kernel entropy source, with a different value per core.
    pub fn new(mut device: D, now: Instant, random_seed: u64) -> Self {
        let mac = EthernetAddress(device.mac());
        let mtu = device.mtu();
        let mut pending_tx = Vec::new();
        let mut counters = NetCounters::default();
        let iface = {
            let mut phy = Phy {
                rx: None,
                tx: &mut |len, fill| device.try_send_with(len, fill),
                pending: &mut pending_tx,
                counters: &mut counters,
                mtu,
            };
            let mut config = Config::new(HardwareAddress::Ethernet(mac));
            config.random_seed = random_seed;
            Interface::new(config, &mut phy, now)
        };
        let mut sockets = SocketSet::new(Vec::new());
        let mut dhcp = dhcpv4::Socket::new();
        // The wrapper owns the retry schedule, so smoltcp's own discover resend stays out of
        // the way.
        let mut retry = dhcp.get_retry_config();
        retry.discover_timeout = Duration::from_secs(DHCP_BACKOFF_MAX_SECS);
        dhcp.set_retry_config(retry);
        let dhcp = sockets.add(dhcp);
        Self {
            device,
            iface,
            sockets,
            dhcp: Some(dhcp),
            direct: None,
            forwarded_arp: VecDeque::new(),
            pending_tx,
            counters,
            lease: None,
            dhcp_attempt: 0,
            dhcp_deadline: now + Duration::from(dhcp_backoff(0)),
            waiters: Vec::new(),
            orphans: Vec::new(),
            log: None,
            arp_tap: None,
            mac,
            mtu,
        }
    }

    /// Set where DHCP failures and lease changes are written (the Console).
    pub fn set_log(&mut self, sink: impl FnMut(&str) + 'static) {
        self.log = Some(Box::new(sink));
    }

    /// Borrow every ARP reply this stack accepts from its device.
    ///
    /// With one stack per receive queue, the device delivers an ARP reply (which has no IP
    /// header to hash for RSS) to one queue only, so only that stack would learn the
    /// neighbor. Make one owned copy and forward it with [`Self::inject_shared_arp`].
    pub fn set_arp_reply_tap(&mut self, tap: impl FnMut(&[u8]) + 'static) {
        self.arp_tap = Some(Box::new(tap));
    }

    /// Feed an ARP reply received by another stack on the same interface, so this stack
    /// learns the neighbor too. Frames that are not ARP replies for our address are ignored.
    /// Returns whether the frame was queued.
    pub fn inject_arp(&mut self, frame: &[u8]) -> bool {
        if !self.accept_arp(frame) {
            return false;
        }
        self.forwarded_arp.push_back(Arc::from(frame));
        true
    }

    /// Queue the same immutable forwarded reply on multiple cores without
    /// duplicating the bytes on each core.
    pub fn inject_shared_arp(&mut self, frame: Arc<[u8]>) -> bool {
        if !self.accept_arp(&frame) {
            return false;
        }
        self.forwarded_arp.push_back(frame);
        true
    }

    fn accept_arp(&self, frame: &[u8]) -> bool {
        is_arp_reply(frame)
            && matches!(classify(frame, self.mac, self.cidr(), self.mtu), Verdict::Accept)
    }

    /// Configure a static address and stop DHCP.
    pub fn set_static_ipv4(&mut self, address: Ipv4Cidr, router: Option<Ipv4Addr>) {
        if let Some(h) = self.dhcp.take() {
            self.sockets.remove(h);
        }
        self.install_address(address, router);
        self.lease = Some(Lease {
            address,
            router,
            dns_servers: Vec::new(),
        });
    }

    /// The device, for inspection.
    pub fn device(&self) -> &D {
        &self.device
    }

    /// The device, mutably.
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    /// The counters.
    pub fn counters(&self) -> NetCounters {
        self.counters
    }

    /// The current lease, if any.
    pub fn lease(&self) -> Option<&Lease> {
        self.lease.as_ref()
    }

    /// The hardware address.
    pub fn mac(&self) -> [u8; 6] {
        self.mac.0
    }

    /// The configured IPv4 address.
    pub fn ipv4_addr(&self) -> Option<Ipv4Addr> {
        self.iface.ipv4_addr()
    }

    /// Number of DHCP attempts that have timed out since the last lease.
    pub fn dhcp_failures(&self) -> u32 {
        self.dhcp_attempt
    }

    /// Bind a UDP socket to `port` on all addresses.
    ///
    /// # Errors
    /// [`BindError::Invalid`] for port zero, [`BindError::InUse`] if the port is bound.
    pub fn udp_bind(&mut self, port: u16) -> Result<UdpSocketHandle, BindError> {
        if port == 0 {
            return Err(BindError::Invalid);
        }
        let in_use = self.sockets.iter().any(
            |(_, s)| matches!(s, smoltcp::socket::Socket::Udp(u) if u.endpoint().port == port),
        );
        if in_use {
            return Err(BindError::InUse);
        }
        let buffer = || {
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; UDP_PACKETS],
                vec![0; UDP_BYTES],
            )
        };
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket.bind(port).map_err(|_| BindError::Invalid)?;
        Ok(UdpSocketHandle(self.sockets.add(socket)))
    }

    /// Close and remove a UDP socket. A handle that is already closed is ignored.
    pub fn udp_close(&mut self, handle: UdpSocketHandle) {
        if self.direct.as_ref().is_some_and(|d| d.handle == handle) {
            self.direct = None;
        }
        if self.udp_mut(handle).is_some() {
            self.sockets.remove(handle.0);
        }
        // Tasks still waiting on the socket are woken so they see it closed.
        if let Some(i) = self.waiters.iter().position(|(h, _)| *h == handle.0) {
            let (_, w) = self.waiters.swap_remove(i);
            w.rx.into_iter().chain(w.tx).for_each(Waker::wake);
        }
    }

    fn udp_mut(&mut self, handle: UdpSocketHandle) -> Option<&mut udp::Socket<'static>> {
        self.sockets
            .iter_mut()
            .find(|(h, _)| *h == handle.0)
            .and_then(|(_, s)| <udp::Socket as smoltcp::socket::AnySocket>::downcast_mut(s))
    }

    /// Take the next datagram queued for the socket.
    ///
    /// # Errors
    /// See [`RecvError`].
    pub fn udp_recv_from(
        &mut self,
        handle: UdpSocketHandle,
        buf: &mut [u8],
    ) -> Result<(usize, SocketAddrV4), RecvError> {
        let socket = self.udp_mut(handle).ok_or(RecvError::BadHandle)?;
        let got = socket.recv_slice(buf);
        if let Ok((n, _)) = &got {
            self.counters.udp_rx_buffered_bytes += *n as u64;
        }
        match got {
            Ok((n, meta)) => match meta.endpoint.addr {
                IpAddress::Ipv4(a) => Ok((n, SocketAddrV4::new(a, meta.endpoint.port))),
            },
            Err(udp::RecvError::Exhausted) => Err(RecvError::Empty),
            Err(udp::RecvError::Truncated) => Err(RecvError::Truncated),
        }
    }

    /// Queue a datagram. It leaves on the next [`poll`](Self::poll).
    ///
    /// # Errors
    /// See [`SendError`].
    pub fn udp_send_to(
        &mut self,
        handle: UdpSocketHandle,
        buf: &[u8],
        dst: SocketAddrV4,
    ) -> Result<(), SendError> {
        let socket = self.udp_mut(handle).ok_or(SendError::BadHandle)?;
        let endpoint = IpEndpoint::new(IpAddress::Ipv4(*dst.ip()), dst.port());
        socket.send_slice(buf, endpoint).map_err(|e| match e {
            udp::SendError::BufferFull => SendError::BufferFull,
            udp::SendError::Unaddressable => SendError::Unaddressable,
        })?;
        self.counters.udp_tx_buffered_bytes += buf.len() as u64;
        Ok(())
    }

    /// Whether a frame is held back because the device reported [`TxFull`].
    pub fn tx_blocked(&self) -> bool {
        !self.pending_tx.is_empty()
    }

    /// Run the stack: receive frames, process sockets, transmit, and advance DHCP.
    pub fn poll(&mut self, now: Instant) -> PollResult {
        if let Some(d) = &mut self.direct {
            d.now = now;
        }
        let mut result = PollResult {
            next_deadline: None,
            sockets_changed: false,
            address_changed: false,
        };
        self.dhcp_retry_step(now);
        loop {
            if self.tx_blocked() {
                if self.device.try_send(&self.pending_tx).is_err() {
                    break;
                }
                self.pending_tx.clear();
                self.counters.tx_frames += 1;
            }
            self.iface.poll_maintenance(now);
            let direct_before = self.counters.udp_rx_direct;
            let pulled = self.pull_rx(now, &mut result);
            let mut phy = Phy {
                rx: None,
                tx: &mut |len, fill| self.device.try_send_with(len, fill),
                pending: &mut self.pending_tx,
                counters: &mut self.counters,
                mtu: self.mtu,
            };
            while phy.pending.is_empty()
                && self.iface.poll_egress(now, &mut phy, &mut self.sockets)
                    == IfacePollResult::SocketStateChanged
            {
                result.sockets_changed = true;
            }
            if self.process_dhcp_events(now) {
                result.address_changed = true;
            }
            // Let the woken transport service its batch before pulling more.
            // Otherwise sustained traffic can starve it and fill the UDP queue.
            if self.counters.udp_rx_direct != direct_before {
                result.sockets_changed = true;
                break;
            }
            if pulled == 0 {
                break;
            }
        }
        let iface_at = self.iface.poll_at(now, &self.sockets);
        let dhcp_at = (self.dhcp.is_some() && self.lease.is_none()).then_some(self.dhcp_deadline);
        result.next_deadline = match (iface_at, dhcp_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.reap_orphans();
        self.wake_ready();
        result
    }

    fn waiter(&mut self, handle: UdpSocketHandle) -> &mut Waiter {
        self.waiter_for(handle.0)
    }

    fn waiter_for(&mut self, handle: SocketHandle) -> &mut Waiter {
        let i = self
            .waiters
            .iter()
            .position(|(h, _)| *h == handle)
            .unwrap_or_else(|| {
                self.waiters.push((handle, Waiter::default()));
                self.waiters.len() - 1
            });
        &mut self.waiters[i].1
    }

    /// Forget the waiters of a socket that is going away.
    fn drop_waiter(&mut self, handle: SocketHandle) {
        self.waiters.retain(|(h, _)| *h != handle);
    }

    /// Remove orphaned TCP sockets that are `Closed` and have sent their final reset (smoltcp
    /// clears the remote endpoint once the connection is forgotten).
    fn reap_orphans(&mut self) {
        let sockets = &mut self.sockets;
        self.orphans.retain(|&handle| {
            let done = sockets
                .iter()
                .find(|(h, _)| *h == handle)
                .is_none_or(|(_, s)| match s {
                    smoltcp::socket::Socket::Tcp(t) => {
                        t.state() == tcp::State::Closed && t.remote_endpoint().is_none()
                    }
                    _ => true,
                });
            if done {
                // A handle that is already gone is skipped by the `find` above.
                if sockets.iter().any(|(h, _)| h == handle) {
                    sockets.remove(handle);
                }
            }
            !done
        });
    }

    /// Wake tasks whose socket can now receive or send. Called at the end of every
    /// [`poll`](Self::poll), which is also where descriptors freed by Tx completions are
    /// reused, so a sender blocked on a full device resumes here.
    ///
    /// TCP streams wake the reader on `can_recv() || !may_recv()` and the writer on
    /// `can_send() || !may_send()`. A pool socket of a listener wakes the acceptor once it
    /// leaves `Listen` and `SynReceived` (established, or failed).
    fn wake_ready(&mut self) {
        for (handle, waiter) in &mut self.waiters {
            let Some((_, socket)) = self.sockets.iter_mut().find(|(h, _)| h == handle) else {
                continue;
            };
            let (rx_ready, tx_ready, accept_ready) = match socket {
                smoltcp::socket::Socket::Udp(s) => (s.can_recv(), s.can_send(), false),
                smoltcp::socket::Socket::Tcp(s) => (
                    s.can_recv() || !s.may_recv(),
                    s.can_send() || !s.may_send(),
                    !matches!(s.state(), tcp::State::Listen | tcp::State::SynReceived),
                ),
                smoltcp::socket::Socket::Dhcpv4(_) => continue,
            };
            for (ready, slot) in [
                (rx_ready, &mut waiter.rx),
                (tx_ready, &mut waiter.tx),
                (accept_ready, &mut waiter.accept),
            ] {
                if ready && let Some(w) = slot.take() {
                    w.wake();
                }
            }
        }
        // Entries without a waiting task are recreated on demand.
        self.waiters
            .retain(|(_, w)| w.rx.is_some() || w.tx.is_some() || w.accept.is_some());
    }

    fn pull_rx(&mut self, now: Instant, result: &mut PollResult) -> usize {
        let cidr = self.cidr();
        let (mac, mtu) = (self.mac, self.mtu);
        let (iface, sockets) = (&mut self.iface, &mut self.sockets);
        let (counters, pending) = (&mut self.counters, &mut self.pending_tx);
        let mut ingress = |frame: &[u8], tx: &mut Transmit<'_>, counters: &mut NetCounters| {
            let mut phy = Phy { rx: Some(frame), tx, pending, counters, mtu };
            result.sockets_changed |= iface.poll_ingress_single(now, &mut phy, sockets)
                == PollIngressSingleResult::SocketStateChanged;
            pending.is_empty()
        };
        // Forwarded replies were already classified by inject_arp. They are
        // the only frames that need to outlive a device callback.
        let direct = &mut self.direct;
        while let Some(frame) = self.forwarded_arp.pop_front() {
            if let (Some(d), Some(c)) = (direct.as_mut(), cidr) {
                d.learn_arp(&frame, c);
            }
            if !ingress(&frame, &mut |len, fill| self.device.try_send_with(len, fill), counters) {
                return 0;
            }
        }
        let tap = &mut self.arp_tap;
        self.device.poll_rx_with_tx(RX_BUDGET, &mut |frame, tx| {
            counters.rx_frames += 1;
            match classify(frame, mac, cidr, mtu) {
                Verdict::Accept => {
                    counters.rx_accepted += 1;
                    if let (Some(d), Some(c)) = (direct.as_mut(), cidr)
                        && d.receive(frame, mac, c)
                    {
                        counters.udp_rx_direct += 1;
                        counters.udp_rx_direct_bytes += udp_payload_len(frame);
                        return true;
                    }
                    if let Some(tap) = tap.as_mut()
                        && is_arp_reply(frame)
                    {
                        tap(frame);
                    }
                    return ingress(frame, tx, counters);
                }
                Verdict::Filtered => counters.rx_filtered += 1,
                Verdict::Malformed => counters.rx_dropped_net += 1,
                Verdict::Oversize => counters.rx_dropped_oversize += 1,
                Verdict::Fragment => counters.rx_dropped_fragment += 1,
                Verdict::TcpChecksum => counters.rx_dropped_tcp += 1,
            }
            true
        })
    }

    fn cidr(&self) -> Option<Ipv4Cidr> {
        self.iface.ip_addrs().first().map(|c| match c {
            IpCidr::Ipv4(c) => *c,
        })
    }

    fn emit(&mut self, msg: &str) {
        if let Some(log) = self.log.as_mut() {
            log(msg);
        }
    }

    /// Restart discovery with a longer delay when no lease arrived in time.
    fn dhcp_retry_step(&mut self, now: Instant) {
        let Some(handle) = self.dhcp else { return };
        if self.lease.is_some() || now < self.dhcp_deadline {
            return;
        }
        let waited = dhcp_backoff(self.dhcp_attempt);
        self.dhcp_attempt = self.dhcp_attempt.saturating_add(1);
        let next = dhcp_backoff(self.dhcp_attempt);
        self.dhcp_deadline = now + Duration::from(next);
        self.sockets.get_mut::<dhcpv4::Socket>(handle).reset();
        let msg = format!(
            "net: dhcp: no lease after {}s (failure {}), retrying in {}s",
            waited.as_secs(),
            self.dhcp_attempt,
            next.as_secs()
        );
        self.emit(&msg);
    }

    #[allow(clippy::redundant_closure_for_method_calls)] // `heapless::Vec::clear` is not nameable
    /// Apply DHCP events. Returns true if the interface address was replaced or removed.
    fn process_dhcp_events(&mut self, now: Instant) -> bool {
        enum Event {
            Configured(Lease),
            Deconfigured,
        }
        let Some(handle) = self.dhcp else {
            return false;
        };
        let event = self
            .sockets
            .get_mut::<dhcpv4::Socket>(handle)
            .poll()
            .map(|e| match e {
                dhcpv4::Event::Configured(c) => Event::Configured(Lease {
                    address: c.address,
                    router: c.router,
                    dns_servers: c.dns_servers.iter().copied().collect(),
                }),
                dhcpv4::Event::Deconfigured => Event::Deconfigured,
            });
        match event {
            None => false,
            Some(Event::Configured(lease)) => {
                let previous = self.lease.as_ref().map(|l| l.address);
                // A renewal keeps the same address and leaves interface and sockets untouched.
                let changed = previous != Some(lease.address);
                if changed {
                    self.install_address(lease.address, lease.router);
                } else {
                    self.install_route(lease.router);
                }
                self.dhcp_attempt = 0;
                let msg = format!(
                    "net: dhcp: lease {} router {:?}",
                    lease.address, lease.router
                );
                self.lease = Some(lease);
                self.emit(&msg);
                changed && previous.is_some()
            }
            // smoltcp reports an initial `Deconfigured` before any lease; there is nothing to undo.
            Some(Event::Deconfigured) if self.lease.is_none() => false,
            Some(Event::Deconfigured) => {
                let had = self.lease.take().is_some();
                if let Some(d) = &mut self.direct {
                    d.clear_neighbors();
                }
                self.iface.update_ip_addrs(|addrs| addrs.clear());
                self.iface.routes_mut().remove_default_ipv4_route();
                self.dhcp_attempt = 0;
                self.dhcp_deadline = now + Duration::from(dhcp_backoff(0));
                self.emit("net: dhcp: lease lost");
                had
            }
        }
    }

    fn install_address(&mut self, address: Ipv4Cidr, router: Option<Ipv4Addr>) {
        if let Some(d) = &mut self.direct {
            d.clear_neighbors();
        }
        self.iface.update_ip_addrs(|addrs| {
            addrs.clear();
            // Capacity is at least one, so the push cannot fail on an empty list.
            let _ = addrs.push(IpCidr::Ipv4(address));
        });
        self.install_route(router);
    }

    fn install_route(&mut self, router: Option<Ipv4Addr>) {
        let table = self.iface.routes_mut();
        match router {
            Some(r) => {
                // A full table only loses the default route, which is reported by the lease.
                let _ = table.add_default_ipv4_route(r);
            }
            None => {
                table.remove_default_ipv4_route();
            }
        }
    }
}

/// Errors from [`UdpSocket`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpError {
    /// The datagram did not fit the receive buffer and was discarded.
    Truncated,
    /// No route or source address for the destination.
    Unaddressable,
    /// The socket was closed.
    Closed,
}
/// A stack shared between the executor loop that polls it and the sockets that use it.
/// The unikernel runs on one core, so `Rc<RefCell<..>>` is enough.
pub type SharedStack<D> = Rc<RefCell<NetStack<D>>>;
/// Async UDP socket over a [`SharedStack`]. The socket is closed when dropped.
///
/// Tasks sleep until the executor calls [`NetStack::poll`], which wakes them when data
/// arrives or send space frees up. Nothing is dropped silently: a datagram that cannot be
/// queued makes `send_to` wait.
pub struct UdpSocket<D: NetDevice> {
    stack: SharedStack<D>,
    handle: UdpSocketHandle,
}
impl<D: NetDevice> core::fmt::Debug for UdpSocket<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UdpSocket")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}
impl<D: NetDevice> UdpSocket<D> {
    /// Bind a socket to `port` on `stack`.
    ///
    /// # Errors
    /// See [`BindError`].
    pub fn bind(stack: &SharedStack<D>, port: u16) -> Result<Self, BindError> {
        let handle = stack.borrow_mut().udp_bind(port)?;
        Ok(Self {
            stack: Rc::clone(stack),
            handle,
        })
    }
    /// The underlying handle.
    #[must_use]
    pub fn handle(&self) -> UdpSocketHandle {
        self.handle
    }
    /// The interface's current IPv4 address, if one is configured.
    #[must_use]
    pub fn local_ipv4(&self) -> Option<Ipv4Addr> {
        self.stack.borrow().ipv4_addr()
    }

    /// Wait for a datagram and copy it into `buf`.
    ///
    /// # Errors
    /// [`UdpError::Truncated`] if it did not fit, [`UdpError::Closed`] if the socket is gone.
    pub async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddrV4), UdpError> {
        poll_fn(|cx| {
            let mut stack = self.stack.borrow_mut();
            match stack.udp_recv_from(self.handle, buf) {
                Ok(r) => Poll::Ready(Ok(r)),
                Err(RecvError::Truncated) => Poll::Ready(Err(UdpError::Truncated)),
                Err(RecvError::BadHandle) => Poll::Ready(Err(UdpError::Closed)),
                Err(RecvError::Empty) => {
                    stack.waiter(self.handle).rx = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
    /// Queue a datagram for `dst`, waiting while the send queue is full. The queue drains as
    /// [`NetStack::poll`] hands frames to the device, which in turn waits on `TxFull` until
    /// Tx completions free descriptors.
    ///
    /// # Errors
    /// [`UdpError::Unaddressable`] or [`UdpError::Closed`].
    pub async fn send_to(&self, buf: &[u8], dst: SocketAddrV4) -> Result<(), UdpError> {
        poll_fn(|cx| {
            let mut stack = self.stack.borrow_mut();
            match stack.udp_send_to(self.handle, buf, dst) {
                Ok(()) => Poll::Ready(Ok(())),
                Err(SendError::Unaddressable) => Poll::Ready(Err(UdpError::Unaddressable)),
                Err(SendError::BadHandle) => Poll::Ready(Err(UdpError::Closed)),
                Err(SendError::BufferFull) => {
                    stack.waiter(self.handle).tx = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}
impl<D: NetDevice> Drop for UdpSocket<D> {
    fn drop(&mut self) {
        if let Ok(mut stack) = self.stack.try_borrow_mut() {
            stack.udp_close(self.handle);
        }
    }
}
enum Verdict {
    Accept,
    Filtered,
    Malformed,
    Oversize,
    Fragment,
    TcpChecksum,
}

/// Whether `frame` is an Ethernet/IPv4 ARP reply.
fn is_arp_reply(frame: &[u8]) -> bool {
    EthernetFrame::new_checked(frame).is_ok_and(|eth| {
        eth.ethertype() == EthernetProtocol::Arp
            && ArpPacket::new_checked(eth.payload())
                .ok()
                .and_then(|p| ArpRepr::parse(&p).ok())
                .is_some_and(|r| {
                    matches!(
                        r,
                        ArpRepr::EthernetIpv4 {
                            operation: ArpOperation::Reply,
                            ..
                        }
                    )
                })
    })
}

/// Decide what to do with a received frame before smoltcp sees it.
fn classify(frame: &[u8], mac: EthernetAddress, cidr: Option<Ipv4Cidr>, mtu: usize) -> Verdict {
    let Ok(eth) = EthernetFrame::new_checked(frame) else {
        return Verdict::Malformed;
    };
    let dst = eth.dst_addr();
    if !(dst == mac || dst.is_broadcast() || dst.is_multicast()) {
        return Verdict::Filtered;
    }
    match eth.ethertype() {
        EthernetProtocol::Arp => {
            let Ok(packet) = ArpPacket::new_checked(eth.payload()) else {
                return Verdict::Malformed;
            };
            let Ok(ArpRepr::EthernetIpv4 {
                target_protocol_addr,
                ..
            }) = ArpRepr::parse(&packet)
            else {
                return Verdict::Malformed;
            };
            match cidr {
                Some(c) if c.address() == target_protocol_addr => Verdict::Accept,
                _ => Verdict::Filtered,
            }
        }
        EthernetProtocol::Ipv4 => classify_ipv4(eth.payload(), cidr, mtu),
        _ => Verdict::Filtered,
    }
}

fn classify_ipv4(bytes: &[u8], cidr: Option<Ipv4Cidr>, mtu: usize) -> Verdict {
    let Ok(ip) = Ipv4Packet::new_checked(bytes) else {
        return Verdict::Malformed;
    };
    if ip.version() != 4 || !ip.verify_checksum() {
        return Verdict::Malformed;
    }
    if usize::from(ip.total_len()) > mtu {
        return Verdict::Oversize;
    }
    if ip.more_frags() || ip.frag_offset() != 0 {
        return Verdict::Fragment;
    }
    let (src, dst) = (ip.src_addr(), ip.dst_addr());
    let payload = ip.payload();
    let protocol = ip.next_header();
    // Transport checksums are verified here so a bad datagram is counted as dropped.
    let addresses = (IpAddress::Ipv4(src), IpAddress::Ipv4(dst));
    let udp_port = if protocol == IpProtocol::Udp {
        let Ok(udp) = UdpPacket::new_checked(payload) else {
            return Verdict::Malformed;
        };
        if !udp.verify_checksum(&addresses.0, &addresses.1) {
            return Verdict::Malformed;
        }
        Some(udp.dst_port())
    } else {
        None
    };
    if protocol == IpProtocol::Tcp {
        let Ok(tcp) = TcpPacket::new_checked(payload) else {
            return Verdict::Malformed;
        };
        if !tcp.verify_checksum(&addresses.0, &addresses.1) {
            return Verdict::TcpChecksum;
        }
    }
    if protocol == IpProtocol::Icmp {
        let Ok(icmp) = Icmpv4Packet::new_checked(payload) else {
            return Verdict::Malformed;
        };
        if !icmp.verify_checksum() {
            return Verdict::Malformed;
        }
    }
    let for_us = match cidr {
        Some(c) => dst == c.address() || Some(dst) == c.broadcast() || dst.is_broadcast(),
        // Before a lease only DHCP replies are of interest.
        None => udp_port == Some(DHCP_CLIENT_PORT),
    };
    if for_us {
        Verdict::Accept
    } else {
        Verdict::Filtered
    }
}

/// One borrowed frame for ingress, or none for egress. No RX token can
/// escape the callback which owns the completed device buffer.
struct Phy<'a, 'tx> {
    rx: Option<&'a [u8]>,
    tx: &'a mut Transmit<'tx>,
    pending: &'a mut Vec<u8>,
    counters: &'a mut NetCounters,
    mtu: usize,
}

struct RxTok<'a>(&'a [u8]);

impl phy::RxToken for RxTok<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

struct TxTok<'a, 'tx> {
    tx: &'a mut Transmit<'tx>,
    pending: &'a mut Vec<u8>,
    counters: &'a mut NetCounters,
}

impl phy::TxToken for TxTok<'_, '_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        // smoltcp requires the FnOnce result even when the ring is full.
        // Keep one reusable overflow frame only for this backpressure case.
        let mut build = Some(f);
        let mut result = None;
        let sent = (self.tx)(len, &mut |buf| {
            // Some control headers (e.g. ICMP destination unreachable) leave
            // reserved bytes untouched. Never transmit a previous slot's data.
            // Ethernet + IPv4 (no options on TX) + largest TCP header.
            let header = buf.len().min(ETHERNET_HEADER_LEN + 20 + 60);
            buf[..header].fill(0);
            result = Some(build.take().expect("TX slot filled twice")(buf));
        });
        if sent.is_ok() {
            self.counters.tx_frames += 1;
            result.expect("TX slot not filled")
        } else {
            self.counters.tx_stalled += 1;
            self.pending.resize(len, 0);
            build.expect("TX slot filled on failure")(self.pending)
        }
    }
}

impl<'tx> Device for Phy<'_, 'tx> {
    type RxToken<'t>
        = RxTok<'t>
    where
        Self: 't;
    type TxToken<'t>
        = TxTok<'t, 'tx>
    where
        Self: 't;

    fn receive(&mut self, timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.rx.take()?;
        Some((RxTok(frame), self.transmit(timestamp)?))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if !self.pending.is_empty() {
            return None;
        }
        Some(TxTok {
            tx: self.tx,
            pending: &mut *self.pending,
            counters: &mut *self.counters,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu + ETHERNET_HEADER_LEN;
        // classify_ipv4 validates these before issuing an RxTok. Keep TX
        // checksums enabled; this does not depend on hardware offload.
        caps.checksum.ipv4 = phy::Checksum::Tx;
        caps.checksum.udp = phy::Checksum::Tx;
        caps.checksum.tcp = phy::Checksum::Tx;
        caps.checksum.icmpv4 = phy::Checksum::Tx;
        caps
    }
}

#[cfg(test)]
mod frame_accounting_tests;
#[cfg(test)]
mod tcp_backlog_prop;
#[cfg(test)]
mod tcp_buffer_prop;
#[cfg(test)]
mod tcp_stream_prop;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod udp_delivery_prop;
