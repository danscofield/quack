//! Interrupt glue for ENA queue vectors: the `GICv3` ITS on real hardware, LPI tables, per-core
//! attach with a self-test, and the LPI and wake-flag entry points. Bare-metal target only.
//!
//! Bring-up runs in two steps (see `.kiro/specs/ena-interrupts/design.md`):
//!
//! 1. [`prepare`] (boot core, before any secondary core): ITS discovery, IORT `DeviceID`,
//!    ITS tables and command queue, the LPI configuration table, the boot core's
//!    redistributor, and `MAPD`. It returns the [`Probe`] and the `GITS_TRANSLATER` address.
//!    The caller routes the device vectors, then reports the outcome with [`finish`].
//! 2. [`attach_core`] (each core that owns a queue pair, IRQs masked): redistributor tables,
//!    `EnableLPIs`, `MAPC`, `MAPTI`, the LPI configuration byte, `INV`, and a self-test with
//!    `INT` acknowledged through `ICC_IAR1_EL1`.
//!
//! The probe lines printed here answer the open questions of the design: Q1 (MADT ITS
//! entries, `GITS_TYPER`, `GICD_TYPER`), Q2 (IORT mappings), Q4 (`EnableLPIs` state) and Q5
//! (shareability read back from the base registers).
//!
//! [`on_lpi`], [`note_wake`], [`take_wake`] and [`clear_wake`] are the only functions the
//! interrupt vector and the park hook use at run time. They touch atomics only.
use crate::acpi::ItsInfo;
use crate::arch::current_core;
use crate::executor::IDLE;
use crate::gic;
use crate::irqmode::{FallbackReason, IortResult, IrqMode, Policy, Probe, select_mode};
use crate::its::{
    self, Cacheability, DmaRegion, GITS_BASER0, GITS_BASER_COUNT, GITS_CBASER, GITS_TRANSLATER, GitsTyper,
    ITS_FRAME_SIZE, ItsDriver, ItsError, ItsHw, LPI_CONFIG_BYTES, LPI_CONFIG_ENABLE, LPI_ID_BITS,
    LPI_PENDING_BYTES, event_for_pair, lpi_for_core, rdbase_field,
};
use crate::mm::{HEAP, map_device};
use crate::pci::PciDevice;
use crate::percpu::{MAX_CORES, PERCPU};
use crate::platform;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use quack_mem::DmaAllocator;

/// Self-test budget for the acknowledge of the raised LPI: 100 ms. Under a hypervisor the LPI
/// is injected into the vCPU, which can take longer than on bare hardware.
const SELFTEST_TIMEOUT_US: u64 = 100_000;
/// `GICR_PROPBASER.IDbits` to program, set by [`prepare`] from `GICD_TYPER`.
static PROP_ID_BITS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(LPI_ID_BITS);
/// Bound for `GICR_CTLR.RWP` waits: 100 ms.
const RWP_TIMEOUT_US: u64 = 100_000;
/// Shareability field of the base registers: bits 11:10.
const SHAREABILITY_SHIFT: u32 = 10;

// ---- Hardware access of the ITS driver ------------------------------------------------

/// [`ItsHw`] over the mapped ITS frame, the kernel DMA allocator, and the architectural timer.
#[derive(Clone, Copy, Debug)]
pub struct TargetItsHw {
    base: u64,
}

impl TargetItsHw {
    /// Maps the 128 KiB ITS frame at `base` as device memory.
    ///
    /// # Errors
    /// The mapping error of [`map_device`].
    pub fn map(base: u64) -> Result<Self, quack_mem::page_table::MapError> {
        map_device(base, ITS_FRAME_SIZE)?;
        Ok(Self { base })
    }
}

impl ItsHw for TargetItsHw {
    fn read32(&self, its_off: u64) -> u32 {
        // SAFETY: `map` mapped the whole frame as device memory; offsets are register offsets.
        unsafe { crate::mmio::read32(self.base + its_off) }
    }

    fn read64(&self, its_off: u64) -> u64 {
        // SAFETY: as for `read32`.
        unsafe { crate::mmio::read64(self.base + its_off) }
    }

    fn write32(&self, its_off: u64, v: u32) {
        // SAFETY: as for `read32`.
        unsafe { crate::mmio::write32(self.base + its_off, v) }
    }

    fn write64(&self, its_off: u64, v: u64) {
        // SAFETY: as for `read32`.
        unsafe { crate::mmio::write64(self.base + its_off, v) }
    }

    fn dma_alloc(&self, len: usize, align: usize) -> Option<DmaRegion> {
        let b = DmaAllocator::new(&HEAP).alloc(len, align)?;
        Some(DmaRegion { pa: b.phys, virt: b.virt.as_ptr().expose_provenance(), len: b.len })
    }

    fn clean(&self, addr: u64, len: usize) {
        dcache_clean(addr, len);
    }

    fn now_us(&self) -> u64 {
        platform::now_micros()
    }

