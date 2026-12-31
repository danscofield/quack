# Design Document: ENA Interrupts

## Overview

QUACK polls its ENA queue pair on every executor turn. When a core runs out of work it arms the architectural timer at an adaptive interval (50 µs doubling to 1 ms) and executes `wfi`. The first packet after an idle period waits up to 1 ms (about 0.5 ms on average), and an idle core wakes up to 1000 times per second. Under sustained load polling is already close to optimal, so the cost sits entirely in the idle and low-load regimes.

This feature adds interrupt-driven wake-ups for ENA I/O queues with three cooperating mechanisms:

1. **NAPI-style hybrid.** An MSI-X message from the ENA wakes the owning core through a GICv3 LPI. The device masks the vector by itself when it fires, so the core polls with the interrupt effectively masked until the queue is empty. It then re-arms by writing the per-CQ interrupt unmask register, polls once more to close the race with a packet that arrived just before the write, and sleeps in `wfi`.
2. **Adaptive spinning.** After real activity a core keeps polling for a spin window (10 to 50 µs) before it sleeps. The window doubles when a spin finds work and halves when it comes up empty. This applies in interrupt mode and in poll-only mode.
3. **Poll-only fallback.** If any prerequisite is missing (no ITS in the MADT, no IORT mapping, too few MSI-X vectors, a failed self-test, the QEMU virtio path), the core keeps today's behavior: the same adaptive spin, then the existing timer back-off.

Delivering MSI-X to an AArch64 guest needs a GICv3 Interrupt Translation Service (ITS). The kernel has no ITS driver, so most of this design is that driver: ITS discovery from the ACPI MADT, DeviceID derivation from the ACPI IORT, LPI configuration and pending tables, ITS device and collection tables, the command queue, and the LPI exception path.

**This spec supersedes decision D7 of `quack-unikernel`** ("Poll-mode ENA I/O in the prototype ... MSI-X is a later optimization", which deferred ITS setup). D7 stays true for the poll-only fallback. A task updates the D7 row in `.kiro/specs/quack-unikernel/design.md` and the two traceability lines that name D7.

It also builds on `ena-c7g-create-cq`: MSI-X is already enabled with every vector masked and every message aimed at a private DMA sink page, queue pair `i` already uses vector `i + 1`, and the admin queue uses vector 0. That spec's invariant ("nothing may ever be delivered") is relaxed in interrupt mode for the I/O vectors only, and only after the ITS path has passed its self-test.

Scope: ENA I/O queue interrupts. The architectural timer and the power-button GED SPI already work and are untouched, apart from setting a shared wake flag. The admin queue and the AENQ stay polled. Virtio interrupts on the QEMU path are out of scope.

### Key Decisions

| # | Decision | Rationale | Alternatives considered |
|---|----------|-----------|--------------------------|
| I1 | One LPI per queue pair, routed to the core that owns the pair (core `i` owns pair `i`). EventID equals the MSI-X vector index (`i + 1`). | Matches the existing shard-per-core model (D4) and the existing vector assignment (`Msix::vector_for_pair`). No cross-core wakeups. | A single shared vector (cross-core IPIs, contention). |
| I2 | The "interrupt mask" of NAPI is the device's own auto-mask. Software tracks `armed`, writes the unmask register only when it is about to sleep, and never writes a mask register. | ENA masks a vector when it delivers a message and has no mask register. Linux does the same (`ena_intr_msix_io` only sets a flag, `ena_unmask_interrupt` re-arms). | Masking in the MSI-X table (a PCI write per transition, much slower). |
| I3 | Re-arm race closed by "unmask, then poll once more, then sleep". The sleep itself uses "mask IRQs, test the wake flag, `wfi`, unmask IRQs". | Correct regardless of what the device does on unmask with completions already pending (open question Q3). | Relying on the device raising a message for completions that arrived while masked. |
| I4 | A per-core self-test with the ITS `INT` command (EventID 0, a vector the device never uses) runs before a core is allowed into interrupt mode. | Proves MAPC, MAPD, MAPTI, LPI tables, the redistributor, and the exception path without a NIC. It also exercises the ITS driver on QEMU, which has no ENA. | Trusting the configuration and discovering failures as lost wake-ups in production. |
| I5 | Mode is decided in stages by a pure function and is demoted at run time if interrupts do not arrive (16 consecutive timer wake-ups that found work with no LPI in between). | Totality and determinism are testable. The demotion turns a hardware surprise into poll-mode latency, not an outage. | A hard failure when an interrupt is lost. |
| I6 | The interrupt-mode sleep cap is a pure function of the open connection count (10 ms idle, 1 ms with connections open by default). | Tokio timers (QUIC loss detection, idle timeouts, drain sleeps) are only serviced when the core wakes, and `on_thread_park` does not expose tokio's next deadline (Q6). A 1 ms cap keeps today's timer slop. | Sleeping until the next interrupt with no cap (starves tokio timers). Exposing tokio's deadline through the shim (a larger change, listed as a follow-up). |
| I7 | Virtio on QEMU stays polled. The ITS driver still initializes there and runs the per-core self-test. | Keeps scope to ENA I/O interrupts while giving CI coverage of the ITS driver and of the fallback with `its=on` and `its=off`. | Virtio MSI-X (a second device-side implementation for a dev-only path). |
| I8 | Interrupt moderation is not configured in the first version. The unmask register value comes from one encoder that already carries the moderation fields. | The device advertises moderation on c7g and t4g (`INTERRUPT_MODERATION`, feature 20), but a first version should isolate the interrupt path. | Programming Linux's initial intervals (20 µs rx, 64 µs tx) from day one. |

## Architecture

```mermaid
graph TD
    subgraph Boot["Boot core, before secondaries"]
        ACPI["acpi.rs: MADT GIC ITS, IORT"] --> PREP["irq::prepare"]
        PREP --> ITSG["its.rs: ItsDriver init (BASER, CBASER, enable)"]
        PREP --> DEVID["iort.rs: DeviceID"]
        PREP --> MAPD["MAPD + ITT"]
        ENAINIT["nic::init_device: EnaDevice::probe"] --> ROUTE["EnaDevice::route_interrupts"]
        MAPD --> ROUTE
    end
    subgraph Core["Each core i with queue pair i (own core, own IRQs masked)"]
        ATT["irq::attach_core: RD tables, EnableLPIs, MAPC, MAPTI, INV, SYNC, self-test"]
    end
    subgraph Run["Steady state, per core"]
        PARK["runtime::park_once"] --> GOV["executor::idle_turn (governor)"]
        GOV -->|poll| NIC["NetPoller::poll -> EnaQueueNic"]
        GOV -->|rearm| UNMASK["QueuePair::arm_interrupt (CQ unmask register)"]
        PARK --> SLEEP["mask IRQs, test wake flag, wfi"]
        IRQ["platform::irq_entry: LPI / timer"] -->|"wake flag, armed=false"| GOV
    end
    ENA["ENA device"] -->|"MSI-X write to GITS_TRANSLATER"| ITS["GICv3 ITS"] --> RD["Redistributor of core i"] --> IRQ
    ENAINIT --> ATT
    ROUTE --> ATT
```

### Layering

| Layer | Crate and file | Contents | Host-testable |
|---|---|---|---|
| ITS register layout, command encoding, table sizing, LPI layout | `quack-kernel/src/its.rs` | Pure functions and constants, plus `ItsDriver<H: ItsHw>` (generic over MMIO and DMA) | Yes, against a software ITS (`FakeIts`) |
| IORT parsing | `quack-kernel/src/iort.rs` | `Iort::parse`, `Iort::device_id` | Yes |
| MADT ITS entries, IORT absorption | `quack-kernel/src/acpi.rs` | `Madt::its`, `AcpiInfo::iort` | Yes |
| Mode selection | `quack-kernel/src/irqmode.rs` | `Probe`, `IrqMode`, `FallbackReason`, `select_mode` | Yes |
| Idle governor | `quack-kernel/src/executor.rs` | `SpinPolicy`, `CoreIdle`, `IdleEnv`, `idle_turn`, `sleep_cap_us` | Yes |
| Hardware glue | `quack-kernel/src/irq.rs` (bare metal) | `TargetItsHw`, `prepare`, `attach_core`, `on_lpi`, per-core flags and counters | No (covered by QEMU smoke and hardware) |
| IRQ vector, park hook | `quack-kernel/src/platform.rs`, `runtime.rs` | LPI branch in `irq_entry`, new `park_once` | No |
| ENA interrupt control | `quack-ena/src/{msix,queue,device,io,regs,mock}.rs` | Routing, unmask register, mock interrupt model | Yes |
| NIC trait | `quack-net/src/lib.rs`, `quack-kernel/src/nic.rs` | `NetDevice::irq_capable`, `NetDevice::arm_irq` | Yes |
| App wiring | `quack-app/src/{app,poller,stats,device}.rs`, `build.rs` | Attach on each core, counters, heartbeat, `[net] interrupts` constant | Partly |

