//! Packet path (Requirements 5.1 to 5.7).
//!
//! Each core owns one [`QueuePair`]: a transmit SQ/CQ and a receive SQ/CQ, polled without
//! interrupts. Rings are free-running 16-bit (SQ tail) and 32-bit (CQ head) counters whose low
//! bits index the ring and whose next bit is the phase.
//!
//! Transmit: each frame uses one SQ entry and one tx pool slot index as its request ID until
//! completion. Host queues DMA the whole frame from the slot. LLQ pushes the frame prefix with
//! the descriptor in BAR2 and DMAs only the suffix. Reservations that fit entirely in the LLQ
//! entry are built directly in its bounce buffer without touching the DMA slot.
//!
//! Receive: every rx buffer is posted at creation. `poll_rx` hands each completed frame to the
//! sink, immediately re-posts the same buffer, and rings the doorbell once per batch.
//!
//! With the LLQ accel flags the device asks for, the LLQ path follows Linux
//! (`ena_com_prepare_tx`, `ena_com_is_doorbell_needed`, `ena_com_write_tx_sq_doorbell`):
//! - `DISABLE_META_CACHING`: every entry starts with a metadata descriptor, followed by the packet
//!   descriptor (without the first flag, which the metadata descriptor carries).
//! - `LIMIT_TX_BURST`: no more than the burst budget of entries is written between two SQ
//!   doorbells. A doorbell resets the budget. Because every frame rings the doorbell, the budget
//!   is only used up if a frame would not fit, in which case the pending entries are announced
//!   first.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

use crate::EnaError;
use crate::device::{LlqSettings, Placement, QueuePairInfo};
use crate::hal::{DmaBuf, Hal};
#[cfg(feature = "ena-probe")]
use crate::io::intr_control_linux_initial;
use crate::io::{
    RX_CDESC_BASE_SIZE, RX_CDESC_L3_CSUM_ERR, RX_CDESC_L4_CSUM_ERR, RX_DESC_SIZE, RxCdescBase,
    RxDesc, TX_CDESC_PHASE, TX_CDESC_SIZE, TX_DESC_SIZE, TxCdesc, TxDesc, TxMetaDesc, intr_control,
};
use crate::regs::{BAR_LLQ, BAR_REGS, Caps};
use crate::wire::Wire;

/// Default completions processed per call to `poll_rx` or `poll_tx_completions`.
pub const ENA_POLL_BUDGET: usize = 64;

/// Ethernet header (14) plus one VLAN tag (4).
const L2_OVERHEAD: usize = 18;
/// Spare bytes at the start of each rx buffer for a device-reported offset.
const RX_HEADROOM: usize = 64;
const SLOT_ALIGN: usize = 64;

/// No transmit buffer is available for the requested frame. The frame was not queued and the
/// caller keeps it (Requirement 5.4). [`QueuePair::try_send_with`] and
/// [`QueuePair::try_send_variable`] also return this for invalid reservations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TxFull;

impl core::fmt::Display for TxFull {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("transmit queue full")
    }
}

/// Packet counters (Requirement 5.7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnaCounters {
    /// Frames the device completed successfully.
    pub tx_frames: u64,
    /// Frames delivered to the sink.
    pub rx_frames: u64,
    /// Tx frames refused as empty or longer than a buffer slot, and rx completions discarded
    /// as malformed, oversized or multi-descriptor. `TxFull` is back-pressure and not counted.
    pub tx_dropped: u64,
    pub rx_dropped: u64,
    /// Error completions.
    pub tx_errors: u64,
    pub rx_errors: u64,
}

impl EnaCounters {
    pub(crate) fn add(&mut self, o: &EnaCounters) {
        self.tx_frames += o.tx_frames;
        self.rx_frames += o.rx_frames;
        self.tx_dropped += o.tx_dropped;
        self.rx_dropped += o.rx_dropped;
        self.tx_errors += o.tx_errors;
        self.rx_errors += o.rx_errors;
    }
}

fn round_up(v: usize, to: usize) -> usize {
    v.div_ceil(to) * to
}

/// Phase of the lap that free-running `index` is on, for a ring of `depth` entries.
fn phase_of(index: u32, depth: u16) -> bool {
    (index / u32::from(depth)) % 2 == 0
}

fn write_ring<T: Wire, const N: usize>(ring: &DmaBuf, entry_bytes: usize, slot: usize, v: &T) {
    let mut raw = [0u8; N];
    v.write_to(&mut raw);
    assert!((slot + 1) * entry_bytes <= ring.len);
    // SAFETY: `slot` is below the ring depth (asserted against the allocation length) and the
    // ring is a live allocation owned by the driver.
    unsafe {
        ring.virt
            .add(slot * entry_bytes)
            .cast::<[u8; N]>()
            .write_volatile(raw);
    }
}

fn read_cq<const N: usize>(ring: &DmaBuf, entry_bytes: usize, slot: usize) -> [u8; N] {
    assert!((slot + 1) * entry_bytes <= ring.len);
    // SAFETY: as in `write_ring`; the device writes the entry, so the read is volatile.
    unsafe {
        ring.virt
            .add(slot * entry_bytes)
            .cast::<[u8; N]>()
            .read_volatile()
    }
}

/// LLQ entries that may be written between two SQ doorbells (`LIMIT_TX_BURST`), as Linux tracks
/// in `entries_in_tx_burst_left`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TxBurst {
    /// Entries allowed per burst; zero means no limit.
    max: u16,
    left: u16,
}

impl TxBurst {
    pub(crate) fn new(max: u16) -> Self {
        Self { max, left: max }
    }

    /// True if `entries` more entries would exceed the budget, so the doorbell must be rung first
    /// (`ena_com_is_doorbell_needed`).
    pub(crate) fn doorbell_needed(self, entries: u16) -> bool {
        self.max != 0 && entries > self.left
    }

    /// Account for `entries` written to the device.
    pub(crate) fn consume(&mut self, entries: u16) {
        if self.max != 0 {
            self.left = self.left.saturating_sub(entries);
        }
    }

    /// A doorbell was rung: a new burst starts (`ena_com_write_tx_sq_doorbell`).
    pub(crate) fn doorbell_rung(&mut self) {
        self.left = self.max;
    }
}

