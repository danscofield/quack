//! Property 9: frame accounting.

use alloc::vec::Vec;
use core::net::Ipv4Addr;
use proptest::prelude::*;
use smoltcp::time::Instant;
use smoltcp::wire::Ipv4Cidr;

use crate::mem::MemDevice;
use crate::NetStack;

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];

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
    #[test]
    fn frame_accounting(frames in proptest::collection::vec(frame(), 0..32)) {
        let mut s = NetStack::new(MemDevice::new(MAC, 1500), Instant::from_millis(0));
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
        prop_assert_eq!(c.rx_frames, c.rx_accepted + c.rx_filtered + c.rx_dropped());
    }
}
