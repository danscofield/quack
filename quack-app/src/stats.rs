//! Mirrors driver, network stack, and logger counters into the [`StatsRegistry`].
//!
//! Those components keep plain counters. Each core calls `sync` with the current values
//! after every poll; the mirror adds only the change since the previous call, so the
//! registry value is the sum over all cores.
use quack_counters::{Counter, StatsRegistry};
use alloc::string::String;
use core::fmt::Write;
use quack_ena::EnaCounters;
use quack_kernel::executor::IdleCounters;
use quack_kernel::irqmode::IrqMode;
use quack_mem::cache::CacheStats;
use quack_mem::HeapStats;
use quack_mem::profile::ProfileSnapshot;
use quack_net::NetCounters;

/// Registry names of the network stack counters, in [`net_values`] order.
pub const NET_NAMES: [&str; 15] = [
    "net_rx_frames",
    "net_rx_accepted",
    "net_rx_filtered",
    "net_rx_dropped_net",
    "net_rx_dropped_oversize",
    "net_rx_dropped_fragment",
    "net_rx_dropped_tcp",
    "net_tx_frames",
    "net_tx_stalled",
    "net_udp_rx_direct",
    "net_udp_tx_direct",
    "net_udp_rx_direct_bytes",
    "net_udp_tx_direct_bytes",
    "net_udp_rx_buffered_bytes",
    "net_udp_tx_buffered_bytes",
];
/// Registry names of the ENA driver counters, in [`ena_values`] order.
pub const ENA_NAMES: [&str; 6] =
    ["ena_tx_frames", "ena_rx_frames", "ena_tx_dropped", "ena_rx_dropped", "ena_tx_errors", "ena_rx_errors"];
/// Registry names of the idle and interrupt counters, in [`irq_values`] order.
pub const IRQ_NAMES: [&str; 11] = [
    "irq_wakes",
    "irq_spurious",
    "irq_rearms",
    "irq_rearm_races",
    "irq_watchdog_hits",
    "spin_turns",
    "spin_hits",
    "spin_misses",
    "parks",
    "sleeps",
    "timer_wakes",
];
/// Registry name of the logger's rate-limit drop counter.
pub const LOG_DROPPED: &str = "log_dropped";

/// Network stack counters as an array matching [`NET_NAMES`].
#[must_use]
pub fn net_values(c: &NetCounters) -> [u64; 15] {
    [
        c.rx_frames, c.rx_accepted, c.rx_filtered, c.rx_dropped_net, c.rx_dropped_oversize,
        c.rx_dropped_fragment, c.rx_dropped_tcp, c.tx_frames, c.tx_stalled,
        c.udp_rx_direct, c.udp_tx_direct, c.udp_rx_direct_bytes, c.udp_tx_direct_bytes,
        c.udp_rx_buffered_bytes, c.udp_tx_buffered_bytes,
    ]
}
/// ENA counters as an array matching [`ENA_NAMES`].
#[must_use]
pub fn ena_values(c: &EnaCounters) -> [u64; 6] {
    [c.tx_frames, c.rx_frames, c.tx_dropped, c.rx_dropped, c.tx_errors, c.rx_errors]
}

