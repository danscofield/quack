//! Property 4: ENA ring conservation and back-pressure.
//!
//! **Validates: Requirements 5.1, 5.2, 5.4, 5.5, 5.7**
//!
//! Needs the software device model: run with `--features mock`.
#![cfg(feature = "mock")]

use proptest::prelude::*;
use quack_ena::mock::{MockConfig, MockHal};
use quack_ena::{EnaConfig, EnaDevice, PciFunction, TxFull, regs};
use std::collections::VecDeque;

#[derive(Debug, Clone)]
enum Op {
    /// Send a frame of this length; with `err`, ask the device to fail the next transmit first.
    Send { len: usize, err: bool },
    /// Let the device post up to this many held completions.
    Release(usize),
    /// Poll the completion queue with this budget.
    Poll(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (1usize..=1514, any::<bool>()).prop_map(|(len, err)| Op::Send { len, err }),
        2 => (0usize..8).prop_map(Op::Release),
        2 => (0usize..8).prop_map(Op::Poll),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn ring_conservation_and_back_pressure(
        llq in any::<bool>(),
        depth_log2 in 2u32..=4,
        ops in proptest::collection::vec(op(), 1..120),
    ) {
        let hal = MockHal::with_config(MockConfig::default());
        hal.set_auto_tx_completion(false);
        let pci = PciFunction {
            vendor_id: regs::PCI_VENDOR_AMAZON,
            device_id: 0xec20,
            has_llq_bar: llq,
            ..PciFunction::default()
        };
        let cfg = EnaConfig {
            queue_pairs: 1,
            queue_depth: 1 << depth_log2,
            mtu: 1500,
            prefer_llq: llq,
            msi_address: None,
        };
        let mut dev = EnaDevice::probe_with(hal.clone(), pci, cfg).expect("probe");
        let mut q = dev.queue_pair(0);
        let cap = q.tx_capacity();
        prop_assert!(cap > 0);

        // Model: submitted-but-unpolled frames, in order, as `(failed, released_by_device)`.
        let mut inflight: VecDeque<(bool, bool)> = VecDeque::new();
        let mut err_pending = 0u64;
        let (mut completed, mut errored) = (0u64, 0u64);

        for o in ops {
            match o {
                Op::Send { len, err } => {
                    if err {
                        hal.inject_tx_error(1);
                        err_pending += 1;
                    }
                    let frame = vec![0xa5u8; len];
                    let res = q.try_send(&frame);
                    if inflight.len() == cap {
                        prop_assert_eq!(res, Err(TxFull));
                    } else {
                        prop_assert_eq!(res, Ok(()));
                        let failed = err_pending > 0;
                        err_pending = err_pending.saturating_sub(1);
                        inflight.push_back((failed, false));
                    }
                }
                Op::Release(n) => {
                    let want = inflight.iter().filter(|e| !e.1).count().min(n);
                    prop_assert_eq!(hal.release_tx_completions(n), want);
                    for e in inflight.iter_mut().filter(|e| !e.1).take(want) {
                        e.1 = true;
                    }
                }
                Op::Poll(budget) => {
                    let ready = inflight.iter().take_while(|e| e.1).count().min(budget);
                    prop_assert_eq!(q.poll_tx_completions(budget), ready);
                    for _ in 0..ready {
                        let (failed, _) = inflight.pop_front().unwrap();
                        if failed { errored += 1 } else { completed += 1 }
                    }
                }
            }
            // Conservation: free plus in-flight equals the pool size.
            prop_assert_eq!(q.tx_free() + inflight.len(), cap);
            let c = q.counters();
            prop_assert_eq!(c.tx_frames, completed);
            prop_assert_eq!(c.tx_errors, errored);
            prop_assert_eq!(c.tx_dropped, 0);
        }
    }
}
