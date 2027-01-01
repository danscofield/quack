use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, EthernetRepr, Icmpv4Packet, Icmpv4Repr, IpProtocol, Ipv4Repr, UdpRepr,
};

use super::*;
use crate::mem::MemDevice;

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const PEER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];
const IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 5);
const PEER: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 9);
const MTU: usize = 1500;

fn stack() -> NetStack<MemDevice> {
    stack_seeded(0)
}
fn stack_seeded(seed: u64) -> NetStack<MemDevice> {
    let mut s = NetStack::new(MemDevice::new(MAC, MTU), Instant::from_millis(0), seed);
    s.set_static_ipv4(Ipv4Cidr::new(IP, 24), Some(Ipv4Addr::new(10, 0, 0, 1)));
    s
}

fn ip_frame(
    dst_mac: [u8; 6],
    ip: Ipv4Repr,
    l4_len: usize,
    emit: impl FnOnce(&mut [u8]),
) -> Vec<u8> {
    let eth = EthernetRepr {
        src_addr: EthernetAddress(PEER_MAC),
        dst_addr: EthernetAddress(dst_mac),
        ethertype: EthernetProtocol::Ipv4,
    };
    let mut buf = vec![0u8; 14 + 20 + l4_len];
    eth.emit(&mut EthernetFrame::new_unchecked(&mut buf[..]));
    ip.emit(
        &mut Ipv4Packet::new_unchecked(&mut buf[14..]),
        &ChecksumCapabilities::default(),
    );
    emit(&mut buf[34..]);
    buf
}

fn udp_frame(dport: u16, payload: &[u8]) -> Vec<u8> {
    let ip = Ipv4Repr {
        src_addr: PEER,
        dst_addr: IP,
        next_header: IpProtocol::Udp,
        payload_len: 8 + payload.len(),
        hop_limit: 64,
    };
    ip_frame(MAC, ip, 8 + payload.len(), |b| {
        UdpRepr {
            src_port: 4000,
            dst_port: dport,
        }
        .emit(
            &mut UdpPacket::new_unchecked(b),
            &IpAddress::Ipv4(PEER),
            &IpAddress::Ipv4(IP),
            payload.len(),
            |p| p.copy_from_slice(payload),
            &ChecksumCapabilities::default(),
        );
    })
}

fn tcp_syn_frame(dport: u16) -> Vec<u8> {
    let ip = Ipv4Repr {
        src_addr: PEER,
        dst_addr: IP,
        next_header: IpProtocol::Tcp,
        payload_len: 20,
        hop_limit: 64,
    };
    ip_frame(MAC, ip, 20, |b| {
        let mut p = smoltcp::wire::TcpPacket::new_unchecked(b);
        p.set_src_port(4000);
        p.set_dst_port(dport);
        p.set_seq_number(smoltcp::wire::TcpSeqNumber(1));
        p.set_ack_number(smoltcp::wire::TcpSeqNumber(0));
        p.set_header_len(20);
        p.clear_flags();
        p.set_syn(true);
        p.set_window_len(1000);
        p.set_urgent_at(0);
        p.fill_checksum(&IpAddress::Ipv4(PEER), &IpAddress::Ipv4(IP));
    })
}

fn echo_frame(ident: u16, seq_no: u16, data: &[u8]) -> Vec<u8> {
    let repr = Icmpv4Repr::EchoRequest {
        ident,
        seq_no,
        data,
    };
    let ip = Ipv4Repr {
        src_addr: PEER,
        dst_addr: IP,
        next_header: IpProtocol::Icmp,
        payload_len: repr.buffer_len(),
        hop_limit: 64,
    };
    ip_frame(MAC, ip, repr.buffer_len(), |b| {
        repr.emit(
            &mut Icmpv4Packet::new_unchecked(b),
            &ChecksumCapabilities::default(),
        );
    })
}

fn arp_request() -> Vec<u8> {
    let eth = EthernetRepr {
        src_addr: EthernetAddress(PEER_MAC),
        dst_addr: EthernetAddress::BROADCAST,
        ethertype: EthernetProtocol::Arp,
    };
    let arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: EthernetAddress(PEER_MAC),
        source_protocol_addr: PEER,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: IP,
    };
    let mut buf = vec![0u8; 14 + arp.buffer_len()];
    eth.emit(&mut EthernetFrame::new_unchecked(&mut buf[..]));
    arp.emit(&mut ArpPacket::new_unchecked(&mut buf[14..]));
    buf
}

/// The peer's answer to our ARP request.
fn arp_reply() -> Vec<u8> {
    let eth = EthernetRepr {
        src_addr: EthernetAddress(PEER_MAC),
        dst_addr: EthernetAddress(MAC),
        ethertype: EthernetProtocol::Arp,
    };
    let arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Reply,
        source_hardware_addr: EthernetAddress(PEER_MAC),
        source_protocol_addr: PEER,
        target_hardware_addr: EthernetAddress(MAC),
        target_protocol_addr: IP,
    };
    let mut buf = vec![0u8; 14 + arp.buffer_len()];
    eth.emit(&mut EthernetFrame::new_unchecked(&mut buf[..]));
    arp.emit(&mut ArpPacket::new_unchecked(&mut buf[14..]));
    buf
}

