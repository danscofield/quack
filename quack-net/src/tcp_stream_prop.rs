//! Property 1: TCP byte stream integrity.
//!
//! Feature: tcp-alt-svc, Property 1
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use proptest::prelude::*;
use smoltcp::socket::tcp;
use crate::link::Link;
use crate::{TcpBuffers, TcpListener};
const PORT: u16 = 443;
/// Upper bound on exchange rounds, so a stalled transfer fails instead of hanging.
const MAX_ROUNDS: usize = 20_000;
/// Chunk sizes of 0 to 3 times the server's receive buffer, with distinct byte patterns.
fn scenario() -> impl Strategy<Value = (usize, usize, Vec<Vec<u8>>)> {
    (512usize..=4096, 512usize..=4096).prop_flat_map(|(rx, tx)| {
        let chunk = proptest::collection::vec(any::<u8>(), 0..=3 * rx);
        (
            Just(rx),
            Just(tx),
            proptest::collection::vec(chunk, 0..=4),
        )
    })
}
proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    /// *For any* sequence of writes followed by a close, the server reads exactly the
    /// concatenation and then EOF, and the server stack drops the connection's socket.
    ///
    /// Feature: tcp-alt-svc, Property 1
    ///
    /// **Validates: Requirements 1.1, 1.2, 1.8**
    #[test]
    fn byte_stream_arrives_intact_and_socket_is_released(
        (rx, tx, chunks) in scenario(),
    ) {
        let mut link = Link::new();
        let mut listener =
            TcpListener::bind(&link.a, PORT, 1, TcpBuffers { rx, tx }).unwrap();
        let mut cx = Context::from_waker(Waker::noop());

        let client = link.connect(PORT);
        link.run(20);
        let accepted = {
            let mut fut = pin!(listener.accept());
            fut.as_mut().poll(&mut cx)
        };
        let Poll::Ready(Ok((stream, _peer))) = accepted else {
            return Err(TestCaseError::fail("connection was not accepted"));
        };

        let expected: Vec<u8> = chunks.concat();
        let mut sent = 0;
        let mut closed = false;
        let mut got = Vec::new();
        let mut eof = false;
        let mut buf = [0u8; 1500];
        for _ in 0..MAX_ROUNDS {
            if sent < expected.len() {
                sent += link.client_send(client, &expected[sent..]);
            } else if !closed {
                link.client_close(client);
                closed = true;
            }
            link.run(10);
            loop {
                match stream.poll_read(&mut cx, &mut buf) {
                    Poll::Ready(Ok(0)) => {
                        eof = true;
                        break;
                    }
                    Poll::Ready(Ok(n)) => got.extend_from_slice(&buf[..n]),
                    Poll::Ready(Err(e)) => {
                        return Err(TestCaseError::fail(alloc::format!("read error {e:?}")));
                    }
                    Poll::Pending => break,
                }
            }
            if eof {
                break;
            }
        }
        prop_assert!(eof, "no EOF after {} of {} bytes", got.len(), expected.len());
        prop_assert_eq!(got, expected);

        // Both sides close; once past TimeWait only the listener's pool socket remains.
        drop(stream);
        link.run(100);
        link.run(30_000);
        prop_assert_eq!(Link::tcp_sockets(&link.a), 1);
        prop_assert_eq!(link.client_state(client), tcp::State::Closed);
    }
}