    fn barrier(&self) {
        // SAFETY: barrier only.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }

    fn log_cmd(&self, cmd: &its::Cmd, words: [u64; 4]) {
        if cfg!(feature = "irq-selftest-advisory") {
            crate::kprintln!(
                "its: cmd {cmd:x?} = {:#018x} {:#018x} {:#018x} {:#018x}",
                words[0], words[1], words[2], words[3]
            );
        }
    }
}

/// Cleans the data cache to the point of coherency for `[addr, addr + len)`, then `dsb sy`.
fn dcache_clean(addr: u64, len: usize) {
    let ctr: u64;
    // SAFETY: reading CTR_EL0 has no side effects.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    let line = 4u64 << (ctr >> 16 & 0xf);
    let end = addr + len as u64;
    let mut a = addr & !(line - 1);
    while a < end {
        // SAFETY: cleaning by virtual address of memory this kernel owns (identity mapped).
        unsafe { asm!("dc cvac, {}", in(reg) a, options(nostack, preserves_flags)) };
        a += line;
    }
    // SAFETY: barrier only.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

fn dsb_sy() {
    // SAFETY: barrier only.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

// ---- Global state -----------------------------------------------------------------------

/// A spin lock. Every use is short and runs with IRQs masked (boot and attach), so a holder
/// is never interrupted by a task that wants the same lock.
struct Locked<T> {
    lock: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `with` gives out `&mut T` only while `lock` is held.
unsafe impl<T: Send> Sync for Locked<T> {}

impl<T> Locked<T> {
    const fn new(value: T) -> Self {
        Self { lock: AtomicBool::new(false), value: UnsafeCell::new(value) }
    }

    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        while self.lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        // SAFETY: the lock is held, so no other reference exists.
        let r = f(unsafe { &mut *self.value.get() });
        self.lock.store(false, Ordering::Release);
        r
    }
}

/// State shared by all cores, written by [`prepare`] and [`finish`] on the boot core.
struct Global {
    /// Stage results. Stages that did not run read as passed (see [`Probe`]).
    probe: Probe,
    its: Option<ItsDriver<TargetItsHw>>,
    /// `DeviceID` of the NIC function.
    device_id: u32,
    /// LPI configuration table shared by all redistributors.
    config: Option<DmaRegion>,
}

static GLOBAL: Locked<Global> = Locked::new(Global {
    probe: Probe {
        policy: Policy::Auto,
        nic_has_interrupts: true,
        its_in_madt: true,
        lpi_capable: true,
        lpis_firmware_enabled: false,
        iort: IortResult::Present(0),
        its_init_ok: true,
        msix_vectors: 0,
        pairs: 0,
        device_route_ok: true,
        attach_ok: true,
        selftest_ok: true,
    },
    its: None,
    device_id: 0,
    config: None,
});

/// True once a redistributor read back non-shareable base registers: LPI table writes then
/// need `dc cvac`.
static RD_NON_COHERENT: AtomicBool = AtomicBool::new(false);
/// Redistributors whose LPI tables this kernel programmed.
static RD_READY: [AtomicBool; MAX_CORES] = [const { AtomicBool::new(false) }; MAX_CORES];
/// LPIs acknowledged on a core that do not belong to it.
static UNEXPECTED: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];
/// Self-test duration of each core in microseconds (0 until it passed).
static SELFTEST_US: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];
/// Set when [`prepare`] mapped every collection and queue event (Linux order).
static PREMAPPED: AtomicBool = AtomicBool::new(false);
/// Timer interrupts taken per core (diagnostics: shows whether the GIC delivers anything).
static TIMER_IRQS: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

// ---- Results of prepare ---------------------------------------------------------------

/// Result of [`prepare`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Prepared {
    /// Stage results so far. `device_route_ok`, `attach_ok` and `selftest_ok` read as passed.
    pub probe: Probe,
    /// Physical address of `GITS_TRANSLATER`, set when every ITS stage up to `MAPD` passed.
    /// The caller routes the device vectors to it.
    pub translater_pa: Option<u64>,
}

impl Prepared {
    /// The mode `select_mode` reports for the stages so far.
    #[must_use]
    pub fn mode(&self) -> IrqMode {
        select_mode(&self.probe)
    }
}

// ---- Register helpers -----------------------------------------------------------------

fn r32(a: u64) -> u32 {
    // SAFETY: callers pass aligned addresses inside mapped GIC frames.
    unsafe { crate::mmio::read32(a) }
}

fn w32(a: u64, v: u32) {
    // SAFETY: as for `r32`.
    unsafe { crate::mmio::write32(a, v) }
}

fn r64(a: u64) -> u64 {
    // SAFETY: as for `r32`.
    unsafe { crate::mmio::read64(a) }
}

fn w64(a: u64, v: u64) {
    // SAFETY: as for `r32`.
    unsafe { crate::mmio::write64(a, v) }
}

/// Base of the redistributor frame of `core`.
fn redistributor(core: usize) -> Option<u64> {
    let madt = platform::acpi_info()?.madt.as_ref()?;
    let mut mpidr = PERCPU[core].mpidr;
    if mpidr == 0 && core != 0 {
        // The core has not started yet: use the executor's MADT order to find its MPIDR.
        let mut out = [(0usize, 0u64); MAX_CORES];
        let n = crate::executor::secondary_targets(madt.cores(), PERCPU[0].mpidr, &mut out);
        mpidr = out[..n].iter().find(|(c, _)| *c == core)?.1;
    }
    madt.gicr_ranges().iter().find_map(|r| gic::find_redistributor(r.base, r.len, mpidr, r64))
}