### Bring-up order

The existing order in `quack_app_init` is console, memory, interrupts (GIC), PCI, NIC, then secondary cores. The new steps fit into it:

1. `platform::init` (existing): parses ACPI (now also MADT ITS structures and IORT), maps the GIC, enumerates PCI.
2. `nic::init_device` (boot core): `EnaDevice::probe_with` as today. Then `irq::prepare(pci_fn, pairs, msix_vectors)` runs the ITS global stage (1 to 4 below). If it succeeds, `EnaDevice::route_interrupts` programs the MSI-X table (stage 5). Every failure leaves the device exactly as the `ena-c7g-create-cq` bring-up left it (all vectors masked, sink page).
3. `runtime::run_boot_core` starts the secondary cores. Each core runs `per_core_init(core)`, which calls `irq::attach_core(core)` on that core before `enable_irqs()` and before its first idle turn.

Global stages in `irq::prepare`, in order, each with a fallback reason on failure:

1. MADT has an ITS structure (`NoIts`), GICD_TYPER.LPIS is set (`NoLpiSupport`).
2. IORT maps the ENA RID to an ITS id that MADT lists (`NoIort`, `NoIortMapping`).
3. Table setup and enable of the ITS (`ItsInitFailed`).
4. The ENA MSI-X table has `pairs + 1` entries (`TooFewVectors`) and MAPD succeeds (`ItsInitFailed`).
5. `route_interrupts` succeeds (`DeviceRejected`).

Per-core stage in `irq::attach_core` (`AttachFailed`, `SelfTestFailed`, `LpisPreEnabled`): redistributor LPI tables, `EnableLPIs`, MAPC, MAPTI, INV, SYNC, self-test. It runs on every core that owns a queue pair.

On the QEMU virtio path `virtio::init` calls the same `irq::prepare` with the virtio-net PCI function, zero pairs and `nic_has_interrupts = false`, and does not route any MSI-X vector. The ITS stages and the self-test on core 0 (the only core with a queue) still run, and the final mode is `Poll(NicHasNoInterrupts)` when they succeed.

## Sequence Diagrams

### Interrupt delivery and the NAPI cycle

```mermaid
sequenceDiagram
    participant Dev as ENA device
    participant ITS as GICv3 ITS
    participant RD as Redistributor (core i)
    participant H as irq_entry (core i)
    participant P as park_once / idle_turn
    participant Q as Queue pair i

    Note over P,Q: Core has been idle: armed = true, in wfi
    Dev->>Dev: rx completion written to CQ
    Dev->>ITS: MSI-X write: addr GITS_TRANSLATER, data EventID i+1
    Dev->>Dev: vector auto-masked
    ITS->>RD: LPI 8192+i pending (DeviceID, EventID map to ICID i)
    RD->>H: IRQ
    H->>H: count, wake flag = true, armed = false, EOI
    H-->>P: wfi returns
    loop poll until empty (each turn at most ENA_POLL_BUDGET per direction)
        P->>Q: poll_tx_completions, poll_rx
        Q-->>P: frames
    end
    Note over P: spin window: keep polling 10 to 50 µs
    P->>Q: poll finds nothing, window over
    P->>Dev: arm_interrupt: write unmask register (bit 30)
    P->>Q: poll once more
    alt completion arrived before the write
        Q-->>P: frames (stay awake, still armed)
    else queue still empty
        P->>P: arm timer (cap), mask IRQs, wake flag clear, wfi
    end
```

### Per-core attach and self-test

```mermaid
sequenceDiagram
    participant C as Core i (IRQs masked)
    participant RD as Redistributor i
    participant ITS as ITS command queue

    C->>RD: PROPBASER, PENDBASER (PTZ), EnableLPIs, wait RWP
    C->>ITS: MAPC (ICID i, RDbase i)
    C->>ITS: MAPTI (DeviceID, EventID i+1, LPI 8192+i, ICID i)
    C->>C: LPI config byte = prio | group1 | enable, clean cache if needed
    C->>ITS: INV (DeviceID, EventID i+1)
    C->>ITS: MAPTI (DeviceID, EventID 0, LPI 8192+i, ICID i)
    C->>ITS: INV (EventID 0), SYNC
    C->>ITS: INT (DeviceID, EventID 0), SYNC
    C->>C: read ICC_IAR1_EL1 until INTID 8192+i or 1 ms, write ICC_EOIR1_EL1
    C->>ITS: DISCARD (EventID 0), SYNC
    C->>C: mode = Interrupt, or Poll(SelfTestFailed)
```

EventID 0 is the admin vector. Its MSI-X entry stays masked and aimed at the sink page, so the device never uses it and the self-test cannot collide with device traffic. Both mappings use the same LPI, which is allowed (several events may map to one LPI).

## Components and Interfaces

### `acpi.rs`: ITS and IORT discovery

```rust
/// MADT "GIC ITS" structure (type 0x0F): ITS id at +4, physical base at +8.
pub struct ItsInfo { pub id: u32, pub base: u64 }
pub const MAX_ITS: usize = 4;

impl Madt {
    pub its: [ItsInfo; MAX_ITS],
    pub its_count: usize,
    pub fn its_list(&self) -> &[ItsInfo];
}

impl AcpiInfo {
    /// Parsed IORT (None when the table is absent or unusable).
    pub iort: Option<Iort>,
}
```

`absorb` handles the `IORT` signature. The parser keeps only what is needed, in fixed-size arrays (the same style as `Madt`).

### `iort.rs`: DeviceID derivation

```rust
pub const MAX_ID_MAPS: usize = 16;

/// One PCI root complex ID mapping, already resolved to an ITS.
pub struct RcMap { pub segment: u32, pub input_base: u32, pub count: u32, pub output_base: u32, pub its_id: u32 }

pub struct Iort { maps: [RcMap; MAX_ID_MAPS], len: usize }

pub enum IortError { Truncated, BadSignature, BadChecksum, BadNode, Loop }

impl Iort {
    pub fn parse(table: &[u8]) -> Result<Iort, IortError>;
    /// DeviceID and ITS id for a PCI function. `rid = bus << 8 | dev << 3 | func`.
    pub fn device_id(&self, segment: u32, rid: u32) -> Option<(u32 /*its_id*/, u32 /*device_id*/)>;
}
```

Parsing rules (from the ACPI IORT specification; field offsets are checked against the specification again in task 2.2):

- Node header (16 bytes): type, length (u16), revision, identifier, number of ID mappings (u32), offset of the ID array (u32).
- Node types used: 0 ITS group (ITS count, then ITS identifiers), 2 root complex (PCI segment number at node offset 28), 3 SMMUv1/v2 and 4 SMMUv3 (followed as intermediate nodes).
- ID mapping (20 bytes): input base, number of IDs (stored as the count minus one, so the range is `input_base ..= input_base + count`), output base, output reference (offset of the target node from the start of the table), flags. A mapping with the single-mapping flag covers exactly `input_base`. Whether any firmware stores the plain count instead is checked against the QEMU table in task 2.3.
- A mapping to an SMMU node is followed through that node's own mappings to an ITS group, at most 4 hops, so a loop cannot hang the parser.
- `device_id = output_base + (rid - input_base)` for the first mapping whose range contains `rid`.

The parser never indexes outside the table. Every offset and length is checked before use.

### `its.rs`: pure layer

