//! Executor policy shared by all cores (pure, host-tested): the adaptive idle
//! interval, wake-deadline selection, kernel-section tracking for the panic
//! policy, and secondary core assignment. The tokio glue is in `runtime`.
use crate::irqmode::{FallbackReason, IrqMode};
use crate::percpu::MAX_CORES;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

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

/// Shortest spin window in microseconds.
pub const MIN_SPIN_US: u32 = 10;
/// Longest spin window in microseconds.
pub const MAX_SPIN_US: u32 = 50;
/// Interrupt-mode sleep cap with no open connection.
pub const IRQ_IDLE_CAP_US: u32 = 10_000;
/// Interrupt-mode sleep cap with at least one open connection.
pub const IRQ_OPEN_CAP_US: u32 = 1_000;
/// Poll-mode sleep cap with no open connection.
pub const POLL_IDLE_CAP_US: u32 = MAX_INTERVAL_US;
/// Poll-mode sleep cap with at least one open connection.
pub const POLL_OPEN_CAP_US: u32 = 1_000;
/// Consecutive timer wake-ups that find work without an LPI before demotion to poll mode.
pub const DEMOTE_AFTER_MISSES: u32 = 16;

/// Spin window. Doubles on a hit, halves on a miss, always within
/// [`MIN_SPIN_US`, `MAX_SPIN_US`].
#[derive(Clone, Copy, Debug)]
pub struct SpinPolicy {
    window_us: u32,
}

impl SpinPolicy {
    /// Creates a policy at the shortest window.
    #[must_use]
    pub const fn new() -> Self {
        Self { window_us: MIN_SPIN_US }
    }
    /// Current window in microseconds.
    #[must_use]
    pub const fn window_us(self) -> u32 {
        self.window_us
    }
    /// A spin episode found work: double the window, up to the maximum.
    pub fn on_hit(&mut self) {
        self.window_us = self.window_us.saturating_mul(2).min(MAX_SPIN_US);
    }
    /// A spin episode ended empty: halve the window, down to the minimum.
    pub fn on_miss(&mut self) {
        self.window_us = (self.window_us / 2).max(MIN_SPIN_US);
    }
}

impl Default for SpinPolicy {
    fn default() -> Self {
        Self::new()
    }
}

/// Longest sleep in microseconds for `mode` with `open_connections` open on the core.
#[must_use]
pub const fn sleep_cap_us(mode: IrqMode, open_connections: usize) -> u32 {
    match (mode, open_connections > 0) {
        (IrqMode::Interrupt, false) => IRQ_IDLE_CAP_US,
        (IrqMode::Interrupt, true) => IRQ_OPEN_CAP_US,
        (IrqMode::Poll(_), false) => POLL_IDLE_CAP_US,
        (IrqMode::Poll(_), true) => POLL_OPEN_CAP_US,
    }
}

/// Everything [`idle_turn`] needs from the platform.
pub trait IdleEnv {
    /// Current time in microseconds.
    fn now_us(&self) -> u64;
    /// Polls the core's queue pair and stack; true when anything happened.
    fn poll(&mut self) -> bool;
    /// Network stack deadline in microseconds, if any.
    fn net_deadline_us(&self) -> Option<u64>;
    /// Open connections on this core.
    fn open_connections(&self) -> usize;
    /// Writes the queue pair's interrupt unmask register.
    fn arm_interrupt(&mut self);
}

/// Result of one idle turn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IdleOutcome {
    /// Return to the executor without sleeping.
    Run,
    /// Arm the timer for `until_us` and wait for an interrupt.
    Sleep {
        /// Wake-up time in microseconds.
        until_us: u64,
    },
}

/// Snapshot of a core's idle counters.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct IdleCounters {
    /// Idle turns that reached the spin or sleep decision.
    pub parks: u64,
    /// Turns that polled again instead of sleeping.
    pub spin_turns: u64,
    /// Spin episodes that found work.
    pub spin_hits: u64,
    /// Spin episodes that ended empty.
    pub spin_misses: u64,
    /// Sleeps requested.
    pub sleeps: u64,
    /// Unmask register writes.
    pub rearms: u64,
    /// Post-arm polls that found work.
    pub rearm_races: u64,
    /// LPIs taken.
    pub irq_wakes: u64,
    /// Wake-ups by LPI after which the poll found nothing.
    pub irq_spurious: u64,
    /// Timer wake-ups that found work while armed.
    pub watchdog_hits: u64,
    /// Timer wake-ups.
    pub timer_wakes: u64,
    /// Microseconds spent in `wfi`. The rest of the wall time the core was awake.
    pub sleep_us: u64,
}

