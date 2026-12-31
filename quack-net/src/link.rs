//! Two [`NetStack`]s joined by a virtual wire, for end to end TCP tests on the host.
//!
//! Stack A is `10.0.0.1` and stack B is `10.0.0.2`, each over a [`MemDevice`] with a 1500
//! byte MTU. [`Link::step`] polls both stacks and moves the frames each one sends to the
//! other until the wire is quiet. Time is virtual and only moves when the test says so.
use alloc::rc::Rc;
use alloc::vec;
use core::cell::RefCell;

use smoltcp::iface::SocketHandle;
use smoltcp::socket::{Socket, tcp};
use smoltcp::wire::{IpAddress, IpEndpoint, Ipv4Address, Ipv4Cidr};

use crate::mem::MemDevice;
use crate::{Instant, NetStack, SharedStack};

/// Address of stack A.
pub const ADDR_A: [u8; 4] = [10, 0, 0, 1];
/// Address of stack B.
pub const ADDR_B: [u8; 4] = [10, 0, 0, 2];
/// Local port that [`Link::connect`] uses on stack B.
pub const CLIENT_PORT: u16 = 40000;
/// Step size of the virtual clock, in milliseconds.
const TICK_MS: i64 = 10;
/// Most exchange rounds per [`Link::step`]; bounds a chatty or looping pair.
const MAX_ROUNDS: usize = 50;
/// Buffer size of the raw client sockets opened by [`Link::connect`].
const CLIENT_BUFFER: usize = 4096;

/// Two stacks wired back to back.
pub struct Link {
    /// Stack A, at [`ADDR_A`]. Servers usually run here.
    pub a: SharedStack<MemDevice>,
    /// Stack B, at [`ADDR_B`]. Clients usually run here.
    pub b: SharedStack<MemDevice>,
    now: i64,
}

impl core::fmt::Debug for Link {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Link")
            .field("now_ms", &self.now)
            .finish_non_exhaustive()
    }
}

impl Default for Link {
    fn default() -> Self {
        Self::new()
    }
}

impl Link {
    /// Two stacks with static addresses and different seeds, at time zero.
    #[must_use]
    pub fn new() -> Self {
        let mk = |last: u8| {
            let mut s = NetStack::new(
                MemDevice::new([2, 0, 0, 0, 0, last], 1500),
                Instant::from_millis(0),
                u64::from(last),
            );
            s.set_static_ipv4(Ipv4Cidr::new(Ipv4Address::new(10, 0, 0, last), 24), None);
            Rc::new(RefCell::new(s))
        };
        Self {
            a: mk(1),
            b: mk(2),
            now: 0,
        }
    }

    /// The virtual time in milliseconds.
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        self.now
    }

    /// Advance virtual time by about `advance_ms` in 10 ms steps (at least one), settling the
    /// wire after each.
    pub fn run(&mut self, advance_ms: i64) {
        for _ in 0..(advance_ms / TICK_MS).max(1) {
            self.now += TICK_MS;
            self.step();
        }
    }

    /// Poll both stacks at the current time and ferry frames until the wire is quiet.
    pub fn step(&mut self) {
        let now = Instant::from_millis(self.now);
        for _ in 0..MAX_ROUNDS {
            self.a.borrow_mut().poll(now);
            self.b.borrow_mut().poll(now);
            let from_a = self.a.borrow_mut().device_mut().take_tx();
            let from_b = self.b.borrow_mut().device_mut().take_tx();
            if from_a.is_empty() && from_b.is_empty() {
                return;
            }
            for f in from_a {
                self.b.borrow_mut().device_mut().inject(f);
            }
            for f in from_b {
                self.a.borrow_mut().device_mut().inject(f);
            }
        }
    }

    /// Open a raw client connection from stack B to stack A's `port`.
    ///
    /// # Panics
    /// If smoltcp rejects the connect call, which a fresh socket on a configured stack
    /// does not.
    #[must_use]
    pub fn connect(&self, port: u16) -> SocketHandle {
        self.connect_from(port, CLIENT_PORT)
    }

    /// Like [`Link::connect`], from local port `local_port`, so several clients can coexist.
    ///
    /// # Panics
    /// If smoltcp rejects the connect call, which a fresh socket on a configured stack
    /// does not.
    #[must_use]
    pub fn connect_from(&self, port: u16, local_port: u16) -> SocketHandle {
        let mut st = self.b.borrow_mut();
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; CLIENT_BUFFER]),
            tcp::SocketBuffer::new(vec![0; CLIENT_BUFFER]),
        );
        let remote = IpEndpoint::new(IpAddress::v4(10, 0, 0, 1), port);
        socket
            .connect(st.iface.context(), remote, local_port)
            .expect("connect on a fresh socket");
        st.sockets.add(socket)
    }

    /// Run `f` on the raw client socket `h` of stack B.
    fn with_client<R>(&self, h: SocketHandle, f: impl FnOnce(&mut tcp::Socket<'static>) -> R) -> R {
        let mut st = self.b.borrow_mut();
        f(st.tcp_mut(h).expect("client socket exists"))
    }

    /// State of the raw client socket `h`.
    #[must_use]
    pub fn client_state(&self, h: SocketHandle) -> tcp::State {
        self.with_client(h, |s| s.state())
    }

    /// Bytes received and not yet read on the raw client socket `h`.
    #[must_use]
    pub fn client_recv_queue(&self, h: SocketHandle) -> usize {
        self.with_client(h, |s| s.recv_queue())
    }

    /// Read what the raw client socket `h` has received, up to `max` bytes.
    #[must_use]
    pub fn client_recv(&self, h: SocketHandle, max: usize) -> alloc::vec::Vec<u8> {
        self.with_client(h, |s| {
            let mut out = vec![0; max];
            let n = s.recv_slice(&mut out).unwrap_or(0);
            out.truncate(n);
            out
        })
    }

    /// Queue `data` on the raw client socket `h` and return how many bytes fit.
    #[must_use]
    pub fn client_send(&self, h: SocketHandle, data: &[u8]) -> usize {
        self.with_client(h, |s| s.send_slice(data).unwrap_or(0))
    }

    /// Start a graceful close on the raw client socket `h`.
    pub fn client_close(&self, h: SocketHandle) {
        self.with_client(h, tcp::Socket::close);
    }

    /// Number of TCP sockets in `stack` that are in `Listen`.
    #[must_use]
    pub fn tcp_listening(stack: &SharedStack<MemDevice>) -> usize {
        stack
            .borrow()
            .sockets
            .iter()
            .filter(|(_, s)| matches!(s, Socket::Tcp(t) if t.is_listening()))
            .count()
    }

    /// Number of TCP sockets currently in `stack`, including pool and orphaned ones.
    #[must_use]
    pub fn tcp_sockets(stack: &SharedStack<MemDevice>) -> usize {
        stack
            .borrow()
            .sockets
            .iter()
            .filter(|(_, s)| matches!(s, Socket::Tcp(_)))
            .count()
    }
}
