# Requirements Document

## Introduction

QUACK polls the ENA queue pair of each core on every executor turn. An idle core arms the architectural timer at an interval that doubles from 50 µs to 1 ms and executes `wfi`. The first packet after an idle period waits up to 1 ms, and an idle core wakes up to 1000 times per second.

This feature adds interrupt-driven wake-ups for ENA I/O queues, adaptive spinning before sleep, and a poll-only fallback. It requires a GICv3 Interrupt Translation Service driver, ACPI MADT and IORT parsing, and changes to the ENA driver, the executor, and the validation tooling. It follows the design in `design.md` and supersedes decision D7 of the `quack-unikernel` spec, which deferred MSI-X and ITS setup. It builds on `ena-c7g-create-cq`, which already enables MSI-X with every vector masked.

Assumptions:

- Core `i` owns ENA queue pair `i`, MSI-X vector `i + 1`, and one LPI. The admin queue and the AENQ stay polled on vector 0.
- The timer interrupt and the power-button interrupt already exist. This feature only makes them set the shared wake flag.
- The QEMU path uses virtio-net, which stays polled. QEMU exercises the ITS driver and the fallback, not ENA interrupts.
- ENA moderation is out of scope for the first version. The unmask register encoder leaves room for it.

## Glossary

- **Interrupt_Mode**: A per-core state in which the core sleeps in `wfi` and an ENA MSI-X message wakes it through an LPI.
- **Poll_Mode**: A per-core state in which the core never writes the CQ unmask register and sleeps on the timer back-off only.
- **Fallback_Reason**: The single value that names why a core is in Poll_Mode.
- **Mode_Selector**: The pure function `select_mode` that maps probe results to Interrupt_Mode or Poll_Mode with a Fallback_Reason.
- **ITS**: The GICv3 Interrupt Translation Service.
- **ITS_Driver**: The kernel component in `quack-kernel/src/its.rs` that programs the ITS.
- **Command_Queue**: The ITS command ring programmed through `GITS_CBASER`, `GITS_CWRITER`, and `GITS_CREADR`.
- **LPI**: A GICv3 Locality-specific Peripheral Interrupt, INTID 8192 or higher.
- **DeviceID**: The identifier the ITS uses to translate a message from a device.
- **EventID**: The value in the MSI-X message data. It selects an interrupt translation entry of a DeviceID.
- **Collection**: An ITS object that binds mapped events to one redistributor. Its ID equals the dense core id.
- **IORT_Parser**: The component in `quack-kernel/src/iort.rs` that translates a PCI requester ID to an ITS id and DeviceID.
- **Interrupt_Handler**: The LPI and timer branches of `irq_entry` in `quack-kernel/src/platform.rs`.
- **Wake_Flag**: A per-core atomic flag set by the Interrupt_Handler and tested before `wfi`.
- **Armed**: The per-core state in which the ENA vector has been unmasked by a write to the CQ unmask register and has not fired since.
- **Idle_Governor**: The function `idle_turn` and its per-core state, which decides between running, spinning, and sleeping.
- **Spin_Window**: The time after the last activity during which a core keeps polling instead of sleeping.
- **Park_Hook**: The `park_once` function that tokio calls when a core has no runnable task.
- **ENA_Driver**: The `quack-ena` crate.
- **Mock_ENA**: The software ENA device in `quack-ena/src/mock.rs`.
- **Fake_ITS**: A software ITS used by host tests that decodes the Command_Queue and records pending LPIs.
- **Network_Stack**: The per-core smoltcp-based stack of `quack-net`.
- **Console**: The serial output of the kernel and the application.
- **Stats_Registry**: The `StatsRegistry` of `quack-counters`.
- **Heartbeat**: The per-core log line the poller writes every 10 seconds.
- **Build_System**: `cargo xtask` and `quack-app/build.rs`.
- **Validation_Script**: `scripts/graviton-validate.sh` and `scripts/irq-compare.sh`.
- Other terms (Kernel_Runtime, Executor, ENA queue pair, QUIC_Server) are defined in the `quack-unikernel` requirements.

