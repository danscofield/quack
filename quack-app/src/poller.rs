//! Per-core network state and the [`NetPoller`] adapter the executor calls on every idle turn.
//!
//! Each core that has a queue pair owns a [`NetStack`] in its slot. Only that core touches
//! its slot, which is why the slots can live in a `static`.
use crate::app::{log, stats};
use crate::device::CoreNic;
use crate::stats::{
    CORE_NAMES, ENA_NAMES, HEAP_NAMES, IRQ_NAMES, core_values, LOG_DROPPED, Mirror, MirrorSet, NET_NAMES, ena_values, heap_heartbeat_suffix, heap_values, irq_heartbeat_suffix, irq_values, net_values,
};
#[cfg(feature = "heap-stats")]
use crate::stats::{HEAP_PROFILE_NAMES, heap_profile_values};
use quack_counters::{Counter, StatsRegistry};
use quack_kernel::executor::IDLE;
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::sync::Arc;
use core::cell::{RefCell, UnsafeCell};
use core::net::Ipv4Addr;
use core::sync::atomic::Ordering;
use crate::drain::{DrainList, Drainable};
use quack_kernel::percpu::{CachePadded, MAX_CORES};
use quack_kernel::platform;
use quack_kernel::runtime::NetPoller;
use quack_net::{Instant, Lease, NetDevice, NetStack, SharedStack};
use std::sync::{Mutex, PoisonError};

/// The address core 0 obtained from DHCP. Other cores adopt it, since RSS spreads clients over
/// all queues but the machine has one IPv4 address.
static LEASE: Mutex<Option<Lease>> = Mutex::new(None);

/// ARP replies forwarded from other cores. RSS hashes IP headers, so the device delivers an ARP
/// reply to one queue only, while every core sends ARP requests of its own: without
/// forwarding, a core whose replies land elsewhere never resolves a neighbor and cannot answer.
type ArpInbox = Mutex<VecDeque<Arc<[u8]>>>;
// Padded: every core locks its own inbox on every poll.
static ARP_INBOX: [CachePadded<ArpInbox>; MAX_CORES] = [const { CachePadded::new(Mutex::new(VecDeque::new())) }; MAX_CORES];
/// Replies kept per inbox; older ones are dropped (a core polls at least every millisecond).
const ARP_INBOX_MAX: usize = 16;

/// Make a single owned copy before the driver reposts the borrowed DMA slot.
fn forward_arp(from: usize, cores: usize, frame: &[u8]) {
    let frame: Arc<[u8]> = Arc::from(frame);
    for (core, inbox) in ARP_INBOX.iter().enumerate().take(cores) {
        if core == from {
            continue;
        }
        let mut q = inbox.lock().unwrap_or_else(PoisonError::into_inner);
        if q.len() >= ARP_INBOX_MAX {
            q.pop_front();
        }
        q.push_back(Arc::clone(&frame));
    }
}

/// Everything one core keeps next to its network stack.
pub struct CoreState {
    core: usize,
    stack: SharedStack<CoreNic>,
    net: MirrorSet<15>,
    ena: MirrorSet<6>,
    irq: MirrorSet<11>,
    /// This core's own counters (`core<N>_*`).
    own: MirrorSet<10>,
    /// Heap cache counters (`core<N>_heap_hits` and friends).
    cache: MirrorSet<9>,
    /// Allocation profile counters (`core<N>_heap_alloc_*`, `core<N>_heap_free_*`).
    #[cfg(feature = "heap-stats")]
    profile: MirrorSet<28>,
    log_dropped: Option<Mirror>,
    /// Heap memory gauges, published by core 0 only (see [`HeapGauges`]).
    gauges: Option<HeapGauges>,
    last_rx: u64,
    last_tx: u64,
    addr: Option<Ipv4Addr>,
    published: Option<Lease>,
    drain: DrainList,
    open: usize,
    next_deadline_us: Option<u64>,
    /// Calls to `poll`, for the heartbeat.
    polls: u64,
    next_heartbeat_us: u64,
}

/// Interval of the per-core heartbeat line (poll count and receive ring state).
const HEARTBEAT_US: u64 = 10_000_000;

struct Slot(UnsafeCell<Option<CoreState>>);
// SAFETY: slot `n` is only accessed by core `n` (see `with_core`).
unsafe impl Sync for Slot {}
static SLOTS: [Slot; MAX_CORES] = [const { Slot(UnsafeCell::new(None)) }; MAX_CORES];