```rust
// Register offsets (control frame) and fields
pub const GITS_CTLR: u64 = 0x0000;   // Enabled bit 0, Quiescent bit 31
pub const GITS_TYPER: u64 = 0x0008;
pub const GITS_CBASER: u64 = 0x0080;
pub const GITS_CWRITER: u64 = 0x0088;
pub const GITS_CREADR: u64 = 0x0090;
pub const GITS_BASER0: u64 = 0x0100; // + 8 * n
pub const GITS_TRANSLATER: u64 = 0x1_0040; // translation frame, offset from the ITS base
pub const ITS_FRAME_SIZE: u64 = 0x2_0000;

pub const LPI_BASE: u32 = 8192;
pub const LPI_ID_BITS: u32 = 14;          // LPIs 8192..=16383
pub const LPI_CONFIG_BYTES: usize = (1 << LPI_ID_BITS) - LPI_BASE as usize; // 8192
pub const LPI_PENDING_BYTES: usize = 64 * 1024;
pub const LPI_PRIORITY: u8 = 0x80;
pub const LPI_CONFIG_ENABLE: u8 = 0x83;   // priority 0x80 | RES1 bit 1 | enable bit 0
pub const CMD_BYTES: usize = 32;

pub struct GitsTyper { pub physical: bool, pub itt_entry_size: u8, pub event_id_bits: u8,
                       pub device_id_bits: u8, pub pta: bool, pub collection_id_bits: u8 }
impl GitsTyper { pub fn decode(raw: u64) -> Self }  // ITT size [7:4]+1, ID_bits [12:8]+1, Devbits [17:13]+1,
                                                    // PTA [19], CIL [36] / CIDbits [35:32]+1 (16 when CIL = 0)

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmd {
    Mapc { icid: u16, rdbase: u64, valid: bool },
    Mapd { device_id: u32, itt_pa: u64, size_bits: u8, valid: bool },
    Mapti { device_id: u32, event_id: u32, pintid: u32, icid: u16 },
    Inv { device_id: u32, event_id: u32 },
    Invall { icid: u16 },
    Int { device_id: u32, event_id: u32 },
    Discard { device_id: u32, event_id: u32 },
    Sync { rdbase: u64 },
}
impl Cmd { pub fn encode(&self) -> [u64; 4]; pub fn decode(w: [u64; 4]) -> Option<Cmd> }

/// Command ring bookkeeping: byte offsets, power-of-two size, one slot always free.
pub struct CmdRing { size: usize, write: usize }
impl CmdRing { pub fn push(&mut self, read: usize) -> Option<usize /*slot offset*/>; pub fn cwriter(&self) -> u64 }

pub enum TableKind { Devices, Collections }
pub struct BaserPlan { pub page_size: PageSize, pub pages: u8 /*1..=256*/, pub indirect: bool, pub entry_size: u8 }
pub fn plan_table(entry_size: u8, ids: u64, page_size: PageSize, indirect_ok: bool) -> Option<BaserPlan>;
pub fn encode_baser(plan: &BaserPlan, pa: u64, cache: Cacheability) -> u64;
pub fn encode_cbaser(pa: u64, pages: u8, cache: Cacheability) -> u64;
pub fn encode_propbaser(pa: u64, id_bits: u32, cache: Cacheability) -> u64;
pub fn encode_pendbaser(pa: u64, cache: Cacheability, ptz: bool) -> u64;

pub fn itt_bytes(event_id_bits: u8, itt_entry_size: u8) -> usize;
pub fn lpi_for_core(core: usize) -> u32;                 // LPI_BASE + core
pub fn event_for_pair(pair: usize) -> u32;               // pair + 1 (vector index)
pub fn rdbase_field(pta: bool, rd_phys: u64, proc_number: u32) -> u64; // GITS command RDbase
```

`ItsDriver` is generic over the hardware so one implementation runs on the target and against the software ITS in tests:

```rust
pub trait ItsHw {
    fn read32(&self, its_off: u64) -> u32;
    fn read64(&self, its_off: u64) -> u64;
    fn write32(&self, its_off: u64, v: u32);
    fn write64(&self, its_off: u64, v: u64);
    fn dma_alloc(&self, len: usize, align: usize) -> Option<DmaRegion>;   // zeroed, identity mapped
    fn clean(&self, addr: u64, len: usize);                                // dc cvac + dsb when the ITS is not coherent
    fn now_us(&self) -> u64;
}

pub struct ItsDriver<H: ItsHw> { /* typer, command queue, tables, ring, coherent flag */ }
impl<H: ItsHw> ItsDriver<H> {
    pub fn init(hw: H, max_device_id: u32) -> Result<Self, ItsError>;           // stages 3 of prepare
    pub fn map_device(&mut self, device_id: u32, event_bits: u8) -> Result<(), ItsError>;  // MAPD
    pub fn map_collection(&mut self, icid: u16, rdbase: u64) -> Result<(), ItsError>;      // MAPC + SYNC
    pub fn map_event(&mut self, device_id: u32, event: u32, lpi: u32, icid: u16) -> Result<(), ItsError>;
    pub fn invalidate(&mut self, device_id: u32, event: u32, rdbase: u64) -> Result<(), ItsError>; // INV + SYNC
    pub fn raise(&mut self, device_id: u32, event: u32, rdbase: u64) -> Result<(), ItsError>;      // INT + SYNC
    pub fn discard(&mut self, device_id: u32, event: u32, rdbase: u64) -> Result<(), ItsError>;    // DISCARD + SYNC
}
pub enum ItsError { NoDeviceTable, TableTooLarge, PageSize, AllocFailed, QueueTimeout, QueueStalled, BadTyper }
```

### `irqmode.rs`: mode selection

```rust
pub enum Policy { Auto, Off }                      // from `[net] interrupts`

pub enum FallbackReason {
    Disabled, NicHasNoInterrupts, NoIts, NoLpiSupport, LpisPreEnabled, NoIort, NoIortMapping,
    ItsInitFailed, TooFewVectors, DeviceRejected, AttachFailed, SelfTestFailed, LostInterrupts,
}
pub enum IrqMode { Interrupt, Poll(FallbackReason) }

/// Results of each stage. A stage that did not run (an earlier one failed) is `true`;
/// its outcome cannot matter because `select_mode` reports the first failure.
pub struct Probe {
    pub policy: Policy,
    pub nic_has_interrupts: bool,
    pub its_in_madt: bool,
    pub lpi_capable: bool,
    pub lpis_firmware_enabled: bool,
    pub iort: IortResult,              // Present(device_id) | Absent | Unmapped
    pub its_init_ok: bool,
    pub msix_vectors: u16,
    pub pairs: u16,
    pub device_route_ok: bool,
    pub attach_ok: bool,
    pub selftest_ok: bool,
}
pub fn select_mode(p: &Probe) -> IrqMode;
```

The checks run in a fixed priority order: policy, ITS in MADT, LPI capability, LPIs pre-enabled, IORT, ITS init, vectors (`msix_vectors >= pairs + 1`), device route, attach, self-test, and last the NIC capability. The first failing check supplies the reason. The NIC check comes last on purpose: on the QEMU virtio path the ITS stages and the self-test still run, so the console and the smoke test report `NoIts` when QEMU has no ITS and `NicHasNoInterrupts` only when the ITS side is healthy.

### `executor.rs`: idle governor

```rust
pub const MIN_SPIN_US: u32 = 10;
pub const MAX_SPIN_US: u32 = 50;
pub const IRQ_IDLE_CAP_US: u32 = 10_000;   // no open connections
pub const IRQ_OPEN_CAP_US: u32 = 1_000;    // at least one open connection (today's timer slop)
pub const POLL_IDLE_CAP_US: u32 = 1_000;   // = MAX_INTERVAL_US
pub const POLL_OPEN_CAP_US: u32 = 1_000;   // tunable; lower means lower wake latency, more wakeups
pub const DEMOTE_AFTER_MISSES: u32 = 16;

/// Spin window. Doubles on a hit, halves on a miss, always within [MIN_SPIN_US, MAX_SPIN_US].
pub struct SpinPolicy { window_us: u32 }
impl SpinPolicy {
    pub const fn new() -> Self;                  // MIN_SPIN_US
    pub fn window_us(&self) -> u32;
    pub fn on_hit(&mut self);                    // min(2 * w, MAX)
    pub fn on_miss(&mut self);                   // max(w / 2, MIN)
}

pub fn sleep_cap_us(mode: IrqMode, open_connections: usize) -> u32;

/// Everything `idle_turn` needs from the platform.
pub trait IdleEnv {
    fn now_us(&self) -> u64;
    fn poll(&mut self) -> bool;                  // NetPoller::poll(core)
    fn net_deadline_us(&self) -> Option<u64>;
    fn open_connections(&self) -> usize;
    fn arm_interrupt(&mut self);                 // QueuePair::arm_interrupt
}

pub enum IdleOutcome { Run, Sleep { until_us: u64 } }

/// Per-core idle state. Shared bits (`armed`, `wake`) are atomics because the LPI handler writes them.
pub struct CoreIdle { /* spin, interval, spin_until, spun_empty, mode, armed, wake, missed, counters */ }
pub fn idle_turn<E: IdleEnv>(st: &CoreIdle, env: &mut E) -> IdleOutcome;
```

### `runtime.rs`: park hook

`NetPoller` gains defaulted methods so existing implementations (`NoNet`) keep compiling:

