# Implementation Plan

## Overview

Add an unmapped guard page to the low end of every core's stack slot, a per-core emergency stack for the fault path, and a dedicated stack overflow report. The work is in `quack-kernel` (Rust, AArch64 assembly, linker script). Pure address math lands first with host tests. The linker, MMU, and exception vector changes follow, then a fault-injection trigger for QEMU.

## Tasks

- [x] 1. Stack layout functions in `percpu`
  - [x] 1.1 Add the layout API to `quack-kernel/src/percpu.rs`
    - Add `PAGE_SIZE`, `GUARD_SIZE`, `ESTACK_SIZE`, `DANGER_MARGIN`, and the `const` assertions on `STACK_SIZE`
    - Add `slot_base`, `guard_range`, `usable_range`, `guard_owner`, `danger_core`, and `estack_top`
    - Add `proptest` to `quack-kernel` dev-dependencies, as in `quack-mem`
    - _Requirements: 1.1, 1.2, 1.3, 1.4, 4.3, 6.1_
  - [x] 1.2 Write property test for guard layout round trip
    - **Property 1: Guard layout round trip**
    - **Validates: Requirements 1.1, 1.2, 1.4**
  - [x] 1.3 Write property test for emergency stack selection
    - **Property 5: Emergency stack selection**
    - **Validates: Requirements 4.1, 4.3, 4.4**
  - [x] 1.4 Extend the unit tests in `percpu.rs`
    - Pin `STACK_SIZE` at 256 KiB and check `stack_top(start, n) == slot_base(start, n) + STACK_SIZE`
    - _Requirements: 5.2, 5.3_

- [x] 2. Mapping plan in `memmap`
  - [x] 2.1 Add `data_segments` to `quack-kernel/src/memmap.rs`
    - Return the page-aligned, ascending segments of `[start, end)` that exclude the guard pages of all `MAX_CORES` slots
    - _Requirements: 2.1, 2.2, 2.3, 6.2_
  - [x] 2.2 Write property test for mapped segments
    - **Property 2: Mapped segments partition the data range minus guards**
    - **Validates: Requirements 2.1, 2.2, 2.3**

- [x] 3. Overflow report in `fault`
  - [x] 3.1 Add `FaultInfo::stack_overflow` and `StackOverflowReport` to `quack-kernel/src/fault.rs`
    - Classify data aborts (EC `0x24`, `0x25`) whose `FAR_EL1` lies in a guard page
    - Name the owning core, and the faulting core when it differs, plus `FAR_EL1`, `ELR_EL1`, and `ESR_EL1`
    - Make `report_and_halt` print the overflow report for a guard fault and the existing report for anything else, then halt
    - _Requirements: 3.1, 3.2, 3.3, 3.4, 3.5_
  - [x] 3.2 Write property test for overflow report content
    - **Property 3: Overflow report content**
    - **Validates: Requirements 3.1, 3.2, 3.3**
  - [x] 3.3 Write property test for non-guard faults
    - **Property 4: Non-guard faults are reported as before**
    - **Validates: Requirements 3.5**

- [x] 4. Checkpoint: host tests
  - Run `cargo test -p quack-kernel` and make sure all tests pass. Ask the user if questions arise.

- [x] 5. Integrate with the image
  - [x] 5.1 Update `quack-kernel/linker.ld`
    - Add `ESTACK_SIZE = 0x4000;` and a NOLOAD `.estacks` section after `.stacks` with `__estack_start` and `__estack_end`, before `__image_end`
    - Keep the sync comment pointing to `percpu`
    - _Requirements: 4.3_
  - [x] 5.2 Map the data range around the guards in `quack-kernel/src/mm.rs`
    - Replace the single data mapping with a loop over `data_segments`
    - After all mappings, check that every guard page is unmapped, and call `fatal` with the address and owning core if not
    - Factor the `fatal` message text into a function that a host test can call
    - _Requirements: 2.1, 2.2, 2.3, 2.4, 2.5_
  - [x] 5.3 Add the emergency stack switch to `sync_current` in `quack-kernel/src/arch.rs`
    - Before `save_all`, skip `svc` exceptions, apply the `danger_core` check in assembly, and switch to `estack_top` for the core, then branch to `exception_common` with `x0 = 4`
    - Pass `STACK_SIZE`, `GUARD_SIZE`, `DANGER_MARGIN`, `ESTACK_SIZE`, and `MAX_CORES` as `const` operands
    - Leave the `_start` and `_secondary_start` stack setup unchanged
    - _Requirements: 4.1, 4.2, 4.4, 5.3_
  - [x] 5.4 Write an example test for the mapping failure message
    - Build a `PageTableBuilder` with too few tables, run the data range mapping, and check that the message names the failing range
    - _Requirements: 2.5_

- [ ] 6. Fault injection trigger
  - [x] 6.1 Add `Trigger::StackOverflow` to `quack-kernel/src/inject.rs`
    - Name `stack-overflow`, `Expectation` with the overflow report text and `halts: true`, update `ALL`, `parse`, `name`, and the `CONFIGURED` panic message
    - Fire it from `fire_boot` with a recursive function that holds a large local array
    - Add a host test for the expectation text
    - _Requirements: 6.3_
  - [-] 6.2 Run the QEMU fault-injection tests
    - Run `cargo test -p quack-kernel --features fault-inject --test fault_inject` and confirm the `stack-overflow` case prints one report and halts
    - Boot a normal image to the banner and serve one request to check that nothing else changed
    - Boot with at least two cores and overflow a secondary core's stack, if the harness allows, to check that its guard is unmapped
    - _Requirements: 2.4, 3.4, 4.2, 5.1, 6.3_

- [~] 7. Final checkpoint
  - Run `cargo test --workspace` and make sure all tests pass. Ask the user if questions arise.

## Notes

- Tasks marked `*` are optional tests. They can be skipped for a faster path, but the properties are the main evidence that the address math is right.
- Each property test runs at least 100 cases and carries a comment `Feature: stack-guard-pages, Property N`.
- Task 6.2 needs QEMU and edk2. The existing harness reports a skip when they are missing, so a skipped run does not verify Requirements 2.4, 3.4, 4.2, and 5.1.

## Task Dependency Graph

```json
{
  "waves": [
    { "id": 0, "tasks": ["1.1", "2.1", "5.1"] },
    { "id": 1, "tasks": ["1.2", "1.3", "1.4", "2.2", "3.1", "5.2", "5.3"] },
    { "id": 2, "tasks": ["3.2", "3.3", "5.4", "6.1"] },
    { "id": 3, "tasks": ["4", "6.2"] },
    { "id": 4, "tasks": ["7"] }
  ]
}
```