/// `ICC_IAR1_EL1`.
fn acknowledge() -> u32 {
    let v: u64;
    // SAFETY: ICC_IAR1_EL1 (S3_0_C12_C12_0) acknowledges the highest priority interrupt.
    unsafe { asm!("mrs {}, S3_0_C12_C12_0", out(reg) v, options(nomem, nostack)) };
    (v & 0xFF_FFFF) as u32
}

/// `ICC_EOIR1_EL1`.
fn end_of_interrupt(intid: u32) {
    // SAFETY: ICC_EOIR1_EL1 (S3_0_C12_C12_1) completes the interrupt just acknowledged.
    unsafe { asm!("msr S3_0_C12_C12_1, {}", in(reg) u64::from(intid), options(nomem, nostack)) };
}

fn shareable(reg: u64) -> bool {
    reg >> SHAREABILITY_SHIFT & 3 != 0
}

/// Smallest `n >= 1` with `2^n >= events`.
fn event_bits_for(events: usize) -> u8 {
    let bits = usize::BITS - events.saturating_sub(1).leading_zeros();
    bits.max(1) as u8
}

// ---- Redistributor setup ----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RdError {
    NoRedistributor,
    PreEnabled,
    NoPhysicalLpis,
    Alloc,
    Timeout,
}

/// Programs `GICR_PROPBASER` and `GICR_PENDBASER` of `core`'s redistributor and sets
/// `EnableLPIs`. Returns the redistributor base. A core that was set up before returns at once.
fn setup_redistributor(core: usize, config: DmaRegion) -> Result<u64, RdError> {
    let rd = redistributor(core).ok_or(RdError::NoRedistributor)?;
    if RD_READY[core].load(Ordering::Acquire) {
        return Ok(rd);
    }
    let ctlr = r32(rd + gic::GICR_CTLR);
    if ctlr & gic::GICR_CTLR_ENABLE_LPIS != 0 {
        return Err(RdError::PreEnabled);
    }
    if r64(rd + gic::GICR_TYPER) & gic::GICR_TYPER_PLPIS == 0 {
        return Err(RdError::NoPhysicalLpis);
    }
    let pend = DmaAllocator::new(&HEAP).alloc(LPI_PENDING_BYTES, LPI_PENDING_BYTES).ok_or(RdError::Alloc)?;
    // PTZ stays clear, as in Linux: the table is zeroed by the allocator, and Linux never sets it.
    let program = |cache| {
        w64(rd + gic::GICR_PROPBASER, its::encode_propbaser(config.pa, PROP_ID_BITS.load(Ordering::Relaxed), cache));
        w64(rd + gic::GICR_PENDBASER, its::encode_pendbaser(pend.phys, cache, false));
    };
    program(Cacheability::WbIs);
    let prop = r64(rd + gic::GICR_PROPBASER);
    let pendb = r64(rd + gic::GICR_PENDBASER);
    if !shareable(prop) || !shareable(pendb) {
        // Not coherent with the CPU caches: use non-cacheable accesses and clean what we wrote.
        program(Cacheability::NonCacheable);
        if !RD_NON_COHERENT.swap(true, Ordering::AcqRel) {
            dcache_clean(config.pa, config.len);
        }
    }
    if RD_NON_COHERENT.load(Ordering::Acquire) {
        dcache_clean(pend.phys, pend.len);
    }
    dsb_sy();
    w32(rd + gic::GICR_CTLR, gic::GICR_CTLR_ENABLE_LPIS);
    let start = platform::now_micros();
    while r32(rd + gic::GICR_CTLR) & gic::GICR_CTLR_RWP != 0 {
        if platform::now_micros().saturating_sub(start) >= RWP_TIMEOUT_US {
            return Err(RdError::Timeout);
        }
        core::hint::spin_loop();
    }
    RD_READY[core].store(true, Ordering::Release);
    if core == 0 {
        crate::kprintln!(
            "irq: core 0 gicr {rd:#x} ctlr before {ctlr:#x} propbaser {:#x} pendbaser {:#x} (shareability prop {} pend {})",
            r64(rd + gic::GICR_PROPBASER),
            r64(rd + gic::GICR_PENDBASER),
            r64(rd + gic::GICR_PROPBASER) >> SHAREABILITY_SHIFT & 3,
            r64(rd + gic::GICR_PENDBASER) >> SHAREABILITY_SHIFT & 3,
        );
    }
    Ok(rd)
}

/// The `RDbase` field for commands that target `core`'s redistributor.
fn rdbase_of(its: GitsTyper, rd: u64) -> u64 {
    rdbase_field(its.pta, rd, u32::from(gic::gicr_processor_number(r64(rd + gic::GICR_TYPER))))
}

// ---- Stage 1 to 4 ---------------------------------------------------------------------

