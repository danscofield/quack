//! Dev-only virtio-net `NetDevice` for QEMU (Requirement 12.4).
//!
//! QEMU does not emulate ENA, so the QEMU smoke test runs over a modern (virtio 1.0) PCI
//! virtio-net device. The driver uses two split virtqueues (receive 0, transmit 1), no
//! offloads, and polling only. Everything is behind the `qemu` feature.
#![cfg_attr(not(test), no_std)]
#![cfg(feature = "qemu")]
// Casts are bounded by queue sizes (<= 64) and the 2 KiB buffer length.
#![allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]

use core::ptr::{read_volatile, write_volatile};
use quack_ena::DmaBuf;
use quack_net::{NetDevice, Receive, TxFull};

const PCI_CAP_PTR: u16 = 0x34;
const PCI_CAP_VENDOR: u32 = 0x09;
const CFG_COMMON: u32 = 1;
const CFG_NOTIFY: u32 = 2;
const CFG_DEVICE: u32 = 4;

// Common configuration structure offsets.
const C_DEV_FEAT_SEL: usize = 0;
const C_DEV_FEAT: usize = 4;
const C_DRV_FEAT_SEL: usize = 8;
const C_DRV_FEAT: usize = 12;
const C_STATUS: usize = 20;
const C_Q_SELECT: usize = 22;
const C_Q_SIZE: usize = 24;
const C_Q_ENABLE: usize = 28;
const C_Q_NOTIFY_OFF: usize = 30;
const C_Q_DESC: usize = 32;
const C_Q_DRIVER: usize = 40;
const C_Q_DEVICE: usize = 48;

const STATUS_ACK: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

const F_MAC: u32 = 1 << 5;
/// `VIRTIO_F_VERSION_1` is feature bit 32, which is bit 0 of the upper feature word.
const F_VERSION_1_HI: u32 = 1;

const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;
/// Largest queue size used; keeps the TX free map in one `u64`.
const MAX_QUEUE: u16 = 64;
/// `virtio_net_hdr_v1` length.
const NET_HDR_LEN: usize = 12;
/// Size of every packet buffer.
const BUF_LEN: usize = 2048;
const DESC_F_WRITE: u16 = 2;
const MTU: usize = 1500;
const FALLBACK_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// Platform access the driver needs: PCI config space, BAR registers, DMA, barriers.
pub trait PciHal {
    /// Read a dword from the device's PCI configuration space (`off` is a multiple of 4).
    fn cfg_read32(&self, off: u16) -> u32;
    fn bar_read8(&self, bar: u8, off: usize) -> u8;
    fn bar_read16(&self, bar: u8, off: usize) -> u16;
    fn bar_read32(&self, bar: u8, off: usize) -> u32;
    fn bar_write8(&self, bar: u8, off: usize, v: u8);
    fn bar_write16(&self, bar: u8, off: usize, v: u16);
    fn bar_write32(&self, bar: u8, off: usize, v: u32);
    /// Allocate zeroed, physically contiguous DMA memory.
    fn dma_alloc(&self, len: usize, align: usize) -> DmaBuf;
    /// Full memory barrier ordering ring writes against device-visible index updates.
    fn barrier(&self);
}

/// Why [`VirtioNet::new`] failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitError {
    /// A required virtio PCI capability (common, notify, or device config) is missing.
    MissingCapability,
    /// The device does not offer `VIRTIO_F_VERSION_1` (legacy-only device).
    NoVersion1,
    /// The device cleared `FEATURES_OK`.
    FeaturesRejected,
    /// A queue is not available (size 0).
    QueueUnavailable,
}

#[derive(Debug, Clone, Copy)]
struct Region {
    bar: u8,
    off: usize,
}

struct Queue {
    index: u16,
    size: u16,
    ring: DmaBuf,
    bufs: DmaBuf,
    avail_off: usize,
    used_off: usize,
    avail_idx: u16,
    last_used: u16,
    notify: Region,
}

