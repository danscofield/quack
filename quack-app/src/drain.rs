//! The per-core list of servers the poller drains and counts connections for.
use alloc::boxed::Box;
use alloc::vec::Vec;
use quack_http3::DrainHandle;
use quack_https::TcpDrainHandle;
/// A server's drain flag and open connection count.
pub trait Drainable {
    /// Stop accepting new connections.
    fn drain(&self);
    /// Connections currently open.
    fn open_connections(&self) -> usize;
    /// Whether this is a TCP server (for the heartbeat's TCP count).
    fn is_tcp(&self) -> bool {
        false
    }
}
impl Drainable for DrainHandle {
    fn drain(&self) {
        DrainHandle::drain(self);
    }
    fn open_connections(&self) -> usize {
        DrainHandle::open_connections(self)
    }
}
impl Drainable for TcpDrainHandle {
    fn drain(&self) {
        TcpDrainHandle::drain(self);
    }
    fn open_connections(&self) -> usize {
        TcpDrainHandle::open_connections(self)
    }
    fn is_tcp(&self) -> bool {
        true
    }
}
/// The drainable servers of one core.
#[derive(Default)]
pub struct DrainList(Vec<Box<dyn Drainable>>);
impl core::fmt::Debug for DrainList {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DrainList").field("servers", &self.0.len()).finish()
    }
}
impl DrainList {
    /// Adds a server.
    pub fn push(&mut self, d: impl Drainable + 'static) {
        self.0.push(Box::new(d));
    }
    /// Whether no server is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Drains every server.
    pub fn drain_all(&self) {
        for d in &self.0 {
            d.drain();
        }
    }
    /// Open connections of the TCP servers only.
    #[must_use]
    pub fn open_tcp(&self) -> usize {
        self.0.iter().filter(|d| d.is_tcp()).map(|d| d.open_connections()).sum()
    }
    /// Open connections summed over all servers.
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.0.iter().map(|d| d.open_connections()).sum()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use alloc::rc::Rc;
    struct Fake(Rc<Cell<bool>>, usize);
    impl Drainable for Fake {
        fn drain(&self) {
            self.0.set(true);
        }
        fn open_connections(&self) -> usize {
            self.1
        }
    }
    #[test]
    fn sums_quic_and_tcp_connections_and_drains_both() {
        let quic = DrainHandle::default();
        let tcp = TcpDrainHandle::default();
        let mut list = DrainList::default();
        list.push(quic.clone());
        list.push(tcp.clone());
        assert_eq!((list.open_connections(), list.open_tcp()), (0, 0));
        list.drain_all();
        assert!(quic.is_draining() && tcp.is_draining());
    }
    #[test]
    fn open_connections_are_summed() {
        let flag = Rc::new(Cell::new(false));
        let mut list = DrainList::default();
        list.push(Fake(flag.clone(), 2));
        list.push(Fake(flag.clone(), 3));
        assert_eq!(list.open_connections(), 5);
        list.drain_all();
        assert!(flag.get());
    }
}
