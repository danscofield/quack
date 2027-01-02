//! Counter registry shared by the platform and the stats module.
#![no_std]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A handle to one named counter. Cloning shares the same underlying value.
#[derive(Clone, Debug, Default)]
pub struct Counter(Arc<AtomicU64>);

impl Counter {
    /// Adds `n` to the counter (wrapping on overflow).
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    /// Adds one to the counter.
    pub fn inc(&self) {
        self.add(1);
    }
    /// Replaces the value, for counters used as gauges (a level, not a running total).
    pub fn set(&self, v: u64) {
        self.0.store(v, Ordering::Relaxed);
    }

    /// Returns the current value.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Minimal spin lock guarding the name table (registration is rare and short).
struct Table {
    locked: AtomicBool,
    entries: UnsafeCell<Vec<(String, Counter)>>,
}

// SAFETY: `entries` is only accessed while `locked` is held, which gives exclusive access.
unsafe impl Sync for Table {}
// SAFETY: the contained data is `Send`, and ownership of the lock moves with it.
unsafe impl Send for Table {}

impl Table {
    fn with<R>(&self, f: impl FnOnce(&mut Vec<(String, Counter)>) -> R) -> R {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the lock is held, so no other reference to `entries` exists.
        let r = f(unsafe { &mut *self.entries.get() });
        self.locked.store(false, Ordering::Release);
        r
    }
}

/// Registry of named `AtomicU64` counters. Cloning shares the same registry.
#[derive(Clone)]
pub struct StatsRegistry(Arc<Table>);

impl core::fmt::Debug for StatsRegistry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StatsRegistry")
            .field("counters", &self.snapshot())
            .finish()
    }
}

impl Default for StatsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl StatsRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(Table {
            locked: AtomicBool::new(false),
            entries: UnsafeCell::new(Vec::new()),
        }))
    }

    /// Registers a counter under `name`, or returns the existing handle if the
    /// name is already registered.
    #[must_use]
    pub fn register(&self, name: &str) -> Counter {
        self.0.with(|entries| {
            if let Some((_, c)) = entries.iter().find(|(n, _)| n == name) {
                return c.clone();
            }
            let c = Counter::default();
            entries.push((name.to_string(), c.clone()));
            c
        })
    }

    /// Returns the value of `name`, if registered.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<u64> {
        self.0
            .with(|e| e.iter().find(|(n, _)| n == name).map(|(_, c)| c.get()))
    }

    /// Returns all counters as `(name, value)` pairs sorted by name.
    #[must_use]
    pub fn snapshot(&self) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = self
            .0
            .with(|e| e.iter().map(|(n, c)| (n.clone(), c.get())).collect());
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_and_snapshot() {
        let r = StatsRegistry::new();
        let rx = r.register("rx_packets");
        let tx = r.register("tx_packets");
        rx.add(5);
        tx.inc();
        assert_eq!(
            r.snapshot(),
            [("rx_packets".to_string(), 5), ("tx_packets".to_string(), 1)]
        );
        assert_eq!(r.get("rx_packets"), Some(5));
        assert_eq!(r.get("missing"), None);
    }

    #[test]
    fn duplicate_registration_shares_counter() {
        let r = StatsRegistry::new();
        let a = r.register("x");
        let b = r.clone().register("x");
        a.inc();
        b.inc();
        assert_eq!(r.snapshot(), [("x".to_string(), 2)]);
    }

    #[test]
    fn concurrent_increments_are_not_lost() {
        extern crate std;
        let r = StatsRegistry::new();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let r = r.clone();
                std::thread::spawn(move || {
                    let c = r.register("n");
                    for _ in 0..1000 {
                        c.inc();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(r.get("n"), Some(4000));
    }
}
