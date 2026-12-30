//! Futex emulation: a hash table of wait queues.
//!
//! Each waiter is a node on its own stack, linked into the bucket chosen by the
//! futex address. A waiter spins on its `woken` flag and executes `wfe` between
//! checks. A waker unlinks nodes under the bucket lock, sets `woken`, and
//! executes `sev` so waiting cores wake up. This works across cores without a
//! scheduler.

use crate::sync::SpinLock;
use crate::{EAGAIN, EINVAL, ETIMEDOUT, Platform};
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// Number of hash buckets. Must be a power of two.
const BUCKETS: usize = 64;

/// Bitset matching every waiter.
pub const BITSET_ANY: u32 = u32::MAX;

#[derive(Debug)]
struct Waiter {
    /// Futex address. Changes only while both involved bucket locks are held.
    addr: AtomicUsize,
    bitset: u32,
    /// Set (under the bucket lock) when a waker has unlinked this node.
    woken: AtomicBool,
    /// Next node in the bucket. Accessed only under the bucket lock.
    next: UnsafeCell<*const Waiter>,
}

#[derive(Debug)]
struct List {
    head: *const Waiter,
    tail: *const Waiter,
}

impl List {
    const fn new() -> Self {
        Self { head: ptr::null(), tail: ptr::null() }
    }

    /// # Safety
    /// `node` must stay valid and pinned until unlinked, and not be in a list.
    unsafe fn push(&mut self, node: *const Waiter) {
        // SAFETY: the caller guarantees `node`; `tail` is a linked node.
        unsafe {
            *(*node).next.get() = ptr::null();
            if self.tail.is_null() {
                self.head = node;
            } else {
                *(*self.tail).next.get() = node;
            }
        }
        self.tail = node;
    }

    /// Unlinks `node` if present. Returns whether it was linked.
    ///
    /// # Safety
    /// All nodes in the list must be valid.
    unsafe fn remove(&mut self, node: *const Waiter) -> bool {
        let mut prev: *const Waiter = ptr::null();
        let mut cur = self.head;
        while !cur.is_null() {
            // SAFETY: linked nodes are valid and we hold the bucket lock.
            let next = unsafe { *(*cur).next.get() };
            if cur == node {
                if prev.is_null() {
                    self.head = next;
                } else {
                    // SAFETY: as above.
                    unsafe { *(*prev).next.get() = next };
                }
                if self.tail == cur {
                    self.tail = prev;
                }
                return true;
            }
            prev = cur;
            cur = next;
        }
        false
    }

    /// Unlinks up to `max` nodes waiting on `addr` whose bitset overlaps `bitset`, in
    /// FIFO order, and calls `f` for each. `f` receives the node after it is
    /// unlinked and must not touch it after publishing `woken`.
    ///
    /// # Safety
    /// All nodes in the list must be valid.
    unsafe fn take(&mut self, addr: usize, bitset: u32, max: u32, mut f: impl FnMut(*const Waiter)) -> u32 {
        let mut taken = 0;
        let mut prev: *const Waiter = ptr::null();
        let mut cur = self.head;
        while !cur.is_null() && taken < max {
            // SAFETY: linked nodes are valid and we hold the bucket lock.
            let (next, matches) = unsafe {
                let n = &*cur;
                (*n.next.get(), n.addr.load(Ordering::Relaxed) == addr && n.bitset & bitset != 0)
            };
            if matches {
                if prev.is_null() {
                    self.head = next;
                } else {
                    // SAFETY: as above.
                    unsafe { *(*prev).next.get() = next };
                }
                if self.tail == cur {
                    self.tail = prev;
                }
                taken += 1;
                f(cur);
            } else {
                prev = cur;
            }
            cur = next;
        }
        taken
    }
}

/// The global wait-queue table.
#[derive(Debug)]
pub struct FutexTable {
    buckets: [SpinLock<List>; BUCKETS],
}

impl Default for FutexTable {
    fn default() -> Self {
        Self::new()
    }
}

fn bucket_index(addr: usize) -> usize {
    // Fibonacci hashing on the word index.
    let h = (addr >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize);
    (h >> (usize::BITS - BUCKETS.trailing_zeros())) & (BUCKETS - 1)
}

/// Wakes one node. Publishing `woken` is the last access.
fn release(node: *const Waiter) {
    // SAFETY: `node` was linked, so the waiter is still spinning on it and
    // cannot return before it sees `woken`.
    unsafe { (*node).woken.store(true, Ordering::Release) };
}

impl FutexTable {
    /// An empty table.
    #[must_use]
    pub const fn new() -> Self {
        Self { buckets: [const { SpinLock::new(List::new()) }; BUCKETS] }
    }

