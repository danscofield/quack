//! Property 5: receive replenishment (Requirement 5.3).
use alloc::vec::Vec;
use proptest::prelude::*;

use crate::mock::{MockConfig, MockHal};
use crate::queue::ENA_POLL_BUDGET;
use crate::{EnaConfig, EnaDevice, PciFunction, regs};

#[derive(Debug, Clone)]
enum Op {
    Good { len: usize, seed: u8 },
    Error,
    Poll,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (1usize..=1514, any::<u8>()).prop_map(|(len, seed)| Op::Good { len, seed }),
        1 => Just(Op::Error),
        2 => Just(Op::Poll),
    ]
}

fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// **Validates: Requirements 5.3**
    #[test]
    fn receive_replenishment(
        llq in any::<bool>(),
        depth in prop_oneof![Just(4u16), Just(8u16), Just(16u16)],
        ops in proptest::collection::vec(op(), 0..60),
    ) {
        let hal = MockHal::with_config(MockConfig::default());
        let pci = PciFunction {
            vendor_id: regs::PCI_VENDOR_AMAZON,
            device_id: 0xec20,
            has_llq_bar: llq,
            ..PciFunction::default()
        };
        let cfg = EnaConfig { queue_pairs: 1, queue_depth: depth, mtu: 1500, prefer_llq: llq, msi_address: None };
        let mut dev = EnaDevice::probe_with(hal.clone(), pci, cfg).expect("probe");
        let mut q = dev.queue_pair(0);
        let capacity = q.rx_buffers();

        let mut expected: Vec<Vec<u8>> = Vec::new();
        let mut delivered: Vec<Vec<u8>> = Vec::new();
        let mut errors = 0u64;
        let mut pending = 0usize;

        for op in &ops {
            match op {
                Op::Good { len, seed } => {
                    let f = bytes(*len, *seed);
                    if hal.inject_rx_frame(0, &f, false) {
                        expected.push(f);
                        pending += 1;
                    } else {
                        prop_assert_eq!(pending, capacity, "refused only when all buffers hold completions");
                    }
                }
                Op::Error => {
                    if hal.inject_rx_frame(0, &[], true) {
                        errors += 1;
                        pending += 1;
                    } else {
                        prop_assert_eq!(pending, capacity);
                    }
                }
                Op::Poll => {
                    let n = q.poll_rx(ENA_POLL_BUDGET, &mut |f| delivered.push(f.to_vec()));
                    prop_assert_eq!(n, pending);
                    pending = 0;
                    // Every buffer is posted again: exactly `capacity` probes are accepted.
                    for k in 0..capacity {
                        let probe = bytes(1 + k, 0xA5);
                        prop_assert!(hal.inject_rx_frame(0, &probe, false), "buffer {} not re-posted", k);
                        expected.push(probe);
                        pending += 1;
                    }
                    prop_assert!(!hal.inject_rx_frame(0, b"x", false), "more buffers posted than capacity");
                }
            }
        }
        q.poll_rx(ENA_POLL_BUDGET, &mut |f| delivered.push(f.to_vec()));
        prop_assert_eq!(&delivered, &expected);
        let c = dev.counters();
        prop_assert_eq!(c.rx_frames, expected.len() as u64);
        prop_assert_eq!(c.rx_errors, errors);
    }
}
