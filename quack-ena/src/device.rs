//! Device probe and initialization (Requirements 4.1 to 4.7 and 5.8).
//!
//! [`EnaDevice::probe`] runs the [`InitStep`] sequence. Every wait is bounded by a timeout taken
//! from the device `CAPS` register (with a default when the device advertises none), and a wait
//! that expires returns `EnaError::Timeout { step }` naming the step that was in progress.
//!
//! Admin commands are issued one at a time: the driver submits a command, then polls the
//! completion queue for its phase bit. The in-flight table therefore has a bound of one entry,
//! which also bounds the admin ring occupancy.
//!
//! LLQ placement is negotiated in the `Llq` step. If the PCI function has no BAR2, the feature
//! is missing, the device offers no usable layout, or the device rejects the layout, the driver
//! falls back to host-memory submission queues and initialization continues.

use alloc::vec::Vec;
use core::time::Duration;

use crate::admin::{
    self, AcqEntry, AenqFeatureDesc, AqCommonDesc, AqEntry, CreateCqCmd, CreateCqResp, CreateSqCmd,
    CreateSqResp, CtrlBuffInfo, DeviceAttr, FeatCmdHeader, FeatCommon, HostAttrDesc, HostInfo,
    LlqDesc, MemAddr, MtuDesc, QueueExtFeature, QueueFeature, RssHashFunction, RssIndTable,
    RssIndTableEntry, feature, opcode,
};
use crate::diag::{DevSts, Mac, ena_log, feature_name, opcode_name, status_name};
use crate::hal::{DmaBuf, Hal};
use crate::io::{RX_CDESC_BASE_SIZE, RX_DESC_SIZE, TX_CDESC_SIZE, TX_DESC_SIZE};
use crate::queue::{EnaCounters, QueueIo, QueuePair};
use crate::regs::{self, BAR_REGS, Caps, ResetReason};
use crate::wire::Wire;
use crate::{EnaError, InitStep};

/// Admin submission and completion ring depth, in entries.
const ADMIN_DEPTH: u16 = 32;
/// Asynchronous event queue depth, in entries.
const AENQ_DEPTH: u16 = 16;
/// Polling interval while waiting on the device.
const POLL_INTERVAL: Duration = Duration::from_micros(100);
/// Timeout for the readless MMIO read used by `Probe`.
const MMIO_READ_TIMEOUT: Duration = Duration::from_millis(100);
/// Used when `CAPS` advertises no reset timeout.
const DEFAULT_RESET_TIMEOUT: Duration = Duration::from_secs(3);
/// Used when `CAPS` advertises no admin command timeout.
const DEFAULT_ADMIN_TIMEOUT: Duration = Duration::from_secs(3);
/// Granularity of the timeouts advertised in `CAPS`.
const CAPS_TIMEOUT_UNIT: Duration = Duration::from_millis(100);
/// Size of the host information page.
const HOST_INFO_PAGE: usize = 4096;
/// Completion queue entry size in 32-bit words for an SQ `direction`: the size of that
/// direction's completion descriptor, as `ena_com_create_io_cq` in Linux and DPDK computes it
/// (2 for tx, 4 for rx). The admin header comment lists only 4 and 8. On a Graviton instance,
/// a tx SQ bound to a 4-word CQ was rejected with status 6.
const fn cq_entry_words(direction: u8) -> u8 {
    if direction == admin::SQ_DIRECTION_TX {
        (TX_CDESC_SIZE / 4) as u8
    } else {
        (RX_CDESC_BASE_SIZE / 4) as u8
    }
}
/// `msix_vector` for a CQ with no interrupt vector (DPDK passes -1 for polled queues).
const NO_MSIX_VECTOR: u32 = u32::MAX;
/// Largest number of queue pairs the driver will create.
pub const MAX_QUEUE_PAIRS: usize = 32;

/// Identity of the PCI function handed over by the kernel's PCI enumeration. Bus mastering and
/// memory space are enabled and BAR0 (and BAR2 when present) are mapped behind the [`Hal`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PciFunction {
    pub vendor_id: u16,
    pub device_id: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    /// BAR2 (LLQ device memory) is mapped write-combining.
    pub has_llq_bar: bool,
}

impl PciFunction {
    /// True if the vendor and device IDs identify an ENA function (Requirement 4.1).
    #[must_use]
    pub fn is_ena(self) -> bool {
        regs::is_ena_device(self.vendor_id, self.device_id)
    }

    fn bdf(self) -> u16 {
        u16::from(self.bus) << 8
            | u16::from(self.device & 0x1f) << 3
            | u16::from(self.function & 0x7)
    }
}

/// Driver choices that are not dictated by the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnaConfig {
    /// Requested tx/rx queue pairs, clamped to `1..=min(device limit, MAX_QUEUE_PAIRS)`.
    pub queue_pairs: usize,
    /// Requested ring depth in entries, rounded down to a power of two and clamped to the
    /// device limit.
    pub queue_depth: u16,
    /// Largest MTU to use (excludes L2 header). The device maximum caps it.
    pub mtu: u16,
    /// Try LLQ placement before host-memory submission queues.
    pub prefer_llq: bool,
}

impl Default for EnaConfig {
    fn default() -> Self {
        Self {
            queue_pairs: 4,
            queue_depth: 256,
            mtu: 9001,
            prefer_llq: true,
        }
    }
}

/// Where a submission queue lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Ring in host memory.
    Host,
    /// Low-latency queue in BAR2 device memory.
    DeviceLlq,
}

/// Negotiated LLQ layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlqSettings {
    /// LLQ entry size in bytes (128, 192 or 256).
    pub entry_size: u16,
    /// Descriptors placed before the packet header in an entry.
    pub descs_before_header: u8,
    /// More than one descriptor may share an entry.
    pub multiple_descs_per_entry: bool,
    /// Maximum LLQ queues.
    pub max_queues: u32,
    /// Maximum LLQ depth in entries.
    pub max_depth: u32,
}

/// Device attributes read during `Features` (Requirement 4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceAttributes {
    pub mac: [u8; 6],
    /// MTU the driver uses (excludes L2 header).
    pub mtu: u16,
    /// Maximum MTU the device supports.
    pub max_mtu: u32,
    /// Bitmap of supported feature IDs.
    pub supported_features: u32,
    pub phys_addr_width: u32,
}

/// Queue limits read during `Features` (Requirement 4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    /// Tx/rx pairs the device can provide.
    pub max_pairs: u32,
    pub max_tx_depth: u32,
    pub max_rx_depth: u32,
}

/// One submission queue and its completion queue.
#[derive(Debug, Clone, Copy)]
pub struct RingInfo {
    pub sq_idx: u16,
    pub cq_idx: u16,
    /// Entries in both the SQ and the CQ.
    pub depth: u16,
    pub placement: Placement,
    /// Host SQ ring; `None` for LLQ placement.
    pub sq_ring: Option<DmaBuf>,
    pub cq_ring: DmaBuf,
    /// Bytes per CQ entry.
    pub cq_entry_bytes: usize,
    /// SQ tail doorbell, BAR0 offset.
    pub sq_doorbell: usize,
    /// CQ head doorbell, BAR0 offset.
    pub cq_head_doorbell: usize,
    /// CQ interrupt unmask register, BAR0 offset.
    pub cq_unmask: usize,
    /// LLQ descriptor ring offset in BAR2 (LLQ only).
    pub llq_descriptors_offset: u32,
    /// LLQ header memory offset in BAR2 (LLQ only).
    pub llq_headers_offset: u32,
}

/// The tx and rx queues of one core.
#[derive(Debug, Clone, Copy)]
pub struct QueuePairInfo {
    pub tx: RingInfo,
    pub rx: RingInfo,
}

/// RSS configuration applied in the `Rss` step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RssInfo {
    /// `HASH_TOEPLITZ` or `HASH_CRC32`, or `None` when the device does not let the driver
    /// choose and keeps its default hash.
    pub hash_function: Option<u32>,
    /// Indirection table: rx SQ index per entry.
    pub table: Vec<u16>,
}

// ---- Admin queue -----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdError {
    Timeout,
    Status(u8),
}

impl CmdError {
    fn at(self, step: InitStep) -> EnaError {
        match self {
            CmdError::Timeout => EnaError::Timeout { step },
            CmdError::Status(s) => EnaError::DeviceError {
                step,
                status: u32::from(s),
            },
        }
    }
}

/// Call `done` every [`POLL_INTERVAL`] until it returns true or `timeout` expires. `done` runs
/// at least once. Returns whether it succeeded.
fn poll_until<H: Hal>(hal: &H, timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = hal.now().saturating_add(timeout);
    loop {
        if done() {
            return true;
        }
        if hal.now() >= deadline {
            return false;
        }
        hal.sleep(POLL_INTERVAL);
    }
}

/// Poll BAR0 register `off` until `done(value)` holds. Returns the satisfying value, or on
/// timeout the last value read so the caller can report it.
fn poll_reg<H: Hal>(
    hal: &H,
    timeout: Duration,
    off: usize,
    done: impl Fn(u32) -> bool,
) -> Result<u32, u32> {
    let mut last = 0;
    if poll_until(hal, timeout, || {
        last = hal.mmio_read32(BAR_REGS, off);
        done(last)
    }) {
        Ok(last)
    } else {
        Err(last)
    }
}

