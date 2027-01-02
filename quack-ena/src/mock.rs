//! `MockHal`: a software ENA device behind the [`Hal`] trait, for host tests.
//!
//! The model implements the BAR0 register block, the admin queue (host-memory rings, phase
//! bits, 64-byte entries), the features the driver negotiates, host-placement tx/rx queue
//! pairs, and a virtual clock. It can be told to stop responding at a chosen [`InitStep`] and
//! to return error completions. LLQ placement is accepted at queue creation (and LLQ feature
//! negotiation is modelled), but BAR2 memory is not modelled, so data moves only through
//! host-memory rings.
//!
//! Time is virtual. [`Hal::sleep`] advances it and every [`Hal::now`] call advances it by 1 us,
//! so a driver that busy-polls with a deadline always terminates.
//!
//! Stop points ([`MockHal::stop_at`]):
//! - `Probe`: readless MMIO reads are never answered and direct register reads return all ones.
//! - `Reset`: `DEV_STS.reset_in_progress` never clears after a reset.
//! - `AdminQueue`: after a completed reset `DEV_STS.ready` stays clear.
//! - `Features`, `Llq`, `CreateQueues`, `Rss`: admin commands belonging to that step are
//!   consumed from the AQ but never completed.
//!
//! Error completions: [`MockHal::inject_admin_error`] (admin status), [`MockHal::inject_tx_error`]
//! (non-zero tx completion status, frame not sent) and [`MockHal::inject_rx_frame`] with
//! `error = true` (zero-length rx completion with the L3/L4 checksum error bits set).

use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::time::Duration;

use crate::InitStep;
use crate::admin::{
    self, AcqCommonDesc, AenqFeatureDesc, AqEntry, CreateCqCmd, CreateCqResp, CreateSqCmd,
    CreateSqResp, DestroyCqCmd, DestroySqCmd, DeviceAttr, FeatCmdHeader, HostAttrDesc, HostInfo,
    LlqDesc, MmioReadLessResp, MtuDesc, QueueExtFeature, QueueFeature, RssHashFunction,
    RssIndTable, RssIndTableEntry, feature, opcode, status,
};
use crate::hal::{DmaBuf, Hal, Instant};
use crate::io::{self, RxCdescBase, RxDesc, TX_CDESC_PHASE, TxCdesc, TxDesc, TxMetaDesc};
use crate::regs;
use crate::wire::Wire;

/// Base of per-SQ doorbell registers in BAR0; stride [`DB_STRIDE`].
pub const SQ_DB_BASE: usize = 0x1000;
/// Base of per-CQ registers in BAR0 (head doorbell at +0, interrupt unmask +4, NUMA +8).
pub const CQ_REG_BASE: usize = 0x2000;
/// Per-queue register stride.
pub const DB_STRIDE: usize = 0x10;
/// Tx completion status used for injected errors.
pub const TX_STATUS_ERROR: u8 = 1;
/// Status bits set in an injected rx error completion.
pub const RX_ERROR_STATUS: u32 = io::RX_CDESC_L3_CSUM_ERR | io::RX_CDESC_L4_CSUM_ERR;

/// Device behaviour knobs.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct MockConfig {
    pub mac: [u8; 6],
    pub mtu: u32,
    /// Maximum number of tx and of rx queues (and CQs of each kind).
    pub max_queue_pairs: u32,
    pub max_queue_depth: u32,
    /// Advertise device LLQ.
    pub llq_supported: bool,
    /// Advertise `MAX_QUEUES_EXT`; otherwise the driver must use `MAX_QUEUES_NUM`.
    pub queue_ext: bool,
    /// Reset timeout advertised in `CAPS`, 100 ms units.
    pub reset_timeout_100ms: u32,
    /// Admin command timeout advertised in `CAPS`, 100 ms units.
    pub admin_cmd_timeout_100ms: u32,
    /// How long a reset takes.
    pub reset_delay: Duration,
    /// RSS indirection table size, as log2 (min, max).
    pub rss_table_log2: (u16, u16),
    /// Advertise and accept `RSS_HASH_FUNCTION`. Graviton ENA functions do not: the feature
    /// bit is clear and `GET_FEATURE` returns `UNSUPPORTED_OPCODE`.
    pub rss_hash_configurable: bool,
    /// Hash fields the device supports for each of the first eight protocols (`RSS_HASH_INPUT`).
    pub rss_input_supported: u16,
    /// Reject every `SET_FEATURE(RSS_HASH_FUNCTION)` with status 5 (illegal parameter), whatever
    /// its layout, as c7g.xlarge did for the first fix.
    pub reject_hash_set: bool,
    /// c7g-style `CREATE_CQ` rule: rejected with `UNKNOWN_ERROR` (status 6). `None` is t4g-like.
    pub c7g_cq_rule: Option<C7gCqRule>,
    /// Entries in the MSI-X table of the PCI function. Zero removes the MSI-X capability.
    pub msix_table_size: u16,
    /// LLQ accel flags the device supports (`LLQ_ACCEL_*`). Zero is a device without them.
    pub llq_accel: u16,
    /// With `LIMIT_TX_BURST`: bytes the device accepts between two SQ doorbells (zero: no limit).
    pub llq_dev_burst_bytes: u16,
    /// Reject every `CREATE_CQ` with status 6 unless the host did what [`ProbeNeed`] names. A
    /// model of one hypothesis at a time for the `ena-probe` retry loop; independent of
    /// [`MockConfig::c7g_cq_rule`]. Also advertises the read-only features the `Gets` need reads.
    pub probe_needs: Option<ProbeNeed>,
    /// Advertise `INTERRUPT_MODERATION` in the supported features. A c7g-style device does this
    /// by itself once the host declares the bit (see the `c7g_cq_rule` view); set directly it
    /// models a device that offers it unconditionally.
    pub advertise_interrupt_moderation: bool,
}

/// One thing a device under test may demand before it accepts a `CREATE_CQ`. These mirror the
/// knobs of the `ena-probe` matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeNeed {
    /// The admin vector and the CQ's vector are unmasked in the MSI-X table.
    Unmask,
    /// CQ depth of at least 512.
    Depth,
    /// `GET_FEATURE(LLQ)` with feature version 2.
    LlqV2,
    /// `GET_FEATURE` of `STATELESS_OFFLOAD_CONFIG`, `HW_HINTS` and `INTERRUPT_MODERATION`.
    Gets,
    /// LLQ configured with 128 B entries.
    Entry128,
}

/// How a c7g-class device rejects `CREATE_CQ` (see the ena-c7g-create-cq spec).
///
/// The earlier descriptor hypotheses (interrupt mode with vector -1, 2-word tx entries, a depth
/// cap) were removed: on c7g.xlarge, polled CQs, vectors 0 and 1, and 4-word entries were all
/// rejected with status 6 as well, so the descriptor fields were not the cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum C7gCqRule {
    /// The handshake Linux performs. Otherwise every `CREATE_CQ` fails with status 6.
    ///
    /// Measured on c7g.xlarge (Run 5 probe matrix):
    /// - Host info as Linux sends it: `os_type` Linux and every `driver_supported_features` bit
    ///   of [`admin::HOST_INFO_FEATURES_LINUX`]. With DPDK-style host info (`os_type` 3, features
    ///   0x12, strings "quack") every attempt got status 6; with the Linux host info every
    ///   attempt created queues. The mock cannot tell which field the device checks, so it
    ///   requires `os_type` and the feature set; the strings and versions are not checked.
    ///   Run 5 disproved as requirements: unmasking MSI-X entries, CQ depth 512, `GET_FEATURE(LLQ)`
    ///   version 2, the extra read-only GETs, and 128 B LLQ entries. None is encoded here.
    ///
    /// Reference-matching but unproven (Linux, FreeBSD and DPDK do it, and every probe attempt
    /// already did it, so the matrix could not test it; keeping them makes the mock demand what
    /// the reference drivers do, not what c7g was shown to need):
    /// - `SET_FEATURE(HOST_ATTR_CONFIG)` before the first `GET_FEATURE(DEVICE_ATTRIBUTES)`.
    ///   Reading the device
    ///   attributes first also hides the LLQ feature bit, as observed on c7g.xlarge; a host that
    ///   does not declare the RSS bit does not see the `RSS_HASH_FUNCTION` feature (c7g, and the
    ///   Haiku report).
    /// - `GET_FEATURE(LLQ)` with feature version 1 or higher. Version 0 returns the legacy layout
    ///   (no recommended entry size, wide depth or accel mode), as on c7g.xlarge.
    /// - When `RSS_HASH_FUNCTION` is advertised, `SET_FEATURE(RSS_HASH_FUNCTION)` before the first
    ///   `CREATE_CQ` (Linux `ena_probe`, FreeBSD).
    /// - No `SET_FEATURE(MTU)` before the first `CREATE_CQ`.
    /// - MSI-X enabled in the PCI function, and every CQ carries interrupt mode and a vector that
    ///   exists in the table (Run 4 hypothesis; Run 5 had it on in every attempt).
    /// - When the device offers LLQ accel flags and the driver configured LLQ, it enabled all of
    ///   them, as Linux does unconditionally (issue 368; Run 5 had it on in every attempt).
    ///
    /// With the Linux host info the device also advertises `INTERRUPT_MODERATION` (feature 20);
    /// the mock does the same. Nothing requires the driver to use it.
    ReferenceHandshake,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
            mtu: 9001,
            max_queue_pairs: 8,
            max_queue_depth: 1024,
            llq_supported: true,
            queue_ext: true,
            reset_timeout_100ms: 3,
            admin_cmd_timeout_100ms: 3,
            reset_delay: Duration::from_millis(50),
            rss_table_log2: (2, 7),
            rss_hash_configurable: true,
            rss_input_supported: 0x3f,
            reject_hash_set: false,
            c7g_cq_rule: None,
            msix_table_size: 32,
            llq_accel: 0,
            llq_dev_burst_bytes: 0,
            probe_needs: None,
            advertise_interrupt_moderation: false,
        }
    }
}

/// One admin command seen by the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminLogEntry {
    pub opcode: u8,
    /// Feature ID for `GET_FEATURE` / `SET_FEATURE`.
    pub feature: Option<u8>,
    /// Completion status written, or `None` if the device never completed the command.
    pub status: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
struct AdminFault {
    opcode: u8,
    feature: Option<u8>,
    status: u8,
    remaining: usize,
}

#[derive(Debug)]
struct CqState {
    base: u64,
    depth: u16,
    entry_bytes: usize,
    /// Entries written so far.
    count: u32,
    /// MSI-X vector from `CREATE_CQ`.
    vector: u32,
    /// An unmask register write with the unmask flag arrived and no message was sent since.
    armed: bool,
}

#[derive(Debug)]
struct SqState {
    base: u64,
    depth: u16,
    cq_idx: u16,
    tx: bool,
    /// Descriptors consumed (wrapping at 16 bits like the doorbell).
    head: u16,
    /// Tx: payload assembled from descriptors of the current packet.
    cur: Vec<u8>,
    cur_req_id: u16,
    cur_comp_req: bool,
    /// Rx: posted buffers `(req_id, phys, len)`.
    posted: VecDeque<(u16, u64, usize)>,
    /// Tx: submission queue lives in BAR2.
    llq: bool,
}

/// MSI-X table entry as the device sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MsixEntry {
    pub address: u64,
    pub data: u32,
    /// Vector control; bit 0 is the mask bit.
    pub control: u32,
}

/// MSI-X state of the mock PCI function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsixState {
    pub enabled: bool,
    pub function_mask: bool,
    pub table: Vec<MsixEntry>,
}

/// One MSI-X message the mock device sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsiMessage {
    pub address: u64,
    pub data: u32,
}
/// BAR holding the MSI-X table (at offset 0) and PBA (at [`MSIX_PBA_OFFSET`]).
pub const MSIX_BAR: u8 = 1;
/// PBA offset inside [`MSIX_BAR`].
pub const MSIX_PBA_OFFSET: usize = 0x1000;
/// Size of [`MSIX_BAR`].
const MSIX_BAR_SIZE: u64 = 0x2000;
/// Configuration space offset of the MSI-X capability (a power management capability precedes it).
const MSIX_CAP: u16 = 0x50;
/// Command register `INTx` disable bit.
pub const PCI_COMMAND_INTX_DISABLE: u32 = 1 << 10;

