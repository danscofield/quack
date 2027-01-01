//! Optional direct path for one bound UDP port per stack. smoltcp still owns
//! ARP discovery, DHCP and all buffered traffic. No DMA reference escapes a call.
use super::{
    DHCP_CLIENT_PORT, Duration, ETHERNET_HEADER_LEN, Instant, Lease, NetDevice, UdpSocket,
    UdpSocketHandle,
};
use alloc::boxed::Box;
use core::net::{Ipv4Addr, SocketAddrV4};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, IpAddress, IpProtocol, Ipv4Cidr, Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
};

const IP_LEN: usize = 20;
const UDP_LEN: usize = 8;
const HEADROOM: usize = ETHERNET_HEADER_LEN + IP_LEN + UDP_LEN;
const ARP_LIFETIME: Duration = Duration::from_secs(60);
type Handler = Box<dyn FnMut(&mut [u8], SocketAddrV4, SocketAddrV4) -> bool>;

#[derive(Clone, Copy)]
struct Neighbor {
    ip: Ipv4Addr,
    mac: EthernetAddress,
    expires: Instant,
}

pub(super) struct Direct {
    pub handle: UdpSocketHandle,
    pub now: Instant,
    port: u16,
    handler: Handler,
    // smoltcp's neighbor table is private. Mirror only local ARP mappings;
    // evictions, misses and expiry just send the next packet via smoltcp.
    neighbors: [Option<Neighbor>; 8],
}

fn unicast(ip: Ipv4Addr, cidr: Ipv4Cidr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && Some(ip) != cidr.broadcast()
        && ip != cidr.address()
}

impl Direct {
    pub fn clear_neighbors(&mut self) {
        self.neighbors.fill(None);
    }

    /// Only called for ARP frames already accepted by `classify`, including
    /// forwarded replies. Never learn a route from a UDP packet's source MAC.
    pub fn learn_arp(&mut self, frame: &[u8], cidr: Ipv4Cidr) {
        let eth = EthernetFrame::new_unchecked(frame);
        let Ok(ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Request | ArpOperation::Reply,
            source_hardware_addr: mac,
            source_protocol_addr: ip,
            target_protocol_addr: target,
            ..
        }) = ArpRepr::parse(&ArpPacket::new_unchecked(eth.payload()))
        else {
            return;
        };
        if target != cidr.address()
            || !cidr.contains_addr(&ip)
            || !unicast(ip, cidr)
            || !mac.is_unicast()
        {
            return;
        }
        // Prefer an existing match, then a vacant entry, then the oldest.
        if let Some(slot) = self
            .neighbors
            .iter_mut()
            .min_by_key(|n| (!n.is_some_and(|n| n.ip == ip), n.map(|n| n.expires)))
        {
            *slot = Some(Neighbor {
                ip,
                mac,
                expires: self.now + ARP_LIFETIME,
            });
        }
    }

    fn resolve(&self, dst: Ipv4Addr, lease: &Lease) -> Option<EthernetAddress> {
        if !unicast(dst, lease.address) {
            return None;
        }
        let hop = if lease.address.contains_addr(&dst) {
            dst
        } else {
            lease.router?
        };
        self.neighbors
            .iter()
            .flatten()
            .find(|n| n.ip == hop && self.now < n.expires)
            .map(|n| n.mac)
    }

    /// The classifier has checked frame lengths, fragmentation, IP and
    /// transport checksums. Only ordinary unicast UDP may skip socket dispatch.
    pub fn receive(&mut self, frame: &mut [u8], mac: EthernetAddress, cidr: Ipv4Cidr) -> bool {
        let mut eth = EthernetFrame::new_unchecked(&mut *frame);
        if eth.ethertype() == EthernetProtocol::Arp {
            self.learn_arp(frame, cidr);
            return false;
        }
        if eth.dst_addr() != mac || eth.ethertype() != EthernetProtocol::Ipv4 {
            return false;
        }
        let source_mac = eth.src_addr();
        let mut ip = Ipv4Packet::new_unchecked(eth.payload_mut());
        let src = ip.src_addr();
        if ip.dst_addr() != cidr.address() || !unicast(src, cidr) {
            return false;
        }
        // Match smoltcp's activity refresh, but never create or redirect an
        // entry based on IP traffic, including traffic arriving via a router.
        if cidr.contains_addr(&src)
            && let Some(n) = self
                .neighbors
                .iter_mut()
                .flatten()
                .find(|n| n.ip == src && n.mac == source_mac)
        {
            n.expires = self.now + ARP_LIFETIME;
        }
        if ip.next_header() != IpProtocol::Udp {
            return false;
        }
        let mut udp = UdpPacket::new_unchecked(ip.payload_mut());
        if udp.dst_port() != self.port || udp.src_port() == 0 {
            return false;
        }
        let from = SocketAddrV4::new(src, udp.src_port());
        let to = SocketAddrV4::new(cidr.address(), self.port);
        (self.handler)(udp.payload_mut(), from, to)
    }
}