/// Runs the global ITS stages (stages 1 to 4 of the design) for the NIC function `pci`.
///
/// `pairs` is the number of queue pairs (zero for a device without interrupts),
/// `msix_vectors` the size of its MSI-X table, and `nic_has_interrupts` whether the NIC can
/// route interrupts at all. Prints the probe lines for open questions Q1, Q2, Q4 and Q5.
///
/// Call once on the boot core after `platform::init` and before any secondary core runs.
/// On a failed stage the probe names it and `translater_pa` is `None`. Always follow with
/// [`finish`].
#[must_use]
pub fn prepare(pci: &PciDevice, pairs: usize, msix_vectors: u16, nic_has_interrupts: bool, policy: Policy) -> Prepared {
    let mut p = Probe {
        policy,
        nic_has_interrupts,
        its_in_madt: true,
        lpi_capable: true,
        lpis_firmware_enabled: false,
        iort: IortResult::Present(0),
        its_init_ok: true,
        msix_vectors,
        pairs: pairs.min(usize::from(u16::MAX)) as u16,
        device_route_ok: true,
        attach_ok: true,
        selftest_ok: true,
    };
    let translater = prepare_stages(pci, pairs, &mut p);
    GLOBAL.with(|g| g.probe = p);
    Prepared { probe: p, translater_pa: translater }
}

fn prepare_stages(pci: &PciDevice, pairs: usize, p: &mut Probe) -> Option<u64> {
    if p.policy == Policy::Off {
        return None;
    }
    let acpi = platform::acpi_info()?;

    // Stage 1: ITS in the MADT, LPI support, and the redistributor state (Q1, Q4).
    let its_list = acpi.madt.as_ref().map_or(&[][..], |m| m.its_list());
    if its_list.is_empty() {
        crate::kprintln!("irq: madt lists no ITS");
        p.its_in_madt = false;
        return None;
    }
    for i in its_list {
        crate::kprintln!("irq: madt its id {} base {:#x}", i.id, i.base);
    }
    let gicd = acpi.madt.as_ref().map_or(0, |m| m.gicd);
    let gicd_typer = r32(gicd + gic::GICD_TYPER);
    crate::kprintln!(
        "irq: gicd typer {gicd_typer:#010x} lpis {} idbits {}",
        gicd_typer & gic::GICD_TYPER_LPIS != 0,
        gic::gicd_id_bits(gicd_typer)
    );
    // LPIs need at least 14 INTID bits. Like Linux, program `GICR_PROPBASER.IDbits` from
    // `GICD_TYPER.IDbits`, capped at what the configuration table covers.
    if gicd_typer & gic::GICD_TYPER_LPIS == 0 || gic::gicd_id_bits(gicd_typer) < 14 {
        p.lpi_capable = false;
        return None;
    }
    PROP_ID_BITS.store(gic::gicd_id_bits(gicd_typer).min(LPI_ID_BITS), Ordering::Relaxed);
    let Some(rd0) = redistributor(0) else {
        p.lpi_capable = false;
        return None;
    };
    let gicr_typer = r64(rd0 + gic::GICR_TYPER);
    let gicr_ctlr = r32(rd0 + gic::GICR_CTLR);
    crate::kprintln!(
        "irq: core 0 gicr typer {gicr_typer:#018x} plpis {} ctlr {gicr_ctlr:#x} enable_lpis {}",
        gicr_typer & gic::GICR_TYPER_PLPIS != 0,
        gicr_ctlr & gic::GICR_CTLR_ENABLE_LPIS != 0
    );
    if gicr_typer & gic::GICR_TYPER_PLPIS == 0 {
        p.lpi_capable = false;
        return None;
    }
    if gicr_ctlr & gic::GICR_CTLR_ENABLE_LPIS != 0 {
        p.lpis_firmware_enabled = true;
        return None;
    }

    // Stage 2: the IORT maps the NIC's requester id to an ITS and a DeviceID (Q2).
    let Some(iort) = acpi.iort.as_ref() else {
        match acpi.iort_error {
            Some(e) => crate::kprintln!("irq: no usable IORT (rejected: {e:?})"),
            None => crate::kprintln!("irq: no usable IORT (table absent)"),
        }
        p.iort = IortResult::Absent;
        return None;
    };
    for m in iort.maps() {
        crate::kprintln!(
            "irq: iort segment {} rid {:#x}+{} -> its {} device {:#x}",
            m.segment,
            m.input_base,
            u64::from(m.count) + 1,
            m.its_id,
            m.output_base
        );
    }
    let segment = acpi
        .ecam_regions()
        .iter()
        .find(|w| (w.start_bus..=w.end_bus).contains(&pci.bus))
        .map_or(0, |w| u32::from(w.segment));
    let rid = u32::from(pci.bus) << 8 | u32::from(pci.dev) << 3 | u32::from(pci.func);
    let mapped = iort.device_id(segment, rid).and_then(|(its_id, dev)| {
        its_list.iter().find(|i| i.id == its_id).map(|i: &ItsInfo| (*i, dev))
    });
    let Some((its_info, device_id)) = mapped else {
        crate::kprintln!("irq: iort has no mapping for segment {segment} rid {rid:#x} to a listed ITS");
        p.iort = IortResult::Unmapped;
        return None;
    };
    p.iort = IortResult::Present(device_id);
    crate::kprintln!("irq: nic rid {rid:#x} segment {segment} -> its {} device id {device_id:#x}", its_info.id);

    bring_up_its(its_info, device_id, pairs, p)
}