#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
struct HandshakeFaults {
    /// `GET_FEATURE(DEVICE_ATTRIBUTES)` was answered before host attributes were registered.
    dev_attr_before_host_info: bool,
    /// `SET_FEATURE(MTU)` was accepted before any `CREATE_CQ`.
    mtu_before_cq: bool,
    /// `GET_FEATURE(LLQ)` was sent with feature version 0.
    llq_legacy_query: bool,
    /// `GET_FEATURE(LLQ)` was sent with feature version 2.
    llq_v2_query: bool,
    /// Offload, hardware hints and interrupt moderation were each read.
    gets_seen: u8,
}

/// Rule violations by the driver's tx path under the LLQ accel flags.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TxRuleFaults {
    /// Entries without the metadata descriptor `DISABLE_META_CACHING` requires (or with a
    /// malformed one).
    pub meta: u32,
    /// Entries written beyond the `LIMIT_TX_BURST` budget between two doorbells.
    pub burst: u32,
}

#[derive(Debug, Default)]
struct DeviceState {
    now_ns: u64,
    stop_at: Option<InitStep>,
    // Registers.
    aq_base: u64,
    aq_caps: u32,
    acq_base: u64,
    acq_caps: u32,
    aenq_caps: u32,
    aenq_base: u64,
    intr_mask: u32,
    dev_ctl: u32,
    mmio_resp: u64,
    reset_done_at: Option<u64>,
    reset_completed: bool,
    // Admin queue.
    aq_head: u16,
    acq_count: u32,
    // Objects.
    cqs: Vec<Option<CqState>>,
    sqs: Vec<Option<SqState>>,
    // Negotiated state, for assertions.
    host_attr: Option<HostAttrDesc>,
    /// `driver_supported_features` from the last accepted host information page.
    host_features: u32,
    host_os_type: u32,
    /// The whole last accepted host information page.
    host_info: Option<HostInfo>,
    /// Handshake order violations seen since reset ([`C7gCqRule::ReferenceHandshake`]).
    handshake: HandshakeFaults,
    mtu_set: Option<u32>,
    aenq_enabled: Option<u32>,
    llq_enabled: Option<LlqDesc>,
    rss_func: Option<RssHashFunction>,
    /// Selected hash fields per protocol and enabled input sort, from `SET_FEATURE(RSS_HASH_INPUT)`.
    rss_input: Option<([u16; admin::rss_proto::NUM], u16)>,
    rss_table: Option<Vec<u16>>,
    // Observability and fault injection.
    admin_log: Vec<AdminLogEntry>,
    /// Every `CREATE_CQ` descriptor received, in order.
    create_cq_cmds: Vec<CreateCqCmd>,
    faults: Vec<AdminFault>,
    wire: Vec<(usize, Vec<u8>)>,
    tx_errors_pending: u32,
    auto_tx_completion: bool,
    pending_tx: VecDeque<(usize, TxCdesc)>,
    barriers: u64,
    /// Lines passed to `Hal::log`.
    log_lines: Vec<String>,
    /// BAR2 contents (LLQ entries), grown on write.
    llq_mem: Vec<u8>,
    allocs: Vec<(usize, Layout)>,
    // PCI function state (survives an ENA reset).
    pci_command: u32,
    msix_control: u32,
    msix_table: Vec<u32>,
    /// Pending bits of the MSI-X PBA (vectors 0..64).
    msix_pba: u64,
    /// Messages sent and not yet taken.
    msi_sent: VecDeque<MsiMessage>,
    /// Messages still to discard (message loss injection).
    msi_drop: u32,
    /// `(cq index, value)` of every CQ unmask register write, in order.
    unmask_writes: Vec<(usize, u32)>,
    // Observability for the LLQ accel rules.
    tx_faults: TxRuleFaults,
    /// `(tx SQ ordinal, tail)` of every tx SQ doorbell write, with the LLQ entries it released.
    tx_doorbells: Vec<(usize, u16, u32)>,
    /// Most LLQ entries released by one doorbell.
    max_entries_per_doorbell: u32,
    /// `INTR_MASK` and `AENQ_HEAD_DB` values in write order, with the `CREATE_CQ` count at the time.
    reg_writes: Vec<(usize, u32, usize)>,
}

impl Drop for DeviceState {
    fn drop(&mut self) {
        for (addr, layout) in self.allocs.drain(..) {
            // SAFETY: `addr` came from `alloc_zeroed(layout)` in `dma_alloc` and is freed once.
            unsafe { dealloc(core::ptr::with_exposed_provenance_mut(addr), layout) };
        }
    }
}

/// Software ENA device plus platform. Clones share one device, so a test keeps a handle for
/// fault injection while the driver owns another.
#[derive(Debug, Clone)]
pub struct MockHal {
    cfg: Rc<MockConfig>,
    st: Rc<RefCell<DeviceState>>,
}

impl Default for MockHal {
    fn default() -> Self {
        Self::new()
    }
}

fn step_of(opcode: u8, feature_id: Option<u8>) -> InitStep {
    match opcode {
        opcode::CREATE_CQ | opcode::CREATE_SQ | opcode::DESTROY_CQ | opcode::DESTROY_SQ => {
            InitStep::CreateQueues
        }
        _ => match feature_id {
            Some(feature::LLQ) => InitStep::Llq,
            Some(
                feature::RSS_HASH_FUNCTION
                | feature::RSS_HASH_INPUT
                | feature::RSS_INDIRECTION_TABLE_CONFIG,
            ) => InitStep::Rss,
            _ => InitStep::Features,
        },
    }
}

fn is_pow2(v: u16) -> bool {
    v.is_power_of_two()
}

impl MockHal {
    /// Device with default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(MockConfig::default())
    }

    /// Device with a specific configuration.
    #[must_use]
    pub fn with_config(cfg: MockConfig) -> Self {
        let mut st = DeviceState::default();
        st.auto_tx_completion = true;
        // The command register of the c7g console: memory space, bus master, MWI. Table entries
        // start unmasked (stricter than the PCI reset value) so masking is observable.
        st.pci_command = 0x0016;
        st.msix_table = vec![0; usize::from(cfg.msix_table_size) * 4];
        Self {
            cfg: Rc::new(cfg),
            st: Rc::new(RefCell::new(st)),
        }
    }

    /// Configuration in use.
    #[must_use]
    pub fn config(&self) -> &MockConfig {
        &self.cfg
    }

    /// Stop responding at `step` (see module docs), or resume normal behaviour with `None`.
    pub fn stop_at(&self, step: Option<InitStep>) {
        self.st.borrow_mut().stop_at = step;
    }

    /// Fail the next `times` admin commands matching `opcode` (and `feature` if given) with
    /// completion `status`. The command has no other effect.
    pub fn inject_admin_error(&self, opcode: u8, feature: Option<u8>, status: u8, times: usize) {
        self.st.borrow_mut().faults.push(AdminFault {
            opcode,
            feature,
            status,
            remaining: times,
        });
    }

    /// Complete the next `n` transmitted packets with an error status and do not put them on the wire.
    pub fn inject_tx_error(&self, n: u32) {
        self.st.borrow_mut().tx_errors_pending += n;
    }

    /// When false, tx completions are held until [`MockHal::release_tx_completions`].
    pub fn set_auto_tx_completion(&self, auto: bool) {
        self.st.borrow_mut().auto_tx_completion = auto;
    }

    /// Post up to `n` held tx completions. Returns how many were posted.
    #[must_use]
    pub fn release_tx_completions(&self, n: usize) -> usize {
        let mut st = self.st.borrow_mut();
        let mut done = 0;
        while done < n {
            let Some((sq, cd)) = st.pending_tx.pop_front() else {
                break;
            };
            st.post_tx_cdesc(sq, cd);
            done += 1;
        }
        done
    }

    /// Deliver `frame` into the next posted buffer of the `rx_queue`-th rx SQ (creation order).
    /// With `error`, deliver a zero-length completion with checksum error bits instead.
    /// Returns false if no buffer is posted or the queue does not exist.
    #[must_use]
    pub fn inject_rx_frame(&self, rx_queue: usize, frame: &[u8], error: bool) -> bool {
        self.st.borrow_mut().rx_deliver(rx_queue, frame, error)
    }

    /// Frames the device put on the wire, tagged with the tx SQ ordinal. Drains the list.
    #[must_use]
    pub fn take_wire_frames(&self) -> Vec<(usize, Vec<u8>)> {
        core::mem::take(&mut self.st.borrow_mut().wire)
    }

    /// The host information page of the last accepted `SET_FEATURE(HOST_ATTR_CONFIG)`.
    #[must_use]
    pub fn host_info(&self) -> Option<HostInfo> {
        self.st.borrow().host_info
    }

    /// Admin commands seen so far.
    #[must_use]
    pub fn admin_log(&self) -> Vec<AdminLogEntry> {
        self.st.borrow().admin_log.clone()
    }

    /// `CREATE_CQ` descriptors received so far, in order.
    #[must_use]
    pub fn create_cq_cmds(&self) -> Vec<CreateCqCmd> {
        self.st.borrow().create_cq_cmds.clone()
    }

    /// Number of `barrier_write` calls.
    #[must_use]
    pub fn barrier_count(&self) -> u64 {
        self.st.borrow().barriers
    }

    /// Diagnostic lines the driver passed to `Hal::log`, oldest first.
    #[must_use]
    pub fn log_lines(&self) -> Vec<String> {
        self.st.borrow().log_lines.clone()
    }

    /// Host-attribute descriptor from the last `SET_FEATURE(HOST_ATTR_CONFIG)`.
    #[must_use]
    pub fn host_attr(&self) -> Option<HostAttrDesc> {
        self.st.borrow().host_attr
    }

    /// MTU from the last `SET_FEATURE(MTU)`.
    #[must_use]
    pub fn mtu_set(&self) -> Option<u32> {
        self.st.borrow().mtu_set
    }

    /// Enabled AENQ groups from the last `SET_FEATURE(AENQ_CONFIG)`.
    #[must_use]
    pub fn aenq_enabled(&self) -> Option<u32> {
        self.st.borrow().aenq_enabled
    }

    /// LLQ configuration from the last accepted `SET_FEATURE(LLQ)`.
    #[must_use]
    pub fn llq_enabled(&self) -> Option<LlqDesc> {
        self.st.borrow().llq_enabled
    }

    /// RSS hash function from the last `SET_FEATURE(RSS_HASH_FUNCTION)`.
    #[must_use]
    pub fn rss_function(&self) -> Option<RssHashFunction> {
        self.st.borrow().rss_func
    }

    /// Hash fields per protocol and enabled input sort from the last `SET_FEATURE(RSS_HASH_INPUT)`.
    #[must_use]
    pub fn rss_hash_input(&self) -> Option<([u16; admin::rss_proto::NUM], u16)> {
        self.st.borrow().rss_input
    }

    /// RSS indirection table (CQ index per entry) from the last `SET_FEATURE`.
    #[must_use]
    pub fn rss_table(&self) -> Option<Vec<u16>> {
        self.st.borrow().rss_table.clone()
    }

    /// Number of live CQs and SQs.
    #[must_use]
    pub fn live_queues(&self) -> (usize, usize) {
        let st = self.st.borrow();
        (
            st.cqs.iter().flatten().count(),
            st.sqs.iter().flatten().count(),
        )
    }

    /// Current virtual time in nanoseconds (does not advance it).
    #[must_use]
    pub fn now_ns(&self) -> u64 {
        self.st.borrow().now_ns
    }

    /// MSI-X state of the PCI function, `None` without the capability.
    #[must_use]
    pub fn msix_state(&self) -> Option<MsixState> {
        let st = self.st.borrow();
        let n = usize::from(self.cfg.msix_table_size);
        (n > 0).then(|| MsixState {
            enabled: st.msix_control & MSIX_ENABLE != 0,
            function_mask: st.msix_control & MSIX_FUNCTION_MASK != 0,
            table: st
                .msix_table
                .chunks_exact(4)
                .map(|e| MsixEntry {
                    address: u64::from(e[0]) | u64::from(e[1]) << 32,
                    data: e[2],
                    control: e[3],
                })
                .collect(),
        })
    }

    /// PCI command register (low half of the dword at offset 4).
    #[must_use]
    pub fn pci_command(&self) -> u32 {
        self.st.borrow().pci_command
    }

    /// BAR2 contents written so far: LLQ entry `slot` of the `tx_ordinal`-th tx SQ starts at
    /// `tx_ordinal * 0x10000 + slot * entry_size`.
    #[must_use]
    pub fn llq_memory(&self) -> Vec<u8> {
        self.st.borrow().llq_mem.clone()
    }

    /// Violations of the LLQ accel flag rules by the tx path.
    #[must_use]
    pub fn tx_rule_faults(&self) -> TxRuleFaults {
        self.st.borrow().tx_faults
    }

    /// Every tx SQ doorbell as `(tx SQ ordinal, tail, LLQ entries it released)`.
    #[must_use]
    pub fn tx_doorbells(&self) -> Vec<(usize, u16, u32)> {
        self.st.borrow().tx_doorbells.clone()
    }

    /// Most LLQ entries one doorbell released.
    #[must_use]
    pub fn max_entries_per_doorbell(&self) -> u32 {
        self.st.borrow().max_entries_per_doorbell
    }

    /// Writes to `INTR_MASK` (offset 0x4c) and `AENQ_HEAD_DB` (0x40) in order, as
    /// `(register, value, CQs created so far)`.
    #[must_use]
    /// Take the messages the device sent since the last call, oldest first.
    pub fn take_msi(&self) -> Vec<MsiMessage> {
        self.st.borrow_mut().msi_sent.drain(..).collect()
    }
    /// Discard the next `n` messages: the device believes it sent them (the CQ disarms) but
    /// none is recorded.
    pub fn drop_next_msi(&self, n: u32) {
        self.st.borrow_mut().msi_drop = n;
    }
    /// `(CQ index, value)` of every CQ interrupt unmask register write, in order.
    #[must_use]
    pub fn unmask_writes(&self) -> Vec<(usize, u32)> {
        self.st.borrow().unmask_writes.clone()
    }
    /// MSI-X pending bit array (bit `v` is vector `v`).
    #[must_use]
    pub fn msix_pba(&self) -> u64 {
        self.st.borrow().msix_pba
    }
    #[must_use]
    pub fn admin_intr_writes(&self) -> Vec<(usize, u32, usize)> {
        self.st.borrow().reg_writes.clone()
    }
}