impl<D: NetDevice> UdpSocket<D> {
    /// Install a synchronous receiver for this socket. Return true to consume
    /// the datagram, or false **without modifying it** for normal socket delivery.
    /// The callback runs inside `NetStack::poll` and must not re-enter the stack.
    /// Returns false if another receiver owns this stack or the port is reserved.
    pub fn install_direct(
        &self,
        handler: impl FnMut(&mut [u8], SocketAddrV4, SocketAddrV4) -> bool + 'static,
    ) -> bool {
        let mut stack = self.stack.borrow_mut();
        if stack.direct.is_some() {
            return false;
        }
        let Some(socket) = stack.udp_mut(self.handle) else {
            return false;
        };
        let port = socket.endpoint().port;
        if port == DHCP_CLIENT_PORT {
            return false;
        }
        stack.direct = Some(Direct {
            handle: self.handle,
            now: Instant::ZERO,
            port,
            handler: Box::new(handler),
            neighbors: [None; 8],
        });
        true
    }

    /// Generate one datagram directly in NIC storage. Returns false without
    /// calling `fill` if the regular socket path is needed. On true, `fill`
    /// ran exactly once; its return value is the payload length, or 0 to cancel.
    pub fn try_send_direct(
        &self,
        dst: SocketAddrV4,
        max_len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> usize,
    ) -> bool {
        let mut stack = self.stack.borrow_mut();
        if dst.port() == 0
            || max_len == 0
            || max_len
                > stack
                    .mtu
                    .min(usize::from(u16::MAX))
                    .saturating_sub(IP_LEN + UDP_LEN)
            || stack.tx_blocked()
            || stack
                .udp_mut(self.handle)
                .is_none_or(|s| s.send_queue() != 0)
        {
            return false;
        }
        let (Some(d), Some(lease)) = (&stack.direct, &stack.lease) else {
            return false;
        };
        if d.handle != self.handle {
            return false;
        }
        let Some(next) = d.resolve(*dst.ip(), lease) else {
            return false;
        };
        let src = SocketAddrV4::new(lease.address.address(), d.port);
        let mac = stack.mac;
        let mut sent = false;
        let mut payload = 0;
        let reserved = stack
            .device
            .try_send_variable(HEADROOM + max_len, &mut |frame| {
                let len = fill(&mut frame[HEADROOM..]);
                if len == 0 || len > max_len {
                    return 0;
                }
                emit(&mut frame[..HEADROOM + len], mac, next, src, dst);
                sent = true;
                payload = len;
                HEADROOM + len
            });
        if sent {
            stack.counters.tx_frames += 1;
            stack.counters.udp_tx_direct += 1;
            stack.counters.udp_tx_direct_bytes += payload as u64;
        }
        reserved.is_ok()
    }
}

fn emit(
    frame: &mut [u8],
    mac: EthernetAddress,
    next: EthernetAddress,
    src: SocketAddrV4,
    dst: SocketAddrV4,
) {
    let len = frame.len() - HEADROOM;
    let caps = ChecksumCapabilities::default();
    let mut eth = EthernetFrame::new_unchecked(frame);
    EthernetRepr {
        src_addr: mac,
        dst_addr: next,
        ethertype: EthernetProtocol::Ipv4,
    }
    .emit(&mut eth);
    let mut ip = Ipv4Packet::new_unchecked(eth.payload_mut());
    Ipv4Repr {
        src_addr: *src.ip(),
        dst_addr: *dst.ip(),
        next_header: IpProtocol::Udp,
        payload_len: UDP_LEN + len,
        hop_limit: 64,
    }
    .emit(&mut ip, &caps);
    // The payload is already in place. smoltcp writes only headers and checksums.
    UdpRepr {
        src_port: src.port(),
        dst_port: dst.port(),
    }
    .emit(
        &mut UdpPacket::new_unchecked(ip.payload_mut()),
        &IpAddress::Ipv4(*src.ip()),
        &IpAddress::Ipv4(*dst.ip()),
        len,
        |_| {},
        &caps,
    );
}
