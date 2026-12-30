# Investigation: `alloc-failure` (task 3.2)

Requirements 1.1, 2.1, 2.5.

## Method

Interactive stepping was not needed. The question is whether `fire_boot` contains an allocation at all, and the answer is in the disassembly of the release kernel ELF. The ELF was rebuilt with
`QUACK_FAULT_INJECT=alloc-failure QUACK_KERNEL_FEATURES=qemu,fault-inject cargo xtask build --config xtask/smoke/quack.toml --out /tmp/af/BOOTAA64.EFI`
and read with `objdump -d` and `lldb -b` (static, `target create` on `target/aarch64-unknown-linux-musl/release/quack-kernel`). The gdb stub (`QUACK_GDB=1`) was not attached, because no run-time state can differ from the code shown below. The `.text` addresses in the ELF are the link addresses, so the disassembly is what the guest executes.

## Evidence

### 1. `fire_boot` has no allocation and no branch

Complete disassembly of `quack_kernel::inject::target::fire_boot` (`0x6008c008`, 15 instructions):

```
6008c008  sub   sp, sp, #0x20
6008c00c  stp   x29, x30, [sp, #0x10]
6008c010  add   x29, sp, #0x10
6008c014  adrp  x8, 0x60251000
6008c018  add   x8, x8, #0xf50          ; x8 -> &str "inject: ERROR trigger returned" (len 0x1e)
6008c020  adr   x9, <&str as Display>::fmt
6008c024  adrp  x0, 0x60236000
6008c028  add   x0, x0, #0x819          ; x0 -> " (allocation succeeded)\n" pieces
6008c02c  mov   x1, sp
6008c030  stp   x8, x9, [sp]
6008c034  bl    Console::write_fmt
6008c038  ldp   x29, x30, [sp, #0x10]
6008c03c  add   sp, sp, #0x20
6008c040  ret
```

- There is no `bl __rust_alloc`, no `handle_alloc_error`, no `cbz`/`cbnz`/`b.*`. The function is straight-line code.
- The only call is `Console::write_fmt`, with the `SURVIVED_HALT` text followed by ` (allocation succeeded)`. Reading memory at `0x60236819` gives `... (allocation succeeded)\n`, and `0x60251f50` holds a `&str` of length `0x1e` starting at `0x60251f30`.
- `mm::alloc_error` is never reached from here, so `oom size=... align=8` cannot print. This explains both lines of the transcript: `inject: ERROR trigger returned (allocation succeeded)` is printed and `oom` is not (`transcripts/alloc-failure.txt`).
- `match CONFIGURED` was resolved at compile time (the build has the trigger as a constant), so only the `AllocFailure` arm remains. The arm's `Layout::from_size_align(1 << 46, 8)`, `alloc`, and `is_null` were all removed.

### 2. Call order

- `arch.rs:317` calls `mm::init` (which ends with `std::alloc::set_alloc_error_hook(alloc_error)`, `mm.rs:242`) before `runtime::run_boot_core()` (`arch.rs:330`).
- `run_boot_core` disassembly: `install_panic_hook`, `start_secondary_cores`, the `executor: N core(s) running` print, `inject::announce`, then `inject::fire_boot` (`0x6008ba84`), then `run_runtime`.
- The heap and the error hook exist before `fire_boot`. Hypothesis 2 does not apply. If the allocation had run, it would have reached `alloc_error`.

### 3. `Layout`

`Layout::from_size_align(1 << 46, 8)` is `Ok`. Its result does not appear in the code: the whole computation was constant-folded. The 1-byte fallback (hypothesis 3) is not present either, because there is no allocation call to take a layout.

### 4. Allocator

The kernel contains 8 other references to `__rust_alloc`, none in `fire_boot`. Whether the allocator would return null is not at issue, because it is never called. Hypothesis 4 is not supported.

## Decision

Hypothesis 1 is confirmed: the optimizer (`opt-level = 3`, `lto = true`) treats `alloc::alloc::alloc` as an allocation that cannot fail, folds `p.is_null()` to false, and removes the allocation (the pointer is otherwise unused). What remains is the `SURVIVED_HALT` print. Hypotheses 2, 3, and 4 are ruled out.

Fix direction (task 3.5): make the layout and the pointer opaque with `core::hint::black_box` so the null check survives, and keep `handle_alloc_error(layout)` so the real hook runs.

---

# Investigation: `task-panic` (task 3.3)
Requirements 1.2, 2.2, 2.5.

