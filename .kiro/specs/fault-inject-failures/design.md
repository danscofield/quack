# Fault-Inject Failures Bugfix Design

## Overview

Two of the five QEMU fault-injection cases fail: `alloc-failure` and `task-panic`. The root cause of neither is confirmed. This design records what reading the source already settles, lists the remaining hypotheses in order of likelihood, and puts a debugger-based investigation ahead of any fix. The fix is chosen from the candidates below once the investigation confirms or refutes them.

Debugger support is built first because the investigation needs it: `cargo xtask qemu --gdb <port>` and an opt-in `QUACK_GDB` variable in the `fault_inject` harness start QEMU with a gdb stub and the CPU halted at reset.

The fix must stay small. The `Expectation` text in `inject.rs`, the guard-page mapping, and the passing triggers do not change.

## Glossary

- **Bug_Condition (C)**: A fault-injection run of `alloc-failure` or `task-panic`, or a request for a debugger session that the tooling cannot satisfy.
- **Property (P)**: The run meets the trigger's `Expectation` in `quack-kernel/src/inject.rs`, or QEMU starts with a gdb stub.
- **Preservation**: Behavior of the other three triggers, host tests, `qemu_smoke`, and `qemu_args` without `--gdb` that must not change.
- **`fire_boot`**: Function in `quack-kernel/src/inject.rs` (target module) that fires `alloc-failure` and the other boot-core triggers.
- **`fire_in_task`**: Function in `inject.rs` that spawns the panicking task for `task-panic`.
- **`PageAllocator::order_for`**: Function in `quack-mem/src/lib.rs` that maps a size and alignment to a buddy order. Returns `None` for orders at or above `ORDERS` (32).
- **`alloc_error`**: Hook in `quack-kernel/src/mm.rs`, installed by `mm::init` through `std::alloc::set_alloc_error_hook`. Prints `oom size=… align=…` and halts.
- **Shim**: `quack-shim`, which implements the Linux syscalls that musl and libunwind call. Unknown syscalls return `-ENOSYS`.
- **libunwind**: LLVM libunwind in the toolchain's `self-contained` directory. It unwinds Rust panics.
- **`qemu_args`**: Function in `xtask/src/qemu.rs` that builds the QEMU argument list.

## Bug Details

### Bug Condition

`alloc-failure`: the trigger calls `alloc::alloc::alloc(Layout 2^46, align 8)` and takes the null branch to `handle_alloc_error`. The unfixed image instead reaches the line after the null check, so either the call returned non-null, or the null check was folded away, or `handle_alloc_error` did not run the hook.

`task-panic`: the panic hook prints the report, then the unwinder starts walking frames. It calls `isReadableAddr`, an assertion fails, and the resulting abort ends in a write to address 0.

**Formal Specification:**
```
FUNCTION isBugCondition(X)
  INPUT: X of type FaultInjectRun   // trigger, image build, optional debugger request
  OUTPUT: boolean

  RETURN (X.trigger = AllocFailure AND X.requestSize = 2^46)
      OR (X.trigger = TaskPanic AND X.panicInSpawnedTask)
      OR (X.debuggerRequested AND NOT X.gdbStubAvailable)
END FUNCTION
```

```
FUNCTION expectedBehavior(result)
  INPUT: result of type FaultInjectOutcome
  OUTPUT: boolean

  RETURN CASE result.trigger OF
    AllocFailure: console contains "oom size=70368744177664 align=8"
                  AND console NOT contains "inject: ERROR trigger returned"
                  AND halted(result)
    TaskPanic:    console contains "*** PANIC on core 0 (task terminated): "
                  AND console contains "injected task panic"
                  AND console contains "inject: task panic contained, executor still running"
                  AND console NOT contains "*** FATAL"
                  AND executorRunning(result)
    Debugger:     qemuArgs contains "-gdb tcp::<port>" AND qemuArgs contains "-S"
  END CASE
END FUNCTION
```

### Examples

- `alloc-failure`: expected `oom size=70368744177664 align=8`, then silence. Actual `inject: ERROR trigger returned (allocation succeeded)`.
- `task-panic`: expected `*** PANIC on core 0 (task terminated): …injected task panic…` then `inject: task panic contained, executor still running`. Actual: the panic report, then an `isReadableAddr` assertion from libunwind, then `*** FATAL` data abort with `FAR_EL1 = 0x0`, then `halting core 0`. (The exact captured transcript is recorded by task 1.)
- Debugger: `cargo xtask qemu --gdb 1234` should run QEMU with `-gdb tcp::1234 -S`. Today it fails with `unknown option --gdb`.
- Edge: `--gdb 0` and `--gdb 99999` must be rejected with a message naming `--gdb`.

