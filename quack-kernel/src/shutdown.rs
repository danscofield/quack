//! Power-button shutdown: drain, then power off after connections close or a grace period.
//!
//! The GED interrupt handler calls [`Shutdown::request`]. The QUIC server checks
//! [`Shutdown::is_draining`] before accepting handshakes and reports
//! connection counts with [`Shutdown::connection_opened`] and
//! [`Shutdown::connection_closed`]. Whoever polls ([`Shutdown::poll`]) calls PSCI
//! `SYSTEM_OFF` when it returns [`Action::PowerOff`].
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
/// Grace period between the power-button event and `SYSTEM_OFF`, in microseconds.
pub const GRACE_MICROS: u64 = 5_000_000;
/// What the poller must do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing to do yet.
    Wait,
    /// Call PSCI `SYSTEM_OFF`.
    PowerOff,
}
/// Shutdown state shared between interrupt handlers and the executor.
#[derive(Debug)]
pub struct Shutdown {
    /// Request time in microseconds plus one; 0 means no request.
    requested: AtomicU64,
    open: AtomicUsize,
}
impl Shutdown {
    /// Creates idle state.
    #[must_use]
    pub const fn new() -> Self {
        Self { requested: AtomicU64::new(0), open: AtomicUsize::new(0) }
    }
    /// Records the power-button event at `now_us`. Returns true for the first request.
    pub fn request(&self, now_us: u64) -> bool {
        self.requested.compare_exchange(0, now_us.saturating_add(1), Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
    /// True once a request was recorded. New handshakes must be refused.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.requested.load(Ordering::Acquire) != 0
    }
    /// The time in microseconds at which the grace period ends, if draining.
    #[must_use]
    pub fn deadline_us(&self) -> Option<u64> {
        match self.requested.load(Ordering::Acquire) {
            0 => None,
            r => Some((r - 1).saturating_add(GRACE_MICROS)),
        }
    }
    /// Counts an established connection.
    pub fn connection_opened(&self) {
        self.open.fetch_add(1, Ordering::AcqRel);
    }
    /// Counts a closed connection. Extra calls saturate at zero.
    pub fn connection_closed(&self) {
        let _ = self.open.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    }
    /// Open connection count.
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }
    /// Decides whether to power off at `now_us`: when draining and either no
    /// connection is open or the grace period has elapsed.
    #[must_use]
    pub fn poll(&self, now_us: u64) -> Action {
        match self.deadline_us() {
            Some(d) if self.open_connections() == 0 || now_us >= d => Action::PowerOff,
            _ => Action::Wait,
        }
    }
}
impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_waits() {
        let s = Shutdown::new();
        assert!(!s.is_draining());
        assert_eq!(s.poll(u64::MAX), Action::Wait);
    }
    #[test]
    fn powers_off_when_connections_close() {
        let s = Shutdown::new();
        s.connection_opened();
        s.connection_opened();
        assert!(s.request(1_000));
        assert!(!s.request(2_000), "only the first request counts");
        assert!(s.is_draining());
        assert_eq!(s.poll(2_000), Action::Wait);
        s.connection_closed();
        assert_eq!(s.poll(2_000), Action::Wait);
        s.connection_closed();
        assert_eq!(s.poll(2_000), Action::PowerOff);
    }
    #[test]
    fn grace_period_expires() {
        let s = Shutdown::new();
        s.connection_opened();
        s.request(100);
        assert_eq!(s.deadline_us(), Some(100 + GRACE_MICROS));
        assert_eq!(s.poll(100 + GRACE_MICROS - 1), Action::Wait);
        assert_eq!(s.poll(100 + GRACE_MICROS), Action::PowerOff);
    }
    #[test]
    fn close_saturates() {
        let s = Shutdown::new();
        s.connection_closed();
        assert_eq!(s.open_connections(), 0);
    }
}