/// Milliseconds elapsed since `start`, for log lines.
fn ms_since<H: Hal>(hal: &H, start: crate::hal::Instant) -> u128 {
    hal.now().saturating_duration_since(start).as_millis()
}

fn dma_write<T: Wire>(buf: &DmaBuf, v: &T) {
    assert!(buf.len >= T::SIZE, "DMA buffer too small");
    // SAFETY: `buf` is a live allocation of `buf.len` bytes owned by the driver, and the
    // assertion above bounds the write.
    let s = unsafe { core::slice::from_raw_parts_mut(buf.virt, buf.len) };
    v.write_to(s);
}

#[derive(Debug)]
struct AdminQueue {
    aq: DmaBuf,
    acq: DmaBuf,
    /// Kept allocated for the device; AENQ events are not consumed in poll mode.
    #[allow(dead_code)]
    aenq: DmaBuf,
    tail: u16,
    acq_head: u32,
    next_id: u16,
    timeout: Duration,
}

impl AdminQueue {
    /// Submit one command and wait for its completion.
    fn execute<H: Hal>(&mut self, hal: &H, mut entry: AqEntry) -> Result<AcqEntry, CmdError> {
        let id = self.next_id & admin::COMMAND_ID_MASK;
        self.next_id = self.next_id.wrapping_add(1);
        entry.0[0..2].copy_from_slice(&id.to_le_bytes());
        entry.set_phase((self.tail / ADMIN_DEPTH) % 2 == 0);
        let slot = usize::from(self.tail % ADMIN_DEPTH);
        // SAFETY: `slot < ADMIN_DEPTH` and the AQ allocation holds `ADMIN_DEPTH` entries.
        unsafe {
            self.aq
                .virt
                .add(slot * admin::AQ_ENTRY_SIZE)
                .cast::<[u8; admin::AQ_ENTRY_SIZE]>()
                .write_volatile(entry.0);
        }
        self.tail = self.tail.wrapping_add(1);
        hal.barrier_write();
        hal.mmio_write32(BAR_REGS, regs::AQ_DB_OFF, u32::from(self.tail));

        let op = entry.common().opcode;
        let start = hal.now();
        let cslot = (self.acq_head % u32::from(ADMIN_DEPTH)) as usize;
        let phase = (self.acq_head / u32::from(ADMIN_DEPTH)) % 2 == 0;
        let mut found = None;
        let mut last = AcqEntry([0; admin::ACQ_ENTRY_SIZE]);
        let ok = poll_until(hal, self.timeout, || {
            // SAFETY: `cslot < ADMIN_DEPTH` and the ACQ allocation holds `ADMIN_DEPTH` entries.
            let raw = unsafe {
                self.acq
                    .virt
                    .add(cslot * admin::ACQ_ENTRY_SIZE)
                    .cast::<[u8; admin::ACQ_ENTRY_SIZE]>()
                    .read_volatile()
            };
            let e = AcqEntry(raw);
            last = e;
            if e.phase() == phase {
                found = Some(e);
                true
            } else {
                false
            }
        });
        let Some(c) = found.filter(|_| ok) else {
            let lc = last.common();
            ena_log!(
                hal,
                "admin {} (opcode {op}) id {id} timed out after {} ms: ACQ slot {cslot} phase {} \
                 (want {}), command {:#x}, status {}, AQ tail {}, DEV_STS {}",
                opcode_name(op),
                ms_since(hal, start),
                u8::from(last.phase()),
                u8::from(phase),
                lc.command,
                lc.status,
                self.tail,
                DevSts(hal.mmio_read32(BAR_REGS, regs::DEV_STS_OFF)),
            );
            return Err(CmdError::Timeout);
        };
        self.acq_head = self.acq_head.wrapping_add(1);
        let common = c.common();
        if common.command & admin::COMMAND_ID_MASK != id {
            // Completions arrive in order for a single in-flight command, so this is a
            // protocol violation.
            ena_log!(
                hal,
                "admin {} (opcode {op}) id {id}: completion carries command id {:#x}",
                opcode_name(op),
                common.command & admin::COMMAND_ID_MASK,
            );
            return Err(CmdError::Status(admin::status::UNKNOWN_ERROR));
        }
        if common.status != admin::status::SUCCESS {
            ena_log!(
                hal,
                "admin {} (opcode {op}) id {id} failed: status {} ({}), extended status {:#x}",
                opcode_name(op),
                common.status,
                status_name(common.status),
                common.extended_status,
            );
            return Err(CmdError::Status(common.status));
        }
        Ok(c)
    }

    fn feature_header(
        op: u8,
        id: u8,
        version: u8,
        ctrl: Option<(&DmaBuf, usize)>,
    ) -> FeatCmdHeader {
        let (flags, control_buffer) = match ctrl {
            Some((buf, len)) => (
                admin::AQ_FLAG_CTRL_DATA | admin::AQ_FLAG_CTRL_DATA_INDIRECT,
                CtrlBuffInfo {
                    length: len as u32,
                    address: MemAddr::new(buf.phys),
                },
            ),
            None => (0, CtrlBuffInfo::zeroed()),
        };
        FeatCmdHeader {
            aq_common_descriptor: AqCommonDesc {
                command_id: 0,
                opcode: op,
                flags,
            },
            control_buffer,
            feat_common: FeatCommon {
                flags: admin::FEAT_SELECT_CURRENT,
                feature_id: id,
                feature_version: version,
                reserved8: 0,
            },
        }
    }

    fn get_feature<H: Hal, T: Wire>(
        &mut self,
        hal: &H,
        id: u8,
        version: u8,
    ) -> Result<T, CmdError> {
        let hdr = Self::feature_header(opcode::GET_FEATURE, id, version, None);
        let c = self.execute(hal, AqEntry::new(&hdr)).inspect_err(|_| {
            ena_log!(hal, "  (GET_FEATURE {} id {id} version {version})", feature_name(id));
        })?;
        Ok(c.body::<T>())
    }

    fn set_feature<H: Hal, T: Wire>(
        &mut self,
        hal: &H,
        id: u8,
        payload: &T,
        ctrl: Option<(&DmaBuf, usize)>,
    ) -> Result<(), CmdError> {
        let hdr = Self::feature_header(opcode::SET_FEATURE, id, 0, ctrl);
        let e = AqEntry::new(&hdr).with_feature_payload(payload);
        self.execute(hal, e).map(|_| ()).inspect_err(|_| {
            ena_log!(hal, "  (SET_FEATURE {} id {id})", feature_name(id));
        })
    }
}

// ---- Device ----------------------------------------------------------------------------

/// An initialized ENA device.
#[derive(Debug)]
pub struct EnaDevice<H: Hal> {
    hal: H,
    pci: PciFunction,
    admin: AdminQueue,
    attrs: DeviceAttributes,
    limits: QueueLimits,
    llq: Option<LlqSettings>,
    queues: Vec<QueuePairInfo>,
    rss: Option<RssInfo>,
    io: Vec<QueueIo>,
}

impl<H: Hal> EnaDevice<H> {
    /// Probe and initialize with [`EnaConfig::default`].
    ///
    /// # Errors
    /// See [`EnaDevice::probe_with`].
    pub fn probe(hal: H, pci: PciFunction) -> Result<Self, EnaError> {
        Self::probe_with(hal, pci, EnaConfig::default())
    }

    /// Run `Probe`, `Reset`, `AdminQueue`, `Features`, `Llq`, `CreateQueues` and `Rss`.
    ///
    /// # Errors
    /// - `NoDevice` if `pci` is not an ENA function.
    /// - `Timeout { step }` if the device does not respond at `step`.
    /// - `DeviceError { step, status }` if the device rejects a required command.
    /// - `Unsupported` if the device lacks something the driver needs.
    pub fn probe_with(hal: H, pci: PciFunction, cfg: EnaConfig) -> Result<Self, EnaError> {
        if !pci.is_ena() {
            return Err(EnaError::NoDevice);
        }
        ena_log!(
            &hal,
            "probing {:02x}:{:02x}.{} ({:04x}:{:04x}), LLQ BAR {}, config {cfg:?}",
            pci.bus,
            pci.device,
            pci.function,
            pci.vendor_id,
            pci.device_id,
            if pci.has_llq_bar { "mapped" } else { "absent" },
        );
        step_probe(&hal)?;
        let caps = step_reset(&hal)?;
        let mut admin = step_admin_queue(&hal, caps)?;
        let (attrs, limits) = step_features(&hal, &mut admin, pci, &cfg)?;
        let llq = if cfg.prefer_llq && pci.has_llq_bar {
            step_llq(&hal, &mut admin, &attrs)?
        } else {
            None
        };
        let pairs = cfg
            .queue_pairs
            .clamp(1, MAX_QUEUE_PAIRS)
            .min(limits.max_pairs as usize);
        let queues = step_create_queues(&hal, &mut admin, &caps, &cfg, &limits, llq, pairs)?;
        let rss = if queues.len() > 1 {
            step_rss(&hal, &mut admin, &caps, attrs.supported_features, &queues)?
        } else {
            None
        };
        let io = queues
            .iter()
            .map(|q| QueueIo::build(&hal, &caps, q, llq.as_ref(), attrs.mtu))
            .collect::<Result<Vec<_>, _>>()
            .inspect_err(|e| ena_log!(&hal, "queue setup failed (MTU {}): {e}", attrs.mtu))?;
        ena_log!(
            &hal,
            "ready: MAC {}, MTU {}, {} queue pair(s), tx {}, RSS {}",
            Mac(attrs.mac),
            attrs.mtu,
            queues.len(),
            if llq.is_some() { "LLQ" } else { "host memory" },
            rss.as_ref().map_or("off", |_| "on"),
        );
        Ok(Self {
            hal,
            pci,
            admin,
            attrs,
            limits,
            llq,
            queues,
            rss,
            io,
        })
    }

