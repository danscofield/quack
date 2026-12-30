//! Executor policy shared by all cores (pure, host-tested): the adaptive idle
//! interval, wake-deadline selection, kernel-section tracking for the panic
//! policy, and secondary core assignment. The tokio glue is in `runtime`.
use crate::percpu::MAX_CORES;
use core::sync::atomic::{AtomicU32, Ordering};

/// Shortest idle wake interval in microseconds.
pub const MIN_INTERVAL_US: u32 = 50;
/// Longest idle wake interval in microseconds.
pub const MAX_INTERVAL_US: u32 = 1000;

/// Adaptive idle interval of one core. Each idle turn doubles the interval up
/// to [`MAX_INTERVAL_US`]; any network or task activity resets it to
/// [`MIN_INTERVAL_US`].
#[derive(Debug)]
pub struct IdlePolicy {
    interval_us: AtomicU32,
}

impl IdlePolicy {
    /// Creates a policy at the shortest interval.
    #[must_use]
    pub const fn new() -> Self {
        Self { interval_us: AtomicU32::new(MIN_INTERVAL_US) }
    }
    /// Current interval in microseconds.
    #[must_use]
    pub fn interval_us(&self) -> u32 {
        self.interval_us.load(Ordering::Relaxed)
    }
    /// Records an idle turn and lengthens the interval.
    pub fn on_idle(&self) {
        let next = self.interval_us().saturating_mul(2).min(MAX_INTERVAL_US);
        self.interval_us.store(next, Ordering::Relaxed);
    }
    /// Records activity and shortens the interval to the minimum.
    pub fn on_activity(&self) {
        self.interval_us.store(MIN_INTERVAL_US, Ordering::Relaxed);
    }
}

impl Default for IdlePolicy {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-core idle policies.
pub static IDLE: [IdlePolicy; MAX_CORES] = [const { IdlePolicy::new() }; MAX_CORES];

/// Time of the next timer wakeup in microseconds: the earlier of
/// `now_us + interval_us` and the network stack's deadline.
#[must_use]
pub fn wake_deadline_us(now_us: u64, interval_us: u32, net_deadline_us: Option<u64>) -> u64 {
    let adaptive = now_us.saturating_add(u64::from(interval_us));
    net_deadline_us.map_or(adaptive, |d| d.min(adaptive))
}

/// Counts of active kernel sections per core. A panic on a core with a
/// nonzero count is a `Kernel_Runtime` panic and halts; otherwise it unwinds to
/// the task boundary.
#[derive(Debug)]
pub struct KernelSections {
    depth: [AtomicU32; MAX_CORES],
}

impl KernelSections {
    /// Creates a table with no active sections.
    #[must_use]
    pub const fn new() -> Self {
        Self { depth: [const { AtomicU32::new(0) }; MAX_CORES] }
    }
    /// Enters a kernel section on `core`. Out-of-range ids are ignored.
    pub fn enter(&self, core: usize) {
        if let Some(d) = self.depth.get(core) {
            d.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// Leaves a kernel section on `core`.
    pub fn exit(&self, core: usize) {
        if let Some(d) = self.depth.get(core) {
            let _ = d.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        }
    }
    /// True while `core` runs kernel code. Unknown cores count as kernel.
    #[must_use]
    pub fn in_kernel(&self, core: usize) -> bool {
        self.depth.get(core).is_none_or(|d| d.load(Ordering::Relaxed) > 0)
    }
}

impl Default for KernelSections {
    fn default() -> Self {
        Self::new()
    }
}

/// Kernel sections of all cores.
pub static KERNEL: KernelSections = KernelSections::new();

/// Assigns dense core ids 1.. to every MADT core except the boot core.
/// Writes `(dense_id, mpidr)` pairs into `out` and returns how many.
#[must_use]
pub fn secondary_targets(madt_cores: &[u64], boot_mpidr: u64, out: &mut [(usize, u64)]) -> usize {
    // Affinity fields only; MPIDR carries other bits (MT, U, RES1).
    const AFF: u64 = 0xFF_00FF_FFFF;
    let mut n = 0;
    for &m in madt_cores.iter().filter(|&&m| m & AFF != boot_mpidr & AFF) {
        if n == out.len() || n + 1 >= MAX_CORES {
            break;
        }
        out[n] = (n + 1, m & AFF);
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_backs_off_and_resets() {
        let p = IdlePolicy::new();
        assert_eq!(p.interval_us(), 50);
        for _ in 0..10 {
            p.on_idle();
        }
        assert_eq!(p.interval_us(), MAX_INTERVAL_US);
        p.on_activity();
        assert_eq!(p.interval_us(), MIN_INTERVAL_US);
    }

    #[test]
    fn wake_is_earliest_deadline() {
        assert_eq!(wake_deadline_us(1000, 100, None), 1100);
        assert_eq!(wake_deadline_us(1000, 100, Some(1050)), 1050);
        assert_eq!(wake_deadline_us(1000, 100, Some(5000)), 1100);
        assert_eq!(wake_deadline_us(u64::MAX, 100, None), u64::MAX);
    }

    #[test]
    fn kernel_sections_nest() {
        let k = KernelSections::new();
        assert!(!k.in_kernel(2));
        k.enter(2);
        k.enter(2);
        k.exit(2);
        assert!(k.in_kernel(2));
        k.exit(2);
        k.exit(2);
        assert!(!k.in_kernel(2));
        assert!(k.in_kernel(MAX_CORES));
    }

    #[test]
    fn secondaries_skip_boot_core() {
        let cores = [0x0, 0x100, 0x200, 0x300];
        let mut out = [(0, 0); 8];
        let n = secondary_targets(&cores, 0x100, &mut out);
        assert_eq!(&out[..n], &[(1, 0x0), (2, 0x200), (3, 0x300)]);
        let mut small = [(0, 0); 1];
        assert_eq!(secondary_targets(&cores, 0x100, &mut small), 1);
    }
}
