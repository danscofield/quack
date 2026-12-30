# Implementation Plan: QUACK Unikernel

## Overview

Implementation is in Rust. Pure-logic crates (`quack-config`, `quack-log`, `quack-mem`, `quack-service`, `quack-static`, `quack-ena`, `quack-net`, `quack-http3`) are built and tested on the host first. The boot stub, kernel, shim, and wiring come after, followed by the Build_System commands and on-target tests. Property tests use `proptest` with at least 256 cases and are optional tasks.

## Tasks

- [x] 1. Set up the workspace and configuration crate
  - [x] 1.1 Create the Cargo workspace, toolchain, and crate skeletons
    - Add `rust-toolchain.toml` pinning a nightly with `aarch64-unknown-linux-musl` and `aarch64-unknown-uefi`.
    - Create empty crates listed in the design workspace layout, plus `xtask`.
    - Add `.cargo/config.toml` aliases (`cargo xtask`), `deny.toml`, and clippy settings.
    - _Requirements: 12.1_
  - [x] 1.2 Implement `quack-config` parsing and validation
    - Define `BuildConfig`, `ServerConfig`, `TlsSource`, `ModuleSpec`, and `ConfigError`.
    - Parse `quack.toml` and report the offending field for each missing or invalid value.
    - _Requirements: 12.2, 12.7_
  - [ ]* 1.3 Write property test for configuration errors
    - **Property 28: Configuration errors name the field**
    - **Validates: Requirements 12.7**

- [x] 2. Implement logging and the stats registry
  - [x] 2.1 Implement `quack-log`
    - Leveled `Logger` with the `[secs.micros] LEVEL target: message` format and a token-bucket limiter with a `log_dropped` counter.
    - Define a `ConsoleSink` trait so the kernel supplies the UART.
    - _Requirements: 13.1, 13.5_
  - [ ]* 2.2 Write property test for log rate limiting
    - **Property 29: Log rate limiting**
    - **Validates: Requirements 13.5**
  - [x] 2.3 Implement `StatsRegistry`
    - Named `AtomicU64` counters with registration and snapshot.
    - _Requirements: 5.7, 13.3_

- [x] 3. Implement `quack-mem`
  - [x] 3.1 Implement `PageTableBuilder`
    - Region mapping with `Perm` and `MemType`, rejecting write plus execute, emitting AArch64 stage-1 descriptors.
    - _Requirements: 3.1_
  - [x] 3.2 Write property test for W^X mappings
    - **Property 1: Page mappings are never writable and executable**
    - **Validates: Requirements 3.1**
  - [x] 3.3 Implement `PageAllocator`, `Heap`, and `DmaAllocator`
    - Buddy allocation over `BootInfo` memory regions, `GlobalAlloc` adapter, aligned physically contiguous `DmaBuf`.
    - _Requirements: 3.2, 3.3_
  - [x] 3.4 Write property test for allocator integrity
    - **Property 2: Allocator integrity**
    - **Validates: Requirements 3.2, 3.3**

- [x] 4. Checkpoint: foundations
  - Run `cargo test` for `quack-config`, `quack-log`, and `quack-mem`. Ask the user if questions arise.

- [x] 5. Implement `quack-service`
  - [x] 5.1 Implement the module interface and mount handling
    - `ServiceModule`, `ModuleContext`, `validate_mounts`, `assemble` using `Router::nest`, and `MountError`.
    - Provide a host test harness with a fake `Clock`.
    - _Requirements: 10.1, 10.3, 10.4, 10.5, 10.6, 10.7_
  - [x] 5.2 Write property test for mount overlap detection
    - **Property 17: Mount overlap detection**
    - **Validates: Requirements 10.4**
  - [x] 5.3 Write property test for routing by prefix
    - **Property 18: Request routing by prefix**
    - **Validates: Requirements 10.3, 10.5**

