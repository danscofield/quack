//! Property 13: malformed datagrams are discarded (requirement 8.7).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use axum::Router;
use boring::asn1::Asn1Time;
use boring::ec::{EcGroup, EcKey};
use boring::nid::Nid;
use boring::pkey::PKey;
use boring::x509::{X509, X509NameBuilder};
use proptest::prelude::*;
use quack_counters::StatsRegistry;
use quack_http3::{CryptoRng, DatagramSocket, QuicConfig, QuicServer, SocketError, TlsCredentials};
use quack_log::{ConsoleSink, Level, LogClock, Logger};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

struct Rng(u8);
impl CryptoRng for Rng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for b in dest {
            self.0 = self.0.wrapping_add(7);
            *b = self.0;
        }
    }
}

struct Sink;
impl ConsoleSink for Sink {
    fn write_str(&self, _line: &str) {}
}
struct Clock;
static CLOCK: Clock = Clock;
impl LogClock for Clock {
    fn now_micros(&self) -> u64 {
        0
    }
}

fn credentials() -> TlsCredentials {
    let key = PKey::from_ec_key(
        EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap(),
    )
    .unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();
    let mut b = X509::builder().unwrap();
    b.set_version(2).unwrap();
    b.set_subject_name(&name).unwrap();
    b.set_issuer_name(&name).unwrap();
    b.set_pubkey(&key).unwrap();
    b.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
    b.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
    b.sign(&key, boring::hash::MessageDigest::sha256()).unwrap();
    let cert = b.build().to_pem().unwrap();
    let key = key.private_key_to_pem_pkcs8().unwrap();
    TlsCredentials::new(cert.leak(), key.leak())
}

struct Sock {
    rx: tokio::sync::Mutex<UnboundedReceiver<(Vec<u8>, SocketAddr)>>,
    sent: Rc<Mutex<usize>>,
}
impl DatagramSocket for Sock {
    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), SocketError> {
        let (data, from) = self.rx.lock().await.recv().await.ok_or(SocketError::Closed)?;
        buf[..data.len()].copy_from_slice(&data);
        Ok((data.len(), from))
    }
    async fn send_to(&self, _buf: &[u8], _dst: SocketAddr) -> Result<(), SocketError> {
        *self.sent.lock().unwrap() += 1;
        Ok(())
    }
    fn local_ip(&self) -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }
}

/// Feed `datagrams` to a fresh server and return (dropped, open connections, responses sent).
fn feed(retry: bool, datagrams: Vec<Vec<u8>>) -> (u64, usize, usize) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    rt.block_on(async move {
        let sink: &'static Sink = Box::leak(Box::new(Sink));
        let log: &'static Logger = Box::leak(Box::new(Logger::new(sink, &CLOCK, Level::Debug, 1000)));
        let stats = StatsRegistry::new();
        let cfg = QuicConfig {
            port: 4433,
            max_connections: 8,
            idle_timeout: Duration::from_secs(5),
            retry,
            max_streams_bidi: 8,
        };
        let mut console = String::new();
        let server = QuicServer::new(cfg, Some(&credentials()), &mut console, &mut Rng(0), &stats, log)
            .expect("server");
        let handle = server.drain_handle();
        let (tx, rx) = unbounded_channel();
        let sent = Rc::new(Mutex::new(0));
        let sock = Sock { rx: tokio::sync::Mutex::new(rx), sent: sent.clone() };
        let n = datagrams.len() as u64;
        for d in datagrams {
            tx.send((d, "127.0.0.9:9".parse().unwrap())).unwrap();
        }
        let run = server.run(sock, Router::new());
        tokio::pin!(run);
        tokio::select! {
            r = &mut run => panic!("server stopped: {r}"),
            () = async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while stats.get("quic_dropped").unwrap_or(0) < n {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("datagrams were not all counted");
                // Let the server finish processing before inspecting state.
                tokio::task::yield_now().await;
            } => {}
        }
        let dropped = stats.get("quic_dropped").unwrap_or(0);
        let sent = *sent.lock().unwrap();
        (dropped, handle.open_connections(), sent)
    })
}

/// Byte strings that are not valid QUIC packets: arbitrary bytes shorter than the
/// 1200-byte minimum for a client Initial, or any-length strings with a short-header
/// first byte that match no connection.
fn malformed() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..1200),
        (0x00u8..0x80, proptest::collection::vec(any::<u8>(), 0..1349)).prop_map(|(first, mut rest)| {
            rest.insert(0, first);
            rest
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    // Feature: quack-unikernel, Property 13: Malformed datagrams are discarded
    // **Validates: Requirements 8.7**
    #[test]
    fn malformed_datagrams_are_discarded(
        retry in any::<bool>(),
        datagrams in proptest::collection::vec(malformed(), 1..6),
    ) {
        let n = datagrams.len() as u64;
        let (dropped, open, sent) = feed(retry, datagrams);
        prop_assert_eq!(dropped, n);
        prop_assert_eq!(open, 0);
        prop_assert_eq!(sent, 0);
    }
}