fn sent_ipv4(s: &mut NetStack<MemDevice>) -> bool {
    s.device_mut().take_tx().iter().any(|f| {
        EthernetFrame::new_checked(&f[..]).is_ok_and(|e| e.ethertype() == EthernetProtocol::Ipv4)
    })
}

#[test]
fn arp_reply_tap_sees_replies_but_not_requests() {
    let mut s = stack();
    let seen = Rc::new(RefCell::new(Vec::<Vec<u8>>::new()));
    let sink = Rc::clone(&seen);
    s.set_arp_reply_tap(move |f| sink.borrow_mut().push(f.to_vec()));
    s.device_mut().inject(arp_request());
    run(&mut s, 0);
    assert!(seen.borrow().is_empty());
    s.device_mut().inject(arp_reply());
    run(&mut s, 1);
    assert_eq!(*seen.borrow(), vec![arp_reply()]);
}

#[test]
fn injected_arp_reply_resolves_the_neighbor() {
    // A second stack on the same interface (another core): the peer's reply reached the
    // first stack's queue, and this one only gets the forwarded copy.
    let mut s = stack();
    let h = s.udp_bind(4433).unwrap();
    s.udp_send_to(h, b"out", SocketAddrV4::new(PEER, 4000))
        .unwrap();
    run(&mut s, 0);
    assert!(
        !sent_ipv4(&mut s),
        "no neighbor yet, so only an ARP request goes out"
    );
    assert!(s.inject_arp(&arp_reply()));
    run(&mut s, 1);
    assert!(sent_ipv4(&mut s));
}

#[test]
fn inject_arp_ignores_anything_but_replies() {
    let mut s = stack();
    assert!(!s.inject_arp(&arp_request()));
    assert!(!s.inject_arp(&udp_frame(4433, b"x")));
    assert!(!s.inject_arp(&[0u8; 10]));
}

fn run(s: &mut NetStack<MemDevice>, ms: i64) -> PollResult {
    s.poll(Instant::from_millis(ms))
}

#[test]
fn direct_rx_filters_before_mutation_and_preserves_the_buffered_path() {
    let shared = Rc::new(RefCell::new(stack()));
    let sock = UdpSocket::bind(&shared, 8443).unwrap();
    let other = UdpSocket::bind(&shared, 8444).unwrap();
    let calls = Rc::new(RefCell::new(0));
    let count = Rc::clone(&calls);
    assert!(sock.install_direct(move |payload, from, to| {
        *count.borrow_mut() += 1;
        assert_eq!(from, SocketAddrV4::new(PEER, 4000));
        assert_eq!(to, SocketAddrV4::new(IP, 8443));
        if payload == b"fallback" {
            return false;
        }
        assert_eq!(payload, b"direct");
        payload.fill(0);
        true
    }));
    assert!(!other.install_direct(|_, _, _| unreachable!()));
    let mut s = shared.borrow_mut();
    let mut bad = udp_frame(8443, b"corrupt");
    *bad.last_mut().unwrap() ^= 1;
    s.device_mut().inject(bad);
    let mut fragment = udp_frame(8443, b"fragment");
    let mut ip = Ipv4Packet::new_unchecked(&mut fragment[14..]);
    ip.set_more_frags(true);
    ip.fill_checksum();
    s.device_mut().inject(fragment);
    let mut padded = udp_frame(8443, b"direct");
    padded.resize(64, 0xaa);
    s.device_mut().inject(padded);
    s.device_mut().inject(udp_frame(8444, b"other"));
    s.device_mut().inject(udp_frame(8443, b"fallback"));
    assert!(run(&mut s, 1).sockets_changed);
    assert_eq!(*calls.borrow(), 2);
    assert_eq!(s.counters().udp_rx_direct, 1);
    // The padded frame carries a 6-byte payload ("direct").
    assert_eq!(s.counters().udp_rx_direct_bytes, 6);
    assert_eq!(s.counters().rx_dropped(), 2);
    let mut out = [0; 16];
    for (h, expected) in [(other.handle(), &b"other"[..]), (sock.handle(), &b"fallback"[..])] {
        let (n, _) = s.udp_recv_from(h, &mut out).unwrap();
        assert_eq!(&out[..n], expected);
        assert_eq!(s.udp_recv_from(h, &mut out), Err(RecvError::Empty));
    }
    assert_eq!(s.counters().udp_rx_buffered_bytes, (b"other".len() + b"fallback".len()) as u64);
}