```rust
pub trait NetPoller: Sync {
    fn poll(&self, core: usize) -> bool;
    fn next_deadline_us(&self, core: usize) -> Option<u64>;
    fn open_connections(&self, _core: usize) -> usize { 0 }
    fn arm_interrupt(&self, _core: usize) {}
}
```

### `quack-ena`

```rust
// io.rs / regs.rs: Linux struct ena_eth_io_intr_reg
pub const INTR_RX_DELAY_MASK: u32 = 0x7fff;       // bits 14:0
pub const INTR_TX_DELAY_SHIFT: u32 = 15;          // bits 29:15
pub const INTR_UNMASK: u32 = 1 << 30;
pub const INTR_NO_MODERATION_UPDATE: u32 = 1 << 31;
pub const fn intr_control(rx_delay: u32, tx_delay: u32, unmask: bool, no_moderation_update: bool) -> u32;

// queue.rs
impl QueuePair<'_, H> {
    /// Writes the unmask register of the pair's TX CQ (the pair's two CQs share one vector, as in Linux).
    /// No-op when the device has no routed interrupts.
    pub fn arm_interrupt(&mut self);
    pub fn interrupts_routed(&self) -> bool;
}

// device.rs
pub enum MsiTarget { Its { translater_pa: u64 } }
impl EnaDevice<H> {
    /// Programs MSI-X entries 1..=pairs with (translater_pa, EventID = vector) and unmasks them.
    pub fn route_interrupts(&mut self, target: MsiTarget) -> Result<RouteInfo, RouteError>;
    /// Puts every entry back to masked + sink.
    pub fn unroute_interrupts(&mut self);
    pub fn msix_vectors(&self) -> u16;
}
```

The unmask register offset is already returned by `CREATE_CQ` (`cq_interrupt_unmask_register_offset`) and kept in `RingInfo::cq_unmask`. It has to be carried into `QueueIo` (task 4.1).

### `quack-net` and `quack-kernel/src/nic.rs`

`NetDevice` gains two defaulted methods: `fn irq_capable(&self) -> bool { false }` and `fn arm_irq(&mut self) {}`. `EnaQueueNic` implements them through `QueuePair::arm_interrupt`. `NetStack::device_mut()` already exposes the device, so the poller calls `s.device_mut().arm_irq()`.

## Data Models

### Mode and per-core state

```rust
pub struct CoreCounters {          // per core, plain u64 owned by that core, mirrored into StatsRegistry
    pub parks: u64,                // idle_turn calls that reached the sleep decision or spun
    pub spin_turns: u64,           // turns that polled again instead of sleeping
    pub spin_hits: u64,            // spin episodes that found work
    pub spin_misses: u64,          // spin episodes that ended empty
    pub sleeps: u64,               // wfi executions
    pub rearms: u64,               // unmask register writes
    pub rearm_races: u64,          // post-arm poll found work
    pub irq_wakes: u64,            // LPIs taken (written by the handler, atomic)
    pub irq_spurious: u64,         // wake-ups after which the poll found nothing
    pub watchdog_hits: u64,        // timer wake-ups that found work while armed
    pub timer_wakes: u64,
}
```

### Flags shared with the handler

```rust
static WAKE: [AtomicBool; MAX_CORES];   // set by the LPI and timer handlers, cleared at the top of park_once
static ARMED: [AtomicBool; MAX_CORES];  // set when arm_interrupt is written, cleared by the LPI handler
static IRQS: [AtomicU64; MAX_CORES];    // LPIs taken
```

### ITS tables

| Table | Memory | Size rule |
|---|---|---|
| Command queue | 1 page (4 KiB, 128 commands), 4 KiB aligned | Sufficient: a boot-time handful of commands per core, each followed by SYNC and a wait |
| Device table (`GITS_BASER`, type 1) | Entry size from `GITS_BASER`, pages of the size the ITS accepts (64 KiB, then 16 KiB, then 4 KiB) | Flat: `(max_device_id + 1) * entry_size` rounded up to a page. If that needs more than 256 pages and the ITS supports indirect, a one-level L1 table whose L2 pages are allocated for the DeviceID in use |
| Collection table (`GITS_BASER`, type 4) | Same | `(core_count) * entry_size`. Skipped when the ITS keeps collections in hardware (no BASER of that type) |
| ITT (one, for the ENA DeviceID) | 256-byte aligned, `2^event_bits * itt_entry_size` | `event_bits = ceil(log2(pairs + 1))`, at least 1 |
| LPI configuration table | 8 KiB, 4 KiB aligned, shared by all redistributors | One byte per LPI from 8192 to 16383 |
| LPI pending table | 64 KiB, 64 KiB aligned, zeroed, one per participating redistributor | `PTZ` set when programmed |

All memory comes from `DmaAllocator` (Normal write-back, inner shareable, identity mapped). After writing each `GITS_BASER`, `GITS_CBASER`, `GICR_PROPBASER` and `GICR_PENDBASER`, the driver reads the register back. If the shareability field reads as zero the GIC is not coherent with the CPU caches for that structure, and the driver sets the cacheability fields to non-cacheable and calls `clean` (a `dc cvac` loop and `dsb sy`) after every write to that memory (open question Q5).

### Assignments

- `lpi_for_core(core) = 8192 + core`, `event_for_pair(pair) = pair + 1`. Core `i` owns pair `i`, so `LPI = 8192 + i` and `EventID = i + 1`. The assignment is injective and stays inside the configuration table because pairs are limited to `MAX_QUEUE_PAIRS` (32).
- ICID (collection) equals the dense core id.
- MSI-X message: address `its_base + GITS_TRANSLATER`, data `EventID`.

### MSI-X table states

| Entry | Poll mode | Interrupt mode |
|---|---|---|
| 0 (admin) | masked, sink page | masked, sink page (admin queue and AENQ stay polled) |
| `1..=pairs` | masked, sink page | unmasked, `GITS_TRANSLATER`, data = index |
| beyond `pairs` | masked, sink page | masked, sink page |

### Configuration

`quack.toml` gains `[net] interrupts = "auto" | "off"` (default `"auto"`), emitted by `quack-app/build.rs` as `NET_INTERRUPTS`. `"off"` forces `Poll(Disabled)` so that the same instance type can be measured both ways with two images.

## Algorithmic Pseudocode

### Mode selection

```rust
fn select_mode(p: &Probe) -> IrqMode {
    use FallbackReason::*;
    let poll = |r| IrqMode::Poll(r);
    if p.policy == Policy::Off              { return poll(Disabled); }
    if !p.its_in_madt                       { return poll(NoIts); }
    if !p.lpi_capable                       { return poll(NoLpiSupport); }
    if p.lpis_firmware_enabled              { return poll(LpisPreEnabled); }
    match p.iort { IortResult::Absent => return poll(NoIort),
                   IortResult::Unmapped => return poll(NoIortMapping),
                   IortResult::Present(_) => {} }
    if !p.its_init_ok                       { return poll(ItsInitFailed); }
    if u32::from(p.msix_vectors) < u32::from(p.pairs) + 1 { return poll(TooFewVectors); }
    if !p.device_route_ok                   { return poll(DeviceRejected); }
    if !p.attach_ok                         { return poll(AttachFailed); }
    if !p.selftest_ok                       { return poll(SelfTestFailed); }
    if !p.nic_has_interrupts                { return poll(NicHasNoInterrupts); }
    IrqMode::Interrupt
}
```

**Preconditions:** none; every `Probe` is valid input.
**Postconditions:** returns exactly one mode. `Interrupt` if and only if every check passes. The reason is the first failing check in the order above. Pure and deterministic.

### Idle turn (the governor)

```rust
fn idle_turn<E: IdleEnv>(st: &CoreIdle, env: &mut E) -> IdleOutcome {
    // 1. Poll. `poll` handles at most ENA_POLL_BUDGET completions per direction, so a busy core
    //    returns to tokio between batches and tasks are not starved.
    if env.poll() {
        st.on_activity(env.now_us());       // hit if this ends a spin episode; extend spin_until; reset interval
        st.note_wake_with_work();           // watchdog and spurious accounting
        return IdleOutcome::Run;
    }
    let now = env.now_us();

    // 2. Spin: no sleep while inside the window.
    if now < st.spin_until() {
        st.spin_empty_turn();               // sets spun_empty, counts spin_turns
        return IdleOutcome::Run;
    }
    st.close_episode();                     // spun_empty ? on_miss() : nothing

    // 3. Sleep decision.
    let deadline = match st.mode() {
        IrqMode::Interrupt => {
            if !st.armed() {
                env.arm_interrupt();        // unmask register write
                st.set_armed();
                st.count_rearm();
                // Close the race: a completion that landed before the write produces no message.
                if env.poll() {
                    st.count_rearm_race();
                    st.on_activity(env.now_us());
                    return IdleOutcome::Run;
                }
            }
            let cap = sleep_cap_us(st.mode(), env.open_connections());
            wake_deadline_us(env.now_us(), cap, env.net_deadline_us())
        }
        IrqMode::Poll(_) => {
            let d = wake_deadline_us(now, st.interval_us(), env.net_deadline_us());
            st.on_idle();                   // double the interval up to sleep_cap_us(...)
            d
        }
    };
    IdleOutcome::Sleep { until_us: deadline }
}
```

