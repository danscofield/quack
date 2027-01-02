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

#[cfg(feature = "ena-probe")]
use crate::admin::IntrModerDesc;
use crate::admin::{
    self, AcqEntry, AenqFeatureDesc, AqCommonDesc, AqEntry, CreateCqCmd, CreateCqResp, CreateSqCmd,
    CreateSqResp, CtrlBuffInfo, DeviceAttr, FeatCmdHeader, FeatCommon, HostAttrDesc, HostInfo,
    LlqDesc, MemAddr, MtuDesc, QueueExtFeature, QueueFeature, RssHashFunction, RssHashInput,
    RssIndTable, RssIndTableEntry, feature, opcode,
};
use crate::diag::{DevSts, Mac, ena_log, feature_name, opcode_name, status_name};
use crate::hal::{DmaBuf, Hal};
use crate::io::{RX_CDESC_BASE_SIZE, RX_DESC_SIZE, TX_CDESC_SIZE, TX_DESC_SIZE};
use crate::msix::{Msix, MsixInfo, RouteError, RouteInfo};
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
// Host information sent in `SET_FEATURE(HOST_ATTR_CONFIG)`: what the Linux 3.0.0 driver sends
// (`ena_config_host_info`, `kernel/linux/ena/ena_netdev.c`; layout and feature bits in
// `ena_admin_defs.h` `struct ena_admin_host_info`). Run 5 of the ena-c7g-create-cq spec: on
// c7g.xlarge every `CREATE_CQ` failed with status 6 while the host info said DPDK, "quack" and
// features 0x12, and every bring-up that sent exactly this host info created all queues, whatever
// the other probe knobs were. Which field the device checks is not isolated, so all of them are
// kept together as the one default.
#[cfg(test)]
std::thread_local! {
    /// Send the pre-Run 5 DPDK-style host info instead of the default. Per test thread.
    static LEGACY_HOST_INFO: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}
/// `utsname()->release` as Linux sends it in `os_dist_str` (an Amazon Linux 2023 kernel).
const HOST_OS_DIST_STR: &[u8] = b"6.1.102-108.177.amzn2023.aarch64";
/// `utsname()->version`, sent in `kernel_ver_str` (32 bytes, 30 used).
const HOST_KERNEL_VER_STR: &[u8] = b"#1 SMP Tue Oct  1 12:00:00 UTC";
/// `LINUX_VERSION_CODE` for 6.1.102 (`6 << 16 | 1 << 8 | 102`).
const HOST_KERNEL_VER: u32 = 0x0006_0166;
/// `driver_version`: 3.0.0 (`DRV_MODULE_GEN_*`) with module type `'g'` in bits 31:24.
const HOST_DRIVER_VERSION: u32 = 3 | (b'g' as u32) << 24;
/// Completion queue entry size in 32-bit words for an SQ `direction`: the size of that
/// direction's completion descriptor, as `ena_com_init_io_cq` in Linux, FreeBSD and DPDK computes
/// it (2 for tx, 4 for rx, without extended completions). The admin header comment lists only 4
/// and 8. On t4g, a tx SQ bound to a 4-word CQ was rejected with status 6. On c7g the entry size
/// was not the cause of the `CREATE_CQ` rejection: with host attributes registered late, 2- and
/// 4-word tx CQs were both rejected (see the host info constants).
const fn cq_entry_words(direction: u8) -> u8 {
    if direction == admin::SQ_DIRECTION_TX {
        (TX_CDESC_SIZE / 4) as u8
    } else {
        (RX_CDESC_BASE_SIZE / 4) as u8
    }
}
/// `msix_vector` for a CQ when the function has no usable MSI-X capability. DPDK passes -1 for
/// its polled tx queues, with the interrupt-mode bit still set. On c7g, with MSI-X disabled,
/// clearing that bit or sending vector 0 or 1 instead did not change the status 6 rejection. With
/// MSI-X enabled, CQs carry a real vector (see `msix`).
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
    /// MSI target (the ITS `GITS_TRANSLATER` address) to program into the I/O vectors before
    /// `CREATE_CQ`, as Linux does by allocating its vectors first. `None` keeps them masked at
    /// the sink until [`EnaDevice::route_interrupts`].
    pub msi_address: Option<u64>,
}