    /// Device MAC address.
    #[must_use]
    pub fn mac(&self) -> [u8; 6] {
        self.attrs.mac
    }

    /// MTU in use (excludes the Ethernet header).
    #[must_use]
    pub fn mtu(&self) -> u16 {
        self.attrs.mtu
    }

    /// Attributes read from the device.
    #[must_use]
    pub fn attributes(&self) -> &DeviceAttributes {
        &self.attrs
    }

    /// Queue limits read from the device.
    #[must_use]
    pub fn limits(&self) -> &QueueLimits {
        &self.limits
    }

    /// Negotiated LLQ layout, or `None` when host-memory submission queues are in use.
    #[must_use]
    pub fn llq(&self) -> Option<&LlqSettings> {
        self.llq.as_ref()
    }

    /// Number of tx/rx queue pairs created.
    #[must_use]
    pub fn queue_pair_count(&self) -> usize {
        self.queues.len()
    }

    /// Queue pair descriptions, in creation order.
    #[must_use]
    pub fn queue_infos(&self) -> &[QueuePairInfo] {
        &self.queues
    }

    /// RSS configuration, present when more than one queue pair exists.
    #[must_use]
    pub fn rss(&self) -> Option<&RssInfo> {
        self.rss.as_ref()
    }

    /// Borrow queue pair `idx` for packet I/O.
    ///
    /// # Panics
    /// If `idx >= queue_pair_count()`.
    pub fn queue_pair(&mut self, idx: usize) -> QueuePair<'_, H> {
        QueuePair {
            hal: &self.hal,
            io: &mut self.io[idx],
        }
    }

    /// Packet counters summed over every queue pair (Requirement 5.7).
    #[must_use]
    pub fn counters(&self) -> EnaCounters {
        let mut c = EnaCounters::default();
        for q in &self.io {
            c.add(&q.counters());
        }
        c
    }

    /// The platform handle.
    #[must_use]
    pub fn hal(&self) -> &H {
        &self.hal
    }

    /// The PCI function this device was probed on.
    #[must_use]
    pub fn pci(&self) -> PciFunction {
        self.pci
    }

    /// Admin queue command timeout in use.
    #[must_use]
    pub fn admin_timeout(&self) -> Duration {
        self.admin.timeout
    }
}

// ---- Steps -----------------------------------------------------------------------------

/// `Probe`: confirm the register block answers, through the readless MMIO read path.
fn step_probe<H: Hal>(hal: &H) -> Result<(), EnaError> {
    let step = InitStep::Probe;
    let resp = hal.dma_alloc(8, 8);
    hal.mmio_write32(BAR_REGS, regs::MMIO_RESP_LO_OFF, resp.phys as u32);
    hal.mmio_write32(BAR_REGS, regs::MMIO_RESP_HI_OFF, (resp.phys >> 32) as u32);
    let req_id: u16 = 1;
    hal.mmio_write32(
        BAR_REGS,
        regs::MMIO_REG_READ_OFF,
        u32::from(req_id) | (regs::VERSION_OFF as u32) << regs::MMIO_REG_READ_REG_OFF_SHIFT,
    );
    let start = hal.now();
    let mut version = None;
    let mut last = admin::MmioReadLessResp::read_from(&[0; 8]);
    let ok = poll_until(hal, MMIO_READ_TIMEOUT, || {
        // SAFETY: `resp` is an 8-byte allocation, the size of the response structure.
        let raw = unsafe { resp.virt.cast::<[u8; 8]>().read_volatile() };
        let r = admin::MmioReadLessResp::read_from(&raw);
        last = r;
        if r.req_id == req_id && usize::from(r.reg_off) == regs::VERSION_OFF {
            version = Some(r.reg_val);
            true
        } else {
            false
        }
    });
    let waited = ms_since(hal, start);
    match version.filter(|_| ok) {
        None => {
            ena_log!(
                hal,
                "probe: no readless response for VERSION after {waited} ms (response buffer \
                 {:#x}: req_id {:#x} reg_off {:#x} val {:#x}); direct reads: VERSION {:#010x}, \
                 CONTROLLER_VERSION {:#010x}, DEV_STS {}",
                resp.phys,
                last.req_id,
                last.reg_off,
                last.reg_val,
                hal.mmio_read32(BAR_REGS, regs::VERSION_OFF),
                hal.mmio_read32(BAR_REGS, regs::CONTROLLER_VERSION_OFF),
                DevSts(hal.mmio_read32(BAR_REGS, regs::DEV_STS_OFF)),
            );
            Err(EnaError::Timeout { step })
        }
        // Like Linux `ena_com_validate_version`, only an all-ones value is invalid. Shipping
        // devices report version 0.10, so a zero major version is normal.
        Some(u32::MAX) => {
            ena_log!(hal, "probe: readless VERSION read returned all ones after {waited} ms");
            Err(EnaError::Unsupported("device returned all ones for the version register"))
        }
        Some(v) => {
            let c = hal.mmio_read32(BAR_REGS, regs::CONTROLLER_VERSION_OFF);
            ena_log!(
                hal,
                "device version {}.{}, controller version {}.{}.{} impl {:#x} (readless read \
                 answered in {waited} ms)",
                (v & regs::VERSION_MAJOR_MASK) >> regs::VERSION_MAJOR_SHIFT,
                v & regs::VERSION_MINOR_MASK,
                (c & regs::CONTROLLER_VERSION_MAJOR_MASK) >> regs::CONTROLLER_VERSION_MAJOR_SHIFT,
                (c & regs::CONTROLLER_VERSION_MINOR_MASK) >> regs::CONTROLLER_VERSION_MINOR_SHIFT,
                c & regs::CONTROLLER_VERSION_SUBMINOR_MASK,
                (c & regs::CONTROLLER_VERSION_IMPL_ID_MASK) >> regs::CONTROLLER_VERSION_IMPL_ID_SHIFT,
            );
            Ok(())
        }
    }
}

fn caps_timeout(units: u32, default: Duration) -> Duration {
    if units == 0 {
        default
    } else {
        CAPS_TIMEOUT_UNIT * units
    }
}

/// `Reset`: pulse `DEV_CTL.reset` and wait for `DEV_STS.reset_in_progress` to rise and fall.
fn step_reset<H: Hal>(hal: &H) -> Result<Caps, EnaError> {
    let step = InitStep::Reset;
    let raw_caps = hal.mmio_read32(BAR_REGS, regs::CAPS_OFF);
    let caps = Caps::decode(raw_caps);
    let timeout = caps_timeout(caps.reset_timeout_100ms, DEFAULT_RESET_TIMEOUT);
    let admin_timeout = caps_timeout(caps.admin_cmd_timeout_100ms, DEFAULT_ADMIN_TIMEOUT);
    ena_log!(
        hal,
        "CAPS {raw_caps:#010x}: DMA width {} bits, reset timeout {} ms, admin timeout {} ms, \
         contiguous queues {}; DEV_STS before reset {}",
        caps.dma_addr_width,
        timeout.as_millis(),
        admin_timeout.as_millis(),
        caps.contiguous_queue_required,
        DevSts(hal.mmio_read32(BAR_REGS, regs::DEV_STS_OFF)),
    );
    if caps.dma_addr_width < 32 {
        return Err(EnaError::Unsupported(
            "device DMA address width below 32 bits",
        ));
    }
    let start = hal.now();
    hal.mmio_write32(
        BAR_REGS,
        regs::DEV_CTL_OFF,
        regs::DEV_CTL_DEV_RESET_MASK
            | (ResetReason::Normal as u32) << regs::DEV_CTL_RESET_REASON_SHIFT,
    );
    if let Err(s) = poll_reg(hal, timeout, regs::DEV_STS_OFF, |s| {
        s & regs::DEV_STS_RESET_IN_PROGRESS_MASK != 0
    }) {
        ena_log!(
            hal,
            "reset: reset_in_progress never set after {} ms; DEV_STS {}, DEV_CTL {:#010x}",
            ms_since(hal, start),
            DevSts(s),
            hal.mmio_read32(BAR_REGS, regs::DEV_CTL_OFF),
        );
        return Err(EnaError::Timeout { step });
    }
    let raised = ms_since(hal, start);
    hal.mmio_write32(BAR_REGS, regs::DEV_CTL_OFF, 0);
    match poll_reg(hal, timeout, regs::DEV_STS_OFF, |s| {
        s != u32::MAX && s & regs::DEV_STS_RESET_IN_PROGRESS_MASK == 0
    }) {
        Ok(s) => ena_log!(
            hal,
            "reset: in progress after {raised} ms, done after {} ms; DEV_STS {}",
            ms_since(hal, start),
            DevSts(s),
        ),
        Err(s) => {
            ena_log!(
                hal,
                "reset: reset_in_progress set after {raised} ms but not cleared after {} ms; \
                 DEV_STS {}",
                ms_since(hal, start),
                DevSts(s),
            );
            return Err(EnaError::Timeout { step });
        }
    }
    Ok(caps)
}

