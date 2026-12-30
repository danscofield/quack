# Task 1 exploration results (unfixed code)

Both tests FAILED as expected (206.96 s). Full run: run-full.txt; Console transcripts: alloc-failure.txt, task-panic.txt.

## alloc-failure (Req 1.1 / 2.1)
- `oom size=` never appears. No `oom size=70368744177664 align=8` line at all.
- Console shows `inject: ERROR trigger returned (allocation succeeded)` right after `inject: armed alloc-failure`; the 1<<46 allocation succeeded and the kernel kept running (DHCP, QUIC listen). The test timed out waiting for the oom line.

## task-panic (Req 1.2 / 2.2)
- `*** PANIC on core 0 (task terminated): panicked at quack-kernel/src/inject.rs:235:42: injected task panic`
- Then: `Assertion failed: Result == -1 (/checkout/src/llvm-project/libunwind/src/UnwindCursor.hpp: isReadableAddr: 3344)`
- Then `*** FATAL: synchronous (current EL, SP_ELx) on core 0`, data abort, translation fault on write, ESR_EL1 = 0x0000000096000046, FAR_EL1 = 0x0000000000000000, ELR_EL1 = 0x000000006021c65c, halting core 0.
- `inject: task panic contained, executor still running` never printed.
