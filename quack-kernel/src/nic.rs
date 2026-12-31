//! ENA bring-up on the kernel: PCI function selection, the target [`Hal`], and the
//! [`NetDevice`] adapter for the network stack.
//!
//! The selection logic and the adapter are plain Rust and tested on the host against the
//! software ENA model. The target `Hal` (`target` module) is bare-metal only.
use crate::pci::PciDevice;
use quack_ena::{ENA_POLL_BUDGET, EnaCounters, EnaDevice, Hal, PciFunction, regs};
use quack_net::{NetDevice, Receive, TxFull};
use core::cell::UnsafeCell;

/// First PCI function that is an ENA device (Requirement 4.1).
#[must_use]
pub fn find_ena(devices: &[PciDevice]) -> Option<&PciDevice> {
    devices.iter().find(|d| regs::is_ena_device(d.vendor, d.device))
}

/// Describes `d` for the driver. BAR2 counts as present when it has a size.
#[must_use]
pub fn pci_function(d: &PciDevice) -> PciFunction {
    PciFunction {
        vendor_id: d.vendor,
        device_id: d.device,
        bus: d.bus,
        device: d.dev,
        function: d.func,
        has_llq_bar: d.bars[usize::from(regs::BAR_LLQ)].size != 0,
    }
}

/// An ENA queue pair presented as a [`NetDevice`] (Requirements 5.1, 5.3).
#[derive(Debug)]
pub struct EnaNic<H: Hal> {
    dev: EnaDevice<H>,
    queue: usize,
}

impl<H: Hal> EnaNic<H> {
    /// Uses queue pair `queue` of `dev`.
    ///
    /// # Panics
    /// If `queue >= dev.queue_pair_count()`.
    #[must_use]
    pub fn new(dev: EnaDevice<H>, queue: usize) -> Self {
        assert!(queue < dev.queue_pair_count(), "ENA queue pair {queue} does not exist");
        Self { dev, queue }
    }

    /// Packet counters summed over every queue pair, for the stats registry.
    #[must_use]
    pub fn counters(&self) -> EnaCounters {
        self.dev.counters()
    }

    /// The underlying device.
    #[must_use]
    pub fn device(&self) -> &EnaDevice<H> {
        &self.dev
    }
}

fn send_variable<H: Hal>(
    qp: &mut quack_ena::QueuePair<'_, H>,
    len: usize,
    fill: &mut dyn FnMut(&mut [u8]) -> usize,
) -> Result<(), TxFull> {
    if qp.tx_free() == 0 {
        qp.poll_tx_completions(ENA_POLL_BUDGET);
    }
    qp.try_send_variable(len, fill).map_err(|_| TxFull)
}

fn receive<H: Hal>(
    qp: &mut quack_ena::QueuePair<'_, H>,
    budget: usize,
    sink: &mut Receive<'_>,
) -> usize {
    qp.poll_tx_completions(ENA_POLL_BUDGET);
    qp.poll_rx_with_tx(budget, |frame, tx| {
        sink(frame, &mut |len, fill| tx.try_send_with(len, fill).map_err(|_| TxFull))
    })
}

impl<H: Hal> NetDevice for EnaNic<H> {
    fn mac(&self) -> [u8; 6] {
        self.dev.mac()
    }

    fn mtu(&self) -> usize {
        usize::from(self.dev.mtu())
    }

    fn try_send(&mut self, frame: &[u8]) -> Result<(), TxFull> {
        let mut qp = self.dev.queue_pair(self.queue);
        if qp.try_send(frame).is_ok() {
            return Ok(());
        }
        // Out of transmit buffers: reclaim finished ones and retry once.
        qp.poll_tx_completions(ENA_POLL_BUDGET);
        qp.try_send(frame).map_err(|_| TxFull)
    }

    fn try_send_variable(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8]) -> usize) -> Result<(), TxFull> {
        send_variable(&mut self.dev.queue_pair(self.queue), len, fill)
    }

    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize {
        receive(&mut self.dev.queue_pair(self.queue), budget, sink)
    }
    fn irq_capable(&self) -> bool {
        self.dev.queue_interrupts_routed(self.queue)
    }
    fn arm_irq(&mut self) {
        self.dev.queue_pair(self.queue).arm_interrupt();
    }
}

