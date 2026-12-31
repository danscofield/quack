//! Property 2: TCP buffers stay bounded.
//!
//! Feature: tcp-alt-svc, Property 2
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use proptest::prelude::*;
use smoltcp::socket::{Socket, tcp};
use crate::link::Link;
use crate::{TcpBuffers, TcpListener};
const PORT: u16 = 443;

#[derive(Debug, Clone)]
enum Op {
    /// The server stream writes this many bytes.
    ServerWrite(usize),
    /// The server stream reads up to this many bytes.
    ServerRead(usize),
    /// The client sends this many bytes.
    ClientSend(usize),
    /// The client reads up to this many bytes.
    ClientRecv(usize),
    /// Let virtual time pass.
    Run(i64),
}

fn op(max: usize) -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..=max).prop_map(Op::ServerWrite),
        (0..=max).prop_map(Op::ServerRead),
        (0..=max).prop_map(Op::ClientSend),
        (0..=max).prop_map(Op::ClientRecv),
        (10i64..=200).prop_map(Op::Run),
    ]
}

fn scenario() -> impl Strategy<Value = (usize, usize, Vec<Op>)> {
    (512usize..=4096, 512usize..=4096).prop_flat_map(|(rx, tx)| {
        (
            Just(rx),
            Just(tx),
            proptest::collection::vec(op(3 * rx.max(tx)), 1..=60),
        )
    })
}

/// Check every TCP socket on stack A against the configured sizes.
fn check_bounds(link: &Link, rx: usize, tx: usize) -> Result<(), TestCaseError> {
    let st = link.a.borrow();
    for (_, s) in st.sockets.iter() {
        if let Socket::Tcp(s) = s {
            prop_assert_eq!(s.recv_capacity(), rx);
            prop_assert_eq!(s.send_capacity(), tx);
            prop_assert!(s.recv_queue() <= rx, "recv queue {} > {rx}", s.recv_queue());
            prop_assert!(s.send_queue() <= tx, "send queue {} > {tx}", s.send_queue());
        }
    }
    Ok(())
}

/// Bytes queued for sending on the connection's socket (the only non-listening one).
fn server_send_queue(link: &Link) -> usize {
    link.a
        .borrow()
        .sockets
        .iter()
        .find_map(|(_, s)| match s {
            Socket::Tcp(s) if s.state() != tcp::State::Listen => Some(s.send_queue()),
            _ => None,
        })
        .unwrap_or(0)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    /// *For any* buffer sizes and interleaving of writes and reads, `poll_write` never takes
    /// more than the free send space and no socket queue exceeds its configured size.
    ///
    /// Feature: tcp-alt-svc, Property 2
    ///
    /// **Validates: Requirements 1.5**
    #[test]
    fn buffers_never_exceed_configured_sizes((rx, tx, ops) in scenario()) {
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
        check_bounds(&link, rx, tx)?;

        for op in ops {
            match op {
                Op::ServerWrite(n) => {
                    let free = tx - server_send_queue(&link);
                    match stream.poll_write(&mut cx, &vec![0xAB; n]) {
                        Poll::Ready(Ok(taken)) => {
                            prop_assert!(taken <= n);
                            prop_assert!(taken <= free, "took {taken} with {free} free");
                        }
                        Poll::Ready(Err(e)) => {
                            return Err(TestCaseError::fail(alloc::format!("write error {e:?}")));
                        }
                        Poll::Pending => prop_assert_eq!(free, 0),
                    }
                }
                Op::ServerRead(n) => {
                    let mut buf = vec![0u8; n];
                    if let Poll::Ready(Ok(got)) = stream.poll_read(&mut cx, &mut buf) {
                        prop_assert!(got <= n);
                    }
                }
                Op::ClientSend(n) => {
                    let _ = link.client_send(client, &vec![0xCD; n]);
                }
                Op::ClientRecv(n) => {
                    let _ = link.client_recv(client, n);
                }
                Op::Run(ms) => link.run(ms),
            }
            check_bounds(&link, rx, tx)?;
        }
        link.run(100);
        check_bounds(&link, rx, tx)?;
    }
}