- [x] 6. Implement `quack-static`
  - [x] 6.1 Implement `Resource`, `Encoding`, and `StaticStore::lookup`
    - Binary search over a sorted table, path decoding once, rejection of dot segments, NUL, and backslash, and `index.html` resolution for directory paths.
    - _Requirements: 11.4, 11.5, 11.9, 11.10_
  - [x] 6.2 Implement the GET, HEAD, and method handling
    - `static_router` returning 200, 404, 405 with `Allow`, and 304 for a matching `If-None-Match`, with `ETag`, `Content-Type`, and `Accept-Ranges` headers and `Bytes::from_static` bodies.
    - _Requirements: 11.4, 11.6, 11.7, 11.9, 11.11, 11.12_
  - [x] 6.3 Implement range and encoding negotiation
    - Single `bytes=` range parsing with 206 and 416 handling, ignoring malformed or multi-range headers, and `Accept-Encoding` selection with `Content-Encoding` and `Vary`.
    - _Requirements: 11.8, 11.13_
  - [x] 6.4 Write property test for GET and index resolution
    - **Property 20: GET returns the resource**
    - **Validates: Requirements 11.4, 11.5**
  - [x] 6.5 Write property test for HEAD
    - **Property 21: HEAD matches GET**
    - **Validates: Requirements 11.6**
  - [x] 6.6 Write property test for conditional requests
    - **Property 22: Conditional request**
    - **Validates: Requirements 11.7**
  - [x] 6.7 Write property test for byte ranges
    - **Property 23: Byte range**
    - **Validates: Requirements 11.8**
  - [x] 6.8 Write property test for unknown paths and traversal
    - **Property 24: Unknown paths and traversal**
    - **Validates: Requirements 11.9, 11.10**
  - [x] 6.9 Write property test for method restriction
    - **Property 25: Method restriction**
    - **Validates: Requirements 11.11**
  - [x] 6.10 Write property test for encoding negotiation
    - **Property 26: Encoding negotiation**
    - **Validates: Requirements 11.13**

- [x] 7. Implement the content and module code generation
  - [x] 7.1 Implement the content manifest generator
    - Sorted directory walk, extension to content type table with `application/octet-stream` fallback, SHA-256 based etag, and emission of `generated/content.rs` with `static` arrays and optional precompressed variants.
    - _Requirements: 11.1, 11.2, 11.3_
  - [ ]* 7.2 Write property test for manifest correctness
    - **Property 19: Content manifest correctness**
    - **Validates: Requirements 11.1, 11.2, 11.3**
  - [x] 7.3 Implement module and credential embedding
    - Generate `generated/modules.rs` from the configured modules, run `validate_mounts` and fail naming both modules, embed TLS credentials, and generate a self-signed certificate for `dev_self_signed`.
    - _Requirements: 9.1, 9.4, 10.2, 10.4, 12.2_
  - [x] 7.4 Implement reproducible packaging and the size report
    - Deterministic GPT and FAT ESP writer (fixed timestamps and UUIDs derived from the Image hash), `SOURCE_DATE_EPOCH`, path remapping, and a report of Image size and size per Resource category.
    - _Requirements: 12.5, 12.6_
  - [ ]* 7.5 Write property test for reproducible packaging
    - **Property 27: Reproducible packaging**
    - **Validates: Requirements 12.5**

- [x] 8. Implement the `quack-stats` module
  - Serve `GET /_quack/stats` as JSON from `StatsRegistry` through the `ServiceModule` interface.
  - Add an example test comparing rendered output to registry values.
  - _Requirements: 13.3_

- [x] 9. Checkpoint: service layer
  - Run `cargo test` for `quack-service`, `quack-static`, `quack-stats`, and `xtask`. Ask the user if questions arise.