/// Stages 3 and 4: ITS tables and queue, the LPI configuration table, the boot core's
/// redistributor, the MSI-X vector count, and `MAPD`. Returns the `GITS_TRANSLATER` address.
fn bring_up_its(its_info: ItsInfo, device_id: u32, pairs: usize, p: &mut Probe) -> Option<u64> {
    // Stage 3.
    let init = TargetItsHw::map(its_info.base)
        .map_err(|_| ItsError::AllocFailed)
        .and_then(|hw| {
            crate::kprintln!("irq: its {} typer {:#018x}", its_info.id, hw.read64(its::GITS_TYPER));
            ItsDriver::init(hw, device_id)
        });
    let mut its = match init {
        Ok(its) => its,
        Err(e) => {
            crate::kprintln!("irq: its init failed: {e:?}");
            p.its_init_ok = false;
            return None;
        }
    };
    let t = its.typer();
    crate::kprintln!(
        "irq: its {} physical {} itt {} B event bits {} device bits {} pta {} collection bits {} coherent {}",
        its_info.id,
        t.physical,
        t.itt_entry_size,
        t.event_id_bits,
        t.device_id_bits,
        t.pta,
        t.collection_id_bits,
        its.coherent()
    );
    let hw = *its.hw();
    for n in 0..GITS_BASER_COUNT as u64 {
        let b = hw.read64(GITS_BASER0 + 8 * n);
        if b >> 56 & 7 != 0 {
            crate::kprintln!("irq: its baser{n} {b:#018x} (shareability {})", b >> SHAREABILITY_SHIFT & 3);
        }
    }
    crate::kprintln!("irq: its cbaser {:#018x} (queue allocated at {:#x})", hw.read64(GITS_CBASER), its.queue_pa());
    let Some(config) = hw.dma_alloc(LPI_CONFIG_BYTES, its::LPI_CONFIG_ALIGN) else {
        crate::kprintln!("irq: cannot allocate the LPI configuration table");
        p.its_init_ok = false;
        return None;
    };
    if cfg!(feature = "irq-selftest-advisory") {
        crate::kprintln!("irq: debug: forcing cache maintenance for the ITS and LPI tables");
        its.force_cache_maintenance();
    }
    if !its.coherent() {
        RD_NON_COHERENT.store(true, Ordering::Release);
        dcache_clean(config.pa, config.len);
    }
    let rd = match setup_redistributor(0, config) {
        Ok(rd) => rd,
        Err(e) => {
            crate::kprintln!("irq: core 0 redistributor setup failed: {e:?}");
            p.its_init_ok = false;
            return None;
        }
    };

    // Stage 4: enough MSI-X vectors, then MAPD with an ITT that holds `pairs + 1` events.
    if u32::from(p.msix_vectors) < u32::from(p.pairs) + 1 {
        crate::kprintln!("irq: nic has {} MSI-X vector(s), needs {}", p.msix_vectors, u32::from(p.pairs) + 1);
        GLOBAL.with(|g| {
            g.its = Some(its);
            g.config = Some(config);
            g.device_id = device_id;
        });
        return None;
    }
    // Queue events 1..=pairs plus one self-test event per queue core (see `its::selftest_event`).
    let events = 2 * pairs.max(1) + 1;
    let _ = rd;
    if map_all_early(&mut its, t, config, device_id, pairs, events).is_none() {
        p.its_init_ok = false;
        return None;
    }
    let translater = its_info.base + GITS_TRANSLATER;
    crate::kprintln!(
        "irq: its {} ready, {} pair(s), {} vector(s), translater {translater:#x}, lpi {}..{}",
        its_info.id,
        pairs,
        p.msix_vectors,
        lpi_for_core(0),
        lpi_for_core(pairs.saturating_sub(1))
    );
    GLOBAL.with(|g| {
        g.its = Some(its);
        g.config = Some(config);
        g.device_id = device_id;
    });
    Some(translater)
}

/// Maps, in Linux's order, every queue core's redistributor and collection, then the device
/// (`MAPD`), then each queue event (`MAPTI`, configuration byte, `INV`). Sets [`PREMAPPED`].
/// Prints the failing step and returns `None` on error.
fn map_all_early(
    its: &mut ItsDriver<TargetItsHw>,
    t: GitsTyper,
    config: DmaRegion,
    device_id: u32,
    pairs: usize,
    events: usize,
) -> Option<()> {
    for core in 0..pairs {
        let rdc = setup_redistributor(core, config)
            .map_err(|e| crate::kprintln!("irq: core {core} early redistributor setup failed: {e:?}"))
            .ok()?;
        its.map_collection(core as u16, rdbase_of(t, rdc))
            .map_err(|e| crate::kprintln!("irq: core {core} early MAPC failed: {e:?}"))
            .ok()?;
    }
    its.map_device(device_id, event_bits_for(events))
        .map_err(|e| crate::kprintln!("irq: its MAPD failed: {e:?}"))
        .ok()?;
    for core in 0..pairs {
        let (lpi, event) = (lpi_for_core(core), event_for_pair(core));
        let rdbase = redistributor(core).map_or(0, |r| rdbase_of(t, r));
        its.map_event(device_id, event, lpi, core as u16)
            .and_then(|()| {
                enable_lpi(config, lpi);
                its.invalidate(device_id, event, rdbase)
            })
            .map_err(|e| crate::kprintln!("irq: early MAPTI of event {event} failed: {e:?}"))
            .ok()?;
    }
    PREMAPPED.store(true, Ordering::Release);
    Some(())
}

