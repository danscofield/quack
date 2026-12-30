/* Kernel image layout. Passed by `cargo xtask build` as `-C link-arg=-Tquack-kernel/linker.ld`.
 *
 * The image is linked at a fixed address, 2 MiB above the start of RAM on
 * Graviton Nitro instances. The UEFI stub loads each PT_LOAD segment at its
 * physical address and jumps to `_start` with `x0 = &BootInfo`.
 *
 * Section boundaries are page aligned so `.text` (r-x), `.rodata` (r--), and
 * `.data`/`.bss` (rw-) can be mapped with distinct permissions (W^X).
 * Symbols are consumed by the MMU setup.
 */
ENTRY(_start)

/* Keep in sync with `quack_kernel::percpu::{MAX_CORES, STACK_SIZE, ESTACK_SIZE}`. */
MAX_CORES  = 192;
STACK_SIZE = 0x40000;
ESTACK_SIZE = 0x4000;

/* Load address. `cargo xtask build` overrides it with `--defsym=__kernel_base=...` for QEMU,
 * where edk2's own allocations occupy the low RAM that Nitro leaves free. */
SECTIONS
{
    . = DEFINED(__kernel_base) ? __kernel_base : 0x40200000;
    __image_start = .;

    .text : ALIGN(4K) {
        __text_start = .;
        KEEP(*(.text.boot))
        *(.text .text.*)
        __text_end = .;
    }

    .rodata : ALIGN(4K) {
        __rodata_start = .;
        *(.rodata .rodata.*)
    }
    /* Unwind tables, read-only. Each gets its own output section: inside `.rodata`, lld points
     * PT_GNU_EH_FRAME at the start of `.rodata` and `eh_frame_ptr` and the FDE table at the
     * wrong addresses. `quack-app` reports the header to libunwind through a synthetic
     * program header table. */
    .eh_frame_hdr : {
        __eh_frame_hdr_start = .;
        *(.eh_frame_hdr)
        __eh_frame_hdr_end = .;
    }
    .eh_frame : { KEEP(*(.eh_frame)) }
    .gcc_except_table : { *(.gcc_except_table .gcc_except_table.*) }
    /* Thread-local storage template. `.tdata` is only copied from, so it sits with the
     * read-only data; `.tbss` takes no address space. `quack-app` builds one block per core. */
    .tdata : {
        __tdata_start = .;
        *(.tdata .tdata.*)
        __tdata_end = .;
    }
    .tbss : {
        *(.tbss .tbss.*)
        *(.tcommon)
    }
    __tls_file_size = SIZEOF(.tdata);
    __tls_mem_size = SIZEOF(.tdata) + SIZEOF(.tbss);
    __tls_align = MAX(ALIGNOF(.tdata), ALIGNOF(.tbss));
    . = ALIGN(4K);
    __rodata_end = .;

    .data : ALIGN(4K) {
        __data_start = .;
        *(.data .data.*)
        *(.got .got.*)
        __data_end = .;
    }

    .bss (NOLOAD) : ALIGN(4K) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    /* One stack per core, core N uses [__stack_start + N*STACK_SIZE, +STACK_SIZE). */
    .stacks (NOLOAD) : ALIGN(4K) {
        __stack_start = .;
        . += MAX_CORES * STACK_SIZE;
        __stack_end = .;
    }
    /* One emergency stack per core, core N uses [__estack_start + N*ESTACK_SIZE, +ESTACK_SIZE). */
    .estacks (NOLOAD) : ALIGN(4K) {
        __estack_start = .;
        . += MAX_CORES * ESTACK_SIZE;
        __estack_end = .;
    }

    . = ALIGN(4K);
    __image_end = .;

    /DISCARD/ : { *(.comment) *(.note.*) }
}
