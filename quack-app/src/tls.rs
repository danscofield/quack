//! Per-core thread-local storage for the Rust `std` and C code (TLS variant 1).
//!
//! The linker script collects `.tdata`/`.tbss` and defines the template symbols. Each core
//! gets its own zero-initialized block with `.tdata` copied in, and `TPIDR_EL0` points at it.
//!
//! musl keeps its thread descriptor (`struct pthread`: `errno`, the locale, the robust
//! list, the tid) directly below the thread pointer. The block therefore starts with
//! [`MUSL_PTHREAD_SIZE`] bytes for it, filled by musl's own `__init_tp`, which also sets
//! `TPIDR_EL0`. Without it, `errno` and `strerror` read and write unowned memory.
//!
//! [`init_libc`] runs musl's process initialization (`__init_libc`) once, as `_start`
//! would, with an empty environment and a synthetic auxiliary vector. musl reads the page
//! size (malloc), `AT_RANDOM` (stack protector), and `AT_HWCAP` (`BoringSSL` and `std`
//! feature detection) from it, and looks up the vDSO through it. `AT_PHDR` names a synthetic
//! program header table ([`quack_shim::phdr`]) so libunwind finds `.eh_frame_hdr` through
//! musl's `dl_iterate_phdr`; without it a panic cannot unwind. It then marks the process
//! multi-threaded so musl's malloc and stdio take their locks across cores.
use core::alloc::Layout;
use quack_kernel::console::CONSOLE;
use quack_kernel::fault::halt;
use quack_shim::phdr::{AT_PHDR, AT_PHENT, AT_PHNUM, Elf64Phdr, PHENT, unwind_phdrs};
use quack_shim::tls::{TlsTemplate, set_thread_pointer};

/// `sizeof(struct pthread)` in the musl linked by the Rust `aarch64-unknown-linux-musl`
/// target (musl 1.2.5): `__init_tp` sets the thread pointer to its argument plus this.
const MUSL_PTHREAD_SIZE: usize = 0xc8;
/// Offset of `void **tsd` in musl 1.2.5's `struct pthread` (aarch64, `TLS_ABOVE_TP`).
/// `pthread_setspecific` loads it from `[tp - 0x58]`.
const MUSL_PTHREAD_TSD: usize = 0x70;
const _: () = assert!(MUSL_PTHREAD_SIZE - MUSL_PTHREAD_TSD == 0x58);
/// musl `PTHREAD_KEYS_MAX`: the length of each thread's `tsd` array.
const MUSL_PTHREAD_KEYS_MAX: usize = 128;

// Linux auxiliary vector keys and AArch64 `AT_HWCAP` bits.
const AT_NULL: usize = 0;
const AT_PAGESZ: usize = 6;
const AT_HWCAP: usize = 16;
const AT_RANDOM: usize = 25;
const HWCAP_FP: usize = 1 << 0;
const HWCAP_ASIMD: usize = 1 << 1;
const HWCAP_AES: usize = 1 << 3;
const HWCAP_PMULL: usize = 1 << 4;
const HWCAP_SHA1: usize = 1 << 5;
const HWCAP_SHA2: usize = 1 << 6;
const HWCAP_CRC32: usize = 1 << 7;
const HWCAP_ATOMICS: usize = 1 << 8;
const HWCAP_ASIMDDP: usize = 1 << 20;
const HWCAP_SHA512: usize = 1 << 21;

/// `AT_HWCAP` for an `ID_AA64ISAR0_EL1` value (FP and Advanced SIMD are always present
/// on the cores QUACK targets).
#[must_use]
pub const fn hwcap_from_isar0(isar0: u64) -> usize {
    const fn field(isar0: u64, shift: u32) -> u64 {
        (isar0 >> shift) & 0xf
    }
    let mut h = HWCAP_FP | HWCAP_ASIMD;
    if field(isar0, 4) >= 1 {
        h |= HWCAP_AES;
    }
    if field(isar0, 4) >= 2 {
        h |= HWCAP_PMULL;
    }
    if field(isar0, 8) >= 1 {
        h |= HWCAP_SHA1;
    }
    if field(isar0, 12) >= 1 {
        h |= HWCAP_SHA2;
    }
    if field(isar0, 12) >= 2 {
        h |= HWCAP_SHA512;
    }
    if field(isar0, 16) >= 1 {
        h |= HWCAP_CRC32;
    }
    if field(isar0, 20) >= 2 {
        h |= HWCAP_ATOMICS;
    }
    if field(isar0, 44) >= 1 {
        h |= HWCAP_ASIMDDP;
    }
    h
}

