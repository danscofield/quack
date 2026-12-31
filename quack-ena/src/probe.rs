//! `ena-probe`: retry the bring-up with other combinations of Linux-driver behaviours.
//!
//! Debug-only (cargo feature `ena-probe`); the default build never compiles this module. On
//! c7g.xlarge the first `CREATE_CQ` fails with status 6 although the handshake matches Linux,
//! FreeBSD and DPDK step by step. This module runs a fixed matrix of [`Knobs`] over the whole
//! bring-up. Each attempt starts with a full device reset and repeats the bring-up from the admin
//! queue onward, and the console gets one line per attempt:
//!
//! ```text
//! ena-probe: attempt 3/18 [unmask=0 depth=1 llqv2=0 gets=0 entry128=0] -> CREATE_CQ status 6
//! ```
//!
//! DMA memory is recycled between attempts ([`Recycler`]), and every MSI-X table entry is masked
//! again after each attempt, so no attempt leaves a vector unmasked. Entries only ever point at
//! the private sink page of the attempt that wrote them, and sink pages are never freed.
//!
//! After the matrix, the first combination that created queues is run once more on the real
//! platform handle and boot continues with that device. If none worked, the error of the first
//! attempt (the unmodified bring-up) is returned.
use alloc::vec::Vec;
use core::cell::RefCell;
use core::time::Duration;

use crate::admin::opcode;
use crate::device::{
    EnaConfig, EnaDevice, Knobs, PciFunction, Switches, step_probe, step_reset,
};
use crate::diag::{opcode_name, status_name};
use crate::hal::{DmaBuf, Hal, Instant};
use crate::{EnaError, msix};

/// Knob names, in bit order of the matrix masks.
///
/// There used to be a `hostinfo` knob. Run 5 found that Linux host info is what c7g needs, and it
/// is now the default of every bring-up, so the knob is gone and the remaining ones moved down.
const NAMES: [&str; 5] = ["unmask", "depth", "llqv2", "gets", "entry128"];
/// Every knob except `entry128` (which Linux does not do): the closest to the Linux driver.
const LINUX_LIKE: u8 = 0b0_1111;
/// Every knob.
const ALL: u8 = 0b1_1111;

fn knobs_of(mask: u8) -> Knobs {
    let on = |i: u8| mask & (1 << i) != 0;
    Knobs {
        unmask: on(0),
        depth: on(1),
        llqv2: on(2),
        gets: on(3),
        entry128: on(4),
    }
}

/// The attempts, as knob bitmasks: nothing (the unmodified bring-up), each knob alone, the Linux
/// like set and every knob, then every pair.
fn matrix() -> Vec<u8> {
    let mut m = Vec::new();
    m.push(0);
    m.extend((0..NAMES.len()).map(|i| 1u8 << i));
    m.push(LINUX_LIKE);
    m.push(ALL);
    for a in 0..NAMES.len() {
        for b in a + 1..NAMES.len() {
            m.push(1 << a | 1 << b);
        }
    }
    m
}

/// `[unmask=1 depth=0 ...]`.
struct Label(u8);

impl core::fmt::Display for Label {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("[")?;
        for (i, n) in NAMES.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{n}={}", u8::from(self.0 & (1 << i) != 0))?;
        }
        f.write_str("]")
    }
}

/// A [`Hal`] that hands the same DMA buffers out again after [`Recycler::rewind`], zeroed, so
/// attempts that allocate the same sizes in the same order use no new memory. The platform has no
/// way to free DMA memory through [`Hal`], and the device is reset before a buffer is reused.
pub(crate) struct Recycler<'a, H: Hal> {
    inner: &'a H,
    /// Buffers with their original length and whether the current attempt took them.
    pool: RefCell<Vec<(DmaBuf, bool)>>,
}

impl<'a, H: Hal> Recycler<'a, H> {
    pub(crate) fn new(inner: &'a H) -> Self {
        Self {
            inner,
            pool: RefCell::new(Vec::new()),
        }
    }

    /// Make every buffer available again.
    pub(crate) fn rewind(&self) {
        for (_, used) in self.pool.borrow_mut().iter_mut() {
            *used = false;
        }
    }

    /// Buffers ever taken from the platform.
    #[cfg(test)]
    pub(crate) fn buffers(&self) -> usize {
        self.pool.borrow().len()
    }
}

