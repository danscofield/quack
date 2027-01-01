//! In-memory [`NetDevice`] for tests.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::{NetDevice, Receive, TxFull};

/// A device whose receive queue is filled by the test and whose transmitted frames are
/// recorded.
#[derive(Debug, Clone)]
pub struct MemDevice {
    mac: [u8; 6],
    mtu: usize,
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
    tx_capacity: Option<usize>,
}

impl MemDevice {
    /// A device with an unlimited transmit queue.
    #[must_use]
    pub fn new(mac: [u8; 6], mtu: usize) -> Self {
        Self {
            mac,
            mtu,
            rx: VecDeque::new(),
            tx: Vec::new(),
            tx_capacity: None,
        }
    }

    /// Queue a frame to be received by the stack.
    pub fn inject(&mut self, frame: Vec<u8>) {
        self.rx.push_back(frame);
    }

    /// Take every frame transmitted so far.
    pub fn take_tx(&mut self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.tx)
    }

    /// Limit how many transmitted frames may be held; further sends return [`TxFull`].
    /// `None` removes the limit.
    pub fn set_tx_capacity(&mut self, capacity: Option<usize>) {
        self.tx_capacity = capacity;
    }

    /// Frames waiting to be received.
    #[must_use]
    pub fn rx_len(&self) -> usize {
        self.rx.len()
    }
}

impl NetDevice for MemDevice {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn mtu(&self) -> usize {
        self.mtu
    }

    fn try_send_variable(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8]) -> usize) -> Result<(), TxFull> {
        if self.tx_capacity.is_some_and(|c| self.tx.len() >= c) {
            return Err(TxFull);
        }
        // Model a reused slot: packet builders cannot rely on zeroed storage.
        let mut frame = alloc::vec![0xa5; len];
        let used = fill(&mut frame);
        if (1..=len).contains(&used) {
            frame.truncate(used);
            self.tx.push(frame);
        }
        Ok(())
    }

    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize {
        let mut n = 0;
        while n < budget {
            let Some(mut frame) = self.rx.pop_front() else {
                break;
            };
            n += 1;
            if !sink(&mut frame, &mut |len, fill| self.try_send_with(len, fill)) {
                break;
            }
        }
        n
    }
}