**Preconditions:** called on the owning core with the core's kernel section entered; `env.poll()` and `env.arm_interrupt()` operate on that core's queue pair only.
**Postconditions:**
- Returns `Run` whenever `env.poll()` returned true in this call, and whenever the call is inside the spin window.
- Returns `Sleep` only after an empty poll that happened at or after `arm_interrupt` in interrupt mode (or in poll mode, after an empty poll).
- `now <= until_us <= now + sleep_cap_us(...)`, and `until_us <= net_deadline` when one exists.
- `spin_window` stays inside `[MIN_SPIN_US, MAX_SPIN_US]`.

**Loop invariants:** the function has no loops. The surrounding runtime loop has this invariant: whenever a core is in `wfi` in interrupt mode, `armed` is true and the last poll of both CQs was empty after the unmask write.

### Park hook and the race-free sleep

```rust
fn park_once(core: usize, hooks: &Hooks) {
    {
        let _k = KernelSection::enter(core);
        platform::poll_shutdown();
        irq::clear_wake(core);                         // before the poll, so an LPI during the poll is not lost
        let mut env = KernelEnv { core, hooks };
        if let IdleOutcome::Sleep { until_us } = idle_turn(&IDLE[core], &mut env) {
            let now = platform::now_micros();
            platform::arm_timer(platform::now_ticks() + micros_to_ticks(until_us.saturating_sub(now), freq));
            sleep_until_event(core);
        }
    }
    wake_tick_task(core);                              // existing: lets tokio's own park return at once
}

fn sleep_until_event(core: usize) {
    // SAFETY: masks IRQs on this core only; unmasked again before returning.
    unsafe { asm!("msr daifset, #2", options(nomem, nostack)) };
    if !irq::take_wake(core) {
        // `wfi` returns when an interrupt becomes pending even though PSTATE.I is set,
        // so an LPI or the timer that fires after the check above still ends the wait.
        unsafe { asm!("wfi", options(nomem, nostack)) };
    }
    unsafe { asm!("msr daifclr, #2", options(nomem, nostack)) };   // the pending handler runs here
}
```

This sequence also removes a latent race in today's `park_once`: the timer interrupt can fire between `arm_timer` and `wfi` (always, when the net deadline is already due and the delay saturates to zero). The handler disarms the timer, and `wfi` then waits with no wake source until some other interrupt arrives.

### LPI handler

```rust
pub fn on_lpi(id: u32) {
    let core = current_core();
    if id != lpi_for_core(core) { UNEXPECTED[core].fetch_add(1, Relaxed); return; }
    IRQS[core].fetch_add(1, Relaxed);
    ARMED[core].store(false, Relaxed);      // the device masked the vector when it raised the message
    WAKE[core].store(true, Release);
}
```

A pure `classify_intid(id) -> IntKind { Spurious, Timer, Ged, Lpi, Other }` in `gic.rs` decides the branch so it can be host-tested (Property 16). `platform::irq_entry` changes in two places: the spurious check becomes `id >= SPURIOUS && id < LPI_BASE` (LPIs start at 8192, above the spurious range 1020 to 1023, but the current `id >= SPURIOUS` test would treat every LPI as spurious), and a new branch calls `on_lpi` before `end_of_interrupt`. The timer branch also calls `irq::note_wake(core)`.

### ITS global initialization

```rust
fn init(hw, max_device_id) -> Result<ItsDriver, ItsError> {
    let typer = GitsTyper::decode(hw.read64(GITS_TYPER));
    if !typer.physical { return Err(BadTyper); }
    hw.write32(GITS_CTLR, hw.read32(GITS_CTLR) & !ENABLED);
    wait(|| hw.read32(GITS_CTLR) & QUIESCENT != 0, 100 ms)?;
    for n in 0..8 {                                         // GITS_BASER0..7
        let b = hw.read64(GITS_BASER0 + 8 * n);
        let ids = match base_type(b) { Devices => max_device_id as u64 + 1,
                                       Collections => MAX_CORES as u64, _ => continue };
        let plan = [Page64K, Page16K, Page4K].find_map(|ps| {
            let plan = plan_table(entry_size(b), ids, ps, indirect_supported(b))?;
            let mem = hw.dma_alloc(plan.bytes(), 64 * 1024.min(ps.bytes()))?;
            hw.write64(GITS_BASER0 + 8 * n, encode_baser(&plan, mem.pa, Cacheability::WbIs));
            let rb = hw.read64(GITS_BASER0 + 8 * n);
            (page_size(rb) == ps).then_some((plan, mem, rb))        // the ITS may have chosen another size
        }).ok_or(PageSize)?;
        record_coherency(plan.rb);                                  // shareability read back as 0 => clean after writes
    }
    let q = hw.dma_alloc(4096, 4096).ok_or(AllocFailed)?;
    hw.write64(GITS_CBASER, encode_cbaser(q.pa, 1, Cacheability::WbIs));
    hw.write64(GITS_CWRITER, 0);
    hw.write32(GITS_CTLR, hw.read32(GITS_CTLR) | ENABLED);          // enable last
    Ok(Self { .. })
}
```

**Preconditions:** called once, on the boot core, before any secondary core runs. IRQs are masked.
**Postconditions:** on `Ok`, the ITS is enabled, every `GITS_BASER` of type Devices or Collections is valid, and the command queue is empty with `CREADR == CWRITER == 0`. On `Err`, `GITS_CTLR.Enabled` is clear.
**Loop invariants (BASER loop):** every register already programmed holds a valid, non-overlapping allocation.

### Command submission

```rust
fn submit(&mut self, cmds: &[Cmd]) -> Result<(), ItsError> {
    let read = (self.hw.read64(GITS_CREADR) & !0x1f) as usize;
    if self.hw.read64(GITS_CREADR) & 1 != 0 { return Err(QueueStalled); }
    for c in cmds {
        let off = self.ring.push(read).ok_or(QueueFull)?;           // never overwrites an unread slot
        write_words(self.queue.virt + off, c.encode());
        self.clean_if_needed(self.queue.pa + off, CMD_BYTES);
    }
    dsb_sy();
    self.hw.write64(GITS_CWRITER, self.ring.cwriter());
    wait(|| creadr_offset() == self.ring.write, 100 ms).map_err(|_| QueueTimeout)?;
    if self.hw.read64(GITS_CREADR) & 1 != 0 { return Err(QueueStalled); }
    Ok(())
}
```

Every group of commands ends with `SYNC`, so when `CREADR` reaches `CWRITER` the effect of the earlier commands is visible to the target redistributor.

### Per-core attach

```rust
fn attach_core(core: usize) -> CoreMode {
    let rd = redistributor_base(core);
    if r32(rd + GICR_CTLR) & ENABLE_LPIS != 0 { return Poll(LpisPreEnabled); }
    w64(rd + GICR_PROPBASER, encode_propbaser(config_table.pa, LPI_ID_BITS, cache));
    let pend = dma_alloc(64 KiB, 64 KiB);                                // zeroed
    w64(rd + GICR_PENDBASER, encode_pendbaser(pend.pa, cache, /*ptz*/ true));
    w32(rd + GICR_CTLR, ENABLE_LPIS); wait_rwp(rd);
    let rdbase = rdbase_field(its.pta, rd, proc_number(rd));
    its.map_collection(core as u16, rdbase)?;                            // MAPC, SYNC
    its.map_event(dev, event_for_pair(core), lpi_for_core(core), core as u16)?;
    write_lpi_config(lpi_for_core(core), LPI_CONFIG_ENABLE);             // plus clean() when not coherent
    its.invalidate(dev, event_for_pair(core), rdbase)?;                  // INV, SYNC
    self_test(core, rdbase)                                              // see sequence diagram
}
```

