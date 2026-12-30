//! `BOOTAA64.EFI`: loads the embedded kernel ELF, exits boot services, and jumps to it.
#![no_std]
#![no_main]
// The stub only runs on aarch64 UEFI, where `usize` is 64 bits and pages are 4 KiB aligned.
#![allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]

use core::mem::{align_of, size_of};
use core::panic::PanicInfo;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use quack_boot::elf::Elf;
use quack_boot::time::unix_time;
use quack_boot::{
    BootInfo, FLAG_RNG_SEED_VALID, FLAG_RTC_VALID, MemoryRegion, MemoryRegionKind, RegionWriter,
    efi_type,
};
use uefi::CStr16;
use uefi::boot::{self, AllocateType, MemoryType};
use uefi::mem::memory_map::{MemoryMap, MemoryMapMut};
use uefi::prelude::*;
use uefi::proto::rng::Rng;
use uefi::runtime::ResetType;
use uefi::table::cfg::ConfigTableEntry;

/// The kernel ELF, staged by `build.rs` from `QUACK_KERNEL_ELF`.
static KERNEL_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernel.elf"));

/// Cleared just before `ExitBootServices`; the console is unusable afterwards.
static BOOT_SERVICES_UP: AtomicBool = AtomicBool::new(true);

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    if BOOT_SERVICES_UP.load(Ordering::Relaxed) {
        say("quack-boot: panic");
    }
    reset_and_halt(Status::ABORTED)
}

fn reset_and_halt(status: Status) -> ! {
    uefi::runtime::reset(ResetType::COLD, status, None);
    loop {
        core::hint::spin_loop();
    }
}

const PAGE: u64 = 4096;
/// The kernel image is allocated as `EfiLoaderCode` because edk2 maps other types
/// (including OS-defined ones) execute-never, and the kernel's first instructions run on
/// the firmware's page tables. The region table reports it as `KernelImage`.
const KERNEL_IMAGE: MemoryType = MemoryType::LOADER_CODE;
const BOOT_DATA: MemoryType = MemoryType::custom(efi_type::BOOT_DATA);

/// Writes a line to the UEFI console. Messages longer than 120 characters are cut.
fn say(msg: &str) {
    let mut buf = [0u16; 128];
    let end = msg.len().min(120);
    let Some(msg) = msg.get(..end) else { return };
    if let Ok(s) = CStr16::from_str_with_buf(msg, &mut buf[..126]) {
        uefi::system::with_stdout(|out| {
            let _ = out.output_string(s);
            let _ = out.output_string(uefi::cstr16!("\r\n"));
        });
    }
}

