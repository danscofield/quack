# Bugfix Requirements Document

## Introduction

The QEMU fault-injection test (`quack-kernel/tests/fault_inject.rs`, feature `fault-inject`) runs five triggers. Three pass: `data-abort`, `kernel-panic`, `stack-overflow`. Two fail:

- `alloc-failure` (`allocation_failure_reports_and_halts`): the trigger requests 64 TiB (`ALLOC_FAILURE_SIZE = 1 << 46`, align 8). The kernel prints `inject: ERROR trigger returned (allocation succeeded)` instead of reporting an allocation failure and halting.
- `task-panic` (`task_panic_ends_only_the_task`): after the task panics, libunwind asserts (`Result == -1 ... UnwindCursor.hpp: isReadableAddr`), a data abort writes to address 0, and core 0 halts. The expected outcome is that only the task ends and the executor keeps running.

These two cases had never run on this machine before the harness was fixed in the `stack-guard-pages` spec. They are probably unrelated to guard pages, and this spec confirms that. The root cause of each failure is not yet known. The design lists the hypotheses and the investigation that decides between them.

Investigating needs a debugger. QEMU is started without a gdb stub in both `cargo xtask qemu` and the test harness, and the harness kills a guest after 90 seconds. Adding a gdb stub option to both is part of this spec.

## Bug Analysis

### Current Behavior (Defect)

1.1 WHEN the image is built with `QUACK_FAULT_INJECT=alloc-failure` and the boot core requests a 64 TiB allocation THEN the system prints `inject: ERROR trigger returned (allocation succeeded)` and does not print `oom size=70368744177664 align=8`

1.2 WHEN the image is built with `QUACK_FAULT_INJECT=task-panic` and a spawned task panics THEN the system aborts inside libunwind with an `isReadableAddr` assertion, takes a data abort on a write to address 0, and halts core 0 instead of printing `inject: task panic contained, executor still running`

1.3 WHEN a developer starts QEMU with `cargo xtask qemu` or through the `fault_inject` harness THEN the system offers no gdb stub option, and the harness fails the test after the 90 second boot timeout, so a guest cannot be held at reset or inspected interactively

### Expected Behavior (Correct)

2.1 WHEN the boot core requests a 64 TiB allocation (`alloc-failure` trigger) THEN the system SHALL fail the allocation, print `oom size=70368744177664 align=8`, halt the core with the guest still running and silent, and SHALL NOT print `inject: ERROR trigger returned`

2.2 WHEN a spawned task panics (`task-panic` trigger) THEN the system SHALL print `*** PANIC on core 0 (task terminated): ` with the message `injected task panic` and the `inject.rs:` location, unwind to the task boundary, print `inject: task panic contained, executor still running`, keep the executor running, and SHALL NOT print `kernel, halting` or `*** FATAL`

2.3 WHEN `cargo xtask qemu` is given `--gdb <port>` THEN the system SHALL start QEMU with a gdb stub on that TCP port and with the CPU stopped at reset (`-gdb tcp::<port> -S`), and SHALL reject a port that is not a positive 16-bit integer, naming the option

2.4 WHEN the `fault_inject` harness runs with `QUACK_GDB` set to `1` or to a port number THEN the system SHALL start QEMU with the gdb stub on port 1234 or the given port and `-S`, SHALL print the attach instructions to stderr, and SHALL NOT apply the boot timeout or the quiet-period check while a debugger session may be in progress

2.5 WHEN a developer wants to attach a debugger THEN the system SHALL provide written instructions for LLDB (`gdb-remote localhost:1234`) and `aarch64-elf-gdb` with the kernel ELF symbols, and SHALL note that early boot needs hardware breakpoints and that each vCPU appears as one thread

### Unchanged Behavior (Regression Prevention)

3.1 WHEN the `data-abort`, `kernel-panic`, or `stack-overflow` triggers run THEN the system SHALL CONTINUE TO satisfy their existing `Expectation` (same required and forbidden Console text, same halting behavior)

3.2 WHEN `cargo test -p quack-kernel` runs on the host THEN the system SHALL CONTINUE TO pass all 61 tests

3.3 WHEN `cargo test -p xtask --test qemu_smoke` runs THEN the system SHALL CONTINUE TO pass

3.4 WHEN `cargo xtask qemu` runs without `--gdb`, or the harness runs without `QUACK_GDB` THEN the system SHALL CONTINUE TO start QEMU with exactly the same arguments as before, with no `-gdb` or `-S`, and with the 90 second boot timeout and 3 second quiet check

3.5 WHEN the kernel allocates memory of ordinary size, or allocates and frees page blocks for `mmap`, `brk`, and DMA THEN the system SHALL CONTINUE TO return aligned, non-overlapping blocks and restore free capacity on free

3.6 WHEN a core's stack overflows into its guard page THEN the system SHALL CONTINUE TO print the guard-page overflow report on the emergency stack and halt, and the stack guard mapping in `mm.rs`, `memmap.rs`, and `percpu.rs` SHALL CONTINUE TO leave one unmapped guard page per core

3.7 WHEN a panic occurs on a core inside a kernel section THEN the system SHALL CONTINUE TO print the kernel panic report and halt, and a panic in a task SHALL CONTINUE TO be reported by the panic hook before unwinding starts