/// Records whether the device vectors were routed (`route_ok`) and prints the mode line
/// (`irq: mode ...`). Pass `true` when no routing was attempted (a NIC without interrupts or a
/// failed [`prepare`], whose earlier failure takes precedence). Returns the global mode before
/// the per-core attach.
pub fn finish(route_ok: bool) -> IrqMode {
    let probe = GLOBAL.with(|g| {
        g.probe.device_route_ok = route_ok;
        g.probe
    });
    let mode = select_mode(&probe);
    crate::kprintln!("irq: mode {mode}");
    mode
}

// ---- Per-core attach ----------------------------------------------------------------------

/// Snapshot of the global state for [`attach_core`].
struct Snapshot {
    probe: Probe,
    config: Option<DmaRegion>,
    device_id: u32,
    typer: Option<GitsTyper>,
}

fn snapshot() -> Snapshot {
    GLOBAL.with(|g| Snapshot {
        probe: g.probe,
        config: g.config,
        device_id: g.device_id,
        typer: g.its.as_ref().map(ItsDriver::typer),
    })
}

/// Runs `f` on the ITS driver under the lock.
fn with_its<R>(f: impl FnOnce(&mut ItsDriver<TargetItsHw>) -> Result<R, ItsError>) -> Result<R, ItsError> {
    GLOBAL.with(|g| g.its.as_mut().map_or(Err(ItsError::NoDeviceTable), f))
}

/// Writes the LPI configuration byte of `lpi` and makes it visible to the ITS.
fn enable_lpi(config: DmaRegion, lpi: u32) {
    let idx = (lpi - its::LPI_BASE) as usize;
    debug_assert!(idx < config.len);
    // SAFETY: `idx` is inside the configuration table this module allocated.
    unsafe { ((config.virt + idx) as *mut u8).write_volatile(LPI_CONFIG_ENABLE) };
    if RD_NON_COHERENT.load(Ordering::Acquire) {
        dcache_clean(config.pa + idx as u64, 1);
    }
    dsb_sy();
}

/// Why a self-test failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SelfTestError {
    Command(ItsError),
    WrongIntid(u32),
    Timeout,
}

/// Maps the core's own self-test event ([`its::selftest_event`]) to its self-test LPI ([`its::selftest_lpi_for_core`]), raises it with `INT`, acknowledges it through
/// `ICC_IAR1_EL1` within 100 ms, ends it, and removes the mapping. Returns the time from `INT`
/// to the acknowledge in microseconds.
fn self_test(core: usize, pairs: usize, device_id: u32, rdbase: u64, rd: u64, config: DmaRegion) -> Result<u64, SelfTestError> {
    // A separate LPI: mapping event 0 to the queue LPI and then discarding it could disturb the
    // queue's own mapping.
    let lpi = its::selftest_lpi_for_core(core);
    enable_lpi(config, lpi);
    let icid = core as u16;
    let event = its::selftest_event(pairs, core);
    let cmd = SelfTestError::Command;
    with_its(|its| {
        its.map_event(device_id, event, lpi, icid)?;
        its.invalidate(device_id, event, rdbase)
    })
    .map_err(cmd)?;
    let start = platform::now_micros();
    let raised = with_its(|its| its.raise(device_id, event, rdbase));
    let mut outcome = raised.map_err(cmd).and_then(|()| loop {
        let id = acknowledge();
        if id == lpi {
            end_of_interrupt(id);
            break Ok(platform::now_micros().saturating_sub(start));
        }
        if id < gic::SPURIOUS {
            end_of_interrupt(id);
            break Err(SelfTestError::WrongIntid(id));
        }
        if platform::now_micros().saturating_sub(start) >= SELFTEST_TIMEOUT_US {
            dump_selftest_state(core, lpi, rd, config);
            break Err(SelfTestError::Timeout);
        }
        core::hint::spin_loop();
    });
    // Remove the test mapping whatever happened. A failed DISCARD only matters on success.
    let discarded = with_its(|its| its.discard(device_id, event, rdbase));
    if outcome.is_ok() {
        if let Err(e) = discarded {
            outcome = Err(cmd(e));
        }
    }
    outcome
}