- [x] 10. Implement `quack-ena`
  - [x] 10.1 Define the `Hal` trait, register and admin command definitions, and the test double
    - Transcribe register offsets, admin opcodes, and descriptor layouts from `amzn-drivers/kernel/linux/ena`.
    - Build `MockHal` with a software ENA device model that can stop responding at a chosen step and can inject error completions.
    - _Requirements: 4.1, 4.2_
  - [x] 10.2 Implement device probe and initialization
    - Steps `Probe`, `Reset`, `AdminQueue`, `Features`, `Llq`, `CreateQueues`, and `Rss`, with timeouts and `EnaError::Timeout { step }`.
    - Read MAC, MTU, and queue limits. Support LLQ placement, with host-memory submission queues as a fallback. Configure RSS when more than one queue pair exists.
    - _Requirements: 4.1, 4.2, 4.3, 4.4, 4.5, 4.6, 4.7, 5.8_
  - [x] 10.3 Write property test for initialization timeouts
    - **Property 3: Initialization timeout names the failing step**
    - **Validates: Requirements 4.6**
  - [x] 10.4 Implement the packet path and counters
    - `try_send`, `poll_tx_completions`, and `poll_rx` with a budget, buffer pool, receive re-posting, error completion handling, doorbell writes after barriers, and `EnaCounters`.
    - _Requirements: 5.1, 5.2, 5.3, 5.4, 5.5, 5.6, 5.7_
  - [x] 10.5 Write property test for ring conservation and back-pressure
    - **Property 4: ENA ring conservation and back-pressure**
    - **Validates: Requirements 5.1, 5.2, 5.4, 5.5, 5.7**
  - [x] 10.6 Write property test for receive replenishment
    - **Property 5: Receive replenishment**
    - **Validates: Requirements 5.3**
  - [x] 10.7 Write property test for bounded batches
    - **Property 6: Bounded completion batch**
    - **Validates: Requirements 5.6**
  - [x] 10.8 Write example tests for initialization
    - Happy path against `MockHal`, PCI ID matching, attribute parsing, and the no-device case.
    - _Requirements: 4.1, 4.2, 4.3, 4.4, 4.5, 4.7_

- [x] 11. Implement `quack-net`
  - [x] 11.1 Implement `NetDevice` and `NetStack` over smoltcp
    - Interface setup, DHCP socket handling with the 1 s to 64 s backoff function, ARP, ICMP echo, UDP sockets, drop counters, and handling of oversized unfragmentable datagrams.
    - Add an in-memory `NetDevice` for tests.
    - _Requirements: 6.1, 6.2, 6.3, 6.4, 6.5, 6.6, 6.7, 6.8_
  - [x] 11.2 Implement the async `UdpSocket`
    - `recv_from` and `send_to` with waker registration, and waiting on `TxFull` until completions free descriptors.
    - _Requirements: 5.4, 6.9_
  - [x] 11.3 Write property test for ICMP echo
    - **Property 7: ICMP echo reflects payload**
    - **Validates: Requirements 6.3**
  - [x] 11.4 Write property test for UDP delivery
    - **Property 8: UDP delivery to bound sockets**
    - **Validates: Requirements 6.4**
  - [x] 11.5 Write property test for frame accounting
    - **Property 9: Frame accounting**
    - **Validates: Requirements 6.5**
  - [x] 11.6 Write property test for DHCP backoff
    - **Property 10: DHCP backoff schedule**
    - **Validates: Requirements 6.6**
  - [x] 11.7 Write example tests for DHCP, ARP, and lease renewal
    - Scripted DHCP server exchange, ARP request and reply, and renewal without dropping bound sockets.
    - _Requirements: 6.1, 6.2, 6.7_

