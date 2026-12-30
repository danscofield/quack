//! QUIC server: per-core receive loop, connection table, Retry, connection limit, drain,
//! HTTP/3 error closing, and request dispatch through the axum `Router`
//! (requirements 8.1 to 8.10 and 13.2).
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt;
use core::net::SocketAddr;
use core::time::Duration;

use axum::Router;
use boring::pkey::PKey;
use boring::ssl::{SslContextBuilder, SslMethod, SslVersion};
use boring::x509::X509;
use bytes::Bytes;
use hmac::{Hmac, Mac};
use quack_counters::{Counter, StatsRegistry};
use quack_log::Logger;
use quiche::h3;
use sha2::Sha256;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use tower::ServiceExt;

use crate::socket::{DatagramSocket, SocketError};
use crate::tls::{ParsedCredentials, TlsCredentials, TlsError, startup_check};
use crate::{CryptoRng, RETRY_KEY_LEN, RETRY_TOKEN_LEN, RetryTokenKey, h3_headers_to_request, response_to_h3_headers};

/// Length of the connection IDs the server issues.
pub const SCID_LEN: usize = 16;
/// Maximum UDP payload, matching the network stack's no-fragmentation limit.
pub const MAX_UDP_PAYLOAD: usize = 1350;
/// Minimum size of a datagram carrying a client Initial (RFC 9000 section 14.1).
const MIN_INITIAL_DATAGRAM: usize = 1200;
/// Largest request body the server buffers.
const MAX_REQUEST_BODY: usize = 1024 * 1024;
/// Largest response body the server buffers.
const MAX_RESPONSE_BODY: usize = 16 * 1024 * 1024;
/// Transport error `CONNECTION_REFUSED` (RFC 9000 section 20.1).
const CONNECTION_REFUSED: u64 = 0x2;
/// Transport error `INTERNAL_ERROR`.
const TRANSPORT_INTERNAL_ERROR: u64 = 0x1;
/// HTTP/3 `H3_MESSAGE_ERROR`.
const H3_MESSAGE_ERROR: u64 = 0x10e;
/// HTTP/3 `H3_INTERNAL_ERROR`.
const H3_INTERNAL_ERROR: u64 = 0x102;
/// Receive buffer size.
const RECV_BUF: usize = 4096;

/// Server settings.
#[derive(Debug, Clone)]
pub struct QuicConfig {
    /// UDP port the server listens on.
    pub port: u16,
    /// Maximum number of concurrent connections. New connections beyond it are refused.
    pub max_connections: usize,
    /// Idle time after which a connection is closed.
    pub idle_timeout: Duration,
    /// Require address validation through a Retry packet before allocating state.
    pub retry: bool,
    /// Maximum concurrent bidirectional streams per connection.
    pub max_streams_bidi: u64,
}

/// Why the server could not be created.
#[derive(Debug)]
pub enum QuicError {
    /// Credentials are missing or unparsable (already reported on the console).
    Tls(TlsError),
    /// The credentials parsed but the TLS library rejected them.
    Credentials,
    /// quiche rejected the configuration.
    Quic(quiche::Error),
    /// The HTTP/3 configuration was rejected.
    H3(h3::Error),
}

impl fmt::Display for QuicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tls(e) => write!(f, "{e}"),
            Self::Credentials => f.write_str("TLS library rejected the credentials"),
            Self::Quic(e) => write!(f, "quiche configuration error: {e}"),
            Self::H3(e) => write!(f, "http/3 configuration error: {e}"),
        }
    }
}

impl core::error::Error for QuicError {}

/// Shared control and status cell. Clone it to drain the server or watch the open
/// connection count from another task on the same core.
#[derive(Debug, Clone, Default)]
pub struct DrainHandle {
    draining: Rc<Cell<bool>>,
    open: Rc<Cell<usize>>,
}

impl DrainHandle {
    /// Stop accepting new connections. Existing connections keep running.
    pub fn drain(&self) {
        self.draining.set(true);
    }

    /// Whether [`drain`](Self::drain) has been called.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.get()
    }

    /// Number of connections currently in the table.
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.open.get()
    }
}

struct Stats {
    dropped: Counter,
    accepted: Counter,
    refused: Counter,
    retries: Counter,
    closed: Counter,
    requests: Counter,
    h3_errors: Counter,
}

