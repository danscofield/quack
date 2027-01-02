//! Platform bring-up: ACPI discovery, PCI enumeration, `GICv3`, the architectural
//! timer, PSCI, and power-button shutdown. Bare-metal target only.
//!
//! [`init`] runs once on the boot core after `mm::init`. MMIO is mapped with
//! [`crate::mm::map_device`]. Interrupts stay masked until [`enable_irqs`].
use crate::acpi::{self, AcpiInfo};
use crate::banner::ticks_to_micros;
use crate::console::CONSOLE;
use crate::fault::halt;
use crate::gic;
use crate::mm::map_device;
use crate::pci::{self, Ecam, PciDevice};
use crate::percpu::PERCPU;
use crate::psci::{self, Conduit};
use crate::shutdown::{Action, Shutdown};
use crate::timer::micros_to_ticks;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use quack_boot::BootInfo;
/// Shutdown state. The QUIC server consults it to refuse new handshakes.
pub static SHUTDOWN: Shutdown = Shutdown::new();
/// Interrupt priority used for all interrupts (mid range).
const PRIORITY: u8 = 0x80;
struct State {
    acpi: AcpiInfo,
    pci: [PciDevice; pci::MAX_DEVICES],
    pci_count: usize,
    conduit: Option<Conduit>,
}
struct Global {
    ready: AtomicBool,
    inner: UnsafeCell<Option<State>>,
}
// SAFETY: written once by `init` before `ready` is set with Release; read-only after.
unsafe impl Sync for Global {}
static STATE: Global = Global { ready: AtomicBool::new(false), inner: UnsafeCell::new(None) };
static TIMER_FREQ: AtomicU64 = AtomicU64::new(0);
fn state() -> Option<&'static State> {
    if STATE.ready.load(Ordering::Acquire) {
        // SAFETY: `ready` is set after the single write and no later writes occur.
        unsafe { (*STATE.inner.get()).as_ref() }
    } else {
        None
    }
}
fn fatal(args: fmt::Arguments<'_>) -> ! {
    CONSOLE.write_fmt_fault(format_args!("*** FATAL: {args}\n"));
    halt()
}
/// ACPI data found at boot.
#[must_use]
pub fn acpi_info() -> Option<&'static AcpiInfo> {
    state().map(|s| &s.acpi)
}
/// PCI functions found at boot.
#[must_use]
pub fn pci_devices() -> &'static [PciDevice] {
    state().map_or(&[], |s| &s.pci[..s.pci_count])
}
// ---- MMIO helpers -------------------------------------------------------
// GIC registers are emulated by the hypervisor on Graviton, so every access goes
// through `mmio` to keep it a single trappable instruction.
fn r32(addr: u64) -> u32 {
    // SAFETY: callers pass aligned addresses inside ranges mapped with `map_device`.
    unsafe { crate::mmio::read32(addr) }
}
fn w32(addr: u64, v: u32) {
    // SAFETY: as for `r32`.
    unsafe { crate::mmio::write32(addr, v) }
}
fn w8(addr: u64, v: u8) {
    // SAFETY: as for `r32`.
    unsafe { crate::mmio::write8(addr, v) }
}
fn r64(addr: u64) -> u64 {
    // SAFETY: as for `r32`.
    unsafe { crate::mmio::read64(addr) }
}
fn w64(addr: u64, v: u64) {
    // SAFETY: as for `r32`.
    unsafe { crate::mmio::write64(addr, v) }
}
fn map_or_die(start: u64, len: u64, what: &str) {
    if let Err(e) = map_device(start, len) {
        fatal(format_args!("cannot map {what} {start:#x}+{len:#x}: {e:?}"));
    }
}
// ---- Initialization -----------------------------------------------------
/// Discovers ACPI devices, maps and programs the GIC and timer, enumerates
/// PCI, and records the PSCI conduit. Interrupts remain masked.
///
/// Halts with a console message when MADT lacks a `GICv3`, or when no
/// redistributor matches the boot core.
///
/// # Safety
/// Call once on the boot core after `mm::init` and `setup_core(0)`. `boot_info`
/// must hold the real RSDP, and ACPI memory must be mapped.
pub unsafe fn init(boot_info: &BootInfo) {
    // SAFETY: `mm::init` mapped ACPI regions read-only.
    let Some(acpi) = (unsafe { acpi::discover(boot_info.acpi_rsdp) }) else {
        fatal(format_args!("ACPI tables unusable"));
    };
    let Some(madt) = acpi.madt.as_ref().filter(|m| m.gicd != 0 && m.gicr_count != 0) else {
        fatal(format_args!("MADT has no GICv3 distributor and redistributor"));
    };
    let freq = counter_freq();
    TIMER_FREQ.store(freq, Ordering::Relaxed);
    let conduit = acpi.fadt.and_then(|f| f.psci);
    if conduit.is_none() {
        crate::kprintln!("warning: FADT reports no PSCI; shutdown and secondary cores unavailable");
    }
    init_gic_distributor(madt.gicd);
    for r in madt.gicr_ranges() {
        map_or_die(r.base, r.len, "GIC redistributor");
    }
    init_gic_core(&acpi, 0);
    if let Some(ged) = acpi.ged {
        configure_spi(madt.gicd, ged.gsiv, ged.edge, PERCPU[0].mpidr);
    } else {
        crate::kprintln!("warning: no GED in ACPI; power-button shutdown unavailable");
    }
    let mut devices = [PciDevice::default(); pci::MAX_DEVICES];
    let mut count = 0;
    for w in acpi.ecam_regions() {
        crate::kprintln!("platform: ECAM {:#x} buses {}-{}", w.base, w.start_bus, w.end_bus);
        map_or_die(w.base, w.len(), "PCI ECAM");
        // SAFETY: the window was just mapped as device memory.
        let ecam = unsafe { Ecam::new(w.base, w.start_bus) };
        count += pci::enumerate(&ecam, w.start_bus, w.end_bus, &mut devices[count..]);
    }
    // SAFETY: single writer before `ready` is published.
    unsafe { *STATE.inner.get() = Some(State { acpi, pci: devices, pci_count: count, conduit }) };
    STATE.ready.store(true, Ordering::Release);
    crate::kprintln!("platform: {count} PCI function(s), timer {freq} Hz");
    for d in pci_devices() {
        crate::kprintln!(
            "platform:   {:02x}:{:02x}.{} {:04x}:{:04x} class {:06x}",
            d.bus,
            d.dev,
            d.func,
            d.vendor,
            d.device,
            d.class
        );
    }
}
/// Sets memory space and bus master enable in the command register of a PCI function.
///
/// Returns false when no ECAM window covers `bus`.
#[must_use]
pub fn pci_enable(bus: u8, dev: u8, func: u8) -> bool {
    const CMD: u16 = 0x04;
    const MEM_AND_MASTER: u32 = 0b110;
    let Some(w) = state().and_then(|s| s.acpi.ecam_regions().iter().find(|w| (w.start_bus..=w.end_bus).contains(&bus))) else {
        return false;
    };
    // SAFETY: `init` mapped every ECAM window as device memory.
    let ecam = unsafe { Ecam::new(w.base, w.start_bus) };
    let v = pci::ConfigSpace::read32(&ecam, bus, dev, func, CMD);
    pci::ConfigSpace::write32(&ecam, bus, dev, func, CMD, v | MEM_AND_MASTER);
    true
}

