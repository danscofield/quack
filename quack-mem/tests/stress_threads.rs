//! Multi-threaded stress test of spec heap-pcp (task 9.9): four threads with distinct core ids
//! share one `Heap` over a small arena, allocate and free random layouts (including blocks
//! handed to other threads), drain periodically, fail allocations concurrently, and the heap
//! must recover to its initial state (Property 2).
#![allow(clippy::missing_panics_doc)]
mod model;
use model::{Harness, Kind, set_thread_core};
use quack_mem::{DmaAllocator, Heap, PAGE_SIZE};
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Barrier, Mutex};
use std::time::Duration;

const THREADS: usize = 4;
const ROUNDS: usize = 40;
const OPS_PER_ROUND: usize = 1500;
const ARENA: usize = 256 << 10;
const MAX_LOCAL: usize = 40;
const BASE_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

/// A live block that may move between threads.
struct Item {
    addr: usize,
    size: usize,
    align: usize,
    fill: u8,
    kind: Kind,
}
// SAFETY: a block is plain memory owned by whoever holds the item; `DmaBuf` is a pointer pair.
unsafe impl Send for Item {}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 16) as usize % n
    }
}

struct Shared<'a> {
    heap: &'a Heap,
    handoff: Mutex<Vec<Item>>,
    barrier: Barrier,
    failures: AtomicUsize,
    allocs: AtomicUsize,
    remote_frees: AtomicUsize,
}

fn fill_block(addr: usize, size: usize, fill: u8) {
    // SAFETY: the block is `size` bytes and exclusively ours.
    unsafe { std::ptr::write_bytes(addr as *mut u8, fill, size) };
}

fn release(heap: &Heap, it: &Item, tid: usize, seed: u64) {
    // SAFETY: the block is live, `size` bytes, and was filled by its owner.
    let bytes = unsafe { std::slice::from_raw_parts(it.addr as *const u8, it.size) };
    if let Some(i) = bytes.iter().position(|&x| x != it.fill) {
        panic!(
            "thread {tid} seed {seed:#x}: block {:#x} size {} align {} corrupted at {i}: {:#x} != {:#x}",
            it.addr, it.size, it.align, bytes[i], it.fill
        );
    }
    match it.kind {
        Kind::Heap => {
            let layout = Layout::from_size_align(it.size, it.align).unwrap();
            // SAFETY: allocated with this layout, not yet freed.
            unsafe { heap.dealloc(it.addr as *mut u8, layout) };
        }
        Kind::Pages(n) => {
            // SAFETY: from `alloc_pages(n)`, not yet freed.
            unsafe { heap.free_pages(std::ptr::NonNull::new(it.addr as *mut u8).unwrap(), n) };
        }
        // SAFETY: from `DmaAllocator::alloc` on this heap, not yet freed.
        Kind::Dma(buf) => unsafe { DmaAllocator::new(heap).free(buf) },
    }
}

fn random_layout(rng: &mut Rng) -> (usize, usize) {
    let size = match rng.below(10) {
        0..=2 => 1 + rng.below(32),         // small classes
        3..=6 => 33 + rng.below(4096 - 32), // cached orders 0-3 and a bit beyond
        7..=8 => 4097 + rng.below(12_000),  // direct
        _ => 16_001 + rng.below(48_000),    // large, forces exhaustion
    };
    let align = [1, 8, 16, 64, PAGE_SIZE][rng.below(5)];
    (size, align)
}

fn alloc_random(heap: &Heap, rng: &mut Rng, seed: u64) -> (usize, usize, usize, Kind) {
    match rng.below(20) {
        0 => {
            let n = 1 + rng.below(4);
            match heap.alloc_pages(n) {
                Some(p) => (
                    p.as_ptr() as usize,
                    n * PAGE_SIZE,
                    PAGE_SIZE,
                    Kind::Pages(n),
                ),
                None => (0, 0, 0, Kind::Heap),
            }
        }
        1 => {
            let len = 1 + rng.below(10_000);
            let align = [1, 16, 64, PAGE_SIZE][rng.below(4)];
            match DmaAllocator::new(heap).alloc(len, align) {
                Some(buf) => {
                    let a = buf.virt.as_ptr() as usize;
                    // SAFETY: `len` bytes, ours.
                    let z = unsafe { std::slice::from_raw_parts(a as *const u8, len) };
                    assert!(
                        z.iter().all(|&b| b == 0),
                        "DMA buffer not zeroed (seed {seed:#x})"
                    );
                    (a, len, align, Kind::Dma(buf))
                }
                None => (0, 0, 0, Kind::Heap),
            }
        }
        _ => {
            let (size, align) = random_layout(rng);
            let layout = Layout::from_size_align(size, align).unwrap();
            // SAFETY: non-zero size.
            let p = unsafe { heap.alloc(layout) };
            if p.is_null() {
                (0, 0, 0, Kind::Heap)
            } else {
                (p as usize, size, align, Kind::Heap)
            }
        }
    }
}

