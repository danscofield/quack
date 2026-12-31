//! Property 6: bounded completion batch.
//!
//! **Validates: Requirements 5.6**
#![cfg(feature = "mock")]

use proptest::prelude::*;
use quack_ena::mock::{MockConfig, MockHal};
use quack_ena::regs::PCI_VENDOR_AMAZON;
use quack_ena::{EnaConfig, EnaDevice, PciFunction};

const DEPTH: u16 = 32;

fn dev(llq: bool, auto_tx: bool) -> (MockHal, EnaDevice<MockHal>) {
    let hal = MockHal::with_config(MockConfig::default());
    hal.set_auto_tx_completion(auto_tx);
    let pci = PciFunction {
        vendor_id: PCI_VENDOR_AMAZON,
        device_id: 0xec20,
        has_llq_bar: llq,
        ..PciFunction::default()
    };
    let cfg = EnaConfig {
        queue_pairs: 1,
        queue_depth: DEPTH,
        mtu: 1500,
        prefer_llq: llq,
        msi_address: None,
    };
    let d = EnaDevice::probe_with(hal.clone(), pci, cfg).expect("probe");
    (hal, d)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// One `poll_rx` call handles at most `budget` completions, and repeated calls drain the
    /// whole backlog.
    #[test]
    fn poll_rx_is_bounded(llq in any::<bool>(), backlog in 0usize..=64, budget in 0usize..=70) {
        let (hal, mut d) = dev(llq, true);
        let mut q = d.queue_pair(0);
        let mut injected = 0usize;
        for _ in 0..backlog {
            if !hal.inject_rx_frame(0, &[0xab; 64], false) {
                break;
            }
            injected += 1;
        }
        let mut seen = 0usize;
        let n = q.poll_rx(budget, &mut |_| seen += 1);
        prop_assert!(n <= budget);
        prop_assert_eq!(n, injected.min(budget));
        prop_assert_eq!(seen, n);
        // Draining with a non-zero budget never exceeds it per call and loses nothing.
        let mut total = n;
        if budget > 0 {
            loop {
                let m = q.poll_rx(budget, &mut |_| {});
                prop_assert!(m <= budget);
                if m == 0 { break; }
                total += m;
            }
            prop_assert_eq!(total, injected);
        }
    }

    /// One `poll_tx_completions` call releases at most `budget` completions.
    #[test]
    fn poll_tx_completions_is_bounded(llq in any::<bool>(), backlog in 0usize..=32, budget in 0usize..=40) {
        let (_hal, mut d) = dev(llq, true);
        let mut q = d.queue_pair(0);
        let mut sent = 0usize;
        for _ in 0..backlog {
            if q.try_send(&[0x55; 100]).is_err() {
                break;
            }
            sent += 1;
        }
        let n = q.poll_tx_completions(budget);
        prop_assert!(n <= budget);
        prop_assert_eq!(n, sent.min(budget));
        let mut total = n;
        if budget > 0 {
            loop {
                let m = q.poll_tx_completions(budget);
                prop_assert!(m <= budget);
                if m == 0 { break; }
                total += m;
            }
            prop_assert_eq!(total, sent);
        }
    }
}