const MSIX_ENABLE: u32 = 1 << 15;
const MSIX_FUNCTION_MASK: u32 = 1 << 14;

impl Hal for MockHal {
    fn mmio_read32(&self, bar: u8, off: usize) -> u32 {
        if bar == MSIX_BAR && self.cfg.msix_table_size > 0 {
            let st = self.st.borrow();
            if (MSIX_PBA_OFFSET..MSIX_PBA_OFFSET + 8).contains(&off) && off % 4 == 0 {
                return (st.msix_pba >> ((off - MSIX_PBA_OFFSET) * 8)) as u32;
            }
            return st
                .msix_table
                .get(off / 4)
                .copied()
                .filter(|_| off % 4 == 0)
                .unwrap_or(0);
        }
        if bar != regs::BAR_REGS {
            return 0;
        }
        self.st.borrow_mut().reg_read(&self.cfg, off)
    }

    fn pci_config_read32(&self, off: u16) -> u32 {
        let st = self.st.borrow();
        let msix = self.cfg.msix_table_size > 0;
        match off {
            0x00 => u32::from(regs::PCI_VENDOR_AMAZON) | 0xec20 << 16,
            // Command, and status with the capabilities list bit.
            0x04 => st.pci_command | 1 << 20,
            0x34 => 0x40,
            // Power management capability, then MSI-X when present.
            0x40 => 0x01 | if msix { u32::from(MSIX_CAP) << 8 } else { 0 },
            o if msix && o == MSIX_CAP => {
                0x11 | u32::from(self.cfg.msix_table_size - 1) << 16 | st.msix_control << 16
            }
            // Table: BAR1, offset 0. PBA: BAR1.
            o if msix && o == MSIX_CAP + 4 => u32::from(MSIX_BAR),
            o if msix && o == MSIX_CAP + 8 => MSIX_PBA_OFFSET as u32 | u32::from(MSIX_BAR),
            _ => 0,
        }
    }

    fn pci_config_write32(&self, off: u16, v: u32) {
        let mut st = self.st.borrow_mut();
        if off == 0x04 {
            // Status bits are write-one-to-clear; only the command half is stored.
            st.pci_command = v & 0xffff;
        } else if self.cfg.msix_table_size > 0 && off == MSIX_CAP {
            // Only Enable and Function Mask are writable in message control.
            st.msix_control = (v >> 16) & (MSIX_ENABLE | MSIX_FUNCTION_MASK);
        }
    }

    fn bar_size(&self, bar: u8) -> u64 {
        match bar {
            MSIX_BAR if self.cfg.msix_table_size > 0 => MSIX_BAR_SIZE,
            regs::BAR_REGS => 0x4000,
            _ => 0,
        }
    }

    fn mmio_write32(&self, bar: u8, off: usize, v: u32) {
        if bar == regs::BAR_LLQ {
            let mut st = self.st.borrow_mut();
            if st.llq_mem.len() < off + 4 {
                st.llq_mem.resize(off + 4, 0);
            }
            st.llq_mem[off..off + 4].copy_from_slice(&v.to_le_bytes());
            return;
        }
        if bar == MSIX_BAR && self.cfg.msix_table_size > 0 {
            let mut st = self.st.borrow_mut();
            if off % 4 == 0 && off / 4 < st.msix_table.len() {
                st.msix_table[off / 4] = v;
            }
            return;
        }
        if bar != regs::BAR_REGS {
            return;
        }
        self.st.borrow_mut().reg_write(&self.cfg, off, v);
    }

    fn dma_alloc(&self, len: usize, align: usize) -> DmaBuf {
        let layout = Layout::from_size_align(len.max(1), align.max(1)).expect("valid DMA layout");
        // SAFETY: the layout has non-zero size.
        let p = unsafe { alloc_zeroed(layout) };
        assert!(!p.is_null(), "mock DMA allocation failed");
        let addr = p.expose_provenance();
        self.st.borrow_mut().allocs.push((addr, layout));
        DmaBuf {
            virt: p,
            phys: addr as u64,
            len,
        }
    }

    fn now(&self) -> Instant {
        let mut st = self.st.borrow_mut();
        st.now_ns += 1_000;
        Instant::from_nanos(st.now_ns)
    }

    fn sleep(&self, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let mut st = self.st.borrow_mut();
        st.now_ns = st.now_ns.saturating_add(ns);
    }

    fn barrier_write(&self) {
        self.st.borrow_mut().barriers += 1;
    }

    fn log(&self, args: core::fmt::Arguments<'_>) {
        self.st
            .borrow_mut()
            .log_lines
            .push(alloc::format!("{args}"));
    }
}

impl DeviceState {
    // ---- DMA access --------------------------------------------------------------------

    fn region(&self, phys: u64, len: usize) -> *mut u8 {
        let a = usize::try_from(phys).expect("phys fits usize");
        let ok = self
            .allocs
            .iter()
            .any(|(base, l)| a >= *base && a + len <= *base + l.size());
        assert!(ok, "device DMA outside allocated memory: {phys:#x}+{len}");
        core::ptr::with_exposed_provenance_mut(a)
    }

    fn read_dma(&self, phys: u64, out: &mut [u8]) {
        let p = self.region(phys, out.len());
        // SAFETY: `region` checked that `[phys, phys+len)` lies inside a live allocation.
        unsafe { core::ptr::copy_nonoverlapping(p, out.as_mut_ptr(), out.len()) };
    }

    fn write_dma(&self, phys: u64, data: &[u8]) {
        let p = self.region(phys, data.len());
        // SAFETY: `region` checked that `[phys, phys+len)` lies inside a live allocation.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len()) };
    }

    // ---- Registers ---------------------------------------------------------------------

    fn reset_in_progress(&self) -> bool {
        if self.dev_ctl & regs::DEV_CTL_DEV_RESET_MASK != 0 {
            return true;
        }
        match self.reset_done_at {
            Some(t) => self.stop_at == Some(InitStep::Reset) || self.now_ns < t,
            None => false,
        }
    }

    fn reg_read(&mut self, cfg: &MockConfig, off: usize) -> u32 {
        if self.stop_at == Some(InitStep::Probe) {
            return u32::MAX;
        }
        match off {
            // Device version 0.10, as Nitro ENA functions report.
            regs::VERSION_OFF => 10,
            regs::CONTROLLER_VERSION_OFF => {
                (1 << regs::CONTROLLER_VERSION_MAJOR_SHIFT)
                    | (0x42 << regs::CONTROLLER_VERSION_IMPL_ID_SHIFT)
            }
            regs::CAPS_OFF => regs::Caps {
                reset_timeout_100ms: cfg.reset_timeout_100ms,
                dma_addr_width: 48,
                admin_cmd_timeout_100ms: cfg.admin_cmd_timeout_100ms,
                contiguous_queue_required: false,
            }
            .encode(),
            regs::AQ_BASE_LO_OFF => self.aq_base as u32,
            regs::AQ_BASE_HI_OFF => (self.aq_base >> 32) as u32,
            regs::AQ_CAPS_OFF => self.aq_caps,
            regs::ACQ_BASE_LO_OFF => self.acq_base as u32,
            regs::ACQ_BASE_HI_OFF => (self.acq_base >> 32) as u32,
            regs::ACQ_CAPS_OFF => self.acq_caps,
            regs::AENQ_CAPS_OFF => self.aenq_caps,
            regs::AENQ_BASE_LO_OFF => self.aenq_base as u32,
            regs::AENQ_BASE_HI_OFF => (self.aenq_base >> 32) as u32,
            regs::INTR_MASK_OFF => self.intr_mask,
            regs::DEV_CTL_OFF => self.dev_ctl,
            regs::DEV_STS_OFF => self.dev_sts(),
            _ => 0,
        }
    }

    fn dev_sts(&mut self) -> u32 {
        let in_progress = self.reset_in_progress();
        let mut sts = 0;
        if in_progress {
            sts |= regs::DEV_STS_RESET_IN_PROGRESS_MASK;
        } else {
            if self.reset_completed {
                sts |= regs::DEV_STS_RESET_FINISHED_MASK;
            }
            let hold_ready = self.stop_at == Some(InitStep::AdminQueue) && self.reset_completed;
            if !hold_ready {
                sts |= regs::DEV_STS_READY_MASK;
            }
        }
        sts
    }