/// An ENA device whose queue pairs are shared between cores, one pair per core.
///
/// Each core takes its own queue pair with [`SharedEna::queue`]. A queue pair owns its rings,
/// buffer pool, and counters, and the admin queue is not used after bring-up, so cores that
/// use different queue pairs touch disjoint state.
#[derive(Debug)]
pub struct SharedEna<H: Hal> {
    dev: UnsafeCell<EnaDevice<H>>,
    queues: usize,
}
// SAFETY: see the type documentation. `EnaQueueNic` is the only access after construction and
// the `queue` contract gives each queue pair to at most one core.
unsafe impl<H: Hal + Send> Sync for SharedEna<H> {}
impl<H: Hal> SharedEna<H> {
    /// Wraps an initialized device.
    #[must_use]
    pub fn new(dev: EnaDevice<H>) -> Self {
        let queues = dev.queue_pair_count();
        Self { dev: UnsafeCell::new(dev), queues }
    }
    /// Number of queue pairs.
    #[must_use]
    pub fn queue_count(&self) -> usize {
        self.queues
    }
    /// MAC address of the device.
    #[must_use]
    pub fn mac(&self) -> [u8; 6] {
        // SAFETY: the identity fields are written only during probe.
        unsafe { (*self.dev.get()).mac() }
    }
    /// The [`NetDevice`] for queue pair `queue`.
    ///
    /// # Safety
    /// Call at most once per `queue`, and only use the result on one core at a time.
    ///
    /// # Panics
    /// If `queue >= queue_count()`.
    #[must_use]
    pub unsafe fn queue(&'static self, queue: usize) -> EnaQueueNic<H> {
        assert!(queue < self.queues, "ENA queue pair {queue} does not exist");
        EnaQueueNic { shared: self, queue }
    }
}
/// One queue pair of a [`SharedEna`] as a [`NetDevice`].
#[derive(Debug)]
pub struct EnaQueueNic<H: Hal + 'static> {
    shared: &'static SharedEna<H>,
    queue: usize,
}
impl<H: Hal> EnaQueueNic<H> {
    /// Counters of this queue pair.
    #[must_use]
    pub fn counters(&mut self) -> EnaCounters {
        self.with_queue(|qp| qp.counters())
    }
    /// Index of this queue pair.
    #[must_use]
    pub fn queue_index(&self) -> usize {
        self.queue
    }
    /// Diagnostic snapshot of this queue pair's receive ring.
    #[must_use]
    pub fn rx_state(&mut self) -> quack_ena::RxQueueState {
        self.with_queue(|qp| qp.rx_state())
    }
    fn with_queue<R>(&mut self, f: impl FnOnce(&mut quack_ena::QueuePair<'_, H>) -> R) -> R {
        // SAFETY: this core owns queue pair `self.queue` (contract of `SharedEna::queue`), and
        // `queue_pair` only touches that pair's state.
        let dev = unsafe { &mut *self.shared.dev.get() };
        f(&mut dev.queue_pair(self.queue))
    }
}
impl<H: Hal> NetDevice for EnaQueueNic<H> {
    fn mac(&self) -> [u8; 6] {
        self.shared.mac()
    }
    fn mtu(&self) -> usize {
        // SAFETY: written only during probe.
        usize::from(unsafe { (*self.shared.dev.get()).mtu() })
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), TxFull> {
        self.with_queue(|qp| {
            if qp.try_send(frame).is_ok() {
                return Ok(());
            }
            qp.poll_tx_completions(ENA_POLL_BUDGET);
            qp.try_send(frame).map_err(|_| TxFull)
        })
    }
    fn try_send_variable(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8]) -> usize) -> Result<(), TxFull> {
        self.with_queue(|qp| send_variable(qp, len, fill))
    }
    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize {
        self.with_queue(|qp| receive(qp, budget, sink))
    }
    fn irq_capable(&self) -> bool {
        // SAFETY: `routed` is written only during bring-up, before queue pairs are handed out.
        unsafe { (*self.shared.dev.get()).queue_interrupts_routed(self.queue) }
    }
    fn arm_irq(&mut self) {
        // A method path cannot be used here: it fails higher-ranked lifetime inference.
        #[allow(clippy::redundant_closure_for_method_calls)]
        self.with_queue(|qp| qp.arm_interrupt());
    }
}
/// Bare-metal `Hal`, BAR mapping, and device bring-up.
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
pub mod target {
    extern crate alloc;

