# Design Document

## Overview

Each core's stack slot (256 KiB, contiguous in `.stacks`) gets an unmapped guard page at its low end. A stack overflow then raises a translation fault instead of overwriting `.bss` or the previous core's stack. The fault path recognizes a fault inside a guard page and prints a dedicated overflow report.

Key decisions:

1. **Carve the guard out of the slot.** `STACK_SIZE` and the linker layout stay the same. Usable stack drops from 256 KiB to 252 KiB. Core 0's guard sits directly above `.bss`, so it protects the region that the earlier overflow corrupted.
2. **Leave the pages unmapped instead of adding an unmap API.** `mm::init` already maps the image data range with `PageTableBuilder::map`, which only adds mappings. The data range is mapped in segments that skip the guard pages. `PageTableBuilder` does not change.
3. **A separate emergency stack for the fault path.** The exception vectors run on the faulting stack. After an overflow, `sync_current` would push 800 bytes onto the guard page and fault again, and nothing would print. A per-core emergency stack in a new `.estacks` section avoids this. It is used only when the stack pointer is near the bottom of its slot and the exception is not an `svc`.
4. **Classify by fault address, not stack pointer.** The stack pointer decides only which stack the handler runs on. The report type depends on `FAR_EL1`. A wrong stack choice therefore cannot mislabel a fault.
5. **Pure functions for all address math.** Slot, guard, danger zone, emergency stack, and mapped segments are `const fn` or plain functions with no hardware access. They run on the host, and property tests cover them. The assembly mirrors the danger zone check, and a QEMU test covers that mirror.

Out of scope: heap overruns, thread stacks allocated from the heap, and protection before `mm::init` enables the MMU (the boot core runs on firmware tables until then). A frame larger than the guard that skips over it without a probe is not caught.

## Architecture

```mermaid
flowchart TD
    subgraph Layout["percpu (pure)"]
        L1[guard_range / usable_range]
        L2[guard_owner]
        L3[danger_core]
        L4[estack_top]
    end
    subgraph Map["mm::init"]
        M1[memmap::data_segments]
        M2[map_or_die per segment]
        M3[post-check: guards unmapped]
    end
    subgraph Fault["exception path"]
        F1["sync_current prologue (asm)"]
        F2[exception_entry]
        F3["fault::report_and_halt"]
        F4[StackOverflowReport]
    end
    L1 --> M1
    M1 --> M2 --> M3
    L3 -. mirrored by .-> F1
    L4 -. mirrored by .-> F1
    F1 -->|"switch to emergency stack"| F2
    F2 --> F3
    L2 --> F3
    F3 -->|"FAR in a guard"| F4
```

Memory layout after this change (not to scale):

```text
 __stack_start
 |  slot 0: [guard 4K][........ usable ........]
 |  slot 1: [guard 4K][........ usable ........]
 |  ...
 |  slot 191
 __stack_end == __estack_start
 |  estack 0 (16K) | estack 1 (16K) | ... | estack 191
 __estack_end == __image_end
```

`.bss` ends directly below slot 0's guard page.

## Components and Interfaces

### `quack-kernel/linker.ld`

- Add `ESTACK_SIZE = 0x4000;` next to `MAX_CORES` and `STACK_SIZE`.
- Add a `.estacks (NOLOAD) : ALIGN(4K)` section after `.stacks`, `MAX_CORES * ESTACK_SIZE` bytes, with symbols `__estack_start` and `__estack_end`. `__image_end` follows it. The section is NOLOAD, so it costs 3 MiB of address space and no file size.

### `quack-kernel/src/percpu.rs` (pure layout)

```rust
pub const PAGE_SIZE: usize = 4096;
pub const GUARD_SIZE: usize = PAGE_SIZE;
/// Emergency stack size. Matches `ESTACK_SIZE` in `linker.ld`.
pub const ESTACK_SIZE: usize = 0x4000;
/// A sync exception taken with SP below `guard_end + DANGER_MARGIN` runs on the emergency
/// stack. Covers the 800 byte `save_all` frame plus slack.
pub const DANGER_MARGIN: usize = 1024;

const _: () = assert!(STACK_SIZE % PAGE_SIZE == 0 && STACK_SIZE > GUARD_SIZE + DANGER_MARGIN);
const _: () = assert!(STACK_SIZE.is_power_of_two() && ESTACK_SIZE % 16 == 0);

pub const fn slot_base(stack_start: usize, core: usize) -> usize;
pub const fn guard_range(stack_start: usize, core: usize) -> Range<usize>;
pub const fn usable_range(stack_start: usize, core: usize) -> Range<usize>;
/// Core whose guard page contains `addr`.
pub const fn guard_owner(stack_start: usize, addr: usize) -> Option<usize>;
/// Core whose slot has `sp` inside its guard page or its danger margin. This is the
/// check that `sync_current` repeats in assembly.
pub const fn danger_core(stack_start: usize, sp: usize) -> Option<usize>;
pub const fn estack_top(estack_start: usize, core: usize) -> usize;
```