## Requirements

### Requirement 1: Mode selection and fallback

**User Story:** As an operator, I want each core to use interrupts only when every prerequisite holds and to fall back to polling otherwise, so that a missing feature never breaks networking.

#### Acceptance Criteria

1. THE Mode_Selector SHALL map every combination of probe results to exactly one of Interrupt_Mode or Poll_Mode with exactly one Fallback_Reason, and SHALL return the same result for the same probe results.
2. THE Mode_Selector SHALL return Interrupt_Mode if and only if the policy is automatic and every stage of the probe succeeded.
3. IF the ACPI MADT lists no GIC ITS structure, THEN THE Mode_Selector SHALL return Poll_Mode with the reason `NoIts`.
4. IF the GIC does not support LPIs, or `GICR_CTLR.EnableLPIs` is already set when the kernel programs the redistributor, THEN THE Mode_Selector SHALL return Poll_Mode with the reason `NoLpiSupport` or `LpisPreEnabled` respectively.
5. IF the ACPI IORT is absent, THEN THE Mode_Selector SHALL return Poll_Mode with the reason `NoIort`, and IF the IORT has no mapping for the ENA requester ID, THEN THE Mode_Selector SHALL return Poll_Mode with the reason `NoIortMapping`.
6. IF the MSI-X table of the ENA function has fewer entries than the queue pair count plus one, THEN THE Mode_Selector SHALL return Poll_Mode with the reason `TooFewVectors`.
7. IF the ITS initialization or the device mapping fails, THEN THE Mode_Selector SHALL return Poll_Mode with the reason `ItsInitFailed`, and IF the ENA_Driver cannot route the MSI-X vectors, THEN THE Mode_Selector SHALL return Poll_Mode with the reason `DeviceRejected`.
8. WHERE the network device has no interrupt support, THE Mode_Selector SHALL return Poll_Mode with the reason `NicHasNoInterrupts` after all ITS stages have been evaluated.
9. WHERE the build configuration sets `[net] interrupts = "off"`, THE Mode_Selector SHALL return Poll_Mode with the reason `Disabled`.
10. IF the attach or the self-test of one core fails, THEN THE Kernel_Runtime SHALL place only that core in Poll_Mode with the reason `AttachFailed` or `SelfTestFailed` and SHALL keep the other cores in their selected mode.
11. WHILE a core is in Interrupt_Mode, IF 16 consecutive timer wake-ups of that core find completions with no LPI in between, THEN THE Idle_Governor SHALL place the core in Poll_Mode with the reason `LostInterrupts`.

### Requirement 2: ITS initialization

**User Story:** As a kernel developer, I want a GICv3 ITS driver that sets up the translation tables and command queue, so that MSI-X messages can be translated to LPIs.

#### Acceptance Criteria

1. WHEN the MADT lists a GIC ITS structure that the IORT mapping selects, THE ITS_Driver SHALL map the 128 KiB ITS frame as device memory and decode `GITS_TYPER`.
2. WHEN the ITS_Driver initializes the ITS, THE ITS_Driver SHALL clear `GITS_CTLR.Enabled` and wait for `GITS_CTLR.Quiescent` before it programs any `GITS_BASER` or `GITS_CBASER`.
3. THE ITS_Driver SHALL size the device table to cover the DeviceID of the ENA function and the collection table (when the ITS has one in memory) to cover all cores, using at most 256 pages per table and a two-level table when a flat table would exceed that limit and the ITS supports it.
4. WHEN a `GITS_BASER` readback reports a page size different from the one written, THE ITS_Driver SHALL retry with the next smaller page size of 64 KiB, 16 KiB, and 4 KiB, and IF none is accepted, THEN THE ITS_Driver SHALL fail with a page size error.
5. IF a `GITS_BASER`, `GITS_CBASER`, `GICR_PROPBASER`, or `GICR_PENDBASER` readback reports non-shareable, THEN THE ITS_Driver SHALL clean the data cache after every write to the memory that register describes.
6. WHEN the ITS_Driver submits commands, THE ITS_Driver SHALL write them to the Command_Queue without overwriting an unread slot, update `GITS_CWRITER`, and wait until `GITS_CREADR` equals `GITS_CWRITER`, ending each group of commands with `SYNC`.
7. IF `GITS_CREADR` reports a stall or does not reach `GITS_CWRITER` within 100 ms, THEN THE ITS_Driver SHALL return an error and THE Kernel_Runtime SHALL select Poll_Mode with the reason `ItsInitFailed`.
8. THE ITS_Driver SHALL set `GITS_CTLR.Enabled` only after the tables and the Command_Queue are programmed.