/// Idle counters as an array matching [`IRQ_NAMES`].
#[must_use]
pub fn irq_values(c: &IdleCounters) -> [u64; 11] {
    [
        c.irq_wakes,
        c.irq_spurious,
        c.rearms,
        c.rearm_races,
        c.watchdog_hits,
        c.spin_turns,
        c.spin_hits,
        c.spin_misses,
        c.parks,
        c.sleeps,
        c.timer_wakes,
    ]
}
/// The text appended to the end of the heartbeat line: the mode and the idle counters.
///
/// The prefix of the line (`core N: polls P ... qQ rx R`) is left untouched, because the
/// validation script matches it.
#[must_use]
pub fn irq_heartbeat_suffix(mode: IrqMode, c: &IdleCounters) -> String {
    let mut s = String::new();
    let _ = write!(
        s,
        "; irq {mode} wakes {} spurious {} rearms {}/{} spin {}/{} sleeps {} wd {}",
        c.irq_wakes, c.irq_spurious, c.rearms, c.rearm_races, c.spin_hits, c.spin_misses, c.sleeps, c.watchdog_hits
    );
    s
}
/// Per-core counter suffixes, registered as `core<N>_<suffix>`, in [`core_values`] order.
pub const CORE_NAMES: [&str; 10] = [
    "rx_frames",
    "tx_frames",
    "sleep_us",
    "irq_wakes",
    "spin_misses",
    "heap_acquires",
    "heap_contended",
    "heap_spins",
    "heap_wait_ns",
    "heap_hold_ns",
];
/// Per-core values matching [`CORE_NAMES`]. Heap values are zero without the `heap-stats`
/// feature; `tick_hz` converts its tick counts to nanoseconds.
#[must_use]
pub fn core_values(net: &NetCounters, idle: &IdleCounters, heap: &HeapStats, tick_hz: u64) -> [u64; 10] {
    let ns = |ticks: u64| u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(tick_hz.max(1))).unwrap_or(u64::MAX);
    [
        net.rx_frames,
        net.tx_frames,
        idle.sleep_us,
        idle.irq_wakes,
        idle.spin_misses,
        heap.acquires,
        heap.contended,
        heap.spins,
        ns(heap.wait_ticks),
        ns(heap.hold_ticks),
    ]
}
/// Per-core heap cache counter suffixes, registered as `core<N>_<suffix>`, in [`heap_values`]
/// order. `heap_remote_frees` and the `_ns` values stay zero without `heap-stats`.
pub const HEAP_NAMES: [&str; 9] = [
    "heap_hits",
    "heap_misses",
    "heap_refills",
    "heap_drains",
    "heap_drain_all_blocks",
    "heap_direct_allocs",
    "heap_remote_frees",
    "heap_refill_ns",
    "heap_drain_ns",
];
/// Cache counters as an array matching [`HEAP_NAMES`]; `tick_hz` converts ticks to nanoseconds.
#[must_use]
pub fn heap_values(c: &CacheStats, tick_hz: u64) -> [u64; 9] {
    let ns = |ticks: u64| u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(tick_hz.max(1))).unwrap_or(u64::MAX);
    [
        c.hits,
        c.misses,
        c.refills,
        c.drains,
        c.drain_all_blocks,
        c.direct_allocs,
        c.remote_frees,
        ns(c.refill_ticks),
        ns(c.drain_ticks),
    ]
}
/// Short heartbeat text for the cache: hit rate, cached KiB, refills and drains. Starts with a
/// space so it can follow the irq suffix; it is kept short because console lines get truncated.
#[must_use]
pub fn heap_heartbeat_suffix(c: &CacheStats) -> String {
    let total = c.hits.saturating_add(c.misses);
    let pct = if total == 0 { 100 } else { u128::from(c.hits) * 100 / u128::from(total) };
    alloc::format!(" heap hit {pct}% cached {}K refill {} drain {}", c.cached_bytes / 1024, c.refills, c.drains)
}
/// Per-core allocation profile suffixes (`heap-stats`), registered as `core<N>_<suffix>`, in
/// [`heap_profile_values`] order: allocations by order, frees by order, allocations by size.
pub const HEAP_PROFILE_NAMES: [&str; 28] = [
    "heap_alloc_o0", "heap_alloc_o1", "heap_alloc_o2", "heap_alloc_o3", "heap_alloc_o4", "heap_alloc_o5",
    "heap_alloc_o6", "heap_alloc_o7", "heap_alloc_o8", "heap_alloc_o9", "heap_alloc_o10", "heap_alloc_o11",
    "heap_free_o0", "heap_free_o1", "heap_free_o2", "heap_free_o3", "heap_free_o4", "heap_free_o5",
    "heap_free_o6", "heap_free_o7", "heap_free_o8", "heap_free_o9", "heap_free_o10", "heap_free_o11",
    "heap_alloc_sz8", "heap_alloc_sz16", "heap_alloc_sz32", "heap_alloc_sz64",
];
/// Profile counters as an array matching [`HEAP_PROFILE_NAMES`].
#[must_use]
pub fn heap_profile_values(p: &ProfileSnapshot) -> [u64; 28] {
    let mut v = [0; 28];
    v[..12].copy_from_slice(&p.allocs);
    v[12..24].copy_from_slice(&p.frees);
    v[24..].copy_from_slice(&p.sizes);
    v
}
/// A registry counter fed from a source that reports absolute values.
#[derive(Debug)]
pub struct Mirror {
    counter: Counter,
    last: u64,
}
impl Mirror {
    /// Registers `name` (or joins the existing counter of that name).
    #[must_use]
    pub fn new(reg: &StatsRegistry, name: &str) -> Self {
        Self { counter: reg.register(name), last: 0 }
    }
    /// Adds the increase of `value` since the last call. A source that went backwards
    /// (reset) is treated as restarting from `value`.
    pub fn sync(&mut self, value: u64) {
        if value > self.last {
            self.counter.add(value - self.last);
        }
        self.last = value;
    }
}

