# Implementation Plan

- [x] 1. Write bug condition exploration test
  - **Property 1: Bug Condition** - alloc-failure and task-panic fault injection
  - **CRITICAL**: This test MUST FAIL on unfixed code - failure confirms the bug exists
  - **DO NOT attempt to fix the test or the code when it fails**
  - **NOTE**: The tests already exist and encode the expected behavior: `allocation_failure_reports_and_halts` and `task_panic_ends_only_the_task` in `quack-kernel/tests/fault_inject.rs`, checked against `Trigger::expectation` in `quack-kernel/src/inject.rs`. Do not weaken either `Expectation`.
  - **GOAL**: Surface counterexamples that demonstrate the bug exists and save the full Console transcripts
  - **Scoped PBT Approach**: Both bugs are deterministic, so scope the property to the concrete failing cases: `alloc-failure` with `ALLOC_FAILURE_SIZE = 1 << 46`, align 8, and `task-panic` with a panic in a spawned task
  - Bug condition from design: `isBugCondition(X)` is true for `X.trigger = AllocFailure AND X.requestSize = 2^46`, and for `X.trigger = TaskPanic AND X.panicInSpawnedTask`
  - Expected behavior from design: `alloc-failure` prints `oom size=70368744177664 align=8`, halts, and never prints `inject: ERROR trigger returned`; `task-panic` prints the task panic report and `inject: task panic contained, executor still running`, with no `*** FATAL`
  - Run on UNFIXED code: `. scripts/cross-env.sh && QUACK_CONFIG=$PWD/xtask/smoke/quack.toml cargo test -p quack-kernel --features fault-inject --test fault_inject -- --test-threads=1 allocation_failure_reports_and_halts task_panic_ends_only_the_task`
  - **EXPECTED OUTCOME**: Both tests FAIL (this is correct - it proves the bug exists)
  - Save the complete Console transcript of each failure under `.kiro/specs/fault-inject-failures/transcripts/` and note: does `oom size=` appear before the error line for `alloc-failure`; the exact libunwind assertion text and the `ELR_EL1` and `FAR_EL1` values for `task-panic`
  - Mark task complete when the tests are run and the failures and transcripts are documented
  - _Requirements: 1.1, 1.2, 2.1, 2.2_

- [x] 2. Write preservation property tests (BEFORE implementing fix)
  - **Property 2: Preservation** - Passing triggers, host tests, smoke test, default tooling
  - **IMPORTANT**: Follow observation-first methodology
  - Observe on UNFIXED code: `data_abort_reports_address_and_halts`, `kernel_panic_reports_and_halts`, and `stack_overflow_reports_and_halts` pass; `cargo test -p quack-kernel` reports 61 passing tests; `cargo test -p xtask --test qemu_smoke` passes; `qemu_args(fw, img, cores, port)` returns the current argument list
  - Record the baseline results (test names and counts) in `.kiro/specs/fault-inject-failures/transcripts/baseline.md`
  - Write property-based tests that capture the observed behavior on non-buggy inputs:
    - `quack-mem`: for all sizes at or above `GRANULE << 32` and any power-of-two alignment, `PageAllocator::alloc` returns `None` and `free_bytes` is unchanged (passes today; pins the size limit)
    - `xtask/src/qemu.rs`: for all `cores` and `port`, `qemu_args` output equals a test-local copy of the current argument list (this copy is the oracle for the later signature change)
  - Run on UNFIXED code
  - **EXPECTED OUTCOME**: All of these PASS (this confirms baseline behavior to preserve)
  - Mark task complete when the tests are written, run, and passing on unfixed code
  - _Requirements: 3.1, 3.2, 3.3, 3.4, 3.5_

