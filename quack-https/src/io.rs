//! Adapters between `quack-net` TCP and the tokio traits the server is written against
//! (requirements 3.1, 3.2, 9.2).
use crate::{AcceptError, Listener};
use core::net::SocketAddrV4;
use core::pin::Pin;
use core::task::{Context, Poll};
use quack_net::{NetDevice, TcpError, TcpListener, TcpStream};
use std::io;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A `quack_net::TcpStream` as a tokio `AsyncRead + AsyncWrite` stream.
///
/// Like the stream it wraps, it is `!Send` and must run on a `LocalSet`.
#[derive(Debug)]
pub struct NetStream<D: NetDevice>(TcpStream<D>);

impl<D: NetDevice> NetStream<D> {
    /// Wrap `stream`.
    #[must_use]
    pub fn new(stream: TcpStream<D>) -> Self {
        Self(stream)
    }

    /// The remote address.
    #[must_use]
    pub fn peer(&self) -> SocketAddrV4 {
        self.0.peer()
    }

    /// Reset the connection instead of closing it with a FIN.
    pub fn abort(&self) {
        self.0.abort();
    }
}

fn io_error(e: TcpError) -> io::Error {
    match e {
        TcpError::Reset => io::ErrorKind::ConnectionReset.into(),
        TcpError::Closed => io::ErrorKind::BrokenPipe.into(),
    }
}

impl<D: NetDevice> AsyncRead for NetStream<D> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let dst = buf.initialize_unfilled();
        match self.0.poll_read(cx, dst) {
            Poll::Ready(Ok(n)) => {
                buf.advance(n);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(io_error(e))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<D: NetDevice> AsyncWrite for NetStream<D> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.poll_write(cx, buf).map_err(io_error)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Written bytes sit in the smoltcp send buffer; the stack sends them on its next poll.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_close(cx).map_err(io_error)
    }
}

