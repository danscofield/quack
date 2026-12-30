//! TLS credentials, secret redaction, PEM validation, and the startup check
//! (requirements 9.2 and 9.3).
#![allow(clippy::must_use_candidate)]
use alloc::vec::Vec;
use core::fmt;

/// Text printed in place of any secret value.
pub const REDACTED: &str = "<redacted>";

/// Wraps a secret value. `Debug` and `Display` never reveal it, and there is no
/// `Serialize` implementation.
pub struct Secret<T>(T);

impl<T> Secret<T> {
    /// Wrap `value`.
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// Access the secret value. Callers must not log the result.
    pub const fn expose(&self) -> &T {
        &self.0
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl<T> fmt::Display for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

/// Why TLS credentials were rejected. Messages never contain key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsError {
    /// The certificate chain is absent or empty.
    MissingCertificate,
    /// The private key is absent or empty.
    MissingKey,
    /// The certificate chain has no well-formed `CERTIFICATE` PEM block.
    InvalidCertificate,
    /// The private key has no well-formed private key PEM block.
    InvalidKey,
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingCertificate => "TLS certificate chain is missing",
            Self::MissingKey => "TLS private key is missing",
            Self::InvalidCertificate => "TLS certificate chain cannot be parsed as PEM",
            Self::InvalidKey => "TLS private key cannot be parsed as PEM",
        })
    }
}

impl core::error::Error for TlsError {}

/// TLS certificate chain and private key, embedded in the image as PEM.
pub struct TlsCredentials {
    cert_chain_pem: &'static [u8],
    key_pem: Secret<&'static [u8]>,
}

impl TlsCredentials {
    /// Wrap embedded PEM data. Nothing is validated until [`Self::parse`].
    pub const fn new(cert_chain_pem: &'static [u8], key_pem: &'static [u8]) -> Self {
        Self {
            cert_chain_pem,
            key_pem: Secret::new(key_pem),
        }
    }

    /// The certificate chain PEM (public data).
    pub const fn cert_chain_pem(&self) -> &'static [u8] {
        self.cert_chain_pem
    }

    /// The private key PEM. Callers must not log it.
    pub const fn key_pem(&self) -> &Secret<&'static [u8]> {
        &self.key_pem
    }

    /// Validate both PEM inputs.
    ///
    /// # Errors
    /// Returns the first problem found, checking the certificate before the key.
    pub fn parse(&self) -> Result<ParsedCredentials, TlsError> {
        if self.cert_chain_pem.iter().all(u8::is_ascii_whitespace) {
            return Err(TlsError::MissingCertificate);
        }
        if self.key_pem.expose().iter().all(u8::is_ascii_whitespace) {
            return Err(TlsError::MissingKey);
        }
        let certs = pem_blocks(self.cert_chain_pem, |l| l == "CERTIFICATE")
            .filter(|c| !c.is_empty())
            .ok_or(TlsError::InvalidCertificate)?;
        let mut keys = pem_blocks(self.key_pem.expose(), |l| {
            matches!(l, "PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY")
        })
        .filter(|k| !k.is_empty())
        .ok_or(TlsError::InvalidKey)?;
        Ok(ParsedCredentials {
            certs,
            key: Secret::new(keys.swap_remove(0)),
        })
    }
}

impl fmt::Debug for TlsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsCredentials")
            .field("cert_chain_pem_len", &self.cert_chain_pem.len())
            .field("key_pem", &self.key_pem)
            .finish()
    }
}

impl fmt::Display for TlsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TlsCredentials(key: {REDACTED})")
    }
}

/// DER-decoded credentials.
pub struct ParsedCredentials {
    certs: Vec<Vec<u8>>,
    key: Secret<Vec<u8>>,
}

impl ParsedCredentials {
    /// DER certificates, leaf first.
    pub fn certs(&self) -> &[Vec<u8>] {
        &self.certs
    }

    /// DER private key. Callers must not log it.
    pub const fn key(&self) -> &Secret<Vec<u8>> {
        &self.key
    }
}

impl fmt::Debug for ParsedCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedCredentials")
            .field("certs", &self.certs.len())
            .field("key", &self.key)
            .finish()
    }
}

