//! Property 4: Backlog.
//!
//! Feature: tcp-alt-svc, Property 4
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use proptest::prelude::*;
use smoltcp::socket::tcp;
use crate::link::Link;
use crate::{TcpBuffers, TcpListener};

const PORT: u16 = 443;
const BUFFERS: TcpBuffers = TcpBuffers { rx: 1024, tx: 1024 };

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]

    /// *For any* backlog B and K clients that send a SYN before `accept`, min(K, B)
    /// handshakes complete and the rest are reset. After accepting them, the pool again
    /// holds B listening sockets.
    ///
    /// Feature: tcp-alt-svc, Property 4
    ///
    /// **Validates: Requirements 1.3**
    #[test]
    fn backlog_admits_min_k_b_and_refills(backlog in 1usize..=8, clients in 0usize..=12) {
        let mut link = Link::new();
        let mut listener = TcpListener::bind(&link.a, PORT, backlog, BUFFERS).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let handles: alloc::vec::Vec<_> = (0..clients)
            .map(|i| link.connect_from(PORT, 40000 + u16::try_from(i).unwrap()))
            .collect();
        link.run(50);
        let established = handles
            .iter()
            .filter(|&&h| link.client_state(h) == tcp::State::Established)
            .count();
        let reset = handles
            .iter()
            .filter(|&&h| link.client_state(h) == tcp::State::Closed)
            .count();
        let admitted = clients.min(backlog);
        prop_assert_eq!(established, admitted);
        prop_assert_eq!(reset, clients - admitted);
        let mut streams = alloc::vec::Vec::new();
        for _ in 0..admitted {
            let polled = {
                let mut fut = pin!(listener.accept());
                fut.as_mut().poll(&mut cx)
            };
            let Poll::Ready(Ok((stream, _))) = polled else {
                return Err(TestCaseError::fail("completed connection was not accepted"));
            };
            streams.push(stream);
        }
        let more = {
            let mut fut = pin!(listener.accept());
            fut.as_mut().poll(&mut cx)
        };
        prop_assert!(more.is_pending());
        prop_assert_eq!(Link::tcp_listening(&link.a), backlog);
    }
}