### Requirement 3: IORT DeviceID derivation

**User Story:** As a kernel developer, I want the DeviceID of the ENA function taken from the ACPI IORT, so that the ITS translates its messages without a guessed identifier.

#### Acceptance Criteria

1. WHEN the IORT contains a PCI root complex node for the ENA function's PCI segment with an ID mapping that covers its requester ID, THE IORT_Parser SHALL return the ITS id and the DeviceID equal to the output base plus the requester ID minus the input base.
2. WHERE an ID mapping targets an SMMU node, THE IORT_Parser SHALL follow that node's ID mappings to an ITS group node, up to four hops.
3. IF no ID mapping covers the requester ID, THEN THE IORT_Parser SHALL return no result.
4. IF the IORT is truncated, has a bad signature, bad checksum, or an offset outside the table, or contains a mapping loop, THEN THE IORT_Parser SHALL return an error and SHALL NOT read outside the table.
5. THE Kernel_Runtime SHALL use the ITS whose id in the MADT equals the ITS id that the IORT mapping names.

### Requirement 4: LPI configuration

**User Story:** As a kernel developer, I want the LPI tables and redistributor settings in place before any LPI is mapped, so that interrupts are delivered to the right core.

#### Acceptance Criteria

1. THE Kernel_Runtime SHALL allocate one LPI configuration table of 8192 bytes for INTIDs 8192 to 16383, shared by all redistributors, and SHALL program `GICR_PROPBASER` of each participating redistributor with it and with 14 ID bits.
2. WHEN a core attaches, THE Kernel_Runtime SHALL allocate a zeroed, 64 KiB aligned, 64 KiB pending table for that core's redistributor and SHALL program `GICR_PENDBASER` with it and with `PTZ` set.
3. WHEN both base registers of a redistributor are programmed, THE Kernel_Runtime SHALL set `GICR_CTLR.EnableLPIs` and wait for `GICR_CTLR.RWP` to clear.
4. IF `GICR_CTLR.EnableLPIs` is already set before the base registers are programmed, THEN THE Kernel_Runtime SHALL leave the redistributor unchanged and place the core in Poll_Mode.
5. WHEN the Kernel_Runtime enables an LPI, THE Kernel_Runtime SHALL write its configuration byte with priority `0x80`, the reserved bit set, and the enable bit set, make the write visible to the ITS, and issue `INV` for the event followed by `SYNC`.

### Requirement 5: Device, collection, and event mapping

**User Story:** As a kernel developer, I want each core's queue vector mapped to a distinct LPI that targets that core, so that a message wakes the core that owns the queue.

#### Acceptance Criteria