- [x] 12. Implement `quack-http3`
  - [x] 12.1 Implement HTTP/3 message conversion
    - `h3_headers_to_request` and `response_to_h3_headers`, rejecting invalid pseudo-headers.
    - _Requirements: 8.3, 8.4_
  - [x] 12.2 Write property test for message conversion
    - **Property 12: HTTP/3 message conversion round trip**
    - **Validates: Requirements 8.3, 8.4**
  - [x] 12.3 Implement retry token minting and validation
    - HMAC token bound to client address and original destination connection ID, keyed from the CSPRNG trait.
    - _Requirements: 8.9_
  - [x] 12.4 Write property test for retry tokens
    - **Property 14: Retry token binding**
    - **Validates: Requirements 8.9**
  - [x] 12.5 Implement `QuicServer`, connection table, and limits
    - Per-core receive loop, quiche config with ALPN `h3` and idle timeout, Retry handling, connection limit with stateless refusal, drain, H3 error closing, and request dispatch through `Router::oneshot`.
    - Log connection open and close with peer address and duration.
    - _Requirements: 8.1, 8.2, 8.3, 8.4, 8.5, 8.6, 8.7, 8.8, 8.9, 8.10, 13.2_
  - [x] 12.6 Write property test for malformed datagrams
    - **Property 13: Malformed datagrams are discarded**
    - **Validates: Requirements 8.7**
  - [x] 12.7 Write property test for the connection limit
    - **Property 15: Connection limit**
    - **Validates: Requirements 8.10**
  - [x] 12.8 Implement `TlsCredentials` and `Secret`
    - Redacting `Debug` and `Display`, PEM parsing, and a startup check that logs the reason and refuses to start the server when credentials are missing or unparsable.
    - _Requirements: 9.2, 9.3_
  - [ ]* 12.9 Write property test for credential redaction
    - **Property 16: Credentials are redacted**
    - **Validates: Requirements 9.3**
  - [x] 12.10 Write the host loopback integration test
    - quiche client against the server over an in-memory UDP pair: handshake, ALPN, concurrent streams and connections, idle timeout, H3 violation, garbage credentials, and connection log lines.
    - _Requirements: 8.1, 8.2, 8.5, 8.6, 8.8, 9.2, 13.2_

- [x] 13. Checkpoint: network and driver crates
  - Run `cargo test` for `quack-ena`, `quack-net`, and `quack-http3`. Ask the user if questions arise.

- [x] 14. Implement the boot stub, kernel, and shim
  - [x] 14.1 Implement `quack-boot`
    - UEFI app that reads the memory map, ACPI RSDP, `EFI_RNG_PROTOCOL` seed, and RTC time, loads the embedded kernel ELF, calls `ExitBootServices`, and jumps with `BootInfo`.
    - _Requirements: 1.1, 1.2, 1.3_
  - [x] 14.2 Implement kernel entry, exception vectors, console, and fault reporting
    - Linker script, stack and per-core setup, PL011 and 16550 drivers selected from SPCR, boot banner with version and elapsed time, and abort handlers printing `ESR_EL1`, `FAR_EL1`, and `ELR_EL1` before halting.
    - _Requirements: 1.4, 1.5, 3.5_
  - [x] 14.3 Implement MMU setup, heap, and out-of-memory handling
    - Build page tables with `quack-mem` (W^X, device and write-combining mappings), install the global allocator, and override the allocation error handler.
    - _Requirements: 3.1, 3.2, 3.3, 3.4_
  - [x] 14.4 Implement ACPI, PCI, GICv3, timer, PSCI, and shutdown
    - Parse MCFG, SPCR, MADT, FADT, and GED. Enumerate PCI through ECAM. Program GICv3, the architectural timer, and PSCI conduit. Handle the power-button event by draining and calling `SYSTEM_OFF`.
    - _Requirements: 1.3, 1.6_
  - [x] 14.5 Implement the CSPRNG
    - ChaCha20 seeded from `BootInfo.rng_seed` and mixed with `RNDR` when available, exposed as a `CryptoRng` and through `getrandom`.
    - _Requirements: 8.11_
  - [x] 14.6 Implement `quack-shim`
    - Syscall replacements for `mmap`, `munmap`, `brk`, `futex`, `clock_gettime`, `getrandom`, `write` to the Console, `exit_group`, and thread-local setup. Provide no file-path, open, or block-device calls.
    - _Requirements: 2.1, 2.2, 2.3, 2.4, 7.2_
  - [x] 14.7 Implement the per-core executor and panic handling
    - Per-core tokio `current_thread` runtime, park loop that polls the network, arms the timer, and executes `wfi`, secondary core start via PSCI `CPU_ON`, monotonic clock conversion, task-level panic catching, and a kernel panic handler that prints and halts.
    - _Requirements: 7.1, 7.2, 7.3, 7.4, 7.5, 7.6, 7.7_