## Method
`QUACK_GDB=1` run of `task_panic_ends_only_the_task`, attached with LLDB (`gdb-remote localhost:1234`, kernel ELF `target/aarch64-unknown-linux-musl/release/quack-kernel`). Commands: `transcripts/task-panic-lldb.cmds`; output (frames 30 and up trimmed): `transcripts/task-panic-lldb.txt`. Hardware breakpoints at `_start`, at the `svc #0` and the instruction after it inside musl `syscall` (0x6021f094 and 0x6021f098), at `__assert_fail`, and at `abort`. Static checks: `llvm-readelf`/`llvm-objdump` (llvm 23.1.7, Homebrew), libunwind source from the pinned toolchain `nightly-2026-02-19` (`rust-src/.../llvm-project/libunwind/src`). The ELF changes address when rebuilt; the addresses below are from the ELF used in the debug run.

## Evidence
### 1. The syscall is `rt_sigprocmask` (135), not `msync` (227)
Source, `UnwindCursor.hpp:3323-3350` (`isReadableAddr`, compiled when `_LIBUNWIND_CHECK_LINUX_SIGRETURN` is defined, which is the case for aarch64 Linux, `UnwindCursor.hpp:41`):
```
Result = syscall(SYS_rt_sigprocmask, /*how=*/~0, sigsetAddr, nullptr, NSIG/8);   // line 3340
assert(Result == -1);                                                             // line 3344
assert(errno == EFAULT || errno == EINVAL);
readable = errno != EFAULT;
```
It relies on a real kernel rejecting `how = ~0` with `EINVAL` (or `EFAULT` if the pointer is unreadable). The assertion text in the transcript, `Result == -1 ... isReadableAddr: 3344`, matches line 3344.

Debugger (breakpoints on the `svc` in musl `syscall`, every call logged):
```
x8 = 0x87 (135)  x0 = 0xffffffff  x1 = 0x602117c8 (_Unwind_RaiseException + 64)  x2 = 0  x3 = 8
return: x0 = 0x0000000000000000
```
The call comes from `unw_init_local` → `setInfoBasedOnIPRegister` → `setInfoForSigReturn` → `isReadableAddr(pc)` (pc is the return address in `_Unwind_RaiseException`). The shim returns 0 for `RT_SIGPROCMASK` (`quack-shim/src/lib.rs:195`, "accepted and ignored"). `Result` is 0, so `assert(Result == -1)` fails. `errno` is never set (the return value is not negative). No syscall 227 is made: the only syscalls seen before the assertion are 278 (`getrandom`, twice) and 135. The design's `msync` explanation was wrong about the syscall; it was right that a missing or wrong shim return is the cause.

### 2. Backtrace at the assertion (breakpoint on `__assert_fail`)
```
#0 __assert_fail  (assert.c:6)
#1 UnwindCursor<LocalAddressSpace, Registers_arm64>::setInfoForSigReturn + 332
#2 ...::setInfoBasedOnIPRegister + 292
#3 unw_init_local + 240
#4 _Unwind_RaiseException + 96
#5 rust_panic (panicking.rs:886)  #6 panic_with_hook  #7 panic_handler  #10 core::panicking::panic_fmt
#11 quack_kernel::inject::target::fire_in_task::{closure#0}::{closure#0} (inject.rs:235:42)
#12.. tokio task poll chain .. run_runtime (runtime.rs:162) .. run_boot_core (runtime.rs:213) .. kernel_entry (arch.rs:330)   // 60 frames
```
The chain is intact to `kernel_entry`, with sane `x29`/`sp` (x29 = sp = 0x60363110 at the assertion). The failure happens in `unw_init_local`, before any frame has been unwound, so no frame's CFI has been consulted yet.