`stack_top` is unchanged. `danger_core` computes `off = sp - stack_start` (wrapping), returns `None` if `off >= MAX_CORES * STACK_SIZE`, and otherwise `Some(off / STACK_SIZE)` when `off % STACK_SIZE < GUARD_SIZE + DANGER_MARGIN`. A stack pointer exactly at a slot's top reads as position 0 of the next slot. That makes the handler use the emergency stack when it did not need to, which is harmless because classification does not depend on it, and no exception can occur with an empty stack.

The `const` assertions cover Requirement 1.3.

### `quack-kernel/src/memmap.rs` (pure mapping plan)

```rust
/// `[start, end)` minus the guard pages of all `MAX_CORES` slots, as page-aligned,
/// ascending, non-empty segments.
pub fn data_segments(start: u64, end: u64, stack_start: u64) -> impl Iterator<Item = (u64, u64)>;
```

`start` and `end` are the page-aligned bounds of the image data range, so the caller passes `__data_start` and `__image_end`. Guards outside the range are ignored. Two guards never touch, since each slot has `STACK_SIZE - GUARD_SIZE` bytes between them.

### `quack-kernel/src/mm.rs`

- Replace the single `map_or_die(&mut b, data, image_end - data, Perm::RW, ...)` with a loop over `data_segments(data, image_end, __stack_start)`. The "what" string names the segment (`"kernel data"`), and `map_or_die` already prints the failing range (Requirement 2.5).
- After all mappings, assert for each core that `b.descriptor(guard.start).is_none()`. A guard that was mapped by another path (for example, a usable region that overlaps the image) is a fatal error, so the guarantee does not depend on the memory map.
- Secondary cores load the same root (`enable_secondary`), so no change is needed there (Requirement 2.4).
- Table pool sizing is unchanged. Leaving pages unmapped never adds tables, because the same level-3 tables cover the range.

### `quack-kernel/src/arch.rs` (assembly)

`sync_current` gets a prologue before `save_all`. It uses `SP_EL0` as a scratch register, which is free because the kernel runs on `SP_EL1` and has no EL0 code.

```text
sync_current:
    msr   sp_el0, x0              // stash x0
    mrs   x0, esr_el1
    lsr   x0, x0, #26
    cmp   x0, #0x15               // svc: normal path, a nested fault is caught below
    b.eq  normal
    // off = sp - __stack_start ; in stack area?
    // (off % STACK_SIZE) < GUARD_SIZE + DANGER_MARGIN ?   (STACK_SIZE is a power of two)
    // no  -> normal
    // yes -> core = off / STACK_SIZE
    //        sp = __estack_start + (core + 1) * ESTACK_SIZE
    //        x0 = #4 ; b exception_common
normal:
    mrs   x0, sp_el0              // restore x0
    save_all ...                  // existing code
```

Details left to implementation: scratch use of one more register through `SP_EL0` swaps, and `STACK_SIZE`, `GUARD_SIZE`, `DANGER_MARGIN`, `ESTACK_SIZE`, `MAX_CORES` passed as `const` operands to `global_asm!` (as `stack_size` is today). The fatal path never returns, so it does not preserve registers.

A fault inside `irq_common`'s `save_all` or inside `quack_syscall` frames reaches `sync_current` with SP in the guard page. It is diverted by the same check. The report then shows a PC inside the vector, not the code that consumed the stack. The faulting address and owning core are still correct.

### `quack-kernel/src/fault.rs`

```rust
/// Display wrapper chosen by `report_and_halt`.
pub struct StackOverflowReport<'a> { info: &'a FaultInfo, owner: usize }

impl FaultInfo {
    /// Owner core when this is a data abort whose FAR lies in a guard page.
    pub fn stack_overflow(&self, stack_start: usize) -> Option<usize>;
}
```

`report_and_halt` calls `stack_overflow(__stack_start)`. On `Some(owner)` it prints the overflow report, otherwise the existing `Display` output. The overflow report:

```text
*** FATAL: stack overflow on core 0 (guard page of core 0 hit)
    FAR_EL1 = 0x0000000040a3f000 (guard page)
    ELR_EL1 = 0x0000000040203a14
    ESR_EL1 = 0x0000000096000047
    halting core 0
```

When the owner differs from the faulting core, the first line reads `stack overflow on core 3 (guard page of core 2 hit)`, so both are named (Requirement 3.3). Only data aborts (EC `0x24`, `0x25`) are classified; the access that overflows a stack is always a data access.

### `quack-kernel/src/inject.rs`

Add `Trigger::StackOverflow` (`"stack-overflow"`). `fire_boot` calls a function that recurses with a large local array and `core::hint::black_box` until the guard page faults. The `Expectation` requires `"*** FATAL: stack overflow on core 0"`, `"(guard page of core 0 hit)"`, `"halting core 0"`, and forbids `SURVIVED_HALT`; `halts: true`. The `CONFIGURED` panic message lists the new name. The QEMU test in `tests/fault_inject.rs` already iterates `Trigger::ALL`.

## Data Models