**Preconditions:** runs on `core`, IRQs masked, after `irq::prepare` succeeded and the redistributor of `core` is awake (`init_gic_core`).
**Postconditions:** on `Interrupt`, an LPI raised for `(DeviceID, event_for_pair(core))` is delivered to `core` as INTID `lpi_for_core(core)`. On any error the function undoes what it can (DISCARD) and returns `Poll(reason)` without touching the unmask register.

### Spin policy

```rust
fn on_hit(&mut self)  { self.window_us = (self.window_us * 2).min(MAX_SPIN_US); }
fn on_miss(&mut self) { self.window_us = (self.window_us / 2).max(MIN_SPIN_US); }
```

Starting at `MIN_SPIN_US = 10`, five consecutive hits reach 50 (10, 20, 40, 50); four misses return to 10 (50, 25, 12, 10). The window is bounded and monotone under repeated identical outcomes, so it converges.

### Interrupt-mode demotion

```rust
fn note_timer_wake(&self, found_work: bool) {
    if self.armed() && found_work && self.irq_since_last_sleep() == 0 {
        self.missed += 1;
        if self.missed >= DEMOTE_AFTER_MISSES { self.set_mode(Poll(LostInterrupts)); log(); }
    } else if self.irq_since_last_sleep() > 0 { self.missed = 0; }
}
```

After demotion the core stops writing the unmask register and uses the poll-mode back-off. The LPI mapping stays in place and is harmless.

## Example Usage

```rust
// quack-kernel/src/nic.rs, target::init_device (boot core)
let dev = EnaDevice::probe_with(hal, pci_function(&d), cfg)?;           // as today: all vectors masked
let probe = irq::prepare(&d, dev.queue_pair_count(), dev.msix_vectors(), policy);
let route = match probe {
    Ok(its) => dev.route_interrupts(MsiTarget::Its { translater_pa: its.translater() }),
    Err(reason) => { irq::set_global(IrqMode::Poll(reason)); Err(RouteError::NotRequested) }
};

// quack-app/src/app.rs, per_core_init (each core, before IRQs are enabled)
fn per_core_init(core: usize) {
    core_setup(core);
    let mode = if devices.get(core).is_some() { irq::attach_core(core) } else { IrqMode::Poll(NoQueue) };
    quack_kernel::executor::IDLE[core].set_mode(mode);
    ...
}

// quack-app/src/poller.rs
impl NetPoller for Poller {
    fn arm_interrupt(&self, core: usize) { with_core(core, |st| st.stack.borrow_mut().device_mut().arm_irq()); }
    fn open_connections(&self, core: usize) -> usize { with_core(core, |st| st.open).unwrap_or(0) }
}
```

Console output on a c7g.xlarge in interrupt mode (format is fixed by requirement 12):

```
irq: its 0 base 0x... typer 0x..., device id 0x..., 4 pair(s), 5 vector(s), lpi 8192..8195
irq: mode interrupt
irq: core 0 interrupt (lpi 8192, event 1, self-test 14 us)
...
net core 1: polls 52013, ...; irq interrupt wakes 4210 spurious 12 rearms 4300/9 spin 3900/310 wd 0
```

Console output on the fallback paths:

```
irq: mode poll (no ITS in MADT)
irq: mode poll (nic has no interrupts)            # QEMU virtio with its=on, after "its: self-test ok"
irq: core 2 poll (self-test failed)
```

## Key Functions with Formal Specifications

### `plan_table(entry_size, ids, page_size, indirect_ok) -> Option<BaserPlan>`

**Preconditions:** `entry_size` is 1 to 32; `ids >= 1`.
**Postconditions:** `Some(p)` implies `1 <= p.pages <= 256` and, when `!p.indirect`, `p.pages * page_size >= ids * entry_size`; when `p.indirect`, the L1 table covers `ceil(ids * entry_size / page_size)` L2 pages with 8-byte L1 entries. `None` only when a flat table would need more than 256 pages and indirect is unavailable or its L1 table would also exceed 256 pages.

### `Cmd::encode` / `Cmd::decode`

**Preconditions:** field values fit their widths (DeviceID 32 bits, EventID 32 bits, ICID 16 bits, `size_bits` 5 bits, physical addresses at most 52 bits).
**Postconditions:** `decode(encode(c)) == Some(c)`. Bits outside the defined fields of the command are zero.

### `Iort::device_id(segment, rid)`

**Preconditions:** `self` produced by `Iort::parse`.
**Postconditions:** `Some((its, id))` implies some stored mapping `m` with `m.segment == segment`, `m.input_base <= rid <= m.input_base + m.count` and `id == m.output_base + (rid - m.input_base)`. `None` otherwise. No panic for any `rid`.

### `intr_control(rx_delay, tx_delay, unmask, no_update)`

**Preconditions:** `rx_delay < 2^15`, `tx_delay < 2^15`.
**Postconditions:** bits 14:0 hold `rx_delay`, bits 29:15 hold `tx_delay`, bit 30 equals `unmask`, bit 31 equals `no_update`. `intr_control(0, 0, true, true) == 0xC000_0000`, the value DPDK writes with no moderation.

### `EnaDevice::route_interrupts(target)`

**Preconditions:** the device is initialized with MSI-X enabled and all entries masked; `msix_vectors() >= pair_count + 1`.
**Postconditions:** on `Ok`, entries `1..=pairs` hold `(translater_pa, vector)` and are unmasked, entry 0 and every other entry are masked at the sink page, and PBA reads back no pending bit. On `Err`, every entry is masked and aimed at the sink page.

## Correctness Properties

*A property is a characteristic or behavior that should hold true across all valid executions of a system-essentially, a formal statement about what the system should do. Properties serve as the bridge between human-readable specifications and machine-verifiable correctness guarantees.*

### Property 1: Mode selection is total and deterministic

*For any* `Probe`, `select_mode` returns exactly one `IrqMode`, returns the same value when called twice on the same input, returns `Interrupt` if and only if policy is `Auto` and every stage passed, and otherwise returns `Poll(r)` where `r` belongs to the first failing stage in the fixed order.

**Validates: Requirements 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8, 1.9, 1.10**

### Property 2: Re-arm never loses a wake-up

*For any* interleaving of packet arrivals, polls, unmask writes and sleeps modelled over the mock device, if a core enters `wfi` then every completion that arrives afterwards produces an interrupt that is pending or delivered, and every completion that arrived earlier was consumed by the last poll. In particular, a completion that arrives between the last empty poll and the unmask write is consumed by the post-arm poll, and a core with a wake flag set never executes `wfi`.

**Validates: Requirements 8.1, 8.2, 8.3**

### Property 3: Spin window stays within bounds

*For any* sequence of hit and miss outcomes starting from any valid window, the window stays within `[MIN_SPIN_US, MAX_SPIN_US]` after every step.

**Validates: Requirements 9.5**

### Property 4: Spin window converges

*For any* starting window, `k` consecutive hits with `k >= 3` leave the window at `MAX_SPIN_US`, and `k` consecutive misses with `k >= 3` leave it at `MIN_SPIN_US`.

**Validates: Requirements 9.3, 9.4**

### Property 5: Sleep deadlines are bounded

*For any* `now`, interval or cap, open connection count and optional network deadline, the deadline returned by the governor satisfies `now <= deadline <= now + cap`, and `deadline <= net_deadline` when one is given; the cap equals `sleep_cap_us(mode, open_connections)`.

**Validates: Requirements 8.5, 10.1, 10.2, 10.3, 11.1, 11.2**

### Property 6: ITS command encoding round-trips

*For any* valid `Cmd` value, `decode(encode(c)) == Some(c)`, the command id sits in bits 7:0 of the first word, and bits outside the defined fields are zero.

**Validates: Requirements 2.6, 5.1, 5.2, 5.3**

### Property 7: Table sizing covers all ids and respects limits

*For any* entry size, number of ids and page size, `plan_table` returns a plan with 1 to 256 pages whose capacity covers every id (flat) or whose L1 table covers every L2 page (indirect), or returns `None` only when neither fits.

**Validates: Requirements 2.3**

### Property 8: IORT translation is correct and total

*For any* well-formed IORT and any segment and RID, `device_id` returns `output_base + (rid - input_base)` for the first range containing the RID and `None` otherwise; *for any* byte string, `Iort::parse` returns without panicking.

**Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.5**

### Property 9: MSI-X routing programs exactly the I/O vectors

*For any* pair count `p` with `p + 1 <= table_size`, after `route_interrupts` entries `1..=p` hold the translater address, data equal to their index, and are unmasked; every other entry is masked and aimed at the sink page.

**Validates: Requirements 7.1, 7.2, 7.5**