    /// Blocks while `*uaddr == val`.
    ///
    /// `deadline` is an absolute monotonic time in nanoseconds.
    ///
    /// # Errors
    /// `EAGAIN` if `*uaddr != val`, `ETIMEDOUT` after the deadline, `EINVAL` for a zero
    /// bitset or misaligned address.
    ///
    /// # Safety
    /// `uaddr` must point to a readable, live `u32`.
    pub unsafe fn wait<P: Platform + ?Sized>(
        &self,
        p: &P,
        uaddr: *const u32,
        val: u32,
        bitset: u32,
        deadline: Option<u64>,
    ) -> Result<(), i32> {
        let addr = uaddr as usize;
        if bitset == 0 || addr % 4 != 0 {
            return Err(EINVAL);
        }
        let node = Waiter { addr: AtomicUsize::new(addr), bitset, woken: AtomicBool::new(false), next: UnsafeCell::new(ptr::null()) };
        {
            let mut list = self.buckets[bucket_index(addr)].lock();
            // SAFETY: the caller guarantees `uaddr` is readable.
            let cur = unsafe { (*uaddr.cast::<AtomicU32>()).load(Ordering::SeqCst) };
            if cur != val {
                return Err(EAGAIN);
            }
            // SAFETY: `node` stays on this stack until it is unlinked, below.
            unsafe { list.push(&raw const node) };
        }
        loop {
            if node.woken.load(Ordering::Acquire) {
                return Ok(());
            }
            if deadline.is_some_and(|d| p.monotonic_ns() >= d) {
                return self.cancel(&node);
            }
            p.wait_event();
        }
    }

    /// Removes a timed-out waiter, unless a waker got there first.
    fn cancel(&self, node: &Waiter) -> Result<(), i32> {
        loop {
            let addr = node.addr.load(Ordering::Acquire);
            let mut list = self.buckets[bucket_index(addr)].lock();
            if node.addr.load(Ordering::Acquire) != addr {
                continue; // requeued while we took the lock
            }
            if node.woken.load(Ordering::Acquire) {
                return Ok(());
            }
            // SAFETY: nodes in the list are valid waiters.
            let removed = unsafe { list.remove(node) };
            debug_assert!(removed);
            return Err(ETIMEDOUT);
        }
    }

    /// Wakes up to `n` waiters on `uaddr` whose bitset overlaps `bitset`.
    /// Returns the number woken.
    #[must_use]
    pub fn wake<P: Platform + ?Sized>(&self, p: &P, uaddr: usize, n: u32, bitset: u32) -> u32 {
        let woken = {
            let mut list = self.buckets[bucket_index(uaddr)].lock();
            // SAFETY: nodes in the list are valid waiters.
            unsafe { list.take(uaddr, bitset, n, release) }
        };
        if woken > 0 {
            p.send_event();
        }
        woken
    }

    /// Wakes up to `n_wake` waiters on `uaddr` and moves up to `n_requeue` more to
    /// `uaddr2`. When `expected` is set, fails with `EAGAIN` unless `*uaddr`
    /// equals it. Returns woken plus requeued.
    ///
    /// # Errors
    /// `EAGAIN` on a value mismatch, `EINVAL` for a misaligned address.
    ///
    /// # Safety
    /// `uaddr` must be readable when `expected` is set.
    pub unsafe fn requeue<P: Platform + ?Sized>(
        &self,
        p: &P,
        uaddr: usize,
        n_wake: u32,
        n_requeue: u32,
        uaddr2: usize,
        expected: Option<u32>,
    ) -> Result<u32, i32> {
        if uaddr % 4 != 0 || uaddr2 % 4 != 0 {
            return Err(EINVAL);
        }
        let (i, j) = (bucket_index(uaddr), bucket_index(uaddr2));
        let check = || -> Result<(), i32> {
            if let Some(v) = expected {
                // SAFETY: guaranteed by the caller.
                if unsafe { (*(uaddr as *const AtomicU32)).load(Ordering::SeqCst) } != v {
                    return Err(EAGAIN);
                }
            }
            Ok(())
        };
        let mut total = 0;
        if i == j {
            let mut list = self.buckets[i].lock();
            check()?;
            // SAFETY: nodes in the list are valid waiters.
            unsafe {
                total += list.take(uaddr, BITSET_ANY, n_wake, release);
                // Same bucket: retarget in place, without unlinking.
                let mut cur = list.head;
                let mut left = n_requeue;
                while !cur.is_null() && left > 0 {
                    let n = &*cur;
                    if n.addr.load(Ordering::Relaxed) == uaddr {
                        n.addr.store(uaddr2, Ordering::Release);
                        left -= 1;
                        total += 1;
                    }
                    cur = *n.next.get();
                }
            }
        } else {
            // Lock in index order to avoid deadlock.
            let (lo, hi) = if i < j { (i, j) } else { (j, i) };
            let mut g_lo = self.buckets[lo].lock();
            let mut g_hi = self.buckets[hi].lock();
            let (src, dst) = if i < j { (&mut *g_lo, &mut *g_hi) } else { (&mut *g_hi, &mut *g_lo) };
            check()?;
            // SAFETY: nodes in the lists are valid waiters; moved nodes are
            // relinked before the locks drop.
            unsafe {
                total += src.take(uaddr, BITSET_ANY, n_wake, release);
                total += src.take(uaddr, BITSET_ANY, n_requeue, |node| {
                    (*node).addr.store(uaddr2, Ordering::Release);
                    dst.push(node);
                });
            }
        }
        if total > 0 {
            p.send_event();
        }
        Ok(total)
    }
}