/// Allocate DMA memory the device can address with `caps.dma_addr_width` bits.
pub(crate) fn alloc_dma<H: Hal>(
    hal: &H,
    caps: &Caps,
    len: usize,
    align: usize,
) -> Result<DmaBuf, EnaError> {
    let b = hal.dma_alloc(len, align);
    let width = caps.dma_addr_width.min(48);
    if b.phys
        .checked_add(b.len as u64)
        .is_none_or(|end| end >> width != 0)
    {
        ena_log!(
            hal,
            "DMA buffer {:#x}+{:#x} is above the {width}-bit device address limit",
            b.phys,
            b.len,
        );
        return Err(EnaError::Unsupported(
            "DMA memory above the device address width",
        ));
    }
    Ok(b)
}

/// `AdminQueue`: wait for the device to become ready, then program the admin queues and AENQ.
fn step_admin_queue<H: Hal>(hal: &H, caps: Caps) -> Result<AdminQueue, EnaError> {
    let step = InitStep::AdminQueue;
    let reset_timeout = caps_timeout(caps.reset_timeout_100ms, DEFAULT_RESET_TIMEOUT);
    let start = hal.now();
    if let Err(s) = poll_reg(hal, reset_timeout, regs::DEV_STS_OFF, |s| {
        s != u32::MAX && s & regs::DEV_STS_READY_MASK != 0
    }) {
        ena_log!(
            hal,
            "admin queue: device not ready after {} ms; DEV_STS {}",
            ms_since(hal, start),
            DevSts(s),
        );
        return Err(EnaError::Timeout { step });
    }
    let aq = alloc_dma(
        hal,
        &caps,
        usize::from(ADMIN_DEPTH) * admin::AQ_ENTRY_SIZE,
        4096,
    )?;
    let acq = alloc_dma(
        hal,
        &caps,
        usize::from(ADMIN_DEPTH) * admin::ACQ_ENTRY_SIZE,
        4096,
    )?;
    let aenq = alloc_dma(
        hal,
        &caps,
        usize::from(AENQ_DEPTH) * admin::AENQ_ENTRY_SIZE,
        4096,
    )?;
    let w = |off, v| hal.mmio_write32(BAR_REGS, off, v);
    w(regs::AQ_BASE_LO_OFF, aq.phys as u32);
    w(regs::AQ_BASE_HI_OFF, (aq.phys >> 32) as u32);
    w(
        regs::AQ_CAPS_OFF,
        regs::queue_caps(ADMIN_DEPTH, admin::AQ_ENTRY_SIZE as u16),
    );
    w(regs::ACQ_BASE_LO_OFF, acq.phys as u32);
    w(regs::ACQ_BASE_HI_OFF, (acq.phys >> 32) as u32);
    w(
        regs::ACQ_CAPS_OFF,
        regs::queue_caps(ADMIN_DEPTH, admin::ACQ_ENTRY_SIZE as u16),
    );
    w(regs::AENQ_BASE_LO_OFF, aenq.phys as u32);
    w(regs::AENQ_BASE_HI_OFF, (aenq.phys >> 32) as u32);
    w(
        regs::AENQ_CAPS_OFF,
        regs::queue_caps(AENQ_DEPTH, admin::AENQ_ENTRY_SIZE as u16),
    );
    hal.barrier_write();
    w(regs::AENQ_HEAD_DB_OFF, u32::from(AENQ_DEPTH));
    ena_log!(
        hal,
        "admin queue: AQ {:#x} ACQ {:#x} AENQ {:#x}, depth {ADMIN_DEPTH} (AENQ {AENQ_DEPTH})",
        aq.phys,
        acq.phys,
        aenq.phys,
    );
    Ok(AdminQueue {
        aq,
        acq,
        aenq,
        tail: 0,
        acq_head: 0,
        next_id: 0,
        timeout: caps_timeout(caps.admin_cmd_timeout_100ms, DEFAULT_ADMIN_TIMEOUT),
    })
}

fn supports(attr_features: u32, id: u8) -> bool {
    attr_features & (1u32 << id) != 0
}

fn log_device_attr<H: Hal>(hal: &H, attr: &DeviceAttr) {
    ena_log!(
        hal,
        "device attributes: impl {:#x} version {:#x}, MAC {}, max MTU {}, phys addr width {}, \
         virt addr width {}, supported features {:#010x}, capabilities {:#x}",
        attr.impl_id,
        attr.device_version,
        Mac(attr.mac_addr),
        attr.max_mtu,
        attr.phys_addr_width,
        attr.virt_addr_width,
        attr.supported_features,
        attr.capabilities,
    );
}

fn log_mtu<H: Hal>(hal: &H, mtu: u32, configured: u16, attr: &DeviceAttr) {
    ena_log!(
        hal,
        "MTU {mtu} (configured {configured}, device max {}){}",
        attr.max_mtu,
        if supports(attr.supported_features, feature::MTU) {
            ""
        } else {
            ", MTU feature absent so not set"
        },
    );
}

fn log_limits<H: Hal>(hal: &H, limits: &QueueLimits, ext: bool) {
    ena_log!(
        hal,
        "queue limits ({}): {} pair(s), tx depth {}, rx depth {}",
        if ext { "MAX_QUEUES_EXT" } else { "MAX_QUEUES_NUM" },
        limits.max_pairs,
        limits.max_tx_depth,
        limits.max_rx_depth,
    );
}

/// `Features`: device attributes, queue limits, host attributes, MTU and AENQ groups.
fn step_features<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    pci: PciFunction,
    cfg: &EnaConfig,
) -> Result<(DeviceAttributes, QueueLimits), EnaError> {
    let step = InitStep::Features;
    let e = |c: CmdError| c.at(step);

    let attr: DeviceAttr = adm
        .get_feature(hal, feature::DEVICE_ATTRIBUTES, 0)
        .map_err(e)?;
    let feats = attr.supported_features;
    log_device_attr(hal, &attr);

    let ext = supports(feats, feature::MAX_QUEUES_EXT);
    let limits = if ext {
        let q: QueueExtFeature = adm
            .get_feature(hal, feature::MAX_QUEUES_EXT, 1)
            .map_err(e)?;
        QueueLimits {
            max_pairs: q
                .max_tx_sq_num
                .min(q.max_tx_cq_num)
                .min(q.max_rx_sq_num)
                .min(q.max_rx_cq_num),
            max_tx_depth: q.max_tx_sq_depth.min(q.max_tx_cq_depth),
            max_rx_depth: q.max_rx_sq_depth.min(q.max_rx_cq_depth),
        }
    } else {
        let q: QueueFeature = adm
            .get_feature(hal, feature::MAX_QUEUES_NUM, 0)
            .map_err(e)?;
        let depth = q.max_sq_depth.min(q.max_cq_depth);
        QueueLimits {
            // Each pair uses one tx and one rx SQ, and one CQ for each.
            max_pairs: q.max_sq_num.min(q.max_cq_num) / 2,
            max_tx_depth: depth,
            max_rx_depth: depth,
        }
    };
    log_limits(hal, &limits, ext);
    if limits.max_pairs == 0 || limits.max_tx_depth == 0 || limits.max_rx_depth == 0 {
        return Err(EnaError::Unsupported("device offers no I/O queues"));
    }

    // Host attributes are informational. Only a timeout is fatal.
    let page = alloc_dma_unchecked(hal, HOST_INFO_PAGE);
    let mut info = HostInfo::zeroed();
    // `os_type` must be one of `ena_admin_os_type` (1..=6); zero was rejected as an illegal
    // parameter. DPDK is the closest match: a polled, interrupt-free driver.
    info.os_type = admin::OS_TYPE_DPDK;
    info.os_dist_str[..5].copy_from_slice(b"quack");
    info.ena_spec_version = 2 << 8;
    info.bdf = pci.bdf();
    info.num_cpus = u16::try_from(cfg.queue_pairs.clamp(1, MAX_QUEUE_PAIRS)).unwrap_or(1);
    info.driver_version = 1 << 8;
    dma_write(&page, &info);
    hal.barrier_write();
    let host_attr = HostAttrDesc {
        os_info_ba: MemAddr::new(page.phys),
        debug_ba: MemAddr::default(),
        debug_area_size: 0,
    };
    match adm.set_feature(hal, feature::HOST_ATTR_CONFIG, &host_attr, None) {
        Ok(()) => {}
        Err(CmdError::Status(s)) => {
            ena_log!(hal, "host attributes rejected (status {s}); continuing");
        }
        Err(CmdError::Timeout) => return Err(CmdError::Timeout.at(step)),
    }

    let mtu = if cfg.mtu == 0 {
        return Err(EnaError::Unsupported("configured MTU is zero"));
    } else {
        u32::from(cfg.mtu).min(attr.max_mtu)
    };
    if mtu == 0 {
        return Err(EnaError::Unsupported("device reports a zero maximum MTU"));
    }
    if supports(feats, feature::MTU) {
        adm.set_feature(hal, feature::MTU, &MtuDesc { mtu }, None)
            .map_err(e)?;
    }

    if supports(feats, feature::AENQ_CONFIG) {
        let a: AenqFeatureDesc = adm.get_feature(hal, feature::AENQ_CONFIG, 0).map_err(e)?;
        let want =
            (1u32 << admin::aenq_group::LINK_CHANGE) | (1u32 << admin::aenq_group::FATAL_ERROR);
        let set = AenqFeatureDesc {
            supported_groups: a.supported_groups,
            enabled_groups: a.supported_groups & want,
        };
        adm.set_feature(hal, feature::AENQ_CONFIG, &set, None)
            .map_err(e)?;
        ena_log!(
            hal,
            "AENQ groups: supported {:#x}, enabled {:#x}",
            set.supported_groups,
            set.enabled_groups,
        );
    }
    log_mtu(hal, mtu, cfg.mtu, &attr);

    Ok((
        DeviceAttributes {
            mac: attr.mac_addr,
            // `mtu` is at most `cfg.mtu`, a `u16`.
            mtu: mtu as u16,
            max_mtu: attr.max_mtu,
            supported_features: feats,
            phys_addr_width: attr.phys_addr_width,
        },
        limits,
    ))
}