impl Default for EnaConfig {
    fn default() -> Self {
        Self {
            queue_pairs: 4,
            queue_depth: 256,
            mtu: 9001,
            prefer_llq: true,
            msi_address: None,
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
    /// `DISABLE_META_CACHING` is enabled: every packet carries its own metadata descriptor.
    pub disable_meta_caching: bool,
    /// `LIMIT_TX_BURST` is enabled: at most this many entries may be written between two SQ
    /// doorbells. Zero means no limit.
    pub max_entries_in_tx_burst: u16,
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
pub(crate) struct AdminQueue {
    aq: DmaBuf,
    acq: DmaBuf,
    /// Kept allocated for the device; AENQ events are not consumed in poll mode.
    #[allow(dead_code)]
    aenq: DmaBuf,
    tail: u16,
    acq_head: u32,
    next_id: u16,
    timeout: Duration,
    /// Opcode and status of the last command the device completed with an error.
    failed: Option<(u8, u8)>,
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
                "admin {} (opcode {op}, command id {id}) timed out after {} ms: ACQ slot {cslot} phase {} \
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
                "admin {} (opcode {op}, command id {id}): completion carries {:#x}",
                opcode_name(op),
                common.command & admin::COMMAND_ID_MASK,
            );
            return Err(CmdError::Status(admin::status::UNKNOWN_ERROR));
        }
        if common.status != admin::status::SUCCESS {
            self.failed = Some((op, common.status));
            ena_log!(
                hal,
                "admin {} (opcode {op}, command id {id}) failed: status {} ({}), extended status {:#x}",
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
        // Linux (`ena_com_get_feature_ex`, `ena_com_set_hash_function`, ...), FreeBSD and DPDK mark
        // a control buffer with `CTRL_DATA_INDIRECT` alone (bit 2; they never set `CTRL_DATA`,
        // bit 1) and leave `select` at 0. Commands without a buffer keep `select` = current.
        let (flags, select, control_buffer) = match ctrl {
            Some((buf, len)) => (
                admin::AQ_FLAG_CTRL_DATA_INDIRECT,
                0,
                CtrlBuffInfo {
                    length: len as u32,
                    address: MemAddr::new(buf.phys),
                },
            ),
            None => (0, admin::FEAT_SELECT_CURRENT, CtrlBuffInfo::zeroed()),
        };
        FeatCmdHeader {
            aq_common_descriptor: AqCommonDesc {
                command_id: 0,
                opcode: op,
                flags,
            },
            control_buffer,
            feat_common: FeatCommon {
                flags: select,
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
        self.get_feature_ctrl(hal, id, version, None)
    }

    /// `GET_FEATURE` with an optional indirect control buffer the device fills in.
    fn get_feature_ctrl<H: Hal, T: Wire>(
        &mut self,
        hal: &H,
        id: u8,
        version: u8,
        ctrl: Option<(&DmaBuf, usize)>,
    ) -> Result<T, CmdError> {
        let hdr = Self::feature_header(opcode::GET_FEATURE, id, version, ctrl);
        let c = self.execute(hal, AqEntry::new(&hdr)).inspect_err(|_| {
            ena_log!(
                hal,
                "  (GET_FEATURE {}, feature id {id}, version {version})",
                feature_name(id)
            );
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
        self.set_feature_versioned(hal, id, 0, payload, ctrl)
    }

    fn set_feature_versioned<H: Hal, T: Wire>(
        &mut self,
        hal: &H,
        id: u8,
        version: u8,
        payload: &T,
        ctrl: Option<(&DmaBuf, usize)>,
    ) -> Result<(), CmdError> {
        let hdr = Self::feature_header(opcode::SET_FEATURE, id, version, ctrl);
        let e = AqEntry::new(&hdr).with_feature_payload(payload);
        self.execute(hal, e).map(|_| ()).inspect_err(|_| {
            ena_log!(hal, "  (SET_FEATURE {}, feature id {id})", feature_name(id));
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
    msix: Option<Msix>,
}

/// Where routed MSI-X messages go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsiTarget {
    /// The `GITS_TRANSLATER` register of a `GICv3` ITS; the message data is the `EventID`.
    Its { translater_pa: u64 },
}
/// Everything a bring-up produces besides the admin queue and the platform handle.
pub(crate) struct Configured {
    attrs: DeviceAttributes,
    limits: QueueLimits,
    llq: Option<LlqSettings>,
    queues: Vec<QueuePairInfo>,
    rss: Option<RssInfo>,
    io: Vec<QueueIo>,
    msix: Option<Msix>,
}

/// Behaviours of the c7g handshake that tests turn off one at a time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Switches {
    /// Enable MSI-X and pass vectors in `CREATE_CQ`.
    pub msix: bool,
    /// Enable the LLQ accel flags (`DISABLE_META_CACHING`, `LIMIT_TX_BURST`) the device offers.
    pub llq_accel: bool,
}

/// Driver behaviours the `ena-probe` matrix switches on, each taken from the Linux driver. All
/// off is the normal bring-up: nothing outside the `ena-probe` feature ever sets one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Knobs {
    /// Unmask the MSI-X table entries of the admin vector and the I/O vectors before the queues
    /// exist, as Linux does by requesting the IRQs first. The messages still go to the sink page.
    pub unmask: bool,
    /// Linux ring sizes: tx 512 with 256 B LLQ entries (else 1024), rx 1024, CQs the same size.
    pub depth: bool,
    /// `GET_FEATURE(LLQ)` with feature version 2, as Linux asks.
    pub llqv2: bool,
    /// The read-only `GET_FEATURE` calls Linux makes and quack skips: stateless offload, hardware
    /// hints and interrupt moderation.
    pub gets: bool,
    /// LLQ entries of 128 B instead of the recommended 256 B.
    pub entry128: bool,
}

impl Default for Switches {
    fn default() -> Self {
        Self {
            msix: true,
            llq_accel: true,
        }
    }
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
        Self::probe_inner(hal, pci, cfg, Switches::default())
    }

    /// [`EnaDevice::probe_with`] with the c7g-related behaviours switchable, so tests can show
    /// that a device that demands them rejects the driver without them.
    ///
    /// With the `ena-probe` feature, a `CREATE_CQ` failure triggers the retry matrix of
    /// `crate::probe` instead of failing at once.
    fn probe_inner(
        hal: H,
        pci: PciFunction,
        cfg: EnaConfig,
        switches: Switches,
    ) -> Result<Self, EnaError> {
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
        #[cfg(feature = "ena-probe")]
        {
            crate::probe::run(hal, pci, cfg, switches)
        }
        #[cfg(not(feature = "ena-probe"))]
        {
            step_probe(&hal)?;
            let caps = step_reset(&hal)?;
            let (admin, c) =
                Self::setup(&hal, pci, &cfg, switches, Knobs::default(), caps, &mut None)?;
            Ok(Self::assemble(hal, pci, admin, c))
        }
    }

    /// Everything after the reset: admin queue, features, LLQ, MSI-X, RSS, queues. `failed`
    /// receives the opcode and status of the command the device rejected, if that was the
    /// failure.
    pub(crate) fn setup(
        hal: &H,
        pci: PciFunction,
        cfg: &EnaConfig,
        switches: Switches,
        knobs: Knobs,
        caps: Caps,
        failed: &mut Option<(u8, u8)>,
    ) -> Result<(AdminQueue, Configured), EnaError> {
        let mut admin = step_admin_queue(hal, caps)?;
        let r = Self::configure(hal, &mut admin, pci, cfg, switches, knobs, &caps);
        *failed = admin.failed;
        Ok((admin, r?))
    }

    /// The device that [`EnaDevice::setup`] brought up.
    pub(crate) fn assemble(hal: H, pci: PciFunction, admin: AdminQueue, c: Configured) -> Self {
        Self {
            hal,
            pci,
            admin,
            attrs: c.attrs,
            limits: c.limits,
            llq: c.llq,
            queues: c.queues,
            rss: c.rss,
            io: c.io,
            msix: c.msix,
        }
    }

    fn configure(
        hal: &H,
        admin: &mut AdminQueue,
        pci: PciFunction,
        cfg: &EnaConfig,
        switches: Switches,
        knobs: Knobs,
        caps: &Caps,
    ) -> Result<Configured, EnaError> {
        let (attrs, limits) = step_features(hal, admin, pci, cfg, knobs)?;
        let llq = if cfg.prefer_llq && pci.has_llq_bar {
            step_llq(hal, admin, &attrs, switches.llq_accel, knobs)?
        } else {
            None
        };
        if knobs.gets {
            // Linux `ena_com_init_interrupt_moderation`, after the host side is set up.
            read_only_gets(
                hal,
                admin,
                attrs.supported_features,
                &[feature::INTERRUPT_MODERATION],
            )?;
        }
        // Linux enables MSI-X and the admin interrupt after the device is configured and before
        // any queue exists (`ena_enable_msix_and_set_admin_interrupts`).
        let msix = if switches.msix {
            Msix::enable(hal, pci)
        } else {
            None
        };
        enable_admin_interrupt(hal);
        let mut pairs = cfg
            .queue_pairs
            .clamp(1, MAX_QUEUE_PAIRS)
            .min(limits.max_pairs as usize);
        if let Some(m) = &msix {
            if pairs > m.max_pairs() {
                ena_log!(
                    hal,
                    "MSI-X: {} vector(s) serve {} queue pair(s) plus the admin vector; \
                     reducing {pairs} requested pair(s) to {}",
                    m.info().table_size,
                    m.max_pairs(),
                    m.max_pairs(),
                );
                pairs = m.max_pairs();
            }
            if knobs.unmask {
                // Linux has requested every I/O IRQ before `CREATE_CQ` (`ena_up`), which unmasks
                // its table entry. The entries keep pointing at the private sink page.
                m.unmask(hal, pairs + 1);
            }
            if let Some(address) = cfg.msi_address {
                // The device may read a CQ's MSI-X entry when the CQ is created, so the entry
                // must already hold the real target (Linux programs it before `ena_up`).
                match m.route_io_vectors(hal, pairs, address) {
                    Ok(()) => ena_log!(hal, "MSI-X: entries 1..={pairs} routed to {address:#x} before CREATE_CQ"),
                    Err(e) => ena_log!(hal, "MSI-X: early routing failed: {e:?}"),
                }
            }
        }
        // Linux sets the hash function in `ena_probe` (`ena_rss_init_default`) and FreeBSD before
        // `ena_up` creates the queues, so the device sees it before the first `CREATE_CQ`.
        let rss_hash = configure_rss_hash(hal, admin, caps, attrs.supported_features)?;
        configure_rss_input(hal, admin, caps, attrs.supported_features)?;
        let queues = step_create_queues(
            hal,
            admin,
            caps,
            cfg,
            &limits,
            llq,
            pairs,
            msix.as_ref(),
            knobs,
        )?;
        if let Some(m) = &msix {
            // A set bit would mean the device tried to raise a vector, which stays masked.
            ena_log!(hal, "MSI-X: PBA pending bits {:#010x}", m.pending(hal));
        }
        let rss = if queues.len() > 1 {
            step_rss(
                hal,
                admin,
                caps,
                attrs.supported_features,
                &queues,
                rss_hash,
            )?
        } else {
            None
        };
        set_mtu(hal, admin, cfg, &attrs)?;
        let io = queues
            .iter()
            .map(|q| QueueIo::build(hal, caps, q, llq.as_ref(), attrs.mtu))
            .collect::<Result<Vec<_>, _>>()
            .inspect_err(|e| ena_log!(hal, "queue setup failed (MTU {}): {e}", attrs.mtu))?;
        ena_log!(
            hal,
            "ready: MAC {}, MTU {}, {} queue pair(s), tx {}, RSS {}",
            Mac(attrs.mac),
            attrs.mtu,
            queues.len(),
            if llq.is_some() { "LLQ" } else { "host memory" },
            rss.as_ref().map_or("off", |_| "on"),
        );
        Ok(Configured {
            attrs,
            limits,
            llq,
            queues,
            rss,
            io,
            msix,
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

    /// MSI-X state: `None` when the function has no usable MSI-X capability.
    #[must_use]
    pub fn msix(&self) -> Option<&MsixInfo> {
        self.msix.as_ref().map(Msix::info)
    }

    /// Number of MSI-X table entries, 0 when the function has no usable MSI-X capability.
    #[must_use]
    pub fn msix_vectors(&self) -> u16 {
        self.msix.as_ref().map_or(0, |m| m.info().table_size)
    }
    /// Route the I/O vectors (entries `1..=pairs`) to `target` and unmask them, then let
    /// [`QueuePair::arm_interrupt`] write the CQ unmask register. On error every entry is masked
    /// at the sink again and arming stays a no-op.
    ///
    /// # Errors
    /// [`RouteError`] when MSI-X is missing, the table is too small, or a readback mismatches.
    pub fn route_interrupts(&mut self, target: MsiTarget) -> Result<RouteInfo, RouteError> {
        let MsiTarget::Its { translater_pa } = target;
        let msix = self.msix.as_ref().ok_or(RouteError::NoMsix)?;
        let pairs = self.io.len();
        msix.route_io_vectors(&self.hal, pairs, translater_pa)?;
        for io in &mut self.io {
            io.set_routed(true);
        }
        Ok(RouteInfo {
            vectors: pairs as u16,
            address: translater_pa,
        })
    }
    /// `ena-probe` only (open question Q3): read `intr_delay_resolution` with
    /// `GET_FEATURE(INTERRUPT_MODERATION)` and make [`QueuePair::arm_interrupt`] write Linux's
    /// initial intervals (20 us rx, 64 us tx, moderation update included) as Linux does on its
    /// first unmask. Returns the resolution, or `None` and leaves arming unchanged when the
    /// device does not advertise the feature or rejects the command. Off by default.
    ///
    /// # Errors
    /// `Timeout` when the admin queue does not answer.
    #[cfg(feature = "ena-probe")]
    pub fn use_linux_initial_moderation(&mut self) -> Result<Option<u16>, EnaError> {
        if !supports(self.attrs.supported_features, feature::INTERRUPT_MODERATION) {
            return Ok(None);
        }
        let res = match self.admin.get_feature::<H, IntrModerDesc>(
            &self.hal,
            feature::INTERRUPT_MODERATION,
            0,
        ) {
            Ok(d) => d.intr_delay_resolution,
            Err(CmdError::Status(_)) => return Ok(None),
            Err(CmdError::Timeout) => return Err(CmdError::Timeout.at(InitStep::Features)),
        };
        for io in &mut self.io {
            io.set_linux_moderation(Some(res));
        }
        Ok(Some(res))
    }
    /// Put every MSI-X entry back to masked at the sink and make arming a no-op again.
    pub fn unroute_interrupts(&mut self) {
        for io in &mut self.io {
            io.set_routed(false);
        }
        if let Some(m) = &self.msix {
            m.unroute(&self.hal);
        }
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

    /// Whether queue pair `idx` has its MSI-X vector routed to a message target.
    ///
    /// # Panics
    /// If `idx >= queue_pair_count()`.
    #[must_use]
    pub fn queue_interrupts_routed(&self, idx: usize) -> bool {
        self.io[idx].routed()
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
pub(crate) fn step_probe<H: Hal>(hal: &H) -> Result<(), EnaError> {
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
            ena_log!(
                hal,
                "probe: readless VERSION read returned all ones after {waited} ms"
            );
            Err(EnaError::Unsupported(
                "device returned all ones for the version register",
            ))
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
                (c & regs::CONTROLLER_VERSION_IMPL_ID_MASK)
                    >> regs::CONTROLLER_VERSION_IMPL_ID_SHIFT,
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
pub(crate) fn step_reset<H: Hal>(hal: &H) -> Result<Caps, EnaError> {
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
    // Admin completions are polled until the interrupt setup below: Linux masks the admin
    // interrupt right after `ena_com_admin_init` (`ena_com_set_admin_polling_mode(true)`).
    w(regs::INTR_MASK_OFF, ADMIN_INTR_MASKED);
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
        failed: None,
    })
}

/// `ENA_REGS_ADMIN_INTR_MASK`: written to `INTR_MASK` while the admin queue is polled.
const ADMIN_INTR_MASKED: u32 = 1;

/// Admin interrupt and AENQ doorbell, in the order of Linux
/// `ena_enable_msix_and_set_admin_interrupts`: `ena_com_set_admin_polling_mode(false)` clears
/// `INTR_MASK`, then `ena_com_admin_aenq_enable` hands every AENQ entry to the device. Linux has
/// the admin vector (vector 0) requested by now. Here it is masked in the MSI-X table (or MSI-X is
/// absent), so admin completions and AENQ events only set a pending bit and quack keeps polling.
fn enable_admin_interrupt<H: Hal>(hal: &H) {
    hal.mmio_write32(BAR_REGS, regs::INTR_MASK_OFF, 0);
    hal.barrier_write();
    hal.mmio_write32(BAR_REGS, regs::AENQ_HEAD_DB_OFF, u32::from(AENQ_DEPTH));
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

fn log_mtu<H: Hal>(hal: &H, mtu: u32, configured: u16, max_mtu: u32, features: u32) {
    ena_log!(
        hal,
        "MTU {mtu} (configured {configured}, device max {max_mtu}){}",
        if supports(features, feature::MTU) {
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
        if ext {
            "MAX_QUEUES_EXT"
        } else {
            "MAX_QUEUES_NUM"
        },
        limits.max_pairs,
        limits.max_tx_depth,
        limits.max_rx_depth,
    );
}

/// `SET_FEATURE(HOST_ATTR_CONFIG)` with Linux's host information, sent before
/// `GET_FEATURE(DEVICE_ATTRIBUTES)` as Linux, FreeBSD and DPDK all do. The device tailors its
/// answers to what the host declares here. Run 5 on c7g: Linux host info (see the constants
/// above) is what made `CREATE_CQ` succeed; DPDK-style info got status 6 on every attempt. Only a
/// timeout is fatal.
fn set_host_attributes<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    pci: PciFunction,
    cfg: &EnaConfig,
) -> Result<(), EnaError> {
    let page = alloc_dma_unchecked(hal, HOST_INFO_PAGE);
    let mut info = HostInfo::zeroed();
    info.os_type = admin::OS_TYPE_LINUX;
    info.os_dist_str[..HOST_OS_DIST_STR.len()].copy_from_slice(HOST_OS_DIST_STR);
    info.kernel_ver_str[..HOST_KERNEL_VER_STR.len()].copy_from_slice(HOST_KERNEL_VER_STR);
    info.kernel_ver = HOST_KERNEL_VER;
    info.driver_version = HOST_DRIVER_VERSION;
    info.ena_spec_version = 2 << 8;
    info.bdf = pci.bdf();
    info.num_cpus = u16::try_from(cfg.queue_pairs.clamp(1, MAX_QUEUE_PAIRS)).unwrap_or(1);
    info.driver_supported_features = admin::HOST_INFO_FEATURES_LINUX;
    #[cfg(test)]
    if LEGACY_HOST_INFO.with(core::cell::Cell::get) {
        // The host info quack sent before Run 5 (DPDK-style), for tests that show a device
        // demanding the Linux one rejects it.
        info.os_type = admin::OS_TYPE_DPDK;
        info.os_dist_str = [0; 128];
        info.os_dist_str[..5].copy_from_slice(b"quack");
        info.kernel_ver_str = [0; 32];
        info.kernel_ver_str[..5].copy_from_slice(b"quack");
        info.driver_version = 1 << 8;
        info.kernel_ver = info.driver_version;
        info.driver_supported_features =
            admin::HOST_INFO_RX_OFFSET | admin::HOST_INFO_RSS_CONFIGURABLE_FUNCTION_KEY;
    }
    dma_write(&page, &info);
    hal.barrier_write();
    let host_attr = HostAttrDesc {
        os_info_ba: MemAddr::new(page.phys),
        debug_ba: MemAddr::default(),
        debug_area_size: 0,
    };
    match adm.set_feature(hal, feature::HOST_ATTR_CONFIG, &host_attr, None) {
        Ok(()) => Ok(()),
        Err(CmdError::Status(s)) => {
            ena_log!(hal, "host attributes rejected (status {s}); continuing");
            Ok(())
        }
        Err(CmdError::Timeout) => Err(CmdError::Timeout.at(InitStep::Features)),
    }
}

/// `Features`: host attributes, device attributes, queue limits and AENQ groups. The MTU is
/// chosen here but set by [`set_mtu`] once the queues exist.
fn step_features<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    pci: PciFunction,
    cfg: &EnaConfig,
    knobs: Knobs,
) -> Result<(DeviceAttributes, QueueLimits), EnaError> {
    let step = InitStep::Features;
    let e = |c: CmdError| c.at(step);

    set_host_attributes(hal, adm, pci, cfg)?;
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

    let mtu = if cfg.mtu == 0 {
        return Err(EnaError::Unsupported("configured MTU is zero"));
    } else {
        u32::from(cfg.mtu).min(attr.max_mtu)
    };
    if mtu == 0 {
        return Err(EnaError::Unsupported("device reports a zero maximum MTU"));
    }

    if knobs.gets {
        // Linux `ena_com_get_dev_attr_feat`: offload and hardware hints right after the AENQ
        // configuration is read.
        read_only_gets(
            hal,
            adm,
            feats,
            &[feature::STATELESS_OFFLOAD_CONFIG, feature::HW_HINTS],
        )?;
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

/// `GET_FEATURE` for each of `ids` the device supports, discarding the answer. A rejected command
/// is logged and ignored; only a timeout fails.
fn read_only_gets<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    feats: u32,
    ids: &[u8],
) -> Result<(), EnaError> {
    for &id in ids.iter().filter(|&&id| supports(feats, id)) {
        match adm.get_feature::<H, MtuDesc>(hal, id, 0) {
            Ok(_) | Err(CmdError::Status(_)) => {}
            Err(CmdError::Timeout) => return Err(CmdError::Timeout.at(InitStep::Features)),
        }
    }
    Ok(())
}

/// `SET_FEATURE(MTU)` after queue creation and RSS, where Linux (`ena_up_complete`) and FreeBSD
/// send it. Failures are reported against `Features`, the step that chose the MTU.
fn set_mtu<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    cfg: &EnaConfig,
    attrs: &DeviceAttributes,
) -> Result<(), EnaError> {
    let mtu = u32::from(attrs.mtu);
    if supports(attrs.supported_features, feature::MTU) {
        adm.set_feature(hal, feature::MTU, &MtuDesc { mtu }, None)
            .map_err(|c| c.at(InitStep::Features))?;
    }
    log_mtu(hal, mtu, cfg.mtu, attrs.max_mtu, attrs.supported_features);
    Ok(())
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
///
/// Like `ena_com_set_llq` in Linux, FreeBSD and DPDK, the payload carries the four `*_enabled`
/// fields and the accel mode `enabled_flags`. The offer's limits and `supported` words are not
/// echoed back. Linux enables `DISABLE_META_CACHING | LIMIT_TX_BURST` unconditionally. Here a flag
/// is enabled only when the device supports it, `accel` is set, and the tx path can honour it:
/// the metadata descriptor and the packet descriptor must share the first LLQ entry, which needs
/// two descriptors before the header.
fn choose_llq(offer: &LlqDesc, accel: bool) -> Option<LlqDesc> {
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
    let mut flags = if accel {
        (offer.accel_mode[0] as u16)
            & (admin::LLQ_ACCEL_DISABLE_META_CACHING | admin::LLQ_ACCEL_LIMIT_TX_BURST)
    } else {
        0
    };
    if before < admin::LLQ_NUM_DESCS_BEFORE_HEADER_2 {
        flags &= !admin::LLQ_ACCEL_DISABLE_META_CACHING;
    }
    Some(LlqDesc {
        header_location_ctrl_enabled: header,
        entry_size_ctrl_enabled: entry,
        desc_num_before_header_enabled: before,
        descriptors_stride_ctrl_enabled: stride,
        // `ena_admin_accel_mode_set`: `enabled_flags` in the low half of the first word.
        accel_mode: [u32::from(flags), 0],
        ..LlqDesc::default()
    })
}

/// Layout in use after `choice` was accepted. With 256-byte entries the depth limit is the wide
/// LLQ depth, or half the normal depth when the device does not advertise one (Linux
/// `ena_calc_io_queue_size`).
fn llq_settings(choice: &LlqDesc, offer: &LlqDesc) -> LlqSettings {
    let entry_size = match choice.entry_size_ctrl_enabled {
        admin::LLQ_ENTRY_SIZE_128B => 128,
        admin::LLQ_ENTRY_SIZE_192B => 192,
        _ => 256,
    };
    let max_depth = match (entry_size, offer.dev_llq_max_wide_llq_depth) {
        (256, 0) => offer.dev_llq_max_depth / 2,
        (256, wide) => u32::from(wide),
        _ => offer.dev_llq_max_depth,
    };
    let flags = choice.accel_mode[0] as u16;
    // `dev_llq_max_tx_burst_size` is in bytes, in the upper half of the first accel word; Linux
    // divides it by the entry size (`ena_com_config_llq_info`). Zero means no limit. A burst
    // smaller than one entry still allows one entry per doorbell, which is the closest the
    // driver can get.
    let burst_bytes = offer.accel_mode[0] >> 16;
    let max_entries_in_tx_burst =
        if flags & admin::LLQ_ACCEL_LIMIT_TX_BURST != 0 && burst_bytes != 0 {
            (burst_bytes / u32::from(entry_size)).clamp(1, u32::from(u16::MAX)) as u16
        } else {
            0
        };
    LlqSettings {
        entry_size,
        descs_before_header: choice.desc_num_before_header_enabled as u8,
        multiple_descs_per_entry: choice.descriptors_stride_ctrl_enabled
            == admin::LLQ_MULTIPLE_DESCS_PER_ENTRY,
        max_queues: offer.max_llq_num,
        max_depth,
        disable_meta_caching: flags & admin::LLQ_ACCEL_DISABLE_META_CACHING != 0,
        max_entries_in_tx_burst,
    }
}

/// `Llq`: negotiate the LLQ layout. `Ok(None)` means host-memory submission queues.
fn step_llq<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    attrs: &DeviceAttributes,
    accel: bool,
    knobs: Knobs,
) -> Result<Option<LlqSettings>, EnaError> {
    let step = InitStep::Llq;
    if !supports(attrs.supported_features, feature::LLQ) {
        ena_log!(
            hal,
            "LLQ: feature not supported; using host-memory tx queues"
        );
        return Ok(None);
    }
    // Version 1 as FreeBSD and DPDK ask (Linux asks for 2). Version 0 gets the legacy layout,
    // without the recommended entry size, wide depth and accel mode fields.
    let query_version = if knobs.llqv2 {
        admin::LLQ_FEATURE_VERSION_2
    } else {
        admin::LLQ_FEATURE_VERSION_1
    };
    let offer: LlqDesc = match adm.get_feature(hal, feature::LLQ, query_version) {
        Ok(o) => o,
        Err(CmdError::Status(_)) => {
            ena_log!(
                hal,
                "LLQ: GET_FEATURE rejected; using host-memory tx queues"
            );
            return Ok(None);
        }
        Err(CmdError::Timeout) => return Err(CmdError::Timeout.at(step)),
    };
    ena_log!(
        hal,
        "LLQ offer: {} queue(s), depth {} (wide {}), header loc {:#x}, entry size {:#x} \
         (recommended {:#x}), descs before header {:#x}, stride {:#x}, modes {:#x}, version {}, \
         accel supported {:#x} (dev burst {} B, host burst {} B)",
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
        offer.accel_mode[0] & 0xffff,
        offer.accel_mode[0] >> 16,
        offer.accel_mode[1] & 0xffff,
    );
    let mut wanted = offer;
    if knobs.entry128 && offer.entry_size_ctrl_supported & admin::LLQ_ENTRY_SIZE_128B != 0 {
        wanted.entry_size_recommended = admin::LLQ_ENTRY_SIZE_128B as u8;
    }
    let Some(choice) = choose_llq(&wanted, accel) else {
        ena_log!(
            hal,
            "LLQ: no usable layout in the offer; using host-memory tx queues"
        );
        return Ok(None);
    };
    // The device's own `feature_version` goes back in the command, as Linux does.
    match adm.set_feature_versioned(hal, feature::LLQ, offer.feature_version, &choice, None) {
        Ok(()) => {
            let s = llq_settings(&choice, &offer);
            ena_log!(
                hal,
                "LLQ: entry {} B, {} desc(s) before header, {} descs per entry, max depth {}, \
                 accel enabled {:#x} (meta descriptor per packet {}, burst limit {} entries)",
                s.entry_size,
                s.descs_before_header,
                if s.multiple_descs_per_entry {
                    "multiple"
                } else {
                    "single"
                },
                s.max_depth,
                choice.accel_mode[0] & 0xffff,
                if s.disable_meta_caching { "yes" } else { "no" },
                s.max_entries_in_tx_burst,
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

/// Context logged when `CREATE_CQ` fails.
#[derive(Clone, Copy)]
struct CqDiag {
    direction: u8,
    queue: usize,
    depth_limit: u32,
    /// `msix_vector` to send: a vector of the enabled table, or [`NO_MSIX_VECTOR`].
    msix_vector: u32,
}
fn create_cq<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    depth: u16,
    entry_words: u8,
    diag: CqDiag,
) -> Result<(CreateCqResp, DmaBuf), EnaError> {
    let step = InitStep::CreateQueues;
    let entry_bytes = usize::from(entry_words) * 4;
    let ring = alloc_dma(hal, caps, usize::from(depth) * entry_bytes, 4096)?;
    // Like `ena_com_create_io_cq` (Linux, FreeBSD and DPDK): interrupt mode is always set. The
    // vector is the queue pair's MSI-X vector (`ENA_IO_IRQ_IDX`), shared by its tx and rx CQ; a
    // function without MSI-X passes -1 as DPDK does for polled queues. Quack never unmasks the
    // vector or writes the CQ interrupt unmask register, so no interrupt is delivered.
    let cmd = CreateCqCmd {
        aq_common_descriptor: AqCommonDesc {
            command_id: 0,
            opcode: opcode::CREATE_CQ,
            flags: 0,
        },
        cq_caps_1: admin::CQ_CAPS_1_INTERRUPT_MODE_ENABLED,
        cq_caps_2: entry_words & admin::CQ_CAPS_2_ENTRY_SIZE_WORDS_MASK,
        cq_depth: depth,
        msix_vector: diag.msix_vector,
        cq_ba: MemAddr::new(ring.phys),
    };
    let resp = adm
        .execute(hal, AqEntry::new(&cmd))
        .map_err(|c| {
            ena_log!(
                hal,
                "  (CREATE_CQ dir {} queue {} cq_caps_1 {:#04x} cq_caps_2 {:#04x} msix {:#x} \
                 depth {depth} (device limit {}) entry {entry_words} words ring {:#x})",
                if diag.direction == admin::SQ_DIRECTION_TX {
                    "tx"
                } else {
                    "rx"
                },
                diag.queue,
                cmd.cq_caps_1,
                cmd.cq_caps_2,
                cmd.msix_vector,
                diag.depth_limit,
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
    queue: usize,
    depth_limit: u32,
    msix_vector: u32,
) -> Result<RingInfo, EnaError> {
    let step = InitStep::CreateQueues;
    let cq_words = cq_entry_words(direction);
    let (cq, cq_ring) = create_cq(
        hal,
        adm,
        caps,
        depth,
        cq_words,
        CqDiag {
            direction,
            queue,
            depth_limit,
            msix_vector,
        },
    )?;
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
    msix: Option<&Msix>,
    knobs: Knobs,
) -> Result<Vec<QueuePairInfo>, EnaError> {
    // Linux asks 1024 entries for rx and tx (`ENA_DEFAULT_RING_SIZE`), 512 for tx with wide LLQ
    // (`ENA_DEFAULT_WIDE_LLQ_RING_SIZE`), then clamps to the device limits.
    let want_rx = if knobs.depth {
        1024
    } else {
        u32::from(cfg.queue_depth)
    };
    let rx_depth = floor_pow2(want_rx.min(limits.max_rx_depth));
    let mut out = Vec::with_capacity(pairs);
    for i in 0..pairs {
        let llq_here = llq.filter(|l| (i as u64) < u64::from(l.max_queues));
        let want = if !knobs.depth {
            u32::from(cfg.queue_depth)
        } else if llq_here.is_some_and(|l| l.entry_size == 256) {
            512
        } else {
            1024
        };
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
        let vector = msix.map_or(NO_MSIX_VECTOR, |m| m.vector_for_pair(i));
        let tx = make_ring(
            hal,
            adm,
            caps,
            admin::SQ_DIRECTION_TX,
            placement,
            tx_depth,
            i,
            tx_max,
            vector,
        )?;
        let rx = make_ring(
            hal,
            adm,
            caps,
            admin::SQ_DIRECTION_RX,
            Placement::Host,
            rx_depth,
            i,
            limits.max_rx_depth,
            vector,
        )?;
        ena_log!(
            hal,
            "queue pair {i}: MSI-X vector {vector:#x}, tx SQ {} CQ {} depth {} {:?} (SQ db {:#x}, \
             CQ head db {:#x}), rx SQ {} CQ {} depth {} (SQ db {:#x}, CQ head db {:#x}, \
             unmask {:#x})",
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
    hash: Option<u32>,
) -> Result<Option<RssInfo>, EnaError> {
    let step = InitStep::Rss;
    let e = |c: CmdError| c.at(step);

    if !supports(feats, feature::RSS_INDIRECTION_TABLE_CONFIG) {
        ena_log!(
            hal,
            "RSS: indirection table not configurable; device default spreading"
        );
        return Ok(None);
    }
    let tbl: RssIndTable = match adm.get_feature(hal, feature::RSS_INDIRECTION_TABLE_CONFIG, 0) {
        Ok(t) => t,
        Err(CmdError::Status(admin::status::UNSUPPORTED_OPCODE)) => {
            ena_log!(
                hal,
                "RSS: indirection table unsupported; device default spreading"
            );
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

/// Standard 40-byte Toeplitz key (Microsoft RSS verification key). Linux fills the hash key
/// buffer with a random key (`netdev_rss_key_fill`) and `key_parts` 10 before the first `GET`.
/// On c7g the device leaves the buffer as the driver wrote it, so the `SET` below installs this key.
const DEFAULT_RSS_KEY: [u8; 40] = [
    0x6d, 0x5a, 0x56, 0xda, 0x25, 0x5b, 0x0e, 0xc2, 0x41, 0x67, 0x25, 0x3d, 0x43, 0xa3, 0x8f, 0xb0,
    0xd0, 0xca, 0x2b, 0xcb, 0xae, 0x7b, 0x30, 0xb4, 0x77, 0xcb, 0x2d, 0xa3, 0x80, 0x30, 0xf2, 0x0c,
    0x6a, 0x42, 0xb7, 0x3b, 0xbe, 0xac, 0x01, 0xfa,
];

/// Selects Toeplitz (or CRC32) when the device lets the driver choose; `None` means the device
/// keeps its default hash.
///
/// Mirrors `ena_com_fill_hash_function` and `ena_com_set_hash_function` as Linux
/// (`ena_rss_init_default`) and FreeBSD call them before any queue exists: `GET_FEATURE` with the
/// 48-byte hash key control buffer, `GET_FEATURE` without it (the "is the function supported"
/// check), then `SET_FEATURE` with the key buffer from the first `GET`. `SET_FEATURE` carries
/// only `selected_func` (bit `1 << f`) and `init_val`; `supported_func` stays 0. The control
/// buffer is flagged `CTRL_DATA_INDIRECT` only. Devices only advertise the feature when the host
/// information declares `RSS_CONFIGURABLE_FUNCTION_KEY`.
///
/// Like Linux (`rc != -EOPNOTSUPP` is the only fatal case there, but the hash is an optimisation
/// and must never block queue creation), a rejected command is logged and the device keeps its
/// default hash. Only a timeout fails the step.
fn configure_rss_hash<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    feats: u32,
) -> Result<Option<u32>, EnaError> {
    if !supports(feats, feature::RSS_HASH_FUNCTION) {
        ena_log!(
            hal,
            "RSS: hash function not configurable; device default hash"
        );
        return Ok(None);
    }
    let key = alloc_dma(hal, caps, 4096, 4096)?;
    // `ena_admin_feature_rss_flow_hash_control`: key_parts, reserved, key[10].
    let mut init = [0u8; admin::RSS_HASH_KEY_LEN];
    init[0..4].copy_from_slice(&(admin::RSS_KEY_PARTS as u32).to_le_bytes());
    init[8..].copy_from_slice(&DEFAULT_RSS_KEY);
    // SAFETY: `key` is a live 4096-byte allocation owned by the driver; `init` is 48 bytes.
    unsafe { core::ptr::copy_nonoverlapping(init.as_ptr(), key.virt, init.len()) };
    let ctrl = Some((&key, admin::RSS_HASH_KEY_LEN));
    let rejected = |c: CmdError| match c {
        CmdError::Timeout => Err(CmdError::Timeout.at(InitStep::Rss)),
        CmdError::Status(st) => {
            ena_log!(
                hal,
                "RSS: hash function rejected (status {st}); device default hash"
            );
            Ok(None)
        }
    };
    let func: RssHashFunction = match adm.get_feature_ctrl(hal, feature::RSS_HASH_FUNCTION, 0, ctrl)
    {
        Ok(f) => f,
        Err(c) => return rejected(c),
    };
    {
        // The SET below sends this buffer back as the key. A device may replace it during the
        // GET (c7g does not), so log what the buffer holds now: the key the device will use.
        // Flow-to-queue placement can then be checked offline.
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let mut got = [0u8; admin::RSS_HASH_KEY_LEN];
        // SAFETY: `key` is a live 4096-byte allocation owned by the driver.
        unsafe { core::ptr::copy_nonoverlapping(key.virt, got.as_mut_ptr(), got.len()) };
        let parts = u32::from_le_bytes([got[0], got[1], got[2], got[3]]);
        ena_log!(hal, "RSS: hash key ({parts} parts) {}", Hex(&got[8..]));
    }
    let Some(hash) = [admin::HASH_TOEPLITZ, admin::HASH_CRC32]
        .into_iter()
        .find(|f| func.supported_func & (1 << f) != 0)
    else {
        ena_log!(
            hal,
            "RSS: no supported hash function (mask {:#x}); device default hash",
            func.supported_func
        );
        return Ok(None);
    };
    // `ena_com_set_hash_function` re-reads the feature without a buffer before the SET.
    if let Err(c) = adm.get_feature::<H, RssHashFunction>(hal, feature::RSS_HASH_FUNCTION, 0) {
        return rejected(c);
    }
    if let Err(c) = adm.set_feature(
        hal,
        feature::RSS_HASH_FUNCTION,
        &RssHashFunction {
            supported_func: 0,
            selected_func: 1 << hash,
            // Linux (`ena_rss_init_default`) passes 0xFFFFFFFF.
            init_val: u32::MAX,
        },
        ctrl,
    ) {
        return rejected(c);
    }
    ena_log!(
        hal,
        "RSS: hash function {} (supported {:#x})",
        HashName(Some(hash)),
        func.supported_func,
    );
    Ok(Some(hash))
}

/// Hash fields Linux selects per protocol (`ena_com_set_default_hash_ctrl`).
const LINUX_HASH_FIELDS: [(usize, u16); 8] = {
    use admin::rss_field::{L2_DA, L2_SA, L3_DA, L3_SA, L4_DP, L4_SP};
    use admin::rss_proto::{IP4, IP4_FRAG, IP6, NOT_IP, TCP4, TCP6, UDP4, UDP6};
    const L34: u16 = L3_SA | L3_DA | L4_DP | L4_SP;
    const L3: u16 = L3_SA | L3_DA;
    [
        (TCP4, L34),
        (UDP4, L34),
        (TCP6, L34),
        (UDP6, L34),
        (IP4, L3),
        (IP6, L3),
        (IP4_FRAG, L3),
        (NOT_IP, L2_DA | L2_SA),
    ]
};

/// Selects which header fields feed the RSS hash, as Linux does before any queue exists
/// (`ena_com_set_default_hash_ctrl`): addresses and ports for TCP and UDP, addresses for other
/// IP traffic, with L3 and L4 sorting enabled. Without it the device default decides, which may
/// leave the ports out and put every flow of one client on one queue.
///
/// `GET_FEATURE` fills the control buffer with the supported and current fields. The current
/// UDP and TCP fields are logged. When the device supports every field Linux selects, the
/// selection is written back with `SET_FEATURE`. A missing feature, an unsupported field, or a
/// rejected command leaves the device default and is not an error. Only a timeout fails the step.
fn configure_rss_input<H: Hal>(
    hal: &H,
    adm: &mut AdminQueue,
    caps: &Caps,
    feats: u32,
) -> Result<(), EnaError> {
    use admin::rss_proto::{NUM, TCP4, UDP4};
    if !supports(feats, feature::RSS_HASH_INPUT) {
        ena_log!(hal, "RSS: hash input not configurable; device default fields");
        return Ok(());
    }
    let buf = alloc_dma(hal, caps, 4096, 4096)?;
    let ctrl = Some((&buf, admin::RSS_HASH_CTRL_LEN));
    let rejected = |what: &str, c: CmdError| match c {
        CmdError::Timeout => Err(CmdError::Timeout.at(InitStep::Rss)),
        CmdError::Status(st) => {
            ena_log!(hal, "RSS: hash input {what} rejected (status {st}); device default fields");
            Ok(())
        }
    };
    if let Err(c) = adm.get_feature_ctrl::<H, RssHashInput>(hal, feature::RSS_HASH_INPUT, 0, ctrl) {
        return rejected("query", c);
    }
    // The completion was observed; order the device's buffer writes before reading them.
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    // SAFETY: `buf` is a live 4096-byte allocation owned by the driver; the control buffer is
    // `RSS_HASH_CTRL_LEN` (256) bytes at its start.
    let raw = unsafe { core::slice::from_raw_parts_mut(buf.virt, admin::RSS_HASH_CTRL_LEN) };
    let field = |raw: &[u8], array: usize, proto: usize| {
        let at = (array * NUM + proto) * 4;
        u16::from_le_bytes([raw[at], raw[at + 1]])
    };
    let (supported, selected) = (0, 1);
    ena_log!(
        hal,
        "RSS: device hash fields udp4 {:#x} tcp4 {:#x} (supported udp4 {:#x} tcp4 {:#x})",
        field(raw, selected, UDP4),
        field(raw, selected, TCP4),
        field(raw, supported, UDP4),
        field(raw, supported, TCP4),
    );
    if let Some(&(proto, want)) = LINUX_HASH_FIELDS
        .iter()
        .find(|&&(p, f)| f & !field(raw, supported, p) != 0)
    {
        ena_log!(
            hal,
            "RSS: hash fields {want:#x} not supported for proto {proto} (supported {:#x}); \
             device default fields",
            field(raw, supported, proto)
        );
        return Ok(());
    }
    for (proto, fields) in LINUX_HASH_FIELDS {
        let at = (selected * NUM + proto) * 4;
        raw[at..at + 2].copy_from_slice(&fields.to_le_bytes());
    }
    hal.barrier_write();
    let payload = RssHashInput {
        supported_input_sort: 0,
        enabled_input_sort: admin::RSS_INPUT_L3_SORT | admin::RSS_INPUT_L4_SORT,
    };
    if let Err(c) = adm.set_feature(hal, feature::RSS_HASH_INPUT, &payload, ctrl) {
        return rejected("set", c);
    }
    ena_log!(
        hal,
        "RSS: hash fields udp4 {:#x} tcp4 {:#x} (addresses and ports), L3 and L4 sort",
        field(raw, selected, UDP4),
        field(raw, selected, TCP4),
    );
    Ok(())
}

/// Bytes as lowercase hex for log lines.
struct Hex<'a>(&'a [u8]);
impl core::fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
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

    /// Bug condition (ena-c7g-create-cq): a c7g-class device rejects every `CREATE_CQ` with
    /// status 6 unless the host sent Linux host info (measured, Run 5) and followed the reference
    /// handshake (unproven). Descriptor hypotheses were ruled out on hardware and removed.
    fn probe_with_c7g_rule(
        rule: crate::mock::C7gCqRule,
    ) -> (MockHal, Result<EnaDevice<MockHal>, EnaError>) {
        let hal = MockHal::with_config(c7g_config(rule));
        let r = EnaDevice::probe(hal.clone(), pci(true));
        (hal, r)
    }

    /// What the c7g.xlarge console showed: LLQ v1 with accel flags 0x3 and a 512 B device burst,
    /// 256 B entries recommended, and an MSI-X table.
    fn c7g_config(rule: crate::mock::C7gCqRule) -> MockConfig {
        MockConfig {
            c7g_cq_rule: Some(rule),
            llq_accel: admin::LLQ_ACCEL_DISABLE_META_CACHING | admin::LLQ_ACCEL_LIMIT_TX_BURST,
            llq_dev_burst_bytes: 512,
            ..MockConfig::default()
        }
    }

    fn probe_c7g_with(switches: Switches) -> Result<EnaDevice<MockHal>, EnaError> {
        let hal = MockHal::with_config(c7g_config(crate::mock::C7gCqRule::ReferenceHandshake));
        EnaDevice::probe_inner(hal, pci(true), EnaConfig::default(), switches)
    }

    /// The c7g rule needs both MSI-X (enabled, a vector per CQ, interrupt mode) and the LLQ accel
    /// flags: a driver without either is rejected with status 6 at the first `CREATE_CQ`.
    #[test]
    fn c7g_rejects_the_old_dpdk_style_host_info() {
        LEGACY_HOST_INFO.with(|c| c.set(true));
        let (hal, r) = probe_with_c7g_rule(crate::mock::C7gCqRule::ReferenceHandshake);
        LEGACY_HOST_INFO.with(|c| c.set(false));
        assert_eq!(hal.host_info().expect("sent").os_type, admin::OS_TYPE_DPDK);
        assert_eq!(
            r.err(),
            Some(EnaError::DeviceError {
                step: InitStep::CreateQueues,
                status: u32::from(admin::status::UNKNOWN_ERROR),
            })
        );
    }
    #[test]
    fn c7g_needs_both_msix_and_llq_accel() {
        assert!(probe_c7g_with(Switches::default()).is_ok());
        let rejected = EnaError::DeviceError {
            step: InitStep::CreateQueues,
            status: u32::from(admin::status::UNKNOWN_ERROR),
        };
        for switches in [
            Switches {
                msix: false,
                ..Switches::default()
            },
            Switches {
                llq_accel: false,
                ..Switches::default()
            },
            Switches {
                msix: false,
                llq_accel: false,
            },
        ] {
            assert_eq!(
                probe_c7g_with(switches).err(),
                Some(rejected),
                "{switches:?}"
            );
        }
    }

    #[test]
    fn msix_enabled_with_every_entry_masked_before_the_first_cq() {
        let (hal, r) = probe_with_c7g_rule(crate::mock::C7gCqRule::ReferenceHandshake);
        let dev = r.expect("probe");
        let info = dev.msix().expect("MSI-X enabled");
        assert_eq!(info.table_size, 32);
        assert_eq!(
            (info.table_bar, info.table_offset),
            (crate::mock::MSIX_BAR, 0)
        );
        assert_eq!(info.pba_offset as usize, crate::mock::MSIX_PBA_OFFSET);
        let st = hal.msix_state().expect("capability");
        assert!(st.enabled, "MSI-X Enable set");
        assert!(
            !st.function_mask,
            "function mask cleared after the table is written, as Linux"
        );
        assert_eq!(st.table.len(), 32);
        let sink = dev.msix.as_ref().expect("state").sink().phys;
        for (i, e) in st.table.iter().enumerate() {
            assert_eq!(e.control & 1, 1, "entry {i} masked");
            assert_eq!(
                e.address, sink,
                "entry {i} targets the private sink page, not the GIC"
            );
            assert_eq!(e.data, i as u32);
        }
        // INTx off, the other command bits untouched.
        assert_eq!(
            hal.pci_command(),
            0x0016 | crate::mock::PCI_COMMAND_INTX_DISABLE
        );
        // Nothing was delivered or became pending.
        assert_eq!(dev.msix.as_ref().expect("state").pending(dev.hal()), 0);
        assert!(logged(
            &hal,
            "MSI-X: capability at 0x50, 32 vector(s), table BAR1+0x0, PBA BAR1+0x1000"
        ));
        assert!(logged(&hal, "all entries masked"));
    }

    #[test]
    fn route_and_unroute_interrupts() {
        let hal = MockHal::new();
        let mut dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let pairs = dev.queue_pair_count();
        assert_eq!(dev.msix_vectors(), 32);
        assert!(!dev.queue_pair(0).interrupts_routed());
        let sink = dev.msix.as_ref().expect("state").sink().phys;
        let target = MsiTarget::Its {
            translater_pa: 0x0808_0040,
        };
        let r = dev.route_interrupts(target).expect("route");
        assert_eq!((r.vectors as usize, r.address), (pairs, 0x0808_0040));
        let st = hal.msix_state().expect("cap");
        for (i, e) in st.table.iter().enumerate() {
            assert_eq!(e.data, i as u32);
            if (1..=pairs).contains(&i) {
                assert_eq!((e.address, e.control & 1), (0x0808_0040, 0), "entry {i}");
            } else {
                assert_eq!((e.address, e.control & 1), (sink, 1), "entry {i}");
            }
        }
        assert!(dev.queue_pair(0).interrupts_routed());
        dev.unroute_interrupts();
        assert!(!dev.queue_pair(0).interrupts_routed());
        let st = hal.msix_state().expect("cap");
        assert!(
            st.table
                .iter()
                .all(|e| e.address == sink && e.control & 1 == 1)
        );
    }
    #[test]
    fn route_fails_when_table_is_too_small() {
        let hal = MockHal::with_config(MockConfig {
            msix_table_size: 1,
            ..MockConfig::default()
        });
        let mut dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let err = dev
            .route_interrupts(MsiTarget::Its {
                translater_pa: 0x1000,
            })
            .unwrap_err();
        assert!(matches!(err, RouteError::TooFewVectors { .. }));
        assert!(!dev.queue_pair(0).interrupts_routed());
        assert!(
            hal.msix_state()
                .expect("cap")
                .table
                .iter()
                .all(|e| e.control & 1 == 1)
        );
    }
    #[test]
    fn cq_vectors_follow_linux_pair_mapping_with_interrupt_mode() {
        let hal = MockHal::new();
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert_eq!(dev.queue_pair_count(), 4);
        let cmds = hal.create_cq_cmds();
        assert_eq!(cmds.len(), 8);
        for (i, c) in cmds.iter().enumerate() {
            assert_eq!(c.cq_caps_1, admin::CQ_CAPS_1_INTERRUPT_MODE_ENABLED);
            // tx and rx CQ of pair `p` share vector `p + 1`; vector 0 stays with the admin queue.
            assert_eq!(c.msix_vector, (i / 2 + 1) as u32, "CQ {i}");
        }
        // Quack never unmasks a vector: the table stays masked after queue creation.
        assert!(
            hal.msix_state()
                .expect("cap")
                .table
                .iter()
                .all(|e| e.control & 1 == 1)
        );
    }

    #[test]
    fn queue_pairs_are_reduced_to_the_msix_table() {
        // 3 vectors: the admin vector and two for I/O.
        let hal = MockHal::with_config(MockConfig {
            msix_table_size: 3,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert_eq!(dev.queue_pair_count(), 2);
        assert!(logged(&hal, "reducing 4 requested pair(s) to 2"));
        let vectors: Vec<u32> = hal.create_cq_cmds().iter().map(|c| c.msix_vector).collect();
        assert_eq!(vectors, [1, 1, 2, 2]);
        // A single-entry table: one pair shares vector 0.
        let hal = MockHal::with_config(MockConfig {
            msix_table_size: 1,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert_eq!(dev.queue_pair_count(), 1);
        assert!(hal.create_cq_cmds().iter().all(|c| c.msix_vector == 0));
    }

    #[test]
    fn without_msix_capability_cqs_keep_vector_minus_one() {
        let hal = MockHal::with_config(MockConfig {
            msix_table_size: 0,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert!(dev.msix().is_none());
        assert_eq!(dev.queue_pair_count(), 4);
        assert!(
            hal.create_cq_cmds()
                .iter()
                .all(|c| c.msix_vector == NO_MSIX_VECTOR)
        );
        assert!(logged(&hal, "MSI-X: unavailable (no MSI-X capability)"));
        assert_eq!(hal.pci_command(), 0x0016, "INTx untouched without MSI-X");
    }

    /// Linux order: admin interrupt masked (polling) after the admin queue exists, then, once
    /// MSI-X is enabled and before any queue exists, `INTR_MASK` cleared and the AENQ handed over.
    #[test]
    fn admin_interrupt_follows_linux_order() {
        let hal = MockHal::new();
        let _dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let w = hal.admin_intr_writes();
        assert_eq!(
            w,
            [
                (regs::INTR_MASK_OFF, 1, 0),
                (regs::INTR_MASK_OFF, 0, 0),
                (regs::AENQ_HEAD_DB_OFF, u32::from(AENQ_DEPTH), 0),
            ]
        );
        let log = hal.admin_log();
        let aenq = log
            .iter()
            .position(|e| {
                e.opcode == admin::opcode::SET_FEATURE && e.feature == Some(feature::AENQ_CONFIG)
            })
            .expect("AENQ configured");
        let cq = log
            .iter()
            .position(|e| e.opcode == admin::opcode::CREATE_CQ)
            .expect("CQ");
        assert!(aenq < cq);
    }

    #[test]
    fn llq_accel_flags_are_requested_when_supported() {
        let (hal, r) = probe_with_c7g_rule(crate::mock::C7gCqRule::ReferenceHandshake);
        let dev = r.expect("probe");
        let en = hal.llq_enabled().expect("LLQ set");
        assert_eq!(
            en.accel_mode[0],
            u32::from(admin::LLQ_ACCEL_DISABLE_META_CACHING | admin::LLQ_ACCEL_LIMIT_TX_BURST)
        );
        let l = dev.llq().expect("LLQ");
        assert!(l.disable_meta_caching);
        // 512 B device burst over 256 B entries.
        assert_eq!((l.entry_size, l.max_entries_in_tx_burst), (256, 2));
        // A device without accel support gets none, and host-memory tx never sees them.
        let hal = MockHal::new();
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert_eq!(hal.llq_enabled().expect("LLQ").accel_mode, [0, 0]);
        let l = dev.llq().expect("LLQ");
        assert!(!l.disable_meta_caching && l.max_entries_in_tx_burst == 0);
        let hal = MockHal::with_config(MockConfig {
            llq_supported: false,
            ..c7g_config(crate::mock::C7gCqRule::ReferenceHandshake)
        });
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert!(dev.llq().is_none() && hal.llq_enabled().is_none());
    }

    #[test]
    fn accel_choice_follows_support_and_layout() {
        let mut offer = LlqDesc {
            max_llq_num: 4,
            dev_llq_max_depth: 512,
            header_location_ctrl_supported: admin::LLQ_INLINE_HEADER,
            entry_size_ctrl_supported: admin::LLQ_ENTRY_SIZE_256B,
            entry_size_recommended: admin::LLQ_ENTRY_SIZE_256B as u8,
            desc_num_before_header_supported: admin::LLQ_NUM_DESCS_BEFORE_HEADER_2,
            descriptors_stride_ctrl_supported: admin::LLQ_MULTIPLE_DESCS_PER_ENTRY,
            accel_mode: [0x3 | 512 << 16, 0],
            ..LlqDesc::default()
        };
        let both =
            u32::from(admin::LLQ_ACCEL_DISABLE_META_CACHING | admin::LLQ_ACCEL_LIMIT_TX_BURST);
        assert_eq!(
            choose_llq(&offer, true).expect("usable").accel_mode,
            [both, 0]
        );
        assert_eq!(
            choose_llq(&offer, false).expect("usable").accel_mode,
            [0, 0]
        );
        // Only the supported flags are enabled.
        offer.accel_mode[0] = u32::from(admin::LLQ_ACCEL_LIMIT_TX_BURST) | 512 << 16;
        let c = choose_llq(&offer, true).expect("usable");
        assert_eq!(c.accel_mode[0], u32::from(admin::LLQ_ACCEL_LIMIT_TX_BURST));
        let s = llq_settings(&c, &offer);
        assert!(!s.disable_meta_caching);
        assert_eq!(s.max_entries_in_tx_burst, 2);
        // One descriptor before the header cannot hold the metadata descriptor and the packet
        // descriptor in the first entry, so the metadata flag is not enabled.
        offer.accel_mode[0] = 0x3 | 512 << 16;
        offer.desc_num_before_header_supported = admin::LLQ_NUM_DESCS_BEFORE_HEADER_1;
        let c = choose_llq(&offer, true).expect("usable");
        assert_eq!(c.accel_mode[0], u32::from(admin::LLQ_ACCEL_LIMIT_TX_BURST));
        // A zero burst size means no limit; a burst under one entry still allows one entry.
        offer.accel_mode[0] = 0x3;
        let s = llq_settings(&choose_llq(&offer, true).expect("usable"), &offer);
        assert_eq!(s.max_entries_in_tx_burst, 0);
        offer.accel_mode[0] = 0x3 | 100 << 16;
        let s = llq_settings(&choose_llq(&offer, true).expect("usable"), &offer);
        assert_eq!(s.max_entries_in_tx_burst, 1);
    }

    /// Host info bytes the driver sends by default: Linux 3.0.0's (`ena_config_host_info`).
    #[test]
    fn default_host_info_is_the_linux_one() {
        let hal = MockHal::new();
        let _dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let info = hal.host_info().expect("host info");
        assert_eq!(info.os_type, admin::OS_TYPE_LINUX);
        assert_eq!(info.kernel_ver, 0x0006_0166);
        assert_eq!(info.driver_version, 0x6700_0003);
        assert_eq!(info.ena_spec_version, 2 << 8);
        assert_eq!(info.driver_supported_features, 0x3de);
        assert_eq!(info.os_dist, 0);
        assert_eq!(&info.os_dist_str[..32], b"6.1.102-108.177.amzn2023.aarch64");
        assert!(info.os_dist_str[32..].iter().all(|&b| b == 0));
        assert_eq!(
            &info.kernel_ver_str[..30],
            b"#1 SMP Tue Oct  1 12:00:00 UTC"
        );
        assert_eq!(info.num_cpus, 4);
    }
    /// c7g with Linux host info also advertises `INTERRUPT_MODERATION`. Quack declares the bit
    /// but never reads, sets or unmasks anything for it.
    #[test]
    fn interrupt_moderation_is_advertised_but_never_used() {
        let (hal, r) = probe_with_c7g_rule(crate::mock::C7gCqRule::ReferenceHandshake);
        let dev = r.expect("probe");
        assert_ne!(
            dev.attrs.supported_features & (1 << feature::INTERRUPT_MODERATION),
            0,
            "the mock c7g advertises it for Linux host info"
        );
        assert!(
            hal.admin_log()
                .iter()
                .all(|e| e.feature != Some(feature::INTERRUPT_MODERATION)),
            "no command names the feature"
        );
    }
    /// Without the feature advertised, the Linux-interval variant stays off.
    #[cfg(feature = "ena-probe")]
    #[test]
    fn linux_initial_moderation_needs_the_feature() {
        let (hal, r) = probe_with_c7g_rule(crate::mock::C7gCqRule::ReferenceHandshake);
        let mut dev = r.expect("probe");
        dev.attrs.supported_features &= !(1 << feature::INTERRUPT_MODERATION);
        assert_eq!(dev.use_linux_initial_moderation(), Ok(None));
        assert!(
            hal.admin_log()
                .iter()
                .all(|e| e.feature != Some(feature::INTERRUPT_MODERATION))
        );
    }
    #[test]
    fn c7g_accepts_cq_after_reference_handshake() {
        let (hal, r) = probe_with_c7g_rule(crate::mock::C7gCqRule::ReferenceHandshake);
        let dev = r.unwrap_or_else(|e| panic!("CREATE_CQ rejected: {e:?}"));
        assert_eq!(dev.queue_pair_count(), 4);
        // The device offered LLQ, which it hides from a driver that skips the handshake.
        assert!(dev.llq().is_some());
        // The reference-layout hash SET was accepted rather than skipped.
        assert_eq!(
            dev.rss().and_then(|r| r.hash_function),
            Some(admin::HASH_TOEPLITZ)
        );
        let log = hal.admin_log();
        let pos = |op, f| {
            log.iter()
                .position(|e| e.opcode == op && e.feature == f)
                .unwrap()
        };
        let host = pos(admin::opcode::SET_FEATURE, Some(feature::HOST_ATTR_CONFIG));
        let attrs = pos(admin::opcode::GET_FEATURE, Some(feature::DEVICE_ATTRIBUTES));
        let mtu = pos(admin::opcode::SET_FEATURE, Some(feature::MTU));
        let hash = pos(admin::opcode::SET_FEATURE, Some(feature::RSS_HASH_FUNCTION));
        let first_cq = pos(admin::opcode::CREATE_CQ, None);
        assert!(host < attrs, "host attributes first: {log:?}");
        assert!(
            hash < first_cq,
            "hash function before the first CREATE_CQ: {log:?}"
        );
        assert!(first_cq < mtu, "MTU after the queues: {log:?}");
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
            1 << admin::HASH_TOEPLITZ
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
        // The hash function is set for any queue count; only the indirection table needs two.
        assert!(hal.rss_table().is_none() && hal.rss_function().is_some());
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
            assert!(
                lines.iter().any(|l| l.contains(needle)),
                "missing {needle:?} in {lines:#?}"
            );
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
        assert!(
            !logged(&hal, "host attributes rejected"),
            "{:#?}",
            hal.log_lines()
        );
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
            !hal.admin_log()
                .iter()
                .any(|c| c.feature == Some(feature::RSS_HASH_FUNCTION)),
            "an unsupported feature must not be requested"
        );
        assert!(logged(&hal, "device default hash"));
    }

    #[test]
    fn rss_hashes_udp_and_tcp_on_addresses_and_ports() {
        use admin::rss_field::{L2_DA, L2_SA, L3_DA, L3_SA, L4_DP, L4_SP};
        use admin::rss_proto::{IP4, NOT_IP, TCP4, UDP4};
        let hal = MockHal::new();
        let _dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        let (fields, sort) = hal.rss_hash_input().expect("hash input set");
        let l34 = L3_SA | L3_DA | L4_DP | L4_SP;
        assert_eq!((fields[UDP4], fields[TCP4]), (l34, l34));
        assert_eq!(fields[IP4], L3_SA | L3_DA);
        assert_eq!(fields[NOT_IP], L2_DA | L2_SA);
        assert_eq!(sort, admin::RSS_INPUT_L3_SORT | admin::RSS_INPUT_L4_SORT);
        // The device default (addresses only) is logged before it is replaced.
        assert!(logged(&hal, "RSS: device hash fields udp4 0xc"), "{:#?}", hal.log_lines());
        assert!(logged(&hal, "RSS: hash fields udp4 0x3c tcp4 0x3c"));
        // Before any queue exists, like the hash function.
        let log = hal.admin_log();
        let set = log.iter().position(|c| c.feature == Some(feature::RSS_HASH_INPUT)).unwrap();
        let first_cq = log.iter().position(|c| c.opcode == opcode::CREATE_CQ).unwrap();
        assert!(set < first_cq);
        assert_eq!(hal.rss_function().map(|f| f.init_val), Some(u32::MAX));
    }
    #[test]
    fn rss_input_keeps_device_default_when_not_offered_or_unsupported() {
        let hal = MockHal::with_config(MockConfig {
            rss_hash_configurable: false,
            ..MockConfig::default()
        });
        EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert!(hal.rss_hash_input().is_none());
        assert!(!hal.admin_log().iter().any(|c| c.feature == Some(feature::RSS_HASH_INPUT)));
        assert!(logged(&hal, "hash input not configurable"));
        // The device cannot hash on L4 ports: keep its default, and still come up.
        let hal = MockHal::with_config(MockConfig {
            rss_input_supported: 0x0f,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert_eq!(dev.queue_pair_count(), 4);
        assert!(hal.rss_hash_input().is_none());
        assert!(logged(&hal, "not supported for proto 0"), "{:#?}", hal.log_lines());
    }
    #[test]
    fn rejected_hash_set_is_not_fatal() {
        // c7g.xlarge answered `SET_FEATURE(RSS_HASH_FUNCTION)` with status 5. The device keeps
        // its default hash and bring-up continues to queue creation and the indirection table.
        let hal = MockHal::with_config(MockConfig {
            reject_hash_set: true,
            ..MockConfig::default()
        });
        let dev = EnaDevice::probe(hal.clone(), pci(true)).expect("probe");
        assert_eq!(dev.queue_pair_count(), 4);
        let rss = dev.rss().expect("indirection table configured");
        assert_eq!(rss.hash_function, None);
        assert!(hal.rss_function().is_none());
        assert!(hal.rss_table().is_some());
        assert!(logged(&hal, "hash function rejected (status 5)"));
        assert!(logged(&hal, "command id"), "{:#?}", hal.log_lines());
        assert!(logged(
            &hal,
            "(SET_FEATURE RSS_HASH_FUNCTION, feature id 10)"
        ));
    }
    #[test]
    fn every_step_timeout_logs_its_cause() {
        let cases = [
            (InitStep::Probe, "probe: no readless response for VERSION"),
            (InitStep::Reset, "not cleared after"),
            (InitStep::AdminQueue, "admin queue: device not ready"),
            (InitStep::Features, "timed out after"),
            (InitStep::Llq, "(GET_FEATURE LLQ"),
            (InitStep::CreateQueues, "(CREATE_CQ dir "),
            (InitStep::Rss, "(GET_FEATURE RSS_HASH_FUNCTION"),
        ];
        assert_eq!(cases.len(), InitStep::ALL.len());
        for (step, needle) in cases {
            let hal = MockHal::new();
            hal.stop_at(Some(step));
            let _ = EnaDevice::probe(hal.clone(), pci(true));
            assert!(
                logged(&hal, needle),
                "step {step:?}: missing {needle:?} in {:#?}",
                hal.log_lines()
            );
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
        // Command 0 is SET_FEATURE(HOST_ATTR_CONFIG), sent before the device attributes.
        assert!(logged(
            &hal,
            "admin GET_FEATURE (opcode 8, command id 1) failed: status 5 (illegal parameter)"
        ));
        assert!(logged(
            &hal,
            "(GET_FEATURE DEVICE_ATTRIBUTES, feature id 1, version 0)"
        ));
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
        let set = choose_llq(&offer, true).expect("usable");
        let s = llq_settings(&set, &offer);
        assert_eq!(
            (
                s.entry_size,
                s.descs_before_header,
                s.multiple_descs_per_entry
            ),
            (128, 1, false)
        );
        // Only the `*_enabled` fields go back to the device; the offer's limits and accel words
        // do not.
        assert_eq!(
            set,
            LlqDesc {
                header_location_ctrl_enabled: admin::LLQ_INLINE_HEADER,
                entry_size_ctrl_enabled: admin::LLQ_ENTRY_SIZE_128B,
                desc_num_before_header_enabled: admin::LLQ_NUM_DESCS_BEFORE_HEADER_1,
                descriptors_stride_ctrl_enabled: admin::LLQ_SINGLE_DESC_PER_ENTRY,
                ..LlqDesc::default()
            }
        );
        assert_eq!(s.max_depth, 512);
        // 256-byte entries are bounded by the wide depth, or half the depth when none is given.
        let wide = LlqDesc {
            entry_size_recommended: admin::LLQ_ENTRY_SIZE_256B as u8,
            ..offer
        };
        let wide_set = choose_llq(&wide, true).expect("usable");
        assert_eq!(llq_settings(&wide_set, &wide).max_depth, 256);
        let wide = LlqDesc {
            dev_llq_max_wide_llq_depth: 128,
            ..wide
        };
        assert_eq!(llq_settings(&wide_set, &wide).max_depth, 128);
        let host_only = LlqDesc {
            supported_modes: admin::LLQ_MODE_HOST_LLQ_BIT,
            ..offer
        };
        assert!(choose_llq(&host_only, true).is_none());
        let no_header = LlqDesc {
            header_location_ctrl_supported: admin::LLQ_HEADER_RING,
            ..offer
        };
        assert!(choose_llq(&no_header, true).is_none());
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
