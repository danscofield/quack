//! The accept loop and the per-core connection limit (requirements 5.1, 5.3, 8.4).
use crate::conn::{ConnContext, serve_connection};
use crate::{
    AcceptError, AcceptorError, Listener, TcpDrainHandle, TcpServerConfig, TcpStats, build_acceptor,
};
use alloc::rc::Rc;
use axum::Router;
use core::time::Duration;
use quack_counters::StatsRegistry;
use quack_http3::TlsCredentials;
use quack_log::{Level, Logger};
use tokio::task::LocalSet;
/// Why [`TcpServer::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunError {
    /// The server was drained: the listener was dropped and every connection has ended.
    Drained,
    /// The listener reported that it is closed.
    ListenerClosed,
}
/// The TCP server of one core.
#[derive(Debug)]
pub struct TcpServer {
    ctx: Rc<ConnContext>,
}
impl TcpServer {
    /// Build the server: parse the credentials into a TLS acceptor and register counters.
    ///
    /// # Errors
    ///
    /// Fails when the credentials cannot be turned into a TLS acceptor.
    pub fn new(
        cfg: TcpServerConfig,
        creds: &TlsCredentials,
        stats: &StatsRegistry,
        log: &'static Logger,
    ) -> Result<Self, AcceptorError> {
        let ctx = ConnContext {
            acceptor: build_acceptor(creds)?,
            cfg,
            stats: TcpStats::register(stats),
            log,
            drain: TcpDrainHandle::default(),
        };
        Ok(Self { ctx: Rc::new(ctx) })
    }
    /// A handle that drains the server and reports its open connection count.
    #[must_use]
    pub fn drain_handle(&self) -> TcpDrainHandle {
        self.ctx.drain.clone()
    }
    /// Accept and serve connections until drained.
    ///
    /// Creates the `LocalSet` that runs the connection tasks. On drain the listener is
    /// dropped (so new SYNs are reset), connections shut down gracefully, and this
    /// returns once the last one has ended.
    pub async fn run<L: Listener>(self, mut listener: L, router: Router) -> RunError {
        let local = LocalSet::new();
        let ctx = self.ctx;
        local
            .run_until(async move {
                let result = loop {
                    tokio::select! {
                        () = ctx.drain.drained() => break RunError::Drained,
                        r = listener.accept() => match r {
                            Ok((stream, peer)) => {
                                if ctx.drain.open_connections() >= ctx.cfg.max_connections {
                                    ctx.stats.refused.inc();
                                    ctx.log.log(Level::Warn, "tcp", format_args!("refused peer={peer}: connection limit"));
                                    listener.refuse(stream);
                                    continue;
                                }
                                ctx.stats.accepted.inc();
                                ctx.drain.connection_opened();
                                let ctx = Rc::clone(&ctx);
                                let router = router.clone();
                                drop(tokio::task::spawn_local(async move {
                                    serve_connection(&ctx, stream, peer, router).await;
                                }));
                            }
                            Err(AcceptError::Failed) => {}
                            Err(AcceptError::Closed) => break RunError::ListenerClosed,
                        },
                    }
                };
                drop(listener);
                while ctx.drain.open_connections() > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result
            })
            .await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use boring::asn1::Asn1Time;
    use boring::ec::{EcGroup, EcKey};
    use boring::nid::Nid;
    use boring::pkey::PKey;
    use boring::x509::{X509, X509NameBuilder};
    use core::cell::Cell;
    use core::net::{Ipv4Addr, SocketAddrV4};
    use quack_log::{ConsoleSink, LogClock};
    use quack_net::TcpBuffers;
    use tokio::io::DuplexStream;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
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
    #[tokio::test(start_paused = true)]
    async fn limit_refuses_and_drain_stops() {
        let reg = StatsRegistry::new();
        let cfg = TcpServerConfig {
            port: 443,
            max_connections: 1,
            backlog: 1,
            buffers: TcpBuffers { rx: 4096, tx: 4096 },
            handshake_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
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
        let local = LocalSet::new();
        local
            .run_until(async move {
                let run = tokio::task::spawn_local(server.run(listener, Router::new()));
                let (c1, s1) = tokio::io::duplex(1024);
                let (c2, s2) = tokio::io::duplex(1024);
                tx.send(s1).unwrap();
                tx.send(s2).unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(drain.open_connections(), 1);
                assert_eq!(refused.get(), 1);
                let snap = reg.snapshot();
                let get = |n: &str| snap.iter().find(|(k, _)| k == n).unwrap().1;
                assert_eq!(get("tcp_accepted"), 1);
                assert_eq!(get("tcp_refused"), 1);
                drain.drain();
                drop((c1, c2));
                assert_eq!(run.await.unwrap(), RunError::Drained);
                assert_eq!(drain.open_connections(), 0);
            })
            .await;
    }
}
