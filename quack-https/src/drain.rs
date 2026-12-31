use alloc::rc::Rc;
use core::cell::Cell;

use tokio::sync::Notify;

/// Controls draining of the TCP server and reports its open connection count.
#[derive(Debug, Clone, Default)]
pub struct TcpDrainHandle {
    draining: Rc<Cell<bool>>,
    open: Rc<Cell<usize>>,
    notify: Rc<Notify>,
}

impl TcpDrainHandle {
    /// Stop accepting and ask every connection to shut down gracefully.
    pub fn drain(&self) {
        self.draining.set(true);
        self.notify.notify_waiters();
    }

    /// Whether [`drain`](Self::drain) has been called.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.get()
    }

    /// Number of connections currently open.
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.open.get()
    }

    /// Resolves once draining has begun.
    pub async fn drained(&self) {
        loop {
            let notified = self.notify.notified();
            if self.draining.get() {
                return;
            }
            notified.await;
        }
    }

    pub fn connection_opened(&self) {
        self.open.set(self.open.get() + 1);
    }

    pub fn connection_closed(&self) {
        self.open.set(self.open.get().saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_drain_flag() {
        let h = TcpDrainHandle::default();
        assert!(!h.is_draining());
        h.connection_opened();
        h.connection_opened();
        h.connection_closed();
        assert_eq!(h.open_connections(), 1);
        h.drain();
        assert!(h.is_draining());
    }

    #[tokio::test]
    async fn drained_resolves_after_drain() {
        let h = TcpDrainHandle::default();
        let h2 = h.clone();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let t = tokio::task::spawn_local(async move { h2.drained().await });
                tokio::task::yield_now().await;
                h.drain();
                t.await.unwrap();
            })
            .await;
    }
}