    fn reg_write(&mut self, cfg: &MockConfig, off: usize, v: u32) {
        match off {
            regs::AQ_BASE_LO_OFF => self.aq_base = (self.aq_base & !0xffff_ffff) | u64::from(v),
            regs::AQ_BASE_HI_OFF => {
                self.aq_base = (self.aq_base & 0xffff_ffff) | u64::from(v) << 32;
            }
            regs::AQ_CAPS_OFF => self.aq_caps = v,
            regs::ACQ_BASE_LO_OFF => self.acq_base = (self.acq_base & !0xffff_ffff) | u64::from(v),
            regs::ACQ_BASE_HI_OFF => {
                self.acq_base = (self.acq_base & 0xffff_ffff) | u64::from(v) << 32;
            }
            regs::ACQ_CAPS_OFF => self.acq_caps = v,
            regs::AENQ_CAPS_OFF => self.aenq_caps = v,
            regs::AENQ_BASE_LO_OFF => {
                self.aenq_base = (self.aenq_base & !0xffff_ffff) | u64::from(v);
            }
            regs::AENQ_BASE_HI_OFF => {
                self.aenq_base = (self.aenq_base & 0xffff_ffff) | u64::from(v) << 32;
            }
            regs::INTR_MASK_OFF => {
                self.intr_mask = v;
                self.reg_writes.push((off, v, self.create_cq_cmds.len()));
            }
            regs::AENQ_HEAD_DB_OFF => self.reg_writes.push((off, v, self.create_cq_cmds.len())),
            regs::MMIO_RESP_LO_OFF => {
                self.mmio_resp = (self.mmio_resp & !0xffff_ffff) | u64::from(v);
            }
            regs::MMIO_RESP_HI_OFF => {
                self.mmio_resp = (self.mmio_resp & 0xffff_ffff) | u64::from(v) << 32;
            }
            regs::MMIO_REG_READ_OFF => self.readless_read(cfg, v),
            regs::DEV_CTL_OFF => self.write_dev_ctl(cfg, v),
            regs::AQ_DB_OFF => {
                if self.stop_at != Some(InitStep::Probe) {
                    self.process_admin(cfg, v as u16);
                }
            }
            o if (SQ_DB_BASE..CQ_REG_BASE).contains(&o) => {
                let idx = (o - SQ_DB_BASE) / DB_STRIDE;
                if (o - SQ_DB_BASE) % DB_STRIDE == 0 {
                    self.sq_doorbell(cfg, idx, v as u16);
                }
            }
            o if o >= CQ_REG_BASE && (o - CQ_REG_BASE) % DB_STRIDE == 4 => {
                let idx = (o - CQ_REG_BASE) / DB_STRIDE;
                if let Some(Some(cq)) = self.cqs.get_mut(idx) {
                    self.unmask_writes.push((idx, v));
                    if v & io::INTR_UNMASK != 0 {
                        cq.armed = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn write_dev_ctl(&mut self, cfg: &MockConfig, v: u32) {
        let was_reset = self.dev_ctl & regs::DEV_CTL_DEV_RESET_MASK != 0;
        self.dev_ctl = v;
        if v & regs::DEV_CTL_DEV_RESET_MASK != 0 {
            if !was_reset {
                self.device_reset();
            }
        } else if was_reset {
            let delay = u64::try_from(cfg.reset_delay.as_nanos()).unwrap_or(u64::MAX);
            self.reset_done_at = Some(self.now_ns.saturating_add(delay));
            self.reset_completed = true;
        }
    }

    fn device_reset(&mut self) {
        self.aq_base = 0;
        self.aq_caps = 0;
        self.acq_base = 0;
        self.acq_caps = 0;
        self.aenq_caps = 0;
        self.aenq_base = 0;
        self.aq_head = 0;
        self.acq_count = 0;
        self.cqs.clear();
        self.sqs.clear();
        self.pending_tx.clear();
        self.host_attr = None;
        self.host_features = 0;
        self.host_os_type = 0;
        self.host_info = None;
        self.handshake = HandshakeFaults::default();
        self.mtu_set = None;
        self.aenq_enabled = None;
        self.llq_enabled = None;
        self.rss_func = None;
        self.rss_input = None;
        self.rss_table = None;
        self.reset_completed = false;
        self.reset_done_at = None;
    }

    /// Readless MMIO read: write `{req_id, reg_off, value}` to the response buffer.
    fn readless_read(&mut self, cfg: &MockConfig, req: u32) {
        if self.stop_at == Some(InitStep::Probe) || self.mmio_resp == 0 {
            return;
        }
        let reg_off = (req & regs::MMIO_REG_READ_REG_OFF_MASK) >> regs::MMIO_REG_READ_REG_OFF_SHIFT;
        let val = self.reg_read(cfg, reg_off as usize);
        let resp = MmioReadLessResp {
            req_id: (req & regs::MMIO_REG_READ_REQ_ID_MASK) as u16,
            reg_off: reg_off as u16,
            reg_val: val,
        };
        let mut b = [0u8; MmioReadLessResp::SIZE];
        resp.write_to(&mut b);
        self.write_dma(self.mmio_resp, &b);
    }

    // ---- Admin queue -------------------------------------------------------------------

    fn process_admin(&mut self, cfg: &MockConfig, tail: u16) {
        let depth = (self.aq_caps & regs::QUEUE_CAPS_DEPTH_MASK) as u16;
        let entry_size = ((self.aq_caps & regs::QUEUE_CAPS_ENTRY_SIZE_MASK)
            >> regs::QUEUE_CAPS_ENTRY_SIZE_SHIFT) as usize;
        if !is_pow2(depth) || entry_size != admin::AQ_ENTRY_SIZE || self.aq_base == 0 {
            return;
        }
        while self.aq_head != tail {
            let idx = usize::from(self.aq_head & (depth - 1));
            let mut raw = [0u8; admin::AQ_ENTRY_SIZE];
            self.read_dma(self.aq_base + (idx * admin::AQ_ENTRY_SIZE) as u64, &mut raw);
            self.aq_head = self.aq_head.wrapping_add(1);
            self.dispatch(cfg, &AqEntry(raw));
        }
    }

    fn dispatch(&mut self, cfg: &MockConfig, entry: &AqEntry) {
        let common = entry.common();
        let feat = matches!(common.opcode, opcode::GET_FEATURE | opcode::SET_FEATURE)
            .then(|| entry.parse::<FeatCmdHeader>().feat_common.feature_id);
        if self.stop_at == Some(step_of(common.opcode, feat)) {
            self.admin_log.push(AdminLogEntry {
                opcode: common.opcode,
                feature: feat,
                status: None,
            });
            return;
        }
        let fault = self.faults.iter_mut().find(|f| {
            f.remaining > 0
                && f.opcode == common.opcode
                && (f.feature.is_none() || f.feature == feat)
        });
        let result = if let Some(f) = fault {
            f.remaining -= 1;
            Err(f.status)
        } else {
            self.execute(cfg, entry, common.opcode, feat)
        };
        let (st, body) = match result {
            Ok(body) => (status::SUCCESS, body),
            Err(s) => (s, Vec::new()),
        };
        self.admin_log.push(AdminLogEntry {
            opcode: common.opcode,
            feature: feat,
            status: Some(st),
        });
        self.complete(common.command_id & admin::COMMAND_ID_MASK, st, &body);
    }

    fn complete(&mut self, command_id: u16, st: u8, body: &[u8]) {
        let depth = self.acq_caps & regs::QUEUE_CAPS_DEPTH_MASK;
        if depth == 0 || !depth.is_power_of_two() || self.acq_base == 0 {
            return;
        }
        let idx = self.acq_count & (depth - 1);
        let phase = (self.acq_count / depth) % 2 == 0;
        let common = AcqCommonDesc {
            command: command_id,
            status: st,
            flags: u8::from(phase),
            extended_status: 0,
            sq_head_indx: self.aq_head,
        };
        let mut e = [0u8; admin::ACQ_ENTRY_SIZE];
        let n = body.len().min(e.len() - admin::ACQ_PAYLOAD_OFFSET);
        e[admin::ACQ_PAYLOAD_OFFSET..admin::ACQ_PAYLOAD_OFFSET + n].copy_from_slice(&body[..n]);
        common.write_to(&mut e);
        self.write_dma(
            self.acq_base + u64::from(idx) * admin::ACQ_ENTRY_SIZE as u64,
            &e,
        );
        self.acq_count = self.acq_count.wrapping_add(1);
    }

    fn execute(
        &mut self,
        cfg: &MockConfig,
        entry: &AqEntry,
        op: u8,
        feat: Option<u8>,
    ) -> Result<Vec<u8>, u8> {
        match op {
            opcode::GET_FEATURE => {
                let id = feat.unwrap_or(0);
                if id == feature::DEVICE_ATTRIBUTES && self.host_attr.is_none() {
                    self.handshake.dev_attr_before_host_info = true;
                }
                let version = entry.parse::<FeatCmdHeader>().feat_common.feature_version;
                if id == feature::LLQ && version >= admin::LLQ_FEATURE_VERSION_2 {
                    self.handshake.llq_v2_query = true;
                }
                match id {
                    feature::STATELESS_OFFLOAD_CONFIG => self.handshake.gets_seen |= 1,
                    feature::HW_HINTS => self.handshake.gets_seen |= 2,
                    feature::INTERRUPT_MODERATION => self.handshake.gets_seen |= 4,
                    _ => {}
                }
                if id == feature::RSS_HASH_INPUT && cfg.rss_hash_configurable {
                    self.fill_hash_ctrl(cfg, entry);
                }
                if cfg.c7g_cq_rule.is_none() {
                    return Self::get_feature(cfg, id);
                }
                let legacy_llq =
                    id == feature::LLQ && version == admin::LLQ_FEATURE_VERSION_0_LEGACY;
                self.handshake.llq_legacy_query |= legacy_llq;
                let rss_declared =
                    self.host_features & admin::HOST_INFO_RSS_CONFIGURABLE_FUNCTION_KEY != 0;
                let view = MockConfig {
                    llq_supported: cfg.llq_supported && !self.handshake.dev_attr_before_host_info,
                    rss_hash_configurable: cfg.rss_hash_configurable && rss_declared,
                    advertise_interrupt_moderation: cfg.advertise_interrupt_moderation
                        || self.host_features & admin::HOST_INFO_INTERRUPT_MODERATION != 0,
                    ..cfg.clone()
                };
                let mut resp = Self::get_feature(&view, id)?;
                if legacy_llq {
                    let legacy = LlqDesc {
                        feature_version: admin::LLQ_FEATURE_VERSION_0_LEGACY,
                        entry_size_recommended: 0,
                        dev_llq_max_wide_llq_depth: 0,
                        accel_mode: [0; 2],
                        supported_modes: 0,
                        recommended_modes: 0,
                        ..LlqDesc::read_from(&resp)
                    };
                    legacy.write_to(&mut resp);
                }
                Ok(resp)
            }
            opcode::SET_FEATURE => self.set_feature(cfg, entry, feat.unwrap_or(0)),
            opcode::CREATE_CQ => self.create_cq(cfg, &entry.parse::<CreateCqCmd>()),
            opcode::CREATE_SQ => self.create_sq(cfg, &entry.parse::<CreateSqCmd>()),
            opcode::DESTROY_CQ => {
                let c = entry.parse::<DestroyCqCmd>();
                if self.sqs.iter().flatten().any(|s| s.cq_idx == c.cq_idx) {
                    return Err(status::RESOURCE_BUSY);
                }
                match self.cqs.get_mut(usize::from(c.cq_idx)) {
                    Some(slot @ Some(_)) => {
                        *slot = None;
                        Ok(Vec::new())
                    }
                    _ => Err(status::ILLEGAL_PARAMETER),
                }
            }
            opcode::DESTROY_SQ => {
                let c = entry.parse::<DestroySqCmd>();
                match self.sqs.get_mut(usize::from(c.sq.sq_idx)) {
                    Some(slot @ Some(_)) => {
                        *slot = None;
                        Ok(Vec::new())
                    }
                    _ => Err(status::ILLEGAL_PARAMETER),
                }
            }
            opcode::GET_STATS => Err(status::UNSUPPORTED_OPCODE),
            _ => Err(status::BAD_OPCODE),
        }
    }

    fn supported_features(cfg: &MockConfig) -> u32 {
        let mut m = 0u32;
        for f in [
            feature::DEVICE_ATTRIBUTES,
            feature::MAX_QUEUES_NUM,
            feature::MTU,
            feature::AENQ_CONFIG,
            feature::HOST_ATTR_CONFIG,
            feature::RSS_INDIRECTION_TABLE_CONFIG,
        ] {
            m |= 1 << f;
        }
        if cfg.rss_hash_configurable {
            m |= 1 << feature::RSS_HASH_FUNCTION;
            m |= 1 << feature::RSS_HASH_INPUT;
        }
        if cfg.queue_ext {
            m |= 1 << feature::MAX_QUEUES_EXT;
        }
        if cfg.llq_supported {
            m |= 1 << feature::LLQ;
        }
        if cfg.advertise_interrupt_moderation {
            m |= 1 << feature::INTERRUPT_MODERATION;
        }
        if cfg.probe_needs.is_some() {
            for f in [
                feature::STATELESS_OFFLOAD_CONFIG,
                feature::HW_HINTS,
                feature::INTERRUPT_MODERATION,
            ] {
                m |= 1 << f;
            }
        }
        m
    }

    fn llq_desc(cfg: &MockConfig) -> LlqDesc {
        let mode = if cfg.llq_supported {
            admin::LLQ_MODE_DEVICE_LLQ_BIT
        } else {
            0
        };
        LlqDesc {
            max_llq_num: cfg.max_queue_pairs,
            dev_llq_max_depth: cfg.max_queue_depth,
            header_location_ctrl_supported: admin::LLQ_INLINE_HEADER,
            entry_size_ctrl_supported: admin::LLQ_ENTRY_SIZE_128B | admin::LLQ_ENTRY_SIZE_256B,
            desc_num_before_header_supported: admin::LLQ_NUM_DESCS_BEFORE_HEADER_1
                | admin::LLQ_NUM_DESCS_BEFORE_HEADER_2,
            descriptors_stride_ctrl_supported: admin::LLQ_SINGLE_DESC_PER_ENTRY
                | admin::LLQ_MULTIPLE_DESCS_PER_ENTRY,
            feature_version: admin::LLQ_FEATURE_VERSION_1,
            entry_size_recommended: admin::LLQ_ENTRY_SIZE_256B as u8,
            supported_modes: mode,
            recommended_modes: mode,
            host_llq_max_depth: cfg.max_queue_depth as u16,
            // `ena_admin_accel_mode_get`: supported flags, then the device burst size in bytes.
            accel_mode: [
                u32::from(cfg.llq_accel) | u32::from(cfg.llq_dev_burst_bytes) << 16,
                0,
            ],
            ..LlqDesc::zeroed()
        }
    }

    fn get_feature(cfg: &MockConfig, id: u8) -> Result<Vec<u8>, u8> {
        fn enc<T: Wire>(v: &T) -> Vec<u8> {
            let mut b = vec![0u8; T::SIZE];
            v.write_to(&mut b);
            b
        }
        let q = cfg.max_queue_pairs;
        let d = cfg.max_queue_depth;
        match id {
            feature::DEVICE_ATTRIBUTES => Ok(enc(&DeviceAttr {
                impl_id: 0x42,
                device_version: 0x0002_0000,
                supported_features: Self::supported_features(cfg),
                capabilities: 0,
                phys_addr_width: 48,
                virt_addr_width: 48,
                mac_addr: cfg.mac,
                flow_steering_max_entries: 0,
                max_mtu: cfg.mtu,
            })),
            feature::MAX_QUEUES_NUM => Ok(enc(&QueueFeature {
                max_sq_num: 2 * q,
                max_sq_depth: d,
                max_cq_num: 2 * q,
                max_cq_depth: d,
                max_legacy_llq_num: q,
                max_legacy_llq_depth: d,
                max_header_size: 96,
                max_packet_tx_descs: 16,
                max_packet_rx_descs: 4,
            })),
            feature::MAX_QUEUES_EXT if cfg.queue_ext => Ok(enc(&QueueExtFeature {
                version: 1,
                max_tx_sq_num: q,
                max_tx_cq_num: q,
                max_rx_sq_num: q,
                max_rx_cq_num: q,
                max_tx_sq_depth: d,
                max_tx_cq_depth: d,
                max_rx_sq_depth: d,
                max_rx_cq_depth: d,
                max_tx_header_size: 96,
                max_per_packet_tx_descs: 16,
                max_per_packet_rx_descs: 4,
                ..QueueExtFeature::zeroed()
            })),
            feature::LLQ if cfg.llq_supported => Ok(enc(&Self::llq_desc(cfg))),
            feature::STATELESS_OFFLOAD_CONFIG
            | feature::HW_HINTS
            | feature::INTERRUPT_MODERATION
                if cfg.probe_needs.is_some() =>
            {
                Ok(vec![0u8; 16])
            }
            feature::AENQ_CONFIG => Ok(enc(&AenqFeatureDesc {
                supported_groups: (1 << admin::aenq_group::LINK_CHANGE)
                    | (1 << admin::aenq_group::FATAL_ERROR)
                    | (1 << admin::aenq_group::WARNING)
                    | (1 << admin::aenq_group::NOTIFICATION)
                    | (1 << admin::aenq_group::KEEP_ALIVE),
                enabled_groups: 0,
            })),
            // A function `f` is bit `f`, as in Linux `BIT(rss->hash_func)`.
            feature::RSS_HASH_INPUT if cfg.rss_hash_configurable => Ok(enc(&admin::RssHashInput {
                supported_input_sort: admin::RSS_INPUT_L3_SORT | admin::RSS_INPUT_L4_SORT,
                enabled_input_sort: 0,
            })),
            feature::RSS_HASH_FUNCTION if cfg.rss_hash_configurable => Ok(enc(&RssHashFunction {
                supported_func: (1 << admin::HASH_TOEPLITZ) | (1 << admin::HASH_CRC32),
                selected_func: 1 << admin::HASH_TOEPLITZ,
                init_val: 0,
            })),
            feature::RSS_INDIRECTION_TABLE_CONFIG => Ok(enc(&RssIndTable {
                min_size: cfg.rss_table_log2.0,
                max_size: cfg.rss_table_log2.1,
                size: cfg.rss_table_log2.1,
                flags: 0,
                reserved: 0,
                inline_index: u32::MAX,
                inline_entry: RssIndTableEntry::zeroed(),
            })),
            _ => Err(status::UNSUPPORTED_OPCODE),
        }
    }

    /// `GET_FEATURE(RSS_HASH_INPUT)`: write the supported fields (every L2, L3 and L4 field for
    /// the first eight protocols, or `cfg.rss_input_supported` for all of them) and the current
    /// selection into the control buffer. The default selection hashes every IP protocol on
    /// addresses only, so all flows between two hosts share a queue.
    fn fill_hash_ctrl(&self, cfg: &MockConfig, entry: &AqEntry) {
        use admin::rss_field::{L3_DA, L3_SA};
        use admin::rss_proto::NUM;
        let ctrl = entry.parse::<FeatCmdHeader>().control_buffer;
        if ctrl.address.phys() == 0 || (ctrl.length as usize) < admin::RSS_HASH_CTRL_LEN {
            return;
        }
        let mut default = [0u16; NUM];
        default[..8].fill((L3_SA | L3_DA) & cfg.rss_input_supported);
        let selected = self.rss_input.map_or(default, |(f, _)| f);
        let mut raw = [0u8; admin::RSS_HASH_CTRL_LEN];
        for p in 0..NUM {
            let sup = if p < 8 { cfg.rss_input_supported } else { 0 };
            raw[p * 4..p * 4 + 2].copy_from_slice(&sup.to_le_bytes());
            raw[(NUM + p) * 4..(NUM + p) * 4 + 2].copy_from_slice(&selected[p].to_le_bytes());
        }
        self.write_dma(ctrl.address.phys(), &raw);
    }
    /// Validate `SET_FEATURE(RSS_HASH_INPUT)`: control buffer flagged `CTRL_DATA_INDIRECT` only,
    /// 256 bytes at a non-zero address, and every selected field supported. Returns the selected
    /// fields per protocol and the enabled input sort.
    fn check_hash_input_set(
        &self,
        cfg: &MockConfig,
        entry: &AqEntry,
    ) -> Result<([u16; admin::rss_proto::NUM], u16), u8> {
        use admin::rss_proto::NUM;
        let p = entry.feature_payload::<admin::RssHashInput>();
        let hdr = entry.parse::<FeatCmdHeader>();
        let ctrl = hdr.control_buffer;
        if hdr.aq_common_descriptor.flags & !admin::AQ_FLAG_PHASE
            != admin::AQ_FLAG_CTRL_DATA_INDIRECT
            || ctrl.length as usize != admin::RSS_HASH_CTRL_LEN
            || ctrl.address.phys() == 0
        {
            return Err(status::ILLEGAL_PARAMETER);
        }
        let mut raw = [0u8; admin::RSS_HASH_CTRL_LEN];
        self.read_dma(ctrl.address.phys(), &mut raw);
        let mut fields = [0u16; NUM];
        for (i, f) in fields.iter_mut().enumerate() {
            let at = (NUM + i) * 4;
            *f = u16::from_le_bytes([raw[at], raw[at + 1]]);
            let sup = if i < 8 { cfg.rss_input_supported } else { 0 };
            if *f & !sup != 0 {
                return Err(status::ILLEGAL_PARAMETER);
            }
        }
        Ok((fields, p.enabled_input_sort))
    }
    /// Validate `SET_FEATURE(RSS_HASH_FUNCTION)` against the layout of Linux
    /// `ena_com_set_hash_function` (and FreeBSD, DPDK): control buffer flagged
    /// `CTRL_DATA_INDIRECT` only, 48 bytes at a non-zero address holding `key_parts` 10, `select`
    /// 0, payload with `supported_func` 0 and `selected_func` one supported function bit. Anything
    /// else is status 5, as c7g answers.
    fn check_hash_set(&self, cfg: &MockConfig, entry: &AqEntry) -> Result<RssHashFunction, u8> {
        let f = entry.feature_payload::<RssHashFunction>();
        let hdr = entry.parse::<FeatCmdHeader>();
        let ctrl = hdr.control_buffer;
        let supported = (1 << admin::HASH_TOEPLITZ) | (1 << admin::HASH_CRC32);
        let mut key_parts = [0u8; 4];
        if ctrl.address.phys() != 0 {
            self.read_dma(ctrl.address.phys(), &mut key_parts);
        }
        if cfg.reject_hash_set
            || hdr.aq_common_descriptor.flags & !admin::AQ_FLAG_PHASE
                != admin::AQ_FLAG_CTRL_DATA_INDIRECT
            || hdr.feat_common.flags != 0
            || ctrl.length as usize != admin::RSS_HASH_KEY_LEN
            || ctrl.address.phys() == 0
            || u32::from_le_bytes(key_parts) != admin::RSS_KEY_PARTS as u32
            || f.supported_func != 0
            || !f.selected_func.is_power_of_two()
            || f.selected_func & !supported != 0
        {
            return Err(status::ILLEGAL_PARAMETER);
        }
        Ok(f)
    }
    fn set_feature(&mut self, cfg: &MockConfig, entry: &AqEntry, id: u8) -> Result<Vec<u8>, u8> {
        match id {
            feature::MTU => {
                let m = entry.feature_payload::<MtuDesc>().mtu;
                if m == 0 || m > cfg.mtu {
                    return Err(status::ILLEGAL_PARAMETER);
                }
                self.mtu_set = Some(m);
                if self.cqs.is_empty() {
                    self.handshake.mtu_before_cq = true;
                }
            }
            feature::HOST_ATTR_CONFIG => {
                // Like the Nitro device, reject an `os_type` outside `ena_admin_os_type`.
                let attr: HostAttrDesc = entry.feature_payload();
                let mut os_type = [0u8; 4];
                self.read_dma(attr.os_info_ba.phys(), &mut os_type);
                if !(1..=admin::OS_TYPE_GROUPS_NUM).contains(&u32::from_le_bytes(os_type)) {
                    return Err(status::ILLEGAL_PARAMETER);
                }
                let mut raw = [0u8; HostInfo::SIZE];
                self.read_dma(attr.os_info_ba.phys(), &mut raw);
                let info = HostInfo::read_from(&raw);
                self.host_features = info.driver_supported_features;
                self.host_os_type = info.os_type;
                self.host_info = Some(info);
                self.host_attr = Some(attr);
            }
            feature::AENQ_CONFIG => {
                let a = entry.feature_payload::<AenqFeatureDesc>();
                self.aenq_enabled = Some(a.enabled_groups);
            }
            feature::LLQ if cfg.llq_supported => {
                let want = entry.feature_payload::<LlqDesc>();
                let sup = Self::llq_desc(cfg);
                let one_of = |en: u16, su: u16| en != 0 && en.is_power_of_two() && en & su == en;
                if !one_of(
                    want.header_location_ctrl_enabled,
                    sup.header_location_ctrl_supported,
                ) || !one_of(want.entry_size_ctrl_enabled, sup.entry_size_ctrl_supported)
                    || !one_of(
                        want.descriptors_stride_ctrl_enabled,
                        sup.descriptors_stride_ctrl_supported,
                    )
                    || (want.desc_num_before_header_enabled != 0
                        && !one_of(
                            want.desc_num_before_header_enabled,
                            sup.desc_num_before_header_supported,
                        ))
                {
                    return Err(status::ILLEGAL_PARAMETER);
                }
                // Enabled accel flags must be a subset of the supported ones.
                let enabled = want.accel_mode[0] as u16;
                if enabled & !cfg.llq_accel != 0 || want.accel_mode[1] != 0 {
                    return Err(status::ILLEGAL_PARAMETER);
                }
                self.llq_enabled = Some(want);
            }
            feature::RSS_HASH_FUNCTION if cfg.rss_hash_configurable => {
                let f = self.check_hash_set(cfg, entry)?;
                self.rss_func = Some(f);
            }
            feature::RSS_HASH_INPUT if cfg.rss_hash_configurable => {
                self.rss_input = Some(self.check_hash_input_set(cfg, entry)?);
            }
            feature::RSS_INDIRECTION_TABLE_CONFIG => {
                let t = entry.feature_payload::<RssIndTable>();
                let hdr = entry.parse::<FeatCmdHeader>();
                let ctrl = hdr.control_buffer;
                if hdr.aq_common_descriptor.flags & !admin::AQ_FLAG_PHASE
                    != admin::AQ_FLAG_CTRL_DATA_INDIRECT
                {
                    return Err(status::ILLEGAL_PARAMETER);
                }
                if t.size < cfg.rss_table_log2.0 || t.size > cfg.rss_table_log2.1 || t.size > 15 {
                    return Err(status::ILLEGAL_PARAMETER);
                }
                let n = 1usize << t.size;
                if ctrl.length as usize != n * RssIndTableEntry::SIZE || ctrl.address.phys() == 0 {
                    return Err(status::MALFORMED_REQUEST);
                }
                let mut raw = vec![0u8; ctrl.length as usize];
                self.read_dma(ctrl.address.phys(), &mut raw);
                let table: Vec<u16> = raw
                    .chunks_exact(RssIndTableEntry::SIZE)
                    .map(|c| RssIndTableEntry::read_from(c).cq_idx)
                    .collect();
                if table
                    .iter()
                    .any(|&cq| !self.cqs.get(usize::from(cq)).is_some_and(Option::is_some))
                {
                    return Err(status::ILLEGAL_PARAMETER);
                }
                self.rss_table = Some(table);
            }
            _ => return Err(status::UNSUPPORTED_OPCODE),
        }
        Ok(Vec::new())
    }

    fn create_cq(&mut self, cfg: &MockConfig, c: &CreateCqCmd) -> Result<Vec<u8>, u8> {
        self.create_cq_cmds.push(*c);
        let words = u32::from(c.cq_caps_2 & admin::CQ_CAPS_2_ENTRY_SIZE_WORDS_MASK);
        if !is_pow2(c.cq_depth)
            || u32::from(c.cq_depth) > cfg.max_queue_depth
            || !matches!(words, 2 | 4 | 8)
        {
            return Err(status::ILLEGAL_PARAMETER);
        }
        if c.cq_ba.phys() == 0 {
            return Err(status::MALFORMED_REQUEST);
        }
        let rejected = match cfg.c7g_cq_rule {
            None => false,
            Some(C7gCqRule::ReferenceHandshake) => {
                self.host_attr.is_none()
                    || self.handshake.dev_attr_before_host_info
                    || self.host_os_type != admin::OS_TYPE_LINUX
                    || self.host_features & admin::HOST_INFO_FEATURES_LINUX
                        != admin::HOST_INFO_FEATURES_LINUX
                    || self.handshake.llq_legacy_query
                    || (cfg.rss_hash_configurable && self.rss_func.is_none())
                    || self.handshake.mtu_before_cq
                    || self.msix_control & MSIX_ENABLE == 0
                    || c.cq_caps_1 & admin::CQ_CAPS_1_INTERRUPT_MODE_ENABLED == 0
                    || c.msix_vector >= u32::from(cfg.msix_table_size)
                    || self
                        .llq_enabled
                        .is_some_and(|l| (l.accel_mode[0] as u16) != cfg.llq_accel)
            }
        };
        let unmasked = |v: usize| self.msix_table.get(v * 4 + 3).is_some_and(|c| c & 1 == 0);
        let probe_rejected = cfg.probe_needs.is_some_and(|need| match need {
            ProbeNeed::Unmask => !(unmasked(0) && unmasked(c.msix_vector as usize)),
            ProbeNeed::Depth => c.cq_depth < 512,
            ProbeNeed::LlqV2 => !self.handshake.llq_v2_query,
            ProbeNeed::Gets => self.handshake.gets_seen != 7,
            ProbeNeed::Entry128 => self
                .llq_enabled
                .is_none_or(|l| l.entry_size_ctrl_enabled != admin::LLQ_ENTRY_SIZE_128B),
        });
        if rejected || probe_rejected {
            return Err(status::UNKNOWN_ERROR);
        }
        if self.cqs.iter().flatten().count() as u32 >= 2 * cfg.max_queue_pairs {
            return Err(status::RESOURCE_ALLOCATION_FAILURE);
        }
        let idx = self.cqs.len();
        self.cqs.push(Some(CqState {
            base: c.cq_ba.phys(),
            depth: c.cq_depth,
            entry_bytes: words as usize * 4,
            count: 0,
            vector: c.msix_vector,
            armed: false,
        }));
        let off = (CQ_REG_BASE + idx * DB_STRIDE) as u32;
        let resp = CreateCqResp {
            cq_idx: idx as u16,
            cq_actual_depth: c.cq_depth,
            numa_node_register_offset: off + 8,
            cq_head_db_register_offset: off,
            cq_interrupt_unmask_register_offset: off + 4,
        };
        let mut b = vec![0u8; CreateCqResp::SIZE];
        resp.write_to(&mut b);
        Ok(b)
    }

    fn create_sq(&mut self, cfg: &MockConfig, c: &CreateSqCmd) -> Result<Vec<u8>, u8> {
        let dir = c.sq_identity >> admin::SQ_DIRECTION_SHIFT;
        let placement = c.sq_caps_2 & admin::SQ_CAPS_2_PLACEMENT_MASK;
        let llq = placement == admin::PLACEMENT_POLICY_DEVICE_LLQ;
        if !matches!(dir, admin::SQ_DIRECTION_TX | admin::SQ_DIRECTION_RX)
            || !is_pow2(c.sq_depth)
            || u32::from(c.sq_depth) > cfg.max_queue_depth
            || !matches!(
                placement,
                admin::PLACEMENT_POLICY_HOST
                    | admin::PLACEMENT_POLICY_HOST_LLQ
                    | admin::PLACEMENT_POLICY_DEVICE_LLQ
            )
            || (llq && (!cfg.llq_supported || self.llq_enabled.is_none()))
            || !self
                .cqs
                .get(usize::from(c.cq_idx))
                .is_some_and(Option::is_some)
        {
            return Err(status::ILLEGAL_PARAMETER);
        }
        if !llq && c.sq_ba.phys() == 0 {
            return Err(status::MALFORMED_REQUEST);
        }
        // As seen on a Graviton instance: a tx SQ needs 8-byte CQ entries (the tx completion
        // descriptor size) and fails with UNKNOWN_ERROR otherwise. Rx takes 16 or 32.
        let cq_entry = self.cqs[usize::from(c.cq_idx)]
            .as_ref()
            .map_or(0, |q| q.entry_bytes);
        let entry_ok = if dir == admin::SQ_DIRECTION_TX {
            cq_entry == io::TX_CDESC_SIZE
        } else {
            matches!(cq_entry, 16 | 32)
        };
        if !entry_ok {
            return Err(status::UNKNOWN_ERROR);
        }
        let idx = self.sqs.len();
        self.sqs.push(Some(SqState {
            base: c.sq_ba.phys(),
            depth: c.sq_depth,
            cq_idx: c.cq_idx,
            tx: dir == admin::SQ_DIRECTION_TX,
            head: 0,
            cur: Vec::new(),
            cur_req_id: 0,
            cur_comp_req: false,
            posted: VecDeque::new(),
            llq,
        }));
        let resp = CreateSqResp {
            sq_idx: idx as u16,
            reserved: 0,
            sq_doorbell_offset: (SQ_DB_BASE + idx * DB_STRIDE) as u32,
            llq_descriptors_offset: if llq { (idx * 0x10000) as u32 } else { 0 },
            llq_headers_offset: if llq {
                (idx * 0x10000 + 0x8000) as u32
            } else {
                0
            },
        };
        let mut b = vec![0u8; CreateSqResp::SIZE];
        resp.write_to(&mut b);
        Ok(b)
    }

    // ---- I/O ---------------------------------------------------------------------------

    fn tx_ordinal(&self, sq: usize) -> usize {
        self.sqs[..sq].iter().flatten().filter(|s| s.tx).count()
    }

    fn sq_doorbell(&mut self, cfg: &MockConfig, idx: usize, tail: u16) {
        let burst_bytes = u32::from(cfg.llq_dev_burst_bytes);
        let Some(Some(sq)) = self.sqs.get(idx) else {
            return;
        };
        let (tx, depth, base, llq) = (sq.tx, sq.depth, sq.base, sq.llq);
        let mut entries = 0u32;
        loop {
            let Some(Some(sq)) = self.sqs.get_mut(idx) else {
                return;
            };
            if sq.head == tail {
                break;
            }
            let slot = u64::from(sq.head & (depth - 1));
            sq.head = sq.head.wrapping_add(1);
            let mut raw = [0u8; 16];
            if tx && llq {
                self.llq_entry(idx, slot as usize, entries, burst_bytes);
                entries += 1;
                continue;
            }
            self.read_dma(base + slot * 16, &mut raw);
            if tx {
                self.tx_desc(idx, &TxDesc::read_from(&raw));
            } else {
                let d = RxDesc::read_from(&raw);
                if let Some(Some(sq)) = self.sqs.get_mut(idx) {
                    sq.posted.push_back((d.req_id, d.addr(), d.buffer_len()));
                }
            }
        }
        if tx {
            let ordinal = self.tx_ordinal(idx);
            self.tx_doorbells.push((ordinal, tail, entries));
            self.max_entries_per_doorbell = self.max_entries_per_doorbell.max(entries);
        }
    }

    /// Consume the LLQ entry at `slot`, the `position`-th released by the current doorbell: the
    /// descriptors, then the pushed header after the descriptors-before-header area.
    ///
    /// With `DISABLE_META_CACHING` enabled the first descriptor must be the plain metadata
    /// descriptor (right phase) and the packet descriptor after it must not carry the first
    /// flag. With `LIMIT_TX_BURST` enabled, entries beyond the device's burst size per doorbell
    /// are refused. A refused entry completes with an error and does not reach the wire.
    fn llq_entry(&mut self, idx: usize, slot: usize, position: u32, burst_bytes: u32) {
        let l = self
            .llq_enabled
            .expect("LLQ queue without negotiated layout");
        let entry = match l.entry_size_ctrl_enabled {
            admin::LLQ_ENTRY_SIZE_128B => 128,
            admin::LLQ_ENTRY_SIZE_192B => 192,
            _ => 256,
        };
        let before = usize::from(l.desc_num_before_header_enabled) * 16;
        let base = idx * 0x10000 + slot * entry;
        let expected_phase = self.expected_phase(idx, slot);
        let mem = &mut self.llq_mem;
        if mem.len() < base + entry {
            mem.resize(base + entry, 0);
        }
        let flags = l.accel_mode[0] as u16;
        let meta_required = flags & admin::LLQ_ACCEL_DISABLE_META_CACHING != 0;
        let mut fault = false;
        let first = TxDesc::read_from(&mem[base..base + 16]);
        let mut desc_at = base;
        if first.is_meta() {
            // A metadata descriptor first, then the packet descriptor.
            let m = TxMetaDesc::read_from(&mem[base..base + 16]);
            desc_at += 16;
            if meta_required && !(m.is_plain_meta() && m.phase() == expected_phase && before >= 32)
            {
                self.tx_faults.meta += 1;
                fault = true;
            }
        } else if meta_required {
            self.tx_faults.meta += 1;
            fault = true;
        }
        let d = TxDesc::read_from(&mem[desc_at..desc_at + 16]);
        if meta_required && !fault && d.first() {
            // The metadata descriptor carries the first flag.
            self.tx_faults.meta += 1;
            fault = true;
        }
        if flags & admin::LLQ_ACCEL_LIMIT_TX_BURST != 0
            && burst_bytes != 0
            && (position + 1) * entry as u32 > burst_bytes
        {
            self.tx_faults.burst += 1;
            fault = true;
        }
        let hdr = mem[base + before..base + before + usize::from(d.header_len())].to_vec();
        self.tx_desc_with(idx, &d, &hdr, fault);
    }

    /// Phase the driver must use for the entry at ring position `slot` of SQ `idx`: the lap of
    /// the descriptor being consumed (`head` was already advanced past it).
    fn expected_phase(&self, idx: usize, slot: usize) -> bool {
        let Some(Some(sq)) = self.sqs.get(idx) else {
            return true;
        };
        let consumed = sq.head.wrapping_sub(1);
        debug_assert_eq!(usize::from(consumed & (sq.depth - 1)), slot);
        (consumed / sq.depth) % 2 == 0
    }

    fn tx_desc(&mut self, idx: usize, d: &TxDesc) {
        self.tx_desc_with(idx, d, &[], false);
    }

    fn tx_desc_with(&mut self, idx: usize, d: &TxDesc, header: &[u8], rule_fault: bool) {
        if d.is_meta() {
            return;
        }
        let mut data = header.to_vec();
        let mut body = vec![0u8; usize::from(d.len())];
        if !body.is_empty() {
            self.read_dma(d.addr(), &mut body);
        }
        data.extend_from_slice(&body);
        let Some(Some(sq)) = self.sqs.get_mut(idx) else {
            return;
        };
        // A packet descriptor after a metadata descriptor does not carry the first flag.
        if d.first() || sq.cur.is_empty() {
            sq.cur.clear();
            sq.cur_req_id = d.req_id();
            sq.cur_comp_req = d.comp_req();
        }
        sq.cur.extend_from_slice(&data);
        if !d.last() {
            return;
        }
        let frame = core::mem::take(&mut sq.cur);
        let (req_id, comp_req, head) = (sq.cur_req_id, sq.cur_comp_req, sq.head);
        let failed = rule_fault || self.tx_errors_pending > 0;
        let ordinal = self.tx_ordinal(idx);
        if failed {
            if !rule_fault {
                self.tx_errors_pending -= 1;
            }
        } else {
            self.wire.push((ordinal, frame));
        }
        if comp_req || failed {
            let cd = TxCdesc {
                req_id,
                status: if failed { TX_STATUS_ERROR } else { 0 },
                flags: 0,
                sub_qid: idx as u16,
                sq_head_idx: head,
            };
            if self.auto_tx_completion {
                self.post_tx_cdesc(idx, cd);
            } else {
                self.pending_tx.push_back((idx, cd));
            }
        }
    }

    /// Write a CQ entry, setting the phase for the current lap.
    fn push_cq(&mut self, cq_idx: u16, entry: &[u8]) {
        let Some(Some(cq)) = self.cqs.get_mut(usize::from(cq_idx)) else {
            return;
        };
        let depth = u32::from(cq.depth);
        let slot = u64::from(cq.count & (depth - 1));
        let mut buf = vec![0u8; cq.entry_bytes];
        buf[..entry.len()].copy_from_slice(entry);
        let addr = cq.base + slot * cq.entry_bytes as u64;
        cq.count = cq.count.wrapping_add(1);
        self.write_dma(addr, &buf);
        self.completion_interrupt(cq_idx);
    }
    /// A completion arrived on `cq_idx`: send a message when the CQ is armed and its vector is
    /// open, or set the vector's pending bit when the vector is masked.
    fn completion_interrupt(&mut self, cq_idx: u16) {
        let Some(Some(cq)) = self.cqs.get_mut(usize::from(cq_idx)) else {
            return;
        };
        let v = cq.vector as usize;
        if !cq.armed || self.msix_control & MSIX_ENABLE == 0 || v >= self.msix_table.len() / 4 {
            return;
        }
        let e = &self.msix_table[v * 4..v * 4 + 4];
        if e[3] & 1 != 0 || self.msix_control & MSIX_FUNCTION_MASK != 0 {
            if v < 64 {
                self.msix_pba |= 1 << v;
            }
            return;
        }
        let msg = MsiMessage {
            address: u64::from(e[0]) | u64::from(e[1]) << 32,
            data: e[2],
        };
        cq.armed = false;
        if self.msi_drop > 0 {
            self.msi_drop -= 1;
        } else {
            self.msi_sent.push_back(msg);
        }
    }

    fn cq_phase(&self, cq_idx: u16) -> bool {
        self.cqs
            .get(usize::from(cq_idx))
            .and_then(Option::as_ref)
            .is_some_and(|cq| (cq.count / u32::from(cq.depth)) % 2 == 0)
    }

    fn post_tx_cdesc(&mut self, sq_idx: usize, mut cd: TxCdesc) {
        let Some(Some(sq)) = self.sqs.get(sq_idx) else {
            return;
        };
        let cq = sq.cq_idx;
        if self.cq_phase(cq) {
            cd.flags |= TX_CDESC_PHASE;
        }
        let mut b = [0u8; io::TX_CDESC_SIZE];
        cd.write_to(&mut b);
        self.push_cq(cq, &b);
    }

    fn rx_deliver(&mut self, rx_queue: usize, frame: &[u8], error: bool) -> bool {
        let Some(idx) = self
            .sqs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.as_ref().is_some_and(|s| !s.tx))
            .nth(rx_queue)
            .map(|(i, _)| i)
        else {
            return false;
        };
        let Some(Some(sq)) = self.sqs.get_mut(idx) else {
            return false;
        };
        let Some((req_id, phys, cap)) = sq.posted.pop_front() else {
            return false;
        };
        let cq = sq.cq_idx;
        let n = if error { 0 } else { frame.len().min(cap) };
        if n > 0 {
            self.write_dma(phys, &frame[..n]);
        }
        let mut status_bits = io::RX_CDESC_FIRST | io::RX_CDESC_LAST | io::RX_CDESC_BUFFER;
        if self.cq_phase(cq) {
            status_bits |= io::RX_CDESC_PHASE;
        }
        if error {
            status_bits |= RX_ERROR_STATUS;
        }
        let cd = RxCdescBase {
            status: status_bits,
            length: n as u16,
            req_id,
            hash: 0,
            sub_qid: idx as u16,
            offset: 0,
            reserved: 0,
        };
        let mut b = [0u8; io::RX_CDESC_BASE_SIZE];
        cd.write_to(&mut b);
        self.push_cq(cq, &b);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{AcqEntry, AqCommonDesc, CtrlBuffInfo, FeatCommon, MemAddr};
    use crate::regs::{
        ACQ_BASE_HI_OFF, ACQ_BASE_LO_OFF, ACQ_CAPS_OFF, AQ_BASE_HI_OFF, AQ_BASE_LO_OFF,
        AQ_CAPS_OFF, AQ_DB_OFF, BAR_REGS, DEV_CTL_DEV_RESET_MASK, DEV_CTL_OFF, DEV_STS_OFF,
        DEV_STS_READY_MASK, DEV_STS_RESET_IN_PROGRESS_MASK, queue_caps,
    };

    /// Minimal driver-side admin queue used to exercise the device model.
    struct Admin {
        hal: MockHal,
        aq: DmaBuf,
        acq: DmaBuf,
        tail: u16,
        head: u32,
    }

    const DEPTH: u16 = 8;

    impl Admin {
        fn new(hal: &MockHal) -> Self {
            let aq = hal.dma_alloc(usize::from(DEPTH) * admin::AQ_ENTRY_SIZE, 4096);
            let acq = hal.dma_alloc(usize::from(DEPTH) * admin::ACQ_ENTRY_SIZE, 4096);
            let w = |o, v| hal.mmio_write32(BAR_REGS, o, v);
            w(AQ_BASE_LO_OFF, aq.phys as u32);
            w(AQ_BASE_HI_OFF, (aq.phys >> 32) as u32);
            w(AQ_CAPS_OFF, queue_caps(DEPTH, admin::AQ_ENTRY_SIZE as u16));
            w(ACQ_BASE_LO_OFF, acq.phys as u32);
            w(ACQ_BASE_HI_OFF, (acq.phys >> 32) as u32);
            w(
                ACQ_CAPS_OFF,
                queue_caps(DEPTH, admin::ACQ_ENTRY_SIZE as u16),
            );
            Self {
                hal: hal.clone(),
                aq,
                acq,
                tail: 0,
                head: 0,
            }
        }

        /// Submit and return the completion, if the device posted one.
        fn submit(&mut self, mut e: AqEntry) -> Option<AcqEntry> {
            e.set_phase(true);
            let idx = usize::from(self.tail & (DEPTH - 1));
            // SAFETY: the slot lies inside the AQ allocation of `DEPTH` entries.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    e.0.as_ptr(),
                    self.aq.virt.add(idx * admin::AQ_ENTRY_SIZE),
                    admin::AQ_ENTRY_SIZE,
                );
            }
            self.tail = self.tail.wrapping_add(1);
            self.hal.barrier_write();
            self.hal
                .mmio_write32(BAR_REGS, AQ_DB_OFF, u32::from(self.tail));
            let slot = (self.head & u32::from(DEPTH - 1)) as usize;
            let mut raw = [0u8; admin::ACQ_ENTRY_SIZE];
            // SAFETY: the slot lies inside the ACQ allocation of `DEPTH` entries.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    self.acq.virt.add(slot * admin::ACQ_ENTRY_SIZE),
                    raw.as_mut_ptr(),
                    raw.len(),
                );
            }
            let c = AcqEntry(raw);
            let want_phase = (self.head / u32::from(DEPTH)) % 2 == 0;
            if c.phase() == want_phase {
                self.head += 1;
                Some(c)
            } else {
                None
            }
        }

        fn get_feature(&mut self, id: u8) -> Option<AcqEntry> {
            self.feat(opcode::GET_FEATURE, id, None)
        }

        fn feat(&mut self, op: u8, id: u8, payload: Option<&[u8]>) -> Option<AcqEntry> {
            let hdr = FeatCmdHeader {
                aq_common_descriptor: AqCommonDesc {
                    command_id: self.tail,
                    opcode: op,
                    flags: 0,
                },
                control_buffer: CtrlBuffInfo::zeroed(),
                feat_common: FeatCommon {
                    flags: admin::FEAT_SELECT_CURRENT,
                    feature_id: id,
                    ..FeatCommon::zeroed()
                },
            };
            let mut e = AqEntry::new(&hdr);
            if let Some(p) = payload {
                e.0[admin::FEAT_PAYLOAD_OFFSET..admin::FEAT_PAYLOAD_OFFSET + p.len()]
                    .copy_from_slice(p);
            }
            self.submit(e)
        }
    }

    fn reset(hal: &MockHal) -> bool {
        hal.mmio_write32(BAR_REGS, DEV_CTL_OFF, DEV_CTL_DEV_RESET_MASK);
        assert_ne!(
            hal.mmio_read32(BAR_REGS, DEV_STS_OFF) & DEV_STS_RESET_IN_PROGRESS_MASK,
            0
        );
        hal.mmio_write32(BAR_REGS, DEV_CTL_OFF, 0);
        for _ in 0..10_000 {
            if hal.mmio_read32(BAR_REGS, DEV_STS_OFF) & DEV_STS_RESET_IN_PROGRESS_MASK == 0 {
                return true;
            }
            hal.sleep(Duration::from_millis(1));
        }
        false
    }

    #[test]
    fn reset_completes_and_device_is_ready() {
        let hal = MockHal::new();
        assert!(reset(&hal));
        assert_ne!(
            hal.mmio_read32(BAR_REGS, DEV_STS_OFF) & DEV_STS_READY_MASK,
            0
        );
        let caps = regs::Caps::decode(hal.mmio_read32(BAR_REGS, regs::CAPS_OFF));
        assert_eq!(caps.reset_timeout_100ms, 3);
        assert_eq!(caps.dma_addr_width, 48);
    }

    #[test]
    fn stop_at_reset_never_finishes() {
        let hal = MockHal::new();
        hal.stop_at(Some(InitStep::Reset));
        assert!(!reset(&hal));
    }

    #[test]
    fn stop_at_admin_queue_never_ready() {
        let hal = MockHal::new();
        hal.stop_at(Some(InitStep::AdminQueue));
        assert!(reset(&hal));
        assert_eq!(
            hal.mmio_read32(BAR_REGS, DEV_STS_OFF) & DEV_STS_READY_MASK,
            0
        );
    }

    #[test]
    fn readless_read_answers_unless_probe_stopped() {
        let hal = MockHal::new();
        let buf = hal.dma_alloc(8, 8);
        hal.mmio_write32(BAR_REGS, regs::MMIO_RESP_LO_OFF, buf.phys as u32);
        hal.mmio_write32(BAR_REGS, regs::MMIO_RESP_HI_OFF, (buf.phys >> 32) as u32);
        let req = 7 | ((regs::CAPS_OFF as u32) << regs::MMIO_REG_READ_REG_OFF_SHIFT);
        let read = || {
            hal.mmio_write32(BAR_REGS, regs::MMIO_REG_READ_OFF, req);
            // SAFETY: `buf` is an 8-byte allocation.
            MmioReadLessResp::read_from(unsafe { core::slice::from_raw_parts(buf.virt, 8) })
        };
        let r = read();
        assert_eq!((r.req_id, usize::from(r.reg_off)), (7, regs::CAPS_OFF));
        assert_eq!(r.reg_val, hal.mmio_read32(BAR_REGS, regs::CAPS_OFF));
        hal.stop_at(Some(InitStep::Probe));
        // Response buffer is stale; re-zero and check nothing is written.
        // SAFETY: `buf` is an 8-byte allocation.
        unsafe { core::ptr::write_bytes(buf.virt, 0, 8) };
        assert_eq!(read().req_id, 0);
        assert_eq!(hal.mmio_read32(BAR_REGS, regs::VERSION_OFF), u32::MAX);
    }

    #[test]
    fn admin_get_device_attributes_and_wrap() {
        let hal = MockHal::new();
        assert!(reset(&hal));
        let mut a = Admin::new(&hal);
        // More commands than the ring depth exercises phase flipping on both rings.
        for _ in 0..(DEPTH as usize * 2 + 3) {
            let c = a
                .get_feature(feature::DEVICE_ATTRIBUTES)
                .expect("completion");
            assert_eq!(c.common().status, status::SUCCESS);
            let attr = c.body::<DeviceAttr>();
            assert_eq!(attr.mac_addr, hal.config().mac);
            assert_eq!(attr.max_mtu, 9001);
            assert_eq!(attr.phys_addr_width, 48);
        }
        let q = a
            .get_feature(feature::MAX_QUEUES_EXT)
            .unwrap()
            .body::<QueueExtFeature>();
        assert_eq!((q.max_tx_sq_num, q.max_rx_sq_depth), (8, 1024));
        let llq = a.get_feature(feature::LLQ).unwrap().body::<LlqDesc>();
        assert_eq!(llq.supported_modes, admin::LLQ_MODE_DEVICE_LLQ_BIT);
    }

    #[test]
    fn admin_error_injection_and_unsupported_feature() {
        let hal = MockHal::new();
        assert!(reset(&hal));
        let mut a = Admin::new(&hal);
        hal.inject_admin_error(
            opcode::GET_FEATURE,
            Some(feature::MAX_QUEUES_NUM),
            status::RESOURCE_BUSY,
            1,
        );
        assert_eq!(
            a.get_feature(feature::MAX_QUEUES_NUM)
                .unwrap()
                .common()
                .status,
            status::RESOURCE_BUSY
        );
        assert_eq!(
            a.get_feature(feature::MAX_QUEUES_NUM)
                .unwrap()
                .common()
                .status,
            status::SUCCESS
        );
        assert_eq!(
            a.get_feature(feature::PHC_CONFIG).unwrap().common().status,
            status::UNSUPPORTED_OPCODE
        );
        let log = hal.admin_log();
        assert_eq!(log.len(), 3);
        assert_eq!(log[0].status, Some(status::RESOURCE_BUSY));
    }

    #[test]
    fn stop_at_step_leaves_only_that_steps_commands_unanswered() {
        let hal = MockHal::new();
        assert!(reset(&hal));
        let mut a = Admin::new(&hal);
        hal.stop_at(Some(InitStep::Llq));
        assert!(a.get_feature(feature::DEVICE_ATTRIBUTES).is_some());
        assert!(a.get_feature(feature::LLQ).is_none());
        assert_eq!(hal.admin_log().last().unwrap().status, None);
    }

    #[test]
    fn host_attr_and_mtu_are_recorded() {
        let hal = MockHal::new();
        assert!(reset(&hal));
        let mut a = Admin::new(&hal);
        let mut p = [0u8; 4];
        MtuDesc { mtu: 1500 }.write_to(&mut p);
        assert_eq!(
            a.feat(opcode::SET_FEATURE, feature::MTU, Some(&p))
                .unwrap()
                .common()
                .status,
            0
        );
        assert_eq!(hal.mtu_set(), Some(1500));
        MtuDesc { mtu: 100_000 }.write_to(&mut p);
        let c = a.feat(opcode::SET_FEATURE, feature::MTU, Some(&p)).unwrap();
        assert_eq!(c.common().status, status::ILLEGAL_PARAMETER);
        assert_eq!(hal.mtu_set(), Some(1500));
    }

    /// Create one CQ + SQ of the given direction through the admin queue.
    fn create_pair(
        a: &mut Admin,
        hal: &MockHal,
        dir: u8,
        depth: u16,
    ) -> (DmaBuf, DmaBuf, u16, CreateSqResp) {
        let cq = hal.dma_alloc(usize::from(depth) * 16, 4096);
        let sq = hal.dma_alloc(usize::from(depth) * 16, 4096);
        let cmd = CreateCqCmd {
            aq_common_descriptor: AqCommonDesc {
                command_id: 1,
                opcode: opcode::CREATE_CQ,
                flags: 0,
            },
            // Entry size in words follows the completion descriptor: 2 for tx, 4 for rx.
            cq_caps_2: if dir == admin::SQ_DIRECTION_TX { 2 } else { 4 },
            cq_depth: depth,
            cq_ba: MemAddr::new(cq.phys),
            ..CreateCqCmd::zeroed()
        };
        let c = a.submit(AqEntry::new(&cmd)).unwrap();
        assert_eq!(c.common().status, 0);
        let cq_idx = c.body::<CreateCqResp>().cq_idx;
        let cmd = CreateSqCmd {
            aq_common_descriptor: AqCommonDesc {
                command_id: 2,
                opcode: opcode::CREATE_SQ,
                flags: 0,
            },
            sq_identity: dir << admin::SQ_DIRECTION_SHIFT,
            sq_caps_2: admin::PLACEMENT_POLICY_HOST,
            sq_caps_3: admin::SQ_CAPS_3_IS_PHYSICALLY_CONTIGUOUS,
            cq_idx,
            sq_depth: depth,
            sq_ba: MemAddr::new(sq.phys),
            ..CreateSqCmd::zeroed()
        };
        let c = a.submit(AqEntry::new(&cmd)).unwrap();
        assert_eq!(c.common().status, 0);
        (cq, sq, cq_idx, c.body::<CreateSqResp>())
    }

    fn put<T: Wire>(buf: DmaBuf, idx: usize, v: &T) {
        // SAFETY: callers keep `idx` within the allocation.
        let s = unsafe { core::slice::from_raw_parts_mut(buf.virt.add(idx * T::SIZE), T::SIZE) };
        v.write_to(s);
    }

    fn get<T: Wire>(buf: DmaBuf, idx: usize) -> T {
        // SAFETY: callers keep `idx` within the allocation.
        T::read_from(unsafe { core::slice::from_raw_parts(buf.virt.add(idx * T::SIZE), T::SIZE) })
    }

    #[test]
    fn tx_path_with_error_completion() {
        let hal = MockHal::new();
        assert!(reset(&hal));
        let mut a = Admin::new(&hal);
        let (cq, sq, _, sqr) = create_pair(&mut a, &hal, admin::SQ_DIRECTION_TX, 8);
        let data = hal.dma_alloc(64, 64);
        // SAFETY: `data` is 64 bytes.
        unsafe { core::ptr::copy_nonoverlapping(b"hello frame".as_ptr(), data.virt, 11) };
        hal.inject_tx_error(1);
        for i in 0..2u16 {
            put(
                sq,
                usize::from(i),
                &TxDesc::new(100 + i, 11, data.phys, 0, true, true, true, true),
            );
            hal.mmio_write32(BAR_REGS, sqr.sq_doorbell_offset as usize, u32::from(i + 1));
        }
        // Tx CQ entries are 8 bytes, the size of the tx completion descriptor.
        let c0: TxCdesc = get(cq, 0);
        let c1: TxCdesc = get(cq, 1);
        assert_eq!(
            (c0.req_id, c0.status, c0.flags & TX_CDESC_PHASE),
            (100, TX_STATUS_ERROR, 1)
        );
        assert_eq!((c1.req_id, c1.status, c1.sq_head_idx), (101, 0, 2));
        assert_eq!(hal.take_wire_frames(), vec![(0, b"hello frame".to_vec())]);
    }

    #[test]
    fn rx_path_delivers_and_flags_errors() {
        let hal = MockHal::new();
        assert!(reset(&hal));
        let mut a = Admin::new(&hal);
        let (cq, sq, _, sqr) = create_pair(&mut a, &hal, admin::SQ_DIRECTION_RX, 8);
        let bufs = hal.dma_alloc(4096, 64);
        for i in 0..3u16 {
            put(
                sq,
                usize::from(i),
                &RxDesc::new(i, 2048, bufs.phys + u64::from(i) * 1024, true),
            );
        }
        hal.mmio_write32(BAR_REGS, sqr.sq_doorbell_offset as usize, 3);
        assert!(hal.inject_rx_frame(0, b"abc", false));
        assert!(hal.inject_rx_frame(0, b"zzz", true));
        let c0: RxCdescBase = get(cq, 0);
        assert!(c0.phase() && c0.first() && c0.last());
        assert_eq!((c0.req_id, c0.length), (0, 3));
        // SAFETY: `bufs` is 4096 bytes.
        assert_eq!(unsafe { core::slice::from_raw_parts(bufs.virt, 3) }, b"abc");
        let c1: RxCdescBase = get(cq, 1);
        assert_eq!((c1.req_id, c1.length), (1, 0));
        assert_eq!(c1.status & RX_ERROR_STATUS, RX_ERROR_STATUS);
        assert!(hal.inject_rx_frame(0, b"x", false));
        assert!(!hal.inject_rx_frame(0, b"y", false), "no buffer left");
    }

    #[test]
    fn armed_cq_sends_one_message_then_masks_or_sets_pba() {
        let hal = MockHal::new();
        let mut a = Admin::new(&hal);
        let (cq, _sq, cq_idx, _) = create_pair(&mut a, &hal, admin::SQ_DIRECTION_RX, 8);
        let _ = cq;
        let unmask = CQ_REG_BASE + usize::from(cq_idx) * DB_STRIDE + 4;
        // Vector 0 (the CQ's vector here): address 0x1000, data 7, unmasked, MSI-X enabled.
        hal.pci_config_write32(MSIX_CAP, MSIX_ENABLE << 16);
        for (i, v) in [0x1000, 0, 7, 0].into_iter().enumerate() {
            hal.mmio_write32(MSIX_BAR, i * 4, v);
        }
        let mut st = hal.st.borrow_mut();
        st.push_cq(cq_idx, &[0; 4]);
        assert!(st.msi_sent.is_empty(), "not armed yet");
        drop(st);
        hal.mmio_write32(BAR_REGS, unmask, io::intr_control(0, 0, true, true));
        hal.st.borrow_mut().push_cq(cq_idx, &[0; 4]);
        assert_eq!(
            hal.take_msi(),
            [MsiMessage {
                address: 0x1000,
                data: 7
            }]
        );
        hal.st.borrow_mut().push_cq(cq_idx, &[0; 4]);
        assert!(hal.take_msi().is_empty(), "disarmed after the message");
        // Lost message: the CQ disarms with nothing recorded.
        hal.mmio_write32(BAR_REGS, unmask, io::INTR_UNMASK);
        hal.drop_next_msi(1);
        hal.st.borrow_mut().push_cq(cq_idx, &[0; 4]);
        assert!(hal.take_msi().is_empty());
        // Masked vector: pending bit instead of a message.
        hal.mmio_write32(MSIX_BAR, 12, 1);
        hal.mmio_write32(BAR_REGS, unmask, io::INTR_UNMASK);
        hal.st.borrow_mut().push_cq(cq_idx, &[0; 4]);
        assert!(hal.take_msi().is_empty());
        assert_eq!(hal.mmio_read32(MSIX_BAR, MSIX_PBA_OFFSET), 1);
        assert_eq!(hal.unmask_writes().len(), 3);
    }
    #[test]
    fn clock_is_virtual_and_monotonic() {
        let hal = MockHal::new();
        let t0 = hal.now();
        hal.sleep(Duration::from_millis(5));
        let t1 = hal.now();
        assert!(t1.saturating_duration_since(t0) >= Duration::from_millis(5));
    }
}
