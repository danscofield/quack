//! Software ITS for host tests.
//!
//! `FakeIts` implements [`ItsHw`] without hardware. It decodes the command queue the driver
//! writes, keeps device, collection and translation state, and records which LPIs are pending
//! at which redistributor. DMA memory is real heap memory, identity-mapped: `pa == virt`, so
//! the driver's volatile accesses through `DmaRegion::virt` and the fake's reads through
//! `pa` touch the same bytes.
//!
//! The handle is cheap to clone. Give one clone to `ItsDriver::init` and keep another to
//! inspect state and change [`Mode`] while the driver runs.

use super::{
    Cmd, DmaRegion, GITS_BASER0, GITS_BASER_COUNT, GITS_CBASER, GITS_CREADR, GITS_CREADR_STALLED, GITS_CTLR,
    GITS_CTLR_ENABLED, GITS_CTLR_QUIESCENT, GITS_CWRITER, GITS_QUEUE_OFFSET_MASK, GITS_TYPER,
    BASER_TYPE_COLLECTIONS, BASER_TYPE_DEVICES, CMD_BYTES, ItsHw, PageSize,
};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::Rc;

/// `GITS_TYPER` of the fake: physical LPIs, 8-byte ITT entries, 16 `EventID` bits, 20
/// `DeviceID` bits, processor numbers in commands (no PTA).
pub const FAKE_TYPER: u64 = 1 | 7 << 4 | 15 << 8 | 19 << 13;

/// Behaviour switches. The default models a well-behaved, coherent ITS.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct Mode {
    /// Page sizes (4 KiB, 16 KiB, 64 KiB) that a `GITS_BASER` write keeps. For any other size
    /// the readback shows a different page size.
    pub accept_page: [bool; 3],
    /// `GITS_BASER` and `GITS_CBASER` read back with shareability zero.
    pub non_shareable: bool,
    /// The device table accepts the `Indirect` bit.
    pub indirect: bool,
    /// A `GITS_CWRITER` write sets `GITS_CREADR.Stalled` and consumes nothing.
    pub stall: bool,
    /// A `GITS_CWRITER` write consumes nothing and `GITS_CREADR` stays put.
    pub no_progress: bool,
    /// `INT` commands are consumed but deliver nothing.
    pub drop_int: bool,
}

impl Default for Mode {
    fn default() -> Self {
        Self {
            accept_page: [true; 3],
            non_shareable: false,
            indirect: true,
            stall: false,
            no_progress: false,
            drop_int: false,
        }
    }
}

/// One entry of the access log.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// 32-bit register write.
    Write32 {
        /// Offset from the ITS base.
        off: u64,
        /// Value written.
        v: u32,
    },
    /// 64-bit register write.
    Write64 {
        /// Offset from the ITS base.
        off: u64,
        /// Value written.
        v: u64,
    },
    /// Cache clean request.
    Clean {
        /// Start address.
        addr: u64,
        /// Length in bytes.
        len: usize,
    },
}

#[derive(Default, Debug)]
struct State {
    ctlr_enabled: bool,
    cbaser: u64,
    cwriter: u64,
    creadr: u64,
    stalled: bool,
    baser: [u64; GITS_BASER_COUNT],
    /// `DeviceID` to (ITT physical address, `EventID` bits).
    devices: BTreeMap<u32, (u64, u32)>,
    /// Collection id to `RDbase` field.
    collections: BTreeMap<u16, u64>,
    /// `(DeviceID, EventID)` to (LPI, collection id).
    translation: BTreeMap<(u32, u32), (u32, u16)>,
    /// `RDbase` field to pending LPIs.
    pending: BTreeMap<u64, BTreeSet<u32>>,
    commands: Vec<Cmd>,
    rejected: Vec<Cmd>,
    log: Vec<Access>,
    allocs: Vec<(*mut u8, Layout)>,
}

struct Inner {
    mode: Cell<Mode>,
    clock_us: Cell<u64>,
    st: RefCell<State>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for (p, l) in self.st.get_mut().allocs.drain(..) {
            // SAFETY: `p` came from `alloc_zeroed(l)` in `dma_alloc` and is freed once.
            unsafe { dealloc(p, l) };
        }
    }
}

/// Software ITS. See the module documentation.
#[derive(Clone)]
pub struct FakeIts(Rc<Inner>);

impl fmt::Debug for FakeIts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeIts").field("mode", &self.0.mode.get()).finish_non_exhaustive()
    }
}

impl Default for FakeIts {
    fn default() -> Self {
        Self::new(Mode::default())
    }
}