#[test]
fn direct_tx_resolves_the_next_hop_and_never_advances_on_a_miss_or_stall() {
    let shared = Rc::new(RefCell::new(stack()));
    let sock = UdpSocket::bind(&shared, 8443).unwrap();
    assert!(sock.install_direct(|_, _, _| false));
    let local = SocketAddrV4::new(PEER, 4000);
    let remote = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5000);
    let mut never = |_: &mut [u8]| panic!("no usable reservation");
    assert!(!sock.try_send_direct(local, 1350, &mut never));
    {
        let mut s = shared.borrow_mut();
        // Make the peer our gateway. The only ARP reply came from another core.
        s.set_static_ipv4(Ipv4Cidr::new(IP, 24), Some(PEER));
        assert!(s.inject_arp(&arp_reply()));
        run(&mut s, 1);
        s.device_mut().set_tx_capacity(Some(0));
    }
    assert!(!sock.try_send_direct(remote, 1350, &mut never));
    shared.borrow_mut().device_mut().set_tx_capacity(None);
    assert!(!sock.try_send_direct(remote, 1473, &mut never));
    assert!(sock.try_send_direct(remote, 1350, &mut |_| 0));
    assert!(shared.borrow_mut().device_mut().take_tx().is_empty());
    for peer in [local, remote] {
        assert!(sock.try_send_direct(peer, 1350, &mut |buf| {
            buf[..5].copy_from_slice(b"hello");
            5
        }));
        let frames = shared.borrow_mut().device_mut().take_tx();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 42 + 5);
        let eth = EthernetFrame::new_checked(&frames[0][..]).unwrap();
        assert_eq!(eth.dst_addr(), EthernetAddress(PEER_MAC));
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!((ip.src_addr(), ip.dst_addr()), (IP, *peer.ip()));
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert!(udp.verify_checksum(&IP.into(), &(*peer.ip()).into()));
        assert_eq!((udp.src_port(), udp.dst_port()), (8443, peer.port()));
        assert_eq!(udp.payload(), b"hello");
    }
    assert_eq!(shared.borrow().counters().udp_tx_direct, 2);
    assert_eq!(shared.borrow().counters().udp_tx_direct_bytes, 10);
    shared.borrow_mut().udp_send_to(sock.handle(), b"queued", local).unwrap();
    assert_eq!(shared.borrow().counters().udp_tx_buffered_bytes, 6);
    assert!(!sock.try_send_direct(local, 1350, &mut never));
    run(&mut shared.borrow_mut(), 2);
    assert!(sock.try_send_direct(local, 1350, &mut |_| 0));
    run(&mut shared.borrow_mut(), 60_001);
    assert!(!sock.try_send_direct(remote, 1350, &mut never));
}

#[test]
fn backoff_doubles_from_one_to_sixty_four_seconds() {
    let secs: Vec<u64> = (0..9).map(|n| dhcp_backoff(n).as_secs()).collect();
    assert_eq!(secs, [1, 2, 4, 8, 16, 32, 64, 64, 64]);
    assert_eq!(dhcp_backoff(u32::MAX).as_secs(), 64);
}

#[test]
fn arp_request_for_our_address_gets_a_reply() {
    let mut s = stack();
    s.device_mut().inject(arp_request());
    run(&mut s, 0);
    let tx = s.device_mut().take_tx();
    assert_eq!(tx.len(), 1);
    let frame = EthernetFrame::new_checked(&tx[0][..]).unwrap();
    assert_eq!(frame.ethertype(), EthernetProtocol::Arp);
    let reply = ArpRepr::parse(&ArpPacket::new_checked(frame.payload()).unwrap()).unwrap();
    match reply {
        ArpRepr::EthernetIpv4 {
            operation,
            source_hardware_addr,
            source_protocol_addr,
            ..
        } => {
            assert_eq!(operation, ArpOperation::Reply);
            assert_eq!(source_hardware_addr, EthernetAddress(MAC));
            assert_eq!(source_protocol_addr, IP);
        }
        _ => panic!("not an ethernet/ipv4 arp"),
    }
}

#[test]
fn icmp_echo_request_is_answered_with_same_payload() {
    let mut s = stack();
    // smoltcp learns the peer MAC from its ARP request, as a real peer would send first.
    s.device_mut().inject(arp_request());
    s.device_mut().inject(echo_frame(0x1234, 7, b"quack"));
    run(&mut s, 0);
    let tx = s.device_mut().take_tx();
    let reply = tx
        .iter()
        .find_map(|f| {
            let eth = EthernetFrame::new_checked(&f[..]).ok()?;
            let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
            let icmp = Icmpv4Packet::new_checked(ip.payload()).ok()?;
            match Icmpv4Repr::parse(&icmp, &ChecksumCapabilities::default()).ok()? {
                Icmpv4Repr::EchoReply {
                    ident,
                    seq_no,
                    data,
                } => Some((ident, seq_no, data.to_vec())),
                _ => None,
            }
        })
        .expect("echo reply");
    assert_eq!(reply, (0x1234, 7, b"quack".to_vec()));
}