impl Stats {
    fn register(reg: &StatsRegistry) -> Self {
        Self {
            dropped: reg.register("quic_dropped"),
            accepted: reg.register("quic_accepted"),
            refused: reg.register("quic_refused"),
            retries: reg.register("quic_retry_sent"),
            closed: reg.register("quic_closed"),
            requests: reg.register("quic_requests"),
            h3_errors: reg.register("quic_h3_errors"),
        }
    }
}

/// The QUIC server. Create it with [`QuicServer::new`], then call [`QuicServer::run`].
pub struct QuicServer {
    cfg: QuicConfig,
    qcfg: quiche::Config,
    h3cfg: h3::Config,
    token_key: RetryTokenKey,
    cid_key: [u8; RETRY_KEY_LEN],
    ctl: DrainHandle,
    stats: Stats,
    log: &'static Logger,
}

impl fmt::Debug for QuicServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicServer")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

fn build_quiche_config(creds: &ParsedCredentials, cfg: &QuicConfig) -> Result<quiche::Config, QuicError> {
    let bad = |_| QuicError::Credentials;
    let mut b = SslContextBuilder::new(SslMethod::tls()).map_err(bad)?;
    b.set_min_proto_version(Some(SslVersion::TLS1_3)).map_err(bad)?;
    let mut certs = creds.certs().iter();
    let leaf = certs.next().ok_or(QuicError::Credentials)?;
    let leaf = X509::from_der(leaf).map_err(bad)?;
    b.set_certificate(&leaf).map_err(bad)?;
    for c in certs {
        b.add_extra_chain_cert(X509::from_der(c).map_err(bad)?).map_err(bad)?;
    }
    let key = PKey::private_key_from_der(creds.key().expose()).map_err(bad)?;
    b.set_private_key(&key).map_err(bad)?;
    b.check_private_key().map_err(bad)?;

    let mut q = quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, b)
        .map_err(QuicError::Quic)?;
    q.set_application_protos(h3::APPLICATION_PROTOCOL).map_err(QuicError::Quic)?;
    let idle_ms = u64::try_from(cfg.idle_timeout.as_millis()).unwrap_or(u64::MAX);
    q.set_max_idle_timeout(idle_ms);
    q.set_max_recv_udp_payload_size(MAX_UDP_PAYLOAD);
    q.set_max_send_udp_payload_size(MAX_UDP_PAYLOAD);
    q.set_initial_max_data(10 * 1024 * 1024);
    q.set_initial_max_stream_data_bidi_local(1024 * 1024);
    q.set_initial_max_stream_data_bidi_remote(1024 * 1024);
    q.set_initial_max_stream_data_uni(1024 * 1024);
    q.set_initial_max_streams_bidi(cfg.max_streams_bidi);
    // HTTP/3 needs the control and two QPACK unidirectional streams.
    q.set_initial_max_streams_uni(16);
    q.set_disable_active_migration(true);
    q.enable_pacing(false);
    Ok(q)
}

impl QuicServer {
    /// Run [`startup_check`] and build the server.
    ///
    /// When credentials are missing or unparsable the reason is written to `console` and
    /// no server is created (requirements 9.2 and 9.3). The RNG seeds the Retry token key
    /// and the connection ID key.
    ///
    /// # Errors
    /// [`QuicError`] when the credentials or the configuration are rejected.
    pub fn new(
        cfg: QuicConfig,
        credentials: Option<&TlsCredentials>,
        console: &mut dyn fmt::Write,
        rng: &mut dyn CryptoRng,
        stats: &StatsRegistry,
        log: &'static Logger,
    ) -> Result<Self, QuicError> {
        let parsed = startup_check(credentials, console).map_err(QuicError::Tls)?;
        let qcfg = build_quiche_config(&parsed, &cfg).inspect_err(|e| {
            // The message never contains key bytes.
            let _ = writeln!(console, "quic server refusing to start: {e}");
        })?;
        let mut h3cfg = h3::Config::new().map_err(QuicError::H3)?;
        h3cfg.set_max_field_section_size(16 * 1024);
        let token_key = RetryTokenKey::generate(rng);
        let mut cid_key = [0u8; RETRY_KEY_LEN];
        rng.fill_bytes(&mut cid_key);
        Ok(Self {
            cfg,
            qcfg,
            h3cfg,
            token_key,
            cid_key,
            ctl: DrainHandle::default(),
            stats: Stats::register(stats),
            log,
        })
    }

