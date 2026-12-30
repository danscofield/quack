# Baseline on unfixed code (task 2)

Observed with the fault-injection fix not yet applied. QEMU tests ran with `. scripts/cross-env.sh && QUACK_CONFIG=$PWD/xtask/smoke/quack.toml`, except `qemu_smoke`, which ran from a plain shell and passed.

| Command | Result |
|---|---|
| `cargo test -p quack-kernel --features fault-inject --test fault_inject -- --test-threads=1 data_abort_reports_address_and_halts kernel_panic_reports_and_halts stack_overflow_reports_and_halts` | 3 passed, 0 failed, 2 filtered out (about 64 s) |
| `cargo test -p quack-kernel` | lib unittests: 61 passed, 0 failed; doc-tests: 0 |
| `cargo test -p xtask --test qemu_smoke` | `boots_serves_http3_and_powers_off` ok, 1 passed (about 132 s) |
| `cargo test -p xtask` (unit tests) | 23 passed, including `qemu::tests::args_select_machine_firmware_and_nic` and the new `qemu::tests::qemu_args_match_baseline` |
| `cargo test -p quack-mem` | 13 passed, including the new `tests::size_limit::oversized_requests_fail_and_leave_state_unchanged` |

## Preservation property tests added

- `quack-mem/src/lib.rs`, `tests::size_limit`: for sizes in `GRANULE << 32 ..= usize::MAX` and any power-of-two alignment `1 << 0..usize::BITS`, `PageAllocator::alloc` returns `None` and `free_bytes` is unchanged (256 cases).
- `xtask/src/qemu.rs`, `tests::qemu_args_match_baseline`: for any `cores` (1..=u32::MAX) and `port` (1..=u16::MAX), `qemu_args` equals the test-local `baseline_args` copy and contains no `-gdb` or `-S`. This needed a `proptest` dev-dependency in `xtask/Cargo.toml`.

## `qemu_args` baseline argument list

`-M virt,gic-version=3 -cpu neoverse-n1 -smp <cores> -m 1G -bios <fw> -drive file=<img>,format=raw,if=virtio -netdev user,id=net0,hostfwd=udp::<port>-:<port> -device virtio-net-pci,netdev=net0,disable-legacy=on -device virtio-rng-pci -nographic`
