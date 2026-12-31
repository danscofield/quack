extern crate std;

use super::*;
use mem::PAGE;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::vec::Vec;

const ARENA_PAGES: usize = 1024;

/// Host platform: a page arena that checks ownership, a fake clock, and a captured console.
struct Mock {
    base: usize,
    used: Mutex<Vec<bool>>,
    clock: AtomicU64,
    console: Mutex<Vec<u8>>,
    events: AtomicUsize,
}

impl Mock {
    fn new() -> Self {
        // Allocated on the heap (not the stack) and filled with junk to prove mmap zeroes.
        // Aligned to its own size so that chunks aligned relative to `base` are naturally
        // aligned in absolute terms, as `Platform::free_pages` and the kernel's buddy
        // allocator guarantee. With page alignment only, this held or not depending on where
        // the host allocator placed the arena.
        let layout = std::alloc::Layout::from_size_align(ARENA_PAGES * PAGE, ARENA_PAGES * PAGE).unwrap();
        // SAFETY: non-zero size; the memory is leaked for the test's lifetime.
        let p = unsafe { std::alloc::alloc(layout) };
        assert!(!p.is_null());
        // SAFETY: freshly allocated, `layout.size()` bytes.
        unsafe { p.write_bytes(0xAA, layout.size()) };
        Self {
            base: p as usize,
            used: Mutex::new(std::vec![false; ARENA_PAGES]),
            clock: AtomicU64::new(0),
            console: Mutex::new(Vec::new()),
            events: AtomicUsize::new(0),
        }
    }
    fn base(&self) -> usize {
        self.base
    }
    fn used_pages(&self) -> usize {
        self.used.lock().unwrap().iter().filter(|&&u| u).count()
    }
}

impl Platform for Mock {
    fn alloc_pages(&self, count: usize) -> Option<usize> {
        assert!(count.is_power_of_two());
        let mut used = self.used.lock().unwrap();
        let start = (0..ARENA_PAGES).step_by(count).find(|&s| s + count <= ARENA_PAGES && !used[s..s + count].contains(&true))?;
        used[start..start + count].fill(true);
        Some(self.base() + start * PAGE)
    }
    unsafe fn free_pages(&self, addr: usize, count: usize) {
        assert!(count.is_power_of_two());
        let s = (addr - self.base()) / PAGE;
        assert_eq!(s % count, 0, "unaligned chunk");
        let mut used = self.used.lock().unwrap();
        assert!(used[s..s + count].iter().all(|&u| u), "freeing unowned page");
        used[s..s + count].fill(false);
    }
    fn monotonic_ns(&self) -> u64 {
        self.clock.fetch_add(1000, Ordering::SeqCst)
    }
    fn boot_unix_ns(&self) -> u64 {
        5 * NSEC_PER_SEC
    }
    fn console_write(&self, bytes: &[u8]) {
        self.console.lock().unwrap().extend_from_slice(bytes);
    }
    fn getrandom(&self, buf: &mut [u8], _flags: u32) -> Result<usize, i32> {
        buf.fill(7);
        Ok(buf.len())
    }
    fn core_id(&self) -> usize {
        0
    }
    fn exit(&self, code: i32) -> ! {
        panic!("exit {code}");
    }
    fn wait_event(&self) {
        std::thread::yield_now();
    }
    fn send_event(&self) {
        self.events.fetch_add(1, Ordering::SeqCst);
    }
}

fn sys(s: &Shim<Mock>, n: usize, a: &[usize]) -> isize {
    let mut args = [0; 6];
    args[..a.len()].copy_from_slice(a);
    // SAFETY: tests pass valid pointers.
    unsafe { s.syscall(n, args) }
}

const ANON: usize = mem::MAP_ANONYMOUS | 2;