/// DMA memory for a driver-owned scratch page. Addressability was checked for the admin rings
/// from the same allocator, and the page is only handed to the device through `MemAddr`.
fn alloc_dma_unchecked<H: Hal>(hal: &H, len: usize) -> DmaBuf {
    hal.dma_alloc(len, 4096)
}

/// Pick the first value in `prefs` that `supported` (a bitmask) contains.
fn pick(supported: u16, prefs: &[u16]) -> Option<u16> {
    prefs.iter().copied().find(|p| supported & p != 0)
}

/// Choose an LLQ layout from the device offer. Returns the `SET_FEATURE` payload, or `None`
/// if the device offers nothing the driver can use.
fn choose_llq(offer: &LlqDesc) -> Option<LlqDesc> {
    let device_llq =
        offer.supported_modes == 0 || offer.supported_modes & admin::LLQ_MODE_DEVICE_LLQ_BIT != 0;
    if !device_llq || offer.max_llq_num == 0 || offer.dev_llq_max_depth == 0 {
        return None;
    }
    let header = pick(
        offer.header_location_ctrl_supported,
        &[admin::LLQ_INLINE_HEADER],
    )?;
    let recommended = u16::from(offer.entry_size_recommended);
    let entry = pick(
        offer.entry_size_ctrl_supported,
        &[
            recommended,
            admin::LLQ_ENTRY_SIZE_128B,
            admin::LLQ_ENTRY_SIZE_192B,
            admin::LLQ_ENTRY_SIZE_256B,
        ],
    )?;
    let before = pick(
        offer.desc_num_before_header_supported,
        &[
            admin::LLQ_NUM_DESCS_BEFORE_HEADER_2,
            admin::LLQ_NUM_DESCS_BEFORE_HEADER_1,
            admin::LLQ_NUM_DESCS_BEFORE_HEADER_4,
            admin::LLQ_NUM_DESCS_BEFORE_HEADER_8,
        ],
    )?;
    let stride = pick(
        offer.descriptors_stride_ctrl_supported,
        &[
            admin::LLQ_MULTIPLE_DESCS_PER_ENTRY,
            admin::LLQ_SINGLE_DESC_PER_ENTRY,
        ],
    )?;
    Some(LlqDesc {
        header_location_ctrl_enabled: header,
        entry_size_ctrl_enabled: entry,
        desc_num_before_header_enabled: before,
        descriptors_stride_ctrl_enabled: stride,
        accel_mode: [0; 2],
        ..*offer
    })
}

fn llq_settings(set: &LlqDesc) -> LlqSettings {
    LlqSettings {
        entry_size: match set.entry_size_ctrl_enabled {
            admin::LLQ_ENTRY_SIZE_128B => 128,
            admin::LLQ_ENTRY_SIZE_192B => 192,
            _ => 256,
        },
        descs_before_header: set.desc_num_before_header_enabled as u8,
        multiple_descs_per_entry: set.descriptors_stride_ctrl_enabled
            == admin::LLQ_MULTIPLE_DESCS_PER_ENTRY,
        max_queues: set.max_llq_num,
        max_depth: set.dev_llq_max_depth,
    }
}

/// `Llq`: negotiate the LLQ layout. `Ok(None)` means host-memory submission queues.
fn step_llq<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    attrs: &DeviceAttributes,
) -> Result<Option<LlqSettings>, EnaError> {
    let step = InitStep::Llq;
    if !supports(attrs.supported_features, feature::LLQ) {
        ena_log!(hal, "LLQ: feature not supported; using host-memory tx queues");
        return Ok(None);
    }
    let offer: LlqDesc = match adm.get_feature(hal, feature::LLQ, 0) {
        Ok(o) => o,
        Err(CmdError::Status(_)) => {
            ena_log!(hal, "LLQ: GET_FEATURE rejected; using host-memory tx queues");
            return Ok(None);
        }
        Err(CmdError::Timeout) => return Err(CmdError::Timeout.at(step)),
    };
    ena_log!(
        hal,
        "LLQ offer: {} queue(s), depth {} (wide {}), header loc {:#x}, entry size {:#x} \
         (recommended {:#x}), descs before header {:#x}, stride {:#x}, modes {:#x}, version {}",
        offer.max_llq_num,
        offer.dev_llq_max_depth,
        offer.dev_llq_max_wide_llq_depth,
        offer.header_location_ctrl_supported,
        offer.entry_size_ctrl_supported,
        offer.entry_size_recommended,
        offer.desc_num_before_header_supported,
        offer.descriptors_stride_ctrl_supported,
        offer.supported_modes,
        offer.feature_version,
    );
    let Some(choice) = choose_llq(&offer) else {
        ena_log!(hal, "LLQ: no usable layout in the offer; using host-memory tx queues");
        return Ok(None);
    };
    match adm.set_feature(hal, feature::LLQ, &choice, None) {
        Ok(()) => {
            let s = llq_settings(&choice);
            ena_log!(
                hal,
                "LLQ: entry {} B, {} desc(s) before header, {} descs per entry",
                s.entry_size,
                s.descs_before_header,
                if s.multiple_descs_per_entry { "multiple" } else { "single" },
            );
            Ok(Some(s))
        }
        Err(CmdError::Status(_)) => {
            ena_log!(hal, "LLQ: layout rejected; using host-memory tx queues");
            Ok(None)
        }
        Err(CmdError::Timeout) => Err(CmdError::Timeout.at(step)),
    }
}

fn floor_pow2(v: u32) -> u16 {
    if v == 0 {
        0
    } else {
        // At most 2^15, so the cast is lossless.
        (1u32 << v.min(1 << 15).ilog2()) as u16
    }
}

fn create_cq<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    depth: u16,
    entry_words: u8,
) -> Result<(CreateCqResp, DmaBuf), EnaError> {
    let step = InitStep::CreateQueues;
    let entry_bytes = usize::from(entry_words) * 4;
    let ring = alloc_dma(hal, caps, usize::from(depth) * entry_bytes, 4096)?;
    // Like `ena_com_create_io_cq`, which DPDK also uses for polled queues: interrupt mode is
    // always set, and a queue without a vector passes -1. Quack never unmasks the interrupt.
    let cmd = CreateCqCmd {
        aq_common_descriptor: AqCommonDesc {
            command_id: 0,
            opcode: opcode::CREATE_CQ,
            flags: 0,
        },
        cq_caps_1: admin::CQ_CAPS_1_INTERRUPT_MODE_ENABLED,
        cq_caps_2: entry_words & admin::CQ_CAPS_2_ENTRY_SIZE_WORDS_MASK,
        cq_depth: depth,
        msix_vector: NO_MSIX_VECTOR,
        cq_ba: MemAddr::new(ring.phys),
    };
    let resp = adm
        .execute(hal, AqEntry::new(&cmd))
        .map_err(|c| {
            ena_log!(
                hal,
                "  (CREATE_CQ depth {depth} entry {entry_words} words ring {:#x})",
                ring.phys
            );
            c.at(step)
        })?
        .body::<CreateCqResp>();
    Ok((resp, ring))
}