#[test]
fn icmp_port_unreachable_does_not_expose_previous_tx_slot_bytes() {
    let mut s = stack();
    s.device_mut().inject(arp_request());
    s.device_mut().inject(udp_frame(9999, b"closed"));
    run(&mut s, 0);
    let frames = s.device_mut().take_tx();
    let reply = frames.iter().find(|f| f[12..14] == [0x08, 0]).expect("IPv4 reply");
    let ip = Ipv4Packet::new_checked(&reply[14..]).unwrap();
    assert_eq!(ip.next_header(), IpProtocol::Icmp);
    let icmp = Icmpv4Packet::new_checked(ip.payload()).unwrap();
    assert!(icmp.verify_checksum());
    assert_eq!(&ip.payload()[..2], &[3, 3]); // Destination unreachable: port
    assert_eq!(&ip.payload()[4..8], &[0; 4]); // Reserved, even on a dirty slot
}

#[test]
fn udp_is_delivered_only_to_the_bound_port() {
    let mut s = stack();
    let h = s.udp_bind(4433).unwrap();
    assert_eq!(s.udp_bind(4433), Err(BindError::InUse));
    assert_eq!(s.udp_bind(0), Err(BindError::Invalid));
    s.device_mut().inject(udp_frame(4433, b"hello"));
    s.device_mut().inject(udp_frame(9999, b"nobody"));
    let r = run(&mut s, 0);
    assert!(r.sockets_changed);
    let mut buf = [0u8; 64];
    let (n, from) = s.udp_recv_from(h, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"hello");
    assert_eq!(from, SocketAddrV4::new(PEER, 4000));
    assert_eq!(s.udp_recv_from(h, &mut buf), Err(RecvError::Empty));
}

#[test]
fn udp_send_reaches_the_device() {
    let mut s = stack();
    let h = s.udp_bind(4433).unwrap();
    s.udp_send_to(h, b"out", SocketAddrV4::new(PEER, 4000))
        .unwrap();
    s.device_mut().inject(arp_request());
    run(&mut s, 0);
    let tx = s.device_mut().take_tx();
    let sent = tx.iter().any(|f| {
        EthernetFrame::new_checked(&f[..]).is_ok_and(|e| e.ethertype() == EthernetProtocol::Ipv4)
    });
    assert!(sent);
}

#[test]
fn bad_tcp_checksum_is_counted_in_rx_dropped_tcp() {
    let mut s = stack();
    let good = tcp_syn_frame(443);
    let mut bad = good.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0xff;
    s.device_mut().inject(good);
    s.device_mut().inject(bad);
    run(&mut s, 0);
    let c = s.counters();
    assert_eq!(c.rx_dropped_tcp, 1, "{c:?}");
    assert_eq!(c.rx_dropped_net, 0);
    assert_eq!(c.rx_accepted, 1);
    assert_eq!(c.rx_frames, c.rx_accepted + c.rx_filtered + c.rx_dropped());
}
#[test]
fn bad_checksums_malformed_oversize_and_fragments_are_counted_as_dropped() {
    let mut s = stack();
    let mut bad_ip = udp_frame(4433, b"x");
    bad_ip[24] ^= 0xff; // IPv4 header checksum
    let mut bad_udp = udp_frame(4433, b"payload");
    let last = bad_udp.len() - 1;
    bad_udp[last] ^= 0xff;
    let truncated = udp_frame(4433, b"x")[..20].to_vec();
    let oversize = udp_frame(4433, &vec![0u8; MTU]);
    let mut fragment = udp_frame(4433, b"x");
    fragment[20] |= 0x20; // more fragments
    fragment[24] = 0;
    fragment[25] = 0;
    let fixed = {
        let mut p = Ipv4Packet::new_unchecked(&mut fragment[14..]);
        p.fill_checksum();
        p.into_inner().to_vec()
    };
    drop(fixed);
    let other_dst = {
        let mut f = udp_frame(4433, b"x");
        f[0..6].copy_from_slice(&[2, 9, 9, 9, 9, 9]);
        f
    };
    let good = udp_frame(4433, b"ok");
    let frames = vec![
        bad_ip, bad_udp, truncated, oversize, fragment, other_dst, good,
    ];
    let total = frames.len() as u64;
    for f in frames {
        s.device_mut().inject(f);
    }
    run(&mut s, 0);
    let c = s.counters();
    assert_eq!(c.rx_frames, total);
    assert_eq!(c.rx_dropped_net, 3, "{c:?}");
    assert_eq!(c.rx_dropped_oversize, 1);
    assert_eq!(c.rx_dropped_fragment, 1);
    assert_eq!(c.rx_filtered, 1);
    assert_eq!(c.rx_accepted, 1);
    assert_eq!(c.rx_frames, c.rx_accepted + c.rx_filtered + c.rx_dropped());
}