#[test]
fn mmap_is_zeroed_and_munmap_returns_every_page() {
    let s = Shim::new(Mock::new());
    let a = sys(&s, nr::MMAP, &[0, 5 * PAGE - 3, 3, ANON]) as usize;
    assert_eq!(a % PAGE, 0);
    // Memory was 0xAA in the arena: mmap must hand out zeroes.
    // SAFETY: the mapping is 5 pages.
    let bytes = unsafe { core::slice::from_raw_parts(a as *const u8, 5 * PAGE) };
    assert!(bytes.iter().all(|&b| b == 0));
    assert_eq!(s.platform().used_pages(), 5);
    // Punch a hole in the middle, then free the two sides.
    assert_eq!(sys(&s, nr::MUNMAP, &[a + PAGE, 2 * PAGE]), 0);
    assert_eq!(s.platform().used_pages(), 3);
    assert_eq!(sys(&s, nr::MUNMAP, &[a, PAGE]), 0);
    assert_eq!(sys(&s, nr::MUNMAP, &[a + 3 * PAGE, 2 * PAGE]), 0);
    assert_eq!(s.platform().used_pages(), 0);
    // Double unmap and foreign ranges are rejected.
    assert_eq!(sys(&s, nr::MUNMAP, &[a, PAGE]), -(EINVAL as isize));
}

#[test]
fn mmap_rejects_file_backed_and_zero_length() {
    let s = Shim::new(Mock::new());
    assert_eq!(sys(&s, nr::MMAP, &[0, PAGE, 3, 2, 3, 0]), -(ENODEV as isize));
    assert_eq!(sys(&s, nr::MMAP, &[0, 0, 3, ANON]), -(EINVAL as isize));
    assert_eq!(sys(&s, nr::MMAP, &[0, 4096 * PAGE, 3, ANON]), -(ENOMEM as isize));
    assert_eq!(s.platform().used_pages(), 0);
}

#[test]
fn mremap_grows_by_moving_and_keeps_contents() {
    let s = Shim::new(Mock::new());
    let a = sys(&s, nr::MMAP, &[0, PAGE, 3, ANON]) as usize;
    // SAFETY: one mapped page.
    unsafe { *(a as *mut u8) = 42 };
    let b = sys(&s, nr::MREMAP, &[a, PAGE, 3 * PAGE, mem::MREMAP_MAYMOVE]) as usize;
    // SAFETY: three mapped pages.
    assert_eq!(unsafe { *(b as *const u8) }, 42);
    assert_eq!(s.platform().used_pages(), 3);
    assert_eq!(sys(&s, nr::MREMAP, &[b, 3 * PAGE, PAGE, 0]) as usize, b);
    assert_eq!(s.platform().used_pages(), 1);
}

#[test]
fn brk_grows_within_arena_and_zeroes() {
    let s = Shim::new(Mock::new());
    let base = sys(&s, nr::BRK, &[0]) as usize;
    assert_ne!(base, 0);
    assert_eq!(sys(&s, nr::BRK, &[base + 100]) as usize, base + 100);
    // SAFETY: inside the arena.
    unsafe { *(base as *mut u8) = 9 };
    assert_eq!(sys(&s, nr::BRK, &[base]) as usize, base);
    assert_eq!(sys(&s, nr::BRK, &[base + 10]) as usize, base + 10);
    // SAFETY: inside the arena.
    assert_eq!(unsafe { *(base as *const u8) }, 0, "memory regrown after a shrink is zeroed");
    assert_eq!(sys(&s, nr::BRK, &[usize::MAX]) as usize, base + 10);
    assert_eq!(sys(&s, nr::BRK, &[base - 1]) as usize, base + 10);
}

#[test]
fn futex_mismatch_timeout_and_wake() {
    let s = std::sync::Arc::new(Shim::new(Mock::new()));
    let word = std::sync::Arc::new(core::sync::atomic::AtomicU32::new(1));
    let w = word.as_ptr() as usize;
    assert_eq!(sys(&s, nr::FUTEX, &[w, 128, 0]), -(EAGAIN as isize));
    // Relative timeout of 10 µs on the fake clock.
    let ts = Timespec { sec: 0, nsec: 10_000 };
    assert_eq!(sys(&s, nr::FUTEX, &[w, 128, 1, &raw const ts as usize]), -(ETIMEDOUT as isize));
    // Bad timespec.
    let bad = Timespec { sec: 0, nsec: -1 };
    assert_eq!(sys(&s, nr::FUTEX, &[w, 128, 1, &raw const bad as usize]), -(EINVAL as isize));

    let handles: Vec<_> = (0..3)
        .map(|_| {
            let s = s.clone();
            std::thread::spawn(move || sys(&s, nr::FUTEX, &[w, 128, 1]))
        })
        .collect();
    let mut woken = 0;
    while woken < 3 {
        woken += sys(&s, nr::FUTEX, &[w, 129, 3]);
        std::thread::yield_now();
    }
    assert_eq!(woken, 3);
    for h in handles {
        assert_eq!(h.join().unwrap(), 0);
    }
    assert!(s.platform().events.load(Ordering::SeqCst) > 0);
}

