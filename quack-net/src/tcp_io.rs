//! Async TCP listener and stream over a [`SharedStack`].
//!
//! A [`TcpListener`] keeps a pool of `backlog` smoltcp sockets in `Listen`. smoltcp turns a
//! listening socket into the connection it accepts, so `accept` hands out the socket and
//! opens a new one in its place. A [`TcpStream`] is closed when dropped; its socket stays in
//! the socket set until smoltcp reports `Closed` and the stack reaps it.
use alloc::vec;
use alloc::vec::Vec;
use core::future::poll_fn;
use core::net::SocketAddrV4;
use core::task::{Context, Poll};

use alloc::rc::Rc;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp;
use smoltcp::wire::IpAddress;

use crate::{BindError, Duration, NetDevice, NetStack, SharedStack};

/// A connection with no inbound packet for this long is aborted, so a peer that vanished is
/// dropped even without application traffic.
pub const TCP_DEAD_PEER_TIMEOUT: Duration = Duration::from_secs(60);

/// Buffer sizes for one TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpBuffers {
    /// Receive buffer bytes.
    pub rx: usize,
    /// Send buffer bytes.
    pub tx: usize,
}

/// Errors from TCP operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpError {
    /// The connection was reset, timed out, or aborted.
    Reset,
    /// The local side already closed its send half, or the socket is gone.
    Closed,
}

impl<D: NetDevice> NetStack<D> {
    pub(crate) fn tcp_mut(&mut self, handle: SocketHandle) -> Option<&mut tcp::Socket<'static>> {
        self.sockets
            .iter_mut()
            .find(|(h, _)| *h == handle)
            .and_then(|(_, s)| <tcp::Socket as smoltcp::socket::AnySocket>::downcast_mut(s))
    }

    fn tcp_listen(&mut self, port: u16, buffers: TcpBuffers) -> Result<SocketHandle, BindError> {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; buffers.rx]),
            tcp::SocketBuffer::new(vec![0; buffers.tx]),
        );
        socket.set_timeout(Some(TCP_DEAD_PEER_TIMEOUT));
        socket.listen(port).map_err(|_| BindError::Invalid)?;
        Ok(self.sockets.add(socket))
    }

    /// Hand a socket to the reaper. It is aborted if `abort`, otherwise closed with a FIN.
    fn tcp_orphan(&mut self, handle: SocketHandle, abort: bool) {
        self.drop_waiter(handle);
        let Some(socket) = self.tcp_mut(handle) else {
            return;
        };
        if abort {
            socket.abort();
        } else {
            socket.close();
        }
        self.orphans.push(handle);
    }
}

/// Listening endpoint with a pool of sockets in `Listen`.
pub struct TcpListener<D: NetDevice> {
    stack: SharedStack<D>,
    port: u16,
    pool: Vec<SocketHandle>,
    buffers: TcpBuffers,
}

impl<D: NetDevice> core::fmt::Debug for TcpListener<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TcpListener")
            .field("port", &self.port)
            .field("pool", &self.pool.len())
            .finish_non_exhaustive()
    }
}

impl<D: NetDevice> TcpListener<D> {
    /// Open `backlog` listening sockets on `port`.
    ///
    /// # Errors
    /// [`BindError::Invalid`] for port zero or a zero backlog, [`BindError::InUse`] if a
    /// socket already listens on the port.
    pub fn bind(
        stack: &SharedStack<D>,
        port: u16,
        backlog: usize,
        buffers: TcpBuffers,
    ) -> Result<Self, BindError> {
        if port == 0 || backlog == 0 {
            return Err(BindError::Invalid);
        }
        let mut st = stack.borrow_mut();
        let in_use = st.sockets.iter().any(|(_, s)| {
            matches!(s, smoltcp::socket::Socket::Tcp(t)
                if t.is_listening() && t.listen_endpoint().port == port)
        });
        if in_use {
            return Err(BindError::InUse);
        }
        let mut pool = Vec::with_capacity(backlog);
        for _ in 0..backlog {
            match st.tcp_listen(port, buffers) {
                Ok(h) => pool.push(h),
                Err(e) => {
                    for h in pool {
                        st.tcp_orphan(h, true);
                    }
                    return Err(e);
                }
            }
        }
        drop(st);
        Ok(Self {
            stack: Rc::clone(stack),
            port,
            pool,
            buffers,
        })
    }