    use super::{EnaNic, find_ena, pci_function};
    use crate::console::CONSOLE;
    use crate::fault::halt;
    use crate::irq;
    use crate::irqmode::Policy;
    use crate::mm::{HEAP, map_device, map_write_combine};
    use crate::pci::PciDevice;
    use crate::platform;
    use core::alloc::Layout;
    use core::arch::asm;
    use core::fmt;
    use core::time::Duration;
    use quack_ena::{DmaBuf, EnaConfig, EnaDevice, Hal, Instant, MsiTarget, regs};
    use quack_mem::DmaAllocator;

    /// Identity mapped MMIO window of one BAR.
    #[derive(Clone, Copy, Debug, Default)]
    struct Window {
        base: u64,
        len: u64,
    }

    /// [`Hal`] over mapped PCI BARs, the kernel DMA allocator, and the architectural timer.
    ///
    /// Every memory BAR of the function is mapped, because the MSI-X table and PBA sit in a BAR
    /// named by the capability (BAR1 on the Graviton ENA functions seen so far).
    #[derive(Clone, Copy, Debug)]
    pub struct TargetHal {
        bars: [Window; 6],
        /// PCI address of the ENA function, for configuration space access.
        bdf: (u8, u8, u8),
    }

    fn fatal(args: fmt::Arguments<'_>) -> ! {
        CONSOLE.write_fmt_fault(format_args!("*** FATAL: {args}\n"));
        halt()
    }

    impl TargetHal {
        fn window(&self, bar: u8, off: usize, n: usize) -> u64 {
            let w = match self.bars.get(usize::from(bar)) {
                Some(w) if w.len != 0 => *w,
                _ => fatal(format_args!("ENA access to unmapped BAR{bar}")),
            };
            let end = (off as u64).checked_add(n as u64);
            if end.is_none_or(|e| e > w.len) {
                fatal(format_args!("ENA MMIO BAR{bar}+{off:#x} outside {:#x} byte window", w.len));
            }
            w.base + off as u64
        }
    }

    impl Hal for TargetHal {
        fn mmio_read32(&self, bar: u8, off: usize) -> u32 {
            let a = self.window(bar, off, 4);
            // SAFETY: `window` checked the address lies in a mapped BAR; it is 4-aligned.
            unsafe { crate::mmio::read32(a) }
        }

        fn mmio_write32(&self, bar: u8, off: usize, v: u32) {
            let a = self.window(bar, off, 4);
            // SAFETY: as for `mmio_read32`.
            unsafe { crate::mmio::write32(a, v) }
        }

        /// Wide stores in increasing order into the write-combining BAR2 mapping, then a
        /// `dsb st` so the combined line is pushed out before the doorbell.
        fn mmio_write_block(&self, bar: u8, off: usize, data: &[u8]) {
            let base = self.window(bar, off, data.len().next_multiple_of(4));
            let mut i = 0;
            while i < data.len() {
                let a = base + i as u64;
                let rest = &data[i..];
                if a % 8 == 0 && rest.len() >= 8 {
                    let mut w = [0u8; 8];
                    w.copy_from_slice(&rest[..8]);
                    // SAFETY: inside the mapped BAR (checked above) and 8-aligned.
                    unsafe { core::ptr::write_volatile(a as *mut u64, u64::from_le_bytes(w)) };
                    i += 8;
                } else {
                    let mut w = [0u8; 4];
                    let n = rest.len().min(4);
                    w[..n].copy_from_slice(&rest[..n]);
                    // SAFETY: inside the mapped BAR (zero padding stays within the rounded range)
                    // and 4-aligned because `off` is a multiple of 4.
                    unsafe { core::ptr::write_volatile(a as *mut u32, u32::from_le_bytes(w)) };
                    i += 4;
                }
            }
            // SAFETY: barrier only.
            unsafe { asm!("dsb st", options(nostack, preserves_flags)) };
        }

        fn pci_config_read32(&self, off: u16) -> u32 {
            let (b, d, f) = self.bdf;
            platform::pci_config_read32(b, d, f, off).unwrap_or(u32::MAX)
        }

        fn pci_config_write32(&self, off: u16, v: u32) {
            let (b, d, f) = self.bdf;
            if !platform::pci_config_write32(b, d, f, off, v) {
                fatal(format_args!("no ECAM window covers PCI bus {b}"));
            }
        }

        fn bar_size(&self, bar: u8) -> u64 {
            self.bars.get(usize::from(bar)).map_or(0, |w| w.len)
        }