#[test]
fn dhcp_failures_are_logged_with_exponential_backoff() {
    let lines: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = Rc::clone(&lines);
    let mut s = NetStack::new(MemDevice::new(MAC, MTU), Instant::from_millis(0), 0);
    s.set_log(move |m| sink.borrow_mut().push(m.to_string()));
    // Nothing answers. Failures are due at 1 s, 3 s, 7 s, 15 s.
    for ms in [0, 500, 1000, 2999, 3000, 7000, 15_000] {
        run(&mut s, ms);
    }
    assert_eq!(s.dhcp_failures(), 4, "{:?}", lines.borrow());
    let lines = lines.borrow();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines[0].contains("after 1s") && lines[0].contains("retrying in 2s"),
        "{}",
        lines[0]
    );
    assert!(
        lines[3].contains("after 8s") && lines[3].contains("retrying in 16s"),
        "{}",
        lines[3]
    );
    assert!(s.ipv4_addr().is_none());
    // A DHCPDISCOVER went out as a broadcast.
    assert!(!s.device_mut().take_tx().is_empty());
}

#[test]
fn tx_stall_during_ingress_keeps_the_next_rx_frame_on_the_ring() {
    let mut s = stack();
    s.device_mut().inject(arp_request());
    run(&mut s, 0);
    s.device_mut().take_tx();
    s.device_mut().set_tx_capacity(Some(0));
    for seq in 1..=3 {
        s.device_mut().inject(echo_frame(123, seq, b"stalled"));
    }
    run(&mut s, 1);
    assert!(s.tx_blocked());
    assert_eq!(s.device().rx_len(), 2);
    run(&mut s, 2);
    assert_eq!(s.device().rx_len(), 2);
    s.device_mut().set_tx_capacity(None);
    run(&mut s, 3);
    assert_eq!(s.counters().tx_stalled, 1);
    assert!(!s.tx_blocked());
    let replies = s.device_mut().take_tx();
    assert_eq!(replies.len(), 3);
    for (seq, reply) in (1..=3).zip(replies) {
        let ip = Ipv4Packet::new_checked(&reply[14..]).unwrap();
        assert!(ip.verify_checksum());
        let echo = Icmpv4Packet::new_checked(ip.payload()).unwrap();
        assert!(echo.verify_checksum());
        assert_eq!(echo.echo_seq_no(), seq);
    }
}

#[test]
fn frames_refused_by_a_full_device_are_kept_and_sent_later() {
    let mut s = stack();
    s.device_mut().set_tx_capacity(Some(0));
    s.device_mut().inject(echo_frame(1, 1, b"hi"));
    run(&mut s, 0);
    assert!(s.tx_blocked());
    assert_eq!(s.counters().tx_frames, 0);
    s.device_mut().set_tx_capacity(None);
    run(&mut s, 1);
    assert!(!s.tx_blocked());
    assert!(s.counters().tx_frames >= 1);
    assert!(!s.device_mut().take_tx().is_empty());
}

// ---- Scripted DHCP server (Requirements 6.1, 6.7) ----

mod dhcp {
    use smoltcp::wire::{DhcpMessageType, DhcpOption, DhcpPacket, DhcpRepr};

    use super::*;