impl<H: Hal> Hal for Recycler<'_, H> {
    fn mmio_read32(&self, bar: u8, off: usize) -> u32 {
        self.inner.mmio_read32(bar, off)
    }
    fn mmio_write32(&self, bar: u8, off: usize, v: u32) {
        self.inner.mmio_write32(bar, off, v);
    }
    fn mmio_write_block(&self, bar: u8, off: usize, data: &[u8]) {
        self.inner.mmio_write_block(bar, off, data);
    }
    fn pci_config_read32(&self, off: u16) -> u32 {
        self.inner.pci_config_read32(off)
    }
    fn pci_config_write32(&self, off: u16, v: u32) {
        self.inner.pci_config_write32(off, v);
    }
    fn bar_size(&self, bar: u8) -> u64 {
        self.inner.bar_size(bar)
    }
    fn dma_alloc(&self, len: usize, align: usize) -> DmaBuf {
        let mut pool = self.pool.borrow_mut();
        // A reused buffer may be somewhat larger than asked for, never wastefully so.
        let fits = |b: &DmaBuf| {
            b.len >= len
                && b.len <= len.saturating_mul(2).max(len + 4096)
                && b.phys % align.max(1) as u64 == 0
        };
        if let Some((b, used)) = pool.iter_mut().find(|(b, used)| !*used && fits(b)) {
            *used = true;
            // SAFETY: `b` is a live allocation of `b.len >= len` bytes from the platform, and the
            // device was reset before this attempt began, so it no longer writes to it.
            unsafe { core::ptr::write_bytes(b.virt, 0, len) };
            return DmaBuf { len, ..*b };
        }
        let b = self.inner.dma_alloc(len, align);
        pool.push((b, true));
        b
    }
    fn now(&self) -> Instant {
        self.inner.now()
    }
    fn sleep(&self, d: Duration) {
        self.inner.sleep(d);
    }
    fn barrier_write(&self) {
        self.inner.barrier_write();
    }
    fn log(&self, args: core::fmt::Arguments<'_>) {
        self.inner.log(args);
    }
}

