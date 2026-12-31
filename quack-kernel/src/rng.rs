//! `ChaCha20` CSPRNG (requirement 8.11).
//!
//! Seeded from `BootInfo.rng_seed` when `FLAG_RNG_SEED_VALID` is set, and mixed
//! with the `RNDR` hardware generator when `FEAT_RNG` is present. The generator
//! uses fast key erasure: after every request the key is replaced by fresh
//! keystream, so earlier output cannot be recovered from a later state dump.
//! A generator with neither source stays unseeded and refuses to produce output.
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use quack_boot::{BootInfo, FLAG_RNG_SEED_VALID};
use quack_http3::CryptoRng;

/// `getrandom` flag: do not block.
pub const GRND_NONBLOCK: u32 = 1;
/// `getrandom` flag: use the blocking pool. Treated the same as the default.
pub const GRND_RANDOM: u32 = 2;
/// `EAGAIN`: the generator has no entropy source.
pub const EAGAIN: i32 = 11;
/// `EINVAL`: unknown `getrandom` flags.
pub const EINVAL: i32 = 22;

const CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

/// Runs the 20-round `ChaCha` block function and returns the 16 output words.
#[must_use]
pub fn chacha20_block(input: &[u32; 16]) -> [u32; 16] {
    #[allow(clippy::many_single_char_names)] // ChaCha spec names: state s, indices a-d
    fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        s[a] = s[a].wrapping_add(s[b]);
        s[d] = (s[d] ^ s[a]).rotate_left(16);
        s[c] = s[c].wrapping_add(s[d]);
        s[b] = (s[b] ^ s[c]).rotate_left(12);
        s[a] = s[a].wrapping_add(s[b]);
        s[d] = (s[d] ^ s[a]).rotate_left(8);
        s[c] = s[c].wrapping_add(s[d]);
        s[b] = (s[b] ^ s[c]).rotate_left(7);
    }
    let mut s = *input;
    for _ in 0..10 {
        qr(&mut s, 0, 4, 8, 12);
        qr(&mut s, 1, 5, 9, 13);
        qr(&mut s, 2, 6, 10, 14);
        qr(&mut s, 3, 7, 11, 15);
        qr(&mut s, 0, 5, 10, 15);
        qr(&mut s, 1, 6, 11, 12);
        qr(&mut s, 2, 7, 8, 13);
        qr(&mut s, 3, 4, 9, 14);
    }
    for (o, i) in s.iter_mut().zip(input) {
        *o = o.wrapping_add(*i);
    }
    s
}

/// A hardware entropy source returning 64 random bits, or `None` on failure.
pub type HwSource = fn() -> Option<u64>;

/// `ChaCha20` generator with fast key erasure.
pub struct Csprng {
    key: [u8; 32],
    seeded: bool,
    hw: Option<HwSource>,
}

impl core::fmt::Debug for Csprng {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Never print key material.
        f.debug_struct("Csprng").field("seeded", &self.seeded).finish_non_exhaustive()
    }
}

impl Csprng {
    /// Creates a generator. `seed` is used only if `seed_valid`. `hw` is mixed in
    /// now and before every request. The result is seeded if either source delivered.
    #[must_use]
    pub fn new(seed: &[u8; 32], seed_valid: bool, hw: Option<HwSource>) -> Self {
        let mut r = Self { key: [0; 32], seeded: false, hw };
        if seed_valid {
            r.key = *seed;
            r.seeded = true;
        }
        r.mix_hw();
        r
    }

    /// Whether any entropy source contributed to the state.
    #[must_use]
    pub fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// XORs `extra` into the key and rekeys, so every input bit affects all key bits.
    pub fn mix(&mut self, extra: &[u8; 32]) {
        for (k, e) in self.key.iter_mut().zip(extra) {
            *k ^= e;
        }
        self.rekey();
    }