        fn dma_alloc(&self, len: usize, align: usize) -> DmaBuf {
            let Some(b) = DmaAllocator::new(&HEAP).alloc(len, align) else {
                alloc::alloc::handle_alloc_error(Layout::from_size_align(len, align.max(1)).unwrap_or(Layout::new::<u8>()))
            };
            DmaBuf { virt: b.virt.as_ptr(), phys: b.phys, len: b.len }
        }

        fn now(&self) -> Instant {
            Instant::from_nanos(platform::now_micros().saturating_mul(1000))
        }

        fn sleep(&self, d: Duration) {
            let end = self.now().saturating_add(d);
            while self.now() < end {
                core::hint::spin_loop();
            }
        }

        fn barrier_write(&self) {
            // SAFETY: barrier only.
            unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        }

        fn log(&self, args: fmt::Arguments<'_>) {
            crate::kprintln!("{args}");
        }
    }

    /// BAR0 registers dumped when initialization fails, with their `ena_regs_defs.h` names.
    const DUMP_REGS: [(usize, &str); 24] = [
        (regs::VERSION_OFF, "VERSION"),
        (regs::CONTROLLER_VERSION_OFF, "CONTROLLER_VERSION"),
        (regs::CAPS_OFF, "CAPS"),
        (regs::CAPS_EXT_OFF, "CAPS_EXT"),
        (regs::AQ_BASE_LO_OFF, "AQ_BASE_LO"),
        (regs::AQ_BASE_HI_OFF, "AQ_BASE_HI"),
        (regs::AQ_CAPS_OFF, "AQ_CAPS"),
        (regs::ACQ_BASE_LO_OFF, "ACQ_BASE_LO"),
        (regs::ACQ_BASE_HI_OFF, "ACQ_BASE_HI"),
        (regs::ACQ_CAPS_OFF, "ACQ_CAPS"),
        (regs::AQ_DB_OFF, "AQ_DB"),
        (regs::ACQ_TAIL_OFF, "ACQ_TAIL"),
        (regs::AENQ_CAPS_OFF, "AENQ_CAPS"),
        (regs::AENQ_BASE_LO_OFF, "AENQ_BASE_LO"),
        (regs::AENQ_BASE_HI_OFF, "AENQ_BASE_HI"),
        (regs::AENQ_HEAD_DB_OFF, "AENQ_HEAD_DB"),
        (regs::AENQ_TAIL_OFF, "AENQ_TAIL"),
        (regs::INTR_MASK_OFF, "INTR_MASK"),
        (regs::DEV_CTL_OFF, "DEV_CTL"),
        (regs::DEV_STS_OFF, "DEV_STS"),
        (regs::MMIO_REG_READ_OFF, "MMIO_REG_READ"),
        (regs::MMIO_RESP_LO_OFF, "MMIO_RESP_LO"),
        (regs::MMIO_RESP_HI_OFF, "MMIO_RESP_HI"),
        (regs::RSS_IND_ENTRY_UPDATE_OFF, "RSS_IND_ENTRY_UPDATE"),
    ];

    /// PCI command/status (offset 0x04) and class/revision (offset 0x08) dwords.
    fn pci_cmd_status_rev(d: &PciDevice) -> (u32, u32) {
        let rd = |off| platform::pci_config_read32(d.bus, d.dev, d.func, off).unwrap_or(u32::MAX);
        (rd(0x04), rd(0x08))
    }

    /// Logs the ENA function's PCI identity, revision, command/status and BARs.
    fn log_pci(d: &PciDevice, when: &str) {
        let (cs, rev) = pci_cmd_status_rev(d);
        crate::kprintln!(
            "ena: PCI {:02x}:{:02x}.{} {:04x}:{:04x} rev {:#04x} class {:06x} ({when}): command {:#06x} status {:#06x}",
            d.bus,
            d.dev,
            d.func,
            d.vendor,
            d.device,
            rev & 0xff,
            d.class,
            cs & 0xffff,
            cs >> 16,
        );
        for (i, b) in d.bars.iter().enumerate().filter(|(_, b)| b.size != 0) {
            crate::kprintln!(
                "ena:   BAR{i} {:#x}+{:#x}{}{}",
                b.base,
                b.size,
                if b.is_64bit { " 64-bit" } else { "" },
                if b.is_io { " I/O" } else { "" },
            );
        }
    }