    /// Stop accepting new connections (the network stack's address-change and power-off
    /// paths call this). Existing connections keep running.
    pub fn drain(&self) {
        self.ctl.drain();
    }

    /// A handle for draining and observing the server after `run` has taken ownership.
    #[must_use]
    pub fn drain_handle(&self) -> DrainHandle {
        self.ctl.clone()
    }

    /// Serve until the socket closes. Returns the error that closed it.
    ///
    /// Must be awaited on a tokio `current_thread` runtime with the time driver enabled.
    /// Request handlers run as local tasks inside this future.
    pub async fn run<S: DatagramSocket>(self, sock: S, router: Router) -> SocketError {
        let local = tokio::task::LocalSet::new();
        local.run_until(self.run_loop(sock, router)).await
    }

    async fn run_loop<S: DatagramSocket>(self, sock: S, router: Router) -> SocketError {
        let port = self.cfg.port;
        let (mut state, mut rx) = self.into_state(router);
        let mut buf = vec![0u8; RECV_BUF];
        loop {
            enum Ev {
                Dgram(Result<(usize, SocketAddr), SocketError>),
                Timer,
                Done(Done),
            }
            let deadline = state.next_deadline();
            let ev = tokio::select! {
                r = sock.recv_from(&mut buf) => Ev::Dgram(r),
                () = sleep_until_opt(deadline) => Ev::Timer,
                Some(d) = rx.recv() => Ev::Done(d),
            };
            let outs = match ev {
                Ev::Dgram(Ok((len, from))) => {
                    let local = SocketAddr::new(sock.local_ip(), port);
                    state.on_datagram(&mut buf[..len], from, local)
                }
                Ev::Dgram(Err(SocketError::Closed)) => return SocketError::Closed,
                Ev::Dgram(Err(_)) => {
                    state.stats.dropped.inc();
                    Vec::new()
                }
                Ev::Timer => state.on_timers(),
                Ev::Done(d) => state.on_response(d),
            };
            for (pkt, dst) in outs {
                if sock.send_to(&pkt, dst).await == Err(SocketError::Closed) {
                    return SocketError::Closed;
                }
            }
        }
    }

    fn into_state(self, router: Router) -> (State, UnboundedReceiver<Done>) {
        let (tx, rx) = unbounded_channel();
        (
            State {
                cfg: self.cfg,
                qcfg: self.qcfg,
                h3cfg: self.h3cfg,
                token_key: self.token_key,
                cid_key: self.cid_key,
                ctl: self.ctl,
                stats: self.stats,
                log: self.log,
                router,
                tx,
                conns: BTreeMap::new(),
                by_cid: BTreeMap::new(),
                timers: BTreeSet::new(),
                next_serial: 0,
            },
            rx,
        )
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => core::future::pending().await,
    }
}

/// A finished handler result, sent back to the connection loop.
struct Done {
    serial: u64,
    stream: u64,
    parts: http::response::Parts,
    body: Bytes,
}

struct ReqState {
    list: Vec<h3::Header>,
    body: Vec<u8>,
    oversize: bool,
}

struct Pending {
    stream: u64,
    headers: Option<Vec<h3::Header>>,
    body: Bytes,
    off: usize,
}

struct Conn {
    #[allow(clippy::struct_field_names)] // `conn` is the QUIC transport, `h3` the HTTP/3 layer
    conn: quiche::Connection,
    h3: Option<h3::Connection>,
    peer: SocketAddr,
    opened: Instant,
    scid: Vec<u8>,
    requests: BTreeMap<u64, ReqState>,
    pending: Vec<Pending>,
    deadline: Option<Instant>,
}

/// An outgoing datagram and its destination.
type Out = (Vec<u8>, SocketAddr);

struct State {
    cfg: QuicConfig,
    qcfg: quiche::Config,
    h3cfg: h3::Config,
    token_key: RetryTokenKey,
    cid_key: [u8; RETRY_KEY_LEN],
    ctl: DrainHandle,
    stats: Stats,
    log: &'static Logger,
    router: Router,
    tx: UnboundedSender<Done>,
    conns: BTreeMap<u64, Conn>,
    by_cid: BTreeMap<Vec<u8>, u64>,
    timers: BTreeSet<(Instant, u64)>,
    next_serial: u64,
}

