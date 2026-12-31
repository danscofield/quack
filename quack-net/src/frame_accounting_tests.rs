//! Property 9: frame accounting.
//!
//! Feature: tcp-alt-svc, Property 3: frame accounting includes TCP.

use alloc::vec::Vec;
use core::net::Ipv4Addr;
use proptest::prelude::*;
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress, IpProtocol, Ipv4Cidr, Ipv4Packet,
    TcpPacket,
};

use crate::NetStack;
use crate::mem::MemDevice;

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];

const IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 5);
const PEER: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 9);

/// A well-formed Ethernet/IPv4/TCP frame addressed to the stack. When `bad` is set the TCP
/// checksum is corrupted after it was filled in.
fn tcp_frame(payload: &[u8], dport: u16, syn: bool, bad: bool) -> Vec<u8> {
    let tcp_len = 20 + payload.len();
    let mut f = alloc::vec![0u8; 14 + 20 + tcp_len];
    {
        let mut eth = EthernetFrame::new_unchecked(&mut f[..]);
        eth.set_dst_addr(EthernetAddress(MAC));
        eth.set_src_addr(EthernetAddress([2, 0, 0, 0, 0, 2]));
        eth.set_ethertype(EthernetProtocol::Ipv4);
    }
    {
        let mut ip = Ipv4Packet::new_unchecked(&mut f[14..]);
        ip.set_version(4);
        ip.set_header_len(20);
        ip.set_dscp(0);
        ip.set_ecn(0);
        ip.set_total_len(u16::try_from(20 + tcp_len).unwrap());
        ip.set_ident(0);
        ip.clear_flags();
        ip.set_dont_frag(true);
        ip.set_frag_offset(0);
        ip.set_hop_limit(64);
        ip.set_next_header(IpProtocol::Tcp);
        ip.set_src_addr(PEER);
        ip.set_dst_addr(IP);
        ip.fill_checksum();
    }
    {
        let mut t = TcpPacket::new_unchecked(&mut f[34..]);
        t.set_src_port(4000);
        t.set_dst_port(dport);
        t.set_seq_number(smoltcp::wire::TcpSeqNumber(1));
        t.set_ack_number(smoltcp::wire::TcpSeqNumber(0));
        t.set_header_len(20);
        t.clear_flags();
        t.set_syn(syn);
        t.set_ack(!syn);
        t.set_window_len(1000);
        t.set_urgent_at(0);
        t.payload_mut().copy_from_slice(payload);
        t.fill_checksum(&IpAddress::Ipv4(PEER), &IpAddress::Ipv4(IP));
        if bad {
            let c = t.checksum();
            t.set_checksum(c ^ 0x5a5a);
        }
    }
    f
}

/// A TCP frame and whether its checksum is bad.
fn tcp_case() -> impl Strategy<Value = (Vec<u8>, bool)> {
    (
        proptest::collection::vec(any::<u8>(), 0..100),
        prop_oneof![Just(443u16), any::<u16>()],
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(payload, dport, syn, bad)| (tcp_frame(&payload, dport, syn, bad), bad))
}

/// Either fully arbitrary bytes, or bytes shaped like an Ethernet/IPv4 frame addressed to
/// the stack so that the IP, UDP, and ICMP validation paths are reached.
fn frame() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..1600),
        (
            proptest::collection::vec(any::<u8>(), 0..200),
            prop_oneof![Just(1u8), Just(17u8), any::<u8>()],
            any::<bool>(),
        )
            .prop_map(|(tail, proto, bcast)| {
                let mut f = Vec::new();
                f.extend_from_slice(&if bcast { [0xff; 6] } else { MAC });
                f.extend_from_slice(&[2, 0, 0, 0, 0, 2, 0x08, 0x00]);
                f.push(0x45);
                f.extend_from_slice(&tail);
                if f.len() > 23 {
                    f[23] = proto;
                }
                f
            }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// **Validates: Requirements 6.5**
    ///
    /// Feature: tcp-alt-svc, Property 3. **Validates: Requirements 1.6**
    #[test]
    fn frame_accounting(
        frames in proptest::collection::vec(frame(), 0..32),
        tcp in proptest::collection::vec(tcp_case(), 0..16),
    ) {
        let bad_tcp = tcp.iter().filter(|(_, bad)| *bad).count() as u64;
        let mut frames = frames;
        // Interleave the TCP frames with the others.
        for (i, (f, _)) in tcp.into_iter().enumerate() {
            let at = (i * 2).min(frames.len());
            frames.insert(at, f);
        }
        let mut s = NetStack::new(MemDevice::new(MAC, 1500), Instant::from_millis(0), 0);
        s.set_static_ipv4(
            Ipv4Cidr::new(Ipv4Addr::new(10, 0, 0, 5), 24),
            Some(Ipv4Addr::new(10, 0, 0, 1)),
        );
        let total = frames.len() as u64;
        for f in frames {
            s.device_mut().inject(f);
        }
        let mut now = 0;
        for _ in 0..(total + 2) {
            s.poll(Instant::from_millis(now));
            now += 10;
        }
        let c = s.counters();
        prop_assert_eq!(c.rx_frames, total);
        // Random frames may also be TCP with a bad checksum, so this is a lower bound.
        prop_assert!(c.rx_dropped_tcp >= bad_tcp, "{:?}", c);
        prop_assert_eq!(c.rx_frames, c.rx_accepted + c.rx_filtered + c.rx_dropped());
    }
}
