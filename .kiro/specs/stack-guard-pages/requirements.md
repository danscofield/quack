# Requirements Document

## Introduction

The Quack kernel gives each core one stack slot of `STACK_SIZE` (256 KiB) in the `.stacks` section. The slots are contiguous: `.bss` sits directly below core 0's slot, and core N's slot sits directly below core N+1's. The MMU maps the whole image data range, including `.stacks`, as one read-write region. A stack overflow therefore does not fault. It silently overwrites `.bss` (core 0) or the top of the previous core's stack. An earlier QUIC/TLS handshake overran a 64 KiB stack this way.

This feature adds a guard page at the low end of every stack slot. The guard page is left unmapped, so an overflow raises a translation fault. The fault handler recognizes the fault, prints a stack overflow report, and halts the core. The guard page is carved out of the existing slot, so the linker layout and `STACK_SIZE` stay the same and the usable stack shrinks by one page.

Assumptions:
- The guard is one 4 KiB page per slot, for all `MAX_CORES` slots, whether or not the core is online.
- The guard is enforced once `mm::init` enables the MMU. Before that, the boot core runs on firmware tables, with no protection.
- Only kernel core stacks are in scope. Heap overruns and thread stacks allocated from the heap are not.
- Frames larger than one page rely on the compiler's inline stack probes to touch the guard page. A frame that jumps over a one-page guard is not detected.

## Glossary

- **Kernel**: The `quack-kernel` crate, which owns boot, per-core setup, the MMU, and exception handling.
- **Stack_Slot**: The `STACK_SIZE` byte region in `.stacks` that belongs to one core. Slot N spans `[__stack_start + N * STACK_SIZE, __stack_start + (N + 1) * STACK_SIZE)`.
- **Guard_Page**: The lowest `PAGE_SIZE` bytes of a Stack_Slot. The Kernel leaves it unmapped.
- **Usable_Stack**: The part of a Stack_Slot above its Guard_Page.
- **Memory_Manager**: The `mm` module of the Kernel, which builds the translation tables and enables the MMU.
- **Fault_Handler**: The synchronous exception path in the Kernel (`sync_current`, `exception_entry`, and `report_and_halt`).
- **Emergency_Stack**: A small per-core stack, separate from every Stack_Slot, that the Fault_Handler uses when the faulting stack pointer is unusable.
- **Stack_Overflow_Report**: The console message the Fault_Handler prints for a fault on a Guard_Page.
- **Stack_Layout**: The pure functions in `percpu` that compute Stack_Slot, Guard_Page, and Usable_Stack addresses from the start of the stack area.

## Requirements

### Requirement 1: Guard page layout

**User Story:** As a kernel developer, I want the guard page location defined in one place, so that the linker, the memory manager, and the fault handler agree on it.

#### Acceptance Criteria

1. THE Stack_Layout SHALL define the Guard_Page of core N as `[stack_start + N * STACK_SIZE, stack_start + N * STACK_SIZE + PAGE_SIZE)`.
2. THE Stack_Layout SHALL define the Usable_Stack of core N as the Stack_Slot of core N without its Guard_Page.
3. THE Kernel SHALL fail to compile IF `STACK_SIZE` is not a multiple of `PAGE_SIZE` or is not larger than `PAGE_SIZE`.
4. THE Stack_Layout SHALL return the core index for any address inside a Guard_Page, and no core index for any other address.

### Requirement 2: Unmapped guard pages

**User Story:** As a kernel developer, I want every stack slot to have an unmapped guard page, so that an overflow faults instead of corrupting neighboring memory.

#### Acceptance Criteria

1. WHEN the Memory_Manager builds the translation tables, THE Memory_Manager SHALL leave the Guard_Page of every one of the `MAX_CORES` Stack_Slots unmapped.
2. WHEN the Memory_Manager builds the translation tables, THE Memory_Manager SHALL map every page of each Usable_Stack as read-write and non-executable.
3. WHEN the Memory_Manager builds the translation tables, THE Memory_Manager SHALL map every other page of the kernel image exactly as it did before this feature.
4. WHEN a secondary core enables its MMU, THE Kernel SHALL give that core the same translation tables, so its Guard_Page is unmapped too.
5. IF the Memory_Manager cannot build the mapping around a Guard_Page, THEN THE Memory_Manager SHALL print a fatal message that names the failing range and halt.

### Requirement 3: Stack overflow report

**User Story:** As an operator, I want a clear message when a stack overflows, so that I can tell it apart from other faults.

#### Acceptance Criteria

1. IF a data access faults at an address inside a Guard_Page, THEN THE Fault_Handler SHALL print a Stack_Overflow_Report.
2. THE Stack_Overflow_Report SHALL name the core that owns the Guard_Page, the faulting address, and the program counter of the faulting instruction.
3. IF the fault address is in the Guard_Page of a core other than the faulting core, THEN THE Stack_Overflow_Report SHALL name both the owning core and the faulting core.
4. WHEN the Fault_Handler has printed a Stack_Overflow_Report, THE Fault_Handler SHALL halt the faulting core.
5. IF a fault address is outside every Guard_Page, THEN THE Fault_Handler SHALL print the same report as before this feature.

### Requirement 4: Reporting on an exhausted stack

**User Story:** As an operator, I want the overflow report to appear even though the stack is already exhausted, so that the core does not loop in silence.

#### Acceptance Criteria

1. WHILE the stack pointer lies inside a Guard_Page or below the Usable_Stack of its core, THE Fault_Handler SHALL run on the Emergency_Stack of the faulting core.
2. WHEN the Fault_Handler runs on the Emergency_Stack, THE Fault_Handler SHALL print the Stack_Overflow_Report without a nested fault.
3. THE Kernel SHALL reserve one Emergency_Stack for each of the `MAX_CORES` cores, outside every Stack_Slot.
4. WHILE the stack pointer lies inside the Usable_Stack, THE Fault_Handler SHALL keep running on the faulting core's own stack.

### Requirement 5: No change to normal operation

**User Story:** As a kernel developer, I want normal operation unchanged, so that the guard page costs nothing but one page per core.

#### Acceptance Criteria

1. WHILE every core uses no more than its Usable_Stack, THE Kernel SHALL boot to the banner and serve requests with the same behavior as before this feature.
2. THE Kernel SHALL keep `STACK_SIZE` at 256 KiB, so the Usable_Stack is 4 KiB smaller than the former Stack_Slot.
3. WHEN a core starts, THE Kernel SHALL set that core's initial stack pointer to the top of its Stack_Slot.

### Requirement 6: Testability

**User Story:** As a kernel developer, I want to test the guard page logic on the host and in QEMU, so that regressions are caught in CI.

#### Acceptance Criteria

1. THE Stack_Layout SHALL be testable on the host without AArch64 hardware.
2. THE Memory_Manager SHALL expose the list of unmapped ranges it computes for the stack area as a pure function, testable on the host.
3. WHERE the Kernel is built with the `fault-inject` feature, THE Kernel SHALL offer a `stack-overflow` trigger that overflows the boot core's stack, so that a QEMU test can check the Stack_Overflow_Report.
