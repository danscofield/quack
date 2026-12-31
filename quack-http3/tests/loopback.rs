//! Host loopback integration test: a quiche client talks to `QuicServer` over an
//! in-memory datagram pair (requirements 8.1, 8.2, 8.5, 8.6, 8.8, 9.2 and 13.2).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use boring::asn1::Asn1Time;
use boring::ec::{EcGroup, EcKey};
use boring::nid::Nid;
use boring::pkey::PKey;
use boring::x509::{X509, X509NameBuilder};
use quack_counters::StatsRegistry;
use quack_http3::{
    CryptoRng, DatagramSocket, DrainHandle, QuicConfig, QuicError, QuicServer, SocketError,
    TlsCredentials,
};
use quack_log::{ConsoleSink, Level, LogClock, Logger};
use quiche::h3;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const SERVER: &str = "127.0.0.1:4433";
const HELLO: &str = "hello from quack";

// ---------------------------------------------------------------- fixtures

struct Rng(u8);
impl CryptoRng for Rng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for b in dest {
            self.0 = self.0.wrapping_add(7);
            *b = self.0;
        }
    }
}

#[derive(Default)]
struct Capture(Mutex<Vec<String>>);
impl ConsoleSink for Capture {
    fn write_str(&self, line: &str) {
        self.0.lock().unwrap().push(line.to_owned());
    }
}
struct Clock;
static CLOCK: Clock = Clock;
impl LogClock for Clock {
    fn now_micros(&self) -> u64 {
        0
    }
}

fn logger() -> (&'static Logger, &'static Capture) {
    let sink: &'static Capture = Box::leak(Box::default());
    let log = Box::leak(Box::new(Logger::new(sink, &CLOCK, Level::Debug, 1000)));
    (log, sink)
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

fn config(idle: Duration, retry: bool) -> QuicConfig {
    QuicConfig {
        port: 4433,
        max_connections: 8,
        idle_timeout: idle,
        retry,
        max_streams_bidi: 8,
    }
}

// ------------------------------------------------------- in-memory datagrams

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
            // A departed client is the same as a lost datagram.
            let _ = tx.send(buf.to_vec());
        }
        Ok(())
    }

    fn local_ip(&self) -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }
}

fn network() -> (Rc<Net>, ServerSock) {
    let (tx, rx) = unbounded_channel();
    let net = Rc::new(Net { to_server: tx, clients: RefCell::default() });
    (net.clone(), ServerSock { net, rx: tokio::sync::Mutex::new(rx) })
}

// ------------------------------------------------------------------ client

struct Client {
    conn: quiche::Connection,
    h3: Option<h3::Connection>,
    rx: UnboundedReceiver<Vec<u8>>,
    net: Rc<Net>,
    addr: SocketAddr,
    server: SocketAddr,
    /// stream id -> (status, body)
    responses: BTreeMap<u64, (u16, Vec<u8>)>,
    finished: BTreeSet<u64>,
}

impl Client {
    fn new(net: &Rc<Net>, port: u16, alpn: &[&[u8]]) -> Self {
        let mut cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        cfg.set_application_protos(alpn).unwrap();
        cfg.verify_peer(false);
        cfg.set_max_idle_timeout(10_000);
        cfg.set_max_recv_udp_payload_size(1350);
        cfg.set_max_send_udp_payload_size(1350);
        cfg.set_initial_max_data(1_000_000);
        cfg.set_initial_max_stream_data_bidi_local(100_000);
        cfg.set_initial_max_stream_data_bidi_remote(100_000);
        cfg.set_initial_max_stream_data_uni(100_000);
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
        Self {
            conn,
            h3: None,
            rx,
            net: net.clone(),
            addr,
            server,
            responses: BTreeMap::new(),
            finished: BTreeSet::new(),
        }
    }

    fn flush(&mut self) {
        let mut out = [0u8; 1350];
        while let Ok((n, _)) = self.conn.send(&mut out) {
            let _ = self.net.to_server.send((out[..n].to_vec(), self.addr));
        }
    }

