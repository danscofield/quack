//! Property 2: Preservation - t4g-style `CREATE_CQ` descriptors, queue outcomes and status logging.
//!
//! **Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.6**
//!
//! Baselines observed on the unfixed driver against the mock with no c7g rule:
//! TX CQ = `cq_caps_1` 0x20, `cq_caps_2` 2 words; RX CQ = 0x20, 4 words; `msix_vector` =
//! 0xFFFFFFFF; every CQ is created TX first, then RX, per queue pair; failed admin commands log
//! "failed: status N (name), extended status 0x0".
//!
//! Intentional change (ena-c7g-create-cq, MSI-X): when the PCI function has an MSI-X capability
//! the driver enables MSI-X and sends the queue pair's vector (`pair + 1`, shared by its tx and
//! rx CQ) in `msix_vector` instead of 0xFFFFFFFF. Every other byte of the descriptor is
//! unchanged, and a function without the capability still gets 0xFFFFFFFF.
//!
//! Needs the software device model: run with `--features mock`.
#![cfg(feature = "mock")]
use proptest::prelude::*;
use quack_ena::admin::{self, opcode, status};
use quack_ena::mock::{MockConfig, MockHal};
use quack_ena::{EnaConfig, EnaDevice, EnaError, InitStep, PciFunction, regs};

fn pci(llq: bool) -> PciFunction {
    PciFunction {
        vendor_id: regs::PCI_VENDOR_AMAZON,
        device_id: 0xec20,
        has_llq_bar: llq,
        ..PciFunction::default()
    }
}

fn cfg(pairs: usize, depth: u16, llq: bool) -> EnaConfig {
    EnaConfig {
        queue_pairs: pairs,
        queue_depth: depth,
        mtu: 1500,
        prefer_llq: llq,
        msi_address: None,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Property 2: Preservation. Without a c7g rule, every pair count and depth brings up all
    /// queues and sends the same CQ descriptors: 2-word TX, 4-word RX, interrupt bit. The vector
    /// is -1 without an MSI-X capability and `pair + 1` with one (the intentional change).
    #[test]
    fn cq_descriptors_and_outcomes_unchanged(
        pairs in 1usize..=8,
        depth_log2 in 2u32..=9,
        device_llq in any::<bool>(),
        prefer_llq in any::<bool>(),
        msix in any::<bool>(),
    ) {
        let depth = 1u16 << depth_log2;
        let hal = MockHal::with_config(MockConfig {
            llq_supported: device_llq,
            msix_table_size: if msix { 9 } else { 0 },
            ..MockConfig::default()
        });
        let mut dev = EnaDevice::probe_with(hal.clone(), pci(device_llq), cfg(pairs, depth, prefer_llq))
            .expect("probe");
        prop_assert_eq!(dev.queue_pair_count(), pairs);
        prop_assert_eq!(hal.live_queues(), (2 * pairs, 2 * pairs));
        prop_assert!(hal.admin_log().iter().all(|e| e.status == Some(status::SUCCESS)));

        let cmds = hal.create_cq_cmds();
        prop_assert_eq!(cmds.len(), 2 * pairs);
        for (i, c) in cmds.iter().enumerate() {
            let tx = i % 2 == 0;
            prop_assert_eq!(c.aq_common_descriptor.opcode, opcode::CREATE_CQ);
            prop_assert_eq!(c.cq_caps_1, admin::CQ_CAPS_1_INTERRUPT_MODE_ENABLED);
            prop_assert_eq!(c.cq_caps_1, 0x20);
            prop_assert_eq!(c.cq_caps_2, if tx { 2 } else { 4 });
            // Pair `i / 2` owns CQs `i` and `i + 1`; Linux gives it vector `pair + 1`.
            let expected = if msix { u32::try_from(i / 2 + 1).unwrap() } else { u32::MAX };
            prop_assert_eq!(c.msix_vector, expected);
            prop_assert_eq!(c.cq_depth, depth);
            prop_assert_ne!(c.cq_ba.phys(), 0);
            prop_assert_eq!(c.cq_ba.phys() % 4096, 0);
        }
        let _ = dev.queue_pair(0);
    }

    /// Property 2: Preservation. A failing admin command logs its status with the name from
    /// `status_name`, and the extended status; status 6 stays "unknown error".
    // The `ena-probe` feature retries a rejected `CREATE_CQ` with other driver behaviours.
    #[cfg_attr(feature = "ena-probe", ignore = "ena-probe retries a rejected CREATE_CQ")]
    #[test]
    fn failed_create_cq_logs_status_name(
        st in 1u8..=7,
        opc in prop_oneof![Just(opcode::CREATE_CQ), Just(opcode::CREATE_SQ)],
    ) {
        let hal = MockHal::with_config(MockConfig { llq_supported: false, ..MockConfig::default() });
        hal.inject_admin_error(opc, None, st, 1);
        let r = EnaDevice::probe(hal.clone(), pci(false));
        prop_assert_eq!(
            r.err(),
            Some(EnaError::DeviceError { step: InitStep::CreateQueues, status: u32::from(st) })
        );
        let name = match st {
            1 => "resource allocation failure",
            2 => "bad opcode",
            3 => "unsupported opcode",
            4 => "malformed request",
            5 => "illegal parameter",
            6 => "unknown error",
            _ => "resource busy",
        };
        let want = format!(
            "admin {} (opcode {opc}, command id ",
            if opc == opcode::CREATE_CQ { "CREATE_CQ" } else { "CREATE_SQ" }
        );
        let tail = format!("failed: status {st} ({name}), extended status 0x0");
        let lines = hal.log_lines();
        prop_assert!(
            lines.iter().any(|l| l.contains(&want) && l.contains(&tail)),
            "no matching line in {:?}",
            lines
        );
    }
}

#[cfg_attr(
    feature = "ena-probe",
    ignore = "ena-probe retries a rejected CREATE_CQ"
)]
#[test]
fn status_6_logs_unknown_error() {
    let hal = MockHal::with_config(MockConfig {
        llq_supported: false,
        ..MockConfig::default()
    });
    hal.inject_admin_error(opcode::CREATE_CQ, None, status::UNKNOWN_ERROR, 1);
    assert!(EnaDevice::probe(hal.clone(), pci(false)).is_err());
    assert!(
        hal.log_lines()
            .iter()
            .any(|l| l.contains("failed: status 6 (unknown error), extended status 0x0"))
    );
}