const REASONS: [FallbackReason; 13] = [
    FallbackReason::Disabled,
    FallbackReason::NicHasNoInterrupts,
    FallbackReason::NoIts,
    FallbackReason::NoLpiSupport,
    FallbackReason::LpisPreEnabled,
    FallbackReason::NoIort,
    FallbackReason::NoIortMapping,
    FallbackReason::ItsInitFailed,
    FallbackReason::TooFewVectors,
    FallbackReason::DeviceRejected,
    FallbackReason::AttachFailed,
    FallbackReason::SelfTestFailed,
    FallbackReason::LostInterrupts,
];

fn encode_mode(m: IrqMode) -> u8 {
    match m {
        IrqMode::Interrupt => 0,
        IrqMode::Poll(r) => REASONS.iter().position(|&x| x == r).map_or(1, |i| i as u8 + 1),
    }
}

fn decode_mode(v: u8) -> IrqMode {
    match v {
        0 => IrqMode::Interrupt,
        n => IrqMode::Poll(REASONS.get(usize::from(n) - 1).copied().unwrap_or(FallbackReason::Disabled)),
    }
}

/// Per-core idle state. All fields are atomics so the static is `Sync` and the LPI and timer
/// handlers can set `armed` and `wake`. Everything else is touched only by the owning core.
#[derive(Debug)]
#[repr(align(128))]
pub struct CoreIdle {
    window_us: AtomicU32,
    interval_us: AtomicU32,
    spin_until_us: AtomicU64,
    spun_empty: AtomicBool,
    /// Encoded [`IrqMode`]; 1 is `Poll(Disabled)`.
    mode: AtomicU8,
    armed: AtomicBool,
    wake: AtomicBool,
    slept: AtomicBool,
    missed: AtomicU32,
    irqs_at_sleep: AtomicU64,
    parks: AtomicU64,
    spin_turns: AtomicU64,
    spin_hits: AtomicU64,
    spin_misses: AtomicU64,
    sleeps: AtomicU64,
    rearms: AtomicU64,
    rearm_races: AtomicU64,
    irq_wakes: AtomicU64,
    irq_spurious: AtomicU64,
    watchdog_hits: AtomicU64,
    timer_wakes: AtomicU64,
    sleep_us: AtomicU64,
}