    /// Direct reads of every BAR0 register, four per line, then the PCI state again.
    fn dump_registers(hal: &TargetHal, d: &PciDevice) {
        crate::kprintln!("ena: BAR0 register dump (direct reads):");
        for row in DUMP_REGS.chunks(4) {
            let mut line = alloc::string::String::new();
            for &(off, name) in row {
                let v = hal.mmio_read32(regs::BAR_REGS, off);
                let _ = fmt::Write::write_fmt(&mut line, format_args!("  {name}[{off:#04x}]={v:#010x}"));
            }
            crate::kprintln!("ena:{line}");
        }
        log_pci(d, "after failure");
    }

    fn map_bar(d: &PciDevice, idx: u8) -> Window {
        let bar = d.bars[usize::from(idx)];
        if bar.size == 0 {
            return Window::default();
        }
        if bar.base == 0 || bar.is_io {
            fatal(format_args!("ENA BAR{idx} is unassigned or an I/O BAR"));
        }
        let r = if idx == regs::BAR_LLQ { map_write_combine(bar.base, bar.size) } else { map_device(bar.base, bar.size) };
        if let Err(e) = r {
            fatal(format_args!("cannot map ENA BAR{idx} {:#x}+{:#x}: {e:?}", bar.base, bar.size));
        }
        Window { base: bar.base, len: bar.size }
    }