### Property 10: Unmask register encoding

*For any* `rx_delay` and `tx_delay` below 2^15 and any flags, `intr_control` places each field in its bit range without disturbing the others, and `intr_control(0, 0, true, true) == 0xC000_0000`.

**Validates: Requirements 13.1, 13.2, 13.3**

### Property 11: Poll mode never touches the interrupt path

*For any* sequence of sends, receives, polls and sleeps on a device in poll mode, no unmask register is written and every MSI-X entry stays masked at the sink page, and no core enters interrupt-mode sleeps.

**Validates: Requirements 1.8, 1.9, 7.3, 7.4**

### Property 12: LPI and EventID assignment is injective and in range

*For any* two distinct cores below `MAX_QUEUE_PAIRS`, `lpi_for_core` differs, both LPIs lie in `[8192, 8192 + 2^14 - 8192)`, and `event_for_pair` is never 0 and differs per pair.

**Validates: Requirements 5.3, 5.6**

### Property 13: Demotion follows lost interrupts only

*For any* sequence of wake-up events, a core demotes to `Poll(LostInterrupts)` if and only if it saw `DEMOTE_AFTER_MISSES` consecutive timer wake-ups that found work with no LPI in between.

**Validates: Requirements 1.11**

### Property 14: Translation delivers to the owning core

*For any* set of mapped cores and events in the software ITS model, `INT` for a mapped `(DeviceID, EventID)` makes the mapped LPI pending at the redistributor of the mapped collection's core, and an unmapped event delivers nothing.

**Validates: Requirements 2.6, 5.1, 5.2, 5.3, 5.4, 14.4**

### Property 15: No sleep inside the spin window

*For any* current time before the end of the spin window and any empty poll result, `idle_turn` returns `Run`, writes no unmask register, and does not request a timer deadline; and *for any* poll that finds work, the end of the spin window becomes the current time plus the current window length.

**Validates: Requirements 9.1, 9.2**

### Property 16: Interrupt classification

*For any* INTID `id`, `id` in 1020 to 1023 is classified as spurious, `id >= 8192` is classified as an LPI to dispatch, and no `id` is both.

**Validates: Requirements 6.2**

## Error Handling

### ITS missing, unusable, or failing

**Condition:** no ITS in MADT, `GICD_TYPER.LPIS` clear, `GITS_TYPER.Physical` clear, table allocation fails, `GITS_BASER` accepts no page size, the command queue stalls or times out (100 ms).
**Response:** log one line with the stage and reason, leave `GITS_CTLR.Enabled` clear when init fails, run all cores in poll mode.
**Recovery:** none at run time. The device was never routed, so the system behaves exactly as today.

### No IORT or no mapping for the ENA RID

**Condition:** the IORT is absent, malformed, or has no mapping for the ENA's RID.
**Response:** `Poll(NoIort)` or `Poll(NoIortMapping)`. The driver does not guess `DeviceID = RID`: a wrong DeviceID silently drops every message.
**Recovery:** a build-time override is an open question (Q2).

### Redistributor already has LPIs enabled

**Condition:** `GICR_CTLR.EnableLPIs` is set before quack programs the tables (firmware left it on). `GICR_PROPBASER` and `GICR_PENDBASER` are then not writable.
**Response:** that core runs `Poll(LpisPreEnabled)`.

### Self-test fails on one core

**Condition:** the `INT` does not arrive as the expected INTID within 1 ms, or a command fails.
**Response:** DISCARD the test event, `Poll(SelfTestFailed)` for that core. Other cores keep their mode. The shared device is already routed, so the MSI-X entry of the failed core's vector stays unmasked, but the core never writes its unmask register, so the device never raises it.

### Interrupt never arrives

**Condition:** the device does not raise a message after the unmask write (a Nitro behavior difference, Q3) or the LPI path is broken in a way the self-test could not see.
**Response:** the sleep cap bounds the latency to 1 ms to 10 ms. After 16 consecutive timer wake-ups that found work with no LPI, the core demotes to `Poll(LostInterrupts)` and logs it. Counter `irq_watchdog_hits` records each occurrence.

### Spurious interrupt

**Condition:** an LPI with no new completions (a TX-only completion, a message in flight when the core polled).
**Response:** counted in `irq_spurious`; the core re-enters the governor, which spins briefly and re-arms.

### MSI-X routing fails

**Condition:** `route_interrupts` finds fewer vectors than needed, or the readback of a table entry does not show it unmasked.
**Response:** `unroute_interrupts` restores masked entries aimed at the sink, `Poll(DeviceRejected)`.

### Unknown LPI

**Condition:** an LPI other than the core's own.
**Response:** counted, acknowledged and ended. No wake flag is set.

## Testing Strategy

### Unit testing

- `its.rs`: encoding tests with the values of the GICv3 architecture specification (MAPC, MAPD, MAPTI, INV, SYNC, INT, DISCARD), `GITS_TYPER` decode for a QEMU-like and a Graviton-like value, `GITS_BASER`/`CBASER`/`PROPBASER`/`PENDBASER` field placement, `CmdRing` wrap-around and "one slot free".
- `iort.rs`: synthetic tables (one root complex mapped directly to an ITS group; mapped through an SMMUv3 node; two root complexes; a segment mismatch; a truncated node; a mapping loop) and a table captured from QEMU `virt` once the smoke run can print it.
- `acpi.rs`: MADT with and without GIC ITS structures, more ITS entries than `MAX_ITS`.
- `executor.rs`: the existing `IdlePolicy` and `wake_deadline_us` tests stay; add `SpinPolicy`, `sleep_cap_us`, and `idle_turn` scenarios (spin then sleep; hit grows the window; armed core skips a second unmask; demotion after 16 misses).
- `quack-ena`: unmask register encoding; `route_interrupts` on the mock (entries, readback, restore on failure); `arm_interrupt` is a no-op in poll mode.

### Property-based testing

**Property test library:** `proptest` (already a dev-dependency of `quack-kernel` and `quack-ena`). Minimum 100 cases per property. Each test carries the tag `Feature: ena-interrupts, Property N: <title>`.

- Properties 3, 4, 5, 6, 7, 10, 12, 13, 15, 16 are pure and run in `quack-kernel/tests/` or in module tests (Property 16 needs a pure `classify_intid` split out of `irq_entry`).
- Property 8 generates well-formed IORT tables and arbitrary byte strings.
- Property 1 generates every `Probe`.
- Properties 2, 9, 11 run over `MockHal` (the model in task 5.3). Property 2 drives `idle_turn` through an `IdleEnv` backed by a mock queue pair and a modelled core (`pending_msi`, `wake flag`, `sleeping`), with arrivals injected at every call boundary of the env.
- Property 14 runs the real `ItsDriver` against `FakeIts`, a software ITS that decodes the command queue, maintains device, collection and ITT state, and records LPI pending bits per redistributor.

PBT does not apply to: the hardware glue in `irq.rs` and `platform.rs`, the MMIO ordering, QEMU behavior, and the hardware validation. Those use smoke tests and measurement.

### Integration testing

QEMU smoke (`xtask/tests/qemu_smoke.rs`), run with `its=on` and `its=off`. The QEMU path uses virtio-net, which stays polled.

| QEMU option | Expected console |
|---|---|
| `-M virt,gic-version=3,its=on` | `its:` init lines, a self-test line for core 0, `irq: mode poll (nic has no interrupts)`, HTTP/3 request still passes |
| `-M virt,gic-version=3,its=off` | `irq: mode poll (no ITS in MADT)`, request still passes |

`xtask qemu` gets `--its on|off`. The test accepts a missing ITS in the firmware tables only with `its=off`.

### Hardware validation

`scripts/graviton-validate.sh` on c7g.xlarge and t4g.xlarge, with these additions:

- `EXPECT_IRQ_MODE=interrupt|poll|any` checks the boot lines.
- With `interrupt`, every queue that received frames must have a nonzero `irq wakes` counter in its heartbeat line.
- Existing checks (boot line, ENA queues, HTTP/3, TCP, queue spread) must still pass.

Comparison method (`scripts/irq-compare.sh`, one instance type at a time, two images that differ only in `[net] interrupts = "off"` or `"auto"`):

