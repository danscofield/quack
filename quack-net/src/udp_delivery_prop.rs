//! Property 8: UDP delivery to bound sockets.
use alloc::vec;
use alloc::vec::Vec;
use proptest::prelude::*;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, IpAddress, IpProtocol,
    Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
};

use super::*;
use crate::mem::MemDevice;

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const PEER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];
const IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 5);
const MTU: usize = 1500;

fn frame(src: SocketAddrV4, dport: u16, payload: &[u8]) -> Vec<u8> {
    let l4 = 8 + payload.len();
    let eth = EthernetRepr {
        src_addr: EthernetAddress(PEER_MAC),
        dst_addr: EthernetAddress(MAC),
        ethertype: EthernetProtocol::Ipv4,
    };
    let ip = Ipv4Repr {
        src_addr: *src.ip(),
        dst_addr: IP,
        next_header: IpProtocol::Udp,
        payload_len: l4,
        hop_limit: 64,
    };
    let caps = ChecksumCapabilities::default();
    let mut buf = vec![0u8; 14 + 20 + l4];
    eth.emit(&mut EthernetFrame::new_unchecked(&mut buf[..]));
    ip.emit(&mut Ipv4Packet::new_unchecked(&mut buf[14..]), &caps);
    UdpRepr {
        src_port: src.port(),
        dst_port: dport,
    }
    .emit(
        &mut UdpPacket::new_unchecked(&mut buf[34..]),
        &IpAddress::Ipv4(*src.ip()),
        &IpAddress::Ipv4(IP),
        payload.len(),
        |p| p.copy_from_slice(payload),
        &caps,
    );
    buf
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// **Validates: Requirements 6.4**
    #[test]
    fn udp_delivered_only_to_the_bound_port(
        bound in proptest::collection::btree_set(1u16..=u16::MAX, 1..5),
        dport in 1u16..=u16::MAX,
        src_host in 10u8..=250,
        src_port in 1u16..=u16::MAX,
        payload in proptest::collection::vec(any::<u8>(), 0..1000),
    ) {
        prop_assume!(src_host != 5);
        let mut s = NetStack::new(MemDevice::new(MAC, MTU), Instant::from_millis(0), 0);
        s.set_static_ipv4(Ipv4Cidr::new(IP, 24), None);
        let handles: Vec<(u16, UdpSocketHandle)> =
            bound.iter().map(|&p| (p, s.udp_bind(p).unwrap())).collect();
        let src = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, src_host), src_port);
        s.device_mut().inject(frame(src, dport, &payload));
        s.poll(Instant::from_millis(0));

        let mut buf = [0u8; 1100];
        for (port, h) in handles {
            let got = s.udp_recv_from(h, &mut buf);
            if port == dport {
                let (n, from) = got.unwrap();
                prop_assert_eq!(&buf[..n], &payload[..]);
                prop_assert_eq!(from, src);
            } else {
                prop_assert_eq!(got, Err(RecvError::Empty));
            }
        }
    }
}