#[derive(Debug)]
struct LlqTx {
    entry_size: usize,
    descs_before_header: usize,
    /// BAR2 offset of the descriptor ring.
    offset: usize,
    bounce: Vec<u8>,
    /// Every entry starts with a metadata descriptor (`DISABLE_META_CACHING`).
    meta: bool,
    burst: TxBurst,
}

#[derive(Debug)]
struct TxQueue {
    sq_ring: Option<DmaBuf>,
    llq: Option<LlqTx>,
    cq_ring: DmaBuf,
    cq_entry_bytes: usize,
    depth: u16,
    doorbell: usize,
    /// Entries submitted, free-running.
    tail: u16,
    /// Tail value of the last doorbell.
    doorbell_tail: u16,
    /// Completions consumed, free-running.
    cq_head: u32,
    pool: DmaBuf,
    slot_size: usize,
    free: Vec<u16>,
    in_flight: Vec<bool>,
}

#[derive(Debug)]
struct RxQueue {
    sq_ring: DmaBuf,
    cq_ring: DmaBuf,
    cq_entry_bytes: usize,
    depth: u16,
    doorbell: usize,
    tail: u16,
    cq_head: u32,
    pool: DmaBuf,
    slot_size: usize,
    buffers: usize,
    /// Inside a multi-descriptor frame that is being discarded.
    discarding: bool,
}

/// Packet-path state of one queue pair, owned by [`crate::EnaDevice`].
#[derive(Debug)]
pub(crate) struct QueueIo {
    tx: TxQueue,
    rx: RxQueue,
    counters: EnaCounters,
    /// BAR0 offset of the TX CQ interrupt unmask register.
    cq_unmask: usize,
    /// Set once the I/O vectors are routed to a real message target.
    routed: bool,
    /// `ena-probe` only: `intr_delay_resolution` when the Linux initial intervals are written on
    /// arming. `None` is the normal `intr_control(0, 0, true, true)`.
    #[cfg(feature = "ena-probe")]
    linux_moderation: Option<u16>,
}

impl QueueIo {
    /// Record whether this pair's vector delivers messages. Set by interrupt routing.
    #[allow(dead_code)]
    pub(crate) fn routed(&self) -> bool {
        self.routed
    }
    pub(crate) fn set_routed(&mut self, routed: bool) {
        self.routed = routed;
    }
    #[cfg(feature = "ena-probe")]
    pub(crate) fn set_linux_moderation(&mut self, resolution: Option<u16>) {
        self.linux_moderation = resolution;
    }

    pub(crate) fn counters(&self) -> EnaCounters {
        self.counters
    }

    /// Allocate buffer pools and post every rx buffer.
    pub(crate) fn build<H: Hal>(
        hal: &H,
        caps: &Caps,
        info: &QueuePairInfo,
        llq: Option<&LlqSettings>,
        mtu: u16,
    ) -> Result<Self, EnaError> {
        let frame_max = usize::from(mtu) + L2_OVERHEAD;
        let tx_slot = round_up(frame_max, SLOT_ALIGN);
        let rx_slot = round_up(frame_max + RX_HEADROOM, SLOT_ALIGN);
        if rx_slot > usize::from(u16::MAX) {
            return Err(EnaError::Unsupported("MTU too large for a receive buffer"));
        }
        let t = &info.tx;
        let r = &info.rx;
        let tx_buffers = usize::from(t.depth) - 1;
        let rx_buffers = usize::from(r.depth) - 1;
        let tx_llq = match (t.placement, llq) {
            (Placement::DeviceLlq, Some(l)) => Some(LlqTx {
                entry_size: usize::from(l.entry_size),
                descs_before_header: usize::from(l.descs_before_header),
                offset: t.llq_descriptors_offset as usize,
                bounce: vec![0; usize::from(l.entry_size)],
                // The settings only enable the metadata descriptor with two or more descriptors
                // before the header, so it shares the first entry with the packet descriptor.
                meta: l.disable_meta_caching && l.descs_before_header >= 2,
                burst: TxBurst::new(l.max_entries_in_tx_burst),
            }),
            _ => None,
        };
        let tx = TxQueue {
            sq_ring: t.sq_ring,
            llq: tx_llq,
            cq_ring: t.cq_ring,
            cq_entry_bytes: t.cq_entry_bytes,
            depth: t.depth,
            doorbell: t.sq_doorbell,
            tail: 0,
            doorbell_tail: 0,
            cq_head: 0,
            pool: crate::device::alloc_dma(hal, caps, tx_buffers * tx_slot, 4096)?,
            slot_size: tx_slot,
            // Pop from the end, so slot 0 is used first.
            free: (0..tx_buffers as u16).rev().collect(),
            in_flight: vec![false; tx_buffers],
        };
        let rx_sq = r
            .sq_ring
            .ok_or(EnaError::Unsupported("receive queue without a host ring"))?;
        let mut rx = RxQueue {
            sq_ring: rx_sq,
            cq_ring: r.cq_ring,
            cq_entry_bytes: r.cq_entry_bytes,
            depth: r.depth,
            doorbell: r.sq_doorbell,
            tail: 0,
            cq_head: 0,
            pool: crate::device::alloc_dma(hal, caps, rx_buffers * rx_slot, 4096)?,
            slot_size: rx_slot,
            buffers: rx_buffers,
            discarding: false,
        };
        for id in 0..rx_buffers {
            rx.post(id as u16);
        }
        hal.barrier_write();
        hal.mmio_write32(BAR_REGS, rx.doorbell, u32::from(rx.tail));
        Ok(Self {
            tx,
            rx,
            counters: EnaCounters::default(),
            cq_unmask: t.cq_unmask,
            routed: false,
            #[cfg(feature = "ena-probe")]
            linux_moderation: None,
        })
    }
}

impl RxQueue {
    /// Write the descriptor for buffer `id` at the tail. The caller rings the doorbell.
    fn post(&mut self, id: u16) {
        let phys = self.pool.phys + u64::from(id) * self.slot_size as u64;
        let d = RxDesc::new(
            id,
            self.slot_size as u16,
            phys,
            phase_of(u32::from(self.tail), self.depth),
        );
        let slot = usize::from(self.tail & (self.depth - 1));
        write_ring::<_, RX_DESC_SIZE>(&self.sq_ring, RX_DESC_SIZE, slot, &d);
        self.tail = self.tail.wrapping_add(1);
    }
}

/// Borrowed view of one tx/rx queue pair.
#[derive(Debug)]
pub struct QueuePair<'a, H: Hal> {
    pub(crate) hal: &'a H,
    pub(crate) io: &'a mut QueueIo,
}