fn create_sq<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    direction: u8,
    placement: Placement,
    cq_idx: u16,
    depth: u16,
) -> Result<(CreateSqResp, Option<DmaBuf>), CmdError> {
    let desc_size = if direction == admin::SQ_DIRECTION_TX {
        TX_DESC_SIZE
    } else {
        RX_DESC_SIZE
    };
    let (policy, ring) = match placement {
        Placement::Host => (
            admin::PLACEMENT_POLICY_HOST,
            // An address-width failure cannot be reported as a command status, so surface it
            // as a rejected command; the caller maps it to `DeviceError`.
            Some(
                alloc_dma(hal, caps, usize::from(depth) * desc_size, 4096)
                    .map_err(|_| CmdError::Status(admin::status::RESOURCE_ALLOCATION_FAILURE))?,
            ),
        ),
        Placement::DeviceLlq => (admin::PLACEMENT_POLICY_DEVICE_LLQ, None),
    };
    let cmd = CreateSqCmd {
        aq_common_descriptor: AqCommonDesc {
            command_id: 0,
            opcode: opcode::CREATE_SQ,
            flags: 0,
        },
        sq_identity: direction << admin::SQ_DIRECTION_SHIFT,
        reserved8_w1: 0,
        sq_caps_2: policy
            | (admin::COMPLETION_POLICY_DESC << admin::SQ_CAPS_2_COMPLETION_POLICY_SHIFT),
        sq_caps_3: admin::SQ_CAPS_3_IS_PHYSICALLY_CONTIGUOUS,
        cq_idx,
        sq_depth: depth,
        sq_ba: MemAddr::new(ring.map_or(0, |r| r.phys)),
        sq_head_writeback: MemAddr::default(),
        reserved0_w7: 0,
        reserved0_w8: 0,
    };
    let resp = adm.execute(hal, AqEntry::new(&cmd))?.body::<CreateSqResp>();
    Ok((resp, ring))
}

fn make_ring<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    direction: u8,
    wanted: Placement,
    depth: u16,
) -> Result<RingInfo, EnaError> {
    let step = InitStep::CreateQueues;
    let cq_words = cq_entry_words(direction);
    let (cq, cq_ring) = create_cq(hal, adm, caps, depth, cq_words)?;
    let mut placement = wanted;
    let (sq, sq_ring) = loop {
        match create_sq(hal, adm, caps, direction, placement, cq.cq_idx, depth) {
            Ok(r) => break r,
            // The device refused LLQ for this queue. Use host memory instead.
            Err(CmdError::Status(s)) if placement == Placement::DeviceLlq => {
                ena_log!(
                    hal,
                    "CREATE_SQ with LLQ rejected (status {s}) for CQ {}; retrying in host memory",
                    cq.cq_idx,
                );
                placement = Placement::Host;
            }
            Err(c) => {
                ena_log!(
                    hal,
                    "  (CREATE_SQ direction {direction} {placement:?} depth {depth} on CQ {})",
                    cq.cq_idx,
                );
                return Err(c.at(step));
            }
        }
    };
    let llq = placement == Placement::DeviceLlq;
    Ok(RingInfo {
        sq_idx: sq.sq_idx,
        cq_idx: cq.cq_idx,
        depth,
        placement,
        sq_ring,
        cq_ring,
        cq_entry_bytes: usize::from(cq_words) * 4,
        sq_doorbell: sq.sq_doorbell_offset as usize,
        cq_head_doorbell: cq.cq_head_db_register_offset as usize,
        cq_unmask: cq.cq_interrupt_unmask_register_offset as usize,
        llq_descriptors_offset: if llq { sq.llq_descriptors_offset } else { 0 },
        llq_headers_offset: if llq { sq.llq_headers_offset } else { 0 },
    })
}

/// `CreateQueues`: one tx and one rx pair per core. Only tx queues use LLQ.
fn step_create_queues<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    cfg: &EnaConfig,
    limits: &QueueLimits,
    llq: Option<LlqSettings>,
    pairs: usize,
) -> Result<Vec<QueuePairInfo>, EnaError> {
    let want = u32::from(cfg.queue_depth);
    let rx_depth = floor_pow2(want.min(limits.max_rx_depth));
    let mut out = Vec::with_capacity(pairs);
    for i in 0..pairs {
        let llq_here = llq.filter(|l| (i as u64) < u64::from(l.max_queues));
        let tx_max = llq_here.map_or(limits.max_tx_depth, |l| {
            limits.max_tx_depth.min(l.max_depth)
        });
        let tx_depth = floor_pow2(want.min(tx_max));
        if tx_depth < 2 || rx_depth < 2 {
            ena_log!(
                hal,
                "queue pair {i}: tx depth {tx_depth}, rx depth {rx_depth} (wanted {want}, \
                 limits tx {tx_max} rx {})",
                limits.max_rx_depth,
            );
            return Err(EnaError::Unsupported("queue depth below 2 entries"));
        }
        let placement = if llq_here.is_some() {
            Placement::DeviceLlq
        } else {
            Placement::Host
        };
        let tx = make_ring(hal, adm, caps, admin::SQ_DIRECTION_TX, placement, tx_depth)?;
        let rx = make_ring(
            hal,
            adm,
            caps,
            admin::SQ_DIRECTION_RX,
            Placement::Host,
            rx_depth,
        )?;
        ena_log!(
            hal,
            "queue pair {i}: tx SQ {} CQ {} depth {} {:?} (SQ db {:#x}, CQ head db {:#x}), \
             rx SQ {} CQ {} depth {} (SQ db {:#x}, CQ head db {:#x}, unmask {:#x})",
            tx.sq_idx,
            tx.cq_idx,
            tx.depth,
            tx.placement,
            tx.sq_doorbell,
            tx.cq_head_doorbell,
            rx.sq_idx,
            rx.cq_idx,
            rx.depth,
            rx.sq_doorbell,
            rx.cq_head_doorbell,
            rx.cq_unmask,
        );
        out.push(QueuePairInfo { tx, rx });
    }
    Ok(out)
}

/// `Rss`: hash function and an indirection table that spreads flows over the rx queues.
///
/// Like Linux `ena_rss_init_default`, parts the device does not let the driver configure keep
/// their device defaults: a feature whose bit is clear is not requested, and an
/// `UNSUPPORTED_OPCODE` answer is not an error. Returns `None` when the indirection table
/// cannot be set, so the device spreads flows its own way.
fn step_rss<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    feats: u32,
    queues: &[QueuePairInfo],
) -> Result<Option<RssInfo>, EnaError> {
    let step = InitStep::Rss;
    let e = |c: CmdError| c.at(step);
    let hash = configure_rss_hash(hal, adm, feats)?;

    if !supports(feats, feature::RSS_INDIRECTION_TABLE_CONFIG) {
        ena_log!(hal, "RSS: indirection table not configurable; device default spreading");
        return Ok(None);
    }
    let tbl: RssIndTable = match adm.get_feature(hal, feature::RSS_INDIRECTION_TABLE_CONFIG, 0) {
        Ok(t) => t,
        Err(CmdError::Status(admin::status::UNSUPPORTED_OPCODE)) => {
            ena_log!(hal, "RSS: indirection table unsupported; device default spreading");
            return Ok(None);
        }
        Err(c) => return Err(e(c)),
    };
    let log2 = tbl.size.clamp(tbl.min_size, tbl.max_size);
    ena_log!(
        hal,
        "RSS: hash function {}, indirection table 2^{log2} (device min 2^{} max 2^{} \
         current 2^{})",
        HashName(hash),
        tbl.min_size,
        tbl.max_size,
        tbl.size,
    );
    if log2 == 0 || log2 > 15 {
        return Err(EnaError::Unsupported("unusable RSS indirection table size"));
    }
    let n = 1usize << log2;
    // Entries name the rx submission queue, as in the Linux driver.
    let table: Vec<u16> = (0..n).map(|i| queues[i % queues.len()].rx.sq_idx).collect();
    let buf = alloc_dma(hal, caps, n * RssIndTableEntry::SIZE, 4096)?;
    // SAFETY: `buf` is a live allocation of `buf.len >= n * 4` bytes owned by the driver.
    let bytes = unsafe { core::slice::from_raw_parts_mut(buf.virt, buf.len) };
    for (chunk, &q) in bytes.chunks_exact_mut(RssIndTableEntry::SIZE).zip(&table) {
        RssIndTableEntry {
            cq_idx: q,
            reserved: 0,
        }
        .write_to(chunk);
    }
    hal.barrier_write();
    let payload = RssIndTable {
        min_size: tbl.min_size,
        max_size: tbl.max_size,
        size: log2,
        flags: 0,
        reserved: 0,
        inline_index: u32::MAX,
        inline_entry: RssIndTableEntry::zeroed(),
    };
    adm.set_feature(
        hal,
        feature::RSS_INDIRECTION_TABLE_CONFIG,
        &payload,
        Some((&buf, n * RssIndTableEntry::SIZE)),
    )
    .map_err(e)?;
    Ok(Some(RssInfo {
        hash_function: hash,
        table,
    }))
}

/// Selects Toeplitz (or CRC32) when the device lets the driver choose; `None` means the device
/// keeps its default hash.
fn configure_rss_hash<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    feats: u32,
) -> Result<Option<u32>, EnaError> {
    let e = |c: CmdError| c.at(InitStep::Rss);
    if !supports(feats, feature::RSS_HASH_FUNCTION) {
        ena_log!(hal, "RSS: hash function not configurable; device default hash");
        return Ok(None);
    }
    let func: RssHashFunction = match adm.get_feature(hal, feature::RSS_HASH_FUNCTION, 0) {
        Ok(f) => f,
        Err(CmdError::Status(admin::status::UNSUPPORTED_OPCODE)) => {
            ena_log!(hal, "RSS: hash function unsupported; device default hash");
            return Ok(None);
        }
        Err(c) => return Err(e(c)),
    };
    let hash = pick(
        func.supported_func as u16,
        &[admin::HASH_TOEPLITZ as u16, admin::HASH_CRC32 as u16],
    )
    .map(u32::from)
    .ok_or(EnaError::Unsupported("no supported RSS hash function"))
    .inspect_err(|_| {
        ena_log!(hal, "RSS: supported hash functions {:#x}", func.supported_func);
    })?;
    adm.set_feature(
        hal,
        feature::RSS_HASH_FUNCTION,
        &RssHashFunction {
            supported_func: func.supported_func,
            selected_func: hash,
            init_val: 0,
        },
        None,
    )
    .map_err(e)?;
    Ok(Some(hash))
}

