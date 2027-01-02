//! MMU setup, global allocator, and out-of-memory handling. Bare-metal target only.
//!
//! RAM is identity mapped (virt == phys). Kernel `.text` is `r-x`, `.rodata`
//! is `r--`, and `.data`, `.bss`, stacks, and the heap are `rw-` and
//! non-executable. `SCTLR_EL1.WXN` is set as a second line of defense. The
//! UART and other MMIO are mapped as device memory. Unmapped addresses fault.
//!
//! The translation tables live in a pool carved from usable RAM (the largest region
//! first), sized from the memory map, and placed clear of the firmware's live tables. They stay owned by a global
//! [`PageTableBuilder`] so later boot steps can add device and write-combining
//! mappings with [`map_device`] and [`map_write_combine`].
use crate::console::CONSOLE;
use crate::fault::halt;
use crate::memmap::{GuardMapped, MapFailure, data_segments, largest, place_pool, pool_tables, usable_regions};
use crate::percpu::{MAX_CORES, guard_range};
use crate::spcr::SpcrUart;
use core::alloc::Layout;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use quack_boot::{BootInfo, MemoryRegionKind};
use quack_mem::page_table::{MAIR_EL1_VALUE, MapError, MemType, PAGE_SIZE, PageTable, PageTableBuilder, Perm};
use quack_mem::{CoreHooks, Heap, MAX_REGIONS, Region};

unsafe extern "C" {
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __image_end: u8;
    static __stack_start: u8;
}

/// The kernel heap. Backs the Rust global allocator, shim `mmap`/`brk`, and DMA.
#[global_allocator]
pub static HEAP: Heap = Heap::new();

/// Root table address, for secondary cores.
static ROOT: AtomicU64 = AtomicU64::new(0);

/// Spin-locked holder of the live page table builder.
struct Tables {
    lock: AtomicBool,
    inner: UnsafeCell<Option<PageTableBuilder<'static>>>,
}
// SAFETY: all access to `inner` goes through the spin lock.
unsafe impl Sync for Tables {}
static TABLES: Tables = Tables { lock: AtomicBool::new(false), inner: UnsafeCell::new(None) };