    /// The port this listener is bound to.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wait for an established connection. The pool is refilled before this returns, and
    /// pool sockets that failed (reset during the handshake) are replaced.
    ///
    /// # Errors
    /// [`TcpError::Closed`] if a replacement socket cannot be opened.
    pub async fn accept(&mut self) -> Result<(TcpStream<D>, SocketAddrV4), TcpError> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }

    fn poll_accept(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(TcpStream<D>, SocketAddrV4), TcpError>> {
        let stack = Rc::clone(&self.stack);
        let mut st = stack.borrow_mut();
        let mut ready = None;
        for i in 0..self.pool.len() {
            let handle = self.pool[i];
            let Some(socket) = st.tcp_mut(handle) else {
                continue;
            };
            let state = socket.state();
            if matches!(state, tcp::State::Listen | tcp::State::SynReceived) {
                continue;
            }
            let peer = socket.remote_endpoint();
            let Ok(fresh) = st.tcp_listen(self.port, self.buffers) else {
                return Poll::Ready(Err(TcpError::Closed));
            };
            self.pool[i] = fresh;
            if state == tcp::State::Closed {
                // Failed before it was accepted; the reaper removes it after its reset.
                st.tcp_orphan(handle, true);
                continue;
            }
            ready = Some((handle, peer));
            break;
        }
        if let Some((handle, peer)) = ready {
            let peer = match peer.map(|p| p.addr) {
                Some(IpAddress::Ipv4(a)) => SocketAddrV4::new(a, peer.map_or(0, |p| p.port)),
                None => SocketAddrV4::new(core::net::Ipv4Addr::UNSPECIFIED, 0),
            };
            drop(st);
            let stream = TcpStream {
                stack,
                handle,
                peer,
            };
            return Poll::Ready(Ok((stream, peer)));
        }
        for &handle in &self.pool {
            st.waiter_for(handle).accept = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

impl<D: NetDevice> Drop for TcpListener<D> {
    /// Abort the pool, so new SYNs get a reset. Connections that completed but were never
    /// accepted are reset.
    fn drop(&mut self) {
        if let Ok(mut st) = self.stack.try_borrow_mut() {
            for &h in &self.pool {
                st.tcp_orphan(h, true);
            }
        }
    }
}

/// An established TCP connection. Dropping it closes the connection with a FIN.
pub struct TcpStream<D: NetDevice> {
    stack: SharedStack<D>,
    handle: SocketHandle,
    peer: SocketAddrV4,
}

impl<D: NetDevice> core::fmt::Debug for TcpStream<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TcpStream")
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

impl<D: NetDevice> TcpStream<D> {
    /// The remote address.
    #[must_use]
    pub fn peer(&self) -> SocketAddrV4 {
        self.peer
    }

    /// Read into `buf`. `Ok(0)` means the peer closed its send half.
    ///
    /// # Errors
    /// [`TcpError::Reset`] if the connection was reset or timed out.
    pub fn poll_read(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<Result<usize, TcpError>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut st = self.stack.borrow_mut();
        let Some(socket) = st.tcp_mut(self.handle) else {
            return Poll::Ready(Err(TcpError::Closed));
        };
        match socket.recv_slice(buf) {
            Ok(0) => {
                st.waiter_for(self.handle).rx = Some(cx.waker().clone());
                Poll::Pending
            }
            Ok(n) => Poll::Ready(Ok(n)),
            Err(tcp::RecvError::Finished) => Poll::Ready(Ok(0)),
            Err(tcp::RecvError::InvalidState) => Poll::Ready(Err(TcpError::Reset)),
        }
    }

    /// Queue bytes for sending and return how many were taken. Waits while the send buffer
    /// is full.
    ///
    /// # Errors
    /// [`TcpError::Reset`] if the connection was reset, [`TcpError::Closed`] if the local
    /// send half is already closed.
    pub fn poll_write(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize, TcpError>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut st = self.stack.borrow_mut();
        let Some(socket) = st.tcp_mut(self.handle) else {
            return Poll::Ready(Err(TcpError::Closed));
        };
        match socket.send_slice(buf) {
            Ok(0) => {
                st.waiter_for(self.handle).tx = Some(cx.waker().clone());
                Poll::Pending
            }
            Ok(n) => Poll::Ready(Ok(n)),
            Err(tcp::SendError::InvalidState) => {
                Poll::Ready(Err(if socket.state() == tcp::State::Closed {
                    TcpError::Reset
                } else {
                    TcpError::Closed
                }))
            }
        }
    }

    /// Send a FIN after the queued data and wait until the send queue has drained.
    ///
    /// # Errors
    /// [`TcpError::Reset`] if the connection ended before the queue drained.
    pub fn poll_close(&self, cx: &mut Context<'_>) -> Poll<Result<(), TcpError>> {
        let mut st = self.stack.borrow_mut();
        let Some(socket) = st.tcp_mut(self.handle) else {
            return Poll::Ready(Err(TcpError::Closed));
        };
        socket.close();
        if socket.send_queue() == 0 {
            return Poll::Ready(Ok(()));
        }
        if socket.state() == tcp::State::Closed {
            return Poll::Ready(Err(TcpError::Reset));
        }
        st.waiter_for(self.handle).tx = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Reset the connection. The RST leaves on the next [`NetStack::poll`].
    pub fn abort(&self) {
        if let Ok(mut st) = self.stack.try_borrow_mut()
            && let Some(socket) = st.tcp_mut(self.handle)
        {
            socket.abort();
        }
    }
}

impl<D: NetDevice> Drop for TcpStream<D> {
    fn drop(&mut self) {
        if let Ok(mut st) = self.stack.try_borrow_mut() {
            st.tcp_orphan(self.handle, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::Link;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::Waker;
    use std::sync::Arc;
    use std::task::Wake;

    const BUFFERS: TcpBuffers = TcpBuffers { rx: 4096, tx: 4096 };

    #[derive(Default)]
    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn accept_transfer_close_and_reap() {
        let mut link = Link::new();
        let mut listener = TcpListener::bind(&link.a, 443, 2, BUFFERS).unwrap();
        assert_eq!(Link::tcp_sockets(&link.a), 2);
        let count = Arc::new(Count::default());
        let waker = Waker::from(Arc::clone(&count));
        let mut cx = Context::from_waker(&waker);
        assert!(listener.poll_accept(&mut cx).is_pending());

        let client = link.connect(443);
        link.run(10);
        assert!(count.0.load(Ordering::SeqCst) > 0, "acceptor woken");
        let Poll::Ready(Ok((stream, peer))) = listener.poll_accept(&mut cx) else {
            panic!("no connection");
        };
        assert_eq!(peer, SocketAddrV4::new([10, 0, 0, 2].into(), 40000));
        assert_eq!(stream.peer(), peer);
        // The pool was refilled.
        assert_eq!(Link::tcp_sockets(&link.a), 3);

        // Reader waits, then is woken by data.
        let mut buf = [0u8; 16];
        count.0.store(0, Ordering::SeqCst);
        assert!(stream.poll_read(&mut cx, &mut buf).is_pending());
        assert_eq!(link.client_send(client, b"hello"), 5);
        link.run(10);
        assert!(count.0.load(Ordering::SeqCst) > 0, "reader woken");
        assert_eq!(stream.poll_read(&mut cx, &mut buf), Poll::Ready(Ok(5)));
        assert_eq!(&buf[..5], b"hello");

        // Write and close; the client sees the bytes and then the FIN.
        assert_eq!(stream.poll_write(&mut cx, b"world!"), Poll::Ready(Ok(6)));
        assert_eq!(stream.poll_close(&mut cx), Poll::Pending);
        link.run(200);
        assert_eq!(stream.poll_close(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(link.client_recv_queue(client), 6);
        // Peer closes too; after the stream drops, the socket is reaped.
        link.client_close(client);
        link.run(10);
        assert_eq!(stream.poll_read(&mut cx, &mut buf), Poll::Ready(Ok(0)));
        drop(stream);
        link.run(10);
        link.run(30_000);
        assert_eq!(Link::tcp_sockets(&link.a), 2, "only the pool remains");
        drop(listener);
        link.run(10);
        assert_eq!(Link::tcp_sockets(&link.a), 0);
    }

    #[test]
    fn dropped_listener_resets_new_syns_and_abort_resets_peer() {
        let mut link = Link::new();
        let mut listener = TcpListener::bind(&link.a, 443, 1, BUFFERS).unwrap();
        assert_eq!(
            TcpListener::bind(&link.a, 443, 1, BUFFERS).unwrap_err(),
            BindError::InUse
        );
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let client = link.connect(443);
        link.run(10);
        let Poll::Ready(Ok((stream, _))) = listener.poll_accept(&mut cx) else {
            panic!("no connection");
        };
        stream.abort();
        link.run(10);
        assert_eq!(
            link.client_state(client),
            tcp::State::Closed
        );
        let mut buf = [0u8; 4];
        assert_eq!(
            stream.poll_read(&mut cx, &mut buf),
            Poll::Ready(Err(TcpError::Reset))
        );
        drop(listener);
        let again = link.connect(443);
        link.run(10);
        assert_eq!(
            link.client_state(again),
            tcp::State::Closed
        );
    }

    #[test]
    fn streams_carry_the_dead_peer_timeout() {
        let link = Link::new();
        let listener = TcpListener::bind(&link.a, 443, 1, BUFFERS).unwrap();
        let h = listener.pool[0];
        let timeout = link.a.borrow_mut().tcp_mut(h).unwrap().timeout();
        assert_eq!(timeout, Some(TCP_DEAD_PEER_TIMEOUT));
    }
}
