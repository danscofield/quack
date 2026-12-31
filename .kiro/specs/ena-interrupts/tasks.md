# Implementation Plan: ENA Interrupts

## Overview

Move ENA I/O from pure polling to interrupt-driven wake-ups with adaptive spinning and a poll-only fallback. The plan builds the pure, host-testable layers first (ITS encoding and sizing, MADT and IORT parsing, mode selection, the idle governor), then the ENA changes and the mock interrupt model, then the generic ITS driver against a software ITS. After a checkpoint it adds the bare-metal glue (`irq.rs`, the IRQ vector, the park hook), wires the NIC and the application, and finishes with QEMU and hardware validation tooling and the documentation, including the update of decision D7.

All code is Rust. The unit of work follows `design.md`; requirement numbers refer to `requirements.md`.

## Tasks

- [x] 1. ITS pure layer and interrupt classification
  - [x] 1.1 Create `quack-kernel/src/its.rs` with the pure ITS layer
    - Register offsets and fields (`GITS_CTLR`, `GITS_TYPER`, `GITS_CBASER`, `GITS_CWRITER`, `GITS_CREADR`, `GITS_BASERn`, `GITS_TRANSLATER`), `GitsTyper::decode`, `Cmd` with `encode` and `decode` for MAPC, MAPD, MAPTI, INV, INVALL, INT, DISCARD, SYNC, and `CmdRing`
    - `plan_table`, `encode_baser`, `encode_cbaser`, `encode_propbaser`, `encode_pendbaser`, `itt_bytes`, `lpi_for_core`, `event_for_pair`, `rdbase_field`, and the LPI constants (`LPI_BASE` 8192, `LPI_ID_BITS` 14, `LPI_CONFIG_ENABLE` 0x83)
    - Declare `pub mod its;` in `quack-kernel/src/lib.rs`; check every register and command field position against the GICv3 architecture specification while writing the unit tests (including the collection table BASER type value)
    - _Requirements: 2.3, 2.6, 4.1, 4.2, 4.5, 5.1, 5.2, 5.3, 5.6_
  - [ ]* 1.2 Write property test for ITS command encoding
    - **Property 6: ITS command encoding round-trips**
    - **Validates: Requirements 2.6, 5.1, 5.2, 5.3**
  - [ ]* 1.3 Write property test for table sizing
    - **Property 7: Table sizing covers all ids and respects limits**
    - **Validates: Requirements 2.3**
  - [ ]* 1.4 Write property test for LPI and EventID assignment
    - **Property 12: LPI and EventID assignment is injective and in range**
    - **Validates: Requirements 5.3, 5.6**
  - [x] 1.5 Add LPI registers and `classify_intid` to `quack-kernel/src/gic.rs`
    - Constants: `GICR_CTLR`, `GICR_CTLR_ENABLE_LPIS`, `GICR_CTLR_RWP`, `GICR_PROPBASER` (0x70), `GICR_PENDBASER` (0x78), `GICD_TYPER`, its `LPIS` and ID bits fields, `GICR_TYPER` `PLPIs` and processor number
    - `classify_intid(id, ged_gsiv)` returning spurious (1020 to 1023), timer, GED, LPI (8192 and up), or other
    - _Requirements: 4.1, 4.2, 4.3, 6.2_
  - [ ]* 1.6 Write property test for interrupt classification
    - **Property 16: Interrupt classification**
    - **Validates: Requirements 6.2**

- [x] 2. ACPI MADT ITS entries and IORT
  - [x] 2.1 Parse GIC ITS structures (type 0x0F) in `quack-kernel/src/acpi.rs`
    - Add `ItsInfo { id, base }`, `MAX_ITS`, `Madt::its` and `Madt::its_list`; keep the existing GICC, GICD, and GICR parsing unchanged
    - _Requirements: 1.3, 2.1, 3.5_
  - [x] 2.2 Create `quack-kernel/src/iort.rs` and absorb the IORT table
    - `Iort::parse` (root complex, SMMUv1/v2, SMMUv3, ITS group nodes; ID mappings; at most 4 hops; every offset bounds-checked; checksum), `Iort::device_id`, `IortError`
    - Handle the `IORT` signature in `AcpiInfo::absorb`; add `AcpiInfo::iort`; declare `pub mod iort;`
    - Verify node and mapping field offsets against the IORT specification and the table QEMU generates
    - _Requirements: 3.1, 3.2, 3.3, 3.4, 3.5_
  - [ ]* 2.3 Write property test for IORT translation and parser robustness
    - **Property 8: IORT translation is correct and total**
    - Include unit tests with synthetic tables: direct root complex to ITS group, through an SMMUv3, two root complexes, segment mismatch, truncated node, mapping loop
    - **Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.5**
  - [ ]* 2.4 Write unit tests for MADT ITS parsing
    - Zero, one, and more than `MAX_ITS` entries; selection of the ITS by id
    - _Requirements: 2.1, 3.5_