/// A fixed group of mirrors, one per name.
#[derive(Debug)]
pub struct MirrorSet<const N: usize>([Mirror; N]);
impl<const N: usize> MirrorSet<N> {
    /// Registers every name in `names`.
    #[must_use]
    pub fn new(reg: &StatsRegistry, names: &[&str; N]) -> Self {
        Self(core::array::from_fn(|i| Mirror::new(reg, names[i])))
    }
    /// Registers `core<core>_<name>` for every name in `names`.
    #[must_use]
    pub fn per_core(reg: &StatsRegistry, core: usize, names: &[&str; N]) -> Self {
        Self(core::array::from_fn(|i| Mirror::new(reg, &alloc::format!("core{core}_{}", names[i]))))
    }
    /// Mirrors `values`, in the order of the names given to [`MirrorSet::new`].
    pub fn sync(&mut self, values: [u64; N]) {
        for (m, v) in self.0.iter_mut().zip(values) {
            m.sync(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_names_match_values() {
        let c = CacheStats { hits: 1, misses: 2, refills: 3, drains: 4, drain_all_blocks: 5, direct_allocs: 6, remote_frees: 7, refill_ticks: 8, drain_ticks: 9, ..CacheStats::default() };
        let v = heap_values(&c, 1_000_000_000);
        assert_eq!(v.len(), HEAP_NAMES.len());
        assert_eq!(v, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(HEAP_NAMES[7], "heap_refill_ns");
        assert_eq!(heap_values(&c, 1_000_000)[7], 8_000);
    }
    #[test]
    fn heap_suffix_is_short_and_keeps_the_queue_prefix_matching() {
        let c = CacheStats { hits: 3, misses: 1, refills: 2, drains: 1, cached_bytes: 4096, ..CacheStats::default() };
        let suffix = heap_heartbeat_suffix(&c);
        assert_eq!(suffix, " heap hit 75% cached 4K refill 2 drain 1");
        let line = alloc::format!(
            "core 1: polls 10, net rx 5 tx 6, tcp 0; q0 rx 42 tx 3{}{suffix}",
            irq_heartbeat_suffix(IrqMode::Interrupt, &IdleCounters::default())
        );
        let (_, rest) = line.split_once("core 1: polls ").unwrap();
        assert!(rest.contains(" rx 42") && line.contains("; irq interrupt wakes 0"));
        assert!(line.ends_with(&suffix));
    }
    #[test]
    fn deltas_from_two_cores_add_up_in_the_registry() {
        let reg = StatsRegistry::new();
        let mut a = MirrorSet::new(&reg, &NET_NAMES);
        let mut b = MirrorSet::new(&reg, &NET_NAMES);
        let mut c = NetCounters { rx_frames: 5, tx_frames: 2, ..NetCounters::default() };
        a.sync(net_values(&c));
        c.rx_frames = 9;
        a.sync(net_values(&c));
        b.sync(net_values(&NetCounters { rx_frames: 3, ..NetCounters::default() }));
        assert_eq!(reg.get("net_rx_frames"), Some(12));
        assert_eq!(reg.get("net_tx_frames"), Some(2));
        assert_eq!(reg.get("net_tx_stalled"), Some(0));
    }

    #[test]
    fn ena_counters_use_driver_names_and_reset_is_tolerated() {
        let reg = StatsRegistry::new();
        let mut m = MirrorSet::new(&reg, &ENA_NAMES);
        let c = EnaCounters { tx_frames: 4, rx_errors: 1, ..EnaCounters::default() };
        m.sync(ena_values(&c));
        assert_eq!((reg.get("ena_tx_frames"), reg.get("ena_rx_errors")), (Some(4), Some(1)));
        m.sync([0; 6]);
        m.sync(ena_values(&c));
        assert_eq!(reg.get("ena_tx_frames"), Some(8));
    }

    #[test]
    fn heap_profile_values_follow_the_names() {
        let mut p = ProfileSnapshot::default();
        p.allocs[11] = 1;
        p.frees[0] = 2;
        p.sizes[3] = 3;
        let v = heap_profile_values(&p);
        let at = |n: &str| v[HEAP_PROFILE_NAMES.iter().position(|x| *x == n).unwrap()];
        assert_eq!((at("heap_alloc_o11"), at("heap_free_o0"), at("heap_alloc_sz64"), at("heap_alloc_o0")), (1, 2, 3, 0));
    }
    #[test]
    fn logger_drop_counter_is_mirrored() {
        let reg = StatsRegistry::new();
        let mut m = Mirror::new(&reg, LOG_DROPPED);
        m.sync(3);
        m.sync(3);
        m.sync(7);
        assert_eq!(reg.get(LOG_DROPPED), Some(7));
    }
}
