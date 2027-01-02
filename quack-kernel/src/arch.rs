//! `AArch64` entry, exception vectors, and core bring-up. Bare-metal target only.

use crate::banner::{ticks_to_micros, write_banner};
use crate::console::CONSOLE;
use crate::fault::{FaultInfo, VectorKind, halt, report_and_halt};
use crate::percpu::{DANGER_MARGIN, ESTACK_SIZE, GUARD_SIZE, MAX_CORES, PERCPU, STACK_SIZE};
use core::arch::{asm, global_asm};
use quack_boot::BootInfo;

global_asm!(
    r#"
    .section .text.boot, "ax"
    .global _start
_start:
    // x0 = &BootInfo. Keep it in a callee-saved register across setup.
    mov     x19, x0
    msr     daifset, #0xf
    msr     spsel, #1
    // Enable FP/SIMD at EL1 (CPACR_EL1.FPEN = 0b11); the Rust ABI uses it.
    mov     x1, #(3 << 20)
    msr     cpacr_el1, x1
    adrp    x1, __vectors
    add     x1, x1, :lo12:__vectors
    msr     vbar_el1, x1
    isb
    // Zero .bss (16-byte aligned by the linker script).
    adrp    x1, __bss_start
    add     x1, x1, :lo12:__bss_start
    adrp    x2, __bss_end
    add     x2, x2, :lo12:__bss_end
0:  cmp     x1, x2
    b.hs    1f
    stp     xzr, xzr, [x1], #16
    b       0b
1:  // Core 0 stack: top of the first slot in .stacks.
    adrp    x1, __stack_start
    add     x1, x1, :lo12:__stack_start
    add     x1, x1, #{stack_size}
    mov     sp, x1
    mov     x29, xzr
    mov     x0, x19
    bl      kernel_entry
    b       .

    // Secondary core entry for PSCI CPU_ON. x0 = core index (context id).
    .global _secondary_start
_secondary_start:
    mov     x19, x0
    msr     daifset, #0xf
    msr     spsel, #1
    mov     x1, #(3 << 20)
    msr     cpacr_el1, x1
    adrp    x1, __vectors
    add     x1, x1, :lo12:__vectors
    msr     vbar_el1, x1
    isb
    adrp    x1, __stack_start
    add     x1, x1, :lo12:__stack_start
    add     x2, x19, #1
    mov     x3, #{stack_size}
    madd    x1, x2, x3, x1
    mov     sp, x1
    mov     x29, xzr
    mov     x0, x19
    bl      secondary_entry
    b       .

    // Save everything a Rust handler may clobber (x0-x30, q0-q31, ELR, SPSR).
    .macro save_all
    sub     sp, sp, #800
    stp     x0, x1, [sp, #0]
    stp     x2, x3, [sp, #16]
    stp     x4, x5, [sp, #32]
    stp     x6, x7, [sp, #48]
    stp     x8, x9, [sp, #64]
    stp     x10, x11, [sp, #80]
    stp     x12, x13, [sp, #96]
    stp     x14, x15, [sp, #112]
    stp     x16, x17, [sp, #128]
    stp     x18, x19, [sp, #144]
    stp     x20, x21, [sp, #160]
    stp     x22, x23, [sp, #176]
    stp     x24, x25, [sp, #192]
    stp     x26, x27, [sp, #208]
    stp     x28, x29, [sp, #224]
    str     x30, [sp, #240]
    mrs     x0, elr_el1
    mrs     x1, spsr_el1
    stp     x0, x1, [sp, #256]
    stp     q0, q1, [sp, #272]
    stp     q2, q3, [sp, #304]
    stp     q4, q5, [sp, #336]
    stp     q6, q7, [sp, #368]
    stp     q8, q9, [sp, #400]
    stp     q10, q11, [sp, #432]
    stp     q12, q13, [sp, #464]
    stp     q14, q15, [sp, #496]
    stp     q16, q17, [sp, #528]
    stp     q18, q19, [sp, #560]
    stp     q20, q21, [sp, #592]
    stp     q22, q23, [sp, #624]
    stp     q24, q25, [sp, #656]
    stp     q26, q27, [sp, #688]
    stp     q28, q29, [sp, #720]
    stp     q30, q31, [sp, #752]
    .endm
    .macro restore_all
    ldp     q30, q31, [sp, #752]
    ldp     q28, q29, [sp, #720]
    ldp     q26, q27, [sp, #688]
    ldp     q24, q25, [sp, #656]
    ldp     q22, q23, [sp, #624]
    ldp     q20, q21, [sp, #592]
    ldp     q18, q19, [sp, #560]
    ldp     q16, q17, [sp, #528]
    ldp     q14, q15, [sp, #496]
    ldp     q12, q13, [sp, #464]
    ldp     q10, q11, [sp, #432]
    ldp     q8, q9, [sp, #400]
    ldp     q6, q7, [sp, #368]
    ldp     q4, q5, [sp, #336]
    ldp     q2, q3, [sp, #304]
    ldp     q0, q1, [sp, #272]
    ldp     x0, x1, [sp, #256]
    msr     elr_el1, x0
    msr     spsr_el1, x1
    ldr     x30, [sp, #240]
    ldp     x28, x29, [sp, #224]
    ldp     x26, x27, [sp, #208]
    ldp     x24, x25, [sp, #192]
    ldp     x22, x23, [sp, #176]
    ldp     x20, x21, [sp, #160]
    ldp     x18, x19, [sp, #144]
    ldp     x16, x17, [sp, #128]
    ldp     x14, x15, [sp, #112]
    ldp     x12, x13, [sp, #96]
    ldp     x10, x11, [sp, #80]
    ldp     x8, x9, [sp, #64]
    ldp     x6, x7, [sp, #48]
    ldp     x4, x5, [sp, #32]
    ldp     x2, x3, [sp, #16]
    ldp     x0, x1, [sp, #0]
    add     sp, sp, #800
    eret
    .endm

    // Exception vectors: 16 entries of 0x80 bytes, table aligned to 0x800.
    .macro ventry kind
    .balign 0x80
    mov     x0, #\kind
    b       exception_common
    .endm

    .section .text.vectors, "ax"
    .balign 0x800
    .global __vectors
__vectors:
    ventry 0
    ventry 1
    ventry 2
    ventry 3
    .balign 0x80
    b       sync_current
    .balign 0x80
    b       irq_common
    ventry 6
    ventry 7
    ventry 8
    ventry 9
    ventry 10
    ventry 11
    ventry 12
    ventry 13
    ventry 14
    ventry 15

    .balign 4
exception_common:
    bl      exception_entry
    b       .
    // IRQ taken at EL1: save, call the Rust handler, restore, and return.
irq_common:
    save_all
    bl      irq_entry
    restore_all

    // Synchronous exception at EL1. An `svc #0` (EC 0x15) is a Linux syscall from musl or
    // BoringSSL: x8 holds the number and x0-x5 the arguments. It is dispatched to
    // `quack_syscall` (quack-shim), the result replaces the saved x0, and every other
    // register is restored. ELR_EL1 already points past the `svc`. Anything else is a fault.
sync_current:
    // Emergency stack switch (mirrors `percpu::danger_core`). Runs before `save_all`, which
    // would push 800 bytes onto an exhausted stack. SP_EL0 and TPIDRRO_EL0 hold x0 and x1
    // as scratch; the kernel has no EL0 code and uses neither. An `svc` never takes this
    // path, so a fault inside a syscall frame is still caught on re-entry.
    msr     sp_el0, x0
    mrs     x0, esr_el1
    lsr     x0, x0, #26
    cmp     x0, #0x15
    b.eq    .Lsync_normal_x0
    msr     tpidrro_el0, x1
    adrp    x0, __stack_start
    add     x0, x0, :lo12:__stack_start
    mov     x1, sp
    sub     x1, x1, x0                    // off = sp - __stack_start (wraps below the area)
    mov     x0, #({max_cores} * {stack_size})
    cmp     x1, x0
    b.hs    .Lsync_normal_x1              // outside the stack area
    and     x0, x1, #({stack_size} - 1)   // offset within the slot (STACK_SIZE is a power of two)
    subs    x0, x0, #((({guard_size} + {danger_margin}) >> 12) << 12)
    b.lo    .Lsync_danger                 // below one whole-page part of the threshold
    cmp     x0, #(({guard_size} + {danger_margin}) & 0xfff)
    b.hs    .Lsync_normal_x1
.Lsync_danger:
    mov     x0, #{stack_size}
    udiv    x1, x1, x0                    // core = off / STACK_SIZE
    add     x1, x1, #1
    mov     x0, #{estack_size}
    mul     x1, x1, x0
    adrp    x0, __estack_start
    add     x0, x0, :lo12:__estack_start
    add     x0, x0, x1                    // estack_top(core)
    mov     sp, x0
    mov     x0, #4
    b       exception_common              // fatal path: does not return, no registers kept
.Lsync_normal_x1:
    mrs     x1, tpidrro_el0
.Lsync_normal_x0:
    mrs     x0, sp_el0
    save_all
    mrs     x9, esr_el1
    lsr     x9, x9, #26
    cmp     x9, #0x15
    b.ne    2f
    // `save_all` reused x0 and x1 for ELR and SPSR; reload the arguments.
    ldp     x0, x1, [sp, #0]
    mov     x6, x5
    mov     x5, x4
    mov     x4, x3
    mov     x3, x2
    mov     x2, x1
    mov     x1, x0
    mov     x0, x8
    bl      quack_syscall
    str     x0, [sp, #0]
    restore_all
2:  mov     x0, #4
    b       exception_common
"#,
    stack_size = const STACK_SIZE,
    guard_size = const GUARD_SIZE,
    danger_margin = const DANGER_MARGIN,
    estack_size = const ESTACK_SIZE,
    max_cores = const MAX_CORES,
);

/// Reads the dense core id from `TPIDR_EL1`, or 0 before per-core setup.
pub(crate) fn current_core() -> usize {
    let p: usize;
    // SAFETY: reading TPIDR_EL1 has no side effects.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) p, options(nomem, nostack, preserves_flags)) };
    if p == 0 {
        0
    } else {
        // SAFETY: `setup_core` stores a pointer to a `'static` `PerCpu`.
        unsafe { (*(p as *const crate::percpu::PerCpu)).id }
    }
}

/// The dense core id once `setup_core` has stored `TPIDR_EL1` and set `PerCpu::online`, else `None`.
///
/// Unlike [`current_core`], a core that has not finished `setup_core` gets `None`, so its early
/// allocations go to the buddy instead of sharing core 0's cache.
pub(crate) fn online_core() -> Option<usize> {
    let p: usize;
    // SAFETY: reading TPIDR_EL1 has no side effects.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) p, options(nomem, nostack, preserves_flags)) };
    if p == 0 {
        return None;
    }
    // SAFETY: `setup_core` stores a pointer to a `'static` `PerCpu`.
    let slot = unsafe { &*(p as *const crate::percpu::PerCpu) };
    slot.online.load(core::sync::atomic::Ordering::Acquire).then_some(slot.id)
}
fn setup_core(id: usize) {
    let mpidr: u64;
    // SAFETY: reading MPIDR_EL1 has no side effects.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) };
    let slot = &PERCPU[id];
    // `mpidr` is written once per core before the core is marked online. Cores
    // never share a slot, so this write does not race.
    let slot_ptr = core::ptr::from_ref(slot).cast_mut();
    // SAFETY: only core `id` writes its own slot's `mpidr`, once, during bring-up.
    unsafe { (*slot_ptr).mpidr = mpidr };
    // SAFETY: TPIDR_EL1 is reserved by the kernel for this pointer.
    unsafe {
        asm!("msr tpidr_el1, {}", in(reg) core::ptr::from_ref(slot) as usize,
             options(nomem, nostack, preserves_flags));
    }
    slot.online.store(true, core::sync::atomic::Ordering::Release);
}

fn counter() -> (u64, u64) {
    let (cnt, freq): (u64, u64);
    // SAFETY: reading the virtual counter and its frequency has no side effects.
    unsafe {
        asm!("isb", "mrs {0}, cntvct_el0", "mrs {1}, cntfrq_el0",
             out(reg) cnt, out(reg) freq, options(nomem, nostack, preserves_flags));
    }
    (cnt, freq)
}

unsafe extern "Rust" {
    /// Application bring-up, defined by `quack-app`. Runs on the boot core after console,
    /// memory, interrupts, and PCI are ready.
    fn quack_app_init(boot_info: &'static BootInfo);
}
/// Primary core entry, called from `_start` with the stack and vectors ready.
///
/// # Safety
/// Called once by `_start` with `x0` set by the UEFI stub to a valid `BootInfo`.
#[unsafe(no_mangle)]
unsafe extern "C" fn kernel_entry(boot_info: &'static BootInfo) -> ! {
    setup_core(0);
    // SAFETY: UEFI identity-maps ACPI tables and the UART until MMU setup.
    let uart = unsafe { crate::spcr::find_spcr(boot_info.acpi_rsdp) };
    if let Some(uart) = uart {
        // SAFETY: the SPCR names a UART, which stays mapped (device memory) by `mm::init`.
        unsafe { CONSOLE.init(uart) };
    }
    // SAFETY: first call, on the boot core, with the firmware's identity-mapped RAM.
    unsafe { crate::mm::init(boot_info, uart.as_ref()) };
    crate::rng::init(boot_info);
    // SAFETY: boot core, after `mm::init` and `setup_core(0)`; ACPI memory is mapped.
    unsafe { crate::platform::init(boot_info) };
    // The application brings up the NIC, the logger, and the stats registry, and registers
    // the executor hooks. It runs before the banner, which marks the end of init.
    // SAFETY: `quack_app_init` is defined by `quack-app` with this signature, and the boot
    // information stays valid for the life of the image.
    unsafe { quack_app_init(boot_info) };
    let (cnt, freq) = counter();
    let _ = write_banner(&mut ConsoleWriter, crate::VERSION, ticks_to_micros(cnt, freq));
    // Runs the executor when the application registered hooks; otherwise idles
    // with interrupts on so the power button works.
    crate::runtime::run_boot_core()
}

/// Secondary core entry. `core` is the context id passed to PSCI `CPU_ON`.
#[unsafe(no_mangle)]
extern "C" fn secondary_entry(core: usize) -> ! {
    if core == 0 || core >= crate::percpu::MAX_CORES {
        halt();
    }
    // SAFETY: the boot core finished `mm::init` before PSCI `CPU_ON`. The MMU
    // goes on first so the Rust code below never runs with device-type data accesses.
    unsafe { crate::mm::enable_secondary() };
    setup_core(core);
    crate::platform::init_core(core);
    crate::runtime::run_core(core)
}

struct ConsoleWriter;

impl core::fmt::Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        CONSOLE.write_fmt(format_args!("{s}"));
        Ok(())
    }
}

/// Called by the vector table with the entry number in `x0`.
#[unsafe(no_mangle)]
extern "C" fn exception_entry(kind: u64) -> ! {
    let (esr, far, elr): (u64, u64, u64);
    // SAFETY: reading syndrome registers has no side effects.
    unsafe {
        asm!("mrs {}, esr_el1", "mrs {}, far_el1", "mrs {}, elr_el1",
             out(reg) esr, out(reg) far, out(reg) elr,
             options(nomem, nostack, preserves_flags));
    }
    report_and_halt(&FaultInfo { kind: VectorKind((kind & 0xF) as u8), esr, far, elr, core: current_core() })
}