- [x] 3. Mode selection
  - [x] 3.1 Create `quack-kernel/src/irqmode.rs`
    - `Policy`, `FallbackReason`, `IrqMode`, `IortResult`, `Probe`, `select_mode` with the fixed check order in the design, and a `Display` impl that produces the console wording (`no ITS in MADT`, `nic has no interrupts`, and so on)
    - Declare `pub mod irqmode;`
    - _Requirements: 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8, 1.9, 1.10, 12.1_
  - [ ]* 3.2 Write property test for mode selection
    - **Property 1: Mode selection is total and deterministic**
    - Add one example test per fallback reason and one for the QEMU cases (`its=on` gives `NicHasNoInterrupts`, `its=off` gives `NoIts`)
    - **Validates: Requirements 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8, 1.9, 1.10**

- [x] 4. Idle governor in `quack-kernel/src/executor.rs`
  - [x] 4.1 Implement the governor
    - `SpinPolicy` (10 to 50 µs, double on hit, halve on miss), the cap constants, `sleep_cap_us`, `IdleEnv`, `IdleOutcome`, `CoreIdle` (atomics for `armed`, `wake`, mode; spin and counter state), `idle_turn`, `note_timer_wake` with demotion after `DEMOTE_AFTER_MISSES`
    - Keep `IdlePolicy`, `wake_deadline_us`, `KernelSections`, and `secondary_targets` and their tests; replace the `IDLE` static by one `CoreIdle` per core
    - _Requirements: 1.11, 8.1, 8.2, 8.4, 8.5, 9.1, 9.2, 9.3, 9.4, 9.5, 9.6, 10.1, 10.2, 10.3, 11.1, 11.2_
  - [ ]* 4.2 Write property test for spin window bounds
    - **Property 3: Spin window stays within bounds**
    - **Validates: Requirements 9.5**
  - [ ]* 4.3 Write property test for spin window convergence
    - **Property 4: Spin window converges**
    - **Validates: Requirements 9.3, 9.4**
  - [ ]* 4.4 Write property test for sleep deadlines
    - **Property 5: Sleep deadlines are bounded**
    - **Validates: Requirements 8.5, 10.1, 10.2, 10.3, 11.1, 11.2**
  - [ ]* 4.5 Write property test for the spin window
    - **Property 15: No sleep inside the spin window**
    - **Validates: Requirements 9.1, 9.2**
  - [ ]* 4.6 Write property test for demotion
    - **Property 13: Demotion follows lost interrupts only**
    - **Validates: Requirements 1.11**
  - [ ]* 4.7 Write unit tests for `idle_turn` scenarios
    - Spin then sleep; hit grows the window; armed core skips a second unmask; continuous work writes no unmask; spin applies in both modes; poll-mode interval doubles up to the cap and resets on activity
    - _Requirements: 8.4, 9.1, 9.6, 10.1_