impl CoreIdle {
    /// Creates idle state in poll mode (`Disabled`) with the shortest spin window and interval.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            window_us: AtomicU32::new(MIN_SPIN_US),
            interval_us: AtomicU32::new(MIN_INTERVAL_US),
            spin_until_us: AtomicU64::new(0),
            spun_empty: AtomicBool::new(false),
            mode: AtomicU8::new(1),
            armed: AtomicBool::new(false),
            wake: AtomicBool::new(false),
            slept: AtomicBool::new(false),
            missed: AtomicU32::new(0),
            irqs_at_sleep: AtomicU64::new(0),
            parks: AtomicU64::new(0),
            spin_turns: AtomicU64::new(0),
            spin_hits: AtomicU64::new(0),
            spin_misses: AtomicU64::new(0),
            sleeps: AtomicU64::new(0),
            rearms: AtomicU64::new(0),
            rearm_races: AtomicU64::new(0),
            irq_wakes: AtomicU64::new(0),
            irq_spurious: AtomicU64::new(0),
            watchdog_hits: AtomicU64::new(0),
            timer_wakes: AtomicU64::new(0),
            sleep_us: AtomicU64::new(0),
        }
    }

    /// Current mode of the core.
    #[must_use]
    pub fn mode(&self) -> IrqMode {
        decode_mode(self.mode.load(Ordering::Relaxed))
    }
    /// Sets the mode (attach, self-test failure, demotion).
    pub fn set_mode(&self, mode: IrqMode) {
        self.mode.store(encode_mode(mode), Ordering::Relaxed);
    }
    /// True while the queue pair's interrupt is unmasked.
    #[must_use]
    pub fn armed(&self) -> bool {
        self.armed.load(Ordering::Relaxed)
    }
    /// Current spin window in microseconds.
    #[must_use]
    pub fn spin_window_us(&self) -> u32 {
        self.window_us.load(Ordering::Relaxed)
    }
    /// Current poll-mode back-off interval in microseconds.
    #[must_use]
    pub fn interval_us(&self) -> u32 {
        self.interval_us.load(Ordering::Relaxed)
    }
    /// End of the spin window in microseconds.
    #[must_use]
    pub fn spin_until_us(&self) -> u64 {
        self.spin_until_us.load(Ordering::Relaxed)
    }

    /// LPI handler: counts the interrupt, clears `armed` (the device masked the vector) and sets
    /// the wake flag.
    pub fn on_lpi(&self) {
        self.irq_wakes.fetch_add(1, Ordering::Relaxed);
        self.armed.store(false, Ordering::Relaxed);
        self.wake.store(true, Ordering::Release);
    }
    /// Adds `us` microseconds spent asleep in `wfi`.
    pub fn add_sleep_us(&self, us: u64) {
        self.sleep_us.fetch_add(us, Ordering::Relaxed);
    }
    /// Timer handler: sets the wake flag.
    pub fn on_timer(&self) {
        self.wake.store(true, Ordering::Release);
    }
    /// Clears the wake flag. Call before the poll of an idle turn.
    pub fn clear_wake(&self) {
        self.wake.store(false, Ordering::Relaxed);
    }
    /// Tests and clears the wake flag.
    pub fn take_wake(&self) -> bool {
        self.wake.swap(false, Ordering::Acquire)
    }

    /// Counter snapshot.
    #[must_use]
    pub fn counters(&self) -> IdleCounters {
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        IdleCounters {
            parks: l(&self.parks),
            spin_turns: l(&self.spin_turns),
            spin_hits: l(&self.spin_hits),
            spin_misses: l(&self.spin_misses),
            sleeps: l(&self.sleeps),
            rearms: l(&self.rearms),
            rearm_races: l(&self.rearm_races),
            irq_wakes: l(&self.irq_wakes),
            irq_spurious: l(&self.irq_spurious),
            watchdog_hits: l(&self.watchdog_hits),
            timer_wakes: l(&self.timer_wakes),
            sleep_us: l(&self.sleep_us),
        }
    }

    /// Records a timer wake-up. `found_work` is whether the poll after it found work. After
    /// [`DEMOTE_AFTER_MISSES`] consecutive wake-ups that found work while armed with no LPI in
    /// between, the core drops to poll mode with `LostInterrupts`. Returns true on demotion.
    pub fn note_timer_wake(&self, found_work: bool) -> bool {
        self.timer_wakes.fetch_add(1, Ordering::Relaxed);
        let irq_since = self.irq_wakes.load(Ordering::Relaxed) != self.irqs_at_sleep.load(Ordering::Relaxed);
        if self.mode() == IrqMode::Interrupt && self.armed() && found_work && !irq_since {
            self.watchdog_hits.fetch_add(1, Ordering::Relaxed);
            let n = self.missed.fetch_add(1, Ordering::Relaxed) + 1;
            if n >= DEMOTE_AFTER_MISSES {
                self.set_mode(IrqMode::Poll(FallbackReason::LostInterrupts));
                self.armed.store(false, Ordering::Relaxed);
                self.interval_us.store(MIN_INTERVAL_US, Ordering::Relaxed);
                return true;
            }
        } else if irq_since {
            self.missed.store(0, Ordering::Relaxed);
        }
        false
    }

    /// A poll found work at `now_us`: score the episode, extend the window, reset the interval.
    fn on_activity(&self, now_us: u64) {
        if self.spun_empty.swap(false, Ordering::Relaxed) {
            let mut s = SpinPolicy { window_us: self.spin_window_us() };
            s.on_hit();
            self.window_us.store(s.window_us(), Ordering::Relaxed);
            self.spin_hits.fetch_add(1, Ordering::Relaxed);
        }
        let until = now_us.saturating_add(u64::from(self.spin_window_us()));
        self.spin_until_us.store(until, Ordering::Relaxed);
        self.interval_us.store(MIN_INTERVAL_US, Ordering::Relaxed);
        self.slept.store(false, Ordering::Relaxed);
    }

    /// The window ended: an episode with empty turns is a miss.
    fn close_episode(&self) {
        if self.spun_empty.swap(false, Ordering::Relaxed) {
            let mut s = SpinPolicy { window_us: self.spin_window_us() };
            s.on_miss();
            self.window_us.store(s.window_us(), Ordering::Relaxed);
            self.spin_misses.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Default for CoreIdle {
    fn default() -> Self {
        Self::new()
    }
}

/// One idle turn of a core: poll, spin inside the window, otherwise arm (interrupt mode) and
/// decide the sleep deadline.
pub fn idle_turn<E: IdleEnv>(st: &CoreIdle, env: &mut E) -> IdleOutcome {
    if env.poll() {
        st.on_activity(env.now_us());
        return IdleOutcome::Run;
    }
    let now = env.now_us();
    st.parks.fetch_add(1, Ordering::Relaxed);
    if st.slept.swap(false, Ordering::Relaxed) && st.irq_wakes.load(Ordering::Relaxed) != st.irqs_at_sleep.load(Ordering::Relaxed) {
        st.irq_spurious.fetch_add(1, Ordering::Relaxed);
    }

    if now < st.spin_until_us() {
        st.spun_empty.store(true, Ordering::Relaxed);
        st.spin_turns.fetch_add(1, Ordering::Relaxed);
        return IdleOutcome::Run;
    }
    st.close_episode();

    let mode = st.mode();
    let cap = sleep_cap_us(mode, env.open_connections());
    let until_us = match mode {
        IrqMode::Interrupt => {
            if !st.armed() {
                env.arm_interrupt();
                st.armed.store(true, Ordering::Relaxed);
                st.rearms.fetch_add(1, Ordering::Relaxed);
                // A completion that landed before the write raises no message.
                if env.poll() {
                    st.rearm_races.fetch_add(1, Ordering::Relaxed);
                    st.on_activity(env.now_us());
                    return IdleOutcome::Run;
                }
            }
            wake_deadline_us(env.now_us(), cap, env.net_deadline_us())
        }
        IrqMode::Poll(_) => {
            let interval = st.interval_us().min(cap);
            let d = wake_deadline_us(now, interval, env.net_deadline_us());
            st.interval_us.store(interval.saturating_mul(2).min(cap), Ordering::Relaxed);
            d
        }
    };
    st.irqs_at_sleep.store(st.irq_wakes.load(Ordering::Relaxed), Ordering::Relaxed);
    st.slept.store(true, Ordering::Relaxed);
    st.sleeps.fetch_add(1, Ordering::Relaxed);
    IdleOutcome::Sleep { until_us: until_us.max(now) }
}

/// Per-core idle state.
// `CoreIdle` is 128-byte aligned, so each core's counters sit on their own cache lines.
pub static IDLE: [CoreIdle; MAX_CORES] = [const { CoreIdle::new() }; MAX_CORES];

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
    // One cache line per core: every idle turn enters and leaves a section.
    depth: [crate::percpu::CachePadded<AtomicU32>; MAX_CORES],
}

impl KernelSections {
    /// Creates a table with no active sections.
    #[must_use]
    // The real table is the `KERNEL` static, which is built at compile time, not on a stack.
    #[allow(clippy::large_stack_arrays)]
    pub const fn new() -> Self {
        Self { depth: [const { crate::percpu::CachePadded::new(AtomicU32::new(0)) }; MAX_CORES] }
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

    struct Env {
        now: u64,
        work: alloc_free::Script,
        armed_calls: u32,
        deadline: Option<u64>,
        open: usize,
    }
    mod alloc_free {
        /// Poll results consumed in order; empty afterwards.
        pub struct Script(pub [bool; 4], pub usize);
    }
    impl IdleEnv for Env {
        fn now_us(&self) -> u64 {
            self.now
        }
        fn poll(&mut self) -> bool {
            let r = self.work.0.get(self.work.1).copied().unwrap_or(false);
            self.work.1 += 1;
            r
        }
        fn net_deadline_us(&self) -> Option<u64> {
            self.deadline
        }
        fn open_connections(&self) -> usize {
            self.open
        }
        fn arm_interrupt(&mut self) {
            self.armed_calls += 1;
        }
    }
    fn env(now: u64, work: [bool; 4]) -> Env {
        Env { now, work: alloc_free::Script(work, 0), armed_calls: 0, deadline: None, open: 0 }
    }

    #[test]
    fn spin_window_bounds() {
        let mut s = SpinPolicy::new();
        assert_eq!(s.window_us(), 10);
        for _ in 0..5 {
            s.on_hit();
        }
        assert_eq!(s.window_us(), 50);
        for _ in 0..5 {
            s.on_miss();
        }
        assert_eq!(s.window_us(), 10);
    }

    #[test]
    fn caps_follow_mode_and_connections() {
        let p = IrqMode::Poll(FallbackReason::NoIts);
        assert_eq!(sleep_cap_us(IrqMode::Interrupt, 0), 10_000);
        assert_eq!(sleep_cap_us(IrqMode::Interrupt, 1), 1_000);
        assert_eq!(sleep_cap_us(p, 0), 1_000);
        assert_eq!(sleep_cap_us(p, 3), 1_000);
    }

    #[test]
    fn spins_after_work_then_arms_and_sleeps() {
        let st = CoreIdle::new();
        st.set_mode(IrqMode::Interrupt);
        assert_eq!(idle_turn(&st, &mut env(100, [true, false, false, false])), IdleOutcome::Run);
        assert_eq!(st.spin_until_us(), 110);
        // Inside the window: no arm, no sleep.
        let mut e = env(105, [false; 4]);
        assert_eq!(idle_turn(&st, &mut e), IdleOutcome::Run);
        assert_eq!(e.armed_calls, 0);
        // Window elapsed: miss, arm, sleep up to the idle cap.
        let mut e = env(200, [false; 4]);
        assert_eq!(idle_turn(&st, &mut e), IdleOutcome::Sleep { until_us: 200 + 10_000 });
        assert_eq!((e.armed_calls, st.counters().spin_misses, st.counters().rearms), (1, 1, 1));
        assert!(st.armed());
        // Still armed: no second unmask write; net deadline bounds the sleep.
        let mut e = env(300, [false; 4]);
        e.deadline = Some(350);
        assert_eq!(idle_turn(&st, &mut e), IdleOutcome::Sleep { until_us: 350 });
        assert_eq!(e.armed_calls, 0);
        // An LPI disarms; the next empty turn re-arms.
        st.on_lpi();
        assert!(st.take_wake());
        assert!(!st.armed());
    }

    #[test]
    fn rearm_race_runs_without_sleeping() {
        let st = CoreIdle::new();
        st.set_mode(IrqMode::Interrupt);
        let mut e = env(500, [false, true, false, false]);
        assert_eq!(idle_turn(&st, &mut e), IdleOutcome::Run);
        assert_eq!(st.counters().rearm_races, 1);
    }

    #[test]
    fn poll_mode_backs_off_to_cap() {
        let st = CoreIdle::new();
        let mut last = 0;
        for i in 0..8 {
            let now = 10_000 * (i + 1);
            let IdleOutcome::Sleep { until_us } = idle_turn(&st, &mut env(now, [false; 4])) else { panic!() };
            last = until_us - now;
        }
        assert_eq!(last, 1000);
    }

    #[test]
    fn demotes_after_lost_interrupts() {
        let st = CoreIdle::new();
        st.set_mode(IrqMode::Interrupt);
        for i in 0..DEMOTE_AFTER_MISSES {
            let _ = idle_turn(&st, &mut env(u64::from(i) * 100_000, [false; 4]));
            assert_eq!(st.mode(), IrqMode::Interrupt);
            let demoted = st.note_timer_wake(true);
            assert_eq!(demoted, i + 1 == DEMOTE_AFTER_MISSES);
        }
        assert_eq!(st.mode(), IrqMode::Poll(FallbackReason::LostInterrupts));
    }

    #[test]
    fn lpi_resets_demotion_count() {
        let st = CoreIdle::new();
        st.set_mode(IrqMode::Interrupt);
        for _ in 0..DEMOTE_AFTER_MISSES - 1 {
            let _ = idle_turn(&st, &mut env(1_000_000, [false; 4]));
            assert!(!st.note_timer_wake(true));
        }
        let _ = idle_turn(&st, &mut env(2_000_000, [false; 4]));
        st.on_lpi();
        assert!(!st.note_timer_wake(true));
        for _ in 0..DEMOTE_AFTER_MISSES - 1 {
            let _ = idle_turn(&st, &mut env(3_000_000, [false; 4]));
            assert!(!st.note_timer_wake(true));
        }
        assert_eq!(st.mode(), IrqMode::Interrupt);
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