/// What `_start` would find on the stack after `argc`/`argv`: the `envp` terminator,
/// then the auxiliary vector. musl keeps pointers into it, so it is static.
struct StartBlock(core::cell::UnsafeCell<[usize; 15]>);
// SAFETY: written once by `init_libc` on the boot core before other cores start.
unsafe impl Sync for StartBlock {}
static START: StartBlock = StartBlock(core::cell::UnsafeCell::new([0; 15]));
/// The program header table that `AT_PHDR` points at. musl and libunwind read it for the
/// life of the image.
struct Phdrs(core::cell::UnsafeCell<[Elf64Phdr; 2]>);
// SAFETY: as for `StartBlock`.
unsafe impl Sync for Phdrs {}
static PHDRS: Phdrs = Phdrs(core::cell::UnsafeCell::new(unwind_phdrs(0..0, 0..0)));
struct Bytes16(core::cell::UnsafeCell<[u8; 16]>);
// SAFETY: as for `StartBlock`.
unsafe impl Sync for Bytes16 {}
static AT_RANDOM_BYTES: Bytes16 = Bytes16(core::cell::UnsafeCell::new([0; 16]));
static PROGNAME: &[u8] = b"quack\0";

/// The leading fields of musl's `struct __libc` (`src/internal/libc.h`).
#[repr(C)]
struct LibcHead {
    can_do_threads: u8,
    threaded: u8,
    secure: u8,
    need_locks: i8,
    threads_minus_1: i32,
}

unsafe extern "C" {
    /// musl's global state. Hidden in a shared libc, but linkable from the static `libc.a`.
    static mut __libc: LibcHead;
    /// musl's process initialization (`src/env/__libc_start_main.c`).
    fn __init_libc(envp: *mut *mut u8, progname: *const u8);
    /// musl's per-thread descriptor setup (`src/env/__init_tls.c`). Hidden in a shared libc,
    /// but linkable from the static `libc.a`.
    fn __init_tp(p: *mut u8) -> i32;
    static __tdata_start: u8;
    /// Image layout from `linker.ld`: text and read-only data, and the `.eh_frame_hdr` section.
    static __image_start: u8;
    static __rodata_end: u8;
    static __eh_frame_hdr_start: u8;
    static __eh_frame_hdr_end: u8;
    /// Absolute symbols: the address is the value.
    static __tls_file_size: u8;
    static __tls_mem_size: u8;
    static __tls_align: u8;
}

/// Runs musl's process initialization. Call once, on the boot core, before
/// [`install_for_this_core`] (musl installs a temporary thread pointer of its own) and
/// after the kernel CSPRNG is seeded.
pub fn init_libc() {
    let isar0: u64;
    // SAFETY: reading an ID register has no side effects.
    unsafe { core::arch::asm!("mrs {}, ID_AA64ISAR0_EL1", out(reg) isar0, options(nomem, nostack, preserves_flags)) };
    // SAFETY: single-threaded boot; nothing else references these statics yet.
    let (start, random, phdrs) = unsafe { (&mut *START.0.get(), &mut *AT_RANDOM_BYTES.0.get(), &mut *PHDRS.0.get()) };
    *phdrs = unwind_phdrs(
        (&raw const __image_start).addr()..(&raw const __rodata_end).addr(),
        (&raw const __eh_frame_hdr_start).addr()..(&raw const __eh_frame_hdr_end).addr(),
    );
    // An unseeded generator leaves zeros; musl then derives the canary from addresses.
    let _ = quack_kernel::rng::getrandom(random, 0);
    *start = [
        0, // envp terminator
        AT_PAGESZ,
        usize::try_from(quack_mem::page_table::PAGE_SIZE).unwrap_or(4096),
        AT_HWCAP,
        hwcap_from_isar0(isar0),
        AT_RANDOM,
        random.as_ptr().expose_provenance(),
        AT_PHDR,
        phdrs.as_ptr().expose_provenance(),
        AT_PHENT,
        PHENT,
        AT_PHNUM,
        phdrs.len(),
        AT_NULL,
        0,
    ];
    // SAFETY: `start` is a NULL-terminated (empty) envp followed by an AT_NULL-terminated
    // auxv, both static. `PROGNAME` is NUL-terminated and static.
    unsafe { __init_libc(start.as_mut_ptr().cast(), PROGNAME.as_ptr()) };
    // Every core runs C code (BoringSSL's malloc, stdio) without `pthread_create`, so tell
    // musl it is multi-threaded; otherwise its malloc and stdio skip their locks.
    // SAFETY: single-threaded boot; plain stores to musl's global flags.
    unsafe {
        let l = &raw mut __libc;
        (*l).threaded = 1;
        (*l).need_locks = 1;
        (*l).threads_minus_1 = (*l).threads_minus_1.max(1);
    }
}