- [x] 5. ENA driver: unmask register, routing, mock interrupt model
  - [x] 5.1 Add the unmask register encoder and `QueuePair::arm_interrupt`
    - `intr_control(rx_delay, tx_delay, unmask, no_moderation_update)` and field constants in `quack-ena/src/{regs,io}.rs`
    - Carry `RingInfo::cq_unmask` of the TX CQ into `QueueIo` and add `QueuePair::arm_interrupt` (writes `0xC000_0000` to that BAR0 offset) and `QueuePair::interrupts_routed`; both are no-ops until routing has succeeded
    - _Requirements: 7.3, 7.4, 8.1, 13.1, 13.2, 13.3_
  - [x] 5.2 Add MSI-X routing to `quack-ena`
    - `Msix::route_io_vectors`, `Msix::unroute`, `EnaDevice::route_interrupts(MsiTarget::Its { translater_pa })`, `EnaDevice::unroute_interrupts`, `EnaDevice::msix_vectors`
    - Entries `1..=pairs` get address, data = index, mask bit cleared (write each entry masked first, then address and data, then unmask); entry 0 and the rest stay masked at the sink; verify by readback and restore on any mismatch
    - _Requirements: 7.1, 7.2, 7.3, 7.5_
  - [x] 5.3 Add the interrupt model to the mock
    - CQ unmask register writes arm a CQ; a completion on an armed CQ whose vector is unmasked (MSI-X enabled, function mask clear) records an `MsiMessage { address, data }` and disarms; a masked vector sets its PBA bit instead; `take_msi()`, `drop_next_msi(n)`, and a log of unmask register writes
    - _Requirements: 14.1, 14.2, 14.3_
  - [x] 5.4 Add the Linux-initial-interval re-arm variant behind the `ena-probe` feature
    - `GET_FEATURE(INTERRUPT_MODERATION)` to read `intr_delay_resolution`, and an `arm_interrupt` variant that writes `intr_control(20 / res, 64 / res, true, false)` as Linux does on its first unmask; selected by an `ena-probe` knob only, default off (open question Q3)
    - _Requirements: 13.1, 13.3_
  - [ ]* 5.5 Write property test for unmask register encoding
    - **Property 10: Unmask register encoding**
    - **Validates: Requirements 13.1, 13.2, 13.3**
  - [ ]* 5.6 Write property test for MSI-X routing
    - **Property 9: MSI-X routing programs exactly the I/O vectors**
    - Include a unit test where a readback mismatch restores every entry to masked at the sink
    - **Validates: Requirements 7.1, 7.2, 7.5**
  - [ ]* 5.7 Write property test for poll mode
    - **Property 11: Poll mode never touches the interrupt path**
    - **Validates: Requirements 1.8, 1.9, 7.3, 7.4**
  - [ ]* 5.8 Write unit tests for the mock interrupt model
    - One message per arm; masked vector sets PBA and sends nothing; message loss; unmask write without routing does not arm
    - _Requirements: 14.1, 14.2, 14.3_

- [x] 6. NIC trait and adapter
  - [x] 6.1 Extend `NetDevice` and implement it for the ENA queue
    - Add defaulted `irq_capable()` and `arm_irq()` to `NetDevice` in `quack-net/src/lib.rs`; implement them in `quack-kernel/src/nic.rs` for `EnaNic` and `EnaQueueNic` through `QueuePair`; the virtio device keeps the defaults
    - _Requirements: 1.8, 7.4, 8.1_
  - [ ]* 6.2 Write unit tests for the adapter
    - `arm_irq` writes the unmask register only after `route_interrupts`; `irq_capable` follows routing
    - _Requirements: 7.3, 7.4, 8.1_

- [x] 7. ITS driver against a software ITS
  - [x] 7.1 Add `ItsHw` and `ItsDriver` to `quack-kernel/src/its.rs`
    - `init` (disable, wait quiescent, BASER loop with page size retry and shareability readback, command queue, enable last), `map_device`, `map_collection`, `map_event`, `invalidate`, `raise`, `discard`, and the `submit` routine with the 100 ms bound, stall check, and cache cleaning when not coherent
    - _Requirements: 2.1, 2.2, 2.3, 2.4, 2.5, 2.6, 2.7, 2.8, 5.1, 5.2, 5.3_
  - [x] 7.2 Add `FakeIts` for host tests (`quack-kernel/src/its/fake.rs`, `#[cfg(test)]`)
    - Decodes the command queue; keeps device, collection, and translation state; records pending LPIs per redistributor; modes for page size acceptance, non-shareable readback, stall, no progress, and dropped `INT`; logs register writes
    - _Requirements: 14.4_
  - [ ]* 7.3 Write property test for translation
    - **Property 14: Translation delivers to the owning core**
    - Add example tests for write ordering (disable and quiesce before BASER, enable last) and for the LPI configuration byte followed by `INV` and `SYNC`
    - **Validates: Requirements 2.2, 2.6, 2.8, 4.5, 5.1, 5.2, 5.3, 5.4, 14.4**
  - [ ]* 7.4 Write unit tests for ITS error paths
    - No accepted page size, non-shareable readback triggers cleaning, stalled queue, timeout, self-test with a dropped `INT`
    - _Requirements: 2.4, 2.5, 2.7, 5.5_