1. WHEN a core attaches, THE ITS_Driver SHALL issue `MAPC` for the collection whose ID equals the core id, using the redistributor identification that `GITS_TYPER.PTA` selects, followed by `SYNC`.
2. WHEN the ENA function is prepared, THE ITS_Driver SHALL issue `MAPD` once for the DeviceID with an interrupt translation table that is 256-byte aligned and holds at least `pairs + 1` events, followed by `SYNC`.
3. WHEN a core attaches, THE ITS_Driver SHALL issue `MAPTI` that maps the EventID `pair + 1` of the DeviceID to the LPI `8192 + core` in the core's collection.
4. WHEN a core attaches, THE Kernel_Runtime SHALL run a self-test that maps EventID 0 to the core's LPI, raises it with `INT`, acknowledges the interrupt through `ICC_IAR1_EL1` within 1 ms, ends it through `ICC_EOIR1_EL1`, and removes the mapping with `DISCARD`.
5. IF the self-test acknowledges a different INTID, does not complete within 1 ms, or a command fails, THEN THE Kernel_Runtime SHALL place the core in Poll_Mode with the reason `SelfTestFailed`.
6. THE Kernel_Runtime SHALL assign a different LPI to every core and a different non-zero EventID to every queue pair, within the configured LPI range.

### Requirement 6: LPI exception path

**User Story:** As a kernel developer, I want the IRQ vector to handle LPIs without treating them as spurious, so that a message wakes the sleeping core.

#### Acceptance Criteria

1. WHEN the Interrupt_Handler acknowledges the LPI that belongs to the current core, THE Interrupt_Handler SHALL increment that core's interrupt counter, clear that core's Armed state, set that core's Wake_Flag, and end the interrupt.
2. THE Interrupt_Handler SHALL treat INTIDs 1020 to 1023 as spurious and SHALL treat INTIDs of 8192 and higher as interrupts to dispatch.
3. IF the Interrupt_Handler acknowledges an LPI that does not belong to the current core, THEN THE Interrupt_Handler SHALL count it as unexpected, end the interrupt, and leave the Wake_Flag unchanged.
4. WHEN the Interrupt_Handler handles the timer interrupt, THE Interrupt_Handler SHALL set the current core's Wake_Flag.

### Requirement 7: ENA MSI-X routing

**User Story:** As a kernel developer, I want the ENA I/O vectors aimed at the ITS only after the ITS path is proven, so that a failure leaves the device as safe as it is today.

#### Acceptance Criteria

1. WHEN the ITS stages have succeeded, THE ENA_Driver SHALL set the message address of MSI-X entries `1` to `pairs` to the physical address of `GITS_TRANSLATER`, set their data to the entry index, and clear their mask bit.
2. THE ENA_Driver SHALL keep MSI-X entry 0 masked and aimed at the private sink page, and SHALL continue to poll the admin queue and the AENQ.
3. WHILE a device is in Poll_Mode, THE ENA_Driver SHALL keep every MSI-X entry masked and aimed at the private sink page and SHALL NOT write any CQ interrupt unmask register.
4. THE ENA_Driver SHALL NOT write the CQ interrupt unmask register of a queue pair until the owning core has attached and selected Interrupt_Mode.
5. IF routing the MSI-X entries fails, THEN THE ENA_Driver SHALL restore every entry to masked and aimed at the sink page and SHALL report the failure to the Mode_Selector.

### Requirement 8: NAPI-style hybrid I/O

**User Story:** As a service owner, I want an interrupt to wake an idle core and the core to poll until empty before it sleeps again, so that the first packet after an idle period is not delayed by a timer interval.

#### Acceptance Criteria

1. WHEN a core in Interrupt_Mode has found no work and its Spin_Window has elapsed and the core is not Armed, THE Idle_Governor SHALL write the CQ unmask register of the core's queue pair, set the core Armed, and poll the queue pair once more before it decides to sleep.
2. IF the poll after the unmask write finds work, THEN THE Idle_Governor SHALL return to running without sleeping and SHALL count a re-arm race.
3. WHEN the Park_Hook sleeps, THE Park_Hook SHALL mask IRQs on the core, test and clear the Wake_Flag, execute `wfi` only if the flag was clear, and unmask IRQs afterwards.
4. WHILE a core is not Armed because an interrupt woke it, THE Idle_Governor SHALL NOT write the CQ unmask register until the core has found no work and its Spin_Window has elapsed.
5. WHEN the Park_Hook sleeps, THE Park_Hook SHALL arm the timer for a deadline within the sleep cap of the current mode.
6. WHEN a poll finds work, THE ENA_Driver SHALL process at most `ENA_POLL_BUDGET` completions per direction, and THE Executor SHALL continue without sleeping while polls find work.