fn fatal(msg: &str) -> ! {
    CONSOLE.write_fmt_fault(format_args!("*** FATAL: {msg}\n"));
    halt()
}

/// Allocates and installs the calling core's TLS block. Call once per core, before any
/// code that uses thread locals (including `std` panics and locks).
pub fn install_for_this_core() {
    let template = TlsTemplate {
        image: &raw const __tdata_start,
        image_len: (&raw const __tls_file_size).addr(),
        mem_len: (&raw const __tls_mem_size).addr(),
        align: (&raw const __tls_align).addr(),
    };
    let Some(layout) = template.layout() else { fatal("invalid TLS template") };
    // The musl descriptor precedes the thread pointer, which must keep the TLS alignment.
    let prefix = MUSL_PTHREAD_SIZE.next_multiple_of(layout.align);
    let Ok(l) = Layout::from_size_align(prefix + layout.size, layout.align) else { fatal("invalid TLS layout") };
    // SAFETY: the layout has nonzero size.
    let block = unsafe { alloc::alloc::alloc_zeroed(l) };
    if block.is_null() {
        fatal("out of memory for TLS");
    }
    // SAFETY: `block + prefix` is writable for `layout.size` bytes at `layout.align`, and is
    // leaked, so it outlives the core. The image lies in the kernel's read-only data.
    let Some(tp) = (unsafe { template.instantiate(block.add(prefix)) }) else { fatal("cannot instantiate TLS") };
    // SAFETY: `tp` comes from `instantiate` and the block is never freed.
    unsafe { set_thread_pointer(tp) };
    // SAFETY: `prefix >= MUSL_PTHREAD_SIZE`, so the descriptor starts inside `block`.
    let desc = unsafe { block.add(prefix - MUSL_PTHREAD_SIZE) };
    // SAFETY: the `MUSL_PTHREAD_SIZE` bytes at `desc` are zeroed, owned by this core, and
    // never freed. `__init_tp` writes the descriptor there, stores `tp` in `TPIDR_EL0`, and
    // issues `set_tid_address`, which the shim answers with the core's tid.
    if unsafe { __init_tp(desc) } < 0 {
        fatal("musl thread descriptor setup failed");
    }
    install_tsd(desc);
}

/// Gives the core's musl descriptor its own thread-specific-data array, as `pthread_create`
/// does. `__init_tp` leaves `tsd` null, and musl's `pthread_key_create` only fills it in for
/// the calling thread. Rust `std` registers thread-local destructors through one global
/// pthread key, so without this every core but the one that created the key faults in
/// `pthread_setspecific` (a read at `tsd[key]`, near address 0).
fn install_tsd(desc: *mut u8) {
    let Ok(l) = Layout::array::<*mut u8>(MUSL_PTHREAD_KEYS_MAX) else { fatal("invalid TSD layout") };
    // SAFETY: the layout has nonzero size.
    let tsd = unsafe { alloc::alloc::alloc_zeroed(l) };
    if tsd.is_null() {
        fatal("out of memory for thread-specific data");
    }
    // The block is aligned to at least 16 bytes, and `prefix - MUSL_PTHREAD_SIZE` and
    // `MUSL_PTHREAD_TSD` are multiples of 8, so the field is pointer aligned.
    #[allow(clippy::cast_ptr_alignment)]
    // SAFETY: `desc` is this core's musl descriptor (`MUSL_PTHREAD_SIZE` bytes, pointer
    // aligned, see above), and `tsd` is a zeroed, leaked array of `PTHREAD_KEYS_MAX` pointers.
    unsafe {
        desc.add(MUSL_PTHREAD_TSD).cast::<*mut u8>().write(tsd);
    }
}