fn worker(tid: usize, sh: &Shared<'_>) {
    let seed = BASE_SEED.wrapping_add(tid as u64 * 0x1234_5678_9abc_def1) | 1;
    let mut rng = Rng(seed);
    // Core 3 runs with itself offline: its frees and allocations take the uncached paths.
    let mask = if tid == 3 { 0b0111 } else { 0b1111 };
    set_thread_core(tid, mask);
    let heap = sh.heap;
    let mut local: Vec<Item> = Vec::new();
    let mut seq = 0usize;
    for _round in 0..ROUNDS {
        for _ in 0..OPS_PER_ROUND {
            match rng.below(100) {
                0..=44 if local.len() < MAX_LOCAL => {
                    seq += 1;
                    let fill = u8::try_from((seq * 7 + tid * 61) % 251).unwrap() + 1;
                    let (addr, size, align, kind) = alloc_random(heap, &mut rng, seed);
                    if addr == 0 {
                        sh.failures.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    assert_eq!(addr % align, 0, "misaligned block (seed {seed:#x})");
                    sh.allocs.fetch_add(1, Ordering::Relaxed);
                    fill_block(addr, size, fill);
                    local.push(Item {
                        addr,
                        size,
                        align,
                        fill,
                        kind,
                    });
                }
                45..=69 if !local.is_empty() => {
                    let it = local.swap_remove(rng.below(local.len()));
                    release(heap, &it, tid, seed);
                }
                70..=79 if !local.is_empty() => {
                    // Hand a block to whoever frees next.
                    let it = local.swap_remove(rng.below(local.len()));
                    sh.handoff.lock().unwrap().push(it);
                }
                80..=89 => {
                    let it = {
                        let mut g = sh.handoff.lock().unwrap();
                        if g.is_empty() {
                            None
                        } else {
                            let i = rng.below(g.len());
                            Some(g.swap_remove(i))
                        }
                    };
                    if let Some(it) = it {
                        sh.remote_frees.fetch_add(1, Ordering::Relaxed);
                        release(heap, &it, tid, seed);
                    }
                }
                90..=91 => {
                    heap.drain_all();
                }
                _ => {}
            }
        }
        // Everyone fails a large allocation at once: concurrent drain-on-failure.
        sh.barrier.wait();
        // SAFETY: valid layout.
        let big = unsafe { heap.alloc(Layout::from_size_align(ARENA / 2 + 4096, 1).unwrap()) };
        if big.is_null() {
            sh.failures.fetch_add(1, Ordering::Relaxed);
        } else {
            // SAFETY: allocated just above with the same layout.
            unsafe { heap.dealloc(big, Layout::from_size_align(ARENA / 2 + 4096, 1).unwrap()) };
        }
        sh.barrier.wait();
    }
    for it in local.drain(..) {
        release(heap, &it, tid, seed);
    }
}

fn run() {
    let mut h = Harness::with_arena(ARENA);
    {
        let sh = Shared {
            heap: &h.heap,
            handoff: Mutex::new(Vec::new()),
            barrier: Barrier::new(THREADS),
            failures: AtomicUsize::new(0),
            allocs: AtomicUsize::new(0),
            remote_frees: AtomicUsize::new(0),
        };
        std::thread::scope(|s| {
            for tid in 0..THREADS {
                let sh = &sh;
                s.spawn(move || worker(tid, sh));
            }
        });
        // Threads are done: free the blocks still in the handoff list, on core 0.
        set_thread_core(0, 0b1111);
        for it in sh.handoff.lock().unwrap().drain(..) {
            release(sh.heap, &it, 0, 0);
        }
        let (allocs, fails, remote) = (
            sh.allocs.load(Ordering::Relaxed),
            sh.failures.load(Ordering::Relaxed),
            sh.remote_frees.load(Ordering::Relaxed),
        );
        eprintln!("allocs {allocs} failed {fails} remote frees {remote}");
        assert!(
            allocs > 1000 && remote > 100,
            "stress did not exercise enough: {allocs} allocs, {remote} remote frees"
        );
        assert!(fails > 0, "arena never exhausted");
    }
    h.heap.drain_all();
    // Property 2: recovery.
    assert_eq!(h.heap.cached_bytes(), 0, "cached bytes after drain");
    assert_eq!(h.heap.pooled_bytes(), 0, "pooled bytes after drain");
    assert_eq!(h.heap.free_bytes(), h.managed_bytes(), "lost memory");
    assert_eq!(h.actual_free(), h.initial, "free lists differ from initial");
    h.free_all_and_check().unwrap();
}

#[test]
fn four_threads_stress_and_recover() {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(run);
        let _ = tx.send(r);
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => std::panic::resume_unwind(e),
        Err(
            std::sync::mpsc::RecvTimeoutError::Timeout
            | std::sync::mpsc::RecvTimeoutError::Disconnected,
        ) => panic!("stress test did not finish within 60 s (deadlock?)"),
    }
}