    /// Finds the ENA function, enables it, maps BAR0 (device) and BAR2 (write-combining), and
    /// initializes the driver. Halts with a console diagnostic when no ENA device exists
    /// (Requirement 4.7) or initialization fails.
    ///
    /// Call after `platform::init` and `mm::init`.
    #[must_use]
    pub fn init_nic() -> EnaNic<TargetHal> {
        EnaNic::new(init_device(EnaConfig::default().queue_pairs, "auto"), 0)
    }
    /// Like [`init_nic`], but requests `queue_pairs` queue pairs (clamped by the device) and
    /// returns the whole device so each core can take one (see [`super::SharedEna`]).
    ///
    /// `interrupts` is the `[net] interrupts` setting (`"auto"` or `"off"`). After the probe the
    /// ITS stages run (`irq::prepare`) and, when they pass, the MSI-X vectors are routed to
    /// `GITS_TRANSLATER`. Any failure leaves the device masked and the recorded reason selects
    /// polling (`irq::finish` prints it).
    #[must_use]
    pub fn init_device(queue_pairs: usize, interrupts: &str) -> EnaDevice<TargetHal> {
        let Some(d) = find_ena(platform::pci_devices()) else {
            fatal(format_args!(
                "no ENA network device found (PCI vendor {:#06x}); {} PCI function(s) scanned",
                regs::PCI_VENDOR_AMAZON,
                platform::pci_devices().len()
            ));
        };
        let d: PciDevice = *d;
        if !platform::pci_enable(d.bus, d.dev, d.func) {
            fatal(format_args!("no ECAM window covers PCI bus {}", d.bus));
        }
        log_pci(&d, "enabled");
        let mut bars = [Window::default(); 6];
        bars[usize::from(regs::BAR_REGS)] = map_bar(&d, regs::BAR_REGS);
        bars[usize::from(regs::BAR_LLQ)] = map_bar(&d, regs::BAR_LLQ);
        // The other memory BARs (MSI-X table and PBA) are mapped when they are usable; an
        // unassigned one only means the driver cannot use MSI-X there.
        for idx in (0..6u8).filter(|i| *i != regs::BAR_REGS && *i != regs::BAR_LLQ) {
            let b = d.bars[usize::from(idx)];
            if b.size != 0 && b.base != 0 && !b.is_io && map_device(b.base, b.size).is_ok() {
                bars[usize::from(idx)] = Window { base: b.base, len: b.size };
            }
        }
        let hal = TargetHal { bars, bdf: (d.bus, d.dev, d.func) };
        if hal.bars[usize::from(regs::BAR_REGS)].len == 0 {
            fatal(format_args!("ENA function {:02x}:{:02x}.{} has no register BAR", d.bus, d.dev, d.func));
        }
        // Like Linux, set up the ITS and the device's interrupt translation before the device
        // creates its queues, so the MSI-X entries hold the real target at `CREATE_CQ`. The
        // vector count is checked against `queue_pairs + 1` here and again when routing.
        let policy = if interrupts == "off" { Policy::Off } else { Policy::Auto };
        let vectors_hint = u16::try_from(queue_pairs + 1).unwrap_or(u16::MAX);
        let prepared = irq::prepare(&d, queue_pairs, vectors_hint, true, policy);
        let cfg = EnaConfig { queue_pairs, msi_address: prepared.translater_pa, ..EnaConfig::default() };
        let mut dev = match EnaDevice::probe_with(hal, pci_function(&d), cfg) {
            Ok(dev) => dev,
            Err(e) => {
                dump_registers(&hal, &d);
                fatal(format_args!("{e}"))
            }
        };
        let route_ok = match prepared.translater_pa {
            Some(translater_pa) => match dev.route_interrupts(MsiTarget::Its { translater_pa }) {
                Ok(_) => true,
                Err(e) => {
                    // route_interrupts leaves every entry masked on error.
                    crate::kprintln!("irq: ena route failed: {e:?}");
                    false
                }
            },
            // A failed or skipped stage keeps its own reason; the device stays masked.
            None => true,
        };
        irq::finish(route_ok);
        dev
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pci::Bar;
    use quack_ena::mock::MockHal;

    fn dev(vendor: u16, device: u16, bar2: u64) -> PciDevice {
        let mut d = PciDevice { vendor, device, ..PciDevice::default() };
        d.bars[2] = Bar { base: 0x1000, size: bar2, is_64bit: false, is_io: false };
        d
    }

    #[test]
    fn finds_first_ena_and_none_without_one() {
        let list = [dev(0x8086, 0x1234, 0), dev(0x1d0f, 0xec20, 0x10000), dev(0x1d0f, 0x0ec2, 0)];
        assert_eq!(find_ena(&list).map(|d| d.device), Some(0xec20));
        assert!(find_ena(&list[..1]).is_none());
        assert!(find_ena(&[]).is_none());
    }

    #[test]
    fn llq_bar_follows_bar2_size() {
        assert!(pci_function(&dev(0x1d0f, 0xec20, 0x10000)).has_llq_bar);
        assert!(!pci_function(&dev(0x1d0f, 0xec20, 0)).has_llq_bar);
    }

    #[test]
    fn adapter_sends_and_receives_over_the_ena_model() {
        let hal = MockHal::new();
        let d = EnaDevice::probe(hal.clone(), pci_function(&dev(0x1d0f, 0xec20, 0x10000))).expect("probe");
        let mut nic = EnaNic::new(d, 0);
        assert_eq!(nic.mac(), hal.config().mac);
        assert_eq!(nic.mtu(), 9001);
        let frame = [0xabu8; 60];
        nic.try_send(&frame).expect("send");
        assert_eq!(hal.take_wire_frames().iter().filter(|(_, f)| f == &frame).count(), 1);
        assert!(hal.inject_rx_frame(0, &frame, false));
        let mut got = std::vec::Vec::new();
        assert_eq!(nic.poll_rx(8, &mut |f| got.push(f.to_vec())), 1);
        assert_eq!(got, [frame.to_vec()]);
        assert_eq!(nic.counters().rx_frames, 1);
    }

    #[test]
    fn full_transmit_ring_reports_tx_full_then_recovers() {
        let hal = MockHal::new();
        hal.set_auto_tx_completion(false);
        let d = EnaDevice::probe(hal.clone(), pci_function(&dev(0x1d0f, 0xec20, 0x10000))).expect("probe");
        let mut nic = EnaNic::new(d, 0);
        let frame = [1u8; 60];
        let mut sent = 0;
        while nic.try_send(&frame).is_ok() {
            sent += 1;
            assert!(sent < 100_000, "never filled");
        }
        assert!(sent > 0);
        assert_eq!(hal.release_tx_completions(1), 1);
        assert!(nic.try_send(&frame).is_ok(), "completion reclaimed a buffer");
    }

    #[test]
    fn shared_queue_adapter_sends_and_counts() {
        let hal = MockHal::new();
        let d = EnaDevice::probe(hal.clone(), pci_function(&dev(0x1d0f, 0xec20, 0x10000))).expect("probe");
        let shared: &'static SharedEna<MockHal> = std::boxed::Box::leak(std::boxed::Box::new(SharedEna::new(d)));
        assert!(shared.queue_count() >= 1);
        // SAFETY: queue 0 is taken once.
        let mut nic = unsafe { shared.queue(0) };
        let frame = [0xcdu8; 60];
        nic.try_send(&frame).expect("send");
        assert_eq!(hal.take_wire_frames().iter().filter(|(_, f)| f == &frame).count(), 1);
        nic.poll_rx(8, &mut |_| {});
        assert_eq!(nic.counters().tx_frames, 1);
    }
}