fn with_core<R>(core: usize, f: impl FnOnce(&mut CoreState) -> R) -> Option<R> {
    let slot = SLOTS.get(core)?;
    // SAFETY: only core `core` calls this for its slot, and never reentrantly: `f` does not call
    // back into this module while holding the reference.
    let st = unsafe { (*slot.0.get()).as_mut() }?;
    Some(f(st))
}

fn instant(now_us: u64) -> Instant {
    Instant::from_micros(i64::try_from(now_us).unwrap_or(i64::MAX))
}

/// Creates this core's network stack over `device` (which starts DHCP) and stores it in the
/// core's slot. `cores` is the number of cores with a stack, which share ARP replies. Call on
/// that core.
pub fn install(core: usize, cores: usize, device: CoreNic) {
    let mut seed = [0u8; 8];
    // Per-core entropy for TCP sequence numbers and ephemeral ports. Without an entropy
    // source, mix in the core number and clock so cores still differ.
    let seed = if quack_kernel::rng::getrandom(&mut seed, 0).is_ok() {
        u64::from_le_bytes(seed)
    } else {
        platform::now_micros() ^ ((core as u64) << 56)
    };
    let mut stack = NetStack::new(device, instant(platform::now_micros()), seed);
    stack.set_log(|line| log().warn("net", format_args!("{line}")));
    if cores > 1 {
        stack.set_arp_reply_tap(move |frame| forward_arp(core, cores, frame));
    }
    let reg = stats();
    let st = CoreState {
        core,
        stack: Rc::new(RefCell::new(stack)),
        net: MirrorSet::new(reg, &NET_NAMES),
        ena: MirrorSet::new(reg, &ENA_NAMES),
        irq: MirrorSet::new(reg, &IRQ_NAMES),
        own: MirrorSet::per_core(reg, core, &CORE_NAMES),
        cache: MirrorSet::per_core(reg, core, &HEAP_NAMES),
        #[cfg(feature = "heap-stats")]
        profile: MirrorSet::per_core(reg, core, &HEAP_PROFILE_NAMES),
        // The logger is shared, so only one core mirrors its counter.
        log_dropped: (core == 0).then(|| Mirror::new(reg, LOG_DROPPED)),
        gauges: (core == 0).then(|| HeapGauges::new(reg)),
        last_rx: 0,
        last_tx: 0,
        addr: None,
        published: None,
        drain: DrainList::default(),
        open: 0,
        next_deadline_us: None,
        polls: 0,
        next_heartbeat_us: platform::now_micros().saturating_add(HEARTBEAT_US),
    };
    // SAFETY: called once on core `core` before its runtime starts.
    unsafe { *SLOTS[core].0.get() = Some(st) };
}

/// This core's stack, if it has a queue pair.
pub fn stack(core: usize) -> Option<SharedStack<CoreNic>> {
    with_core(core, |st| Rc::clone(&st.stack))
}

/// Connects a server of this core (QUIC or TCP) to address-change and shutdown draining and to
/// the open-connection count the power-off logic waits on.
pub fn set_drain(core: usize, handle: impl Drainable + 'static) {
    with_core(core, |st| st.drain.push(handle));
}

impl CoreState {
    fn poll(&mut self) -> bool {
        let now_us = platform::now_micros();
        let forwarded = core::mem::take(&mut *ARP_INBOX[self.core].lock().unwrap_or_else(PoisonError::into_inner));
        let (result, addr, lease, counters, driver) = {
            let mut s = self.stack.borrow_mut();
            for frame in forwarded {
                s.inject_shared_arp(frame);
            }
            let result = s.poll(instant(now_us));
            // A lease owns a DNS server vector. Don't clone it on every poll.
            let changed = s.lease().filter(|l| self.core == 0 && self.published.as_ref() != Some(*l));
            (result, s.ipv4_addr(), changed.cloned(), s.counters(), s.device_mut().driver_counters())
        };
        self.next_deadline_us = result.next_deadline.and_then(|d| u64::try_from(d.total_micros()).ok());
        self.net.sync(net_values(&counters));
        if let Some(d) = driver {
            self.ena.sync(ena_values(&d));
        }
        let idle = IDLE[self.core].counters();
        self.irq.sync(irq_values(&idle));
        let heap = quack_kernel::mm::HEAP.core_stats(self.core);
        self.own.sync(core_values(&counters, &idle, &heap, platform::timer_freq()));
        let cache = quack_kernel::mm::HEAP.cache_stats(self.core);
        self.cache.sync(heap_values(&cache, platform::timer_freq()));
        #[cfg(feature = "heap-stats")]
        self.profile.sync(heap_profile_values(&quack_kernel::mm::HEAP.profile(self.core)));
        if let Some(g) = &mut self.gauges {
            g.publish(now_us);
        }
        if let Some(m) = &mut self.log_dropped {
            m.sync(log().dropped_counter().load(Ordering::Relaxed));
        }
        self.track_address(addr, lease);
        self.track_connections();
        self.polls += 1;
        if now_us >= self.next_heartbeat_us {
            self.next_heartbeat_us = now_us.saturating_add(HEARTBEAT_US);
            let rx = self.stack.borrow_mut().device_mut().rx_debug();
            log().info(
                "net",
                format_args!(
                    "core {}: polls {}, net rx {} tx {}, tcp {}; {}{}{}",
                    self.core,
                    self.polls,
                    counters.rx_frames,
                    counters.tx_frames,
                    self.drain.open_tcp(),
                    rx.as_deref().unwrap_or("no driver state"),
                    irq_heartbeat_suffix(IDLE[self.core].mode(), &idle),
                    heap_heartbeat_suffix(&cache)
                ),
            );
        }
        let moved = counters.rx_frames != self.last_rx || counters.tx_frames != self.last_tx;
        (self.last_rx, self.last_tx) = (counters.rx_frames, counters.tx_frames);
        moved || result.sockets_changed || result.address_changed
    }