## Expected Behavior

### Preservation Requirements

**Unchanged Behaviors:**
- `data-abort`, `kernel-panic`, and `stack-overflow` cases pass with their current `Expectation`.
- The 61 host tests in `cargo test -p quack-kernel` pass, including the allocator tests in `quack-mem` and the `inject.rs` expectation tests.
- `cargo test -p xtask --test qemu_smoke` passes.
- `qemu_args` without a gdb port returns the same list as today. The harness without `QUACK_GDB` uses the same QEMU arguments, 90 second boot timeout, and 3 second quiet check.
- Stack guard pages: one unmapped page at the low end of each core's slot, emergency stack for guard hits.
- Normal allocation, `mmap`, `brk`, and DMA behavior.

**Scope:**
Everything except the `alloc-failure` trigger path, the unwind path of a task panic, and the new debugger options is outside the fix. This includes the other triggers, the executor, networking, page-table construction, and the panic hook's text.

## Hypothesized Root Cause

### Confirmed by reading the source

These facts come from reading the code; none was observed at run time.

- `PageAllocator::alloc(2^46, 8)` returns `None`. `order_for` computes `div_ceil(2^46, 64) = 2^40`, whose order is 40, and `order < ORDERS` (32) is false. The size check exists, and nothing truncates the size. The largest request the allocator can satisfy is `64 << 31` bytes (128 GiB), far above 1 GiB of RAM, so 64 TiB fails by a wide margin. `Heap::alloc` converts `None` to a null pointer.
- The allocator is a buddy allocator over regions of real RAM. It has no lazy commit or overcommit. Shim `mmap` and `brk` also go through `alloc_pages`.
- `Layout::from_size_align(1 << 46, 8)` is valid (the limit is `isize::MAX`), so the `unwrap_or(Layout::new::<u8>())` fallback is not taken. A fallback would turn the request into a successful 1 byte allocation, so this is worth one check in the debugger.
- `alloc_error` prints `oom size={} align={}` and calls `halt()`. It is installed at the end of `mm::init`. `handle_alloc_error` is `-> !`, so if it is called, the `SURVIVED_HALT` line cannot print.
- Together: if the trigger executed `alloc` and tested for null, the image would print `oom …`. The `SURVIVED_HALT` line therefore means the null branch was not taken, even though the allocator logic returns null. (Whether `oom …` also appeared before the error line is not recorded in the report; task 1 captures it.)
- `.eh_frame_hdr`, `.eh_frame`, and `.gcc_except_table` are placed in `.rodata` by `linker.ld`. `mm::init` maps `[__rodata_start, __rodata_end)` read-only. The stack guard changes only touch `.stacks` (guard pages) and add `.estacks`, which lies inside the data range. Neither changes the `.rodata` mapping.
- The shim handles `MADVISE`, `MPROTECT`, `SIGALTSTACK`, `RT_SIGACTION`, and a few more. It has no `msync` (syscall 227), no `mincore`, and no `rt_tgsigqueueinfo` or `tkill`. Any unlisted syscall returns `-ENOSYS`.
- `grep` of the repo finds no `dl_iterate_phdr`, `__register_frame`, or `__eh_frame_start` definitions. How libunwind locates `.eh_frame` is therefore decided by musl and the toolchain, and is not visible in this repo.

### Confirmed cause for `alloc-failure` (task 3.2)

Hypothesis 1 is confirmed by disassembly of the release kernel ELF (see `investigation.md`). `fire_boot` compiles to 15 straight-line instructions with no `__rust_alloc` call, no null branch, and no `handle_alloc_error`; it only calls `Console::write_fmt` to print `inject: ERROR trigger returned (allocation succeeded)`. LLVM treats the allocation as infallible, folds `is_null()` to false, and removes the unused allocation. `mm::init` (and so the error hook) runs before `run_boot_core` and `fire_boot`, `Layout::from_size_align` is valid, and the allocator is never called, so hypotheses 2, 3, and 4 are ruled out. The fix is to `black_box` the layout and the returned pointer in the `AllocFailure` arm.