    /// Send pending packets, wait for one datagram or the next timer, then process events.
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
        if self.h3.is_none() && self.conn.is_established() && self.conn.application_proto() == b"h3" {
            let cfg = h3::Config::new().unwrap();
            self.h3 = Some(h3::Connection::with_transport(&mut self.conn, &cfg).unwrap());
        }
        if let Some(h3c) = self.h3.as_mut() {
            while let Ok((sid, ev)) = h3c.poll(&mut self.conn) {
                match ev {
                    h3::Event::Headers { list, .. } => {
                        let status = list
                            .iter()
                            .find(|h| h3::NameValue::name(*h) == b":status")
                            .map(|h| std::str::from_utf8(h3::NameValue::value(h)).unwrap().parse().unwrap())
                            .unwrap();
                        self.responses.insert(sid, (status, Vec::new()));
                    }
                    h3::Event::Data => {
                        let mut tmp = [0u8; 2048];
                        while let Ok(n) = h3c.recv_body(&mut self.conn, sid, &mut tmp) {
                            self.responses.get_mut(&sid).unwrap().1.extend_from_slice(&tmp[..n]);
                        }
                    }
                    h3::Event::Finished => {
                        self.finished.insert(sid);
                    }
                    _ => {}
                }
            }
        }
        self.flush();
    }

    async fn until(&mut self, mut done: impl FnMut(&mut Self) -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done(self) {
                self.step().await;
            }
        })
        .await
        .expect("timed out");
    }

    async fn connect(&mut self) {
        self.until(|c| c.h3.is_some()).await;
    }

    fn get(&mut self, path: &str) -> u64 {
        let hdrs = [
            h3::Header::new(b":method", b"GET"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":path", path.as_bytes()),
        ];
        let h3c = self.h3.as_mut().unwrap();
        h3c.send_request(&mut self.conn, &hdrs, true).unwrap()
    }
}

// ------------------------------------------------------------------ harness

fn router() -> Router {
    Router::new()
        .route("/hello", get(|| async { HELLO }))
        .route("/echo", axum::routing::post(|body: bytes::Bytes| async move { body }))
}

struct Env {
    net: Rc<Net>,
    handle: DrainHandle,
    log: &'static Capture,
    stats: StatsRegistry,
}

impl Env {
    fn lines(&self) -> Vec<String> {
        self.log.0.lock().unwrap().clone()
    }

    async fn wait_open(&self, n: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.handle.open_connections() != n {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("open connection count never reached target");
    }
}

/// Start a server on the in-memory network and run `scenario` beside it.
async fn with_server<F, Fut>(cfg: QuicConfig, scenario: F)
where
    F: FnOnce(Env) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (log, capture) = logger();
    let stats = StatsRegistry::new();
    let mut console = String::new();
    let server = QuicServer::new(cfg, Some(&credentials()), &mut console, &mut Rng(0), &stats, log)
        .expect("server");
    assert!(console.is_empty());
    let handle = server.drain_handle();
    let (net, sock) = network();
    let env = Env { net, handle, log: capture, stats };
    let run = server.run(sock, router());
    tokio::pin!(run);
    tokio::select! {
        r = &mut run => panic!("server stopped: {r}"),
        () = scenario(env) => {}
    }
}

// -------------------------------------------------------------------- tests

