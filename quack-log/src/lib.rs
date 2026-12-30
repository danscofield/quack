//! Leveled, rate-limited logger.
//!
//! Lines have the form `[<secs>.<micros>] <LEVEL> <target>: <message>` and are
//! written to a [`ConsoleSink`] supplied by the kernel (the UART). A token
//! bucket limits non-error lines to `lines_per_second`; excess lines are
//! dropped and counted in `log_dropped`. `Error` lines bypass the limiter.
#![no_std]

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Maximum bytes in one formatted line, including the trailing newline.
/// Longer lines are truncated.
pub const MAX_LINE_LEN: usize = 256;

const MICROS_PER_SEC: u64 = 1_000_000;

/// Destination for formatted log lines. The kernel implements this for the UART.
pub trait ConsoleSink: Sync {
    /// Writes one complete, newline-terminated line.
    fn write_str(&self, line: &str);
}

/// Monotonic time source, in microseconds since boot.
pub trait LogClock: Sync {
    fn now_micros(&self) -> u64;
}

/// Log severity. Lower variants are more severe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
        }
    }
}

/// Token bucket state, in micro-tokens (one line costs `MICROS_PER_SEC`).
#[derive(Debug)]
struct Bucket {
    tokens: u64,
    last_micros: u64,
}

/// Leveled logger with a token-bucket rate limiter.
pub struct Logger {
    sink: &'static dyn ConsoleSink,
    clock: &'static dyn LogClock,
    max_level: Level,
    lines_per_second: u64,
    lock: AtomicBool,
    bucket: core::cell::UnsafeCell<Bucket>,
    dropped: AtomicU64,
}

// SAFETY: `bucket` is only accessed while `lock` is held, and the sink and
// clock are `Sync`.
unsafe impl Sync for Logger {}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("max_level", &self.max_level)
            .field("lines_per_second", &self.lines_per_second)
            .field("dropped", &self.dropped())
            .finish_non_exhaustive()
    }
}

impl Logger {
    /// Creates a logger. The bucket starts full (burst of `lines_per_second`).
    /// A limit of 0 drops every non-error line.
    #[must_use]
    pub fn new(
        sink: &'static dyn ConsoleSink,
        clock: &'static dyn LogClock,
        max_level: Level,
        lines_per_second: u32,
    ) -> Self {
        let rate = u64::from(lines_per_second);
        Self {
            sink,
            clock,
            max_level,
            lines_per_second: rate,
            lock: AtomicBool::new(false),
            bucket: core::cell::UnsafeCell::new(Bucket {
                tokens: rate * MICROS_PER_SEC,
                last_micros: clock.now_micros(),
            }),
            dropped: AtomicU64::new(0),
        }
    }

    /// Number of lines dropped by the rate limiter (`log_dropped`).
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The `log_dropped` counter, for registration in the stats registry.
    #[must_use]
    pub fn dropped_counter(&self) -> &AtomicU64 {
        &self.dropped
    }

    /// Logs a line. Lines above `max_level` are discarded without counting.
    /// Non-error lines are dropped and counted when the bucket is empty.
    pub fn log(&self, level: Level, target: &str, args: fmt::Arguments<'_>) {
        if level > self.max_level {
            return;
        }
        let now = self.clock.now_micros();
        if level != Level::Error && !self.take_token(now) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut buf = LineBuf::new();
        let _ = write!(
            buf,
            "[{}.{:06}] {} {}: {}",
            now / MICROS_PER_SEC,
            now % MICROS_PER_SEC,
            level.as_str(),
            target,
            args
        );
        buf.finish();
        self.sink.write_str(buf.as_str());
    }

    pub fn error(&self, target: &str, args: fmt::Arguments<'_>) {
        self.log(Level::Error, target, args);
    }

    pub fn warn(&self, target: &str, args: fmt::Arguments<'_>) {
        self.log(Level::Warn, target, args);
    }

    pub fn info(&self, target: &str, args: fmt::Arguments<'_>) {
        self.log(Level::Info, target, args);
    }

    pub fn debug(&self, target: &str, args: fmt::Arguments<'_>) {
        self.log(Level::Debug, target, args);
    }