/// Bring the device up. Only a `CREATE_CQ` rejection starts the matrix; any other outcome of the
/// first, unmodified attempt is returned as it is. When the matrix finds a combination that
/// creates queues, boot continues with the first one, after a last full reset.
pub(crate) fn run<H: Hal>(
    hal: H,
    pci: PciFunction,
    cfg: EnaConfig,
    switches: Switches,
) -> Result<EnaDevice<H>, EnaError> {
    step_probe(&hal)?;
    let plan = matrix();
    let total = plan.len();
    let log_attempt = |n: usize, mask: u8, ok: bool, err: Option<EnaError>, failed: Option<(u8, u8)>| {
        let label = Label(mask);
        match (ok, err, failed) {
            (true, _, _) => hal.log(format_args!(
                "ena-probe: attempt {n}/{total} {label} -> queues created"
            )),
            (false, _, Some((op, st))) => hal.log(format_args!(
                "ena-probe: attempt {n}/{total} {label} -> {} status {st} ({})",
                opcode_name(op),
                status_name(st)
            )),
            (false, e, None) => hal.log(format_args!(
                "ena-probe: attempt {n}/{total} {label} -> FAILED: {}",
                e.map_or(alloc::string::String::new(), |e| alloc::format!("{e}"))
            )),
        }
    };

    // Attempt 1: the normal bring-up, on the real handle.
    let caps = step_reset(&hal)?;
    let mut failed = None;
    let first_error =
        match EnaDevice::setup(&hal, pci, &cfg, switches, knobs_of(plan[0]), caps, &mut failed) {
            Ok((admin, c)) => return Ok(EnaDevice::assemble(hal, pci, admin, c)),
            Err(e) => e,
        };
    if failed.map(|(op, _)| op) != Some(opcode::CREATE_CQ) {
        return Err(first_error);
    }
    log_attempt(1, plan[0], false, Some(first_error), failed);
    msix::mask_all(&hal, pci);
    hal.log(format_args!(
        "ena-probe: CREATE_CQ rejected; {} more attempts, 1 queue pair each, device reset before every attempt",
        total - 1
    ));

    // One queue pair is enough to tell whether `CREATE_CQ` works and keeps the attempts small.
    let attempt_cfg = EnaConfig {
        queue_pairs: 1,
        ..cfg
    };
    let mut first_ok = None;
    {
        let rec = Recycler::new(&hal);
        for (i, &mask) in plan.iter().enumerate().skip(1) {
            rec.rewind();
            // A failed reset cannot be retried; report it like the normal bring-up does.
            let caps = step_reset(&rec)?;
            let mut failed = None;
            let r = EnaDevice::setup(&rec, pci, &attempt_cfg, switches, knobs_of(mask), caps, &mut failed);
            log_attempt(i + 1, mask, r.is_ok(), r.as_ref().err().copied(), failed);
            if r.is_ok() {
                first_ok.get_or_insert(mask);
            }
            drop(r);
            // No attempt may leave a vector unmasked.
            msix::mask_all(&rec, pci);
        }
    }
    let Some(mask) = first_ok else {
        hal.log(format_args!("ena-probe: no combination created queues"));
        return Err(first_error);
    };
    hal.log(format_args!(
        "ena-probe: continuing boot with {} (full reset, {} queue pair(s))",
        Label(mask),
        cfg.queue_pairs
    ));
    let caps = step_reset(&hal)?;
    let (admin, c) = EnaDevice::setup(&hal, pci, &cfg, switches, knobs_of(mask), caps, &mut None)?;
    Ok(EnaDevice::assemble(hal, pci, admin, c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockConfig, MockHal, ProbeNeed};
    use crate::regs;

    fn pci() -> PciFunction {
        PciFunction {
            vendor_id: regs::PCI_VENDOR_AMAZON,
            device_id: 0xec20,
            has_llq_bar: true,
            ..PciFunction::default()
        }
    }

    fn probe(need: Option<ProbeNeed>) -> (MockHal, Result<EnaDevice<MockHal>, EnaError>) {
        let hal = MockHal::with_config(MockConfig {
            probe_needs: need,
            ..MockConfig::default()
        });
        let r = EnaDevice::probe(hal.clone(), pci());
        (hal, r)
    }

    fn attempts(hal: &MockHal) -> Vec<String> {
        hal.log_lines()
            .into_iter()
            .filter(|l| l.starts_with("ena-probe: attempt"))
            .collect()
    }

    #[test]
    fn matrix_order_and_size() {
        let m = matrix();
        assert_eq!(m.len(), 18);
        assert_eq!(&m[..7], &[0, 1, 2, 4, 8, 16, LINUX_LIKE]);
        assert_eq!(m[7], ALL);
        assert_eq!(m[8], 0b11, "pairs follow");
        assert_eq!(*m.last().unwrap(), 0b1_1000);
        let mut sorted = m.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), m.len(), "no combination repeats");
    }

    #[test]
    fn healthy_device_boots_with_the_first_attempt_and_never_runs_the_matrix() {
        let (hal, r) = probe(None);
        let dev = r.expect("probe");
        assert_eq!(dev.queue_pair_count(), 4);
        assert!(attempts(&hal).is_empty());
        assert!(!hal.log_lines().iter().any(|l| l.starts_with("ena-probe")));
    }

    #[test]
    fn other_failures_do_not_start_the_matrix() {
        let hal = MockHal::with_config(MockConfig::default());
        hal.inject_admin_error(crate::admin::opcode::SET_FEATURE, Some(crate::admin::feature::AENQ_CONFIG), 5, 1);
        let r = EnaDevice::probe(hal.clone(), pci());
        assert!(r.is_err());
        assert!(!hal.log_lines().iter().any(|l| l.starts_with("ena-probe")));
    }

    #[test]
    fn each_single_knob_is_found_and_used_for_boot() {
        for (bit, need) in [
            ProbeNeed::Unmask,
            ProbeNeed::Depth,
            ProbeNeed::LlqV2,
            ProbeNeed::Gets,
            ProbeNeed::Entry128,
        ]
        .into_iter()
        .enumerate()
        {
            let (hal, r) = probe(Some(need));
            let dev = r.unwrap_or_else(|e| panic!("{need:?}: {e}"));
            assert_eq!(dev.queue_pair_count(), 4, "{need:?}");
            let a = attempts(&hal);
            // The baseline and every attempt without the knob are rejected with status 6.
            assert!(a[0].ends_with("-> CREATE_CQ status 6 (unknown error)"), "{need:?}: {}", a[0]);
            let ok: Vec<usize> = a
                .iter()
                .enumerate()
                .filter(|(_, l)| l.ends_with("queues created"))
                .map(|(i, _)| i)
                .collect();
            assert!(!ok.is_empty(), "{need:?}");
            // Attempt `bit + 2` is the knob alone (attempt 1 is the baseline).
            assert!(ok.contains(&(bit + 1)), "{need:?}: {ok:?}");
            // Exactly the combinations that include the knob work: 1 single + the two big sets
            // (entry128 is outside the Linux-like set) + the pairs with it.
            let with_knob = matrix().iter().filter(|m| **m & (1 << bit) != 0).count();
            assert_eq!(ok.len(), with_knob, "{need:?}");
            // Boot continued with the first working combination: the knob alone.
            let boot = hal
                .log_lines()
                .into_iter()
                .find(|l| l.starts_with("ena-probe: continuing boot"))
                .expect("boot line");
            assert!(boot.contains(&alloc::format!("{}=1", NAMES[bit])), "{boot}");
            // The device left reset with the knob's behaviour in place.
            assert_eq!(hal.live_queues(), (8, 8), "{need:?}: final bring-up made 4 pairs");
        }
    }

    #[test]
    fn unfixable_device_reports_the_baseline_failure_and_stays_masked() {
        // The device demands 128 B LLQ entries but offers no LLQ, so no combination can work.
        let hal = MockHal::with_config(MockConfig {
            probe_needs: Some(ProbeNeed::Entry128),
            llq_supported: false,
            ..MockConfig::default()
        });
        let err = EnaDevice::probe(hal.clone(), pci()).expect_err("every attempt fails");
        assert_eq!(
            err,
            EnaError::DeviceError {
                step: crate::InitStep::CreateQueues,
                status: 6
            }
        );
        let a = attempts(&hal);
        assert_eq!(a.len(), 18);
        assert!(a.iter().all(|l| l.contains("CREATE_CQ status 6")), "{a:?}");
        assert!(hal.log_lines().iter().any(|l| l == "ena-probe: no combination created queues"));
        // Every vector is masked again, whatever the attempts did.
        let st = hal.msix_state().expect("capability");
        assert!(st.table.iter().all(|e| e.control & 1 == 1), "{st:?}");
    }

    #[test]
    fn unmasked_vectors_are_masked_again_after_each_attempt() {
        // `Unmask` unmasks entries during the attempt; afterwards the table is fully masked.
        let (hal, r) = probe(Some(ProbeNeed::Unmask));
        let dev = r.expect("probe");
        // The final bring-up, with the knob, leaves the admin vector and pair 0's vector open.
        let st = hal.msix_state().expect("capability");
        let open: Vec<usize> = st
            .table
            .iter()
            .enumerate()
            .filter(|(_, e)| e.control & 1 == 0)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(open, [0, 1, 2, 3, 4], "admin vector and the four pair vectors");
        // They all target the sink page of the device that is running.
        let sink = st.table[0].address;
        assert!(sink != 0 && st.table.iter().all(|e| e.address == sink));
        assert_eq!(dev.queue_pair_count(), 4);
    }

    #[test]
    fn recycler_reuses_buffers_after_rewind() {
        let hal = MockHal::new();
        let rec = Recycler::new(&hal);
        let a = rec.dma_alloc(4096, 4096);
        let b = rec.dma_alloc(512, 64);
        assert_ne!(a.phys, b.phys);
        // SAFETY: `a` is a live 4096-byte allocation.
        unsafe { core::ptr::write_bytes(a.virt, 0xaa, a.len) };
        rec.rewind();
        let a2 = rec.dma_alloc(4096, 4096);
        let b2 = rec.dma_alloc(512, 64);
        assert_eq!((a.phys, b.phys), (a2.phys, b2.phys));
        // SAFETY: `a2` is a live 4096-byte allocation.
        assert!(unsafe { core::slice::from_raw_parts(a2.virt, a2.len) }.iter().all(|&x| x == 0));
        assert_eq!(rec.buffers(), 2);
        // A size that does not fit gets new memory.
        let c = rec.dma_alloc(64 * 1024, 4096);
        assert_ne!(c.phys, a.phys);
        assert_eq!(rec.buffers(), 3);
    }
}