- [ ] 8. Re-arm model test
  - [ ]* 8.1 Write property test for the re-arm race
    - **Property 2: Re-arm never loses a wake-up**
    - Drive `idle_turn` through an `IdleEnv` backed by a `MockHal` queue pair and a modelled core (pending message, wake flag, sleeping), injecting arrivals at every env call boundary
    - **Validates: Requirements 8.1, 8.2, 8.3**

- [x] 9. Configuration, QEMU option, and decision record
  - [x] 9.1 Add `[net] interrupts` to the build configuration
    - `NetConfig { interrupts: Auto | Off }` in `quack-config/src/lib.rs` (default `auto`, invalid values name `net.interrupts`); emit `NET_INTERRUPTS` from `quack-app/build.rs`
    - _Requirements: 1.9, 17.2_
  - [ ]* 9.2 Write tests for the configuration
    - Default, `auto`, `off`, and an invalid value
    - _Requirements: 1.9_
  - [x] 9.3 Add `--its on|off` to `cargo xtask qemu`
    - Pass `-M virt,gic-version=3,its=on|off` from `qemu_args`; default `on`; extend the `qemu_args` unit test
    - _Requirements: 15.1_
  - [x] 9.4 Update decision D7 in `.kiro/specs/quack-unikernel/design.md`
    - Mark D7 as superseded by `ena-interrupts` for ENA I/O when interrupts are available, keep its text as the poll-only fallback description, and update the traceability lines that name D7 (requirements 5 and 7)
    - _Requirements: 17.1_

- [x] 10. Checkpoint - Pure layers, models, and configuration
  - Ensure all tests pass, ask the user if questions arise.

- [x] 11. Kernel glue (bare metal)
  - [x] 11.1 Create `quack-kernel/src/irq.rs`
    - `TargetItsHw` (map the 128 KiB ITS frame as device memory, DMA allocation, `dc cvac` clean, clock), global state, `prepare` (stages 1 to 4 of the design, returns the Probe results and the `GITS_TRANSLATER` address), `attach_core` (redistributor tables, `EnableLPIs`, MAPC, MAPTI, config byte, INV, self-test through `ICC_IAR1_EL1` and `ICC_EOIR1_EL1`), `on_lpi`, `note_wake`, `take_wake`, `clear_wake`, per-core counters
    - Print the probe lines for open questions Q1, Q2, Q4, and Q5 (MADT ITS entries, `GITS_TYPER`, `GICD_TYPER`, IORT mappings, `EnableLPIs` state, readback shareability) and the console lines of requirement 12
    - Declare the module under the bare-metal `cfg` in `lib.rs`
    - _Requirements: 1.3, 1.4, 1.5, 1.7, 1.10, 2.1, 4.1, 4.2, 4.3, 4.4, 4.5, 5.1, 5.2, 5.3, 5.4, 5.5, 6.1, 6.3, 6.4, 12.1, 12.2_
  - [x] 11.2 Handle LPIs in `platform::irq_entry`
    - Replace the spurious test by `classify_intid`; dispatch LPIs to `irq::on_lpi` before `end_of_interrupt`; call `irq::note_wake` from the timer branch
    - _Requirements: 6.1, 6.2, 6.3, 6.4_
  - [x] 11.3 Rewrite `runtime::park_once` around `idle_turn`
    - Add `open_connections` and `arm_interrupt` (defaulted) to `NetPoller`; a `KernelEnv` implementing `IdleEnv`; clear the wake flag before the poll; `sleep_until_event` (mask IRQs, test the wake flag, `wfi`, unmask IRQs); keep the tick-task wake and the shutdown clamp in `arm_timer`; update the module documentation
    - _Requirements: 8.1, 8.2, 8.3, 8.5, 8.6, 9.1, 9.2, 9.6, 10.1, 10.3, 11.1, 11.3_

- [x] 12. NIC and application wiring
  - [x] 12.1 Call the ITS stages from NIC bring-up
    - In `nic::target::init_device`: after `probe_with`, call `irq::prepare` with the ENA function, pair count, and MSI-X vector count; on success call `route_interrupts`; on any failure leave the device masked and record the `FallbackReason`
    - In `quack-app/src/virtio.rs`: call `irq::prepare` with the virtio-net function, zero pairs, and `nic_has_interrupts = false` (no routing)
    - _Requirements: 1.5, 1.6, 1.7, 1.8, 7.1, 7.5_
  - [x] 12.2 Attach each core and publish counters in `quack-app`
    - `app::per_core_init`: call `irq::attach_core(core)` for cores that own a queue pair and store the resulting mode in `CoreIdle`
    - `poller.rs`: implement `NetPoller::arm_interrupt` and `open_connections`; mirror the new counters into the `StatsRegistry` (`IRQ_NAMES` in `stats.rs`); append the mode and counters to the end of the heartbeat line
    - _Requirements: 1.10, 12.2, 12.3, 12.4_
  - [ ]* 12.3 Write unit tests for the wiring
    - `IRQ_NAMES` length and mirror deltas; the heartbeat line still matches `core [0-9]+: polls .* q([0-9]+) rx ([0-9]+)`; console formatters for the mode and per-core lines
    - _Requirements: 12.1, 12.2, 12.3, 12.4_