/// Debug-only: raises SGI 1 on `core` itself through `ICC_SGI1R_EL1` and polls `ICC_IAR1_EL1`
/// for up to 10 ms, then prints the CPU interface state. Shows whether the GIC delivers any
/// interrupt to this vCPU through the acknowledge path the LPI self-test uses.
fn sgi_test(core: usize, rd: u64) {
    const SGI: u32 = 1;
    let sgi = rd + gic::GICR_SGI_FRAME;
    w32(sgi + gic::GICR_IGROUPR0, r32(sgi + gic::GICR_IGROUPR0) | 1 << SGI);
    w32(sgi + gic::ipriorityr(0), 0x8080_8080);
    w32(sgi + gic::GICR_ISENABLER0, 1 << SGI);
    dsb_sy();
    let mpidr = PERCPU[core].mpidr;
    let aff0 = mpidr & 0xff;
    let val = (mpidr >> 32 & 0xff) << 48
        | (aff0 >> 4) << 44
        | (mpidr >> 16 & 0xff) << 32
        | u64::from(SGI) << 24
        | (mpidr >> 8 & 0xff) << 16
        | 1 << (aff0 & 0xf);
    let start = platform::now_micros();
    // SAFETY: ICC_SGI1R_EL1 (S3_0_C12_C11_5) generates a group 1 SGI to the listed core.
    unsafe { asm!("msr S3_0_C12_C11_5, {}", "isb", in(reg) val, options(nostack)) };
    let got = loop {
        let id = acknowledge();
        if id < gic::SPURIOUS {
            end_of_interrupt(id);
            break Some((id, platform::now_micros().saturating_sub(start)));
        }
        if platform::now_micros().saturating_sub(start) >= 10_000 {
            break None;
        }
        core::hint::spin_loop();
    };
    let (igrpen1, pmr, rpr, ctlr, ap1r0, sre): (u64, u64, u64, u64, u64, u64);
    // SAFETY: reads of ICC_IGRPEN1_EL1, ICC_PMR_EL1, ICC_RPR_EL1, ICC_CTLR_EL1, ICC_AP1R0_EL1, ICC_SRE_EL1.
    unsafe {
        asm!("mrs {}, S3_0_C12_C12_7", out(reg) igrpen1, options(nomem, nostack));
        asm!("mrs {}, S3_0_C4_C6_0", out(reg) pmr, options(nomem, nostack));
        asm!("mrs {}, S3_0_C12_C11_3", out(reg) rpr, options(nomem, nostack));
        asm!("mrs {}, S3_0_C12_C12_4", out(reg) ctlr, options(nomem, nostack));
        asm!("mrs {}, S3_0_C12_C9_0", out(reg) ap1r0, options(nomem, nostack));
        asm!("mrs {}, S3_0_C12_C12_5", out(reg) sre, options(nomem, nostack));
    }
    let gicd = platform::acpi_info().and_then(|a| a.madt.as_ref()).map_or(0, |m| m.gicd);
    crate::kprintln!(
        "irq: sgi test core {core} mpidr {mpidr:#x} sgi1r {val:#x}: {got:?}; icc igrpen1 {igrpen1:#x} pmr {pmr:#x} rpr {rpr:#x} ctlr {ctlr:#x} ap1r0 {ap1r0:#x} sre {sre:#x}; gicd ctlr {:#x}; timer irqs so far {}",
        if gicd == 0 { 0 } else { r32(gicd + gic::GICD_CTLR) },
        TIMER_IRQS[core].load(Ordering::Relaxed),
    );
}

/// Prints the GIC, ITS, and CPU interface state after a self-test timeout.
fn dump_selftest_state(core: usize, lpi: u32, rd: u64, config: DmaRegion) {
    let (hppir, isr): (u64, u64);
    // SAFETY: ICC_HPPIR1_EL1 (S3_0_C12_C12_2) and ISR_EL1 are read-only status registers.
    unsafe {
        asm!("mrs {}, S3_0_C12_C12_2", out(reg) hppir, options(nomem, nostack));
        asm!("mrs {}, isr_el1", out(reg) isr, options(nomem, nostack));
    }
    let its = with_its(|its| {
        let hw = its.hw();
        Ok((hw.read32(its::GITS_CTLR), hw.read64(its::GITS_CREADR), hw.read64(its::GITS_CWRITER)))
    });
    let idx = (lpi - its::LPI_BASE) as usize;
    // SAFETY: `idx` is inside the configuration table this module allocated.
    let cfg = unsafe { ((config.virt + idx) as *const u8).read_volatile() };
    crate::kprintln!(
        "its: self-test diag core {core} lpi {lpi}: gicr ctlr {:#x} propbaser {:#x} pendbaser {:#x}, its {its:x?}, hppir1 {hppir:#x} isr {isr:#x}, config byte {cfg:#x} at {:#x}",
        r32(rd + gic::GICR_CTLR),
        r64(rd + gic::GICR_PROPBASER),
        r64(rd + gic::GICR_PENDBASER),
        config.pa + idx as u64,
    );
}

/// Attaches `core`: redistributor tables, `EnableLPIs`, `MAPC`, `MAPTI` of the core's event,
/// the LPI configuration byte, `INV`, and the self-test. Returns the mode of the core and
/// prints the console line of requirement 12.2.
///
/// A failure places only this core in poll mode (`AttachFailed`, `SelfTestFailed`, or
/// `LpisPreEnabled`). Cores whose global stages failed return that reason without touching
/// the hardware. A NIC without interrupts still runs the self-test and ends in
/// `Poll(NicHasNoInterrupts)`.
///
/// Call on `core` with IRQs masked, after [`prepare`] and [`finish`], once the core's GIC
/// CPU interface is on, and before the core executes its first idle turn.
pub fn attach_core(core: usize) -> IrqMode {
    let mode = attach_inner(core);
    match mode {
        IrqMode::Interrupt => crate::kprintln!(
            "irq: core {core} interrupt (lpi {}, event {}, self-test {} us)",
            lpi_for_core(core),
            event_for_pair(core),
            SELFTEST_US[core].load(Ordering::Relaxed)
        ),
        IrqMode::Poll(r) => crate::kprintln!("irq: core {core} poll ({r})"),
    }
    mode
}