/// RSS hash function for log lines.
struct HashName(Option<u32>);

impl core::fmt::Display for HashName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            None => f.write_str("device default"),
            Some(admin::HASH_TOEPLITZ) => f.write_str("Toeplitz"),
            Some(admin::HASH_CRC32) => f.write_str("CRC32"),
            Some(h) => write!(f, "{h:#x}"),
        }
    }
}

// Ring entry sizes must agree with the wire definitions.
const _: () = assert!(TX_CDESC_SIZE == cq_entry_words(admin::SQ_DIRECTION_TX) as usize * 4);
const _: () = assert!(RX_CDESC_BASE_SIZE == cq_entry_words(admin::SQ_DIRECTION_RX) as usize * 4);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockConfig, MockHal};

    fn pci(llq_bar: bool) -> PciFunction {
        PciFunction {
            vendor_id: regs::PCI_VENDOR_AMAZON,
            device_id: 0xec20,
            has_llq_bar: llq_bar,
            ..PciFunction::default()
        }
    }

    #[test]
    fn happy_path_reads_attributes_and_creates_queues_with_llq_and_rss() {
        let hal = MockHal::new();
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let cfg = hal.config();
        assert_eq!(dev.mac(), cfg.mac);
        assert_eq!(dev.mtu(), 9001);
        assert_eq!(hal.mtu_set(), Some(9001));
        assert_eq!(dev.limits().max_pairs, cfg.max_queue_pairs);
        assert_eq!(dev.limits().max_tx_depth, cfg.max_queue_depth);
        assert_eq!(dev.queue_pair_count(), 4);
        assert_eq!(hal.live_queues(), (8, 8));
        let llq = dev.llq().expect("llq negotiated");
        assert_eq!((llq.entry_size, llq.descs_before_header), (256, 2));
        assert!(hal.llq_enabled().is_some());
        for q in dev.queue_infos() {
            assert_eq!(q.tx.placement, Placement::DeviceLlq);
            assert!(q.tx.sq_ring.is_none());
            assert_eq!(q.rx.placement, Placement::Host);
            assert!(q.rx.sq_ring.is_some());
            assert_eq!(q.tx.depth, 256);
        }
        let host = hal.host_attr().expect("host attributes set");
        assert_ne!(host.os_info_ba.phys(), 0);
        assert_eq!(hal.aenq_enabled(), Some(0b11));
    }

    #[test]
    fn rss_table_spreads_over_every_rx_queue() {
        let hal = MockHal::new();
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let rss = dev.rss().expect("rss configured");
        let table = hal.rss_table().expect("device table");
        assert_eq!(table, rss.table);
        assert_eq!(table.len(), 128);
        for q in dev.queue_infos() {
            assert!(table.contains(&q.rx.sq_idx));
        }
        assert!(
            !table
                .iter()
                .any(|t| dev.queue_infos().iter().any(|q| q.tx.sq_idx == *t))
        );
        assert_eq!(
            hal.rss_function().expect("hash").selected_func,
            admin::HASH_TOEPLITZ
        );
    }

    #[test]
    fn single_pair_skips_rss() {
        let hal = MockHal::new();
        let cfg = EnaConfig {
            queue_pairs: 1,
            ..EnaConfig::default()
        };
        let dev = EnaDevice::probe_with(hal.clone(), pci(true), cfg).expect("probe");
        assert_eq!(dev.queue_pair_count(), 1);
        assert!(dev.rss().is_none());
        assert!(hal.rss_table().is_none() && hal.rss_function().is_none());
    }

    #[test]
    fn queue_pairs_are_clamped_to_device_limit() {
        let hal = MockHal::with_config(MockConfig {
            max_queue_pairs: 2,
            ..MockConfig::default()
        });
        let cfg = EnaConfig {
            queue_pairs: 16,
            ..EnaConfig::default()
        };
        let dev = EnaDevice::probe_with(hal, pci(true), cfg).expect("probe");
        assert_eq!(dev.queue_pair_count(), 2);
    }

    #[test]
    fn legacy_queue_feature_is_used_without_queue_ext() {
        let hal = MockHal::with_config(MockConfig {
            queue_ext: false,
            max_queue_pairs: 3,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal, pci(true)).expect("probe");
        assert_eq!(dev.limits().max_pairs, 3);
        assert_eq!(dev.queue_pair_count(), 3);
    }

    fn assert_host_fallback(hal: &MockHal, pci: PciFunction) {
        let dev = EnaDevice::probe(hal.clone(), pci).expect("probe");
        assert!(dev.llq().is_none());
        assert_eq!(dev.queue_pair_count(), 4);
        for q in dev.queue_infos() {
            assert_eq!(q.tx.placement, Placement::Host);
            assert!(q.tx.sq_ring.is_some());
        }
    }

    #[test]
    fn falls_back_to_host_queues_without_bar2() {
        let hal = MockHal::new();
        assert_host_fallback(&hal, pci(false));
        assert!(
            hal.admin_log()
                .iter()
                .all(|e| e.feature != Some(feature::LLQ))
        );
    }

    #[test]
    fn falls_back_to_host_queues_when_device_lacks_llq() {
        let hal = MockHal::with_config(MockConfig {
            llq_supported: false,
            ..MockConfig::default()
        });
        assert_host_fallback(&hal, pci(true));
    }

    #[test]
    fn falls_back_to_host_queues_when_device_rejects_llq_layout() {
        let hal = MockHal::new();
        hal.inject_admin_error(
            admin::opcode::SET_FEATURE,
            Some(feature::LLQ),
            admin::status::ILLEGAL_PARAMETER,
            1,
        );
        assert_host_fallback(&hal, pci(true));
    }

    #[test]
    fn falls_back_to_host_ring_when_llq_queue_creation_fails() {
        let hal = MockHal::new();
        // The first CREATE_SQ is the tx queue of pair 0, which asks for LLQ.
        hal.inject_admin_error(
            admin::opcode::CREATE_SQ,
            None,
            admin::status::RESOURCE_ALLOCATION_FAILURE,
            1,
        );
        let dev = EnaDevice::probe(hal, pci(true)).expect("probe");
        let q = dev.queue_infos();
        assert_eq!(q[0].tx.placement, Placement::Host);
        assert!(q[0].tx.sq_ring.is_some());
        assert_eq!(q[1].tx.placement, Placement::DeviceLlq);
    }

    #[test]
    fn prefer_llq_false_uses_host_queues() {
        let hal = MockHal::new();
        let cfg = EnaConfig {
            prefer_llq: false,
            ..EnaConfig::default()
        };
        let dev = EnaDevice::probe_with(hal, pci(true), cfg).expect("probe");
        assert!(dev.llq().is_none());
    }

    #[test]
    fn mtu_is_capped_by_configuration_and_device() {
        let cfg = EnaConfig {
            mtu: 1500,
            ..EnaConfig::default()
        };
        let hal = MockHal::new();
        let dev = EnaDevice::probe_with(hal.clone(), pci(true), cfg).expect("probe");
        assert_eq!((dev.mtu(), hal.mtu_set()), (1500, Some(1500)));

        let small = MockHal::with_config(MockConfig {
            mtu: 1500,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(small, pci(true)).expect("probe");
        assert_eq!(dev.mtu(), 1500);
    }

    #[test]
    fn every_listed_pci_id_matches_and_probes() {
        for &id in &regs::PCI_DEVICE_IDS {
            let f = PciFunction {
                device_id: id,
                ..pci(true)
            };
            assert!(f.is_ena(), "{id:#x}");
            EnaDevice::probe(MockHal::new(), f).expect("probe");
        }
        let wrong_vendor = PciFunction {
            vendor_id: 0x8086,
            ..pci(true)
        };
        let wrong_device = PciFunction {
            device_id: 0x1234,
            ..pci(true)
        };
        assert!(!wrong_vendor.is_ena() && !wrong_device.is_ena());
    }

    #[test]
    fn attributes_follow_non_default_device_values() {
        let hal = MockHal::with_config(MockConfig {
            mac: [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee],
            mtu: 4000,
            max_queue_pairs: 6,
            max_queue_depth: 512,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal, pci(true)).expect("probe");
        assert_eq!(dev.mac(), [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]);
        assert_eq!(dev.mtu(), 4000);
        assert_eq!(dev.attributes().mac, dev.mac());
        assert_eq!(dev.attributes().max_mtu, 4000);
        assert_eq!(
            (
                dev.limits().max_pairs,
                dev.limits().max_tx_depth,
                dev.limits().max_rx_depth
            ),
            (6, 512, 512)
        );
        assert!(dev.queue_infos().iter().all(|q| q.tx.depth <= 512));
    }

    #[test]
    fn no_device_probe_does_not_touch_the_device() {
        let hal = MockHal::new();
        let other = PciFunction {
            device_id: 0x1234,
            ..pci(true)
        };
        assert!(matches!(
            EnaDevice::probe(hal.clone(), other),
            Err(EnaError::NoDevice)
        ));
        assert!(hal.admin_log().is_empty());
        assert_eq!(hal.live_queues(), (0, 0));
    }

    #[test]
    fn non_ena_function_is_no_device() {
        let hal = MockHal::new();
        let other = PciFunction {
            vendor_id: 0x8086,
            device_id: 0x1234,
            ..PciFunction::default()
        };
        assert!(matches!(
            EnaDevice::probe(hal, other),
            Err(EnaError::NoDevice)
        ));
    }

    #[test]
    fn every_step_reports_its_own_timeout() {
        for step in InitStep::ALL {
            let hal = MockHal::new();
            hal.stop_at(Some(step));
            let r = EnaDevice::probe(hal.clone(), pci(true));
            assert!(
                matches!(r, Err(EnaError::Timeout { step: s }) if s == step),
                "step {step:?}: {r:?}"
            );
        }
    }

    fn logged(hal: &MockHal, needle: &str) -> bool {
        hal.log_lines().iter().any(|l| l.contains(needle))
    }

    #[test]
    fn successful_probe_logs_versions_negotiation_and_summary() {
        let hal = MockHal::new();
        EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let lines = hal.log_lines();
        assert!(lines.iter().all(|l| l.starts_with("ena: ")), "{lines:#?}");
        for needle in [
            "probing ",
            "device version 0.10, controller version 1.0.0 impl 0x42",
            "CAPS ",
            "reset: in progress after",
            "admin queue: AQ ",
            "device attributes: ",
            "queue limits (",
            "LLQ offer: ",
            "queue pair 0: ",
            "RSS: hash function",
            "ready: MAC ",
        ] {
            assert!(lines.iter().any(|l| l.contains(needle)), "missing {needle:?} in {lines:#?}");
        }
    }

    #[test]
    fn host_queues_use_per_direction_cq_entries_and_host_attrs_are_accepted() {
        // Matches the Graviton device: no LLQ, so tx SQs live in host memory and need 8-byte
        // CQ entries; host info needs a valid `os_type`.
        let hal = MockHal::new();
        let dev = EnaDevice::probe(hal.clone(), pci(false)).expect("probe");
        for q in dev.queue_infos() {
            assert_eq!(q.tx.placement, Placement::Host);
            assert_eq!(q.tx.cq_entry_bytes, TX_CDESC_SIZE);
            assert_eq!(q.rx.cq_entry_bytes, RX_CDESC_BASE_SIZE);
        }
        assert!(hal.host_attr().is_some());
        assert!(!logged(&hal, "host attributes rejected"), "{:#?}", hal.log_lines());
    }

    #[test]
    fn rss_keeps_device_default_hash_when_not_configurable() {
        // Graviton: `RSS_HASH_FUNCTION` is absent from the feature bitmap, but the
        // indirection table is configurable.
        let hal = MockHal::with_config(MockConfig {
            rss_hash_configurable: false,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal.clone(), pci(false)).expect("probe");
        let rss = dev.rss().expect("indirection table configured");
        assert_eq!(rss.hash_function, None);
        assert!(!rss.table.is_empty());
        assert!(
            !hal.admin_log().iter().any(|c| c.feature == Some(feature::RSS_HASH_FUNCTION)),
            "an unsupported feature must not be requested"
        );
        assert!(logged(&hal, "device default hash"));
    }

    #[test]
    fn every_step_timeout_logs_its_cause() {
        let cases = [
            (InitStep::Probe, "probe: no readless response for VERSION"),
            (InitStep::Reset, "not cleared after"),
            (InitStep::AdminQueue, "admin queue: device not ready"),
            (InitStep::Features, "timed out after"),
            (InitStep::Llq, "(GET_FEATURE LLQ"),
            (InitStep::CreateQueues, "(CREATE_CQ depth"),
            (InitStep::Rss, "(GET_FEATURE RSS_HASH_FUNCTION"),
        ];
        assert_eq!(cases.len(), InitStep::ALL.len());
        for (step, needle) in cases {
            let hal = MockHal::new();
            hal.stop_at(Some(step));
            let _ = EnaDevice::probe(hal.clone(), pci(true));
            assert!(logged(&hal, needle), "step {step:?}: missing {needle:?} in {:#?}", hal.log_lines());
        }
    }

    #[test]
    fn admin_rejection_logs_opcode_feature_and_status() {
        let hal = MockHal::new();
        hal.inject_admin_error(
            admin::opcode::GET_FEATURE,
            Some(feature::DEVICE_ATTRIBUTES),
            admin::status::ILLEGAL_PARAMETER,
            1,
        );
        let _ = EnaDevice::probe(hal.clone(), pci(true));
        assert!(logged(&hal, "admin GET_FEATURE (opcode 8) id 0 failed: status 5 (illegal parameter)"));
        assert!(logged(&hal, "(GET_FEATURE DEVICE_ATTRIBUTES id 1 version 0)"));
    }

    #[test]
    fn reset_timeout_follows_caps() {
        let hal = MockHal::new();
        hal.stop_at(Some(InitStep::Reset));
        let _ = EnaDevice::probe(hal.clone(), pci(true));
        let ns = hal.now_ns();
        // CAPS advertises 3 x 100 ms, and the driver waits on the second poll for that long.
        assert!(ns >= 300_000_000, "gave up after {ns} ns");
        assert!(ns < 1_000_000_000, "waited {ns} ns");
    }

    #[test]
    fn required_command_rejection_is_a_device_error() {
        let hal = MockHal::new();
        hal.inject_admin_error(
            admin::opcode::GET_FEATURE,
            Some(feature::DEVICE_ATTRIBUTES),
            admin::status::UNKNOWN_ERROR,
            1,
        );
        assert!(matches!(
            EnaDevice::probe(hal, pci(true)),
            Err(EnaError::DeviceError {
                step: InitStep::Features,
                status: 6
            })
        ));
    }

    #[test]
    fn llq_choice_prefers_recommended_entry_and_rejects_unusable_offers() {
        let offer = LlqDesc {
            max_llq_num: 4,
            dev_llq_max_depth: 512,
            header_location_ctrl_supported: admin::LLQ_INLINE_HEADER,
            entry_size_ctrl_supported: admin::LLQ_ENTRY_SIZE_128B | admin::LLQ_ENTRY_SIZE_256B,
            entry_size_recommended: admin::LLQ_ENTRY_SIZE_128B as u8,
            desc_num_before_header_supported: admin::LLQ_NUM_DESCS_BEFORE_HEADER_1,
            descriptors_stride_ctrl_supported: admin::LLQ_SINGLE_DESC_PER_ENTRY,
            supported_modes: admin::LLQ_MODE_DEVICE_LLQ_BIT,
            ..LlqDesc::zeroed()
        };
        let set = choose_llq(&offer).expect("usable");
        let s = llq_settings(&set);
        assert_eq!(
            (
                s.entry_size,
                s.descs_before_header,
                s.multiple_descs_per_entry
            ),
            (128, 1, false)
        );
        let host_only = LlqDesc {
            supported_modes: admin::LLQ_MODE_HOST_LLQ_BIT,
            ..offer
        };
        assert!(choose_llq(&host_only).is_none());
        let no_header = LlqDesc {
            header_location_ctrl_supported: admin::LLQ_HEADER_RING,
            ..offer
        };
        assert!(choose_llq(&no_header).is_none());
    }

    #[test]
    fn floor_pow2_rounds_down() {
        assert_eq!(floor_pow2(0), 0);
        assert_eq!(floor_pow2(1), 1);
        assert_eq!(floor_pow2(300), 256);
        assert_eq!(floor_pow2(1024), 1024);
        assert_eq!(floor_pow2(u32::MAX), 1 << 15);
    }

    mod init_timeout_props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            // Feature: quack-unikernel, Property 3: Initialization timeout names the failing step
            /// **Validates: Requirements 4.6**
            #[test]
            fn timeout_names_the_failing_step(
                step_idx in 0usize..InitStep::ALL.len(),
                // At least two pairs, so the Rss step (skipped for a single pair) runs.
                pairs in 2u32..=8,
                depth_log2 in 4u32..=10,
                queue_ext in any::<bool>(),
                reset_100ms in 1u32..=5,
                cmd_100ms in 1u32..=5,
            ) {
                let step = InitStep::ALL[step_idx];
                let hal = MockHal::with_config(MockConfig {
                    max_queue_pairs: pairs,
                    max_queue_depth: 1 << depth_log2,
                    queue_ext,
                    reset_timeout_100ms: reset_100ms,
                    admin_cmd_timeout_100ms: cmd_100ms,
                    ..MockConfig::default()
                });
                hal.stop_at(Some(step));
                let r = EnaDevice::probe(hal, pci(true));
                prop_assert!(
                    matches!(r, Err(EnaError::Timeout { step: s }) if s == step),
                    "stopped at {:?}: {:?}", step, r.err()
                );
            }
        }
    }
}