The original hypotheses follow for reference.

### Hypotheses for `alloc-failure` (most likely first)

1. **Allocation folded by the optimizer.** The release profile uses `opt-level = 3` and `lto = true`. The trigger passes a constant layout to `alloc`, and uses the pointer only in a null check. LLVM treats `__rust_alloc` as an allocation function, so it can assume the call succeeds, fold `p.is_null()` to false, and even remove the allocation. That leaves only the `SURVIVED_HALT` print. The `data-abort` trigger is unaffected because `read_volatile` is observable. This fits all the evidence and needs no allocator bug.
2. **The trigger runs before the hook is installed or before the heap exists.** With the heap uninitialized the call also returns null, and an uninstalled hook would fall back to std's default hook, which writes to stderr and aborts. That would not print `SURVIVED_HALT`, so this is unlikely, but the call order of `mm::init` and `fire_boot` is checked.
3. **`Layout` fallback to 1 byte.** Ruled out by arithmetic above. Check once in the debugger.
4. **Allocator returns a non-null pointer.** Contradicted by reading `order_for`. Only a miscompile or a different allocator in the final link would explain it. The debugger run confirms which `__rust_alloc` is linked.

### Confirmed cause for `task-panic` (task 3.3)
Confirmed in the debugger and by static analysis (see `investigation.md`, "Investigation: `task-panic`"). The design's `msync` guess named the wrong syscall; the mechanism is the same kind of shim gap.
1. `UnwindCursor::isReadableAddr` (libunwind, `UnwindCursor.hpp:3340-3344`) calls `rt_sigprocmask` (135) with `how = ~0` and asserts `Result == -1`. The shim accepts `RT_SIGPROCMASK` and returns 0 (`quack-shim/src/lib.rs:195`), so the assertion fails inside `unw_init_local`, before any frame is unwound.
2. musl `__assert_fail` calls `abort`, whose `tkill` returns `-ENOSYS` and whose `rt_sigaction`/`rt_sigprocmask` return 0, so `SIGABRT` is never delivered and `abort` stores to address 0 (`strb wzr, [x0]` at `ELR_EL1 = 0x6021c65c`). That is the final data abort.
3. Latent second defect: `GNU_EH_FRAME` (`PT_GNU_EH_FRAME`) points at the start of `.rodata` (where `.eh_frame` sits), not at `.eh_frame_hdr`, because `linker.ld` merges both into `.rodata`. libunwind rejects a header whose first byte is not 1, so unwinding would end with no unwind info once point 1 is fixed.
Frames on the panic path all have FDEs and the frame chain is intact, so hypothesis 4 is ruled out. The fix is the shim `rt_sigprocmask` return for an invalid `how` (`-EINVAL`) plus a separate `.eh_frame_hdr` output section.
The original hypotheses follow for reference.
### Hypotheses for `task-panic` (1 and 2 confirmed in corrected form, 3 partly, 4 ruled out)

1. **`msync` is not implemented in the shim.** LLVM libunwind's `isReadableAddr` probes a page with `msync` and expects either success or `ENOMEM` for an unmapped page. The shim returns `-ENOSYS`, which `errno` shows as `ENOSYS`, so the assertion fails. This matches the assertion text and the call site. The libunwind version in the toolchain must be checked to confirm what the assertion tests.
2. **The abort is the assertion's consequence.** musl `abort()` raises `SIGABRT` (shim: `tkill` unimplemented, `rt_sigaction` ignored) and then crashes on purpose. On AArch64 that crash is a store to address 0. This matches the data abort at address 0 and makes it downstream of the assertion, as expected. The musl source confirms it.
3. **Missing or unreadable unwind tables or `.eh_frame_hdr`.** `linker.ld` places them in a mapped, readable section, so this is less likely. The check is that `--eh-frame-hdr` is passed to the linker and that `readelf` shows `.eh_frame_hdr` and a `PT_GNU_EH_FRAME` segment in the kernel ELF. If libunwind cannot find an FDE it fails differently (end of stack, then `rust_panic` abort), so this would not explain an `isReadableAddr` assertion alone.
4. **Bad frame pointer or corrupted stack when unwinding starts.** Unwinding runs on the task's stack on the boot core. This is possible if a frame has no CFI (for example hand-written assembly in the kernel). It is checked by walking frames in the debugger at the assertion.