1. **Idle wake rate.** After DHCP and with no client traffic, read two consecutive per-core heartbeat lines 10 s apart and compute `(parks_2 - parks_1) / 10` for wake-ups per second. Repeat with one open QUIC connection held idle from the client.
2. **First-packet latency.** From `CLIENT_HOST` in the VPC, send 200 ICMP echoes at 0.2 s spacing (`ping -c 200 -i 0.2`, an idle gap long enough to reach the maximum back-off) and report p50 and p99 round-trip time. Then send 200 HTTP/3 requests on fresh connections with the same spacing and report p50 and p99 of `time_connect` and `time_total`. This is the in-VPC request latency from the client host.
3. **Loaded latency.** The same HTTP/3 request set with 16 concurrent clients, to show that interrupt mode does not regress the sustained-load case.
4. Report a table of poll against interrupt for both instance types. Pass criteria: p50 first-packet RTT improves in interrupt mode, loaded p99 does not regress by more than 5%, and idle wake rate with no connections drops by at least a factor of 10.

## Performance Considerations

- **Wake latency.** A packet that arrives while the core sleeps now costs one LPI delivery (ITS translation, redistributor, exception entry) plus the existing poll, instead of up to 1 ms. On a hypervisor-emulated GIC (the comment in `platform.rs` notes that Graviton emulates GIC registers) the LPI path may trap, so the measured benefit may be smaller than the architecture suggests.
- **Idle wake rate.** With no connections the cap is 10 ms (100 wake-ups per second, from up to 1000). With a connection open the cap is 1 ms, so the wake rate stays at today's level. Raising `IRQ_OPEN_CAP_US` needs tokio's next timer deadline (Q6). It is the main follow-up.
- **Spin cost.** At most 50 µs of busy polling after activity per episode, and it shrinks to 10 µs when spins keep missing. A spin turn does a full `poll` (stack included). A cheaper "completion ready" peek on the NIC is a possible optimization.
- **Unmask writes.** One MMIO write per sleep attempt when not already armed. A busy core never writes it. A core that sleeps repeatedly without interrupts (timer wake-ups only) writes it once, because `armed` persists.
- **TX completions.** The two CQs of a pair share one vector (as in Linux), so a TX completion that arrives while the core sleeps wakes it for no receive work. Moderation or a polled TX CQ (vector -1, as DPDK uses) can remove these (Q7).
- **Memory.** About 8 KiB of LPI configuration, 64 KiB pending table per participating core, a 4 KiB command queue, and the ITS device and collection tables (a few pages): under 2.5 MiB for 32 cores.

## Security Considerations

- MSI-X messages now reach the interrupt controller. The message address is a fixed `GITS_TRANSLATER` and the data is a small EventID, so the device can only raise events that quack mapped for its own DeviceID. An unmapped event is discarded by the ITS.
- The sink page stays in use for the admin vector, all unused vectors, and poll mode, so a message that escapes masking still cannot reach the GIC in those cases.
- The ITS command queue, tables, and ITT are kernel memory that the ITS (not the NIC) reads. They are allocated from the DMA allocator and never exposed to modules.
- The LPI handler does no allocation and takes no locks. The command queue lock is taken only at boot.
- The IORT parser handles untrusted-format input from firmware: it bounds-checks every offset and limits chain depth so a malformed table cannot cause an out-of-bounds read or a hang.
- Interrupts add no new attack surface for network input: a flood of packets raises at most one interrupt per re-arm, and the NAPI cycle masks the vector while polling.

## Dependencies

- No new crates. `proptest` (dev) and `quack-mem::DmaAllocator` are already present.
- Firmware and platform: ACPI MADT GIC ITS structures and IORT (on QEMU `virt` with `its=on`, on Graviton as far as known, see Q1 and Q2), a GICv3 with LPI support.
- Reference sources (`amzn-drivers` tag `ena_linux_3.0.0`): `kernel/linux/ena/ena_netdev.c` (`ena_intr_msix_io`, `ena_io_poll`, `ena_unmask_interrupt`, `ena_update_ring_numa_node`, DIM in `ena_dim_work`), `kernel/linux/common/ena_com/ena_eth_com.h` (`ena_com_unmask_intr`), `ena_com.h` (`ena_com_update_intr_reg`, `ENA_INTR_INITIAL_{TX,RX}_INTERVAL_USECS`), `ena_com.c` (`ena_com_init_interrupt_moderation`, `ena_com_update_nonadaptive_moderation_interval_*`), `userspace/dpdk/ena/ena_ethdev.c` (`ena_setup_rx_intr`, `ena_rx_queue_intr_set`).
- Existing specs: `quack-unikernel` (D4, D7, D9, requirements 5.6, 7.5), `ena-c7g-create-cq` (MSI-X enabled and masked, sink page, vector assignment).

## Observability

Counters per core, mirrored into the `StatsRegistry` after each poll the way `ENA_NAMES` is (new name table `IRQ_NAMES`): `irq_wakes`, `irq_spurious`, `irq_rearms`, `irq_rearm_races`, `irq_watchdog_hits`, `spin_turns`, `spin_hits`, `spin_misses`, `parks`, `sleeps`, `timer_wakes`.

The heartbeat line keeps its current prefix (`core N: polls P, net rx ... tcp T; qQ rx R ...`, which `graviton-validate.sh` matches with `core [0-9]+: polls .* q([0-9]+) rx ([0-9]+)`) and appends `; irq <mode> wakes W spurious S rearms R/RACE spin H/M sleeps Z wd D` at the end.

Boot lines: `irq: mode ...` once, `irq: core N ...` per core, `its: ...` for the ITS driver stages. A demotion logs `irq: core N poll (lost interrupts)`.

## Open Questions

These are unresolved. The design handles each by falling back to poll mode, or by a measurable knob, and does not guess.

| # | Question | How the design copes | How it gets answered |
|---|----------|----------------------|----------------------|
| Q1 | Do all Graviton generations (c6g/t4g Graviton2, c7g Graviton3, c8g Graviton4) expose a GICv3 ITS to a non-Linux guest through ACPI MADT? | `NoIts` fallback. | Task 11.1 prints MADT ITS entries, `GITS_TYPER` and `GICD_TYPER` on c7g.xlarge and t4g.xlarge. |
| Q2 | Is an IORT present on Nitro, and does it map the ENA's RID to an ITS DeviceID? Is `DeviceID == RID` there? | `NoIort`/`NoIortMapping` fallback. No guessing. | Same probe dumps the IORT. If the mapping is absent but the ITS works with `DeviceID = RID`, add an explicit build-time override rather than a silent default. |
| Q3 | Does Nitro need `INTERRUPT_MODERATION` configured before the first unmask (Linux sends intervals on its first unmask; DPDK sends none)? Does the device raise a message for completions that arrived while the vector was masked? | The first version follows DPDK (no moderation update). The post-arm poll makes correctness independent of the second answer. Watchdog and demotion catch the first. | Hardware validation. If no interrupt arrives, switch `arm_interrupt` to `intr_control(rx_us/res, tx_us/res, true, false)` with Linux's initial intervals after a `GET_FEATURE(INTERRUPT_MODERATION)`. |
| Q4 | Does the firmware enable LPIs (`GICR_CTLR.EnableLPIs`) before handing over? | `LpisPreEnabled` fallback per core. | Probe line. |
| Q5 | Is the (hypervisor-emulated) GIC coherent with CPU caches for the tables? | Readback of shareability, `clean` after writes when not coherent. | Probe line, then the self-test. |
| Q6 | Can the park hook learn tokio's next timer deadline? Today it cannot, which is why the sleep cap exists. | Cap by open connections. | Follow-up spec: a deadline registry in the shim or a timed futex wait that parks with `wfi`. |
| Q7 | Should the TX CQ use vector -1 (as DPDK does) so TX completions do not wake a sleeping core? | Shared vector as in Linux, known to work on c7g after the host-info fix. | Measure `irq_spurious` on hardware. |
| Q8 | `ena_update_ring_numa_node` writes the CQ NUMA register when a queue's CPU changes. Is it needed on Graviton? | Not written. Each queue is pinned to one core on a single-node instance. | Check `numa_node_register_offset` use in a multi-node instance type if one is ever used. |
| Q9 | Which ITS is used when MADT lists several? | The one whose id appears in the IORT mapping for the ENA. | Unit tests with several entries. |

## Interaction with Existing Decisions

- **D4 (shard per core):** preserved. One LPI and one collection per core, no cross-core handler work.
- **D7 (poll-mode ENA):** superseded for ENA when interrupts are available. Poll mode remains as the fallback and for QEMU.
- **D9 (virtio-net on QEMU):** the virtio path stays polled (decision I7).
- **`ena-c7g-create-cq`:** the MSI-X sequence, the sink page, `max_pairs` and `vector_for_pair` are reused. The "no message may ever be delivered" rule applies to poll mode and to every vector other than `1..=pairs` in interrupt mode.