    fn mix_hw(&mut self) {
        let Some(hw) = self.hw else { return };
        let mut extra = [0u8; 32];
        for chunk in extra.chunks_exact_mut(8) {
            let Some(v) = hw() else { return };
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        self.mix(&extra);
        self.seeded = true;
    }

    fn state(&self, counter: u64) -> [u32; 16] {
        let mut s = [0u32; 16];
        s[..4].copy_from_slice(&CONSTANTS);
        for (w, c) in s[4..12].iter_mut().zip(self.key.chunks_exact(4)) {
            *w = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        }
        s[12] = counter as u32;
        s[13] = (counter >> 32) as u32;
        s
    }

    /// Replaces the key with the first 32 bytes of the counter-0 block.
    fn rekey(&mut self) {
        let block = chacha20_block(&self.state(0));
        for (c, w) in self.key.chunks_exact_mut(4).zip(&block[..8]) {
            c.copy_from_slice(&w.to_le_bytes());
        }
    }

    /// Fills `dest` with random bytes. Returns `false` (leaving `dest` untouched)
    /// if the generator was never seeded.
    pub fn try_fill(&mut self, dest: &mut [u8]) -> bool {
        if !self.seeded {
            return false;
        }
        self.mix_hw();
        // Block 0 is reserved for the next key.
        let mut counter = 1u64;
        for out in dest.chunks_mut(64) {
            let block = chacha20_block(&self.state(counter));
            counter += 1;
            for (b, w) in out.chunks_mut(4).zip(block) {
                b.copy_from_slice(&w.to_le_bytes()[..b.len()]);
            }
        }
        self.rekey();
        true
    }
}

impl CryptoRng for Csprng {
    /// # Panics
    /// Panics if the generator is unseeded, rather than return predictable bytes.
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        assert!(self.try_fill(dest), "CSPRNG used without an entropy source");
    }
}

/// Spin-locked global generator.
struct Global {
    locked: AtomicBool,
    rng: UnsafeCell<Option<Csprng>>,
}

// SAFETY: all access to `rng` happens while holding `locked`.
unsafe impl Sync for Global {}

static GLOBAL: Global = Global { locked: AtomicBool::new(false), rng: UnsafeCell::new(None) };

fn with_global<R>(f: impl FnOnce(&mut Option<Csprng>) -> R) -> R {
    while GLOBAL.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        core::hint::spin_loop();
    }
    // SAFETY: the lock is held, so this is the only reference.
    let r = f(unsafe { &mut *GLOBAL.rng.get() });
    GLOBAL.locked.store(false, Ordering::Release);
    r
}

/// Installs the global generator from the boot information. Call once on the
/// boot core. Honors `FLAG_RNG_SEED_VALID`; `RNDR` is used if the CPU has it.
pub fn init(boot_info: &BootInfo) {
    let seed_valid = boot_info.flags & FLAG_RNG_SEED_VALID != 0;
    let rng = Csprng::new(&boot_info.rng_seed, seed_valid, hw_source());
    with_global(|g| *g = Some(rng));
}

/// Returns `true` if the global generator has an entropy source.
#[must_use]
pub fn is_seeded() -> bool {
    with_global(|g| g.as_ref().is_some_and(Csprng::is_seeded))
}

/// Handle to the global generator, usable wherever a [`CryptoRng`] is needed.
#[derive(Clone, Copy, Debug, Default)]
pub struct KernelRng;

impl CryptoRng for KernelRng {
    /// # Panics
    /// Panics if the global generator is missing or unseeded.
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        let ok = with_global(|g| g.as_mut().is_some_and(|r| r.try_fill(dest)));
        assert!(ok, "CSPRNG used without an entropy source");
    }
}

/// `getrandom(2)` semantics for the shim. Fills all of `buf` and returns its
/// length, or a positive errno: `EINVAL` for unknown flags, `EAGAIN` if the
/// kernel has no entropy source.
///
/// # Errors
/// See above.
pub fn getrandom(buf: &mut [u8], flags: u32) -> Result<usize, i32> {
    if flags & !(GRND_NONBLOCK | GRND_RANDOM) != 0 {
        return Err(EINVAL);
    }
    if with_global(|g| g.as_mut().is_some_and(|r| r.try_fill(buf))) { Ok(buf.len()) } else { Err(EAGAIN) }
}

