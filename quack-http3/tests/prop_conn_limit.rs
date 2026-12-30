//! Property 15: Connection limit.
//!
//! For any sequence of connection attempts and closes, the number of connections in the
//! table never exceeds `max_connections`, and an attempt made while the table is full
//! creates no connection state.
//!
//! **Validates: Requirements 8.10**
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::rc::Rc;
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
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const SERVER: &str = "127.0.0.1:4433";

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
    fn write_str(&self, _: &str) {}
}

struct Clock;
impl LogClock for Clock {
    fn now_micros(&self) -> u64 {
        0
    }
}

fn logger() -> &'static Logger {
    static SINK: Sink = Sink;
    static CLOCK: Clock = Clock;
    Box::leak(Box::new(Logger::new(&SINK, &CLOCK, Level::Error, 16)))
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

struct Net {
    to_server: UnboundedSender<(Vec<u8>, SocketAddr)>,
    clients: RefCell<BTreeMap<SocketAddr, UnboundedSender<Vec<u8>>>>,
}

struct ServerSock {
    net: Rc<Net>,
    rx: tokio::sync::Mutex<UnboundedReceiver<(Vec<u8>, SocketAddr)>>,
}

impl DatagramSocket for ServerSock {
    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), SocketError> {
        let mut rx = self.rx.lock().await;
        let (data, from) = rx.recv().await.ok_or(SocketError::Closed)?;
        if data.len() > buf.len() {
            return Err(SocketError::Truncated);
        }
        buf[..data.len()].copy_from_slice(&data);
        Ok((data.len(), from))
    }

    async fn send_to(&self, buf: &[u8], dst: SocketAddr) -> Result<(), SocketError> {
        if let Some(tx) = self.net.clients.borrow().get(&dst) {
            let _ = tx.send(buf.to_vec());
        }
        Ok(())
    }

    fn local_ip(&self) -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }
}

struct Client {
    conn: quiche::Connection,
    rx: UnboundedReceiver<Vec<u8>>,
    net: Rc<Net>,
    addr: SocketAddr,
    server: SocketAddr,
}

impl Client {
    fn new(net: &Rc<Net>, port: u16) -> Self {
        let mut cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        cfg.set_application_protos(&[b"h3"]).unwrap();
        cfg.verify_peer(false);
        cfg.set_max_idle_timeout(10_000);
        cfg.set_max_recv_udp_payload_size(1350);
        cfg.set_max_send_udp_payload_size(1350);
        cfg.set_initial_max_data(100_000);
        cfg.set_initial_max_stream_data_bidi_local(10_000);
        cfg.set_initial_max_stream_data_bidi_remote(10_000);
        cfg.set_initial_max_stream_data_uni(10_000);
        cfg.set_initial_max_streams_bidi(8);
        cfg.set_initial_max_streams_uni(8);
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let server: SocketAddr = SERVER.parse().unwrap();
        let mut scid = [0u8; 16];
        scid[..2].copy_from_slice(&port.to_be_bytes());
        scid[2..].fill(0xa5);
        let conn = quiche::connect(
            Some("localhost"),
            &quiche::ConnectionId::from_ref(&scid),
            addr,
            server,
            &mut cfg,
        )
        .unwrap();
        let (tx, rx) = unbounded_channel();
        net.clients.borrow_mut().insert(addr, tx);
        Self { conn, rx, net: net.clone(), addr, server }
    }

    fn flush(&mut self) {
        let mut out = [0u8; 1350];
        while let Ok((n, _)) = self.conn.send(&mut out) {
            let _ = self.net.to_server.send((out[..n].to_vec(), self.addr));
        }
    }

    async fn step(&mut self) {
        self.flush();
        let wait = self.conn.timeout().unwrap_or(Duration::from_millis(50));
        tokio::select! {
            Some(mut p) = self.rx.recv() => {
                let info = quiche::RecvInfo { from: self.server, to: self.addr };
                let _ = self.conn.recv(&mut p, info);
            }
            () = tokio::time::sleep(wait) => self.conn.on_timeout(),
        }
        self.flush();
    }

    async fn establish(&mut self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.conn.is_established() {
                self.step().await;
            }
        })
        .await
        .expect("handshake timed out");
    }
}

async fn wait_until(mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("condition never reached"));
}

/// `None` is a connection attempt; `Some(i)` closes the `i`-th live connection (mod count).
type Op = Option<usize>;

async fn scenario(max: usize, ops: Vec<Op>) {
    let stats = StatsRegistry::new();
    let mut console = String::new();
    let cfg = QuicConfig {
        port: 4433,
        max_connections: max,
        idle_timeout: Duration::from_secs(5),
        retry: false,
        max_streams_bidi: 8,
    };
    let server = QuicServer::new(cfg, Some(&credentials()), &mut console, &mut Rng(0), &stats, logger())
        .expect("server");
    let handle = server.drain_handle();
    let (tx, rx) = unbounded_channel();
    let net = Rc::new(Net { to_server: tx, clients: RefCell::default() });
    let sock = ServerSock { net: net.clone(), rx: tokio::sync::Mutex::new(rx) };
    let run = server.run(sock, Router::new());
    tokio::pin!(run);

    let body = async {
        let mut live: Vec<Client> = Vec::new();
        let mut parked: Vec<Client> = Vec::new();
        let mut port = 40000u16;
        for op in ops {
            match op {
                None => {
                    let before_open = handle.open_connections();
                    let accepted = stats.get("quic_accepted").unwrap_or(0);
                    let refused = stats.get("quic_refused").unwrap_or(0);
                    let closed = stats.get("quic_closed").unwrap_or(0);
                    port += 1;
                    let mut c = Client::new(&net, port);
                    c.flush();
                    if before_open < max {
                        wait_until(|| stats.get("quic_accepted").unwrap_or(0) == accepted + 1).await;
                        c.establish().await;
                        assert_eq!(handle.open_connections(), before_open + 1);
                        live.push(c);
                    } else {
                        wait_until(|| stats.get("quic_refused").unwrap_or(0) > refused).await;
                        // A ClientHello can span several Initial datagrams, each refused.
                        tokio::time::sleep(Duration::from_millis(2)).await;

                        // Refusal allocated nothing.
                        assert_eq!(handle.open_connections(), before_open);
                        assert_eq!(stats.get("quic_accepted").unwrap_or(0), accepted);
                        assert_eq!(stats.get("quic_closed").unwrap_or(0), closed);
                        parked.push(c);
                    }
                }
                Some(i) => {
                    if live.is_empty() {
                        continue;
                    }
                    let mut c = live.remove(i % live.len());
                    let want = live.len();
                    c.conn.close(true, 0x100, b"bye").unwrap();
                    c.flush();
                    wait_until(|| handle.open_connections() == want).await;
                }
            }
            assert!(handle.open_connections() <= max);
            assert_eq!(handle.open_connections(), live.len());
        }
    };
    tokio::select! {
        r = &mut run => panic!("server stopped: {r}"),
        () = body => {}
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Property 15: Connection limit.
    /// **Validates: Requirements 8.10**
    #[test]
    fn connection_count_never_exceeds_limit(
        max in 1usize..=3,
        ops in proptest::collection::vec(
            prop_oneof![3 => Just(None), 1 => (0usize..8).prop_map(Some)],
            1..12,
        ),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(scenario(max, ops));
    }
}