### Requirement 9: Adaptive spinning

**User Story:** As a service owner, I want a core to keep polling for a short time after traffic, so that packets that follow closely do not pay the cost of a sleep and a wake-up.

#### Acceptance Criteria

1. WHEN a poll finds work, THE Idle_Governor SHALL set the end of the Spin_Window to the current time plus the current window length.
2. WHILE the current time is before the end of the Spin_Window and the poll finds no work, THE Idle_Governor SHALL return to running without arming the timer or executing `wfi`.
3. WHEN a poll finds work after at least one empty spin turn in the same Spin_Window, THE Idle_Governor SHALL set the window length to twice its value, limited to 50 µs.
4. WHEN a Spin_Window ends without finding work, THE Idle_Governor SHALL set the window length to half its value, limited to 10 µs from below.
5. THE Idle_Governor SHALL keep the window length between 10 µs and 50 µs and SHALL start each core at 10 µs.
6. THE Idle_Governor SHALL apply the Spin_Window in both Interrupt_Mode and Poll_Mode.

### Requirement 10: Poll-mode back-off

**User Story:** As an operator, I want the poll-only fallback to keep working as it does today, with a tunable cap, so that machines without interrupts do not regress.

#### Acceptance Criteria

1. WHILE a core is in Poll_Mode and its Spin_Window has elapsed, THE Idle_Governor SHALL arm the timer with an interval that starts at 50 µs, doubles on each idle turn up to the sleep cap, and returns to 50 µs after activity.
2. THE Idle_Governor SHALL select the Poll_Mode sleep cap as a function of the number of open connections of the core, with a default of 1000 µs for both zero and more open connections.
3. THE Idle_Governor SHALL arm the timer for the earliest of the interval, the Network_Stack deadline, and the shutdown deadline.

### Requirement 11: Executor deadlines in Interrupt_Mode

**User Story:** As a service owner, I want timers (QUIC loss recovery, idle timeouts, drain) to keep firing while cores sleep on interrupts, so that sleeping longer does not break timer-driven behavior.

#### Acceptance Criteria

1. WHILE a core is in Interrupt_Mode and Armed, THE Park_Hook SHALL arm the timer for the earlier of the sleep cap and the Network_Stack deadline.
2. THE Idle_Governor SHALL select the Interrupt_Mode sleep cap as 10 ms when the core has no open connection and as 1 ms when it has at least one.
3. WHILE a shutdown is draining, THE Park_Hook SHALL clamp the timer deadline to the end of the grace period as it does today.

### Requirement 12: Observability

**User Story:** As an operator, I want the chosen mode and the interrupt, spin, and wake-up counts on the console and in the counters, so that I can verify behavior and compare modes.

#### Acceptance Criteria

1. WHEN the Mode_Selector has decided, THE Kernel_Runtime SHALL print one Console line that names the mode and, for Poll_Mode, the Fallback_Reason.
2. WHEN a core attaches or is demoted, THE Kernel_Runtime SHALL print one Console line with the core id, its mode, its LPI and EventID in Interrupt_Mode, and the reason in Poll_Mode.
3. THE Kernel_Runtime SHALL register per-core counters for interrupts taken, spurious wake-ups, re-arms, re-arm races, watchdog hits, spin turns, spin hits, spin misses, parks, sleeps, and timer wake-ups in the Stats_Registry.
4. THE poller SHALL append the mode and these counters to the end of the Heartbeat line and SHALL keep the existing prefix `core N: polls P` and the `qQ rx R` field in their current order.