impl Tables {
    fn with<R>(&self, f: impl FnOnce(&mut Option<PageTableBuilder<'static>>) -> R) -> R {
        while self.lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        // SAFETY: the lock gives exclusive access.
        let r = f(unsafe { &mut *self.inner.get() });
        self.lock.store(false, Ordering::Release);
        r
    }
}

/// Table budget for later [`map_device`] calls: a 256 MiB ECAM window plus GIC and other MMIO.
const DEVICE_RESERVE: u64 = 512 << 20;
fn fatal(args: fmt::Arguments<'_>) -> ! {
    CONSOLE.write_fmt_fault(format_args!("*** FATAL: {args}\n"));
    halt()
}

fn map_or_die(b: &mut PageTableBuilder<'_>, start: u64, len: u64, perm: Perm, mem: MemType, what: &str) {
    if let Err(err) = b.map(start, len, perm, mem) {
        fatal(format_args!("{}", MapFailure { what, start, len, err }));
    }
}

fn sym(p: *const u8) -> u64 {
    p as usize as u64
}

const fn page_down(a: u64) -> u64 {
    a & !(PAGE_SIZE - 1)
}

const fn page_up(a: u64) -> u64 {
    (a + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

/// Upper bound on the firmware translation-table pages [`firmware_table_pages`] records.
const MAX_FW_TABLES: usize = 1024;

/// Records the physical page of every translation table reachable from `TTBR0_EL1` (the
/// firmware's tables at kernel entry) into `out`. Returns the number recorded. Assumes the
/// 4 KiB granule UEFI requires on `AArch64`, and that the tables are identity mapped.
fn firmware_table_pages(out: &mut [u64]) -> usize {
    const ADDR: u64 = 0x0000_FFFF_FFFF_F000;
    let (ttbr, tcr): (u64, u64);
    // SAFETY: reading translation registers has no side effects.
    unsafe {
        asm!("mrs {}, ttbr0_el1", "mrs {}, tcr_el1", out(reg) ttbr, out(reg) tcr, options(nomem, nostack, preserves_flags));
    }
    let va_bits = 64 - (tcr & 0x3f);
    let levels = (va_bits.saturating_sub(12)).div_ceil(9).clamp(1, 4);
    // Breadth-first walk, using `out` as the queue and `level` for each entry's level.
    let mut level = [0u8; MAX_FW_TABLES];
    let cap = out.len().min(MAX_FW_TABLES);
    if cap == 0 {
        return 0;
    }
    out[0] = ttbr & ADDR;
    level[0] = (4 - levels) as u8;
    let (mut head, mut n) = (0, 1);
    while head < n {
        let (table, l) = (out[head], level[head]);
        head += 1;
        if l >= 3 {
            continue;
        }
        for i in 0..512 {
            // SAFETY: firmware tables are identity mapped, readable, 512 descriptors long.
            let d = unsafe { core::ptr::read_volatile((table as *const u64).add(i)) };
            if d & 0b11 == 0b11 {
                if n == cap {
                    fatal(format_args!("more than {cap} firmware page tables"));
                }
                out[n] = d & ADDR;
                level[n] = l + 1;
                n += 1;
            }
        }
    }
    n
}

/// Builds the page tables, enables the MMU on the calling core, and gives the
/// heap its memory. Halts with a console message on failure.
///
/// `uart` is mapped as device memory so the console keeps working.
///
/// # Safety
/// Call once on the boot core, before any allocation, with the MMU in the
/// UEFI state (identity mapped RAM). `boot_info` must describe the real
/// memory map, and the usable regions must be unused RAM.
pub unsafe fn init(boot_info: &'static BootInfo, uart: Option<&SpcrUart>) {
    let mut usable = [Region { start: 0, len: 0 }; MAX_REGIONS];
    let n_usable = usable_regions(boot_info.memory_map, &mut usable);
    let usable = &mut usable[..n_usable];
    let Some(big) = largest(usable) else { fatal(format_args!("no usable RAM in boot memory map")) };

    // Taking the address of a linker-defined symbol is safe.
    let (text, text_end, ro, ro_end, data, image_end) = (
        sym(&raw const __text_start),
        page_up(sym(&raw const __text_end)),
        sym(&raw const __rodata_start),
        page_up(sym(&raw const __rodata_end)),
        sym(&raw const __data_start),
        sym(&raw const __image_end),
    );
    let extra = |k: MemoryRegionKind| k == MemoryRegionKind::BootData || k == MemoryRegionKind::Acpi;
    let extra_lens = boot_info.memory_map.iter().filter(|r| extra(r.kind)).map(|r| r.len);
    let lens = [text_end - text, ro_end - ro, image_end - data, 2 * PAGE_SIZE, DEVICE_RESERVE]
        .into_iter()
        .chain(usable.iter().map(|r| r.len as u64))
        .chain(extra_lens);
    let pool_len = pool_tables(lens) * PAGE_SIZE;

    // Place the table pool in usable RAM, clear of the firmware's tables that are live
    // until `install` (UEFI allocates them as boot-services data, which the map reports
    // as usable).
    let mut fw = [0u64; MAX_FW_TABLES];
    let n_fw = firmware_table_pages(&mut fw);
    let fw = &mut fw[..n_fw];
    fw.sort_unstable();
    let Some((pool_region, pool_start)) = place_pool(usable, big, pool_len, fw) else {
        fatal(format_args!("no RAM for page tables ({pool_len} bytes)"))
    };
    let pool_start = pool_start as usize;
    // SAFETY: the pool lies inside a usable RAM region that nothing else uses;
    // UEFI identity maps it. It stays reserved for the kernel's lifetime.
    let pool = unsafe {
        core::slice::from_raw_parts_mut(pool_start as *mut PageTable, (pool_len / PAGE_SIZE) as usize)
    };
    let Some(mut b) = PageTableBuilder::new(pool) else { fatal(format_args!("empty page table pool")) };

    map_or_die(&mut b, text, text_end - text, Perm::RX, MemType::Normal, "kernel text");
    map_or_die(&mut b, ro, ro_end - ro, Perm::RO, MemType::Normal, "kernel rodata");
    let stack_start = sym(&raw const __stack_start);
    for (seg, seg_end) in data_segments(data, image_end, stack_start) {
        map_or_die(&mut b, seg, seg_end - seg, Perm::RW, MemType::Normal, "kernel data");
    }
    for r in usable.iter() {
        map_or_die(&mut b, r.start as u64, r.len as u64, Perm::RW, MemType::Normal, "RAM");
    }
    for r in boot_info.memory_map.iter().filter(|r| extra(r.kind) && r.len != 0) {
        map_or_die(&mut b, r.start, r.len, Perm::RO, MemType::Normal, "boot data");
    }
    if let Some(u) = uart {
        let first = page_down(u.base);
        let last = page_down(u.base + 0xFF);
        for page in (first..=last).step_by(PAGE_SIZE as usize) {
            if b.descriptor(page).is_none() {
                map_or_die(&mut b, page, PAGE_SIZE, Perm::RW, MemType::Device, "UART");
            }
        }
    }
    // No other mapping (for example a usable RAM region overlapping the image) may cover a guard.
    for core in 0..MAX_CORES {
        let addr = guard_range(stack_start as usize, core).start as u64;
        if b.descriptor(addr).is_some() {
            fatal(format_args!("{}", GuardMapped { addr, core }));
        }
    }
    let root = b.root_addr();
    TABLES.with(|t| *t = Some(b));
    ROOT.store(root, Ordering::Release);
    // SAFETY: the tables map the running kernel, its stack, and the UART.
    unsafe { install(root) };

    // Remove the table pool from the heap's share of RAM, splitting its region in two.
    let mut heap_regions = [Region { start: 0, len: 0 }; MAX_REGIONS];
    let mut n_heap = 0;
    for (i, r) in usable.iter().enumerate() {
        let pieces = if i == pool_region {
            let pool_end = pool_start + pool_len as usize;
            [Region { start: r.start, len: pool_start - r.start }, Region { start: pool_end, len: r.start + r.len - pool_end }]
        } else {
            [*r, Region { start: 0, len: 0 }]
        };
        for p in pieces.into_iter().filter(|p| p.len != 0) {
            // With a full table, the smallest leftover is dropped rather than overflowing.
            if n_heap < MAX_REGIONS {
                heap_regions[n_heap] = p;
                n_heap += 1;
            }
        }
    }
    // SAFETY: the regions are usable RAM, now mapped RW, and not otherwise used: the
    // firmware tables in them were abandoned by `install`.
    if unsafe { HEAP.init(&heap_regions[..n_heap]) }.is_err() {
        fatal(format_args!("heap initialization failed"));
    }
    std::alloc::set_alloc_error_hook(alloc_error);
    HEAP.set_stats_hooks(crate::arch::current_core, crate::platform::now_ticks);
    HEAP.set_core_hooks(CoreHooks {
        online_core: crate::arch::online_core,
        in_irq: crate::irq::in_irq,
        fatal: heap_fatal,
    });
}
// The per-core caches are indexed by dense core id, so they must cover every core.
const _: () = assert!(quack_mem::cache::CACHE_CORES >= MAX_CORES);
/// Heap invariant failure: prints the message without allocating or locking, then halts.
fn heap_fatal(msg: &'static str) -> ! {
    CONSOLE.write_fmt_fault(format_args!("*** FATAL: {msg}\n"));
    halt()
}

/// Loads the shared page tables on a secondary core and enables its MMU.
///
/// # Safety
/// [`init`] must have completed on the boot core.
pub unsafe fn enable_secondary() {
    // SAFETY: forwarded; `ROOT` was set by `init` before secondaries start.
    unsafe { install(ROOT.load(Ordering::Acquire)) };
}

/// Programs `MAIR_EL1`, `TCR_EL1`, `TTBR0_EL1`, and `SCTLR_EL1` and enables
/// the MMU with caches, `WXN`, and stack alignment checking.
///
/// # Safety
/// `root` must map the code and stack in use identically (virt == phys).
unsafe fn install(root: u64) {
    const T0SZ_48: u64 = 16;
    const IRGN0_WBWA: u64 = 1 << 8;
    const ORGN0_WBWA: u64 = 1 << 10;
    const SH0_INNER: u64 = 3 << 12;
    const EPD1: u64 = 1 << 23;
    const SCTLR_M: u64 = 1 << 0;
    const SCTLR_A: u64 = 1 << 1;
    const SCTLR_C: u64 = 1 << 2;
    const SCTLR_SA: u64 = 1 << 3;
    const SCTLR_I: u64 = 1 << 12;
    const SCTLR_WXN: u64 = 1 << 19;
    const SCTLR_EE: u64 = 1 << 25;
    let (mmfr0, mut sctlr): (u64, u64);
    // SAFETY: reading ID and control registers has no side effects.
    unsafe {
        asm!("mrs {}, id_aa64mmfr0_el1", "mrs {}, sctlr_el1", out(reg) mmfr0, out(reg) sctlr,
             options(nomem, nostack, preserves_flags));
    }
    let ips = (mmfr0 & 0xF).min(6);
    let tcr = T0SZ_48 | IRGN0_WBWA | ORGN0_WBWA | SH0_INNER | EPD1 | (ips << 32);
    sctlr = (sctlr | SCTLR_M | SCTLR_C | SCTLR_SA | SCTLR_I | SCTLR_WXN) & !(SCTLR_A | SCTLR_EE);
    // SAFETY: caller guarantees the new tables keep the running code mapped.
    unsafe {
        asm!(
            "dsb ish",
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {root}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            "msr sctlr_el1, {sctlr}",
            "isb",
            mair = in(reg) MAIR_EL1_VALUE,
            tcr = in(reg) tcr,
            root = in(reg) root,
            sctlr = in(reg) sctlr,
            options(nostack),
        );
    }
}

fn map_io(start: u64, len: u64, mem: MemType) -> Result<(), MapError> {
    let first = page_down(start);
    let end = page_up(start.checked_add(len).ok_or(MapError::BadRange)?);
    let r = TABLES.with(|t| match t {
        Some(b) => b.map(first, end - first, Perm::RW, mem),
        None => Err(MapError::OutOfTables),
    });
    // SAFETY: barriers only; make the new descriptors visible to the walker.
    unsafe { asm!("dsb ishst", "isb", options(nostack, preserves_flags)) };
    r
}

/// Maps `[start, start + len)` (widened to pages) as device memory, `rw-`.
///
/// # Errors
/// See [`MapError`].
pub fn map_device(start: u64, len: u64) -> Result<(), MapError> {
    map_io(start, len, MemType::Device)
}

/// Maps `[start, start + len)` (widened to pages) as write-combining memory, `rw-`.
///
/// # Errors
/// See [`MapError`].
pub fn map_write_combine(start: u64, len: u64) -> Result<(), MapError> {
    map_io(start, len, MemType::WriteCombine)
}

/// Allocation error hook, installed by [`init`]: logs size and alignment, then halts
/// the core. (The kernel links `std`, which owns `#[alloc_error_handler]`, so the
/// handler is installed as std's hook instead.)
///
/// The hook can run from inside a Heap operation, so it must not allocate, format into a
/// `String`, or take a Heap lock. It only writes through the fault console writer.
fn alloc_error(layout: Layout) {
    // An allocation failing inside the allocator means its caches may be half updated.
    #[cfg(feature = "heap-checks")]
    if let Some(core) = crate::arch::online_core()
        && HEAP.in_allocator(core)
    {
        heap_fatal("alloc error inside the allocator");
    }
    CONSOLE.write_fmt_fault(format_args!("oom size={} align={}\n", layout.size(), layout.align()));
    halt()
}