impl core::fmt::Debug for Queue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Queue")
            .field("index", &self.index)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Queue {
    fn desc_ptr(&self, i: u16) -> *mut u8 {
        // SAFETY: `i < size` and the descriptor table is the first `16 * size` bytes of `ring`.
        unsafe { self.ring.virt.add(usize::from(i) * 16) }
    }
    fn buf_ptr(&self, i: u16) -> *mut u8 {
        // SAFETY: `i < size` and `bufs` holds `size * BUF_LEN` bytes.
        unsafe { self.bufs.virt.add(usize::from(i) * BUF_LEN) }
    }
    fn buf_phys(&self, i: u16) -> u64 {
        self.bufs.phys + (usize::from(i) * BUF_LEN) as u64
    }
    fn write_desc(&self, i: u16, len: u32, flags: u16) {
        let p = self.desc_ptr(i);
        // SAFETY: `p` points at descriptor `i` inside the DMA ring allocation; fields are
        // naturally aligned (16 byte descriptors in a page aligned allocation).
        unsafe {
            write_volatile(p.cast::<u64>(), self.buf_phys(i));
            write_volatile(p.add(8).cast::<u32>(), len);
            write_volatile(p.add(12).cast::<u16>(), flags);
            write_volatile(p.add(14).cast::<u16>(), 0);
        }
    }
    /// Make descriptor `id` available to the device (does not notify).
    fn push_avail<H: PciHal>(&mut self, hal: &H, id: u16) {
        let slot = usize::from(self.avail_idx % self.size);
        // SAFETY: the avail ring is `4 + 2 * size` bytes at `avail_off` inside `ring`;
        // `slot < size`.
        unsafe {
            let base = self.ring.virt.add(self.avail_off);
            write_volatile(base.add(4 + slot * 2).cast::<u16>(), id);
            hal.barrier();
            self.avail_idx = self.avail_idx.wrapping_add(1);
            write_volatile(base.add(2).cast::<u16>(), self.avail_idx);
        }
        hal.barrier();
    }
    fn used_idx(&self) -> u16 {
        // SAFETY: the used ring header lives at `used_off` inside `ring`.
        unsafe { read_volatile(self.ring.virt.add(self.used_off + 2).cast::<u16>()) }
    }
    /// Pop one used element as `(descriptor id, length)`.
    fn pop_used<H: PciHal>(&mut self, hal: &H) -> Option<(u16, u32)> {
        if self.used_idx() == self.last_used {
            return None;
        }
        hal.barrier();
        let slot = usize::from(self.last_used % self.size);
        // SAFETY: used ring entries are 8 bytes each starting 4 bytes after `used_off`.
        let (id, len) = unsafe {
            let e = self.ring.virt.add(self.used_off + 4 + slot * 8);
            (read_volatile(e.cast::<u32>()), read_volatile(e.add(4).cast::<u32>()))
        };
        self.last_used = self.last_used.wrapping_add(1);
        // `id` comes from the device; a bad value is clamped so we never index out of range.
        Some((u16::try_from(id).unwrap_or(0) % self.size, len))
    }
    fn kick<H: PciHal>(&self, hal: &H) {
        hal.bar_write16(self.notify.bar, self.notify.off, self.index);
    }
}

/// A virtio-net device driven by polling.
#[derive(Debug)]
pub struct VirtioNet<H: PciHal> {
    hal: H,
    mac: [u8; 6],
    rx: Queue,
    tx: Queue,
    /// Bit `i` set means TX buffer `i` is free.
    tx_free: u64,
}

fn align_up(v: usize, a: usize) -> usize {
    v.div_ceil(a) * a
}

