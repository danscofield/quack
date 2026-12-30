//! QUIC server and HTTP/3 to axum bridge.

#![no_std]
extern crate alloc;
extern crate std;
mod convert;
pub use convert::{BridgeError, h3_headers_to_request, response_to_h3_headers};

mod tls;
mod socket;
mod server;
pub use socket::{DatagramSocket, SocketError};
pub use server::{DrainHandle, MAX_UDP_PAYLOAD, QuicConfig, QuicError, QuicServer, SCID_LEN};
pub use tls::{ParsedCredentials, REDACTED, Secret, TlsCredentials, TlsError, startup_check};
use core::net::{IpAddr, SocketAddr};

use hmac::{Hmac, Mac};
use sha2::Sha256;

/// Source of cryptographically secure random bytes, provided by the kernel runtime.
pub trait CryptoRng {
    /// Fill `dest` entirely with random bytes.
    fn fill_bytes(&mut self, dest: &mut [u8]);
}

/// Length in bytes of a retry token.
pub const RETRY_TOKEN_LEN: usize = 32;

/// Length in bytes of the retry token key.
pub const RETRY_KEY_LEN: usize = 32;

/// A retry token: an HMAC-SHA256 tag over the client address and original DCID.
pub type RetryToken = [u8; RETRY_TOKEN_LEN];

/// Mints and validates retry tokens (requirement 8.9).
///
/// A token is bound to the client socket address and the original destination
/// connection ID, so it is stateless and cannot be replayed from another address.
pub struct RetryTokenKey {
    key: [u8; RETRY_KEY_LEN],
}

impl core::fmt::Debug for RetryTokenKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RetryTokenKey(<redacted>)")
    }
}

impl RetryTokenKey {
    /// Generate a fresh key from the supplied CSPRNG.
    pub fn generate(rng: &mut dyn CryptoRng) -> Self {
        let mut key = [0u8; RETRY_KEY_LEN];
        rng.fill_bytes(&mut key);
        Self { key }
    }

    fn mac(&self, addr: &SocketAddr, odcid: &[u8]) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.key)
            .expect("HMAC accepts keys of any length");
        match addr.ip() {
            IpAddr::V4(ip) => {
                mac.update(&[4]);
                mac.update(&ip.octets());
            }
            IpAddr::V6(ip) => {
                mac.update(&[6]);
                mac.update(&ip.octets());
            }
        }
        mac.update(&addr.port().to_be_bytes());
        // Length prefix keeps the encoding unambiguous.
        mac.update(&(odcid.len() as u64).to_be_bytes());
        mac.update(odcid);
        mac
    }

    /// Mint a token for `addr` and the client's original destination connection ID.
    #[must_use]
    pub fn mint(&self, addr: &SocketAddr, odcid: &[u8]) -> RetryToken {
        self.mac(addr, odcid).finalize().into_bytes().into()
    }

    /// Check `token` against `addr` and `odcid` in constant time.
    #[must_use]
    pub fn validate(&self, addr: &SocketAddr, odcid: &[u8], token: &[u8]) -> bool {
        self.mac(addr, odcid).verify_slice(token).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter(u8);
    impl CryptoRng for Counter {
        fn fill_bytes(&mut self, dest: &mut [u8]) {
            for b in dest {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    #[test]
    fn token_round_trip_and_binding() {
        let key = RetryTokenKey::generate(&mut Counter(0));
        let a: SocketAddr = "192.0.2.1:4433".parse().unwrap();
        let b: SocketAddr = "192.0.2.1:4434".parse().unwrap();
        let t = key.mint(&a, &[1, 2, 3, 4]);
        assert!(key.validate(&a, &[1, 2, 3, 4], &t));
        assert!(!key.validate(&b, &[1, 2, 3, 4], &t));
        assert!(!key.validate(&a, &[1, 2, 3, 5], &t));
        let mut bad = t;
        bad[0] ^= 1;
        assert!(!key.validate(&a, &[1, 2, 3, 4], &bad));
        assert!(!key.validate(&a, &[1, 2, 3, 4], &t[..31]));
        let other = RetryTokenKey::generate(&mut Counter(100));
        assert!(!other.validate(&a, &[1, 2, 3, 4], &t));
    }
    use proptest::prelude::*;

    fn arb_addr() -> impl Strategy<Value = SocketAddr> {
        prop_oneof![
            (any::<[u8; 4]>(), any::<u16>())
                .prop_map(|(ip, port)| SocketAddr::new(IpAddr::from(ip), port)),
            (any::<[u8; 16]>(), any::<u16>())
                .prop_map(|(ip, port)| SocketAddr::new(IpAddr::from(ip), port)),
        ]
    }

    fn arb_cid() -> impl Strategy<Value = std::vec::Vec<u8>> {
        proptest::collection::vec(any::<u8>(), 0..=20)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        // Feature: quack-unikernel, Property 14: Retry token binding
        // **Validates: Requirements 8.9**
        #[test]
        fn retry_token_binding(
            seed in any::<u8>(),
            addr in arb_addr(),
            odcid in arb_cid(),
            addr2 in arb_addr(),
            odcid2 in arb_cid(),
            idx in 0..RETRY_TOKEN_LEN,
            flip in 1u8..=255,
            seed2 in any::<u8>(),
        ) {
            let key = RetryTokenKey::generate(&mut Counter(seed));
            let token = key.mint(&addr, &odcid);
            prop_assert!(key.validate(&addr, &odcid, &token));

            if addr2 != addr {
                prop_assert!(!key.validate(&addr2, &odcid, &token));
            }
            if odcid2 != odcid {
                prop_assert!(!key.validate(&addr, &odcid2, &token));
            }

            let mut altered = token;
            altered[idx] ^= flip;
            prop_assert!(!key.validate(&addr, &odcid, &altered));

            // Truncated or extended tokens are rejected.
            prop_assert!(!key.validate(&addr, &odcid, &token[..RETRY_TOKEN_LEN - 1]));
            let mut longer = token.to_vec();
            longer.push(0);
            prop_assert!(!key.validate(&addr, &odcid, &longer));

            // A token from a different key does not validate.
            if seed2 != seed {
                let other = RetryTokenKey::generate(&mut Counter(seed2));
                prop_assert!(!other.validate(&addr, &odcid, &token));
            }
        }
    }
}