/// Packet fields copied out of the borrowed header.
struct Hdr {
    ty: quiche::Type,
    version: u32,
    dcid: Vec<u8>,
    scid: Vec<u8>,
    token: Vec<u8>,
}

impl State {
    fn derive_cid(&self, input: &[u8]) -> [u8; SCID_LEN] {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.cid_key)
            .expect("HMAC accepts keys of any length");
        mac.update(input);
        let tag = mac.finalize().into_bytes();
        let mut out = [0u8; SCID_LEN];
        out.copy_from_slice(&tag[..SCID_LEN]);
        out
    }

    /// The wire token is the HMAC tag followed by the original DCID, so the server can
    /// recover the DCID without keeping state.
    fn mint_wire_token(&self, peer: &SocketAddr, odcid: &[u8]) -> Vec<u8> {
        let mut t = Vec::with_capacity(RETRY_TOKEN_LEN + odcid.len());
        t.extend_from_slice(&self.token_key.mint(peer, odcid));
        t.extend_from_slice(odcid);
        t
    }

    fn open_wire_token<'t>(&self, peer: &SocketAddr, token: &'t [u8]) -> Option<&'t [u8]> {
        if token.len() < RETRY_TOKEN_LEN || token.len() > RETRY_TOKEN_LEN + quiche::MAX_CONN_ID_LEN {
            return None;
        }
        let (tag, odcid) = token.split_at(RETRY_TOKEN_LEN);
        self.token_key.validate(peer, odcid, tag).then_some(odcid)
    }

    fn lookup(&self, h: &Hdr) -> Option<u64> {
        if let Some(s) = self.by_cid.get(&h.dcid) {
            return Some(*s);
        }
        if h.ty == quiche::Type::Short {
            return None;
        }
        // A client keeps using its original DCID until it hears from the server.
        self.by_cid.get(self.derive_cid(&h.dcid).as_slice()).copied()
    }

    /// Handle one received datagram and return the datagrams to send.
    fn on_datagram(&mut self, pkt: &mut [u8], from: SocketAddr, local: SocketAddr) -> Vec<Out> {
        let len = pkt.len();
        let Ok(h) = quiche::Header::from_slice(pkt, SCID_LEN) else {
            self.stats.dropped.inc();
            return Vec::new();
        };
        let hdr = Hdr {
            ty: h.ty,
            version: h.version,
            dcid: h.dcid.to_vec(),
            scid: h.scid.to_vec(),
            token: h.token.clone().unwrap_or_default(),
        };

        if let Some(serial) = self.lookup(&hdr) {
            let Some(mut c) = self.conns.remove(&serial) else {
                return Vec::new();
            };
            let info = quiche::RecvInfo { from, to: local };
            if let Err(e) = c.conn.recv(pkt, info) {
                if e != quiche::Error::Done {
                    self.stats.dropped.inc();
                }
            }
            return self.service(serial, c);
        }

        self.on_unknown(&hdr, pkt, len, from, local)
    }

    /// A packet for a connection that is not in the table. Only a well-formed client
    /// Initial can create state.
    fn on_unknown(&mut self, hdr: &Hdr, pkt: &mut [u8], len: usize, from: SocketAddr, local: SocketAddr) -> Vec<Out> {
        if hdr.ty != quiche::Type::Initial {
            self.stats.dropped.inc();
            return Vec::new();
        }
        if len < MIN_INITIAL_DATAGRAM || hdr.dcid.len() < 8 {
            self.stats.dropped.inc();
            return Vec::new();
        }
        if !quiche::version_is_supported(hdr.version) {
            let mut out = [0u8; 256];
            let scid = quiche::ConnectionId::from_ref(&hdr.scid);
            let dcid = quiche::ConnectionId::from_ref(&hdr.dcid);
            return match quiche::negotiate_version(&scid, &dcid, &mut out) {
                Ok(n) => vec![(out[..n].to_vec(), from)],
                Err(_) => Vec::new(),
            };
        }

        let mut odcid: Option<Vec<u8>> = None;
        let local_scid: Vec<u8>;
        if self.cfg.retry {
            if hdr.token.is_empty() {
                // Stateless: nothing is allocated until the client echoes a valid token.
                let new_scid = self.derive_cid(&hdr.dcid);
                let token = self.mint_wire_token(&from, &hdr.dcid);
                let mut out = [0u8; 512];
                let r = quiche::retry(
                    &quiche::ConnectionId::from_ref(&hdr.scid),
                    &quiche::ConnectionId::from_ref(&hdr.dcid),
                    &quiche::ConnectionId::from_ref(&new_scid),
                    &token,
                    hdr.version,
                    &mut out,
                );
                return match r {
                    Ok(n) => {
                        self.stats.retries.inc();
                        vec![(out[..n].to_vec(), from)]
                    }
                    Err(_) => Vec::new(),
                };
            }
            if hdr.dcid.len() != SCID_LEN {
                self.stats.dropped.inc();
                return Vec::new();
            }
            let Some(o) = self.open_wire_token(&from, &hdr.token) else {
                self.stats.dropped.inc();
                return Vec::new();
            };
            odcid = Some(o.to_vec());
            local_scid = hdr.dcid.clone();
        } else {
            local_scid = self.derive_cid(&hdr.dcid).to_vec();
        }

        let scid_ref = quiche::ConnectionId::from_ref(&local_scid);
        let odcid_ref = odcid.as_deref().map(quiche::ConnectionId::from_ref);
        let Ok(mut conn) =
            quiche::accept(&scid_ref, odcid_ref.as_ref(), local, from, &mut self.qcfg)
        else {
            self.stats.dropped.inc();
            return Vec::new();
        };
        if conn.recv(pkt, quiche::RecvInfo { from, to: local }).is_err() {
            self.stats.dropped.inc();
            return Vec::new();
        }

        if self.conns.len() >= self.cfg.max_connections || self.ctl.is_draining() {
            // Refuse. The connection object lives only on this stack frame, is never put
            // in the table, and is dropped after the CONNECTION_REFUSED close is flushed.
            self.stats.refused.inc();
            let _ = conn.close(false, CONNECTION_REFUSED, b"server busy");
            let (outs, _) = flush_packets(&mut conn);
            return outs;
        }

        let serial = self.next_serial;
        self.next_serial += 1;
        self.by_cid.insert(local_scid.clone(), serial);
        self.ctl.open.set(self.conns.len() + 1);
        self.stats.accepted.inc();
        self.log.info(
            "quic",
            format_args!("conn open peer={from} open={}", self.conns.len() + 1),
        );
        let c = Conn {
            conn,
            h3: None,
            peer: from,
            opened: Instant::now(),
            scid: local_scid,
            requests: BTreeMap::new(),
            pending: Vec::new(),
            deadline: None,
        };
        self.service(serial, c)
    }

    fn on_timers(&mut self) -> Vec<Out> {
        let now = Instant::now();
        let mut outs = Vec::new();
        while let Some(&(at, serial)) = self.timers.first() {
            if at > now {
                break;
            }
            self.timers.remove(&(at, serial));
            if let Some(mut c) = self.conns.remove(&serial) {
                c.deadline = None;
                c.conn.on_timeout();
                outs.extend(self.service(serial, c));
            }
        }
        outs
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.timers.first().map(|&(at, _)| at)
    }

    fn on_response(&mut self, d: Done) -> Vec<Out> {
        let Some(mut c) = self.conns.remove(&d.serial) else {
            return Vec::new();
        };
        c.pending.push(Pending {
            stream: d.stream,
            headers: Some(response_to_h3_headers(&d.parts)),
            body: d.body,
            off: 0,
        });
        self.service(d.serial, c)
    }

    /// Run the HTTP/3 layer for `c`, flush its packets, and put it back in the table, or
    /// retire it when quiche reports it closed. `c` must not be in `self.conns`.
    fn service(&mut self, serial: u64, mut c: Conn) -> Vec<Out> {
        if c.h3.is_none() && c.conn.is_established() {
            match h3::Connection::with_transport(&mut c.conn, &self.h3cfg) {
                Ok(h) => c.h3 = Some(h),
                Err(e) => self.close_h3(&mut c, &e),
            }
        }
        if let Some(mut h3c) = c.h3.take() {
            self.pump_h3(serial, &mut c, &mut h3c);
            c.h3 = Some(h3c);
        }

        let (outs, _) = flush_packets(&mut c.conn);

        if let Some(old) = c.deadline.take() {
            self.timers.remove(&(old, serial));
        }
        if c.conn.is_closed() {
            self.retire(&c);
            return outs;
        }
        if let Some(t) = c.conn.timeout() {
            let at = Instant::now() + t;
            c.deadline = Some(at);
            self.timers.insert((at, serial));
        }
        self.conns.insert(serial, c);
        outs
    }

    fn retire(&mut self, c: &Conn) {
        self.by_cid.remove(&c.scid);
        self.ctl.open.set(self.conns.len());
        self.stats.closed.inc();
        let ms = c.opened.elapsed().as_millis();
        let reason = if c.conn.is_timed_out() {
            String::from("idle_timeout")
        } else if let Some(e) = c.conn.peer_error() {
            format!("peer app={} code={:#x}", e.is_app, e.error_code)
        } else if let Some(e) = c.conn.local_error() {
            format!("local app={} code={:#x}", e.is_app, e.error_code)
        } else {
            String::from("closed")
        };
        self.log.info(
            "quic",
            format_args!("conn close peer={} duration_ms={ms} reason={reason}", c.peer),
        );
    }

    fn close_h3(&self, c: &mut Conn, e: &h3::Error) {
        self.stats.h3_errors.inc();
        // `Done` means the connection is already closing.
        let _ = c.conn.close(true, h3_error_code(e), b"");
    }

    fn close_with(&self, c: &mut Conn, code: u64) {
        self.stats.h3_errors.inc();
        let _ = c.conn.close(true, code, b"");
    }

    fn pump_h3(&self, serial: u64, c: &mut Conn, h3c: &mut h3::Connection) {
        loop {
            match h3c.poll(&mut c.conn) {
                Ok((sid, h3::Event::Headers { list, more_frames })) => {
                    if more_frames {
                        c.requests.insert(sid, ReqState { list, body: Vec::new(), oversize: false });
                    } else {
                        self.dispatch(serial, c, sid, &list, Bytes::new());
                    }
                }
                Ok((sid, h3::Event::Data)) => {
                    let mut tmp = [0u8; 2048];
                    while let Ok(n) = h3c.recv_body(&mut c.conn, sid, &mut tmp) {
                        if let Some(r) = c.requests.get_mut(&sid) {
                            if r.body.len() + n > MAX_REQUEST_BODY {
                                r.oversize = true;
                            } else {
                                r.body.extend_from_slice(&tmp[..n]);
                            }
                        }
                    }
                }
                Ok((sid, h3::Event::Finished)) => {
                    if let Some(r) = c.requests.remove(&sid) {
                        if r.oversize {
                            c.pending.push(status_only(sid, http::StatusCode::PAYLOAD_TOO_LARGE));
                        } else {
                            self.dispatch(serial, c, sid, &r.list, Bytes::from(r.body));
                        }
                    }
                }
                Ok((sid, h3::Event::Reset(_))) => {
                    c.requests.remove(&sid);
                    c.pending.retain(|p| p.stream != sid);
                }
                Ok((_, h3::Event::PriorityUpdate | h3::Event::GoAway)) => {}
                Err(h3::Error::Done) => break,
                Err(e) => {
                    self.close_h3(c, &e);
                    break;
                }
            }
        }
        c.pending.retain_mut(|p| !flush_pending(h3c, &mut c.conn, p));
    }

    fn dispatch(&self, serial: u64, c: &mut Conn, stream: u64, list: &[h3::Header], body: Bytes) {
        let req = match h3_headers_to_request(list, body) {
            Ok(r) => r.map(axum::body::Body::from),
            Err(e) => {
                self.log.warn(
                    "quic",
                    format_args!("conn peer={} malformed request: {e}", c.peer),
                );
                self.close_with(c, H3_MESSAGE_ERROR);
                return;
            }
        };
        self.stats.requests.inc();
        let router = self.router.clone();
        let tx = self.tx.clone();
        tokio::task::spawn_local(async move {
            let resp = match router.oneshot(req).await {
                Ok(r) => r,
                Err(never) => match never {},
            };
            let (parts, body) = resp.into_parts();
            let done = if let Ok(body) = axum::body::to_bytes(body, MAX_RESPONSE_BODY).await {
                Done { serial, stream, parts, body }
            } else {
                let (mut parts, ()) = http::Response::new(()).into_parts();
                parts.status = http::StatusCode::INTERNAL_SERVER_ERROR;
                Done { serial, stream, parts, body: Bytes::new() }
            };
            let _ = tx.send(done);
        });
    }
}

