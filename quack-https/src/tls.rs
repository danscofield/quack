//! The TLS acceptor: credentials, minimum version, ALPN selection and the
//! timed handshake (requirements 2.1, 2.2, 2.5, 2.6).
use alloc::string::String;
use core::fmt;
use core::net::SocketAddrV4;
use core::time::Duration;

use boring::pkey::PKey;
use boring::ssl::{AlpnError, SslAcceptor, SslMethod, SslVersion};
use boring::x509::X509;
use quack_http3::{TlsCredentials, TlsError};
use quack_log::{Level, Logger};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::TcpStats;

/// ALPN protocol id for HTTP/2.
pub const ALPN_H2: &[u8] = b"h2";
/// ALPN protocol id for HTTP/1.1.
pub const ALPN_HTTP11: &[u8] = b"http/1.1";

/// The HTTP version a connection is served with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpVersion {
    /// HTTP/1.1.
    Http1,
    /// HTTP/2.
    Http2,
}

impl HttpVersion {
    /// Map the negotiated ALPN id to a version. No ALPN means HTTP/1.1.
    #[must_use]
    pub fn from_alpn(alpn: Option<&[u8]>) -> Self {
        if alpn == Some(ALPN_H2) {
            Self::Http2
        } else {
            Self::Http1
        }
    }
}

/// Why the acceptor could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptorError {
    /// The credentials are missing or cannot be parsed.
    Credentials(TlsError),
    /// `BoringSSL` rejected the certificate or key (for example, they do not match).
    Backend,
}

impl fmt::Display for AcceptorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Credentials(e) => e.fmt(f),
            Self::Backend => f.write_str("TLS library rejected the certificate or key"),
        }
    }
}

impl core::error::Error for AcceptorError {}

impl From<TlsError> for AcceptorError {
    fn from(e: TlsError) -> Self {
        Self::Credentials(e)
    }
}

/// Pick the protocol for a client's ALPN list (wire format: length-prefixed ids).
///
/// `Ok(Some(id))`: the id to use, a subslice of `client`. `Ok(None)` never occurs
/// for a non-empty list. `Err(())`: the client offered protocols but neither
/// `h2` nor `http/1.1`. An empty list is handled by the caller (no ALPN extension
/// means HTTP/1.1), so it also returns `Err(())` here.
///
/// # Errors
/// Returns `Err(())` when no supported protocol is offered.
#[allow(
    clippy::result_unit_err,
    reason = "the only failure is 'nothing matched'"
)]
pub fn select_alpn(client: &[u8]) -> Result<&[u8], ()> {
    let mut h2 = None;
    let mut h1 = None;
    let mut rest = client;
    while let Some((&len, tail)) = rest.split_first() {
        let len = usize::from(len);
        if tail.len() < len {
            break;
        }
        let (id, next) = tail.split_at(len);
        if id == ALPN_H2 {
            h2 = Some(id);
        } else if id == ALPN_HTTP11 {
            h1 = Some(id);
        }
        rest = next;
    }
    h2.or(h1).ok_or(())
}

/// Build the acceptor: minimum TLS 1.2, ALPN `h2` then `http/1.1`.
///
/// # Errors
/// Fails when the credentials are missing, unparsable or rejected by `BoringSSL`.
pub fn build_acceptor(creds: &TlsCredentials) -> Result<SslAcceptor, AcceptorError> {
    let parsed = creds.parse()?;
    let backend = |_| AcceptorError::Backend;
    let mut b = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).map_err(backend)?;
    b.set_min_proto_version(Some(SslVersion::TLS1_2))
        .map_err(backend)?;
    let (leaf, chain) = parsed.certs().split_first().ok_or(AcceptorError::Backend)?;
    let leaf = X509::from_der(leaf).map_err(backend)?;
    b.set_certificate(&leaf).map_err(backend)?;
    for c in chain {
        b.add_extra_chain_cert(X509::from_der(c).map_err(backend)?)
            .map_err(backend)?;
    }
    let key = PKey::private_key_from_der(parsed.key().expose()).map_err(backend)?;
    b.set_private_key(&key).map_err(backend)?;
    b.check_private_key().map_err(backend)?;
    b.set_alpn_select_callback(|_, client| {
        select_alpn(client).map_err(|()| AlpnError::ALERT_FATAL)
    });
    Ok(b.build())
}