impl FakeIts {
    /// Creates a quiescent, disabled ITS with a device table and a collection table.
    #[must_use]
    pub fn new(mode: Mode) -> Self {
        let st = State {
            baser: [
                u64::from(BASER_TYPE_DEVICES) << 56 | 7 << 48,
                u64::from(BASER_TYPE_COLLECTIONS) << 56 | 7 << 48,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
            ..State::default()
        };
        Self(Rc::new(Inner { mode: Cell::new(mode), clock_us: Cell::new(0), st: RefCell::new(st) }))
    }

    /// Replaces the behaviour switches.
    pub fn set_mode(&self, mode: Mode) {
        self.0.mode.set(mode);
    }

    /// Current behaviour switches.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.0.mode.get()
    }

    /// Register writes and cache cleans in the order the driver issued them.
    #[must_use]
    pub fn log(&self) -> Vec<Access> {
        self.0.st.borrow().log.clone()
    }

    /// Every command the ITS consumed, in order (including rejected ones).
    #[must_use]
    pub fn commands(&self) -> Vec<Cmd> {
        self.0.st.borrow().commands.clone()
    }

    /// Commands the ITS consumed but ignored because their mappings were missing or invalid.
    #[must_use]
    pub fn rejected(&self) -> Vec<Cmd> {
        self.0.st.borrow().rejected.clone()
    }

    /// Whether `GITS_CTLR.Enabled` is set.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.0.st.borrow().ctlr_enabled
    }

    /// Mapped devices: `DeviceID` to (ITT address, `EventID` bits).
    #[must_use]
    pub fn devices(&self) -> BTreeMap<u32, (u64, u32)> {
        self.0.st.borrow().devices.clone()
    }

    /// Mapped collections: id to `RDbase` field.
    #[must_use]
    pub fn collections(&self) -> BTreeMap<u16, u64> {
        self.0.st.borrow().collections.clone()
    }

    /// Mapped events: `(DeviceID, EventID)` to (LPI, collection id).
    #[must_use]
    pub fn translations(&self) -> BTreeMap<(u32, u32), (u32, u16)> {
        self.0.st.borrow().translation.clone()
    }

    /// LPIs pending at the redistributor whose `RDbase` command field is `rdbase`, ascending.
    #[must_use]
    pub fn pending(&self, rdbase: u64) -> Vec<u32> {
        self.0.st.borrow().pending.get(&rdbase).map(|s| s.iter().copied().collect()).unwrap_or_default()
    }

    /// Every redistributor with pending LPIs, as `(RDbase field, LPIs)`.
    #[must_use]
    pub fn all_pending(&self) -> Vec<(u64, Vec<u32>)> {
        let st = self.0.st.borrow();
        st.pending.iter().filter(|(_, s)| !s.is_empty()).map(|(r, s)| (*r, s.iter().copied().collect())).collect()
    }

    /// Acknowledges an LPI at a redistributor: removes it from the pending set.
    /// Returns whether it was pending.
    #[allow(clippy::must_use_candidate)]
    pub fn ack(&self, rdbase: u64, lpi: u32) -> bool {
        self.0.st.borrow_mut().pending.get_mut(&rdbase).is_some_and(|s| s.remove(&lpi))
    }

    /// A device write to `GITS_TRANSLATER`: translates `(device_id, event_id)` like `INT`
    /// (the `drop_int` mode does not apply). Returns whether an LPI was made pending.
    #[allow(clippy::must_use_candidate)]
    pub fn msi(&self, device_id: u32, event_id: u32) -> bool {
        self.0.st.borrow_mut().translate(device_id, event_id)
    }
}

impl State {
    /// Makes the LPI of `(dev, ev)` pending at its collection's redistributor.
    fn translate(&mut self, dev: u32, ev: u32) -> bool {
        let Some(&(lpi, icid)) = self.translation.get(&(dev, ev)) else { return false };
        let Some(&rd) = self.collections.get(&icid) else { return false };
        self.pending.entry(rd).or_default().insert(lpi);
        true
    }

    fn queue(&self) -> (u64, u64) {
        (self.cbaser & 0x000F_FFFF_FFFF_F000, ((self.cbaser & 0xff) + 1) * 4096)
    }

