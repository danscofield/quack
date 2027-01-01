//! The per-core network device: a boxed queue pair that also reports driver counters.
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use core::fmt::Write as _;
use quack_ena::EnaCounters;
use quack_kernel::nic::{EnaQueueNic, target::TargetHal};
use quack_net::{NetDevice, Receive, TxFull};

/// A [`NetDevice`] that can report driver counters.
pub trait AppNic: NetDevice {
    /// Counters of the underlying driver, if it keeps any.
    fn driver_counters(&mut self) -> Option<EnaCounters> {
        None
    }
    /// One-line description of the receive ring for the periodic heartbeat, if available.
    fn rx_debug(&mut self) -> Option<String> {
        None
    }
}
impl AppNic for EnaQueueNic<TargetHal> {
    fn driver_counters(&mut self) -> Option<EnaCounters> {
        Some(self.counters())
    }
    fn rx_debug(&mut self) -> Option<String> {
        let s = self.rx_state();
        let c = self.counters();
        let head = s.head_raw.iter().fold(String::with_capacity(2 * s.head_raw.len()), |mut h, b| {
            let _ = write!(h, "{b:02x}");
            h
        });
        Some(format!(
            "q{} rx {} drop {} err {}, cq_head {} tail {}, written {}/{}, ready {}, head {head}, db {:#x}",
            self.queue_index(),
            c.rx_frames,
            c.rx_dropped,
            c.rx_errors,
            s.cq_head,
            s.tail,
            s.cq_written,
            s.depth,
            s.head_ready,
            s.doorbell,
        ))
    }
}
#[cfg(feature = "qemu")]
impl AppNic for quack_virtio_net::VirtioNet<crate::virtio::VirtioHal> {}

/// The device handed to one core's `NetStack`.
#[allow(missing_debug_implementations)]
pub struct CoreNic(Box<dyn AppNic>);
impl CoreNic {
    /// Wraps `nic`.
    pub fn new(nic: impl AppNic + 'static) -> Self {
        Self(Box::new(nic))
    }
    /// Counters of the underlying driver, if it keeps any.
    pub fn driver_counters(&mut self) -> Option<EnaCounters> {
        self.0.driver_counters()
    }
    /// Receive ring description for the heartbeat, if the driver provides one.
    pub fn rx_debug(&mut self) -> Option<String> {
        self.0.rx_debug()
    }
}
impl NetDevice for CoreNic {
    fn mac(&self) -> [u8; 6] {
        self.0.mac()
    }
    fn mtu(&self) -> usize {
        self.0.mtu()
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), TxFull> {
        self.0.try_send(frame)
    }
    fn try_send_with(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<(), TxFull> {
        self.0.try_send_with(len, fill)
    }
    fn try_send_variable(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8]) -> usize) -> Result<(), TxFull> {
        self.0.try_send_variable(len, fill)
    }
    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize {
        self.0.poll_rx_with_tx(budget, sink)
    }
    fn irq_capable(&self) -> bool {
        self.0.irq_capable()
    }
    fn arm_irq(&mut self) {
        self.0.arm_irq();
    }
}
