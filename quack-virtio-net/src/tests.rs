use super::*;
use std::cell::RefCell;

/// Fake PCI function: config space with a capability chain, and one BAR of plain memory.
#[derive(Debug)]
struct Fake {
    cfg: Vec<u32>,
    bar: RefCell<Vec<u8>>,
    dev_sel: RefCell<u32>,
    kicks: RefCell<Vec<u16>>,
}

const COMMON: usize = 0;
const NOTIFY: usize = 0x100;
const DEVCFG: usize = 0x200;

impl Fake {
    fn new() -> Self {
        let mut cfg = vec![0u32; 64];
        cfg[0x34 / 4] = 0x40;
        // (offset, type, next, bar offset)
        let caps = [(0x40usize, 1u32, 0x50u32, COMMON), (0x50, 2, 0x70, NOTIFY), (0x70, 4, 0, DEVCFG)];
        for (at, ty, next, off) in caps {
            cfg[at / 4] = 0x09 | (next << 8) | (20 << 16) | (ty << 24);
            cfg[at / 4 + 1] = 0; // BAR 0
            cfg[at / 4 + 2] = off as u32;
            if ty == 2 {
                cfg[at / 4 + 4] = 4; // notify_off_multiplier
            }
        }
        let mut bar = vec![0u8; 0x300];
        bar[COMMON + C_Q_SIZE..COMMON + C_Q_SIZE + 2].copy_from_slice(&256u16.to_le_bytes());
        bar[DEVCFG..DEVCFG + 6].copy_from_slice(&[2, 0, 0, 0, 0, 9]);
        Self { cfg, bar: RefCell::new(bar), dev_sel: RefCell::new(0), kicks: RefCell::default() }
    }
}

#[derive(Debug)]
struct Hw<'a>(&'a Fake, bool);