    fn apply(&mut self, c: Cmd, drop_int: bool) -> bool {
        match c {
            Cmd::Mapc { icid, rdbase, valid } => {
                if valid {
                    self.collections.insert(icid, rdbase);
                } else {
                    self.collections.remove(&icid);
                }
                true
            }
            Cmd::Mapd { device_id, itt_pa, size_bits, valid } => {
                if valid {
                    self.devices.insert(device_id, (itt_pa, u32::from(size_bits) + 1));
                } else {
                    self.devices.remove(&device_id);
                    self.translation.retain(|&(d, _), _| d != device_id);
                }
                true
            }
            Cmd::Mapti { device_id, event_id, pintid, icid } => {
                let Some(&(_, bits)) = self.devices.get(&device_id) else { return false };
                if u64::from(event_id) >= 1 << bits || !self.collections.contains_key(&icid) {
                    return false;
                }
                self.translation.insert((device_id, event_id), (pintid, icid));
                true
            }
            Cmd::Inv { device_id, event_id } | Cmd::Discard { device_id, event_id } => {
                let Some(&(lpi, icid)) = self.translation.get(&(device_id, event_id)) else { return false };
                if matches!(c, Cmd::Discard { .. }) {
                    self.translation.remove(&(device_id, event_id));
                    if let Some(rd) = self.collections.get(&icid) {
                        if let Some(s) = self.pending.get_mut(rd) {
                            s.remove(&lpi);
                        }
                    }
                }
                true
            }
            Cmd::Invall { icid } => self.collections.contains_key(&icid),
            Cmd::Int { device_id, event_id } => {
                if !self.translation.contains_key(&(device_id, event_id)) {
                    return false;
                }
                if !drop_int {
                    self.translate(device_id, event_id);
                }
                true
            }
            Cmd::Sync { .. } => true,
        }
    }

    /// Consumes commands between `GITS_CREADR` and `GITS_CWRITER`.
    fn run(&mut self, mode: Mode) {
        if !self.ctlr_enabled || self.stalled {
            return;
        }
        if mode.stall && self.creadr != self.cwriter {
            self.stalled = true;
            return;
        }
        if mode.no_progress {
            return;
        }
        let (pa, size) = self.queue();
        while self.creadr != self.cwriter {
            let slot = (pa + self.creadr) as *const u64;
            let mut w = [0u64; 4];
            for (i, d) in w.iter_mut().enumerate() {
                // SAFETY: the driver allocated the queue with `dma_alloc` (identity mapped, so
                // `pa` is a valid address) and `creadr < size` stays inside it.
                *d = unsafe { slot.add(i).read_volatile() };
            }
            if let Some(c) = Cmd::decode(w) {
                self.commands.push(c);
                if !self.apply(c, mode.drop_int) {
                    self.rejected.push(c);
                }
            }
            self.creadr = (self.creadr + CMD_BYTES as u64) % size;
        }
    }

    fn baser_read(&self, n: usize, mode: Mode) -> u64 {
        let raw = self.baser[n];
        let mut v = raw;
        if mode.non_shareable {
            v &= !(3 << 10);
        }
        if !mode.indirect {
            v &= !(1 << 62);
        }
        let ps = PageSize::from_code(raw >> 8);
        if !mode.accept_page[ps.code() as usize] {
            v = v & !(3 << 8) | ((ps.code() + 1) % 3) << 8;
        }
        v
    }
}

impl ItsHw for FakeIts {
    fn read32(&self, off: u64) -> u32 {
        let st = self.0.st.borrow();
        match off {
            GITS_CTLR => u32::from(st.ctlr_enabled) | GITS_CTLR_QUIESCENT,
            _ => 0,
        }
    }

    fn read64(&self, off: u64) -> u64 {
        let mode = self.0.mode.get();
        let st = self.0.st.borrow();
        match off {
            GITS_TYPER => FAKE_TYPER,
            GITS_CBASER => {
                if mode.non_shareable {
                    st.cbaser & !(3 << 10)
                } else {
                    st.cbaser
                }
            }
            GITS_CWRITER => st.cwriter,
            GITS_CREADR => st.creadr | if st.stalled { GITS_CREADR_STALLED } else { 0 },
            o if (GITS_BASER0..GITS_BASER0 + 8 * GITS_BASER_COUNT as u64).contains(&o) => {
                st.baser_read(((o - GITS_BASER0) / 8) as usize, mode)
            }
            _ => 0,
        }
    }

    fn write32(&self, off: u64, v: u32) {
        let mode = self.0.mode.get();
        let mut st = self.0.st.borrow_mut();
        st.log.push(Access::Write32 { off, v });
        // A write to GITS_TRANSLATER carries only the EventID; use `msi` to deliver one.
        if off == GITS_CTLR {
            st.ctlr_enabled = v & GITS_CTLR_ENABLED != 0;
            st.run(mode);
        }
    }

    fn write64(&self, off: u64, v: u64) {
        let mode = self.0.mode.get();
        let mut st = self.0.st.borrow_mut();
        st.log.push(Access::Write64 { off, v });
        match off {
            GITS_CBASER => {
                // Like KVM's `vgic_sanitise_its_cbaser`: the queue is 64 KiB aligned, so address
                // bits 15:12 are cleared.
                st.cbaser = v & !0xF000;
                st.creadr = 0;
                st.stalled = false;
            }
            GITS_CWRITER => {
                st.cwriter = v & GITS_QUEUE_OFFSET_MASK;
                st.run(mode);
            }
            o if (GITS_BASER0..GITS_BASER0 + 8 * GITS_BASER_COUNT as u64).contains(&o) => {
                let n = ((o - GITS_BASER0) / 8) as usize;
                // Type (58:56) and Entry_Size (52:48) are read-only.
                let ro = 0x7 << 56 | 0x1f << 48;
                st.baser[n] = st.baser[n] & ro | v & !ro;
            }
            _ => {}
        }
    }