fn status_only(stream: u64, status: http::StatusCode) -> Pending {
    let (mut parts, ()) = http::Response::new(()).into_parts();
    parts.status = status;
    Pending {
        stream,
        headers: Some(response_to_h3_headers(&parts)),
        body: Bytes::new(),
        off: 0,
    }
}

/// Write as much of a response as flow control allows. Returns `true` when the response
/// is complete or abandoned.
fn flush_pending(h3c: &mut h3::Connection, conn: &mut quiche::Connection, p: &mut Pending) -> bool {
    if let Some(hdrs) = &p.headers {
        let fin = p.body.is_empty();
        match h3c.send_response(conn, p.stream, hdrs, fin) {
            Ok(()) => {
                p.headers = None;
                if fin {
                    return true;
                }
            }
            Err(h3::Error::StreamBlocked | h3::Error::Done) => return false,
            Err(_) => {
                let _ = conn.stream_shutdown(p.stream, quiche::Shutdown::Write, H3_INTERNAL_ERROR);
                return true;
            }
        }
    }
    while p.off < p.body.len() {
        match h3c.send_body(conn, p.stream, &p.body[p.off..], true) {
            Ok(0) | Err(h3::Error::StreamBlocked | h3::Error::Done) => return false,
            Ok(n) => p.off += n,
            Err(_) => {
                let _ = conn.stream_shutdown(p.stream, quiche::Shutdown::Write, H3_INTERNAL_ERROR);
                return true;
            }
        }
    }
    true
}

