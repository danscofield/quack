//! The per-core network device: a boxed queue pair that also reports driver counters.
use alloc::boxed::Box;
use quack_ena::EnaCounters;
use quack_kernel::nic::{EnaQueueNic, target::TargetHal};
use quack_net::{NetDevice, TxFull};

/// A [`NetDevice`] that can report driver counters.
pub trait AppNic: NetDevice {
    /// Counters of the underlying driver, if it keeps any.
    fn driver_counters(&mut self) -> Option<EnaCounters> {
        None
    }
}
impl AppNic for EnaQueueNic<TargetHal> {
    fn driver_counters(&mut self) -> Option<EnaCounters> {
        Some(self.counters())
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
    fn poll_rx(&mut self, budget: usize, sink: &mut dyn FnMut(&[u8])) -> usize {
        self.0.poll_rx(budget, sink)
    }
}