/// Reads a dword of PCI configuration space (`off` a multiple of 4 below 4096).
///
/// Returns `None` when no ECAM window covers `bus`.
#[must_use]
pub fn pci_config_read32(bus: u8, dev: u8, func: u8, off: u16) -> Option<u32> {
    let w = state().and_then(|s| s.acpi.ecam_regions().iter().find(|w| (w.start_bus..=w.end_bus).contains(&bus)))?;
    // SAFETY: `init` mapped every ECAM window as device memory.
    let ecam = unsafe { Ecam::new(w.base, w.start_bus) };
    Some(pci::ConfigSpace::read32(&ecam, bus, dev, func, off))
}
/// Writes a dword of PCI configuration space (`off` a multiple of 4 below 4096).
///
/// Returns false when no ECAM window covers `bus`. Writing the command/status dword at offset 4
/// with status bits set clears them (write-one-to-clear), so write zeros there.
#[must_use]
pub fn pci_config_write32(bus: u8, dev: u8, func: u8, off: u16, val: u32) -> bool {
    let Some(w) = state().and_then(|s| s.acpi.ecam_regions().iter().find(|w| (w.start_bus..=w.end_bus).contains(&bus))) else {
        return false;
    };
    // SAFETY: `init` mapped every ECAM window as device memory.
    let ecam = unsafe { Ecam::new(w.base, w.start_bus) };
    pci::ConfigSpace::write32(&ecam, bus, dev, func, off, val);
    true
}
/// The PSCI conduit reported by the FADT.
#[must_use]
pub fn conduit() -> Option<Conduit> {
    state().and_then(|s| s.conduit)
}
/// Counter frequency in Hz, as read at boot.
#[must_use]
pub fn timer_freq() -> u64 {
    TIMER_FREQ.load(Ordering::Relaxed)
}
/// Programs this core's redistributor, CPU interface, and timer interrupt.
/// Secondary cores call this once, after `setup_core`.
pub fn init_core(core: usize) {
    if let Some(s) = state() {
        init_gic_core(&s.acpi, core);
    }
}
fn counter_freq() -> u64 {
    let f: u64;
    // SAFETY: reading CNTFRQ_EL0 has no side effects.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack, preserves_flags)) };
    f
}
fn init_gic_distributor(gicd: u64) {
    map_or_die(gicd, gic::GICD_SIZE, "GIC distributor");
    let ctlr = gicd + gic::GICD_CTLR;
    w32(ctlr, gic::GICD_CTLR_ARE_NS);
    wait_rwp(ctlr);
    // Same value as Linux (`gic_dist_init`): ARE_NS | EnableGrp1A | EnableGrp1.
    w32(ctlr, gic::GICD_CTLR_ARE_NS | gic::GICD_CTLR_ENABLE_GRP1_NS | gic::GICD_CTLR_ENABLE_G1);
    wait_rwp(ctlr);
}
fn wait_rwp(ctlr: u64) {
    while r32(ctlr) & gic::GICD_CTLR_RWP != 0 {
        core::hint::spin_loop();
    }
}
fn init_gic_core(acpi: &AcpiInfo, core: usize) {
    let mpidr = PERCPU[core].mpidr;
    let Some(madt) = acpi.madt.as_ref() else { return };
    let rd = madt
        .gicr_ranges()
        .iter()
        .find_map(|r| gic::find_redistributor(r.base, r.len, mpidr, r64));
    let Some(rd) = rd else { fatal(format_args!("no GIC redistributor for MPIDR {mpidr:#x}")) };
    // Wake the redistributor.
    let waker = rd + gic::GICR_WAKER;
    w32(waker, r32(waker) & !gic::GICR_WAKER_PROCESSOR_SLEEP);
    while r32(waker) & gic::GICR_WAKER_CHILDREN_ASLEEP != 0 {
        core::hint::spin_loop();
    }
    // Timer PPI: group 1, priority, enabled.
    let sgi = rd + gic::GICR_SGI_FRAME;
    let bit = 1u32 << gic::TIMER_INTID;
    w32(sgi + gic::GICR_IGROUPR0, r32(sgi + gic::GICR_IGROUPR0) | bit);
    w8(sgi + gic::ipriorityr(gic::TIMER_INTID), PRIORITY);
    w32(sgi + gic::GICR_ISENABLER0, bit);
    // CPU interface: system registers on, all priorities, group 1 on.
    // ICC_SRE_EL1 = S3_0_C12_C12_5, ICC_PMR_EL1 = S3_0_C4_C6_0,
    // ICC_BPR1_EL1 = S3_0_C12_C12_3, ICC_IGRPEN1_EL1 = S3_0_C12_C12_7.
    // SAFETY: standard GICv3 CPU interface setup at EL1.
    unsafe {
        asm!(
            "mrs {t}, S3_0_C12_C12_5",
            "orr {t}, {t}, #1",
            "msr S3_0_C12_C12_5, {t}",
            "isb",
            "msr S3_0_C4_C6_0, {pmr}",
            "msr S3_0_C12_C12_3, xzr",
            "msr S3_0_C12_C12_7, {one}",
            "isb",
            t = out(reg) _,
            pmr = in(reg) 0xFFu64,
            one = in(reg) 1u64,
            options(nostack),
        );
    }
}
/// Routes SPI `intid` to the core with `mpidr` as a group 1 interrupt and enables it.
fn configure_spi(gicd: u64, intid: u32, edge: bool, mpidr: u64) {
    w32(gicd + gic::igroupr(intid), r32(gicd + gic::igroupr(intid)) | 1 << (intid % 32));
    w8(gicd + gic::ipriorityr(intid), PRIORITY);
    let cfg = gicd + gic::icfgr(intid);
    let v = r32(cfg) & !gic::icfgr_edge_bit(intid);
    w32(cfg, if edge { v | gic::icfgr_edge_bit(intid) } else { v });
    w64(gicd + gic::irouter(intid), gic::irouter_value(mpidr));
    w32(gicd + gic::isenabler(intid), 1 << (intid % 32));
}
/// Unmasks IRQs on the calling core.
pub fn enable_irqs() {
    // SAFETY: clears the IRQ mask bit; handlers are installed in the vector table.
    unsafe { asm!("msr daifclr, #2", options(nomem, nostack)) };
}
// ---- Timer --------------------------------------------------------------
/// Reads the virtual counter.
#[must_use]
pub fn now_ticks() -> u64 {
    let c: u64;
    // SAFETY: reading the counter has no side effects.
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) c, options(nomem, nostack, preserves_flags)) };
    c
}
/// Microseconds since counter reset.
#[must_use]
pub fn now_micros() -> u64 {
    ticks_to_micros(now_ticks(), TIMER_FREQ.load(Ordering::Relaxed).max(1))
}
/// Arms the EL1 physical timer to fire at counter value `deadline_ticks`. While
/// shutdown is draining, the deadline is clamped to the end of the grace period.
pub fn arm_timer(deadline_ticks: u64) {
    let mut d = deadline_ticks;
    if let Some(us) = SHUTDOWN.deadline_us() {
        let freq = TIMER_FREQ.load(Ordering::Relaxed);
        d = d.min(micros_to_ticks(us, freq));
    }
    // SAFETY: programs CNTP_CVAL_EL0 then enables the timer with the interrupt unmasked.
    unsafe {
        asm!("msr cntp_cval_el0, {d}", "msr cntp_ctl_el0, {en}", "isb",
             d = in(reg) d, en = in(reg) 1u64, options(nomem, nostack));
    }
}
/// Stops the EL1 physical timer.
pub fn disarm_timer() {
    // SAFETY: disabling the timer has no memory effects.
    unsafe { asm!("msr cntp_ctl_el0, xzr", "isb", options(nomem, nostack)) };
}
// ---- Shutdown -----------------------------------------------------------
/// Calls PSCI `SYSTEM_OFF`. Halts if the call returns or no conduit is known.
pub fn system_off() -> ! {
    if let Some(c) = state().and_then(|s| s.conduit) {
        crate::kprintln!("shutdown: powering off");
        // SAFETY: SYSTEM_OFF takes no arguments; the conduit came from the FADT.
        let _ = unsafe { psci::call(c, psci::SYSTEM_OFF, 0, 0, 0) };
    }
    halt()
}
/// Powers off if a shutdown was requested and connections drained or the grace
/// period ended. Call from the park loop and timer wakeups.
pub fn poll_shutdown() {
    if SHUTDOWN.poll(now_micros()) == Action::PowerOff {
        system_off();
    }
}
/// Idles the calling core with interrupts enabled, handling the power button.
pub fn park() -> ! {
    enable_irqs();
    loop {
        poll_shutdown();
        // SAFETY: `wfi` waits for an interrupt.
        unsafe { asm!("wfi", options(nomem, nostack)) };
    }
}
// ---- Interrupt dispatch -------------------------------------------------
fn acknowledge() -> u32 {
    let v: u64;
    // SAFETY: ICC_IAR1_EL1 (S3_0_C12_C12_0) acknowledges the highest priority interrupt.
    unsafe { asm!("mrs {}, S3_0_C12_C12_0", out(reg) v, options(nomem, nostack)) };
    (v & 0xFF_FFFF) as u32
}
fn end_of_interrupt(intid: u32) {
    // SAFETY: ICC_EOIR1_EL1 (S3_0_C12_C12_1) completes the interrupt just acknowledged.
    unsafe { asm!("msr S3_0_C12_C12_1, {}", in(reg) u64::from(intid), options(nomem, nostack)) };
}
/// Per-core "inside `irq_entry`" flags, read by [`crate::irq::in_irq`] for the heap's
/// IRQ-rule check. Only the owning core writes its slot.
#[cfg(feature = "heap-checks")]
pub(crate) static IN_IRQ: [AtomicBool; crate::percpu::MAX_CORES] =
    [const { AtomicBool::new(false) }; crate::percpu::MAX_CORES];