impl<H: PciHal> VirtioNet<H> {
    /// Find the virtio capabilities, negotiate features, set up both queues, and start the
    /// device.
    ///
    /// # Errors
    /// See [`InitError`].
    pub fn new(hal: H) -> Result<Self, InitError> {
        let (mut common, mut notify, mut dev) = (None, None, None);
        let mut mult = 0u32;
        let mut ptr = (hal.cfg_read32(PCI_CAP_PTR) & 0xfc) as u16;
        for _ in 0..48 {
            if ptr == 0 {
                break;
            }
            let d0 = hal.cfg_read32(ptr);
            if d0 & 0xff == PCI_CAP_VENDOR {
                let region = Region {
                    bar: (hal.cfg_read32(ptr + 4) & 0xff) as u8,
                    off: hal.cfg_read32(ptr + 8) as usize,
                };
                match d0 >> 24 {
                    CFG_COMMON => common = Some(region),
                    CFG_NOTIFY => {
                        notify = Some(region);
                        mult = hal.cfg_read32(ptr + 16);
                    }
                    CFG_DEVICE => dev = Some(region),
                    _ => {}
                }
            }
            ptr = ((d0 >> 8) & 0xfc) as u16;
        }
        let (Some(common), Some(notify), Some(dev)) = (common, notify, dev) else {
            return Err(InitError::MissingCapability);
        };
        let c = |off: usize| common.off + off;

        hal.bar_write8(common.bar, c(C_STATUS), 0);
        hal.bar_write8(common.bar, c(C_STATUS), STATUS_ACK);
        hal.bar_write8(common.bar, c(C_STATUS), STATUS_ACK | STATUS_DRIVER);
        hal.bar_write32(common.bar, c(C_DEV_FEAT_SEL), 0);
        let lo = hal.bar_read32(common.bar, c(C_DEV_FEAT));
        hal.bar_write32(common.bar, c(C_DEV_FEAT_SEL), 1);
        let hi = hal.bar_read32(common.bar, c(C_DEV_FEAT));
        if hi & F_VERSION_1_HI == 0 {
            return Err(InitError::NoVersion1);
        }
        let want_lo = lo & F_MAC;
        hal.bar_write32(common.bar, c(C_DRV_FEAT_SEL), 0);
        hal.bar_write32(common.bar, c(C_DRV_FEAT), want_lo);
        hal.bar_write32(common.bar, c(C_DRV_FEAT_SEL), 1);
        hal.bar_write32(common.bar, c(C_DRV_FEAT), F_VERSION_1_HI);
        let st = STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK;
        hal.bar_write8(common.bar, c(C_STATUS), st);
        if hal.bar_read8(common.bar, c(C_STATUS)) & STATUS_FEATURES_OK == 0 {
            return Err(InitError::FeaturesRejected);
        }

        let mut mac = FALLBACK_MAC;
        if want_lo & F_MAC != 0 {
            for (i, b) in mac.iter_mut().enumerate() {
                *b = hal.bar_read8(dev.bar, dev.off + i);
            }
        }

        let setup = |index: u16| -> Result<Queue, InitError> {
            hal.bar_write16(common.bar, c(C_Q_SELECT), index);
            let max = hal.bar_read16(common.bar, c(C_Q_SIZE));
            if max == 0 {
                return Err(InitError::QueueUnavailable);
            }
            let size = max.min(MAX_QUEUE);
            hal.bar_write16(common.bar, c(C_Q_SIZE), size);
            let n = usize::from(size);
            let avail_off = 16 * n;
            let used_off = align_up(avail_off + 6 + 2 * n, 4);
            let ring = hal.dma_alloc(used_off + 6 + 8 * n, 4096);
            let bufs = hal.dma_alloc(n * BUF_LEN, 4096);
            let w64 = |off: usize, v: u64| {
                hal.bar_write32(common.bar, c(off), v as u32);
                hal.bar_write32(common.bar, c(off + 4), (v >> 32) as u32);
            };
            w64(C_Q_DESC, ring.phys);
            w64(C_Q_DRIVER, ring.phys + avail_off as u64);
            w64(C_Q_DEVICE, ring.phys + used_off as u64);
            let noff = usize::from(hal.bar_read16(common.bar, c(C_Q_NOTIFY_OFF)));
            hal.bar_write16(common.bar, c(C_Q_ENABLE), 1);
            Ok(Queue {
                index,
                size,
                ring,
                bufs,
                avail_off,
                used_off,
                avail_idx: 0,
                last_used: 0,
                notify: Region { bar: notify.bar, off: notify.off + noff * mult as usize },
            })
        };
        let mut rx = setup(RX_QUEUE)?;
        let tx = setup(TX_QUEUE)?;

        for i in 0..rx.size {
            rx.write_desc(i, BUF_LEN as u32, DESC_F_WRITE);
            rx.push_avail(&hal, i);
        }
        hal.bar_write8(common.bar, c(C_STATUS), st | STATUS_DRIVER_OK);
        rx.kick(&hal);

        let tx_free = if tx.size >= 64 { u64::MAX } else { (1u64 << tx.size) - 1 };
        Ok(Self { hal, mac, rx, tx, tx_free })
    }