### Relation to the stack guard pages

Expected to be unrelated, confirmed in three steps:

1. Static: the guard mapping touches `.stacks` and `.estacks` only; unwind tables sit in `.rodata`, whose mapping is unchanged.
2. Dynamic: build a scratch copy of the workspace with the guard carve-out disabled (`data_segments` returning one segment, and the guard post-check removed) and run both failing triggers. The same two failures should appear, with the same transcript. The workspace is not a git repository, so the experiment uses a copy instead of a revert.
3. Debugger: at the failing point, `x/…` on `.eh_frame` and on the stack addresses shows they are mapped and no fault is involved.

If step 2 shows a different result, this design is revised before any fix.

## Correctness Properties

Property 1: Bug Condition - Fault injection reports and debugger options

_For any_ run where the bug condition holds (isBugCondition returns true), the fixed system SHALL satisfy expectedBehavior: the `alloc-failure` run prints `oom size=70368744177664 align=8` and halts without printing `inject: ERROR trigger returned`; the `task-panic` run prints the task panic report and `inject: task panic contained, executor still running` with the executor still running and no `*** FATAL`; and a debugger request produces QEMU arguments with `-gdb tcp::<port>` and `-S`.

**Validates: Requirements 2.1, 2.2, 2.3, 2.4, 2.5**

Property 2: Preservation - Passing cases, host tests, and default tooling

_For any_ run where the bug condition does NOT hold (isBugCondition returns false), the fixed system SHALL produce the same result as the original: the `data-abort`, `kernel-panic`, and `stack-overflow` cases meet their `Expectation`, the 61 host tests and `qemu_smoke` pass, `qemu_args` without a gdb port is unchanged, the harness without `QUACK_GDB` is unchanged, and allocation, guard pages, and panic reporting behave as before.

**Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.5, 3.6, 3.7**

## Fix Implementation

### Changes Required

The first group is certain. The second and third groups are candidates, and the investigation selects among them.

**A. Debugger support (certain)**

**File**: `xtask/src/qemu.rs`

**Function**: `qemu_args`, `qemu`

1. **Option**: Add `gdb` to the allowed options of `Opts::parse` (which takes `--name value` pairs, so the form is `--gdb <port>`; 1234 is the conventional port). Validate with `parse_num::<u16>("gdb", …)`, so `0` and out-of-range values name `--gdb`.
2. **Arguments**: Add a `gdb: Option<u16>` parameter to `qemu_args`. When `Some(p)`, append `-gdb`, `tcp::<p>`, `-S`. This is the same as `-s -S` for port 1234. When `None`, the list is identical to today.
3. **Callers**: Update the call in `qemu` and the existing `args_select_machine_firmware_and_nic` test call (pass `None`).
4. **Tests**: Add `args_gdb_stub_waits_for_debugger` (with `Some(1234)`, the joined arguments contain `-gdb tcp::1234` and `-S`; with `Some(5555)` they contain `tcp::5555`; with `None` they contain neither `-gdb` nor `-S`).

**File**: `quack-kernel/tests/fault_inject.rs`

1. **Opt-in**: Add a pure function `gdb_port(var: Option<&str>) -> Result<Option<u16>, String>`: unset or empty gives `None`, `1` gives `Some(1234)`, a number 1 to 65535 gives that port, anything else is an error. Unit tests for it run with the other tests in that file.
2. **QEMU arguments**: `Guest::boot` appends `-gdb tcp::<port> -S` when a port is set, and inherits stderr so QEMU errors (for example port in use) are visible.
3. **Timeouts**: With a port set, `run_trigger` prints the attach instructions to stderr, skips the 90 second `BOOT_TIMEOUT` and the 3 second quiet-period check, and waits until the expectation is met or the guest exits. (Waiting for the expectation is still needed so the test ends when the debugged guest reaches the expected output.)
4. **Documentation**: Extend the module comment of `fault_inject.rs` with a "Debugging" section (see below). Run one trigger at a time with `-- allocation_failure_reports_and_halts`, because every run uses the same port.

**Debugging notes to document**