/// Sets the calling core's [`IN_IRQ`] flag until dropped.
#[cfg(feature = "heap-checks")]
struct IrqFlag(usize);
#[cfg(feature = "heap-checks")]
impl IrqFlag {
    fn set() -> Self {
        let core = crate::arch::current_core();
        IN_IRQ[core].store(true, Ordering::Relaxed);
        Self(core)
    }
}
#[cfg(feature = "heap-checks")]
impl Drop for IrqFlag {
    fn drop(&mut self) {
        IN_IRQ[self.0].store(false, Ordering::Relaxed);
    }
}
/// Called from the IRQ vector with caller-saved state already saved.
#[unsafe(no_mangle)]
extern "C" fn irq_entry() {
    #[cfg(feature = "heap-checks")]
    let _in_irq = IrqFlag::set();
    loop {
        let id = acknowledge();
        let ged = state().and_then(|s| s.acpi.ged);
        let kind = gic::classify_intid(id, ged.map_or(u32::MAX, |g| g.gsiv));
        if kind == gic::IntKind::Spurious {
            return;
        }
        if kind == gic::IntKind::Timer {
            // Mask the level-triggered timer output; the executor re-arms it.
            disarm_timer();
            crate::irq::note_wake(crate::arch::current_core());
            poll_shutdown();
        } else if kind == gic::IntKind::Lpi {
            // Count and flag the wake before the interrupt is ended.
            crate::irq::on_lpi(id);
        } else if kind == gic::IntKind::Ged {
            if SHUTDOWN.request(now_micros()) {
                crate::kprintln!("power button: draining, grace {} s", crate::shutdown::GRACE_MICROS / 1_000_000);
            }
            // Wake at the end of the grace period even if nothing else is armed.
            arm_timer(u64::MAX);
            poll_shutdown();
        }
        end_of_interrupt(id);
    }
}
