//! One TCP connection: TLS handshake, then hyper HTTP/1.1 or HTTP/2 chosen by ALPN
//! (requirements 3.1 to 3.6, 5.2, 5.3, 7.1).
use crate::rt::{TokioIo, TokioTimer};
use crate::{
    AltSvcLayer, HttpVersion, LocalExec, TcpDrainHandle, TcpServerConfig, TcpStats, accept_tls,
};
use alloc::boxed::Box;
use alloc::rc::Rc;
use boring::ssl::SslAcceptor;
use core::cell::Cell;
use core::convert::Infallible;
use core::error::Error as StdError;
use core::future::Future;
use core::net::SocketAddrV4;
use core::pin::{Pin, pin};
use core::task::{Context, Poll};
use core::time::Duration;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::server::conn::{http1, http2};
use hyper::{Request, Response};
use quack_counters::Counter;
use quack_log::{Level, Logger};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tower::{Layer, Service, ServiceExt};
/// Everything a connection task needs, shared by all connections of a core.
pub struct ConnContext {
    /// TLS acceptor built from the shared credentials.
    pub acceptor: SslAcceptor,
    /// Server configuration.
    pub cfg: TcpServerConfig,
    /// Counters.
    pub stats: TcpStats,
    /// Logger for connection lines.
    pub log: &'static Logger,
    /// Drain flag and open connection count.
    pub drain: TcpDrainHandle,
}
impl core::fmt::Debug for ConnContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ConnContext")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}
/// In-flight request count and the time the last one ended.
#[derive(Debug)]
struct ActivityState {
    in_flight: Cell<usize>,
    last_end: Cell<Instant>,
}
/// Held while a request (including its streaming response body) is in flight.
#[derive(Debug)]
struct Guard(Rc<ActivityState>);
impl Guard {
    fn new(state: &Rc<ActivityState>) -> Self {
        state.in_flight.set(state.in_flight.get() + 1);
        Self(Rc::clone(state))
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.0
            .in_flight
            .set(self.0.in_flight.get().saturating_sub(1));
        self.0.last_end.set(Instant::now());
    }
}
/// A response body that keeps its request marked in flight until it is dropped.
#[derive(Debug)]
pub struct GuardBody<B> {
    inner: B,
    _guard: Guard,
}
impl<B: Body + Unpin> Body for GuardBody<B> {
    type Data = B::Data;
    type Error = B::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
/// Adapts a tower service to hyper and tracks in-flight requests.
#[derive(Debug)]
struct Activity<S> {
    inner: S,
    state: Rc<ActivityState>,
    requests: Counter,
}
impl<S, RB> hyper::service::Service<Request<Incoming>> for Activity<S>
where
    S: Service<Request<Incoming>, Response = Response<RB>> + Clone + 'static,
    S::Future: 'static,
    RB: Body + Unpin + 'static,
{
    type Response = Response<GuardBody<RB>>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>>>>;
    fn call(&self, req: Request<Incoming>) -> Self::Future {
        self.requests.inc();
        let guard = Guard::new(&self.state);
        let svc = self.inner.clone();
        Box::pin(async move {
            let (parts, body) = svc.oneshot(req).await?.into_parts();
            Ok(Response::from_parts(
                parts,
                GuardBody {
                    inner: body,
                    _guard: guard,
                },
            ))
        })
    }
}
/// Resolves when no request has been in flight for `idle`.
async fn idle_watchdog(state: &ActivityState, idle: Duration) {
    loop {
        let deadline = if state.in_flight.get() > 0 {
            Instant::now() + idle
        } else {
            state.last_end.get() + idle
        };
        tokio::time::sleep_until(deadline).await;
        if state.in_flight.get() == 0 && Instant::now() >= state.last_end.get() + idle {
            return;
        }
    }
}
/// Poll the hyper connection, and start a graceful shutdown when the server drains or
/// the connection goes idle. The connection keeps being polled until it finishes.
macro_rules! drive {
    ($conn:expr, $ctx:expr, $state:expr) => {{
        let mut conn = pin!($conn);
        let mut shutting = false;
        let mut idle = pin!(idle_watchdog(&$state, $ctx.cfg.idle_timeout));
        let mut drained = pin!($ctx.drain.drained());
        loop {
            tokio::select! {
                r = conn.as_mut() => break r,
                () = &mut drained, if !shutting => {
                    conn.as_mut().graceful_shutdown();
                    shutting = true;
                }
                () = &mut idle, if !shutting => {
                    conn.as_mut().graceful_shutdown();
                    shutting = true;
                }
            }
        }
    }};
}
/// Whether a hyper error is a protocol violation rather than a peer that went away
/// or a timeout.
fn is_protocol_error(e: &hyper::Error) -> bool {
    if e.is_canceled() || e.is_closed() || e.is_incomplete_message() || e.is_timeout() {
        return false;
    }
    let mut src: Option<&dyn StdError> = e.source();
    while let Some(s) = src {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::{
                BrokenPipe, ConnectionAborted, ConnectionReset, TimedOut, UnexpectedEof,
            };
            return !matches!(
                io.kind(),
                BrokenPipe | ConnectionAborted | ConnectionReset | TimedOut | UnexpectedEof
            );
        }
        src = s.source();
    }
    true
}
/// Serve one accepted connection until it ends.
///
/// The caller has already counted the connection in `ctx.stats.accepted` and called
/// `ctx.drain.connection_opened()` (so the limit check sees it before this task
/// starts). This function balances that with `connection_closed()` and
/// `ctx.stats.closed` when the connection ends, whatever the outcome.
pub async fn serve_connection<S, R, RB>(ctx: &ConnContext, stream: S, peer: SocketAddrV4, router: R)
where
    S: AsyncRead + AsyncWrite + Unpin + 'static,
    R: Service<Request<Incoming>, Response = Response<RB>, Error = Infallible> + Clone + 'static,
    R::Future: 'static,
    RB: Body + Unpin + 'static,
    RB::Data: Send,
    RB::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    let started = Instant::now();
    let tls = accept_tls(
        &ctx.acceptor,
        stream,
        peer,
        ctx.cfg.handshake_timeout,
        &ctx.stats,
        ctx.log,
    )
    .await;
    if let Ok(tls) = tls {
        let version = HttpVersion::from_alpn(tls.ssl().selected_alpn_protocol());
        let proto = if version == HttpVersion::Http2 {
            "h2"
        } else {
            "http/1.1"
        };
        ctx.log.log(
            Level::Info,
            "tcp",
            format_args!("open peer={peer} proto={proto}"),
        );
        let result = match ctx.cfg.alt_svc {
            Some(a) => run(ctx, tls, version, AltSvcLayer::new(a).layer(router)).await,
            None => run(ctx, tls, version, router).await,
        };
        let is_err = match &result {
            Err(e) if is_protocol_error(e) => {
                ctx.stats.http_tcp_errors.inc();
                true
            }
            _ => false,
        };
        let ms = started.elapsed().as_millis();
        ctx.log.log(
            Level::Info,
            "tcp",
            format_args!("close peer={peer} proto={proto} duration_ms={ms} error={is_err}"),
        );
    }
    ctx.drain.connection_closed();
    ctx.stats.closed.inc();
}
async fn run<T, S, RB>(
    ctx: &ConnContext,
    tls: T,
    version: HttpVersion,
    svc: S,
) -> Result<(), hyper::Error>
where
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    S: Service<Request<Incoming>, Response = Response<RB>> + Clone + 'static,
    S::Future: 'static,
    S::Error: Into<Box<dyn StdError + Send + Sync>>,
    RB: Body + Unpin + 'static,
    RB::Data: Send,
    RB::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    let state = Rc::new(ActivityState {
        in_flight: Cell::new(0),
        last_end: Cell::new(Instant::now()),
    });
    let io = TokioIo::new(tls);
    let header_limit = ctx.cfg.max_header_bytes;
    match version {
        HttpVersion::Http2 => {
            let svc = Activity {
                inner: svc,
                state: Rc::clone(&state),
                requests: ctx.stats.http2_requests.clone(),
            };
            let conn = http2::Builder::new(LocalExec)
                .max_concurrent_streams(Some(ctx.cfg.max_concurrent_streams))
                .max_header_list_size(u32::try_from(header_limit).unwrap_or(u32::MAX))
                .serve_connection(io, svc);
            drive!(conn, ctx, state)
        }
        HttpVersion::Http1 => {
            let svc = Activity {
                inner: svc,
                state: Rc::clone(&state),
                requests: ctx.stats.http1_requests.clone(),
            };
            let conn = http1::Builder::new()
                .timer(TokioTimer)
                .keep_alive(true)
                // hyper panics below 8192.
                .max_buf_size(header_limit.max(8192))
                .header_read_timeout(ctx.cfg.idle_timeout)
                .serve_connection(io, svc);
            drive!(conn, ctx, state)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::AltSvc;
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use axum::Router;
    use axum::body::Body as AxBody;
    use axum::routing::get;
    use boring::asn1::Asn1Time;
    use boring::ec::{EcGroup, EcKey};
    use boring::nid::Nid;
    use boring::pkey::PKey;
    use boring::ssl::{SslConnector, SslMethod, SslVerifyMode};
    use boring::x509::{X509, X509NameBuilder};
    use quack_counters::StatsRegistry;
    use quack_http3::TlsCredentials;
    use quack_log::{ConsoleSink, LogClock};
    use quack_net::TcpBuffers;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::sync::Notify;
    use tokio::task::{JoinHandle, LocalSet};
    use tokio_boring::SslStream;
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
    fn leak<T>(v: T) -> &'static T {
        Box::leak(Box::new(v))
    }
    const PEER: SocketAddrV4 = SocketAddrV4::new(core::net::Ipv4Addr::new(10, 0, 0, 2), 40000);
    const IDLE: Duration = Duration::from_secs(30);
    struct T {
        ctx: Rc<ConnContext>,
        reg: StatsRegistry,
        sink: &'static VecSink,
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
    fn setup(idle: Duration, alt_svc: Option<AltSvc>) -> T {
        let reg = StatsRegistry::new();
        let sink = leak(VecSink(Mutex::new(String::new())));
        let cfg = TcpServerConfig {
            port: 443,
            max_connections: 16,
            backlog: 4,
            buffers: TcpBuffers { rx: 4096, tx: 4096 },
            handshake_timeout: Duration::from_secs(10),
            idle_timeout: idle,
            max_concurrent_streams: 100,
            max_header_bytes: 16 * 1024,
            alt_svc,
        };
        let ctx = ConnContext {
            acceptor: crate::build_acceptor(&creds()).unwrap(),
            cfg,
            stats: TcpStats::register(&reg),
            log: leak(Logger::new(sink, leak(Zero), Level::Debug, 1000)),
            drain: TcpDrainHandle::default(),
        };
        T {
            ctx: Rc::new(ctx),
            reg,
            sink,
        }
    }
    impl T {
        fn serve(&self, router: Router) -> (DuplexStream, JoinHandle<()>) {
            let (c, s) = tokio::io::duplex(256 * 1024);
            let ctx = Rc::clone(&self.ctx);
            ctx.stats.accepted.inc();
            ctx.drain.connection_opened();
            let h =
                tokio::task::spawn_local(
                    async move { serve_connection(&ctx, s, PEER, router).await },
                );
            (c, h)
        }
        fn count(&self, name: &str) -> u64 {
            self.reg.get(name).unwrap()
        }
    }
    async fn tls_client(c: DuplexStream, alpn: &[u8]) -> SslStream<DuplexStream> {
        let mut b = SslConnector::builder(SslMethod::tls()).unwrap();
        b.set_verify(SslVerifyMode::NONE);
        b.set_alpn_protos(alpn).unwrap();
        tokio_boring::connect(b.build().configure().unwrap(), "localhost", c)
            .await
            .unwrap()
    }
    const H2: &[u8] = b"\x02h2";
    const H1: &[u8] = b"\x08http/1.1";
    fn hello_router() -> Router {
        Router::new().route("/", get(|| async { "hello" }))
    }
    async fn body_of(resp: Response<Incoming>) -> (http::response::Parts, Vec<u8>) {
        let (parts, body) = resp.into_parts();
        (
            parts,
            axum::body::to_bytes(AxBody::new(body), 1 << 20)
                .await
                .unwrap()
                .to_vec(),
        )
    }
    async fn h1_get(tls: SslStream<DuplexStream>) -> (http::response::Parts, Vec<u8>) {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .unwrap();
        drop(tokio::task::spawn_local(conn));
        let req = Request::builder().uri("/").body(AxBody::empty()).unwrap();
        body_of(sender.send_request(req).await.unwrap()).await
    }
    async fn h2_get(tls: SslStream<DuplexStream>) -> (http::response::Parts, Vec<u8>) {
        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(LocalExec, TokioIo::new(tls))
                .await
                .unwrap();
        drop(tokio::task::spawn_local(conn));
        let req = Request::builder()
            .uri("https://localhost/")
            .body(AxBody::empty())
            .unwrap();
        body_of(sender.send_request(req).await.unwrap()).await
    }
    /// One HTTP/2 frame: (type, flags, stream id, payload).
    async fn frame(s: &mut SslStream<DuplexStream>) -> Option<(u8, u8, u32, Vec<u8>)> {
        let mut h = [0u8; 9];
        s.read_exact(&mut h).await.ok()?;
        let len = (usize::from(h[0]) << 16) | (usize::from(h[1]) << 8) | usize::from(h[2]);
        let id = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff;
        let mut p = alloc::vec![0u8; len];
        s.read_exact(&mut p).await.ok()?;
        Some((h[3], h[4], id, p))
    }
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    const EMPTY_SETTINGS: &[u8] = &[0, 0, 0, 4, 0, 0, 0, 0, 0];
    #[tokio::test(start_paused = true)]
    async fn same_router_answers_http1_and_http2_with_same_body() {
        LocalSet::new()
            .run_until(async {
                let t = setup(
                    IDLE,
                    Some(AltSvc {
                        quic_port: 443,
                        max_age_secs: 60,
                    }),
                );
                let (c, h1) = t.serve(hello_router());
                let (p1, b1) = h1_get(tls_client(c, H1).await).await;
                let (c, h2) = t.serve(hello_router());
                let (p2, b2) = h2_get(tls_client(c, H2).await).await;
                assert_eq!(b1, b"hello");
                assert_eq!(b1, b2);
                assert_eq!(p1.status, 200);
                assert_eq!(p2.status, 200);
                assert_eq!(p1.headers["alt-svc"], "h3=\":443\"; ma=60");
                assert_eq!(p2.headers["alt-svc"], "h3=\":443\"; ma=60");
                assert_eq!(
                    (t.count("http1_requests"), t.count("http2_requests")),
                    (1, 1)
                );
                assert_eq!(t.count("http_tcp_errors"), 0);
                // Both connections end by idling out.
                h1.await.unwrap();
                h2.await.unwrap();
                assert_eq!(t.count("tcp_closed"), 2);
                assert_eq!(t.ctx.drain.open_connections(), 0);
                let log = t.sink.0.lock().unwrap().clone();
                assert!(log.contains("open peer=10.0.0.2:40000 proto=h2"), "{log}");
                assert!(
                    log.contains("close peer=10.0.0.2:40000 proto=http/1.1 duration_ms="),
                    "{log}"
                );
            })
            .await;
    }
    #[tokio::test(start_paused = true)]
    async fn http2_settings_advertise_stream_limit() {
        LocalSet::new()
            .run_until(async {
                let t = setup(IDLE, None);
                let (c, _h) = t.serve(hello_router());
                let mut s = tls_client(c, H2).await;
                s.write_all(PREFACE).await.unwrap();
                s.write_all(EMPTY_SETTINGS).await.unwrap();
                let (ty, flags, _, payload) = frame(&mut s).await.unwrap();
                assert_eq!((ty, flags), (4, 0));
                let settings: Vec<(u16, u32)> = payload
                    .chunks_exact(6)
                    .map(|e| {
                        (
                            u16::from_be_bytes([e[0], e[1]]),
                            u32::from_be_bytes([e[2], e[3], e[4], e[5]]),
                        )
                    })
                    .collect();
                assert!(settings.contains(&(3, 100)), "{settings:?}");
                assert!(settings.contains(&(6, 16 * 1024)), "{settings:?}");
            })
            .await;
    }
    #[tokio::test(start_paused = true)]
    async fn oversized_headers_are_rejected() {
        LocalSet::new()
            .run_until(async {
                let t = setup(IDLE, None);
                let (c, h) = t.serve(hello_router());
                let mut s = tls_client(c, H1).await;
                let mut req = Vec::from(&b"GET / HTTP/1.1\r\nHost: x\r\nX-Big: "[..]);
                req.extend(core::iter::repeat_n(b'a', 40_000));
                req.extend_from_slice(b"\r\n\r\n");
                let _ = s.write_all(&req).await;
                let mut out = Vec::new();
                let _ = s.read_to_end(&mut out).await;
                let text = String::from_utf8_lossy(&out);
                assert!(
                    text.is_empty() || text.starts_with("HTTP/1.1 431"),
                    "{text}"
                );
                h.await.unwrap();
                assert_eq!(t.count("tcp_closed"), 1);
            })
            .await;
    }
    #[tokio::test(start_paused = true)]
    async fn bad_http2_preface_closes_and_counts_error() {
        LocalSet::new()
            .run_until(async {
                let t = setup(IDLE, None);
                let (c, h) = t.serve(hello_router());
                let mut s = tls_client(c, H2).await;
                s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\nxxxxxxxxxxxxxxxx")
                    .await
                    .unwrap();
                let mut out = Vec::new();
                let _ = s.read_to_end(&mut out).await;
                h.await.unwrap();
                assert_eq!(t.count("http_tcp_errors"), 1);
                assert_eq!(t.count("tcp_closed"), 1);
                assert!(t.sink.0.lock().unwrap().contains("error=true"));
            })
            .await;
    }
    #[tokio::test(start_paused = true)]
    async fn idle_connection_closes() {
        LocalSet::new()
            .run_until(async {
                let t = setup(IDLE, None);
                let (c, h) = t.serve(hello_router());
                let tls = tls_client(c, H1).await;
                let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
                    .await
                    .unwrap();
                let client = tokio::task::spawn_local(conn);
                let req = Request::builder().uri("/").body(AxBody::empty()).unwrap();
                let (_, body) = body_of(sender.send_request(req).await.unwrap()).await;
                assert_eq!(body, b"hello");
                assert_eq!(t.ctx.drain.open_connections(), 1);
                tokio::time::timeout(IDLE * 2, h)
                    .await
                    .expect("server closes the idle connection")
                    .unwrap();
                assert_eq!(t.ctx.drain.open_connections(), 0);
                assert_eq!(t.count("tcp_closed"), 1);
                assert_eq!(t.count("http_tcp_errors"), 0);
                drop(tokio::time::timeout(IDLE, client).await);
            })
            .await;
    }
    #[allow(
        clippy::many_single_char_names,
        reason = "short names for the pipe ends and handles"
    )]
    #[tokio::test(start_paused = true)]
    async fn drain_sends_goaway_and_finishes_in_flight_requests() {
        LocalSet::new()
            .run_until(async {
                let t = setup(IDLE, None);
                let started = Arc::new(Notify::new());
                let gate = Arc::new(Notify::new());
                let (st, ga) = (Arc::clone(&started), Arc::clone(&gate));
                let router = Router::new().route(
                    "/",
                    get(move || {
                        let (st, ga) = (Arc::clone(&st), Arc::clone(&ga));
                        async move {
                            st.notify_one();
                            ga.notified().await;
                            "done"
                        }
                    }),
                );
                let (c, h) = t.serve(router);
                let mut s = tls_client(c, H2).await;
                s.write_all(PREFACE).await.unwrap();
                s.write_all(EMPTY_SETTINGS).await.unwrap();
                // HEADERS, stream 1, END_STREAM | END_HEADERS: GET https localhost /
                let block: &[u8] = b"\x82\x87\x84\x41\x09localhost";
                let mut hdr =
                    alloc::vec![0, 0, u8::try_from(block.len()).unwrap(), 1, 0x5, 0, 0, 0, 1];
                hdr.extend_from_slice(block);
                s.write_all(&hdr).await.unwrap();
                started.notified().await;
                t.ctx.drain.drain();
                loop {
                    let (ty, ..) = frame(&mut s).await.expect("GOAWAY before close");
                    if ty == 7 {
                        break;
                    }
                }
                assert!(
                    !h.is_finished(),
                    "in-flight request keeps the connection open"
                );
                gate.notify_one();
                let mut body = Vec::new();
                loop {
                    let Some((ty, flags, id, p)) = frame(&mut s).await else {
                        panic!("closed before response ended")
                    };
                    if ty == 6 && flags & 1 == 0 {
                        // Graceful shutdown waits for the PING that follows the first GOAWAY.
                        let mut ack = alloc::vec![0, 0, 8, 6, 1, 0, 0, 0, 0];
                        ack.extend_from_slice(&p);
                        s.write_all(&ack).await.unwrap();
                    }
                    if ty == 0 && id == 1 {
                        body.extend_from_slice(&p);
                        if flags & 1 != 0 {
                            break;
                        }
                    }
                }
                assert_eq!(body, b"done");
                // The server sends its final GOAWAY and closes.
                let mut rest = Vec::new();
                let _ = s.read_to_end(&mut rest).await;
                h.await.unwrap();
                assert_eq!(t.count("tcp_closed"), 1);
                assert_eq!(t.count("http_tcp_errors"), 0);
            })
            .await;
    }
}