    fn dma_alloc(&self, len: usize, align: usize) -> Option<DmaRegion> {
        let layout = Layout::from_size_align(len.max(1), align.max(1)).ok()?;
        // SAFETY: `layout` has non-zero size.
        let p = unsafe { alloc_zeroed(layout) };
        if p.is_null() {
            return None;
        }
        self.0.st.borrow_mut().allocs.push((p, layout));
        Some(DmaRegion { pa: p as u64, virt: p as usize, len })
    }

    fn clean(&self, addr: u64, len: usize) {
        self.0.st.borrow_mut().log.push(Access::Clean { addr, len });
    }

    /// Advances one microsecond per call, so every bounded wait terminates.
    fn now_us(&self) -> u64 {
        let t = self.0.clock_us.get() + 1_000;
        self.0.clock_us.set(t);
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::its::{rdbase_field, ItsDriver, ItsError};

    fn rd(core: u32) -> u64 {
        rdbase_field(false, 0, core)
    }

    #[test]
    fn int_makes_lpi_pending_at_owning_core() {
        let its = FakeIts::default();
        let mut d = ItsDriver::init(its.clone(), 0xff).unwrap();
        d.map_device(7, 3).unwrap();
        d.map_collection(1, rd(1)).unwrap();
        d.map_event(7, 1, 8193, 1).unwrap();
        d.invalidate(7, 1, rd(1)).unwrap();
        d.raise(7, 1, rd(1)).unwrap();
        assert_eq!(its.pending(rd(1)), vec![8193]);
        assert!(its.pending(rd(0)).is_empty());
        d.raise(7, 2, rd(1)).unwrap();
        assert_eq!(its.all_pending(), vec![(rd(1), vec![8193])]);
        assert_eq!(its.rejected().len(), 1);
    }

    #[test]
    fn command_queue_is_64k_aligned_and_read_back() {
        let its = FakeIts::default();
        let d = ItsDriver::init(its.clone(), 0xff).unwrap();
        assert_eq!(d.queue_pa() % (64 * 1024), 0);
        assert_eq!(its.read64(GITS_CBASER) & 0x000F_FFFF_FFFF_F000, d.queue_pa());
    }

    #[test]
    fn enable_is_the_last_write_and_follows_baser() {
        let its = FakeIts::default();
        let _d = ItsDriver::init(its.clone(), 0xff).unwrap();
        let log = its.log();
        let last = log.iter().rposition(|a| matches!(a, Access::Write32 { off: GITS_CTLR, v } if v & 1 == 1));
        let baser = log.iter().rposition(|a| matches!(a, Access::Write64 { off, .. } if *off >= GITS_BASER0));
        let cbaser = log.iter().rposition(|a| matches!(a, Access::Write64 { off: GITS_CBASER, .. }));
        assert_eq!(last, Some(log.len() - 1));
        assert!(baser < last && cbaser < last);
        assert!(its.enabled());
    }

    #[test]
    fn modes_surface_as_driver_errors() {
        let its = FakeIts::new(Mode { accept_page: [false; 3], ..Mode::default() });
        assert_eq!(ItsDriver::init(its, 0xff).unwrap_err(), ItsError::PageSize);

        let its = FakeIts::new(Mode { no_progress: true, ..Mode::default() });
        let mut d = ItsDriver::init(its, 0xff).unwrap();
        assert_eq!(d.map_collection(0, rd(0)), Err(ItsError::QueueTimeout));

        let its = FakeIts::new(Mode { stall: true, ..Mode::default() });
        let mut d = ItsDriver::init(its, 0xff).unwrap();
        assert_eq!(d.map_collection(0, rd(0)), Err(ItsError::QueueStalled));
    }

    #[test]
    fn non_shareable_readback_cleans_and_drop_int_delivers_nothing() {
        let its = FakeIts::new(Mode { non_shareable: true, drop_int: true, ..Mode::default() });
        let mut d = ItsDriver::init(its.clone(), 0xff).unwrap();
        assert!(!d.coherent());
        assert!(its.log().iter().any(|a| matches!(a, Access::Clean { .. })));
        d.map_device(1, 2).unwrap();
        d.map_collection(0, rd(0)).unwrap();
        d.map_event(1, 0, 8192, 0).unwrap();
        d.raise(1, 0, rd(0)).unwrap();
        assert!(its.pending(rd(0)).is_empty());
        assert!(its.msi(1, 0));
        assert_eq!(its.pending(rd(0)), vec![8192]);
        assert!(its.ack(rd(0), 8192));
    }
}