/// TX-only access while a completed RX buffer is on loan. In particular the
/// callback cannot poll RX again or repost a buffer it is still reading.
#[derive(Debug)]
pub struct Transmitter<'a, H: Hal> {
    hal: &'a H,
    queue: &'a mut TxQueue,
}

impl<H: Hal> QueuePair<'_, H> {
    /// Whether the pair's MSI-X vector is routed to a message target.
    #[must_use]
    pub fn interrupts_routed(&self) -> bool {
        self.io.routed
    }
    #[cfg(feature = "ena-probe")]
    fn unmask_value(&self) -> u32 {
        self.io.linux_moderation.map_or_else(
            || intr_control(0, 0, true, true),
            intr_control_linux_initial,
        )
    }
    #[cfg(not(feature = "ena-probe"))]
    #[allow(clippy::unused_self)]
    fn unmask_value(&self) -> u32 {
        intr_control(0, 0, true, true)
    }
    /// Write the unmask register of the pair's TX CQ (the pair's two CQs share one vector).
    /// No-op until interrupt routing has succeeded.
    pub fn arm_interrupt(&mut self) {
        if !self.io.routed {
            return;
        }
        let value = self.unmask_value();
        self.hal.barrier_write();
        self.hal.mmio_write32(BAR_REGS, self.io.cq_unmask, value);
    }
}
/// Snapshot of a receive queue for diagnostics, read without consuming anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RxQueueState {
    /// Completions consumed, free-running.
    pub cq_head: u32,
    /// Descriptors posted, free-running.
    pub tail: u16,
    /// Ring depth in entries.
    pub depth: u16,
    /// BAR0 offset of the submission queue doorbell.
    pub doorbell: usize,
    /// CQ entries with any nonzero byte: zero means the device never wrote this ring.
    pub cq_written: usize,
    /// Whether the entry at `cq_head` carries the phase the driver waits for.
    pub head_ready: bool,
    /// Raw bytes of the entry at `cq_head`.
    pub head_raw: [u8; RX_CDESC_BASE_SIZE],
}

impl<H: Hal> QueuePair<'_, H> {
    /// Diagnostic snapshot of the receive queue. Reads the completion ring only.
    #[must_use]
    pub fn rx_state(&self) -> RxQueueState {
        let q = &self.io.rx;
        let slot = |i: u32| (i & (u32::from(q.depth) - 1)) as usize;
        let cq_written = (0..u32::from(q.depth))
            .filter(|&i| {
                read_cq::<RX_CDESC_BASE_SIZE>(&q.cq_ring, q.cq_entry_bytes, slot(i))
                    .iter()
                    .any(|&b| b != 0)
            })
            .count();
        let head_raw = read_cq::<RX_CDESC_BASE_SIZE>(&q.cq_ring, q.cq_entry_bytes, slot(q.cq_head));
        RxQueueState {
            cq_head: q.cq_head,
            tail: q.tail,
            depth: q.depth,
            doorbell: q.doorbell,
            cq_written,
            head_ready: RxCdescBase::read_from(&head_raw).phase() == phase_of(q.cq_head, q.depth),
            head_raw,
        }
    }

    /// Counters of this queue pair.
    #[must_use]
    pub fn counters(&self) -> EnaCounters {
        self.io.counters
    }

    /// Transmit buffers in the pool (also the most frames in flight).
    #[must_use]
    pub fn tx_capacity(&self) -> usize {
        self.io.tx.in_flight.len()
    }

    /// Transmit buffers currently free.
    #[must_use]
    pub fn tx_free(&self) -> usize {
        self.io.tx.free.len()
    }

    /// Largest transmit frame or reservation, in bytes.
    #[must_use]
    pub fn max_frame(&self) -> usize {
        self.io.tx.slot_size
    }

    /// Receive buffers owned by the device when the queue is idle.
    #[must_use]
    pub fn rx_buffers(&self) -> usize {
        self.io.rx.buffers
    }

    /// Queue `frame` for transmission and notify the device (Requirements 5.1, 5.4).
    ///
    /// An empty frame, or one longer than [`QueuePair::max_frame`], is discarded and counted in
    /// `tx_dropped`; it returns `Ok` so the caller does not retry it forever.
    ///
    /// # Errors
    /// [`TxFull`] when every transmit buffer is in flight. Nothing is queued.
    pub fn try_send(&mut self, frame: &[u8]) -> Result<(), TxFull> {
        match self.try_send_with(frame.len(), &mut |dst| dst.copy_from_slice(frame)) {
            Err(TxFull) if frame.is_empty() || frame.len() > self.max_frame() => {
                self.io.counters.tx_dropped += 1;
                Ok(())
            }
            result => result,
        }
    }

    /// Build a frame in transmit storage and notify the device.
    ///
    /// On success `fill` runs exactly once with a slice of `len` bytes. It must initialize the
    /// entire slice: reused buffers can contain stale packet data. If `fill` unwinds, no frame
    /// is submitted and the slot stays free.
    ///
    /// # Errors
    /// Returns [`TxFull`] without calling `fill` or counting a drop if no slot is free, `len`
    /// is zero, or `len` exceeds [`QueuePair::max_frame`].
    pub fn try_send_with(
        &mut self,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), TxFull> {
        Transmitter {
            hal: self.hal,
            queue: &mut self.io.tx,
        }
        .try_send_with(len, fill)
    }

    /// Reserve `max_len` bytes and transmit only the prefix initialized by `fill`.
    ///
    /// `fill` runs once with the full reservation and returns the number of bytes to send.
    /// Reused storage may contain stale data. Returning zero or more than `max_len` cancels
    /// without submitting a frame, consuming a slot or counting a drop, and still returns `Ok`.
    ///
    /// # Errors
    /// Returns [`TxFull`] without calling `fill` if no slot is free, `max_len` is zero,
    /// or `max_len` exceeds [`QueuePair::max_frame`].
    pub fn try_send_variable(
        &mut self,
        max_len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> usize,
    ) -> Result<(), TxFull> {
        Transmitter {
            hal: self.hal,
            queue: &mut self.io.tx,
        }
        .build_and_send(max_len, fill)
    }
}