- [x] 15. Integrate on target
  - [x] 15.1 Implement the target `Hal` and ENA `NetDevice` adapter
    - PCI BAR mapping (BAR2 write-combining), DMA allocation from `DmaAllocator`, barriers, and halting with a diagnostic when no ENA device exists.
    - _Requirements: 4.1, 4.2, 4.7, 5.1, 5.3_
  - [x] 15.2 Implement the dev-only `quack-virtio-net` backend
    - Minimal virtio-net over PCI behind the `qemu` feature, implementing `NetDevice`.
    - _Requirements: 12.4_
  - [x] 15.3 Wire `quack-app`
    - Order: console, memory, interrupts, PCI, NIC, cores, DHCP, modules, QUIC_Server. Register counters from the driver, stack, server, and logger. Build the Router from generated modules and start per-core servers.
    - _Requirements: 1.1, 5.7, 8.1, 10.3, 13.2, 13.3_

- [x] 16. Implement the `xtask` commands
  - `build`, `package`, `ami` (S3 upload, `import-snapshot`, `register-image --architecture arm64 --boot-mode uefi --ena-support`), and `qemu` (edk2 firmware, virtio-net, serial on stdio).
  - Fail with a message naming the value for invalid configuration.
  - _Requirements: 1.2, 12.1, 12.2, 12.3, 12.4, 12.7_

- [x] 17. Write on-target tests
  - [x] 17.1 Write the QEMU smoke test
    - Boot with 1 and 4 cores, check the boot line, DHCP lease, an HTTP/3 request through a host `quiche-client`, and shutdown through `system_powerdown`.
    - _Requirements: 1.1, 1.4, 1.6, 7.1, 7.4, 7.5, 8.1, 11.4_
  - [x] 17.2 Write fault-injection tests
    - Debug-only triggers for a data abort, allocation failure, task panic, and kernel panic, checking Console output and halting behavior.
    - _Requirements: 1.5, 3.4, 3.5, 7.6, 7.7_

- [x] 18. Checkpoint: full image under QEMU
  - Run `cargo xtask build` and the QEMU tests. Ask the user if questions arise.

- [x] 19. Add the Graviton validation script
  - Script that launches an instance from the registered AMI, fetches the console output, and runs a test client from the same VPC to check ENA bring-up, RSS distribution, and HTTP/3 responses.
  - _Requirements: 1.1, 1.4, 4.5, 5.8_

- [x] 20. Add CI checks
  - `cargo tree` assertions that no filesystem or block-device crates appear in the image graphs, an ELF machine type check for aarch64, clippy with `-D warnings`, and `cargo deny`.
  - _Requirements: 1.2, 2.1, 2.2, 2.3, 2.4, 13.4_

## Notes

- Tasks marked with `*` are optional and can be skipped for a faster prototype.
- Each property test references its design property number and the requirements it validates.
- Requirements 1.1 and 5.8 are fully verified only on a real Graviton instance (task 19).

## Task Dependency Graph

```json
{
  "waves": [
    { "id": 0, "tasks": ["1.1"] },
    { "id": 1, "tasks": ["1.2", "2.1", "2.3", "3.1", "3.3", "5.1", "6.1", "10.1", "12.1", "12.3", "12.8", "14.1"] },
    { "id": 2, "tasks": ["1.3", "2.2", "3.2", "3.4", "5.2", "5.3", "6.2", "7.1", "8", "10.2", "11.1", "12.2", "12.4", "12.9", "14.2"] },
    { "id": 3, "tasks": ["4", "6.3", "7.2", "7.3", "10.3", "10.4", "10.8", "11.2", "11.3", "11.4", "11.5", "11.6", "11.7", "14.3", "14.5"] },
    { "id": 4, "tasks": ["6.4", "6.5", "6.6", "6.7", "6.8", "6.9", "6.10", "7.4", "10.5", "10.6", "10.7", "12.5", "14.4", "14.6"] },
    { "id": 5, "tasks": ["7.5", "12.6", "12.7", "12.10", "14.7", "15.1", "15.2"] },
    { "id": 6, "tasks": ["9", "13", "15.3", "16"] },
    { "id": 7, "tasks": ["17.1", "17.2", "19", "20"] },
    { "id": 8, "tasks": ["18"] }
  ]
}
```