### 3. `abort` and the store to address 0
`__assert_fail` (frame #1 of the `abort` stop, `assert.c:7`) calls `abort` (breakpoint stop, `abort.c:11`). Disassembly of `abort` (0x6021c5e8):
```
svc #0 (x8=134 rt_sigaction)   svc #0 (x8=130 tkill)   svc #0 (x8=135 rt_sigprocmask)
6021c658: mov  x0, #0
6021c65c: strb wzr, [x0]        <- ELR_EL1 = 0x6021c65c in the transcript
6021c660: brk  #0x3e8
```
`rt_sigaction` and `rt_sigprocmask` return 0, `tkill` returns `-ENOSYS`, so `SIGABRT` is never delivered and musl falls through to the deliberate store to address 0. That is the data abort (`FAR_EL1 = 0`, `ELR_EL1 = 0x6021c65c` in `transcripts/task-panic.txt`; it matches this ELF's `abort`). It is a consequence of the assertion, not a separate bug.

### 4. Unwind tables (`llvm-readelf -lS`)
- No `.eh_frame` or `.eh_frame_hdr` section header: `linker.ld:35` merges both into `.rodata` (0x60226000, size 0xc65ec, read-only `LOAD`).
- `GNU_EH_FRAME  VirtAddr 0x60226000  MemSiz 0xc65ec` is present, but it spans the whole `.rodata` output section and starts at its first byte. The real header is at 0x60299030 (`01 1b 03 3b`, `eh_frame_ptr` = 0x60226000, 4785 FDEs, sorted binary-search table). So `.eh_frame` sits at the start of `.rodata` and `PT_GNU_EH_FRAME` points at `.eh_frame`, not at the header.
- libunwind's `checkForUnwindInfoSegment` (`AddressSpace.hpp:437-450`) decodes the header at `p_vaddr` and `EHHeaderParser::decodeEHHdr` returns false when the first byte (`version`) is not 1 (`EHHeaderParser.hpp:73`). The first byte there is 0xff, so no unwind info would be found. This has not been hit yet because the run dies earlier, so it is a latent second defect. It is not proven to fail until the first one is fixed.
- CFI exists for the frames in the backtrace: the binary-search table has an FDE for `abort`, `core::panicking::panic_fmt`, `rust_panic`, `_Unwind_RaiseException`, `fire_in_task` closure, `kernel_entry` (table indexes 4737, 150, 1376, 4685, 825, 851). No hand-written assembly frame lies on the chain.
- Toolchain: nightly-2026-02-19 (`rustc 1.95.0-nightly`), libunwind from its bundled `llvm-project`.

## Decision
- Hypothesis 1 is confirmed in a corrected form: the shim's `rt_sigprocmask` stub returns 0, and libunwind's `isReadableAddr` requires `-1` with `errno` `EINVAL` (readable) or `EFAULT` (unreadable). The syscall is `rt_sigprocmask` (135), not `msync` (227).
- Hypothesis 2 is confirmed as a consequence: `__assert_fail` → `abort` → `strb wzr, [xzr]`.
- Hypothesis 4 is ruled out: the frame chain is sane and no CFI is missing.
- Hypothesis 3 is partly confirmed as a latent defect: `PT_GNU_EH_FRAME` points at the start of `.rodata` (`.eh_frame`) instead of the `.eh_frame_hdr` at 0x60299030. It does not cause the observed failure, and would stop unwinding with `_URC_END_OF_STACK` once the assertion is fixed.

Fix direction (task 3.6):
1. Shim: make `RT_SIGPROCMASK` return `-EINVAL` for a `how` other than 0, 1, 2 (return `-EFAULT` for a null or unmapped `set` pointer is optional: the unwinder only calls it with code addresses), and keep 0 for valid `how`. Add shim tests for `how = !0` returning `-EINVAL`.
2. Linker script: give `.eh_frame_hdr` its own output section (`.eh_frame_hdr : { *(.eh_frame_hdr) }` placed before `.eh_frame`, still inside `[__rodata_start, __rodata_end)`) so `PT_GNU_EH_FRAME` covers just the header. Check with `llvm-readelf -l` that `GNU_EH_FRAME` points at a `01 1b 03 3b` header, then run the test again.
3. Do not change the `Expectation`. If a third failure appears after (1) and (2) (for example in `dl_iterate_phdr` data from musl, or in the catch in the task wrapper), record it in 3.6.

## Follow-up failures found while fixing (task 3.6)
With fixes (1) and (2) in place the test still failed, twice more:
- **Third: `fatal runtime error: failed to initiate panic, error 5`** (`_URC_END_OF_STACK`). musl's static `dl_iterate_phdr` reports the table named by `AT_PHDR`/`AT_PHNUM`, and `init_libc` (`quack-app/src/tls.rs`) passed neither. The UEFI stub loads only `PT_LOAD` segments, and the ELF's own program headers (file offset 64) are in none of them, so libunwind saw zero headers and found no unwind info. Fix: `quack-shim/src/phdr.rs` builds a two-entry table (`PT_LOAD` over `[__image_start, __rodata_end)`, `PT_GNU_EH_FRAME` over `[__eh_frame_hdr_start, __eh_frame_hdr_end)`, both new linker symbols), and `init_libc` adds `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`. No `PT_TLS` entry, so musl's `__init_tls` keeps its built-in block as before.
- **Fourth: data abort in `CFI_Parser::parseCIE`, `FAR_EL1 = 0xffffffff6023600c`.** With `.eh_frame` still inside the `.rodata` output section, lld wrote `eh_frame_ptr` = `__rodata_start` (0x60226000) and every FDE pointer in the binary-search table relative to that, while the CIEs actually started at 0x60299030 (0x60226000 holds string data). Fix: `.eh_frame` and `.gcc_except_table` also get their own output sections after `.eh_frame_hdr`, still inside `[__rodata_start, __rodata_end)`.
Result: `.eh_frame_hdr` at 0x60299030 starts `01 1b 03 3b`, `eh_frame_ptr` resolves to 0x602a25c8 = `.eh_frame` start, `GNU_EH_FRAME` = 0x60299030 size 0x9594, and all four unwind sections are in the read-only `LOAD`. `task_panic_ends_only_the_task` passes.

---
# Investigation: stack guard pages are not involved (task 3.4)
Requirement 3.6.
## Static check
- `linker.ld`: `.eh_frame_hdr`, `.eh_frame`, and `.gcc_except_table` are inside `.rodata`, between `__rodata_start` (line 33) and `__rodata_end` (line 53). The guards live only in `.stacks` (line 71, `MAX_CORES * STACK_SIZE`) and `.estacks` (line 77), which come after `.data` and `.bss`.
- `mm.rs`: `.rodata` is mapped as one `Perm::RO` range `[__rodata_start, page_up(__rodata_end))` (lines 154-155, 186). The guard carve-out is only the `data_segments(data, image_end, stack_start)` loop (lines 187-190) over the RW image range and the post-check at lines 206-212 that `descriptor` is `None` at each guard start. Neither touches text or rodata.
- `memmap.rs`: `data_segments` (lines 82-113) removes `GUARD_SIZE` bytes at `stack_start + core * STACK_SIZE` for each core, so only addresses in `.stacks` are excluded. `GuardMapped` is only a message type.
- `percpu.rs`: `guard_range`, `guard_owner`, and `stack_slot` compute addresses relative to `__stack_start` only (lines 55-95).
Conclusion: the guard changes affect only the `.stacks` slots (and the `.estacks` placement behind them). `.eh_frame*` is mapped read-only through the rodata mapping.
## Experiment
Scratch copy at `/tmp/quack-scratch` (rsync of the workspace without `target`, `.git`, `.kiro`; the workspace is not a git repository, and no source under `/Users/dscof/Documents/quack` was modified). In the copy, `quack-kernel/src/mm.rs` was changed so that the guard carve-out is off: one `map_or_die(&mut b, data, image_end - data, Perm::RW, ...)` replaces the `data_segments` loop, and the guard post-check loop is deleted. Then:
`. scripts/cross-env.sh && QUACK_CONFIG=$PWD/xtask/smoke/quack.toml cargo test -p quack-kernel --features fault-inject --test fault_inject -- --test-threads=1 allocation_failure_reports_and_halts task_panic_ends_only_the_task`
Result (`transcripts/no-guard-scratch-run.txt`, 248 s, 2 failed):
- `allocation_failure_reports_and_halts`: fails with `Console output lacks oom size=70368744177664 align=8`. The console shows `inject: ERROR trigger returned (allocation succeeded)`, as in `transcripts/alloc-failure.txt`.
- `task_panic_ends_only_the_task`: fails with the same console as before: `*** PANIC on core 0 (task terminated)`, `Assertion failed: Result == -1 (... UnwindCursor.hpp: isReadableAddr: 3344)`, then `*** FATAL: synchronous (current EL, SP_ELx) on core 0` with `FAR_EL1 = 0x0000000000000000` and `ELR_EL1 = 0x000000006021c4dc`. The `ELR_EL1` value differs from the real build (0x6021c65c) because the scratch ELF has a different layout; `llvm-objdump -d` on the scratch ELF shows 0x6021c4dc is `strb wzr, [x0]` after `mov x0, #0` inside `abort`, the same instruction as in the real build.
Both failures are identical in cause and symptom with the guards off, so they do not depend on the guard pages.
## Debugger check
Not run. The task marks it optional given 3.2 and 3.3: the faulting address is 0 (deliberate store in `abort`), and the stack pointer at the assertion (0x60363110 in 3.3) is inside the mapped stack. The experiment above already shows no change without guards.
## Decision
The design needs no revision. Continue with 3.5 and 3.6 as written in 3.2 and 3.3.