const fn align_up(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

/// Copies the kernel segments to their physical addresses. Returns `(base, len)`.
fn load_kernel(elf: &Elf<'_>) -> uefi::Result<(u64, u64)> {
    let (lo, hi) = elf.span();
    let base = lo & !(PAGE - 1);
    let len = align_up(hi, PAGE) - base;
    let pages =
        usize::try_from(len / PAGE).map_err(|_| uefi::Error::from(Status::BAD_BUFFER_SIZE))?;
    let dst = boot::allocate_pages(AllocateType::Address(base), KERNEL_IMAGE, pages)?;
    // SAFETY: `allocate_pages` returned `len` writable bytes at `base`, which is identity mapped.
    unsafe { ptr::write_bytes(dst.as_ptr(), 0, len as usize) };
    for seg in elf.segments() {
        // SAFETY: the segment lies within `[lo, hi)`, which was just allocated, and
        // `Elf::parse` rejected segments whose file data exceeds `memsz`.
        unsafe {
            ptr::copy_nonoverlapping(seg.data.as_ptr(), seg.paddr as *mut u8, seg.data.len());
        };
    }
    Ok((base, len))
}

fn find_rsdp() -> u64 {
    uefi::system::with_config_table(|tables| {
        let find = |guid| {
            tables
                .iter()
                .find(|t| t.guid == guid)
                .map_or(0, |t| t.address as u64)
        };
        match find(ConfigTableEntry::ACPI2_GUID) {
            0 => find(ConfigTableEntry::ACPI_GUID),
            rsdp => rsdp,
        }
    })
}

fn read_rng_seed() -> Option<[u8; 32]> {
    let handle = boot::get_handle_for_protocol::<Rng>().ok()?;
    let mut rng = boot::open_protocol_exclusive::<Rng>(handle).ok()?;
    let mut seed = [0u8; 32];
    rng.get_rng(None, &mut seed).ok()?;
    Some(seed)
}

fn read_rtc() -> Option<u64> {
    let t = uefi::runtime::get_time().ok()?;
    unix_time(
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.time_zone(),
    )
}

/// Makes the freshly written kernel image visible to instruction fetch.
#[cfg(target_arch = "aarch64")]
fn sync_instruction_cache(base: u64, len: u64) {
    use core::arch::asm;
    let ctr: u64;
    // SAFETY: reading CTR_EL0 has no side effects.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    let dline = 4u64 << ((ctr >> 16) & 0xf);
    let iline = 4u64 << (ctr & 0xf);
    let end = base + len;
    let mut a = base & !(dline - 1);
    while a < end {
        // SAFETY: cleaning a cache line of mapped memory to the point of unification.
        unsafe { asm!("dc cvau, {}", in(reg) a, options(nostack, preserves_flags)) };
        a += dline;
    }
    // SAFETY: barrier instructions only.
    unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
    let mut a = base & !(iline - 1);
    while a < end {
        // SAFETY: invalidating an instruction cache line of mapped memory.
        unsafe { asm!("ic ivau, {}", in(reg) a, options(nostack, preserves_flags)) };
        a += iline;
    }
    // SAFETY: barrier instructions only.
    unsafe { asm!("dsb ish", "isb", options(nostack, preserves_flags)) };
}

#[allow(clippy::too_many_lines)] // linear boot sequence; splitting it would obscure the ordering
#[entry]
fn main() -> Status {
    say("quack-boot: starting");

    let elf = match Elf::parse(KERNEL_ELF) {
        Ok(e) => e,
        Err(e) => {
            say(e.message());
            return Status::LOAD_ERROR;
        }
    };
    let (image_base, image_len) = match load_kernel(&elf) {
        Ok(v) => v,
        Err(e) => {
            say("quack-boot: cannot allocate memory for the kernel image");
            return e.status();
        }
    };

    let acpi_rsdp = find_rsdp();
    if acpi_rsdp == 0 {
        say("quack-boot: warning: no ACPI RSDP in the configuration table");
    }
    let mut flags = 0;
    let rng_seed = read_rng_seed().map_or([0u8; 32], |s| {
        flags |= FLAG_RNG_SEED_VALID;
        s
    });
    let unix_time_at_boot = read_rtc().map_or(0, |t| {
        flags |= FLAG_RTC_VALID;
        t
    });

    // Size the region table from the current map, with room for the entries that
    // allocating this table and the exit map buffer add. Merging only shrinks it.
    let entries = match boot::memory_map(MemoryType::LOADER_DATA) {
        Ok(m) => m.len(),
        Err(e) => {
            say("quack-boot: memory map unavailable");
            return e.status();
        }
    };
    let capacity = entries * 2 + 64;
    let header = align_up(
        size_of::<BootInfo>() as u64,
        align_of::<MemoryRegion>().max(16) as u64,
    );
    let bytes = header + (capacity * size_of::<MemoryRegion>()) as u64;
    let pages = (align_up(bytes, PAGE) / PAGE) as usize;
    let block = match boot::allocate_pages(AllocateType::AnyPages, BOOT_DATA, pages) {
        Ok(p) => p.as_ptr(),
        Err(e) => {
            say("quack-boot: cannot allocate BootInfo");
            return e.status();
        }
    };

    say("quack-boot: exiting boot services");
    BOOT_SERVICES_UP.store(false, Ordering::Relaxed);
    // SAFETY: no protocol references or pool allocations are live in this function.
    let mut map = unsafe { boot::exit_boot_services(Some(BOOT_DATA)) };
    map.sort();

    // SAFETY: `block` points to `pages` zero-or-garbage writable pages that nothing else
    // uses. The table starts `header` bytes in, is aligned for `MemoryRegion`, and holds
    // `capacity` entries. It lives for the rest of boot, hence `'static`.
    let regions: &'static mut [MemoryRegion] = unsafe {
        let first = block.add(header as usize).cast::<MemoryRegion>();
        for i in 0..capacity {
            first.add(i).write(MemoryRegion {
                start: 0,
                len: 0,
                kind: MemoryRegionKind::Reserved,
            });
        }
        core::slice::from_raw_parts_mut(first, capacity)
    };
    let mut writer = RegionWriter::new(regions);
    let (img_lo, img_hi) = (image_base, image_base + image_len);
    for d in map.entries() {
        let kind = MemoryRegionKind::from_efi_type(d.ty.0);
        let (lo, hi) = (d.phys_start, d.phys_start + d.page_count * PAGE);
        // Split the kernel image out of the loader-code descriptor that contains it.
        let (cut_lo, cut_hi) = (lo.max(img_lo), hi.min(img_hi));
        let ok = if kind == MemoryRegionKind::Loader && cut_lo < cut_hi {
            writer.push(lo, cut_lo - lo, kind).is_ok()
                && writer.push(cut_lo, cut_hi - cut_lo, MemoryRegionKind::KernelImage).is_ok()
                && writer.push(cut_hi, hi - cut_hi, kind).is_ok()
        } else {
            writer.push(lo, hi - lo, kind).is_ok()
        };
        if !ok {
            reset_and_halt(Status::OUT_OF_RESOURCES);
        }
    }
    let used = writer.len();
    // SAFETY: the first `used` entries were initialized above; `block` is never freed.
    let memory_map: &'static [MemoryRegion] = unsafe {
        core::slice::from_raw_parts(block.add(header as usize).cast::<MemoryRegion>(), used)
    };

    let info = block.cast::<BootInfo>();
    // SAFETY: `block` is page aligned and has room for a `BootInfo` in its first `header` bytes.
    let info: &'static BootInfo = unsafe {
        info.write(BootInfo {
            memory_map,
            acpi_rsdp,
            rng_seed,
            unix_time_at_boot,
            image_base,
            image_len,
            flags,
        });
        &*info
    };

    #[cfg(target_arch = "aarch64")]
    {
        sync_instruction_cache(image_base, image_len);
        // SAFETY: masks all interrupts; the kernel installs its own vectors.
        unsafe { core::arch::asm!("msr daifset, #0xf", options(nomem, nostack)) };
    }
    // SAFETY: `Elf::parse` checked that the entry lies inside a loaded segment, and the
    // kernel entry point has this signature by contract with `quack-kernel`.
    let entry: extern "C" fn(&'static BootInfo) -> ! = unsafe {
        core::mem::transmute::<usize, extern "C" fn(&'static BootInfo) -> !>(elf.entry() as usize)
    };
    entry(info)
}