    fn reclaim_tx(&mut self) {
        while let Some((id, _)) = self.tx.pop_used(&self.hal) {
            self.tx_free |= 1 << id;
        }
    }
}

impl<H: PciHal> NetDevice for VirtioNet<H> {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn mtu(&self) -> usize {
        MTU
    }

    fn try_send(&mut self, frame: &[u8]) -> Result<(), TxFull> {
        // A frame that can never fit is dropped rather than reported as `TxFull`, which would
        // make the stack retry it forever.
        if frame.len() > BUF_LEN - NET_HDR_LEN {
            return Ok(());
        }
        self.try_send_with(frame.len(), &mut |out| out.copy_from_slice(frame))
    }

    fn try_send_variable(&mut self, len: usize, fill: &mut dyn FnMut(&mut [u8]) -> usize) -> Result<(), TxFull> {
        if len > BUF_LEN - NET_HDR_LEN {
            return Err(TxFull);
        }
        if self.tx_free == 0 {
            self.reclaim_tx();
        }
        if self.tx_free == 0 {
            return Err(TxFull);
        }
        let id = self.tx_free.trailing_zeros() as u16;
        let buf = self.tx.buf_ptr(id);
        // SAFETY: `buf` points at a `BUF_LEN` byte buffer owned by this descriptor, which is
        // free so the device is not reading it; the length check above bounds the slice.
        let used = unsafe {
            core::ptr::write_bytes(buf, 0, NET_HDR_LEN);
            fill(core::slice::from_raw_parts_mut(buf.add(NET_HDR_LEN), len))
        };
        if used == 0 || used > len {
            return Ok(());
        }
        self.tx_free &= !(1 << id);
        self.tx.write_desc(id, (used + NET_HDR_LEN) as u32, 0);
        self.tx.push_avail(&self.hal, id);
        self.tx.kick(&self.hal);
        Ok(())
    }

    fn poll_rx_with_tx(&mut self, budget: usize, sink: &mut Receive<'_>) -> usize {
        let mut n = 0;
        while n < budget {
            let Some((id, len)) = self.rx.pop_used(&self.hal) else { break };
            n += 1;
            let len = (len as usize).min(BUF_LEN);
            let mut more = true;
            if len > NET_HDR_LEN {
                // SAFETY: this used RX descriptor is exclusively ours until
                // repost, disjoint from TX, and `len <= BUF_LEN`.
                let frame = unsafe {
                    core::slice::from_raw_parts_mut(
                        self.rx.buf_ptr(id).add(NET_HDR_LEN),
                        len - NET_HDR_LEN,
                    )
                };
                more = sink(frame, &mut |size, fill| self.try_send_with(size, fill));
            }
            self.rx.push_avail(&self.hal, id);
            if !more {
                break;
            }
        }
        if n > 0 {
            self.rx.kick(&self.hal);
        }
        n
    }
}

#[cfg(test)]
mod tests;
