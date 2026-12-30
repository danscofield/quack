//! Plain-old-data helpers for little-endian wire structures.

use core::mem::size_of;

/// A `#[repr(C)]` structure without padding whose every bit pattern is valid.
///
/// # Safety
/// Implementors must be `repr(C)`, contain only integers and arrays of integers, and have no
/// padding bytes. Use [`wire_struct!`] which also asserts the size.
pub unsafe trait Wire: Copy {
    /// Size in bytes.
    const SIZE: usize = size_of::<Self>();

    /// All-zero value.
    #[must_use]
    fn zeroed() -> Self {
        // SAFETY: `Wire` guarantees that the all-zero bit pattern is a valid value.
        unsafe { core::mem::zeroed() }
    }

    /// Copy `Self::SIZE` bytes into the start of `out`.
    ///
    /// # Panics
    /// If `out` is shorter than `Self::SIZE`.
    fn write_to(&self, out: &mut [u8]) {
        assert!(out.len() >= Self::SIZE, "wire buffer too short");
        // SAFETY: `self` is a valid, padding-free value of `SIZE` bytes and `out` holds at least
        // `SIZE` bytes; the regions cannot overlap because `out` is a unique borrow.
        unsafe {
            core::ptr::copy_nonoverlapping(
                core::ptr::from_ref(self).cast::<u8>(),
                out.as_mut_ptr(),
                Self::SIZE,
            );
        }
    }

    /// Read a value from the start of `b`.
    ///
    /// # Panics
    /// If `b` is shorter than `Self::SIZE`.
    #[must_use]
    fn read_from(b: &[u8]) -> Self {
        assert!(b.len() >= Self::SIZE, "wire buffer too short");
        // SAFETY: `b` holds at least `SIZE` bytes and every bit pattern is valid for `Self`.
        unsafe { core::ptr::read_unaligned(b.as_ptr().cast::<Self>()) }
    }
}

/// Mark a struct as [`Wire`] and assert its size at compile time.
macro_rules! wire_struct {
    ($t:ty, $size:expr) => {
        // SAFETY: the type is `repr(C)`, made only of integers, and the size assertion below
        // proves there is no padding.
        unsafe impl $crate::wire::Wire for $t {}
        const _: () = assert!(core::mem::size_of::<$t>() == $size);
    };
}
pub(crate) use wire_struct;

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Pair {
        a: u16,
        b: u16,
        c: u32,
    }
    wire_struct!(Pair, 8);

    #[test]
    fn round_trips_unaligned() {
        let p = Pair {
            a: 1,
            b: 2,
            c: 0xdead_beef,
        };
        let mut buf = [0u8; 9];
        p.write_to(&mut buf[1..]);
        assert_eq!(Pair::read_from(&buf[1..]), p);
        assert_eq!(&buf[1..5], &[1, 0, 2, 0]);
    }
}