fn attach_inner(core: usize) -> IrqMode {
    use FallbackReason::{AttachFailed, LpisPreEnabled, NicHasNoInterrupts, NoIts, SelfTestFailed};
    let snap = snapshot();
    let ok = Probe { attach_ok: true, selftest_ok: true, ..snap.probe };
    match select_mode(&ok) {
        IrqMode::Poll(r) if r != NicHasNoInterrupts => return IrqMode::Poll(r),
        _ => {}
    }
    let (Some(config), Some(typer)) = (snap.config, snap.typer) else {
        return IrqMode::Poll(NoIts);
    };
    let poll = |r| IrqMode::Poll(r);

    let rd = match setup_redistributor(core, config) {
        Ok(rd) => rd,
        Err(RdError::PreEnabled) => {
            crate::kprintln!("irq: core {core} redistributor already has LPIs enabled");
            return poll(LpisPreEnabled);
        }
        Err(e) => {
            crate::kprintln!("irq: core {core} redistributor setup failed: {e:?}");
            return poll(AttachFailed);
        }
    };
    let rdbase = rdbase_of(typer, rd);
    let (lpi, event, icid) = (lpi_for_core(core), event_for_pair(core), core as u16);
    let dev = snap.device_id;
    let attached = if PREMAPPED.load(Ordering::Acquire) {
        Ok(())
    } else {
        with_its(|its| {
            its.map_collection(icid, rdbase)?;
            its.map_event(dev, event, lpi, icid)
        })
        .and_then(|()| {
            enable_lpi(config, lpi);
            with_its(|its| its.invalidate(dev, event, rdbase))
        })
    };
    if let Err(e) = attached {
        crate::kprintln!("irq: core {core} attach failed: {e:?}");
        return poll(AttachFailed);
    }
    if cfg!(feature = "irq-selftest-advisory") {
        sgi_test(core, rd);
    }
    if cfg!(feature = "irq-selftest-skip") {
        crate::kprintln!("its: self-test skipped (core {core})");
        return select_mode(&ok);
    }
    match self_test(core, usize::from(snap.probe.pairs), dev, rdbase, rd, config) {
        Ok(us) => {
            SELFTEST_US[core].store(us, Ordering::Relaxed);
            crate::kprintln!("its: self-test ok (core {core}, test lpi {}, {us} us)", its::selftest_lpi_for_core(core));
        }
        Err(e) if cfg!(feature = "irq-selftest-advisory") => {
            crate::kprintln!("its: self-test failed (core {core}, test lpi {}): {e:?}; advisory, staying in interrupt mode", its::selftest_lpi_for_core(core));
        }
        Err(e) => {
            crate::kprintln!("its: self-test failed (core {core}, test lpi {}): {e:?}", its::selftest_lpi_for_core(core));
            return poll(SelfTestFailed);
        }
    }
    select_mode(&ok)
}

/// Prints the console line of requirement 12.2 for a core that fell back at run time.
pub fn log_demotion(core: usize, mode: IrqMode) {
    crate::kprintln!("irq: core {core} {mode} (timer irqs taken {})", TIMER_IRQS[core].load(Ordering::Relaxed));
}

// ---- Run time ---------------------------------------------------------------------------

/// Handles the acknowledged LPI `id` on the current core. Ends no interrupt; the caller does.
///
/// The core's own LPI counts an interrupt, clears `armed` and sets the wake flag. Any other
/// LPI counts as unexpected and leaves the wake flag alone.
pub fn on_lpi(id: u32) {
    let core = current_core();
    if id == lpi_for_core(core) {
        IDLE[core].on_lpi();
    } else {
        UNEXPECTED[core].fetch_add(1, Ordering::Relaxed);
    }
}

/// Sets `core`'s wake flag (timer interrupt).
pub fn note_wake(core: usize) {
    TIMER_IRQS[core].fetch_add(1, Ordering::Relaxed);
    IDLE[core].on_timer();
}

/// Tests and clears `core`'s wake flag.
pub fn take_wake(core: usize) -> bool {
    IDLE[core].take_wake()
}

/// Clears `core`'s wake flag. Call before the poll of an idle turn.
pub fn clear_wake(core: usize) {
    IDLE[core].clear_wake();
}

/// LPIs taken by `core`.
#[must_use]
pub fn interrupts(core: usize) -> u64 {
    IDLE[core].counters().irq_wakes
}

/// LPIs acknowledged on `core` that belong to another core.
#[must_use]
pub fn unexpected(core: usize) -> u64 {
    UNEXPECTED[core].load(Ordering::Relaxed)
}

/// Self-test duration of `core` in microseconds (0 when it did not pass).
#[must_use]
pub fn selftest_us(core: usize) -> u64 {
    SELFTEST_US[core].load(Ordering::Relaxed)
}
/// True while the calling core runs `irq_entry`. The heap reads it only with `heap-checks`.
pub(crate) fn in_irq() -> bool {
    #[cfg(feature = "heap-checks")]
    {
        platform::IN_IRQ[current_core()].load(Ordering::Relaxed)
    }
    #[cfg(not(feature = "heap-checks"))]
    {
        false
    }
}