### Requirement 13: Interrupt moderation readiness

**User Story:** As a developer, I want the unmask register encoder to carry the moderation fields, so that moderation can be added later without changing the call sites.

#### Acceptance Criteria

1. THE ENA_Driver SHALL build the CQ unmask register value with receive delay in bits 14:0, transmit delay in bits 29:15, the unmask flag in bit 30, and the no-moderation-update flag in bit 31.
2. THE ENA_Driver SHALL write `0xC000_0000` when it re-arms a queue pair, so that no moderation interval is configured.
3. WHERE interrupt moderation delays are configured, THE ENA_Driver SHALL place them in their fields and clear the no-moderation-update flag.

### Requirement 14: Test models

**User Story:** As a developer, I want software models of the ENA interrupt behavior and of the ITS, so that the logic is tested on the host before it runs on hardware.

#### Acceptance Criteria

1. WHILE a Mock_ENA vector is unmasked in the MSI-X table, MSI-X is enabled, and the CQ unmask register has been written with the unmask flag, THE Mock_ENA SHALL record one message with the table entry's address and data when a completion arrives on that CQ and SHALL then treat the vector as masked.
2. WHILE a Mock_ENA vector is masked in the MSI-X table, THE Mock_ENA SHALL record no message when a completion arrives and SHALL set the vector's pending bit.
3. WHERE a test requests message loss, THE Mock_ENA SHALL discard the next requested number of messages.
4. THE Fake_ITS SHALL execute the commands the ITS_Driver submits, keep the device, collection, and translation state, and record each LPI that becomes pending at each redistributor.

### Requirement 15: QEMU smoke test

**User Story:** As a developer, I want the QEMU smoke test to cover the ITS driver and the fallback, so that CI exercises them without ENA hardware.

#### Acceptance Criteria

1. THE Build_System SHALL accept `cargo xtask qemu --its on|off` and pass `its=on` or `its=off` to the `virt` machine.
2. WHEN QEMU runs with `its=on`, THE smoke test SHALL check that the Console shows a successful self-test line for core 0 and the line `irq: mode poll (nic has no interrupts)`, and that the HTTP/3 request succeeds.
3. WHEN QEMU runs with `its=off`, THE smoke test SHALL check that the Console shows the line `irq: mode poll (no ITS in MADT)` and that the HTTP/3 request succeeds.
4. THE smoke test SHALL run both cases with 1 core and with 4 cores.

### Requirement 16: Hardware validation and comparison

**User Story:** As a service owner, I want to measure idle wake-ups and latency in poll and interrupt mode on c7g.xlarge and t4g.xlarge, so that I can decide whether the feature earns its complexity.

#### Acceptance Criteria

1. WHERE `EXPECT_IRQ_MODE` is set, THE Validation_Script SHALL fail unless the Console shows the expected mode line.
2. WHERE `EXPECT_IRQ_MODE` is `interrupt`, THE Validation_Script SHALL fail unless every queue that received frames reports a nonzero interrupt count in its Heartbeat line.
3. THE Validation_Script SHALL report, for two images that differ only in `[net] interrupts`, the idle wake-ups per second with no connections and with one idle connection, and the p50 and p99 of ICMP round-trip time and of HTTP/3 request time after an idle gap, and under 16 concurrent clients.
4. THE Validation_Script SHALL run on both c7g.xlarge and t4g.xlarge.

### Requirement 17: Documentation and decision record

**User Story:** As a maintainer, I want the decision record and the user documentation to match the behavior, so that D7 is not read as current.

#### Acceptance Criteria

1. THE `quack-unikernel` design SHALL state in decision D7 that the `ena-interrupts` spec supersedes it for ENA I/O when interrupts are available.
2. THE README SHALL document `[net] interrupts`, the fallback reasons, the console lines, and the counters.