- [x] 13. Checkpoint - Kernel and application build and tests
  - Ensure all tests pass, ask the user if questions arise.

- [x] 14. Validation tooling and documentation
  - [ ]* 14.1 Extend the QEMU smoke test
    - In `xtask/tests/qemu_smoke.rs`, run `its=on` and `its=off` with 1 and 4 cores: check the self-test line for core 0 and `irq: mode poll (nic has no interrupts)` with `its=on`, `irq: mode poll (no ITS in MADT)` with `its=off`, and the existing request checks in both
    - _Requirements: 15.2, 15.3, 15.4_
  - [x] 14.2 Extend `scripts/graviton-validate.sh`
    - `EXPECT_IRQ_MODE=interrupt|poll|any` checks the mode line; with `interrupt`, every queue that received frames must report a nonzero interrupt count in its heartbeat line; document the variable in the script header
    - _Requirements: 16.1, 16.2, 16.4_
  - [x] 14.3 Add `scripts/irq-compare.sh`
    - Launch two images that differ only in `[net] interrupts`, collect idle wake-ups per second from two heartbeat lines (no connections, one idle connection), ICMP and HTTP/3 latency (p50, p99) after an idle gap, and HTTP/3 latency under 16 concurrent clients; print a comparison table; run on c7g.xlarge and t4g.xlarge
    - _Requirements: 16.3, 16.4_
  - [x] 14.4 Document the feature in `README.md`
    - `[net] interrupts`, the fallback reasons, the console lines, the counters, the QEMU `--its` option, and how to run the comparison
    - _Requirements: 17.2_

- [x] 15. Final checkpoint - Ensure all tests pass
  - Ensure all tests pass, ask the user if questions arise.

## Notes

- Tasks marked with `*` are optional and can be skipped for a faster MVP. The property tests are the main evidence for the re-arm race, the spin policy, and the mode selection, so skip them with care.
- Each task references specific requirements for traceability.
- The hardware probe lines of task 11.1 answer open questions Q1, Q2, Q4, and Q5 in the design. Run one c7g.xlarge and one t4g.xlarge image with them before relying on interrupt mode, and revisit the design if the ITS or IORT is missing.
- Task 5.4 is the hedge for open question Q3 (Nitro behavior on the first unmask). Use it only if hardware shows no interrupt with the default `0xC000_0000` write.
- The default sleep cap with open connections stays at 1 ms. Raising it needs tokio's next timer deadline (open question Q6) and belongs to a follow-up spec.
- This workflow only creates the spec documents. Implementation starts by opening this file and choosing "Start task" on an item.

## Task Dependency Graph

```json
{
  "waves": [
    { "id": 0, "tasks": ["1.1", "1.5", "2.1", "4.1", "5.1", "9.1", "9.3", "9.4"] },
    { "id": 1, "tasks": ["1.2", "1.3", "1.4", "1.6", "2.2", "4.2", "4.3", "4.4", "4.5", "4.6", "5.2", "6.1", "7.1", "9.2"] },
    { "id": 2, "tasks": ["2.3", "2.4", "3.1", "4.7", "5.3", "5.4", "6.2", "7.2"] },
    { "id": 3, "tasks": ["3.2", "5.5", "5.6", "5.7", "5.8", "7.3", "7.4", "8.1"] },
    { "id": 4, "tasks": ["10"] },
    { "id": 5, "tasks": ["11.1"] },
    { "id": 6, "tasks": ["11.2", "11.3", "12.1"] },
    { "id": 7, "tasks": ["12.2"] },
    { "id": 8, "tasks": ["12.3"] },
    { "id": 9, "tasks": ["13"] },
    { "id": 10, "tasks": ["14.1", "14.2", "14.3", "14.4"] },
    { "id": 11, "tasks": ["15"] }
  ]
}
```