- Start: `QUACK_GDB=1 … cargo test -p quack-kernel --features fault-inject --test fault_inject -- --test-threads=1 allocation_failure_reports_and_halts`, or `cargo xtask qemu --gdb 1234`.
- LLDB: `lldb <kernel ELF>`, then `gdb-remote localhost:1234`. GDB: `aarch64-elf-gdb <kernel ELF>`, then `target remote :1234`. Use the kernel ELF with symbols from the cargo target directory (the exact path is confirmed in task 3.2 and written into the docs). The release profile has `debug = "line-tables-only"`, so function names and lines work, locals do not.
- Early boot: the CPU is stopped in edk2 at reset and the kernel is loaded later. A software breakpoint on a kernel address written before the loader runs is lost, so use hardware breakpoints (`hbreak _start`, or `breakpoint set --hardware -n _start` in LLDB) and continue.
- Threads: each vCPU is one thread in the stub, `-smp N` gives N threads, and thread 1 is core 0. `info threads` or `thread list` shows them.
- Only the boot core matters for these triggers, but the tests use one core except `stack-overflow` (two).

**B. `alloc-failure` fix (candidate, if hypothesis 1 is confirmed)**

**File**: `quack-kernel/src/inject.rs`

**Function**: `fire_boot`, `AllocFailure` arm

1. Make the layout opaque and the result observable so the optimizer cannot assume success: pass the layout through `core::hint::black_box` and `black_box` the returned pointer before the null check. If `black_box` is not enough, use a `Vec::<u8>::try_reserve_exact` path or call `GlobalAlloc::alloc` on `HEAP` directly, which the compiler cannot treat as `__rust_alloc`.
2. Keep `handle_alloc_error(layout)` as the failure path so the real hook in `mm.rs` is the code under test.
3. Add a host test in `quack-mem` that `PageAllocator::alloc` returns `None` for `ALLOC_FAILURE_SIZE` and for sizes at and above `GRANULE << 32`, so the size limit is pinned. This test would pass today; it documents the confirmed part.

If the investigation finds a different cause (for example the hook is installed too late), the change goes where the cause is, and this section is rewritten.

**C. `task-panic` fix (candidate, chosen after investigation)**

**File**: `quack-shim/src/lib.rs` and `quack-kernel/src/…` (platform implementation)

1. Confirmed in 3.3 (the syscall is `rt_sigprocmask`, not `msync`): in `syscall`, make `RT_SIGPROCMASK` return `-EINVAL` when `how` is not 0, 1 or 2 (libunwind passes `~0` and needs `-1` with `errno` `EINVAL`), and keep returning 0 for valid `how`. Unit tests in the shim cover `how = !0` giving `-EINVAL` and valid `how` giving 0.
2. If the unwinder then needs further syscalls or symbols (hypotheses 3 and 4), handle them as found. Each addition has a shim unit test.
3. Give `.eh_frame_hdr` its own output section in `linker.ld` (before `.eh_frame`, inside `[__rodata_start, __rodata_end)`) so `PT_GNU_EH_FRAME` covers only the header; confirm with `llvm-readelf -l` that it points at `01 1b 03 3b`.
4. `inject.rs` keeps its `Expectation`; the panic hook text does not change.

## Testing Strategy

### Validation Approach

First surface counterexamples on the unfixed code with the existing QEMU tests, then use the debugger to choose between the hypotheses, then fix and check both the fix and preservation.

Command on macOS:

```
. scripts/cross-env.sh && QUACK_CONFIG=$PWD/xtask/smoke/quack.toml \
  cargo test -p quack-kernel --features fault-inject --test fault_inject -- --test-threads=1
```

### Exploratory Bug Condition Checking

**Goal**: Surface counterexamples that demonstrate the bug BEFORE implementing the fix. Confirm or refute the root cause analysis. If we refute, we will need to re-hypothesize.

**Test Plan**: Run `allocation_failure_reports_and_halts` and `task_panic_ends_only_the_task` on the unfixed code and save the full Console transcripts. These existing tests already encode the expected behavior. Then use the debugger (built in task 3.1) to answer the questions below.