#[test]
fn futex_wake_honors_count_and_bitset() {
    let s = std::sync::Arc::new(Shim::new(Mock::new()));
    let word = std::sync::Arc::new(core::sync::atomic::AtomicU32::new(0));
    let w = word.as_ptr() as usize;
    let s2 = s.clone();
    let h = std::thread::spawn(move || sys(&s2, nr::FUTEX, &[w, 0x80 | 9, 0, 0, 0, 0b10]));
    // A waker with a disjoint bitset never matches. Retry until the waiter is queued.
    loop {
        assert_eq!(sys(&s, nr::FUTEX, &[w, 0x80 | 0x0a, 1, 0, 0, 0b01]), 0);
        if sys(&s, nr::FUTEX, &[w, 0x80 | 0x0a, 1, 0, 0, 0b10]) == 1 {
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(h.join().unwrap(), 0);
}

#[test]
fn futex_cmp_requeue_moves_waiters() {
    let s = std::sync::Arc::new(Shim::new(Mock::new()));
    let words = std::sync::Arc::new([core::sync::atomic::AtomicU32::new(0), core::sync::atomic::AtomicU32::new(0)]);
    let (w1, w2) = (words[0].as_ptr() as usize, words[1].as_ptr() as usize);
    let s2 = s.clone();
    let h = std::thread::spawn(move || sys(&s2, nr::FUTEX, &[w1, 128, 0]));
    loop {
        // Mismatched expected value fails and moves nothing.
        assert_eq!(sys(&s, nr::FUTEX, &[w1, 128 | 4, 0, 1, w2, 5]), -(EAGAIN as isize));
        if sys(&s, nr::FUTEX, &[w1, 128 | 4, 0, 1, w2, 0]) == 1 {
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(sys(&s, nr::FUTEX, &[w1, 129, 1]), 0, "waiter left the first queue");
    assert_eq!(sys(&s, nr::FUTEX, &[w2, 129, 1]), 1);
    assert_eq!(h.join().unwrap(), 0);
}

#[test]
fn write_goes_to_console_only_for_stdout_and_stderr() {
    let s = Shim::new(Mock::new());
    let msg = b"hi\n";
    assert_eq!(sys(&s, nr::WRITE, &[1, msg.as_ptr() as usize, 3]), 3);
    let iov = [IoVec { base: msg.as_ptr() as usize, len: 2 }, IoVec { base: msg.as_ptr() as usize, len: 1 }];
    assert_eq!(sys(&s, nr::WRITEV, &[2, iov.as_ptr() as usize, 2]), 3);
    assert_eq!(sys(&s, nr::WRITE, &[3, msg.as_ptr() as usize, 3]), -(EBADF as isize));
    assert_eq!(s.platform().console.lock().unwrap().as_slice(), b"hi\nhih");
    assert_eq!(sys(&s, nr::IOCTL, &[1, 0x5413]), -(ENOTTY as isize));
}

#[test]
fn rt_sigprocmask_rejects_invalid_how() {
    let s = Shim::new(Mock::new());
    for how in [0, 1, 2] {
        assert_eq!(sys(&s, nr::RT_SIGPROCMASK, &[how, 0, 0, 8]), 0, "how {how}");
    }
    for how in [3, 4, usize::MAX, u32::MAX as usize] {
        assert_eq!(sys(&s, nr::RT_SIGPROCMASK, &[how, 0, 0, 8]), -(EINVAL as isize), "how {how}");
    }
    assert_eq!(sys(&s, 9999, &[0, 0, 0]), -(ENOSYS as isize));
}
#[test]
fn no_file_or_block_syscalls() {
    let s = Shim::new(Mock::new());
    // openat, close, read, pread64, lseek, fstat, newfstatat, getdents64, mount, openat2, statx.
    for n in [56, 57, 63, 67, 62, 80, 79, 61, 40, 437, 291] {
        assert_eq!(sys(&s, n, &[0, 0, 0]), -(ENOSYS as isize), "syscall {n}");
    }
}

#[test]
fn clocks_and_random() {
    let s = Shim::new(Mock::new());
    let mut ts = Timespec { sec: 0, nsec: 0 };
    assert_eq!(sys(&s, nr::CLOCK_GETTIME, &[CLOCK_MONOTONIC, &raw mut ts as usize]), 0);
    assert_eq!((ts.sec, ts.nsec), (0, 0));
    assert_eq!(sys(&s, nr::CLOCK_GETTIME, &[CLOCK_REALTIME, &raw mut ts as usize]), 0);
    assert_eq!(ts.sec, 5);
    assert_eq!(sys(&s, nr::CLOCK_GETTIME, &[99, &raw mut ts as usize]), -(EINVAL as isize));
    let mut buf = [0u8; 5];
    assert_eq!(sys(&s, nr::GETRANDOM, &[buf.as_mut_ptr() as usize, 5, 0]), 5);
    assert_eq!(buf, [7; 5]);
    assert_eq!(ticks_to_ns(u64::MAX, 1_000_000_000), u64::MAX);
    assert_eq!(ticks_to_ns(24_000_000, 24_000_000), 1_000_000_000);
    assert_eq!(ticks_to_ns(5, 0), 0);
}

#[test]
#[should_panic(expected = "exit 3")]
fn exit_group_terminates() {
    let s = Shim::new(Mock::new());
    sys(&s, nr::EXIT_GROUP, &[3]);
}

#[repr(align(32))]
struct Block([u8; 40]);
#[test]
fn tls_variant1_layout() {
    let image = [1u8, 2, 3];
    let t = tls::TlsTemplate { image: image.as_ptr(), image_len: 3, mem_len: 8, align: 32 };
    let l = t.layout().unwrap();
    assert_eq!((l.data_offset, l.size, l.align), (32, 40, 32));
    let mut block = Block([0xFF; 40]);
    // SAFETY: the block is large and aligned enough.
    let tp = unsafe { t.instantiate(block.0.as_mut_ptr()) }.unwrap();
    assert_eq!(tp, block.0.as_ptr() as usize);
    assert_eq!(&block.0[32..40], &[1, 2, 3, 0, 0, 0, 0, 0]);
    assert!(block.0[..32].iter().all(|&b| b == 0));
    let bad = tls::TlsTemplate { align: 3, ..t };
    assert!(bad.layout().is_none());
}

/// Random map/unmap sequences never leak or double free.
#[test]
fn random_map_unmap_balances() {
    let s = Shim::new(Mock::new());
    let mut x = 0x1234_5678_9abc_def0_u64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut live: Vec<(usize, usize)> = Vec::new();
    for _ in 0..500 {
        if live.is_empty() || next() % 3 != 0 {
            let pages = (next() % 9 + 1) as usize;
            let r = sys(&s, nr::MMAP, &[0, pages * PAGE, 3, ANON]);
            if r > 0 {
                live.push((r as usize, pages));
            }
        } else {
            let (a, p) = live.swap_remove((next() as usize) % live.len());
            // Unmap in two pieces when possible.
            let cut = (next() as usize % p) * PAGE;
            if cut > 0 {
                assert_eq!(sys(&s, nr::MUNMAP, &[a, cut]), 0);
            }
            assert_eq!(sys(&s, nr::MUNMAP, &[a + cut, p * PAGE - cut]), 0);
        }
    }
    for (a, p) in live {
        assert_eq!(sys(&s, nr::MUNMAP, &[a, p * PAGE]), 0);
    }
    assert_eq!(s.platform().used_pages(), 0);
}