| Item | Definition |
| --- | --- |
| Slot N | `[__stack_start + N * STACK_SIZE, + STACK_SIZE)` |
| Guard N | First `GUARD_SIZE` (4096) bytes of slot N, unmapped |
| Usable N | Slot N minus Guard N, mapped `RW`, `PXN`, `UXN` |
| Danger zone N | Guard N plus the next `DANGER_MARGIN` (1024) bytes |
| Emergency stack N | `[__estack_start + N * ESTACK_SIZE, + ESTACK_SIZE)`, 16 KiB, mapped `RW` as part of the data range |
| `StackOverflowReport` | `{ info: &FaultInfo, owner: usize }`, formatting only |

No persistent state is added.

## Error Handling

- **Mapping failure around a guard:** `map_or_die` prints `FATAL: cannot map kernel data <start>+<len>: <error>` and halts (Requirement 2.5).
- **Guard found mapped after table build:** `fatal` prints the guard address and owning core, then halts.
- **Overflow:** report printed on the emergency stack, core halts. Other cores keep running. This matches the existing fault policy.
- **Emergency stack itself overflows:** not guarded. The report path is short and uses well under 16 KiB. If this proves wrong, a guard can be added to the emergency stacks with the same functions.
- **Overflow before `mm::init`:** unprotected, as stated in the Overview.

## Testing Strategy

Property-based tests use `proptest` (already a dev-dependency elsewhere in the workspace, to be added to `quack-kernel`) with at least 100 cases each, tagged `Feature: stack-guard-pages, Property N`. Each test targets one design property. The rest use example tests, a smoke check, or QEMU.

| Requirement | Strategy |
| --- | --- |
| 1.1, 1.2, 1.4 | Property 1 |
| 1.3 | Compile-time assertion (smoke) |
| 2.1, 2.2, 2.3 (data range) | Property 2; booting under QEMU checks permissions and the rest of the image |
| 2.4 | QEMU with `-smp 2` or more; secondary core hits its own guard |
| 2.5 | Example: `PageTableBuilder` with a too-small pool; check that the fatal message names the range (message builder factored out of `fatal`) |
| 3.1, 3.2, 3.3 | Property 3 |
| 3.4, 4.2 | QEMU with the `stack-overflow` trigger: report printed once, no repeated fault output, guest stays up |
| 3.5 | Property 4 |
| 4.1, 4.4 | Property 5 for the pure check; the QEMU trigger covers the assembly mirror |
| 4.3 | Property 5 (disjointness) |
| 5.1 | QEMU boot to banner and one request (existing integration run) |
| 5.2 | Existing `stacks_are_disjoint_and_ordered` test, extended to pin `STACK_SIZE` |
| 5.3 | Example: `stack_top(start, n) == slot_base(start, n) + STACK_SIZE` |
| 6.1, 6.2 | Smoke: the functions are `no_std`-compatible pure code and run under `cargo test` |
| 6.3 | `Trigger::StackOverflow` expectation test on the host plus the QEMU run |

## Correctness Properties

### Property 1: Guard layout round trip

*For any* `stack_start` and any core index below `MAX_CORES`, `guard_range` is the first `GUARD_SIZE` bytes of the slot, `usable_range` is the rest of the slot, the two ranges are adjacent and disjoint, and `guard_owner` returns that core for every address in `guard_range` and `None` for every address in `usable_range`. *For any* address, `guard_owner` returns `Some(n)` only if the address lies in `guard_range(n)`.

**Validates: Requirements 1.1, 1.2, 1.4**

### Property 2: Mapped segments partition the data range minus guards

*For any* page-aligned `stack_start` and any page-aligned data range, the segments from `data_segments` are page-aligned, ascending, non-empty, and pairwise disjoint. No segment intersects any guard page of the `MAX_CORES` slots. Every page of the range that is not in a guard page lies in exactly one segment.

**Validates: Requirements 2.1, 2.2, 2.3**

### Property 3: Overflow report content

*For any* data abort `FaultInfo` whose `FAR_EL1` lies in the guard page of core `o` and any faulting core `c`, the report contains the text `stack overflow`, the number `o`, the faulting address, and the `ELR_EL1` value. When `c != o`, the report also contains `c`.

**Validates: Requirements 3.1, 3.2, 3.3**

### Property 4: Non-guard faults are reported as before

*For any* `FaultInfo` whose `FAR_EL1` lies outside every guard page, or whose exception class is not a data abort, `stack_overflow` returns `None`, and the printed report equals the existing `FaultInfo` display output.

**Validates: Requirements 3.5**

### Property 5: Emergency stack selection

*For any* `stack_start` and stack pointer, `danger_core` returns `Some(n)` exactly when the stack pointer lies in slot `n` at an offset below `GUARD_SIZE + DANGER_MARGIN`, and returns `None` for every stack pointer at or above that offset in its slot and for every stack pointer outside the stack area. *For any* two distinct cores, their emergency stacks are disjoint, and every emergency stack lies outside the stack area.

**Validates: Requirements 4.1, 4.3, 4.4**