/// Drain `conn.send()` into datagrams. The flag reports whether a send error closed it.
fn flush_packets(conn: &mut quiche::Connection) -> (Vec<Out>, bool) {
    let mut outs = Vec::new();
    let mut out = [0u8; MAX_UDP_PAYLOAD];
    loop {
        match conn.send(&mut out) {
            Ok((n, info)) => outs.push((out[..n].to_vec(), info.to)),
            Err(quiche::Error::Done) => return (outs, false),
            Err(_) => {
                let _ = conn.close(false, TRANSPORT_INTERNAL_ERROR, b"send failed");
                return (outs, true);
            }
        }
    }
}

/// RFC 9114 section 8.1 error code for an HTTP/3 layer error. quiche keeps its own
/// mapping private, so the table is repeated here.
fn h3_error_code(e: &h3::Error) -> u64 {
    use h3::Error as E;
    match e {
        E::Done => 0x100,
        E::InternalError => 0x102,
        E::StreamCreationError => 0x103,
        E::ClosedCriticalStream => 0x104,
        E::FrameUnexpected => 0x105,
        E::FrameError => 0x106,
        E::ExcessiveLoad => 0x107,
        E::IdError => 0x108,
        E::SettingsError => 0x109,
        E::MissingSettings => 0x10a,
        E::RequestRejected => 0x10b,
        E::RequestCancelled => 0x10c,
        E::RequestIncomplete => 0x10d,
        E::MessageError => 0x10e,
        E::ConnectError => 0x10f,
        E::VersionFallback => 0x110,
        E::QpackDecompressionFailed => 0x200,
        _ => H3_INTERNAL_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boring::asn1::Asn1Time;
    use boring::ec::{EcGroup, EcKey};
    use boring::nid::Nid;
    use boring::x509::X509NameBuilder;

    struct Counter8(u8);
    impl CryptoRng for Counter8 {
        fn fill_bytes(&mut self, dest: &mut [u8]) {
            for b in dest {
                self.0 = self.0.wrapping_add(7);
                *b = self.0;
            }
        }
    }

    struct NullSink;
    impl quack_log::ConsoleSink for NullSink {
        fn write_str(&self, _: &str) {}
    }
    struct ZeroClock;
    impl quack_log::LogClock for ZeroClock {
        fn now_micros(&self) -> u64 {
            0
        }
    }

    fn logger() -> &'static Logger {
        static SINK: NullSink = NullSink;
        static CLOCK: ZeroClock = ZeroClock;
        std::boxed::Box::leak(std::boxed::Box::new(Logger::new(
            &SINK,
            &CLOCK,
            quack_log::Level::Debug,
            1000,
        )))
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

    fn cfg(max: usize, retry: bool) -> QuicConfig {
        QuicConfig {
            port: 4433,
            max_connections: max,
            idle_timeout: Duration::from_secs(5),
            retry,
            max_streams_bidi: 8,
        }
    }

    fn state(max: usize, retry: bool) -> (State, StatsRegistry) {
        let reg = StatsRegistry::new();
        let creds = credentials();
        let mut console = String::new();
        let srv = QuicServer::new(cfg(max, retry), Some(&creds), &mut console, &mut Counter8(0), &reg, logger())
            .expect("server");
        (srv.into_state(Router::new()).0, reg)
    }

    fn client_initial() -> Vec<u8> {
        client_initial_with(0x11)
    }

    const PEER: &str = "127.0.0.1:50000";
    const LOCAL: &str = "127.0.0.1:4433";

    #[test]
    fn missing_credentials_refuse_to_start() {
        let mut console = String::new();
        let r = QuicServer::new(cfg(1, false), None, &mut console, &mut Counter8(0), &StatsRegistry::new(), logger());
        assert!(matches!(r, Err(QuicError::Tls(_))));
        assert!(console.contains("refusing to start"));
    }

    #[test]
    fn malformed_datagrams_are_dropped_without_state_or_reply() {
        let (mut s, reg) = state(4, false);
        for junk in [&[][..], &[0xc0][..], &[0xff; 40][..], &[0x40; 3][..]] {
            let mut d = junk.to_vec();
            assert!(s.on_datagram(&mut d, PEER.parse().unwrap(), LOCAL.parse().unwrap()).is_empty());
        }
        assert!(s.conns.is_empty() && s.by_cid.is_empty());
        assert!(reg.get("quic_dropped").unwrap() >= 3);
    }

    #[test]
    fn initial_is_accepted_then_refused_at_the_limit() {
        let (mut s, reg) = state(1, false);
        let (peer, local) = (PEER.parse().unwrap(), LOCAL.parse().unwrap());
        let mut first = client_initial();
        s.on_datagram(&mut first, peer, local);
        assert_eq!(s.conns.len(), 1);
        // Same client, a second connection from another address.
        let other = "127.0.0.2:50001".parse().unwrap();
        let mut second = client_initial_with(0x22);
        let outs = s.on_datagram(&mut second, other, local);
        assert_eq!(s.conns.len(), 1, "no state beyond the limit");
        assert!(!outs.is_empty(), "refusal is sent");
        assert_eq!(reg.get("quic_refused"), Some(1));
        s.ctl.drain();
        let mut third = client_initial_with(0x33);
        s.on_datagram(&mut third, "127.0.0.3:1".parse().unwrap(), local);
        assert_eq!(s.conns.len(), 1);
        assert_eq!(reg.get("quic_refused"), Some(2));
    }

    fn client_initial_with(b: u8) -> Vec<u8> {
        let mut c = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        c.set_application_protos(h3::APPLICATION_PROTOCOL).unwrap();
        c.verify_peer(false);
        let scid = [b; SCID_LEN];
        let mut conn = quiche::connect(
            Some("localhost"),
            &quiche::ConnectionId::from_ref(&scid),
            "127.0.0.1:50000".parse().unwrap(),
            "127.0.0.1:4433".parse().unwrap(),
            &mut c,
        )
        .unwrap();
        let mut out = [0u8; 1350];
        let (n, _) = conn.send(&mut out).unwrap();
        out[..n].to_vec()
    }

    #[test]
    fn retry_is_sent_before_any_state_is_allocated() {
        let (mut s, reg) = state(4, true);
        let mut d = client_initial();
        let outs = s.on_datagram(&mut d, PEER.parse().unwrap(), LOCAL.parse().unwrap());
        assert_eq!(outs.len(), 1);
        assert!(s.conns.is_empty());
        assert_eq!(reg.get("quic_retry_sent"), Some(1));
    }

    #[test]
    fn wire_token_binds_address_and_recovers_odcid() {
        let (s, _) = state(1, true);
        let a: SocketAddr = PEER.parse().unwrap();
        let b: SocketAddr = "127.0.0.1:50001".parse().unwrap();
        let t = s.mint_wire_token(&a, &[9; 12]);
        assert_eq!(s.open_wire_token(&a, &t), Some(&[9u8; 12][..]));
        assert_eq!(s.open_wire_token(&b, &t), None);
        assert_eq!(s.open_wire_token(&a, &t[..10]), None);
    }
}