/// Startup check. On failure, writes the reason to `console` and returns the
/// error; the caller must not start the server. The key is never written.
///
/// # Errors
/// Returns [`TlsError`] when credentials are missing or unparsable.
pub fn startup_check(
    credentials: Option<&TlsCredentials>,
    console: &mut dyn fmt::Write,
) -> Result<ParsedCredentials, TlsError> {
    let result = match credentials {
        None => Err(TlsError::MissingCertificate),
        Some(c) => c.parse(),
    };
    if let Err(e) = &result {
        // A console write failure must not mask the refusal to start.
        let _ = writeln!(console, "quic server refusing to start: {e}");
    }
    result
}

/// Decode every PEM block whose label satisfies `label_ok`. Returns `None` if no
/// block is found or any block is malformed.
fn pem_blocks(input: &[u8], label_ok: impl Fn(&str) -> bool) -> Option<Vec<Vec<u8>>> {
    let text = core::str::from_utf8(input).ok()?;
    let mut out = Vec::new();
    let mut lines = text.lines().map(str::trim);
    while let Some(line) = lines.next() {
        let Some(label) = line
            .strip_prefix("-----BEGIN ")
            .and_then(|l| l.strip_suffix("-----"))
        else {
            continue;
        };
        if !label_ok(label) {
            return None;
        }
        let mut body = Vec::new();
        let mut closed = false;
        for l in lines.by_ref() {
            if l.strip_prefix("-----END ").and_then(|e| e.strip_suffix("-----")) == Some(label) {
                closed = true;
                break;
            }
            body.extend_from_slice(l.as_bytes());
        }
        if !closed {
            return None;
        }
        out.push(base64_decode(&body)?);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if input.is_empty() || input.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let last = input.len() / 4 - 1;
    for (i, chunk) in input.chunks(4).enumerate() {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && i != last) {
            return None;
        }
        let mut n = 0u32;
        for &c in &chunk[..4 - pad] {
            n = (n << 6) | val(c)?;
        }
        n <<= 6 * u32::try_from(pad).ok()?;
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..4 - pad]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    const CERT: &[u8] = b"-----BEGIN CERTIFICATE-----\nAQIDBA==\n-----END CERTIFICATE-----\n";
    const KEY: &[u8] = b"-----BEGIN PRIVATE KEY-----\nc2VjcmV0a2V5\n-----END PRIVATE KEY-----\n";

    #[test]
    fn parses_valid_pem() {
        let p = TlsCredentials::new(CERT, KEY).parse().unwrap();
        assert_eq!(p.certs(), &[alloc::vec![1, 2, 3, 4]]);
        assert_eq!(p.key().expose().as_slice(), b"secretkey");
    }

    #[test]
    fn redacts_debug_and_display() {
        let c = TlsCredentials::new(CERT, KEY);
        let s = alloc::format!("{c:?} {c} {:?} {}", c.key_pem(), c.key_pem());
        assert!(!s.contains("c2VjcmV0a2V5") && !s.contains("secretkey"));
        assert!(s.contains(REDACTED));
    }

    #[test]
    fn refuses_missing_or_bad_and_logs_reason_without_key() {
        let mut out = String::new();
        assert_eq!(
            startup_check(None, &mut out).unwrap_err(),
            TlsError::MissingCertificate
        );
        assert!(out.contains("missing"));

        let bad = TlsCredentials::new(CERT, b"-----BEGIN PRIVATE KEY-----\n!!!!\n-----END PRIVATE KEY-----\n");
        let mut out = String::new();
        assert_eq!(startup_check(Some(&bad), &mut out).unwrap_err(), TlsError::InvalidKey);
        assert!(out.contains("private key"));

        let empty_key = TlsCredentials::new(CERT, b"");
        assert_eq!(empty_key.parse().unwrap_err(), TlsError::MissingKey);
        let bad_cert = TlsCredentials::new(b"junk", KEY);
        assert_eq!(bad_cert.parse().unwrap_err(), TlsError::InvalidCertificate);
    }

    #[test]
    fn ok_startup_writes_nothing() {
        let mut out = String::new();
        assert!(startup_check(Some(&TlsCredentials::new(CERT, KEY)), &mut out).is_ok());
        assert!(out.is_empty());
    }
}