    const SERVER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 0xfe];
    const SERVER: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
    const DNS: [u8; 8] = [10, 0, 0, 2, 10, 0, 0, 3];

    /// A client message taken from the device: type, transaction id, and `ciaddr`.
    struct Seen {
        kind: DhcpMessageType,
        xid: u32,
        client_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
    }

    fn parse_client(frame: &[u8]) -> Option<Seen> {
        let eth = EthernetFrame::new_checked(frame).ok()?;
        let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
        let udp = UdpPacket::new_checked(ip.payload()).ok()?;
        if udp.dst_port() != 67 {
            return None;
        }
        let packet = DhcpPacket::new_checked(udp.payload()).ok()?;
        let repr = DhcpRepr::parse(&packet).ok()?;
        Some(Seen {
            kind: repr.message_type,
            xid: repr.transaction_id,
            client_ip: repr.client_ip,
            dst_ip: ip.dst_addr(),
        })
    }

    fn client_messages(s: &mut NetStack<MemDevice>) -> Vec<Seen> {
        s.device_mut()
            .take_tx()
            .iter()
            .filter_map(|f| parse_client(f))
            .collect()
    }

    /// A server reply, broadcast while the client has no address and unicast afterwards.
    fn reply(
        kind: DhcpMessageType,
        xid: u32,
        lease: Option<(u32, u32, u32)>,
        unicast: bool,
    ) -> Vec<u8> {
        let dns = DhcpOption {
            kind: 6,
            data: &DNS,
        };
        let options = [dns];
        let (lease_duration, renew_duration, rebind_duration) = match lease {
            Some((l, t1, t2)) => (Some(l), Some(t1), Some(t2)),
            None => (None, None, None),
        };
        let repr = DhcpRepr {
            message_type: kind,
            transaction_id: xid,
            secs: 0,
            client_hardware_address: EthernetAddress(MAC),
            client_ip: if unicast { IP } else { Ipv4Addr::UNSPECIFIED },
            your_ip: IP,
            server_ip: SERVER,
            router: Some(SERVER),
            subnet_mask: Some(Ipv4Addr::new(255, 255, 255, 0)),
            relay_agent_ip: Ipv4Addr::UNSPECIFIED,
            broadcast: !unicast,
            requested_ip: None,
            client_identifier: None,
            server_identifier: Some(SERVER),
            parameter_request_list: None,
            dns_servers: None,
            max_size: None,
            lease_duration,
            renew_duration,
            rebind_duration,
            additional_options: &options,
        };
        let mut dhcp = vec![0u8; repr.buffer_len()];
        repr.emit(&mut DhcpPacket::new_unchecked(&mut dhcp[..]))
            .unwrap();
        let (dst_ip, dst_mac) = if unicast {
            (IP, MAC)
        } else {
            (Ipv4Addr::BROADCAST, [0xff; 6])
        };
        let ip = Ipv4Repr {
            src_addr: SERVER,
            dst_addr: dst_ip,
            next_header: IpProtocol::Udp,
            payload_len: 8 + dhcp.len(),
            hop_limit: 64,
        };
        let mut frame = ip_frame(dst_mac, ip, 8 + dhcp.len(), |b| {
            UdpRepr {
                src_port: 67,
                dst_port: 68,
            }
            .emit(
                &mut UdpPacket::new_unchecked(b),
                &IpAddress::Ipv4(SERVER),
                &IpAddress::Ipv4(dst_ip),
                dhcp.len(),
                |p| p.copy_from_slice(&dhcp),
                &ChecksumCapabilities::default(),
            );
        });
        frame[6..12].copy_from_slice(&SERVER_MAC);
        frame
    }

    /// An ARP request from the server for the client address, so the client learns its MAC.
    fn server_arp() -> Vec<u8> {
        let mut f = arp_request();
        f[6..12].copy_from_slice(&SERVER_MAC);
        let mut p = ArpPacket::new_unchecked(&mut f[14..]);
        p.set_source_hardware_addr(&SERVER_MAC);
        p.set_source_protocol_addr(&SERVER.octets());
        f
    }

    /// Run discover, offer, request, and ack. Returns the stack and the log.
    fn acquire() -> (NetStack<MemDevice>, Rc<RefCell<Vec<String>>>) {
        let log: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = Rc::clone(&log);
        let mut s = NetStack::new(MemDevice::new(MAC, MTU), Instant::from_millis(0), 0);
        s.set_log(move |m| sink.borrow_mut().push(m.to_string()));

        run(&mut s, 0);
        let seen = client_messages(&mut s);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].kind, DhcpMessageType::Discover);
        assert!(seen[0].dst_ip.is_broadcast());
        let xid = seen[0].xid;

        s.device_mut()
            .inject(reply(DhcpMessageType::Offer, xid, None, false));
        run(&mut s, 10);
        let seen = client_messages(&mut s);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].kind, DhcpMessageType::Request);
        assert_eq!(seen[0].xid, xid);

        s.device_mut()
            .inject(reply(DhcpMessageType::Ack, xid, Some((100, 50, 87)), false));
        run(&mut s, 20);
        (s, log)
    }

    #[test]
    fn scripted_exchange_configures_address_router_and_dns() {
        let (s, log) = acquire();
        let lease = s.lease().expect("lease");
        assert_eq!(lease.address, Ipv4Cidr::new(IP, 24));
        assert_eq!(lease.router, Some(SERVER));
        assert_eq!(
            lease.dns_servers,
            [Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(10, 0, 0, 3)]
        );
        assert_eq!(s.ipv4_addr(), Some(IP));
        assert_eq!(s.dhcp_failures(), 0);
        assert!(log.borrow().iter().any(|l| l.contains("lease 10.0.0.5/24")));
    }

    #[test]
    fn renewal_keeps_bound_sockets_and_address() {
        let (mut s, log) = acquire();
        let h = s.udp_bind(4433).unwrap();
        let leases_logged = log.borrow().len();

        // The server announces itself by ARP so the unicast renewal can be addressed.
        s.device_mut().inject(server_arp());
        run(&mut s, 49_000);
        s.device_mut().take_tx();

        // T1 is 50 s after the ack at 20 ms.
        let r = run(&mut s, 50_100);
        assert!(!r.address_changed);
        let seen = client_messages(&mut s);
        assert_eq!(seen.len(), 1, "renewal request expected");
        assert_eq!(seen[0].kind, DhcpMessageType::Request);
        assert_eq!(seen[0].client_ip, IP);
        assert_eq!(seen[0].dst_ip, SERVER);

        s.device_mut().inject(reply(
            DhcpMessageType::Ack,
            seen[0].xid,
            Some((100, 50, 87)),
            true,
        ));
        let r = run(&mut s, 50_200);
        assert!(
            !r.address_changed,
            "renewal must not signal an address change"
        );
        assert_eq!(log.borrow().len(), leases_logged, "no lease loss is logged");
        assert_eq!(s.lease().unwrap().address, Ipv4Cidr::new(IP, 24));
        assert_eq!(s.ipv4_addr(), Some(IP));

        // The socket bound before renewal is still open and still receives datagrams.
        assert_eq!(s.udp_bind(4433), Err(BindError::InUse));
        s.device_mut().inject(udp_frame(4433, b"after renewal"));
        run(&mut s, 50_300);
        let mut buf = [0u8; 64];
        let (n, from) = s.udp_recv_from(h, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"after renewal");
        assert_eq!(from, SocketAddrV4::new(PEER, 4000));
    }
}
struct CountWake(core::sync::atomic::AtomicUsize);
impl alloc::task::Wake for CountWake {
    fn wake(self: alloc::sync::Arc<Self>) {
        self.0.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    }
}
fn wakes(w: &alloc::sync::Arc<CountWake>) -> usize {
    w.0.load(core::sync::atomic::Ordering::SeqCst)
}
fn shared() -> SharedStack<MemDevice> {
    Rc::new(RefCell::new(stack()))
}
#[test]
fn recv_from_waits_until_a_datagram_arrives() {
    use core::future::Future;
    use core::pin::pin;
    use core::task::Context;
    let stack = shared();
    let sock = UdpSocket::bind(&stack, 4433).unwrap();
    let counter = alloc::sync::Arc::new(CountWake(0.into()));
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    let mut buf = [0u8; 64];
    let (n, from) = {
        let mut fut = pin!(sock.recv_from(&mut buf));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        stack
            .borrow_mut()
            .device_mut()
            .inject(udp_frame(4433, b"hi"));
        run(&mut stack.borrow_mut(), 0);
        assert_eq!(wakes(&counter), 1);
        let Poll::Ready(Ok(r)) = fut.as_mut().poll(&mut cx) else {
            panic!("not ready");
        };
        r
    };
    assert_eq!(from, SocketAddrV4::new(PEER, 4000));
    assert_eq!(&buf[..n], b"hi");
}
#[test]
fn send_to_waits_on_tx_full_until_the_device_drains() {
    use core::future::Future;
    use core::task::Context;
    let stack = shared();
    let sock = UdpSocket::bind(&stack, 4433).unwrap();
    let dst = SocketAddrV4::new(PEER, 4000);
    let counter = alloc::sync::Arc::new(CountWake(0.into()));
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    // Learn the peer's MAC, then block the device.
    stack.borrow_mut().device_mut().inject(arp_request());
    run(&mut stack.borrow_mut(), 0);
    stack.borrow_mut().device_mut().set_tx_capacity(Some(0));
    run(&mut stack.borrow_mut(), 1);
    // Fill the socket queue; the device refuses everything, so a send must block.
    let mut sent = 0;
    let mut fut = loop {
        let mut f = Box::pin(sock.send_to(b"x", dst));
        if f.as_mut().poll(&mut cx).is_pending() {
            break f;
        }
        sent += 1;
        assert!(sent <= 2 * UDP_PACKETS, "send never blocked");
    };
    assert_eq!(wakes(&counter), 0);
    // Completions free descriptors; the next poll drains the queue and wakes the sender.
    stack.borrow_mut().device_mut().set_tx_capacity(None);
    run(&mut stack.borrow_mut(), 2);
    assert_eq!(wakes(&counter), 1);
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
}