/// Drive the actual UDP socket and the QUIC server across two smoltcp stacks.
/// The client-side adapter bridges the existing quiche harness to the wire.
#[tokio::test(flavor = "current_thread")]
async fn direct_and_buffered_udp_serve_the_same_http3_requests() {
    use quack_net::{UdpSocket, link::{ADDR_A, Link}};
    use std::net::SocketAddrV4;

    for direct in [false, true] {
        let (log, _) = logger();
        let mut server = QuicServer::new(
            config(Duration::from_secs(5), true), Some(&credentials()), &mut String::new(),
            &mut Rng(0), &StatsRegistry::new(), log,
        ).unwrap();
        server.set_direct_udp(direct);
        let mut link = Link::new();
        let stack = Rc::clone(&link.a);
        let sock = UdpSocket::bind(&stack, 4433).unwrap();
        let client = link.b.borrow_mut().udp_bind(50041).unwrap();
        let (net, adapter) = network();
        let mut upstream = adapter.rx.into_inner();
        let mut c = Client::new(&net, 50041, &[b"h3"]);
        let downstream = net.clients.borrow()[&c.addr].clone();
        let pump = async {
            let mut buf = [0; 1500];
            let dst = SocketAddrV4::new(ADDR_A.into(), 4433);
            loop {
                while let Ok((data, _)) = upstream.try_recv() {
                    link.b.borrow_mut().udp_send_to(client, &data, dst).unwrap();
                }
                link.step();
                while let Ok((n, from)) = link.b.borrow_mut().udp_recv_from(client, &mut buf) {
                    assert_eq!(from, dst);
                    downstream.send(buf[..n].to_vec()).unwrap();
                }
                tokio::task::yield_now().await;
            }
        };
        let scenario = async {
            c.connect().await;
            for _ in 0..3 {
                fetch(&mut c).await;
            }
            let counts = stack.borrow().counters();
            assert_eq!(counts.udp_rx_direct > 0, direct);
            assert_eq!(counts.udp_tx_direct > 0, direct);
            assert_eq!(counts.rx_dropped(), 0);
        };
        tokio::select! {
            e = Box::pin(server.run(sock, router())) => panic!("server stopped: {e}"),
            () = pump => unreachable!(),
            () = scenario => {}
        }
        // Cancelling the server drops its callback and releases the port.
        let rebound = UdpSocket::bind(&stack, 4433).unwrap();
        assert!(rebound.install_direct(|_, _, _| false));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn handshake_alpn_request_and_connection_logs() {
    Box::pin(with_server(config(Duration::from_secs(5), true), |env| async move {
        // Garbage datagrams must not create state or stop the server.
        for junk in [vec![], vec![0xc0], vec![0xff; 40], vec![0x40; 3]] {
            env.net.to_server.send((junk, "127.0.0.9:9".parse().unwrap())).unwrap();
        }

        let mut c = Client::new(&env.net, 50001, &[b"h3"]);
        c.connect().await;
        assert!(c.conn.is_established());
        assert_eq!(c.conn.application_proto(), b"h3");
        assert_eq!(env.handle.open_connections(), 1);

        let sid = c.get("/hello");
        c.until(|c| c.finished.contains(&sid)).await;
        assert_eq!(c.responses[&sid], (200, HELLO.as_bytes().to_vec()));

        let sid = c.get("/missing");
        c.until(|c| c.finished.contains(&sid)).await;
        assert_eq!(c.responses[&sid].0, 404);

        assert!(env.stats.get("quic_retry_sent").unwrap() >= 1);
        assert_eq!(env.stats.get("quic_accepted"), Some(1));
        assert_eq!(env.stats.get("quic_requests"), Some(2));
        let lines = env.lines();
        assert!(
            lines.iter().any(|l| l.contains("INFO quic: conn open peer=127.0.0.1:50001 open=1")),
            "{lines:?}"
        );

        // Client closes cleanly; the server logs the close with peer, duration and reason.
        c.conn.close(true, 0x100, b"bye").unwrap();
        c.flush();
        env.wait_open(0).await;
        let lines = env.lines();
        assert!(
            lines.iter().any(|l| l.contains("conn close peer=127.0.0.1:50001 duration_ms=")
                && l.contains("reason=peer app=true code=0x100")),
            "{lines:?}"
        );
    }))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn echo_across_flow_control_and_enforce_request_limit() {
    const LIMIT: usize = 1024 * 1024;
    Box::pin(with_server(config(Duration::from_secs(10), false), |env| async move {
        let mut c = Client::new(&env.net, 50040, &[b"h3"]);
        c.connect().await;
        let hdrs = [
            h3::Header::new(b":method", b"POST"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":path", b"/echo"),
        ];
        // The echoed response exceeds both the client's stream and connection
        // windows. A repeated prefix or missing suffix must not pass this check.
        let data: Vec<_> = (0..251u8).cycle().take(LIMIT + 1).collect();
        for len in [LIMIT, LIMIT + 1] {
            let sid = c.h3.as_mut().unwrap().send_request(&mut c.conn, &hdrs, false).unwrap();
            let mut remaining = &data[..len];
            c.until(|c| {
                if !remaining.is_empty() {
                    match c.h3.as_mut().unwrap().send_body(&mut c.conn, sid, remaining, true) {
                        Ok(n) => remaining = &remaining[n..],
                        Err(h3::Error::Done | h3::Error::StreamBlocked) => {}
                        Err(e) => panic!("sending request: {e}"),
                    }
                }
                c.finished.contains(&sid)
            })
            .await;
            assert!(remaining.is_empty());
            let (status, body) = c.responses.remove(&sid).unwrap();
            if len == LIMIT {
                assert_eq!(status, 200);
                assert_eq!(body.len(), len);
                assert!(body == data[..len]);
            } else {
                assert_eq!(status, 413);
                assert!(body.is_empty());
            }
        }
        assert_eq!(env.stats.get("quic_requests"), Some(1));
    }))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn wrong_alpn_does_not_establish_h3() {
    with_server(config(Duration::from_secs(5), false), |env| async move {
        let mut c = Client::new(&env.net, 50002, &[b"not-h3"]);
        let r = tokio::time::timeout(Duration::from_secs(5), async {
            while !c.conn.is_closed() && c.conn.peer_error().is_none() && !c.conn.is_draining() {
                c.step().await;
            }
        })
        .await;
        assert!(r.is_ok(), "client never saw the handshake fail");
        assert!(!c.conn.is_established());
        assert!(c.h3.is_none());
        // The server closes its side and retires the connection once draining ends.
        env.wait_open(0).await;
    })
    .await;
}

async fn fetch(c: &mut Client) {
    let sids: Vec<u64> = (0..4).map(|_| c.get("/hello")).collect();
    c.until(|c| sids.iter().all(|s| c.finished.contains(s))).await;
    for s in sids {
        assert_eq!(c.responses[&s], (200, HELLO.as_bytes().to_vec()));
    }
}
#[tokio::test(flavor = "current_thread")]
async fn concurrent_streams_and_connections() {
    with_server(config(Duration::from_secs(5), false), |env| async move {
        let mut clients: Vec<Client> =
            (0..3).map(|i| Client::new(&env.net, 50010 + i, &[b"h3"])).collect();
        let [a, b, c] = &mut clients[..] else { unreachable!() };
        tokio::join!(a.connect(), b.connect(), c.connect());
        assert_eq!(env.handle.open_connections(), 3);

        tokio::join!(fetch(a), fetch(b), fetch(c));
        assert_eq!(env.stats.get("quic_requests"), Some(12));
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn idle_connection_is_closed_and_logged() {
    Box::pin(with_server(config(Duration::from_millis(300), false), |env| async move {
        let mut c = Client::new(&env.net, 50020, &[b"h3"]);
        c.connect().await;
        assert_eq!(env.handle.open_connections(), 1);
        // The client goes silent: it is not polled again.
        env.wait_open(0).await;
        let lines = env.lines();
        assert!(
            lines.iter().any(|l| l.contains("conn close peer=127.0.0.1:50020")
                && l.contains("reason=idle_timeout")),
            "{lines:?}"
        );
        assert_eq!(env.stats.get("quic_closed"), Some(1));
        drop(c);
    }))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn http3_violation_closes_with_h3_error_code() {
    Box::pin(with_server(config(Duration::from_secs(5), false), |env| async move {
        let mut c = Client::new(&env.net, 50030, &[b"h3"]);
        c.connect().await;
        // A SETTINGS frame (type 0x4, length 0) on a request stream is a frame error.
        c.conn.stream_send(0, &[0x04, 0x00], false).unwrap();
        c.until(|c| c.conn.peer_error().is_some()).await;
        let err = c.conn.peer_error().unwrap();
        assert!(err.is_app, "must be an application (HTTP/3) close");
        assert_eq!(err.error_code, 0x105, "H3_FRAME_UNEXPECTED");
        assert_eq!(env.stats.get("quic_h3_errors"), Some(1));

        env.wait_open(0).await;
        let lines = env.lines();
        assert!(
            lines.iter().any(|l| l.contains("conn close peer=127.0.0.1:50030")
                && l.contains("reason=local app=true code=0x105")),
            "{lines:?}"
        );
    }))
    .await;
}

#[test]
fn garbage_credentials_refuse_to_start() {
    let (log, _) = logger();
    let reg = StatsRegistry::new();
    let key_text = "c2VjcmV0a2V5";

    // Not PEM at all.
    let junk = TlsCredentials::new(b"junk", b"junk");
    let mut console = String::new();
    let r = QuicServer::new(config(Duration::from_secs(1), false), Some(&junk), &mut console, &mut Rng(0), &reg, log);
    assert!(matches!(r, Err(QuicError::Tls(_))));
    assert!(console.contains("refusing to start"), "{console}");

    // Well-formed PEM whose contents are not a certificate or key.
    let fake = TlsCredentials::new(
        b"-----BEGIN CERTIFICATE-----\nAQIDBA==\n-----END CERTIFICATE-----\n",
        b"-----BEGIN PRIVATE KEY-----\nc2VjcmV0a2V5\n-----END PRIVATE KEY-----\n",
    );
    let mut console = String::new();
    let r = QuicServer::new(config(Duration::from_secs(1), false), Some(&fake), &mut console, &mut Rng(0), &reg, log);
    assert!(matches!(r, Err(QuicError::Credentials)));
    assert!(console.contains("refusing to start"), "{console}");
    assert!(!console.contains(key_text) && !console.contains("secretkey"));

    // Missing credentials.
    let mut console = String::new();
    let r = QuicServer::new(config(Duration::from_secs(1), false), None, &mut console, &mut Rng(0), &reg, log);
    assert!(matches!(r, Err(QuicError::Tls(_))));
    assert!(console.contains("refusing to start"), "{console}");
}