    fn track_address(&mut self, addr: Option<Ipv4Addr>, changed: Option<Lease>) {
        if let Some(l) = changed {
            log().info("dhcp", format_args!("lease {} router {:?}", l.address, l.router));
            *LEASE.lock().unwrap_or_else(PoisonError::into_inner) = Some(l.clone());
            self.published = Some(l);
        } else if self.core != 0 && addr.is_none() {
            let shared = LEASE.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(l) = shared.as_ref() {
                self.stack.borrow_mut().set_static_ipv4(l.address, l.router);
            }
        }
        // A replaced or removed address ends the server's usefulness: drain it (Requirement 6).
        let now = self.stack.borrow().ipv4_addr();
        if self.addr.is_some() && now != self.addr {
            log().warn("net", format_args!("address changed from {:?} to {now:?}; draining", self.addr));
            self.drain.drain_all();
        }
        self.addr = now;
    }

    fn track_connections(&mut self) {
        if self.drain.is_empty() {
            return;
        }
        if platform::SHUTDOWN.is_draining() {
            self.drain.drain_all();
        }
        let open = self.drain.open_connections();
        for _ in self.open..open {
            platform::SHUTDOWN.connection_opened();
        }
        for _ in open..self.open {
            platform::SHUTDOWN.connection_closed();
        }
        self.open = open;
    }
}

/// The [`NetPoller`] shared by all cores. Each call works on the calling core's own slot.
#[derive(Debug)]
pub struct Poller;

impl NetPoller for Poller {
    fn poll(&self, core: usize) -> bool {
        with_core(core, CoreState::poll).unwrap_or(false)
    }
    fn next_deadline_us(&self, core: usize) -> Option<u64> {
        with_core(core, |st| st.next_deadline_us).flatten()
    }
    fn open_connections(&self, core: usize) -> usize {
        with_core(core, |st| st.open).unwrap_or(0)
    }
    fn arm_interrupt(&self, core: usize) {
        with_core(core, |st| st.stack.borrow_mut().device_mut().arm_irq());
    }
}

/// Heap memory levels, published as gauges at most once a second. Reading the buddy's free
/// bytes takes its lock, so this runs on core 0 only and not on every poll.
struct HeapGauges {
    managed: Counter,
    used: Counter,
    peak: Counter,
    cached: Counter,
    pooled: Counter,
    next_us: u64,
}
impl HeapGauges {
    fn new(reg: &StatsRegistry) -> Self {
        Self {
            managed: reg.register("heap_managed_bytes"),
            used: reg.register("heap_buddy_used_bytes"),
            peak: reg.register("heap_peak_used_bytes"),
            cached: reg.register("heap_cached_bytes"),
            pooled: reg.register("heap_pooled_bytes"),
            next_us: 0,
        }
    }
    fn publish(&mut self, now_us: u64) {
        if now_us < self.next_us {
            return;
        }
        self.next_us = now_us.saturating_add(1_000_000);
        let heap = &quack_kernel::mm::HEAP;
        let (managed, used, peak) = heap.buddy_usage();
        let b = |v: usize| u64::try_from(v).unwrap_or(u64::MAX);
        self.managed.set(b(managed));
        self.used.set(b(used));
        self.peak.set(b(peak));
        self.cached.set(b(heap.cached_bytes()));
        self.pooled.set(b(heap.pooled_bytes()));
    }
}