mod icmp_echo_property {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Feature: quack-unikernel, Property 7: ICMP echo reflects payload
        ///
        /// **Validates: Requirements 6.3**
        #[test]
        fn icmp_echo_reflects_payload(
            ident in any::<u16>(),
            seq_no in any::<u16>(),
            data in proptest::collection::vec(any::<u8>(), 0..=1472),
        ) {
            let mut s = stack();
            s.device_mut().inject(arp_request());
            s.device_mut().inject(echo_frame(ident, seq_no, &data));
            run(&mut s, 0);
            let tx = s.device_mut().take_tx();
            let replies: Vec<(u16, u16, Vec<u8>)> = tx
                .iter()
                .filter_map(|f| {
                    let eth = EthernetFrame::new_checked(&f[..]).ok()?;
                    let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
                    let icmp = Icmpv4Packet::new_checked(ip.payload()).ok()?;
                    match Icmpv4Repr::parse(&icmp, &ChecksumCapabilities::default()).ok()? {
                        Icmpv4Repr::EchoReply { ident, seq_no, data } => {
                            Some((ident, seq_no, data.to_vec()))
                        }
                        _ => None,
                    }
                })
                .collect();
            prop_assert_eq!(replies, vec![(ident, seq_no, data)]);
        }
    }
}

