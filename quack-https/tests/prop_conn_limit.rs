//! Property test for the per-core connection limit.
use axum::Router;
use boring::asn1::Asn1Time;
use boring::ec::{EcGroup, EcKey};
use boring::nid::Nid;
use boring::pkey::PKey;
use boring::x509::{X509, X509NameBuilder};
use proptest::prelude::*;
use quack_counters::StatsRegistry;
use quack_http3::TlsCredentials;
use quack_https::{AcceptError, Listener, RunError, TcpServer, TcpServerConfig};
use quack_log::{ConsoleSink, Level, LogClock, Logger};
use quack_net::TcpBuffers;
use std::cell::Cell;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::DuplexStream;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::LocalSet;

struct Null;
impl ConsoleSink for Null {
    fn write_str(&self, _: &str) {}
}
struct Zero;
impl LogClock for Zero {
    fn now_micros(&self) -> u64 {
        0
    }
}

fn leak<T>(v: T) -> &'static T {
    Box::leak(Box::new(v))
}

fn creds() -> TlsCredentials {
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
    let cert: &'static [u8] = leak(b.build().to_pem().unwrap());
    let key: &'static [u8] = leak(key.private_key_to_pem_pkcs8().unwrap());
    TlsCredentials::new(cert, key)
}

/// An in-memory listener fed through a channel; counts refused streams.
struct MemListener {
    rx: UnboundedReceiver<DuplexStream>,
    refused: Rc<Cell<usize>>,
}
impl Listener for MemListener {
    type Stream = DuplexStream;
    async fn accept(&mut self) -> Result<(DuplexStream, SocketAddrV4), AcceptError> {
        match self.rx.recv().await {
            Some(s) => Ok((s, SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 40000))),
            None => Err(AcceptError::Closed),
        }
    }
    fn refuse(&mut self, stream: DuplexStream) {
        self.refused.set(self.refused.get() + 1);
        drop(stream);
    }
}

#[derive(Debug, Clone)]
enum Op {
    Open,
    /// Close the client at this index (modulo the number of open clients).
    Close(usize),
}

fn run_case(limit: usize, ops: &[Op]) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        let reg = StatsRegistry::new();
        let cfg = TcpServerConfig {
            port: 443,
            max_connections: limit,
            backlog: 1,
            buffers: TcpBuffers { rx: 4096, tx: 4096 },
            handshake_timeout: Duration::from_secs(3600),
            idle_timeout: Duration::from_secs(3600),
            max_concurrent_streams: 100,
            max_header_bytes: 16 * 1024,
            alt_svc: None,
        };
        let log = leak(Logger::new(leak(Null), leak(Zero), Level::Debug, 1000));
        let server = TcpServer::new(cfg, &creds(), &reg, log).unwrap();
        let drain = server.drain_handle();
        let (tx, rx) = unbounded_channel();
        let refused = Rc::new(Cell::new(0));
        let listener = MemListener {
            rx,
            refused: Rc::clone(&refused),
        };
        let count = |n: &str| reg.snapshot().iter().find(|(k, _)| k == n).unwrap().1;
        let local = LocalSet::new();
        local
            .run_until(async {
                let run = tokio::task::spawn_local(server.run(listener, Router::new()));
                let mut clients: Vec<DuplexStream> = Vec::new();
                let mut expect_refused = 0usize;
                for op in ops {
                    match op {
                        Op::Open => {
                            let (c, s) = tokio::io::duplex(1024);
                            let was_full = clients.len() >= limit;
                            tx.send(s).unwrap();
                            if was_full {
                                expect_refused += 1;
                                drop(c);
                            } else {
                                clients.push(c);
                            }
                        }
                        Op::Close(i) => {
                            if !clients.is_empty() {
                                let n = clients.len();
                                drop(clients.swap_remove(i % n));
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let open = drain.open_connections();
                    assert!(open <= limit);
                    assert_eq!(open, clients.len());
                    assert_eq!(refused.get(), expect_refused);
                    assert_eq!(count("tcp_refused"), expect_refused as u64);
                    assert_eq!(count("tcp_accepted") - count("tcp_closed"), open as u64);
                }
                drain.drain();
                drop(clients);
                assert_eq!(run.await.unwrap(), RunError::Drained);
                assert_eq!(drain.open_connections(), 0);
                assert_eq!(count("tcp_accepted"), count("tcp_closed"));
            })
            .await;
    });
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]

    // Feature: tcp-alt-svc, Property 7: Connection limit
    // **Validates: Requirements 5.1**
    #[test]
    fn connection_limit(
        limit in 1usize..=4,
        ops in prop::collection::vec(
            prop_oneof![
                3 => Just(Op::Open),
                2 => (0usize..16).prop_map(Op::Close),
            ],
            1..24,
        ),
    ) {
        run_case(limit, &ops);
    }
}