impl<H: Hal> Transmitter<'_, H> {
    /// Build a frame as in [`QueuePair::try_send_with`].
    ///
    /// # Errors
    /// Returns [`TxFull`] without invoking `fill` if the frame cannot be queued.
    pub fn try_send_with(
        &mut self,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), TxFull> {
        self.build_and_send(len, |frame| {
            fill(frame);
            len
        })
    }

    fn build_and_send(
        &mut self,
        max_len: usize,
        fill: impl FnOnce(&mut [u8]) -> usize,
    ) -> Result<(), TxFull> {
        let hal = self.hal;
        let q = &mut *self.queue;
        if max_len == 0 || max_len > q.slot_size {
            return Err(TxFull);
        }
        // Peek until fill commits a length: cancellation and unwinding leave the ID free.
        let &id = q.free.last().ok_or(TxFull)?;
        let header = match &mut q.llq {
            Some(l) => &mut l.bounce[l.descs_before_header * TX_DESC_SIZE..],
            None => &mut [][..],
        };
        let offset = usize::from(id) * q.slot_size;
        let (len, dma) = if max_len <= header.len() {
            (fill(&mut header[..max_len]), None)
        } else {
            // SAFETY: the HAL allocated a zeroed pool. This free ID identifies a slot not in
            // use by the device, max_len fits the slot, and the queue is exclusively borrowed.
            let frame =
                unsafe { core::slice::from_raw_parts_mut(q.pool.virt.add(offset), max_len) };
            (fill(frame), Some(frame))
        };
        if len == 0 || len > max_len {
            return Ok(());
        }

        // A DMA reservation can shrink to an entirely inline frame. Only push the actual
        // prefix, clear any unused LLQ bytes and point DMA at the remaining suffix, if any.
        let pushed = len.min(header.len());
        if pushed != 0 {
            if let Some(frame) = dma {
                header[..pushed].copy_from_slice(&frame[..pushed]);
            }
            header[pushed..].fill(0);
        }
        let addr = if pushed == len {
            0
        } else {
            q.pool.phys + (offset + pushed) as u64
        };

        q.free.pop();
        q.in_flight[usize::from(id)] = true;
        let phase = phase_of(u32::from(q.tail), q.depth);
        let ring_slot = usize::from(q.tail & (q.depth - 1));
        let meta = q.llq.as_ref().is_some_and(|l| l.meta);
        let desc = TxDesc::new(
            id,
            (len - pushed) as u16,
            addr,
            pushed as u8,
            // The metadata descriptor carries the first flag when there is one.
            !meta,
            true,
            true,
            phase,
        );
        if let Some(l) = &mut q.llq {
            if l.burst.doorbell_needed(1) && q.tail != q.doorbell_tail {
                // The next entry would exceed the burst: announce what is queued first.
                hal.barrier_write();
                hal.mmio_write32(BAR_REGS, q.doorbell, u32::from(q.tail));
                q.doorbell_tail = q.tail;
                l.burst.doorbell_rung();
            }
            let desc_at = if l.meta {
                TxMetaDesc::new(phase).write_to(&mut l.bounce);
                TX_DESC_SIZE
            } else {
                0
            };
            desc.write_to(&mut l.bounce[desc_at..]);
            hal.barrier_write();
            hal.mmio_write_block(BAR_LLQ, l.offset + ring_slot * l.entry_size, &l.bounce);
            l.burst.consume(1);
        } else if let Some(ring) = &q.sq_ring {
            write_ring::<_, TX_DESC_SIZE>(ring, TX_DESC_SIZE, ring_slot, &desc);
        }
        q.tail = q.tail.wrapping_add(1);
        hal.barrier_write();
        hal.mmio_write32(BAR_REGS, q.doorbell, u32::from(q.tail));
        q.doorbell_tail = q.tail;
        if let Some(l) = &mut q.llq {
            l.burst.doorbell_rung();
        }
        Ok(())
    }
}

impl<H: Hal> QueuePair<'_, H> {
    /// Process up to `budget` transmit completions and release their buffers (Requirements 5.2,
    /// 5.5, 5.6). Returns the number of completions consumed.
    pub fn poll_tx_completions(&mut self, budget: usize) -> usize {
        let io = &mut *self.io;
        let q = &mut io.tx;
        let mut n = 0;
        while n < budget {
            let slot = (q.cq_head & (u32::from(q.depth) - 1)) as usize;
            let raw = read_cq::<TX_CDESC_SIZE>(&q.cq_ring, q.cq_entry_bytes, slot);
            let cd = TxCdesc::read_from(&raw);
            if (cd.flags & TX_CDESC_PHASE != 0) != phase_of(q.cq_head, q.depth) {
                break;
            }
            // Read the rest of the entry after the phase bit.
            fence(Ordering::Acquire);
            q.cq_head = q.cq_head.wrapping_add(1);
            n += 1;
            let id = usize::from(cd.req_id);
            if id >= q.in_flight.len() || !q.in_flight[id] {
                // Unknown or repeated request ID: releasing it would corrupt the pool.
                io.counters.tx_errors += 1;
                continue;
            }
            q.in_flight[id] = false;
            q.free.push(cd.req_id);
            if cd.status == 0 {
                io.counters.tx_frames += 1;
            } else {
                io.counters.tx_errors += 1;
            }
        }
        n
    }

    /// Process up to `budget` receive completions, pass each good frame to `sink`, re-post its
    /// buffer, and ring the doorbell once (Requirements 5.3, 5.5, 5.6). Returns the number of
    /// completions consumed, whether delivered, errored or discarded.
    pub fn poll_rx(&mut self, budget: usize, sink: &mut dyn FnMut(&[u8])) -> usize {
        self.poll_rx_with_tx(budget, |frame, _| {
            sink(frame);
            true
        })
    }

    /// Like [`Self::poll_rx`], with exclusive access to the completed DMA frame until `sink`
    /// returns, and access to the disjoint TX queue for immediate replies.
    /// Returning false stops the batch after reposting the current buffer.
    pub fn poll_rx_with_tx(
        &mut self,
        budget: usize,
        mut sink: impl FnMut(&mut [u8], &mut Transmitter<'_, H>) -> bool,
    ) -> usize {
        let io = &mut *self.io;
        let q = &mut io.rx;
        let mut tx = Transmitter {
            hal: self.hal,
            queue: &mut io.tx,
        };
        let mut n = 0;
        while n < budget {
            let slot = (q.cq_head & (u32::from(q.depth) - 1)) as usize;
            let raw = read_cq::<RX_CDESC_BASE_SIZE>(&q.cq_ring, q.cq_entry_bytes, slot);
            let cd = RxCdescBase::read_from(&raw);
            if cd.phase() != phase_of(q.cq_head, q.depth) {
                break;
            }
            fence(Ordering::Acquire);
            q.cq_head = q.cq_head.wrapping_add(1);
            n += 1;
            let id = usize::from(cd.req_id);
            if id >= q.buffers {
                // The buffer is unknown, so it cannot be re-posted.
                io.counters.rx_dropped += 1;
                continue;
            }
            let mut more = true;
            if q.discarding || !(cd.first() && cd.last()) {
                q.discarding = !cd.last();
                if cd.last() {
                    io.counters.rx_dropped += 1;
                }
            } else if cd.status & (RX_CDESC_L3_CSUM_ERR | RX_CDESC_L4_CSUM_ERR) != 0 {
                io.counters.rx_errors += 1;
            } else {
                let (off, len) = (usize::from(cd.offset), usize::from(cd.length));
                if len == 0 || off + len > q.slot_size {
                    io.counters.rx_dropped += 1;
                } else {
                    // SAFETY: `id < buffers` and `off + len <= slot_size`, so the range lies in
                    // the rx pool. Completion transfers ownership from the device until repost.
                    // The queue is exclusively borrowed and only disjoint TX is exposed to
                    // the callback, which cannot retain the slice beyond its return.
                    let data = unsafe {
                        core::slice::from_raw_parts_mut(
                            q.pool.virt.add(id * q.slot_size + off),
                            len,
                        )
                    };
                    more = sink(data, &mut tx);
                    io.counters.rx_frames += 1;
                }
            }
            q.post(cd.req_id);
            if !more {
                break;
            }
        }
        if n > 0 {
            self.hal.barrier_write();
            self.hal
                .mmio_write32(BAR_REGS, q.doorbell, u32::from(q.tail));
        }
        n
    }
}