    fn take_token(&self, now: u64) -> bool {
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the spin lock above gives exclusive access to the bucket.
        let b = unsafe { &mut *self.bucket.get() };
        let cap = self.lines_per_second * MICROS_PER_SEC;
        let elapsed = now.saturating_sub(b.last_micros);
        // One micro-token per microsecond per line/second of rate.
        b.tokens = b
            .tokens
            .saturating_add(elapsed.saturating_mul(self.lines_per_second))
            .min(cap);
        b.last_micros = b.last_micros.max(now);
        let ok = b.tokens >= MICROS_PER_SEC;
        if ok {
            b.tokens -= MICROS_PER_SEC;
        }
        self.lock.store(false, Ordering::Release);
        ok
    }
}

/// Fixed-size line buffer. Overflow truncates at a char boundary.
struct LineBuf {
    buf: [u8; MAX_LINE_LEN],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self { buf: [0; MAX_LINE_LEN], len: 0 }
    }

    /// Appends the trailing newline, replacing the last byte if full.
    fn finish(&mut self) {
        if self.len == MAX_LINE_LEN {
            // Back up to a char boundary so the string stays valid UTF-8.
            let mut l = MAX_LINE_LEN - 1;
            while core::str::from_utf8(&self.buf[..l]).is_err() {
                l -= 1;
            }
            self.len = l;
        }
        self.buf[self.len] = b'\n';
        self.len += 1;
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("log: invalid utf-8\n")
    }
}

impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Reserve one byte for the newline.
        let room = MAX_LINE_LEN - 1 - self.len;
        let mut n = s.len().min(room);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// `log!(logger, Level::Info, "target", "fmt {}", x)`
#[macro_export]
macro_rules! log {
    ($logger:expr, $level:expr, $target:expr, $($arg:tt)+) => {
        $logger.log($level, $target, ::core::format_args!($($arg)+))
    };
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;
    use std::sync::Mutex;

    struct VecSink(Mutex<String>);
    impl ConsoleSink for VecSink {
        fn write_str(&self, line: &str) {
            self.0.lock().unwrap().push_str(line);
        }
    }

    struct FakeClock(AtomicU64);
    impl LogClock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    fn setup(level: Level, rate: u32) -> (Logger, &'static VecSink, &'static FakeClock) {
        let sink: &'static VecSink = std::boxed::Box::leak(std::boxed::Box::new(VecSink(Mutex::new(String::new()))));
        let clock: &'static FakeClock = std::boxed::Box::leak(std::boxed::Box::new(FakeClock(AtomicU64::new(0))));
        (Logger::new(sink, clock, level, rate), sink, clock)
    }

    #[test]
    fn formats_line() {
        let (l, sink, clock) = setup(Level::Debug, 100);
        clock.0.store(12_345_678, Ordering::Relaxed);
        log!(l, Level::Info, "net", "up {}", 7);
        assert_eq!(*sink.0.lock().unwrap(), "[12.345678] INFO net: up 7\n");
    }

    #[test]
    fn filters_by_level_without_counting() {
        let (l, sink, _) = setup(Level::Warn, 100);
        l.info("t", format_args!("x"));
        assert!(sink.0.lock().unwrap().is_empty());
        assert_eq!(l.dropped(), 0);
    }

    #[test]
    fn limiter_drops_and_counts_then_refills() {
        let (l, sink, clock) = setup(Level::Debug, 2);
        for _ in 0..5 {
            l.info("t", format_args!("x"));
        }
        assert_eq!(sink.0.lock().unwrap().lines().count(), 2);
        assert_eq!(l.dropped(), 3);
        clock.0.store(500_000, Ordering::Relaxed); // refills one token
        l.info("t", format_args!("x"));
        l.info("t", format_args!("x"));
        assert_eq!(sink.0.lock().unwrap().lines().count(), 3);
        assert_eq!(l.dropped(), 4);
    }

    #[test]
    fn errors_bypass_limiter() {
        let (l, sink, _) = setup(Level::Debug, 0);
        l.info("t", format_args!("x"));
        l.error("t", format_args!("boom"));
        assert_eq!(l.dropped(), 1);
        assert!(sink.0.lock().unwrap().contains("ERROR t: boom\n"));
    }

    #[test]
    fn long_lines_truncate_with_newline() {
        let (l, sink, _) = setup(Level::Debug, 10);
        let long = "é".repeat(400);
        l.info("t", format_args!("{long}"));
        let out = sink.0.lock().unwrap();
        assert!(out.len() <= MAX_LINE_LEN && out.ends_with('\n'));
    }
}
