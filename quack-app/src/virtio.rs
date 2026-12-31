//! Target `PciHal` for the dev-only virtio-net backend (QEMU smoke test).
use core::arch::asm;
use core::ptr::{read_volatile, write_volatile};
use quack_ena::DmaBuf;
use quack_kernel::console::CONSOLE;
use crate::generated::config;
use quack_kernel::fault::halt;
use quack_kernel::irq;
use quack_kernel::irqmode::Policy;
use quack_kernel::mm::{HEAP, map_device};
use quack_kernel::pci::{Bar, PciDevice};
use quack_kernel::platform;
use quack_mem::DmaAllocator;
use quack_virtio_net::{PciHal, VirtioNet};

const VIRTIO_VENDOR: u16 = 0x1af4;
/// Modern (virtio 1.0) network device.
const VIRTIO_NET_MODERN: u16 = 0x1041;

fn fatal(msg: core::fmt::Arguments<'_>) -> ! {
    CONSOLE.write_fmt_fault(format_args!("*** FATAL: {msg}\n"));
    halt()
}

/// [`PciHal`] over the function's BARs (mapped as device memory) and the kernel heap.
#[derive(Clone, Copy, Debug)]
pub struct VirtioHal {
    bus: u8,
    dev: u8,
    func: u8,
    bars: [Bar; 6],
}
impl VirtioHal {
    fn addr(&self, bar: u8, off: usize, n: usize) -> u64 {
        let Some(b) = self.bars.get(usize::from(bar)).filter(|b| b.size != 0 && b.base != 0) else {
            fatal(format_args!("virtio access to unmapped BAR{bar}"));
        };
        if (off as u64).checked_add(n as u64).is_none_or(|e| e > b.size) {
            fatal(format_args!("virtio BAR{bar}+{off:#x} outside its {:#x} byte window", b.size));
        }
        b.base + off as u64
    }
}
impl PciHal for VirtioHal {
    fn cfg_read32(&self, off: u16) -> u32 {
        platform::pci_config_read32(self.bus, self.dev, self.func, off).unwrap_or(u32::MAX)
    }
    fn bar_read8(&self, bar: u8, off: usize) -> u8 {
        // SAFETY: `addr` checked the address lies inside a mapped BAR.
        unsafe { read_volatile(self.addr(bar, off, 1) as *const u8) }
    }
    fn bar_read16(&self, bar: u8, off: usize) -> u16 {
        // SAFETY: as above; the driver passes aligned offsets.
        unsafe { read_volatile(self.addr(bar, off, 2) as *const u16) }
    }
    fn bar_read32(&self, bar: u8, off: usize) -> u32 {
        // SAFETY: as above.
        unsafe { read_volatile(self.addr(bar, off, 4) as *const u32) }
    }
    fn bar_write8(&self, bar: u8, off: usize, v: u8) {
        // SAFETY: as above.
        unsafe { write_volatile(self.addr(bar, off, 1) as *mut u8, v) }
    }
    fn bar_write16(&self, bar: u8, off: usize, v: u16) {
        // SAFETY: as above.
        unsafe { write_volatile(self.addr(bar, off, 2) as *mut u16, v) }
    }
    fn bar_write32(&self, bar: u8, off: usize, v: u32) {
        // SAFETY: as above.
        unsafe { write_volatile(self.addr(bar, off, 4) as *mut u32, v) }
    }
    fn dma_alloc(&self, len: usize, align: usize) -> DmaBuf {
        let Some(b) = DmaAllocator::new(&HEAP).alloc(len, align) else {
            fatal(format_args!("out of DMA memory for virtio ({len} bytes)"));
        };
        DmaBuf { virt: b.virt.as_ptr(), phys: b.phys, len: b.len }
    }
    fn barrier(&self) {
        // SAFETY: barrier only.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }
}

/// Finds the virtio-net function, enables it, maps its BARs, and starts the driver. Halts
/// with a console diagnostic when there is none or initialization fails.
pub fn init() -> VirtioNet<VirtioHal> {
    let devices = platform::pci_devices();
    let Some(d) = devices.iter().find(|d| d.vendor == VIRTIO_VENDOR && d.device == VIRTIO_NET_MODERN) else {
        fatal(format_args!("no virtio-net device found; {} PCI function(s) scanned", devices.len()));
    };
    let d: PciDevice = *d;
    if !platform::pci_enable(d.bus, d.dev, d.func) {
        fatal(format_args!("no ECAM window covers PCI bus {}", d.bus));
    }
    for (i, b) in d.bars.iter().enumerate().filter(|(_, b)| b.size != 0 && b.base != 0 && !b.is_io) {
        if let Err(e) = map_device(b.base, b.size) {
            fatal(format_args!("cannot map virtio BAR{i} {:#x}+{:#x}: {e:?}", b.base, b.size));
        }
    }
    // virtio-net has no interrupt support here: record the mode, route nothing.
    let policy = if config::NET_INTERRUPTS == "off" { Policy::Off } else { Policy::Auto };
    let _ = irq::prepare(&d, 0, 0, false, policy);
    irq::finish(true);
    match VirtioNet::new(VirtioHal { bus: d.bus, dev: d.dev, func: d.func, bars: d.bars }) {
        Ok(n) => n,
        Err(e) => fatal(format_args!("virtio-net initialization failed: {e:?}")),
    }
}