- [x] 3. Fix for alloc-failure and task-panic fault-injection failures, with debugger support

  - [x] 3.1 Add gdb stub support to `cargo xtask qemu` and the harness
    - `xtask/src/qemu.rs`: allow `--gdb <port>` in `Opts::parse`, validate with `parse_num::<u16>("gdb", …)`, add `gdb: Option<u16>` to `qemu_args`, append `-gdb tcp::<port> -S` when set, pass `None` from the existing test, and update the caller in `qemu`
    - Add unit test `args_gdb_stub_waits_for_debugger` next to `args_select_machine_firmware_and_nic`: with `Some(1234)` the arguments contain `-gdb tcp::1234` and `-S`; with `Some(5555)` they contain `tcp::5555`; with `None` they contain neither
    - Add a test that `--gdb 0` and `--gdb 99999` are rejected with a message naming `--gdb`
    - `quack-kernel/tests/fault_inject.rs`: add `gdb_port(Option<&str>) -> Result<Option<u16>, String>` (unset or empty is `None`, `1` is 1234, 1 to 65535 is that port, else an error) with unit tests; when a port is set, `Guest::boot` adds `-gdb tcp::<port> -S` and inherits stderr, and `run_trigger` prints attach instructions, skips `BOOT_TIMEOUT` and the quiet check
    - Write the "Debugging" section in the module comment of `fault_inject.rs` (and in the `xtask` qemu doc comment): LLDB `gdb-remote localhost:1234`, `aarch64-elf-gdb` `target remote :1234`, kernel ELF with symbols (record the real path from the cargo target directory), `hbreak _start` for early boot, one thread per vCPU, run one trigger at a time because the port is shared
    - Verify the preservation tests from task 2 for `qemu_args` still pass with the new signature
    - _Bug_Condition: isBugCondition(X) where X.debuggerRequested AND NOT X.gdbStubAvailable_
    - _Expected_Behavior: expectedBehavior(result) for Debugger from design_
    - _Preservation: `qemu_args` and the harness are unchanged when no gdb port is given_
    - _Requirements: 1.3, 2.3, 2.4, 2.5, 3.4_

  - [x] 3.2 Investigate `alloc-failure` with the debugger
    - Start `QUACK_GDB=1` with only `allocation_failure_reports_and_halts`; attach LLDB (`gdb-remote localhost:1234`) and load the kernel ELF
    - `hbreak` at `_start`, continue, then break on `quack_kernel::inject::target::fire_boot` and `mm::alloc_error`
    - Disassemble `fire_boot`: is there a call to `__rust_alloc` and a null branch? Step through and record the returned pointer and the layout passed
    - Check the call order of `mm::init`, `set_alloc_error_hook`, and `fire_boot`
    - Check `Layout::from_size_align` took the `Ok` path
    - Decide among the design hypotheses 1 to 4 for `alloc-failure` and record the evidence (disassembly, register values) in `.kiro/specs/fault-inject-failures/investigation.md`; update the Hypothesized Root Cause section of `design.md` with the confirmed cause
    - _Requirements: 1.1, 2.1, 2.5_

  - [x] 3.3 Investigate `task-panic` with the debugger
    - Run `task_panic_ends_only_the_task` with `QUACK_GDB=1`; break at libunwind's `isReadableAddr` caller, `abort`, and the shim syscall entry (condition: syscall number 227)
    - Record: which syscall `isReadableAddr` makes, its return value and `errno`, the backtrace at the assertion, and the `ELR_EL1` of the final data abort
    - Check musl `abort` leads to the store at address 0
    - `readelf -lS` on the kernel ELF: `.eh_frame`, `.eh_frame_hdr`, `PT_GNU_EH_FRAME`; check the libunwind version and the exact assertion condition in its source
    - Walk frames from the panic with `bt` to check that every frame has CFI and the frame chain is sane
    - Decide among the design hypotheses 1 to 4 for `task-panic`, record evidence in `investigation.md`, and update the design
    - _Requirements: 1.2, 2.2, 2.5_

  - [x] 3.4 Confirm the failures are unrelated to the stack guard pages
    - Static check: confirm in `mm.rs`, `memmap.rs`, `percpu.rs`, and `linker.ld` that the guard changes touch only `.stacks` and `.estacks`, and that `.eh_frame*` is inside `[__rodata_start, __rodata_end)` mapped read-only
    - Experiment: copy the workspace to a scratch directory (it is not a git repository; exclude `target`), disable the guard carve-out there (one data segment, no guard post-check), build both triggers, and run both failing tests
    - Debugger check: at the failure point, read from `.eh_frame` and the faulting stack address to show they are mapped
    - Write the result in `investigation.md`. If the failures change with guards disabled, stop and revise the design before fixing
    - _Requirements: 3.6_

  - [x] 3.5 Implement the `alloc-failure` fix
    - Apply the fix chosen in 3.2. If hypothesis 1 holds: in `fire_boot`'s `AllocFailure` arm, pass the layout through `core::hint::black_box` and `black_box` the returned pointer before the null check, so the optimizer cannot assume success; keep `handle_alloc_error(layout)` so the real hook in `mm.rs` runs
    - If `black_box` is not enough, call `GlobalAlloc::alloc` on `HEAP` or use `try_reserve_exact`, as noted in the design
    - Do not change the `Expectation` text, `ALLOC_FAILURE_SIZE`, or `PageAllocator`
    - Make sure the host test from task 2 still passes
    - _Bug_Condition: isBugCondition(X) where X.trigger = AllocFailure AND X.requestSize = 2^46_
    - _Expected_Behavior: expectedBehavior(result) for AllocFailure from design_
    - _Preservation: Preservation Requirements from design (allocator behavior, other triggers)_
    - _Requirements: 2.1, 3.1, 3.5_

  - [x] 3.6 Implement the `task-panic` fix
    - Apply the fix chosen in 3.3. If hypothesis 1 holds: add `MSYNC = 227` to `quack-shim` `nr` and the `syscall` match, backed by a new `Platform::is_mapped(addr, len)` that the kernel implements from the page-table builder's `descriptor` lookup; return 0 when mapped and `-ENOMEM` when not
    - Add shim unit tests: mapped, unmapped, range crossing a page boundary, zero length; and a test that unrelated unknown numbers still return `-ENOSYS`
    - If the cause is the linker or unwind tables, fix `linker.ld` or the link arguments instead and confirm with `readelf`
    - Do not change the panic hook text or the `task-panic` `Expectation`
    - _Bug_Condition: isBugCondition(X) where X.trigger = TaskPanic AND X.panicInSpawnedTask_
    - _Expected_Behavior: expectedBehavior(result) for TaskPanic from design_
    - _Preservation: Preservation Requirements from design (kernel panic path, shim syscalls, executor)_
    - _Requirements: 2.2, 3.1, 3.7_

  - [x] 3.7 Verify bug condition exploration test now passes
    - **Property 1: Expected Behavior** - alloc-failure and task-panic fault injection
    - **IMPORTANT**: Re-run the SAME tests from task 1 - do NOT write new tests
    - The tests from task 1 encode the expected behavior
    - Run `allocation_failure_reports_and_halts` and `task_panic_ends_only_the_task` with the command from task 1
    - **EXPECTED OUTCOME**: Both tests PASS (confirms both bugs are fixed)
    - Also run the `qemu_args` gdb unit tests and the `gdb_port` tests
    - _Requirements: 2.1, 2.2, 2.3, 2.4_

  - [x] 3.8 Verify preservation tests still pass
    - **Property 2: Preservation** - Passing triggers, host tests, smoke test, default tooling
    - **IMPORTANT**: Re-run the SAME tests from task 2 - do NOT write new tests
    - Run the full `fault_inject` suite with `--test-threads=1` (all five cases), `cargo test -p quack-kernel` (61 tests), `cargo test -p xtask --test qemu_smoke`, and the preservation property tests from task 2
    - **EXPECTED OUTCOME**: Tests PASS (confirms no regressions)
    - Compare with `baseline.md` from task 2

- [x] 4. Checkpoint - Ensure all tests pass
  - Ensure all tests pass, ask the user if questions arise.