#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
fn hw_source() -> Option<HwSource> {
    let isar0: u64;
    // SAFETY: reading an ID register has no side effects.
    unsafe { core::arch::asm!("mrs {}, ID_AA64ISAR0_EL1", out(reg) isar0, options(nomem, nostack, preserves_flags)) };
    // ID_AA64ISAR0_EL1.RNDR, bits 63:60: zero means no FEAT_RNG.
    let rndr_field = (isar0 >> 60) & 0xf;
    if rndr_field == 0 {
        return None;
    }
    Some(rndr)
}

#[cfg(not(all(target_arch = "aarch64", target_os = "linux", not(test))))]
fn hw_source() -> Option<HwSource> {
    None
}

/// Reads `RNDR`, retrying a few times since it may transiently fail (NZCV.Z set).
#[cfg(all(target_arch = "aarch64", target_os = "linux", not(test)))]
fn rndr() -> Option<u64> {
    for _ in 0..10 {
        let (val, fail): (u64, u64);
        // SAFETY: only called when ID_AA64ISAR0_EL1.RNDR is nonzero.
        unsafe {
            core::arch::asm!(
                "mrs {val}, s3_3_c2_c4_0",
                "cset {fail}, eq",
                val = out(reg) val, fail = out(reg) fail,
                options(nomem, nostack),
            );
        }
        if fail == 0 {
            return Some(val);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc8439_block_vector() {
        let mut s = [0u32; 16];
        s[..4].copy_from_slice(&CONSTANTS);
        for i in 0..8u32 {
            let b = i * 4;
            s[4 + i as usize] = u32::from_le_bytes([b as u8, b as u8 + 1, b as u8 + 2, b as u8 + 3]);
        }
        s[12] = 1;
        s[13] = 0x0900_0000;
        s[14] = 0x4a00_0000;
        s[15] = 0;
        let out = chacha20_block(&s);
        assert_eq!(out[0], 0xe4e7_f110);
        assert_eq!(out[1], 0x1559_3bd1);
        assert_eq!(out[15], 0x4e3c_50a2);
    }

    #[test]
    fn unseeded_refuses_output() {
        let mut r = Csprng::new(&[7; 32], false, None);
        let mut buf = [0u8; 8];
        assert!(!r.try_fill(&mut buf));
        assert_eq!(buf, [0; 8]);
    }

    #[test]
    fn deterministic_for_seed_and_advances() {
        let mut a = Csprng::new(&[1; 32], true, None);
        let mut b = Csprng::new(&[1; 32], true, None);
        let (mut x, mut y, mut z) = ([0u8; 100], [0u8; 100], [0u8; 100]);
        a.fill_bytes(&mut x);
        b.fill_bytes(&mut y);
        a.fill_bytes(&mut z);
        assert_eq!(x, y);
        assert_ne!(x, z);
        assert_ne!(x[..64], x[64..]);
    }

    #[test]
    fn hardware_alone_seeds_and_changes_output() {
        let hw_only = Csprng::new(&[0; 32], false, Some(|| Some(0x1234)));
        assert!(hw_only.is_seeded());
        let mut with_hw = Csprng::new(&[1; 32], true, Some(|| Some(5)));
        let mut without = Csprng::new(&[1; 32], true, None);
        let (mut p, mut q) = ([0u8; 16], [0u8; 16]);
        with_hw.fill_bytes(&mut p);
        without.fill_bytes(&mut q);
        assert_ne!(p, q);
        let failing = Csprng::new(&[0; 32], false, Some(|| None));
        assert!(!failing.is_seeded());
    }

    #[test]
    fn global_getrandom_and_flags() {
        assert_eq!(getrandom(&mut [0; 4], 0x80), Err(EINVAL));
        let bi_seed = [9u8; 32];
        with_global(|g| *g = Some(Csprng::new(&bi_seed, true, None)));
        let mut buf = [0u8; 70];
        assert_eq!(getrandom(&mut buf, GRND_NONBLOCK), Ok(70));
        assert!(buf.iter().any(|&b| b != 0));
        let mut k = KernelRng;
        let mut o = [0u8; 8];
        k.fill_bytes(&mut o);
        assert!(is_seeded());
    }
}