impl<D: NetDevice + 'static> Listener for TcpListener<D> {
    type Stream = NetStream<D>;

    async fn accept(&mut self) -> Result<(NetStream<D>, SocketAddrV4), AcceptError> {
        match TcpListener::accept(self).await {
            Ok((stream, peer)) => Ok((NetStream::new(stream), peer)),
            Err(_) => Err(AcceptError::Closed),
        }
    }

    fn refuse(&mut self, stream: NetStream<D>) {
        stream.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalExec, TcpServer, TcpServerConfig, TokioIo};
    use alloc::boxed::Box;
    use alloc::rc::Rc;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use boring::asn1::Asn1Time;
    use boring::ec::{EcGroup, EcKey};
    use boring::nid::Nid;
    use boring::pkey::PKey;
    use boring::ssl::{SslConnector, SslMethod, SslVerifyMode};
    use boring::x509::{X509, X509NameBuilder};
    use core::cell::RefCell;
    use core::time::Duration;
    use http::Request;
    use quack_counters::StatsRegistry;
    use quack_http3::TlsCredentials;
    use quack_log::{ConsoleSink, Level, LogClock, Logger};
    use quack_net::TcpBuffers;
    use quack_net::link::Link;
    use smoltcp::iface::SocketHandle;
    use smoltcp::socket::tcp::State;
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

    /// A raw smoltcp client socket on stack B, as a tokio stream. Pending reads and writes
    /// re-wake themselves; the test's driver task steps the link between polls.
    #[derive(Debug)]
    struct LinkClient {
        link: Rc<RefCell<Link>>,
        handle: SocketHandle,
    }

    impl AsyncRead for LinkClient {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let link = self.link.borrow();
            let data = link.client_recv(self.handle, buf.remaining());
            if !data.is_empty() {
                buf.put_slice(&data);
                return Poll::Ready(Ok(()));
            }
            match link.client_state(self.handle) {
                State::SynSent
                | State::SynReceived
                | State::Established
                | State::FinWait1
                | State::FinWait2 => {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                _ => Poll::Ready(Ok(())),
            }
        }
    }

    impl AsyncWrite for LinkClient {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let link = self.link.borrow();
            if link.client_state(self.handle) == State::SynSent {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let n = link.client_send(self.handle, buf);
            if n == 0 && !buf.is_empty() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(n))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.link.borrow().client_close(self.handle);
            Poll::Ready(Ok(()))
        }
    }

    fn connector(alpn: &[u8]) -> boring::ssl::ConnectConfiguration {
        let mut b = SslConnector::builder(SslMethod::tls()).unwrap();
        b.set_verify(SslVerifyMode::NONE);
        b.set_alpn_protos(alpn).unwrap();
        b.build().configure().unwrap()
    }

    fn client(link: &Rc<RefCell<Link>>, port: u16, local: u16) -> LinkClient {
        let handle = link.borrow().connect_from(port, local);
        LinkClient {
            link: Rc::clone(link),
            handle,
        }
    }

    #[tokio::test]
    async fn serves_http1_and_http2_over_two_stacks() {
        let link = Rc::new(RefCell::new(Link::new()));
        let reg = StatsRegistry::new();
        let buffers = TcpBuffers {
            rx: 16384,
            tx: 16384,
        };
        let cfg = TcpServerConfig {
            port: 443,
            max_connections: 8,
            backlog: 4,
            buffers,
            handshake_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
            max_concurrent_streams: 100,
            max_header_bytes: 16 * 1024,
            alt_svc: None,
        };
        let log = leak(Logger::new(leak(Null), leak(Zero), Level::Debug, 1000));
        let server = TcpServer::new(cfg, &creds(), &reg, log).unwrap();
        let drain = server.drain_handle();
        let listener = TcpListener::bind(&link.borrow().a, 443, 4, buffers).unwrap();
        let router = Router::new().route("/", get(|| async { "hello" }));

        LocalSet::new()
            .run_until(async {
                let driver = {
                    let link = Rc::clone(&link);
                    tokio::task::spawn_local(async move {
                        loop {
                            link.borrow_mut().run(10);
                            tokio::task::yield_now().await;
                        }
                    })
                };
                let run = tokio::task::spawn_local(server.run(listener, router));

                // HTTP/1.1
                let raw = client(&link, 443, 40000);
                let tls = tokio_boring::connect(connector(b"\x08http/1.1"), "localhost", raw)
                    .await
                    .unwrap();
                assert_eq!(tls.ssl().selected_alpn_protocol(), Some(&b"http/1.1"[..]));
                let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
                    .await
                    .unwrap();
                drop(tokio::task::spawn_local(conn));
                let req = Request::builder().uri("/").body(Body::empty()).unwrap();
                let resp = sender.send_request(req).await.unwrap();
                assert_eq!(resp.status(), 200);
                let body = axum::body::to_bytes(Body::new(resp.into_body()), 1 << 20)
                    .await
                    .unwrap();
                assert_eq!(&body[..], b"hello");

                // HTTP/2
                let raw = client(&link, 443, 40001);
                let tls = tokio_boring::connect(connector(b"\x02h2"), "localhost", raw)
                    .await
                    .unwrap();
                assert_eq!(tls.ssl().selected_alpn_protocol(), Some(&b"h2"[..]));
                let (mut sender, conn) =
                    hyper::client::conn::http2::handshake(LocalExec, TokioIo::new(tls))
                        .await
                        .unwrap();
                drop(tokio::task::spawn_local(conn));
                let req = Request::builder()
                    .uri("https://localhost/")
                    .body(Body::empty())
                    .unwrap();
                let resp = sender.send_request(req).await.unwrap();
                assert_eq!(resp.status(), 200);
                let body = axum::body::to_bytes(Body::new(resp.into_body()), 1 << 20)
                    .await
                    .unwrap();
                assert_eq!(&body[..], b"hello");

                assert_eq!(reg.get("http1_requests"), Some(1));
                assert_eq!(reg.get("http2_requests"), Some(1));
                assert_eq!(reg.get("tcp_accepted"), Some(2));

                drain.drain();
                assert_eq!(run.await.unwrap(), crate::RunError::Drained);
                assert_eq!(drain.open_connections(), 0);
                driver.abort();
            })
            .await;
    }
}