/// Why a handshake did not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeError {
    /// The client did not finish within `handshake_timeout`.
    Timeout,
    /// The handshake failed; the text comes from `BoringSSL` and holds no key material.
    Failed(String),
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("timeout"),
            Self::Failed(e) => write!(f, "failed: {e}"),
        }
    }
}

impl core::error::Error for HandshakeError {}

/// Run the TLS handshake under `timeout`. On failure the stream is dropped (which
/// closes it), `tls_handshake_failed` is incremented and one line is logged.
///
/// # Errors
/// [`HandshakeError::Timeout`] or [`HandshakeError::Failed`].
pub async fn accept_tls<S>(
    acceptor: &SslAcceptor,
    stream: S,
    peer: SocketAddrV4,
    timeout: Duration,
    stats: &TcpStats,
    log: &Logger,
) -> Result<tokio_boring::SslStream<S>, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let err = match tokio::time::timeout(timeout, tokio_boring::accept(acceptor, stream)).await {
        Ok(Ok(s)) => return Ok(s),
        Ok(Err(e)) => HandshakeError::Failed(alloc::format!("{e}")),
        Err(_) => HandshakeError::Timeout,
    };
    stats.tls_handshake_failed.inc();
    log.log(
        Level::Warn,
        "tcp",
        format_args!("tls handshake {err} peer={peer}"),
    );
    Err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boring::asn1::Asn1Time;
    use boring::ec::{EcGroup, EcKey};
    use boring::nid::Nid;
    use boring::ssl::{SslConnector, SslVerifyMode};
    use boring::x509::X509NameBuilder;
    use quack_counters::StatsRegistry;
    use quack_log::{ConsoleSink, LogClock};
    use std::sync::Mutex;

    struct VecSink(Mutex<String>);
    impl ConsoleSink for VecSink {
        fn write_str(&self, line: &str) {
            self.0.lock().unwrap().push_str(line);
        }
    }
    struct Zero;
    impl LogClock for Zero {
        fn now_micros(&self) -> u64 {
            0
        }
    }

    struct Env {
        creds: TlsCredentials,
        key_pem: &'static str,
        stats: TcpStats,
        reg: StatsRegistry,
        log: Logger,
        sink: &'static VecSink,
    }

    fn leak<T>(v: T) -> &'static T {
        std::boxed::Box::leak(std::boxed::Box::new(v))
    }

    fn env() -> Env {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "localhost").unwrap();
        let name = name.build();
        let mut b = X509::builder().unwrap();
        b.set_version(2).unwrap();
        b.set_subject_name(&name).unwrap();
        b.set_issuer_name(&name).unwrap();
        b.set_pubkey(&key).unwrap();
        b.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        b.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        b.sign(&key, boring::hash::MessageDigest::sha256()).unwrap();
        let cert_pem: &'static [u8] = leak(b.build().to_pem().unwrap());
        let key_pem: &'static [u8] = leak(key.private_key_to_pem_pkcs8().unwrap());
        let sink = leak(VecSink(Mutex::new(String::new())));
        let reg = StatsRegistry::new();
        Env {
            creds: TlsCredentials::new(cert_pem, key_pem),
            key_pem: std::str::from_utf8(key_pem).unwrap(),
            stats: TcpStats::register(&reg),
            reg,
            log: Logger::new(sink, leak(Zero), Level::Debug, 1000),
            sink,
        }
    }

    const PEER: SocketAddrV4 = SocketAddrV4::new(core::net::Ipv4Addr::new(10, 0, 0, 2), 40000);

    fn client(alpn: &[&[u8]], max: Option<SslVersion>) -> boring::ssl::ConnectConfiguration {
        let mut b = SslConnector::builder(SslMethod::tls()).unwrap();
        b.set_verify(SslVerifyMode::NONE);
        if let Some(max) = max {
            b.set_min_proto_version(Some(SslVersion::TLS1)).unwrap();
            b.set_max_proto_version(Some(max)).unwrap();
        }
        if !alpn.is_empty() {
            let mut wire = std::vec::Vec::new();
            for p in alpn {
                wire.push(u8::try_from(p.len()).unwrap());
                wire.extend_from_slice(p);
            }
            b.set_alpn_protos(&wire).unwrap();
        }
        b.build().configure().unwrap()
    }

    async fn run(
        e: &Env,
        cfg: boring::ssl::ConnectConfiguration,
    ) -> (
        Result<tokio_boring::SslStream<tokio::io::DuplexStream>, HandshakeError>,
        bool,
        Option<std::vec::Vec<u8>>,
    ) {
        let acceptor = build_acceptor(&e.creds).unwrap();
        let (c, s) = tokio::io::duplex(64 * 1024);
        let client = tokio_boring::connect(cfg, "localhost", c);
        let server = accept_tls(
            &acceptor,
            s,
            PEER,
            Duration::from_secs(10),
            &e.stats,
            &e.log,
        );
        let (srv, cli) = tokio::join!(server, client);
        let selected = cli
            .as_ref()
            .ok()
            .and_then(|s| s.ssl().selected_alpn_protocol().map(<[u8]>::to_vec));
        (srv, cli.is_ok(), selected)
    }

    #[tokio::test]
    async fn handshake_succeeds_and_selects_h2() {
        let e = env();
        let (srv, cli_ok, alpn) = run(&e, client(&[ALPN_HTTP11, ALPN_H2], None)).await;
        let srv = srv.unwrap();
        assert!(cli_ok);
        assert_eq!(alpn.as_deref(), Some(ALPN_H2));
        assert_eq!(
            HttpVersion::from_alpn(srv.ssl().selected_alpn_protocol()),
            HttpVersion::Http2
        );
        assert_eq!(
            e.reg
                .snapshot()
                .iter()
                .find(|(n, _)| n == "tls_handshake_failed")
                .unwrap()
                .1,
            0
        );
    }

    #[tokio::test]
    async fn no_alpn_means_http1_and_unknown_alpn_fails() {
        let e = env();
        let (srv, ok, alpn) = run(&e, client(&[], None)).await;
        assert!(ok && alpn.is_none());
        assert_eq!(
            HttpVersion::from_alpn(srv.unwrap().ssl().selected_alpn_protocol()),
            HttpVersion::Http1
        );

        let (srv, ok, _) = run(&e, client(&[b"spdy/3"], None)).await;
        assert!(!ok);
        assert!(matches!(srv, Err(HandshakeError::Failed(_))));
    }

    #[tokio::test]
    async fn tls_1_1_client_is_refused_and_counted() {
        let e = env();
        let (srv, ok, _) = run(&e, client(&[], Some(SslVersion::TLS1_1))).await;
        assert!(!ok);
        assert!(srv.is_err());
        assert_eq!(
            e.reg
                .snapshot()
                .iter()
                .find(|(n, _)| n == "tls_handshake_failed")
                .unwrap()
                .1,
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_client_times_out_and_is_counted() {
        let e = env();
        let acceptor = build_acceptor(&e.creds).unwrap();
        let (_client, s) = tokio::io::duplex(1024);
        let r = accept_tls(
            &acceptor,
            s,
            PEER,
            Duration::from_secs(10),
            &e.stats,
            &e.log,
        )
        .await;
        assert_eq!(r.err(), Some(HandshakeError::Timeout));
        assert_eq!(
            e.reg
                .snapshot()
                .iter()
                .find(|(n, _)| n == "tls_handshake_failed")
                .unwrap()
                .1,
            1
        );
        assert!(e.sink.0.lock().unwrap().contains("timeout"));
    }

    #[tokio::test]
    async fn logs_hold_no_pem() {
        let e = env();
        let _ = run(&e, client(&[b"spdy/3"], None)).await;
        let _ = run(&e, client(&[], Some(SslVersion::TLS1_1))).await;
        let bad = TlsCredentials::new(
            e.creds.cert_chain_pem(),
            b"-----BEGIN PRIVATE KEY-----\n!!!!\n-----END PRIVATE KEY-----\n",
        );
        let err = build_acceptor(&bad).err().unwrap();
        let out = alloc::format!("{}{err}{err:?}", e.sink.0.lock().unwrap());
        assert!(!out.contains("-----BEGIN"));
        let body: String = e
            .key_pem
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        assert!(!out.contains(&body));
        assert!(!out.is_empty() && out.contains("peer="));
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        /// Protocol ids: the two supported ones, common unsupported ones, and short random ids.
        fn proto() -> impl Strategy<Value = std::vec::Vec<u8>> {
            prop_oneof![
                3 => Just(b"h2".to_vec()),
                3 => Just(b"http/1.1".to_vec()),
                1 => Just(b"h3".to_vec()),
                1 => Just(b"spdy/3".to_vec()),
                2 => proptest::collection::vec(0x21u8..0x7f, 1..=12),
            ]
        }

        fn wire(list: &[std::vec::Vec<u8>]) -> std::vec::Vec<u8> {
            let mut w = std::vec::Vec::new();
            for p in list {
                w.push(u8::try_from(p.len()).unwrap());
                w.extend_from_slice(p);
            }
            w
        }

        /// The rule from the design, written independently of `select_alpn`.
        fn expected(list: &[std::vec::Vec<u8>]) -> Option<&'static [u8]> {
            if list.iter().any(|p| p == ALPN_H2) {
                Some(ALPN_H2)
            } else if list.iter().any(|p| p == ALPN_HTTP11) {
                Some(ALPN_HTTP11)
            } else {
                None
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(100))]

            // Feature: tcp-alt-svc, Property 6: ALPN selection
            // **Validates: Requirements 2.3, 2.4**
            #[test]
            fn alpn_selection(list in proptest::collection::vec(proto(), 0..6)) {
                let want = expected(&list);

                // The selection function.
                let w = wire(&list);
                prop_assert_eq!(select_alpn(&w).ok(), want);

                // A real handshake over a duplex pipe.
                let e = env();
                let alpn: std::vec::Vec<&[u8]> = list.iter().map(std::vec::Vec::as_slice).collect();
                let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
                let (srv, cli_ok, cli_alpn) = rt.block_on(run(&e, client(&alpn, None)));
                match (want, list.is_empty()) {
                    (Some(id), _) => {
                        let srv = srv.unwrap();
                        prop_assert!(cli_ok);
                        prop_assert_eq!(cli_alpn.as_deref(), Some(id));
                        prop_assert_eq!(srv.ssl().selected_alpn_protocol(), Some(id));
                        let v = HttpVersion::from_alpn(srv.ssl().selected_alpn_protocol());
                        prop_assert_eq!(v == HttpVersion::Http2, id == ALPN_H2);
                    }
                    (None, true) => {
                        let srv = srv.unwrap();
                        prop_assert!(cli_ok);
                        prop_assert_eq!(cli_alpn, None);
                        prop_assert_eq!(
                            HttpVersion::from_alpn(srv.ssl().selected_alpn_protocol()),
                            HttpVersion::Http1
                        );
                    }
                    (None, false) => {
                        prop_assert!(!cli_ok);
                        prop_assert!(matches!(srv, Err(HandshakeError::Failed(_))));
                    }
                }
            }
        }
    }

    #[test]
    fn select_alpn_prefers_h2_then_http11() {
        assert_eq!(select_alpn(b"\x08http/1.1\x02h2"), Ok(&b"h2"[..]));
        assert_eq!(select_alpn(b"\x08http/1.1"), Ok(&b"http/1.1"[..]));
        assert_eq!(select_alpn(b"\x06spdy/3"), Err(()));
        assert_eq!(select_alpn(b""), Err(()));
    }
}
