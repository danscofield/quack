//! Spin locks for the heap: a FIFO ticket lock for the buddy allocator and a one-byte
//! lock for per-core caches.
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Proof of a held [`TicketLock`]. Pass it back to [`TicketLock::unlock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "the ticket must be passed to `TicketLock::unlock`"]
pub struct Ticket {
    /// The ticket number taken at arrival.
    pub id: u32,
    /// Tickets waiting or holding at arrival.
    pub ahead: u32,
}

/// FIFO lock. `next` is the next ticket to hand out, `serving` the ticket that may enter.
///
/// Counters use wrapping arithmetic. Equality, not ordering, decides who is served, so
/// wrap-around at `u32::MAX` needs no special case.
#[derive(Debug)]
pub struct TicketLock {
    next: AtomicU32,
    serving: AtomicU32,
}

impl Default for TicketLock {
    fn default() -> Self {
        Self::new()
    }
}

impl TicketLock {
    /// An unlocked lock.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_counters(0)
    }

    /// An unlocked lock whose counters start at `start`.
    #[must_use]
    pub const fn with_counters(start: u32) -> Self {
        Self { next: AtomicU32::new(start), serving: AtomicU32::new(start) }
    }

    /// Takes a ticket and spins until it is served.
    pub fn lock(&self) -> Ticket {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut serving = self.serving.load(Ordering::Acquire);
        // `serving` never passes `id` while this ticket is outstanding.
        let ahead = id.wrapping_sub(serving);
        while serving != id {
            core::hint::spin_loop();
            serving = self.serving.load(Ordering::Acquire);
        }
        Ticket { id, ahead }
    }

    /// Releases the lock. Only the holder writes `serving`.
    pub fn unlock(&self, t: Ticket) {
        self.serving.store(t.id.wrapping_add(1), Ordering::Release);
    }
}

/// Per-cache lock: one byte, the owner takes it on every cached operation.
#[derive(Debug, Default)]
pub struct CacheLock(AtomicBool);

impl CacheLock {
    /// An unlocked lock.
    #[must_use]
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Spins until the lock is taken.
    pub fn lock(&self) {
        while self.0.swap(true, Ordering::Acquire) {
            while self.0.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
        }
    }

    /// Tries to take the lock, giving up after `spins` failed checks. Used by drainers.
    #[must_use]
    pub fn try_lock_bounded(&self, spins: u32) -> bool {
        let mut left = spins;
        loop {
            if !self.0.swap(true, Ordering::Acquire) {
                return true;
            }
            if left == 0 {
                return false;
            }
            left -= 1;
            core::hint::spin_loop();
        }
    }

    /// Releases the lock.
    pub fn unlock(&self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn uncontended_lock_and_unlock() {
        let l = TicketLock::new();
        let t = l.lock();
        assert_eq!(t, Ticket { id: 0, ahead: 0 });
        l.unlock(t);
        let t = l.lock();
        assert_eq!(t, Ticket { id: 1, ahead: 0 });
        l.unlock(t);
    }

    #[test]
    fn second_arrival_sees_one_ahead() {
        let l = TicketLock::new();
        let first = l.lock();
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                let t = l.lock();
                l.unlock(t);
                t
            });
            while l.next.load(Ordering::Relaxed) != 2 {
                std::thread::yield_now();
            }
            l.unlock(first);
            let t = h.join().unwrap();
            assert_eq!(t, Ticket { id: 1, ahead: 1 });
        });
    }

    #[test]
    fn wraps_at_u32_max() {
        let l = TicketLock::with_counters(u32::MAX - 1);
        for expected in [u32::MAX - 1, u32::MAX, 0, 1] {
            let t = l.lock();
            assert_eq!(t, Ticket { id: expected, ahead: 0 });
            l.unlock(t);
        }
    }

    #[test]
    fn threads_increment_under_lock() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let l = TicketLock::with_counters(u32::MAX - 100);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..1000 {
                        let t = l.lock();
                        // Non-atomic read-modify-write: lost updates show a broken lock.
                        let v = COUNT.load(Ordering::Relaxed);
                        COUNT.store(v + 1, Ordering::Relaxed);
                        l.unlock(t);
                    }
                });
            }
        });
        assert_eq!(COUNT.load(Ordering::Relaxed), 4000);
    }

    #[test]
    fn cache_lock_bounded_try() {
        let l = CacheLock::new();
        l.lock();
        assert!(!l.try_lock_bounded(10));
        l.unlock();
        assert!(l.try_lock_bounded(0));
        l.unlock();
    }
}