const _: () = assert!(RX_CDESC_BASE_SIZE == 16 && TX_CDESC_SIZE == 8);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockConfig, MockHal};
    use crate::{EnaConfig, EnaDevice, PciFunction, regs};

    fn dev(llq: bool, depth: u16) -> (MockHal, EnaDevice<MockHal>) {
        let hal = MockHal::with_config(MockConfig::default());
        let pci = PciFunction {
            vendor_id: regs::PCI_VENDOR_AMAZON,
            device_id: 0xec20,
            has_llq_bar: llq,
            ..PciFunction::default()
        };
        let cfg = EnaConfig {
            queue_pairs: 2,
            queue_depth: depth,
            mtu: 1500,
            prefer_llq: llq,
            msi_address: None,
        };
        let d = EnaDevice::probe_with(hal.clone(), pci, cfg).expect("probe");
        (hal, d)
    }

    fn frame(n: usize, fill: u8) -> Vec<u8> {
        (0..n).map(|i| fill.wrapping_add(i as u8)).collect()
    }

    #[test]
    fn host_and_llq_frames_reach_the_wire_and_buffers_return() {
        for llq in [false, true] {
            let (hal, mut d) = dev(llq, 8);
            // Short (header only) and long (header plus buffer) frames.
            let frames = [frame(60, 1), frame(1514, 7)];
            let mut q = d.queue_pair(1);
            let before = hal.barrier_count();
            for f in &frames {
                q.try_send(f).expect("send");
            }
            assert!(
                hal.barrier_count() >= before + 2,
                "barrier before each doorbell"
            );
            assert_eq!(q.tx_free(), q.tx_capacity() - 2);
            assert_eq!(q.poll_tx_completions(ENA_POLL_BUDGET), 2);
            assert_eq!(q.tx_free(), q.tx_capacity());
            let wire = hal.take_wire_frames();
            assert_eq!(wire, vec![(1, frames[0].clone()), (1, frames[1].clone())]);
            assert_eq!(d.counters().tx_frames, 2);
        }
    }

    #[test]
    fn fixed_and_variable_sends_fill_dma_or_inline_and_preserve_wire_bytes() {
        for (hal, mut d) in [dev(false, 4), dev(true, 4), c7g_dev(512)] {
            let mut q = d.queue_pair(0);
            // Both LLQ configurations negotiate 256-byte entries with two descriptor slots.
            let inline = 256 - 2 * TX_DESC_SIZE;
            let max = q.max_frame();
            for (reservation, len) in [
                (inline, inline),
                (inline + 1, inline + 1),
                (max, max),
                (60, 60),
                (inline, 60),
                (max, inline + 1),
                (max, inline),
                (max, 60),
            ] {
                let expected = frame(len, 7);
                // Each completion makes slot 0 available again.
                let dst = match &q.io.tx.llq {
                    Some(l) if reservation <= inline => l.bounce[2 * TX_DESC_SIZE..].as_ptr(),
                    _ => q.io.tx.pool.virt.cast_const(),
                };
                let mut calls = 0;
                let mut fill = |buf: &mut [u8]| {
                    calls += 1;
                    assert_eq!(buf.as_ptr(), dst);
                    assert_eq!(buf.len(), reservation);
                    buf[..len].copy_from_slice(&expected);
                    buf[len..].fill(0xab);
                };
                if reservation == len {
                    q.try_send_with(len, &mut fill).expect("fixed");
                } else {
                    q.try_send_variable(reservation, &mut |buf| {
                        fill(buf);
                        len
                    })
                    .expect("variable");
                }
                assert_eq!(calls, 1);
                if let Some(l) = &q.io.tx.llq {
                    let at = usize::from(l.meta) * TX_DESC_SIZE;
                    let desc = TxDesc::read_from(&l.bounce[at..]);
                    assert_eq!(usize::from(desc.header_len()), len.min(inline));
                    assert_eq!(usize::from(desc.len()), len.saturating_sub(inline));
                    if len <= inline {
                        assert_eq!(desc.addr(), 0);
                        assert!(l.bounce[2 * TX_DESC_SIZE + len..].iter().all(|&b| b == 0));
                    } else {
                        assert_eq!(desc.addr(), q.io.tx.pool.phys + inline as u64);
                    }
                }
                assert_eq!(hal.take_wire_frames(), [(0, expected)]);
                assert_eq!(q.poll_tx_completions(1), 1);
            }
            assert_eq!(hal.tx_rule_faults(), crate::mock::TxRuleFaults::default());
        }
    }

    #[test]
    fn cancelled_reservations_leave_the_queue_and_device_untouched() {
        for (hal, mut d) in [dev(false, 4), dev(true, 4), c7g_dev(512)] {
            let mut q = d.queue_pair(0);
            let barriers = hal.barrier_count();
            let llq = hal.llq_memory();
            let free = q.io.tx.free.clone();
            for max_len in [64, q.max_frame()] {
                for len in [0, max_len + 1, usize::MAX] {
                    let mut calls = 0;
                    q.try_send_variable(max_len, &mut |buf| {
                        calls += 1;
                        assert_eq!(buf.len(), max_len);
                        buf.fill(0xff);
                        len
                    })
                    .expect("cancel");
                    assert_eq!(calls, 1);
                    assert_eq!(q.io.tx.free, free);
                    assert!(!q.io.tx.in_flight.contains(&true));
                    assert_eq!((q.io.tx.tail, q.io.tx.doorbell_tail), (0, 0));
                }
            }
            assert_eq!(hal.barrier_count(), barriers);
            assert_eq!(hal.llq_memory(), llq);
            assert!(hal.tx_doorbells().is_empty());
            assert!(hal.take_wire_frames().is_empty());
            assert_eq!(q.poll_tx_completions(1), 0);
            assert_eq!(q.counters(), EnaCounters::default());
            q.try_send_variable(60, &mut |buf| {
                buf.fill(1);
                buf.len()
            })
            .expect("retry");
            assert_eq!(hal.take_wire_frames(), [(0, vec![1; 60])]);
            assert_eq!(q.poll_tx_completions(1), 1);
            assert_eq!(q.io.tx.free, free);
        }
    }

    #[test]
    fn send_with_skips_fill_on_invalid_or_full_and_reuses_completed_slots_across_wrap() {
        for llq in [false, true] {
            let (hal, mut d) = dev(llq, 4);
            hal.set_auto_tx_completion(false);
            let mut q = d.queue_pair(0);
            let cap = q.tx_capacity();
            let mut never = |_: &mut [u8]| panic!("fill called on rejection");
            let mut never_variable = |_: &mut [u8]| panic!("variable fill called on rejection");
            for len in [0, q.max_frame() + 1, usize::MAX] {
                assert_eq!(q.try_send_with(len, &mut never), Err(TxFull));
                assert_eq!(q.try_send_variable(len, &mut never_variable), Err(TxFull));
            }
            assert_eq!(q.tx_free(), cap);
            assert!(hal.tx_doorbells().is_empty());
            for batch in 0..4 {
                let mut expected = Vec::new();
                for i in 0..cap {
                    let len = if i == 1 { 60 } else { 1514 };
                    let f = frame(len, (batch * cap + i) as u8);
                    q.try_send_with(len, &mut |buf| buf.copy_from_slice(&f))
                        .expect("send");
                    expected.push((0, f));
                }
                assert_eq!(q.tx_free(), 0);
                assert_eq!(q.try_send_with(60, &mut never), Err(TxFull));
                assert_eq!(q.try_send_variable(60, &mut never_variable), Err(TxFull));
                assert_eq!(hal.release_tx_completions(cap), cap);
                assert_eq!(q.try_send_with(1514, &mut never), Err(TxFull));
                assert_eq!(q.try_send_variable(1514, &mut never_variable), Err(TxFull));
                assert_eq!(q.poll_tx_completions(cap), cap);
                assert_eq!(q.tx_free(), cap);
                assert_eq!(hal.take_wire_frames(), expected);
            }
            assert_eq!(q.counters().tx_dropped, 0);
            assert_eq!(q.counters().tx_frames, 4 * cap as u64);
        }
    }

    #[test]
    fn unwinding_fill_neither_submits_nor_leaks_a_slot() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        for llq in [false, true] {
            let (hal, mut d) = dev(llq, 4);
            let mut q = d.queue_pair(0);
            for len in [60, 1514] {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    q.try_send_with(len, &mut |buf| {
                        buf[0] = 1;
                        panic!("partial frame");
                    })
                }));
                assert!(result.is_err());
                assert_eq!(q.tx_free(), q.tx_capacity());
                assert!(hal.tx_doorbells().is_empty());
            }
            q.try_send_with(60, &mut |buf| buf.fill(2)).expect("retry");
            assert_eq!(hal.take_wire_frames(), [(0, vec![2; 60])]);
            assert_eq!(q.poll_tx_completions(1), 1);
            assert_eq!(q.tx_free(), q.tx_capacity());
        }
    }

    #[test]
    fn full_queue_applies_back_pressure_and_recovers() {
        let (hal, mut d) = dev(false, 4);
        hal.set_auto_tx_completion(false);
        let mut q = d.queue_pair(0);
        let cap = q.tx_capacity();
        for _ in 0..cap {
            q.try_send(&frame(64, 0)).expect("send");
        }
        assert_eq!(q.try_send(&frame(64, 0)), Err(TxFull));
        assert_eq!(q.tx_free(), 0);
        assert_eq!(hal.release_tx_completions(1), 1);
        assert_eq!(q.poll_tx_completions(ENA_POLL_BUDGET), 1);
        q.try_send(&frame(64, 0)).expect("space again");
        assert_eq!(d.counters().tx_dropped, 0);
    }

    #[test]
    fn tx_error_completion_counts_and_releases_buffer() {
        let (hal, mut d) = dev(true, 8);
        hal.inject_tx_error(1);
        let mut q = d.queue_pair(0);
        q.try_send(&frame(100, 3)).expect("send");
        q.try_send(&frame(100, 4)).expect("send");
        assert_eq!(q.poll_tx_completions(ENA_POLL_BUDGET), 2);
        assert_eq!(q.tx_free(), q.tx_capacity());
        let c = d.counters();
        assert_eq!((c.tx_frames, c.tx_errors), (1, 1));
    }

    #[test]
    fn oversized_and_empty_frames_are_counted_drops() {
        let (_hal, mut d) = dev(false, 8);
        let mut q = d.queue_pair(0);
        let too_big = vec![0u8; q.max_frame() + 1];
        assert_eq!(q.try_send(&too_big), Ok(()));
        assert_eq!(q.try_send(&[]), Ok(()));
        assert_eq!(q.tx_free(), q.tx_capacity());
        assert_eq!(d.counters().tx_dropped, 2);
    }

    #[test]
    fn borrowed_rx_stays_off_the_ring_until_reply_and_reposts_on_stop() {
        for llq in [false, true] {
            let (hal, mut d) = dev(llq, 4);
            let mut q = d.queue_pair(0);
            for _ in 0..q.rx_buffers() {
                assert!(hal.inject_rx_frame(0, &[7; 512], false));
            }
            let start = q.io.rx.pool.virt as usize;
            let end = start + q.io.rx.pool.len;
            let n = q.poll_rx_with_tx(8, |frame, tx| {
                assert!((start..end).contains(&(frame.as_ptr() as usize)));
                assert!(!hal.inject_rx_frame(0, b"busy", false));
                frame.fill(9);
                tx.try_send_with(frame.len(), &mut |dst| dst.copy_from_slice(frame))
                    .unwrap();
                false
            });
            assert_eq!(n, 1);
            assert_eq!(hal.take_wire_frames(), [(0, vec![9; 512])]);
            assert!(hal.inject_rx_frame(0, b"reposted", false));
            assert!(!hal.inject_rx_frame(0, b"full", false));
            assert_eq!(q.poll_rx(8, &mut |_| {}), q.rx_buffers());
        }
    }

    #[test]
    fn rx_delivers_reposts_and_counts_errors() {
        let (hal, mut d) = dev(true, 8);
        let mut q = d.queue_pair(0);
        let n = q.rx_buffers();
        // Every buffer can be consumed and re-used over several laps of the ring.
        for lap in 0..3u8 {
            for i in 0..n {
                assert!(hal.inject_rx_frame(0, &frame(60 + i, lap), false));
            }
            assert!(!hal.inject_rx_frame(0, b"x", false), "all buffers consumed");
            let mut got = Vec::new();
            assert_eq!(q.poll_rx(ENA_POLL_BUDGET, &mut |f| got.push(f.to_vec())), n);
            for (i, f) in got.iter().enumerate() {
                assert_eq!(f, &frame(60 + i, lap));
            }
        }
        assert!(hal.inject_rx_frame(0, &[], true));
        assert_eq!(
            q.poll_rx(ENA_POLL_BUDGET, &mut |_| panic!("error frame delivered")),
            1
        );
        let c = d.counters();
        assert_eq!((c.rx_frames, c.rx_errors), (3 * n as u64, 1));
        // The errored buffer was re-posted.
        for _ in 0..n {
            assert!(hal.inject_rx_frame(0, b"y", false));
        }
    }

    #[test]
    fn poll_rx_stops_at_budget() {
        let (hal, mut d) = dev(false, 8);
        let mut q = d.queue_pair(0);
        for _ in 0..5 {
            assert!(hal.inject_rx_frame(0, b"abc", false));
        }
        let mut count = 0;
        assert_eq!(q.poll_rx(2, &mut |_| count += 1), 2);
        assert_eq!(q.poll_rx(ENA_POLL_BUDGET, &mut |_| count += 1), 3);
        assert_eq!(count, 5);
    }

    #[test]
    fn rx_state_shows_written_and_ready_entries_without_consuming() {
        let (hal, mut d) = dev(false, 8);
        let mut q = d.queue_pair(0);
        let s = q.rx_state();
        assert_eq!((s.cq_head, s.cq_written, s.head_ready), (0, 0, false));
        assert_eq!(s.tail, 7);
        assert!(hal.inject_rx_frame(0, b"abc", false));
        let s = q.rx_state();
        assert_eq!((s.cq_head, s.cq_written, s.head_ready), (0, 1, true));
        assert_eq!(q.poll_rx(ENA_POLL_BUDGET, &mut |_| {}), 1);
        let s = q.rx_state();
        assert_eq!((s.cq_head, s.head_ready), (1, false));
    }

    #[test]
    fn tx_completion_budget_is_respected() {
        let (_hal, mut d) = dev(false, 8);
        let mut q = d.queue_pair(0);
        for _ in 0..4 {
            q.try_send(&frame(64, 0)).expect("send");
        }
        assert_eq!(q.poll_tx_completions(3), 3);
        assert_eq!(q.poll_tx_completions(3), 1);
    }

    fn c7g_dev(burst_bytes: u16) -> (MockHal, EnaDevice<MockHal>) {
        let hal = MockHal::with_config(MockConfig {
            c7g_cq_rule: Some(crate::mock::C7gCqRule::ReferenceHandshake),
            llq_accel: crate::admin::LLQ_ACCEL_DISABLE_META_CACHING
                | crate::admin::LLQ_ACCEL_LIMIT_TX_BURST,
            llq_dev_burst_bytes: burst_bytes,
            ..MockConfig::default()
        });
        let pci = PciFunction {
            vendor_id: regs::PCI_VENDOR_AMAZON,
            device_id: 0xec20,
            has_llq_bar: true,
            ..PciFunction::default()
        };
        let cfg = EnaConfig {
            queue_pairs: 1,
            queue_depth: 8,
            mtu: 1500,
            prefer_llq: true,
            msi_address: None,
        };
        let d = EnaDevice::probe_with(hal.clone(), pci, cfg).expect("probe");
        (hal, d)
    }

    /// `DISABLE_META_CACHING`: every packet, including repeats of the same kind and laps of the
    /// ring, starts its LLQ entry with a metadata descriptor and the packet descriptor follows
    /// without the first flag.
    #[test]
    fn llq_sends_a_meta_descriptor_with_every_packet() {
        let (hal, mut d) = c7g_dev(512);
        let entry = 256;
        let mut q = d.queue_pair(0);
        let depth = usize::from(q.io.tx.depth);
        // More than two laps of the 8-entry ring.
        let frames: Vec<Vec<u8>> = (0..2 * depth + 3)
            .map(|i| frame(60 + i * 7, i as u8))
            .collect();
        for (i, f) in frames.iter().enumerate() {
            q.try_send(f).expect("send");
            assert_eq!(q.poll_tx_completions(ENA_POLL_BUDGET), 1);
            let slot = i % depth;
            let mem = hal.llq_memory();
            let e = &mem[slot * entry..(slot + 1) * entry];
            let phase = (i / depth) % 2 == 0;
            let meta = crate::io::TxMetaDesc::read_from(&e[..16]);
            assert!(
                meta.is_plain_meta() && meta.phase() == phase,
                "packet {i}: {meta:?}"
            );
            let desc = TxDesc::read_from(&e[16..32]);
            assert!(
                !desc.first() && desc.last() && desc.comp_req() && !desc.is_meta(),
                "packet {i}: {desc:?}"
            );
            assert_eq!(desc.phase(), phase);
        }
        assert_eq!(hal.tx_rule_faults(), crate::mock::TxRuleFaults::default());
        let wire: Vec<Vec<u8>> = hal.take_wire_frames().into_iter().map(|(_, f)| f).collect();
        assert_eq!(wire, frames);
        assert_eq!(d.counters().tx_frames, frames.len() as u64);
    }

    /// A tx path that skips the metadata descriptor is refused by a device that enabled the flag.
    #[test]
    fn device_refuses_packets_without_meta_descriptor() {
        let (hal, mut d) = c7g_dev(512);
        let mut q = d.queue_pair(0);
        q.io.tx.llq.as_mut().expect("llq").meta = false;
        q.try_send(&frame(100, 1)).expect("send");
        assert_eq!(q.poll_tx_completions(ENA_POLL_BUDGET), 1);
        assert_eq!(hal.tx_rule_faults().meta, 1);
        assert!(hal.take_wire_frames().is_empty());
        assert_eq!(d.counters().tx_errors, 1);
    }

    /// `LIMIT_TX_BURST`: with a 512 B burst and 256 B entries the budget is 2 entries, and no
    /// doorbell ever releases more than the budget.
    #[test]
    fn llq_doorbells_stay_inside_the_burst_budget() {
        let (hal, mut d) = c7g_dev(512);
        let mut q = d.queue_pair(0);
        assert_eq!(q.io.tx.llq.as_ref().expect("llq").burst, TxBurst::new(2));
        for i in 0..40 {
            q.try_send(&frame(60 + i, 1)).expect("send");
            q.poll_tx_completions(ENA_POLL_BUDGET);
        }
        assert_eq!(hal.tx_rule_faults(), crate::mock::TxRuleFaults::default());
        assert!(hal.max_entries_per_doorbell() <= 2);
        assert_eq!(hal.take_wire_frames().len(), 40);
        // A doorbell resets the budget, as in `ena_com_write_tx_sq_doorbell`.
        assert_eq!(q.io.tx.llq.as_ref().expect("llq").burst, TxBurst::new(2));
    }

    /// When the budget is used up and entries are waiting, the doorbell is rung before the next
    /// entry is written (`ena_com_is_doorbell_needed`), so no doorbell releases more than the
    /// budget.
    #[test]
    fn exhausted_burst_budget_rings_the_doorbell_first() {
        let (hal, mut d) = c7g_dev(512);
        let mut q = d.queue_pair(0);
        q.try_send(&frame(60, 1)).expect("send");
        let before = hal.tx_doorbells();
        assert_eq!(before, [(0, 1, 1)]);
        // Pretend the last entry was not announced and the budget is spent.
        q.io.tx.doorbell_tail = 0;
        q.io.tx.llq.as_mut().expect("llq").burst.left = 0;
        q.try_send(&frame(61, 2)).expect("send");
        // First a doorbell for the pending tail, then the doorbell of the new entry.
        let after = hal.tx_doorbells();
        assert_eq!(after[1..], [(0, 1, 0), (0, 2, 1)]);
        assert_eq!(hal.tx_rule_faults(), crate::mock::TxRuleFaults::default());
    }

    /// A device refuses the entries a driver writes beyond the burst between two doorbells.
    #[test]
    fn device_refuses_entries_beyond_its_burst() {
        let (hal, mut d) = c7g_dev(256);
        let mut q = d.queue_pair(0);
        assert_eq!(q.io.tx.llq.as_ref().expect("llq").burst, TxBurst::new(1));
        // Lose the first doorbell (rung on a register the device ignores), so the next doorbell
        // releases two entries against a one-entry burst.
        let real = q.io.tx.doorbell;
        q.io.tx.doorbell = 0x3000;
        q.try_send(&frame(60, 1)).expect("send");
        q.io.tx.doorbell = real;
        q.try_send(&frame(61, 2)).expect("send");
        assert_eq!(hal.tx_rule_faults().burst, 1);
        assert_eq!(
            hal.take_wire_frames().len(),
            1,
            "the second entry was refused"
        );
        assert_eq!(hal.max_entries_per_doorbell(), 2);
    }

    #[test]
    fn burst_budget_accounting() {
        let mut b = TxBurst::new(2);
        assert!(!b.doorbell_needed(1));
        b.consume(1);
        assert!(!b.doorbell_needed(1));
        b.consume(1);
        assert!(b.doorbell_needed(1));
        b.doorbell_rung();
        assert!(!b.doorbell_needed(2) && b.doorbell_needed(3));
        // No limit.
        let mut u = TxBurst::new(0);
        u.consume(100);
        assert!(!u.doorbell_needed(100));
    }

    /// Host-memory tx (t4g, or LLQ declined) never sends metadata descriptors and keeps the first
    /// flag on the packet descriptor.
    #[test]
    fn host_tx_is_unchanged_by_the_accel_flags() {
        let hal = MockHal::with_config(MockConfig {
            llq_accel: crate::admin::LLQ_ACCEL_DISABLE_META_CACHING
                | crate::admin::LLQ_ACCEL_LIMIT_TX_BURST,
            llq_dev_burst_bytes: 512,
            ..MockConfig::default()
        });
        let pci = PciFunction {
            vendor_id: regs::PCI_VENDOR_AMAZON,
            device_id: 0xec20,
            has_llq_bar: true,
            ..PciFunction::default()
        };
        let cfg = EnaConfig {
            queue_pairs: 1,
            queue_depth: 8,
            mtu: 1500,
            prefer_llq: false,
            msi_address: None,
        };
        let mut d = EnaDevice::probe_with(hal.clone(), pci, cfg).expect("probe");
        let ring = d.queue_infos()[0].tx.sq_ring.expect("host ring");
        let mut q = d.queue_pair(0);
        assert!(q.io.tx.llq.is_none());
        q.try_send(&frame(100, 5)).expect("send");
        // SAFETY: `ring` is the live SQ ring; slot 0 holds the first descriptor.
        let raw = unsafe { core::slice::from_raw_parts(ring.virt, TX_DESC_SIZE) };
        let t = TxDesc::read_from(raw);
        assert!(t.first() && t.last() && !t.is_meta());
        assert_eq!(hal.take_wire_frames().len(), 1);
        assert!(hal.llq_enabled().is_none());
    }
}