impl PciHal for Hw<'_> {
    fn cfg_read32(&self, off: u16) -> u32 {
        self.0.cfg[usize::from(off) / 4]
    }
    fn bar_read8(&self, _: u8, off: usize) -> u8 {
        self.0.bar.borrow()[off]
    }
    fn bar_read16(&self, _: u8, off: usize) -> u16 {
        let b = self.0.bar.borrow();
        u16::from_le_bytes([b[off], b[off + 1]])
    }
    fn bar_read32(&self, _: u8, off: usize) -> u32 {
        if off == COMMON + C_DEV_FEAT {
            return if *self.0.dev_sel.borrow() == 0 { F_MAC } else { u32::from(self.1) };
        }
        let b = self.0.bar.borrow();
        u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    }
    fn bar_write8(&self, _: u8, off: usize, v: u8) {
        self.0.bar.borrow_mut()[off] = v;
    }
    fn bar_write16(&self, _: u8, off: usize, v: u16) {
        if (NOTIFY..DEVCFG).contains(&off) {
            self.0.kicks.borrow_mut().push(v);
        }
        self.0.bar.borrow_mut()[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn bar_write32(&self, _: u8, off: usize, v: u32) {
        if off == COMMON + C_DEV_FEAT_SEL {
            *self.0.dev_sel.borrow_mut() = v;
        }
        self.0.bar.borrow_mut()[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn dma_alloc(&self, len: usize, _align: usize) -> DmaBuf {
        let mem = vec![0u8; len + 4096].leak();
        let virt = mem.as_mut_ptr();
        let virt = virt.wrapping_add(virt.align_offset(4096));
        DmaBuf { virt, phys: virt as u64, len }
    }
    fn barrier(&self) {}
}

/// Pretend to be the device: complete a used element on a queue.
fn complete(q: &Queue, id: u32, len: u32) {
    // SAFETY: the fake device owns this used ring, indexed modulo its depth.
    unsafe {
        let idx = q.used_idx();
        let e = q.ring.virt.add(q.used_off + 4 + usize::from(idx % q.size) * 8);
        write_volatile(e.cast::<u32>(), id);
        write_volatile(e.add(4).cast::<u32>(), len);
        write_volatile(q.ring.virt.add(q.used_off + 2).cast::<u16>(), idx.wrapping_add(1));
    }
}

#[test]
fn init_reads_mac_and_fills_rx() {
    let f = Fake::new();
    let dev = VirtioNet::new(Hw(&f, true)).unwrap();
    assert_eq!(dev.mac(), [2, 0, 0, 0, 0, 9]);
    assert_eq!(dev.mtu(), 1500);
    assert_eq!(dev.rx.size, MAX_QUEUE);
    assert_eq!(dev.rx.avail_idx, MAX_QUEUE);
    assert_eq!(f.bar.borrow()[COMMON + C_STATUS] & STATUS_DRIVER_OK, STATUS_DRIVER_OK);
}

#[test]
fn legacy_device_is_rejected() {
    let f = Fake::new();
    assert_eq!(VirtioNet::new(Hw(&f, false)).unwrap_err(), InitError::NoVersion1);
}

#[test]
fn receive_strips_header_and_reposts() {
    let f = Fake::new();
    let mut dev = VirtioNet::new(Hw(&f, true)).unwrap();
    // SAFETY: RX slot 0 is posted to the fake and has room for the three bytes.
    unsafe {
        let b = dev.rx.buf_ptr(0);
        core::ptr::copy_nonoverlapping([1u8, 2, 3].as_ptr(), b.add(NET_HDR_LEN), 3);
    }
    complete(&dev.rx, 0, (NET_HDR_LEN + 3) as u32);
    let mut got = Vec::new();
    assert_eq!(dev.poll_rx(8, &mut |fr| got.push(fr.to_vec())), 1);
    assert_eq!(got, vec![vec![1, 2, 3]]);
    assert_eq!(dev.rx.avail_idx, MAX_QUEUE + 1);
    assert_eq!(dev.poll_rx(8, &mut |_| {}), 0);
}

#[test]
fn variable_tx_cancels_or_commits_the_actual_length() {
    let f = Fake::new();
    let mut dev = VirtioNet::new(Hw(&f, true)).unwrap();
    let free = dev.tx_free;
    let kicks = f.kicks.borrow().len();
    for n in [0, 1401] {
        dev.try_send_variable(1400, &mut |_| n).unwrap();
        assert_eq!(dev.tx_free, free);
        assert_eq!(dev.tx.avail_idx, 0);
        assert_eq!(f.kicks.borrow().len(), kicks);
    }
    dev.try_send_variable(1400, &mut |slot| {
        slot[..65].fill(7);
        65
    }).unwrap();
    assert_eq!(dev.tx.avail_idx, 1);
    // SAFETY: the fake owns the submitted, aligned descriptor at index 0.
    let len = unsafe { read_volatile(dev.tx.desc_ptr(0).add(8).cast::<u32>()) };
    assert_eq!(len as usize, NET_HDR_LEN + 65);
}

#[test]
fn transmit_until_full_then_reclaim() {
    let f = Fake::new();
    let mut dev = VirtioNet::new(Hw(&f, true)).unwrap();
    for _ in 0..MAX_QUEUE {
        dev.try_send(&[7; 60]).unwrap();
    }
    assert_eq!(dev.try_send(&[7; 60]), Err(TxFull));
    // SAFETY: the fake owns the submitted buffer at index 0.
    unsafe {
        let b = dev.tx.buf_ptr(0);
        assert_eq!(*b.add(NET_HDR_LEN), 7);
        assert_eq!(*b, 0);
    }
    complete(&dev.tx, 3, 0);
    dev.try_send(&[8; 60]).unwrap();
    // SAFETY: slot 3 has just been resubmitted to the fake device.
    unsafe { assert_eq!(*dev.tx.buf_ptr(3).add(NET_HDR_LEN), 8) };
    assert!(f.kicks.borrow().contains(&TX_QUEUE));
}
