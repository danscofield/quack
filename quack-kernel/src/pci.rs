//! PCI enumeration through ECAM.
//!
//! [`enumerate`] scans every bus of an ECAM window through the
//! [`ConfigSpace`] trait, so the logic is tested on the host with a fake. [`Ecam`]
//! is the memory-mapped implementation (the window must be mapped with
//! `mm::map_device` first).
/// Maximum devices recorded.
pub const MAX_DEVICES: usize = 64;
/// Access to PCI configuration space of one segment.
pub trait ConfigSpace {
    /// Reads a dword. `off` is a multiple of 4 below 4096.
    fn read32(&self, bus: u8, dev: u8, func: u8, off: u16) -> u32;
    /// Writes a dword.
    fn write32(&self, bus: u8, dev: u8, func: u8, off: u16, val: u32);
}
/// A decoded base address register.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bar {
    /// Physical base address (memory BARs only). 0 when unassigned or unused.
    pub base: u64,
    /// Size in bytes, 0 when the BAR is unused.
    pub size: u64,
    /// True for a 64-bit memory BAR.
    pub is_64bit: bool,
    /// True for an I/O space BAR (not used on aarch64 ECAM platforms).
    pub is_io: bool,
}
/// One PCI function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciDevice {
    /// Bus number.
    pub bus: u8,
    /// Device number.
    pub dev: u8,
    /// Function number.
    pub func: u8,
    /// Vendor id.
    pub vendor: u16,
    /// Device id.
    pub device: u16,
    /// Class code, subclass, programming interface packed as `class << 16 | sub << 8 | prog_if`.
    pub class: u32,
    /// Header type without the multifunction bit.
    pub header_type: u8,
    /// Base address registers (six for type 0, two for bridges, rest unused).
    pub bars: [Bar; 6],
}
const CMD_OFFSET: u16 = 0x04;
const CMD_DECODE_BITS: u32 = 0b11;
/// Enumerates every function present on buses `start_bus..=end_bus`.
///
/// Decoding is disabled while BARs are sized and restored afterwards.
/// Functions beyond `out.len()` are not recorded. Returns the number recorded.
pub fn enumerate<C: ConfigSpace>(cfg: &C, start_bus: u8, end_bus: u8, out: &mut [PciDevice]) -> usize {
    let mut n = 0;
    for bus in start_bus..=end_bus {
        for dev in 0..32u8 {
            let id0 = cfg.read32(bus, dev, 0, 0);
            if id0 & 0xFFFF == 0xFFFF {
                continue;
            }
            let multi = (cfg.read32(bus, dev, 0, 0x0C) >> 16) & 0x80 != 0;
            let funcs = if multi { 8 } else { 1 };
            for func in 0..funcs {
                let id = cfg.read32(bus, dev, func, 0);
                if id & 0xFFFF == 0xFFFF {
                    continue;
                }
                if n == out.len() {
                    return n;
                }
                out[n] = read_function(cfg, bus, dev, func, id);
                n += 1;
            }
        }
    }
    n
}
fn read_function<C: ConfigSpace>(cfg: &C, bus: u8, dev: u8, func: u8, id: u32) -> PciDevice {
    let class = cfg.read32(bus, dev, func, 0x08) >> 8;
    #[allow(clippy::cast_possible_truncation)]
    let header_type = ((cfg.read32(bus, dev, func, 0x0C) >> 16) & 0x7F) as u8;
    let mut d = PciDevice {
        bus,
        dev,
        func,
        vendor: (id & 0xFFFF) as u16,
        device: (id >> 16) as u16,
        class,
        header_type,
        bars: [Bar::default(); 6],
    };
    let nbars = match header_type {
        0 => 6,
        1 => 2,
        _ => 0,
    };
    let cmd = cfg.read32(bus, dev, func, CMD_OFFSET);
    cfg.write32(bus, dev, func, CMD_OFFSET, cmd & !CMD_DECODE_BITS);
    let mut i = 0;
    while i < nbars {
        let (bar, used) = read_bar(cfg, bus, dev, func, i);
        d.bars[i] = bar;
        i += used;
    }
    cfg.write32(bus, dev, func, CMD_OFFSET, cmd);
    d
}
/// Reads and sizes BAR `idx`. Returns the BAR and the number of slots it uses.
fn read_bar<C: ConfigSpace>(cfg: &C, bus: u8, dev: u8, func: u8, idx: usize) -> (Bar, usize) {
    #[allow(clippy::cast_possible_truncation)]
    let off = 0x10 + 4 * idx as u16;
    let orig = cfg.read32(bus, dev, func, off);
    let is_io = orig & 1 != 0;
    let is_64bit = !is_io && (orig >> 1) & 3 == 2;
    let mask = if is_io { !3u32 } else { !0xFu32 };
    cfg.write32(bus, dev, func, off, 0xFFFF_FFFF);
    let lo = cfg.read32(bus, dev, func, off);
    cfg.write32(bus, dev, func, off, orig);
    if is_64bit && idx < 5 {
        let orig_hi = cfg.read32(bus, dev, func, off + 4);
        cfg.write32(bus, dev, func, off + 4, 0xFFFF_FFFF);
        let hi = cfg.read32(bus, dev, func, off + 4);
        cfg.write32(bus, dev, func, off + 4, orig_hi);
        let sized = (u64::from(hi) << 32) | u64::from(lo & mask);
        let size = if sized == 0 { 0 } else { (!sized).wrapping_add(1) };
        let base = (u64::from(orig_hi) << 32) | u64::from(orig & mask);
        return (Bar { base, size, is_64bit: true, is_io: false }, 2);
    }
    let sized = lo & mask;
    let size = if sized == 0 { 0 } else { u64::from((!sized).wrapping_add(1)) };
    (Bar { base: u64::from(orig & mask), size, is_64bit: false, is_io }, 1)
}
/// Memory-mapped ECAM window.
#[derive(Clone, Copy, Debug)]
pub struct Ecam {
    base: u64,
    start_bus: u8,
}
impl Ecam {
    /// Creates an accessor for a window starting at `base` for bus `start_bus`.
    ///
    /// # Safety
    /// The window `[base, base + (buses << 20))` must be mapped as device memory
    /// (`mm::map_device`) for as long as the value is used.
    #[must_use]
    pub const unsafe fn new(base: u64, start_bus: u8) -> Self {
        Self { base, start_bus }
    }
    fn addr(&self, bus: u8, dev: u8, func: u8, off: u16) -> u64 {
        self.base + (u64::from(bus - self.start_bus) << 20) + (u64::from(dev) << 15) + (u64::from(func) << 12) + u64::from(off)
    }
}
impl ConfigSpace for Ecam {
    fn read32(&self, bus: u8, dev: u8, func: u8, off: u16) -> u32 {
        // SAFETY: `new` guarantees the window is mapped; the address is 4-aligned.
        unsafe { core::ptr::read_volatile(self.addr(bus, dev, func, off) as *const u32) }
    }
    fn write32(&self, bus: u8, dev: u8, func: u8, off: u16, val: u32) {
        // SAFETY: as for `read32`.
        unsafe { core::ptr::write_volatile(self.addr(bus, dev, func, off) as *mut u32, val) }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    /// Fake config space; BAR registers behave like real ones (write-all-ones reads back the size mask).
    #[derive(Default)]
    struct Fake {
        regs: RefCell<HashMap<(u8, u8, u8, u16), u32>>,
        bar_masks: HashMap<(u8, u8, u8, u16), u32>,
    }
    impl Fake {
        fn set(&self, b: u8, d: u8, f: u8, off: u16, v: u32) {
            self.regs.borrow_mut().insert((b, d, f, off), v);
        }
    }
    impl ConfigSpace for Fake {
        fn read32(&self, b: u8, d: u8, f: u8, off: u16) -> u32 {
            self.regs.borrow().get(&(b, d, f, off)).copied().unwrap_or(if off == 0 { 0xFFFF_FFFF } else { 0 })
        }
        fn write32(&self, b: u8, d: u8, f: u8, off: u16, v: u32) {
            let key = (b, d, f, off);
            let v = match self.bar_masks.get(&key) {
                Some(m) if v == 0xFFFF_FFFF => (v & m) | (self.regs.borrow().get(&key).copied().unwrap_or(0) & !m & 0xF),
                Some(m) => (v & m) | (self.regs.borrow().get(&key).copied().unwrap_or(0) & !m),
                None if (0x10..0x28).contains(&off) => return,
                None => v,
            };
            self.regs.borrow_mut().insert(key, v);
        }
    }
    #[test]
    fn finds_ena_like_device_and_sizes_bars() {
        let mut f = Fake::default();
        // 1d0f:ec20, class 02 00 00, 64-bit prefetchable BAR0 of 16 KiB at 0x8_0000_0000, 32-bit BAR2 of 64 KiB.
        f.set(0, 5, 0, 0, 0xEC20_1D0F);
        f.set(0, 5, 0, 0x08, 0x0200_0000);
        f.set(0, 5, 0, 0x04, 0x6);
        f.set(0, 5, 0, 0x10, 0x0000_000C);
        f.set(0, 5, 0, 0x14, 0x8);
        f.bar_masks.insert((0, 5, 0, 0x10), 0xFFFF_C000);
        f.bar_masks.insert((0, 5, 0, 0x14), 0xFFFF_FFFF);
        f.set(0, 5, 0, 0x18, 0x8000_0000);
        f.bar_masks.insert((0, 5, 0, 0x18), 0xFFFF_0000);
        let mut out = [PciDevice::default(); 4];
        let n = enumerate(&f, 0, 0, &mut out);
        assert_eq!(n, 1);
        let d = out[0];
        assert_eq!((d.vendor, d.device, d.class), (0x1D0F, 0xEC20, 0x02_0000));
        assert_eq!(d.bars[0], Bar { base: 0x8_0000_0000, size: 0x4000, is_64bit: true, is_io: false });
        assert_eq!(d.bars[1], Bar::default(), "upper half of a 64-bit BAR is skipped");
        assert_eq!(d.bars[2], Bar { base: 0x8000_0000, size: 0x1_0000, is_64bit: false, is_io: false });
        assert_eq!(f.read32(0, 5, 0, 0x04), 0x6, "command register restored");
        assert_eq!(f.read32(0, 5, 0, 0x10), 0xC, "BAR restored");
    }
    #[test]
    fn scans_multifunction_and_respects_capacity() {
        let f = Fake::default();
        f.set(1, 0, 0, 0, 0x0001_1234);
        f.set(1, 0, 0, 0x0C, 0x0080_0000);
        f.set(1, 0, 3, 0, 0x0002_1234);
        f.set(1, 2, 0, 0, 0x0003_1234);
        let mut out = [PciDevice::default(); 8];
        assert_eq!(enumerate(&f, 0, 2, &mut out), 3);
        assert_eq!((out[1].bus, out[1].dev, out[1].func), (1, 0, 3));
        let mut small = [PciDevice::default(); 2];
        assert_eq!(enumerate(&f, 0, 2, &mut small), 2);
    }
    #[test]
    fn ecam_addressing() {
        // SAFETY: the address is only computed, never dereferenced.
        let e = unsafe { Ecam::new(0x1000_0000, 4) };
        assert_eq!(e.addr(5, 2, 3, 0x10), 0x1000_0000 + (1 << 20) + (2 << 15) + (3 << 12) + 0x10);
    }
}
