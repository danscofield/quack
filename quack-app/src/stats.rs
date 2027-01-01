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
    fn logger_drop_counter_is_mirrored() {
        let reg = StatsRegistry::new();
        let mut m = Mirror::new(&reg, LOG_DROPPED);
        m.sync(3);
        m.sync(3);
        m.sync(7);
        assert_eq!(reg.get(LOG_DROPPED), Some(7));
    }
}