**Test Cases**:
1. **Alloc trigger transcript**: capture the whole log to see whether `oom …` precedes the error line (will fail on unfixed code).
2. **Task panic transcript**: capture the whole log, including the libunwind assertion text and the `FATAL` report with `ELR_EL1` (will fail on unfixed code).
3. **Alloc in debugger**: `hbreak` at `fire_boot`, then `disassemble`. Is there a call to `__rust_alloc` at all? Is there a compare and branch after it? If the call is gone, hypothesis 1 holds.
4. **Unwind in debugger**: break at `abort` and at libunwind's assertion path, read the backtrace, and `info registers` for `errno`. Break on the shim's syscall dispatcher with a condition on `number == 227` to see whether `msync` is called and what it returns.
5. **ELF checks**: `readelf -lS` on the kernel ELF for `.eh_frame`, `.eh_frame_hdr`, and `PT_GNU_EH_FRAME`.
6. **Guard-page experiment**: the scratch copy build described above (may show the same failure).

**Expected Counterexamples**:
- `alloc-failure`: no `__rust_alloc` call or no null branch in `fire_boot`'s disassembly.
- `task-panic`: `rt_sigprocmask` (135, `how = ~0`) reaches the shim and returns 0, then libunwind asserts `Result == -1`. Observed.
- Possible causes if refuted: hook ordering, `Layout` fallback, missing CFI, bad frame chain.

### Fix Checking

**Goal**: Verify that for all inputs where the bug condition holds, the fixed system produces the expected behavior.

**Pseudocode:**
```
FOR ALL input WHERE isBugCondition(input) DO
  result := run_fixed(input)
  ASSERT expectedBehavior(result)
END FOR
```

Concretely: both QEMU tests pass, and the `qemu_args` gdb unit test and `gdb_port` tests pass.

### Preservation Checking

**Goal**: Verify that for all inputs where the bug condition does NOT hold, the fixed system produces the same result as the original.

**Pseudocode:**
```
FOR ALL input WHERE NOT isBugCondition(input) DO
  ASSERT original(input) = fixed(input)
END FOR
```

**Testing Approach**: Property-based testing is recommended for preservation checking because it generates many cases and catches edge cases. Where the domain is small (three QEMU triggers), the existing deterministic QEMU tests are the preservation tests. Where the domain is large (allocator sizes, `qemu_args` options, shim syscall numbers), use proptest, which the repo already uses in `quack-mem` and `quack-ena`.

**Test Plan**: Run the preservation tests on the UNFIXED code first and record that they pass, then re-run after the fix.

**Test Cases**:
1. **Passing triggers**: `data_abort_reports_address_and_halts`, `kernel_panic_reports_and_halts`, `stack_overflow_reports_and_halts` pass before and after.
2. **Allocator preservation**: a proptest over sizes and alignments that fit the arena: the existing `allocator_integrity` property still passes. New proptest: for all sizes at or above `GRANULE << 32`, `PageAllocator::alloc` returns `None` and leaves `free_bytes` unchanged.
3. **qemu_args preservation**: a proptest over cores and ports with `gdb = None`: the output contains no `-gdb` and no `-S`, and equals the argument list of the previous implementation (kept as a test-local copy).
4. **Shim syscall preservation** (if the shim changes): for all syscall numbers other than the new one, the result is the same as before (`-ENOSYS` for unknown numbers, `0` for the ignored set).
5. **Host and smoke tests**: `cargo test -p quack-kernel` (61 tests) and `cargo test -p xtask --test qemu_smoke`.

### Unit Tests

- `qemu_args` with and without a gdb port (new), plus the existing `args_select_machine_firmware_and_nic`.
- `parse_num` rejection of `--gdb 0` and `--gdb 99999`, naming `--gdb`.
- `gdb_port` in the harness: unset, empty, `1`, `5555`, `0`, `70000`, `abc`.
- `quack-mem`: `alloc` of `ALLOC_FAILURE_SIZE` is `None`.
- Shim `rt_sigprocmask` returns `-EINVAL` for an invalid `how`.

### Property-Based Tests

- Allocator: sizes beyond the largest order always fail and never change state.
- `qemu_args`: any core count and port, `None` gives the unchanged argument list.
- Shim: unknown syscall numbers keep returning `-ENOSYS`; `rt_sigprocmask` with a valid `how` still returns 0.

### Integration Tests

- All five `fault_inject` QEMU tests pass in one run with `--test-threads=1`.
- `cargo test -p xtask --test qemu_smoke`.
- Manual: start `QUACK_GDB=1` on one trigger, attach LLDB with `gdb-remote localhost:1234`, set `hbreak _start`, continue, and reach the trigger. Confirm the documented commands work.