/// The initial sequence number in the SYN-ACK a stack with `seed` sends for a fixed SYN.
fn syn_ack_seq(seed: u64) -> i32 {
    use smoltcp::socket::tcp;
    use smoltcp::wire::{TcpControl, TcpPacket, TcpRepr, TcpSeqNumber};
    let mut s = stack_seeded(seed);
    let mut sock = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 1024]),
        tcp::SocketBuffer::new(vec![0; 1024]),
    );
    sock.listen(443).unwrap();
    s.sockets.add(sock);
    let syn = TcpRepr {
        src_port: 5000,
        dst_port: 443,
        control: TcpControl::Syn,
        seq_number: TcpSeqNumber(1),
        ack_number: None,
        window_len: 1024,
        window_scale: None,
        max_seg_size: Some(1460),
        sack_permitted: false,
        sack_ranges: [None; 3],
        timestamp: None,
        payload: &[],
    };
    let ip = Ipv4Repr {
        src_addr: PEER,
        dst_addr: IP,
        next_header: IpProtocol::Tcp,
        payload_len: syn.buffer_len(),
        hop_limit: 64,
    };
    let frame = ip_frame(MAC, ip, syn.buffer_len(), |b| {
        syn.emit(
            &mut TcpPacket::new_unchecked(b),
            &IpAddress::Ipv4(PEER),
            &IpAddress::Ipv4(IP),
            &ChecksumCapabilities::default(),
        );
    });
    s.device_mut().inject(arp_request());
    s.device_mut().inject(frame);
    run(&mut s, 0);
    s.device_mut()
        .take_tx()
        .iter()
        .find_map(|f| {
            let eth = EthernetFrame::new_checked(&f[..]).ok()?;
            let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
            if ip.next_header() != IpProtocol::Tcp {
                return None;
            }
            let tcp = TcpPacket::new_checked(ip.payload()).ok()?;
            (tcp.syn() && tcp.ack()).then(|| tcp.seq_number().0)
        })
        .expect("syn-ack")
}

#[test]
fn different_seeds_give_different_initial_sequence_numbers() {
    assert_ne!(syn_ack_seq(1), syn_ack_seq(2));
    assert_eq!(syn_ack_seq(1), syn_ack_seq(1));
}

/// The TCP segments in the frames the stack sent.
fn sent_tcp(s: &mut NetStack<MemDevice>) -> Vec<(bool, bool, bool, Option<u16>)> {
    use smoltcp::wire::{TcpPacket, TcpRepr};
    s.device_mut()
        .take_tx()
        .iter()
        .filter_map(|f| {
            let eth = EthernetFrame::new_checked(&f[..]).ok()?;
            let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
            if ip.next_header() != IpProtocol::Tcp {
                return None;
            }
            let tcp = TcpPacket::new_checked(ip.payload()).ok()?;
            let repr = TcpRepr::parse(
                &tcp,
                &IpAddress::Ipv4(IP),
                &IpAddress::Ipv4(PEER),
                &ChecksumCapabilities::default(),
            )
            .ok()?;
            Some((tcp.syn(), tcp.ack(), tcp.rst(), repr.max_seg_size))
        })
        .collect()
}

#[test]
fn syn_to_a_port_without_a_listener_gets_a_reset() {
    let mut s = stack();
    s.device_mut().inject(arp_request());
    s.device_mut().inject(tcp_syn_frame(9999));
    run(&mut s, 0);
    let segs = sent_tcp(&mut s);
    assert!(
        segs.iter().any(|&(syn, _, rst, _)| rst && !syn),
        "expected a reset, got {segs:?}"
    );
}

#[test]
fn syn_ack_mss_is_the_mtu_minus_40() {
    use smoltcp::socket::tcp;
    for mtu in [MTU, 1280] {
        let mut s = NetStack::new(MemDevice::new(MAC, mtu), Instant::from_millis(0), 0);
        s.set_static_ipv4(Ipv4Cidr::new(IP, 24), None);
        let mut sock = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 1024]),
            tcp::SocketBuffer::new(vec![0; 1024]),
        );
        sock.listen(443).unwrap();
        s.sockets.add(sock);
        s.device_mut().inject(arp_request());
        s.device_mut().inject(tcp_syn_frame(443));
        run(&mut s, 0);
        let segs = sent_tcp(&mut s);
        let synack = segs.iter().find(|&&(syn, ack, ..)| syn && ack);
        let mss = synack.expect("syn-ack").3;
        assert_eq!(mss, Some(u16::try_from(mtu - 40).unwrap()));
    }
}

#[test]
fn tcp_connects_when_the_arp_reply_arrives_only_through_inject_arp() {
    use crate::link::Link;
    use smoltcp::socket::tcp;
    let link = Link::new();
    let mut sock = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 1024]),
        tcp::SocketBuffer::new(vec![0; 1024]),
    );
    sock.listen(443).unwrap();
    link.a.borrow_mut().sockets.add(sock);
    let client = link.connect(443);

    let mut arp_forwarded = 0;
    for ms in 1..=50 {
        let now = Instant::from_millis(ms * 10);
        link.a.borrow_mut().poll(now);
        link.b.borrow_mut().poll(now);
        let from_a = link.a.borrow_mut().device_mut().take_tx();
        let from_b = link.b.borrow_mut().device_mut().take_tx();
        for (frames, dst) in [(from_a, &link.b), (from_b, &link.a)] {
            for f in frames {
                if is_arp_reply(&f) {
                    // A reply never enters the device queue; only the tap path delivers it.
                    assert!(dst.borrow_mut().inject_arp(&f));
                    arp_forwarded += 1;
                } else {
                    dst.borrow_mut().device_mut().inject(f);
                }
            }
        }
    }
    assert!(arp_forwarded > 0, "no ARP reply was exchanged");
    assert_eq!(link.client_state(client), tcp::State::Established);
}
