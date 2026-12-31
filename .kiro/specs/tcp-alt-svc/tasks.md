# Implementation Plan

## Overview

Add TCP to the per-core network stack, a TLS-over-TCP server for HTTP/1.1 and HTTP/2 in a new `quack-https` crate, and an `Alt-Svc` header that advertises HTTP/3. Configuration lands first, then the `quack-net` TCP layer with host tests, then the server with host tests over in-memory streams, then app wiring, then the QEMU and hardware checks and the docs.

## Tasks

- [x] 1. TCP configuration
  - [x] 1.1 Add `TcpConfig` to `quack-config`
    - Parse the optional `[tcp]` table with the fields, defaults, and ranges in the design; `port` defaults to `server.port`, `idle_timeout_secs` to `server.idle_timeout_secs`
    - Add `pub tcp: TcpConfig` to `BuildConfig`; name invalid fields as `tcp.<field>`
    - _Requirements: 6.1, 6.2, 6.3_
  - [x] 1.2 Write property test for TCP configuration
    - **Property 8: TCP configuration**
    - **Validates: Requirements 6.1, 6.3**
  - [x] 1.3 Emit the TCP constants from `quack-app/build.rs`
    - `TCP_ENABLED`, `TCP_PORT`, `TCP_MAX_CONNECTIONS`, `TCP_BACKLOG`, `TCP_RX_BUFFER_BYTES`, `TCP_TX_BUFFER_BYTES`, `TCP_HANDSHAKE_TIMEOUT_SECS`, `TCP_IDLE_TIMEOUT_SECS`, `ALT_SVC`, `ALT_SVC_MAX_AGE_SECS`, with the same defaults when no `quack.toml` exists
    - _Requirements: 6.1, 6.2_

- [x] 2. TCP in `quack-net`
  - [x] 2.1 Seed the stack
    - Enable the smoltcp `socket-tcp` feature
    - Add a `random_seed: u64` parameter to `NetStack::new` and pass it to `smoltcp::iface::Config`; update callers and test helpers
    - Example test: two stacks with different seeds answer the same SYN with different initial sequence numbers
    - _Requirements: 1.10_
  - [x] 2.2 Add `TcpListener` and `TcpStream`
    - `TcpBuffers`, `TcpError`; `TcpListener::bind` opens `backlog` listening sockets; `accept` returns an established socket and refills the pool, and replaces pool sockets that failed
    - `TcpStream::{peer, poll_read, poll_write, poll_close, abort}`; `Drop` closes; dropping the listener aborts its pool
    - Extend the `Waiter` table to TCP streams and listeners (wake rules in the design); add the reap step for orphaned sockets in `Closed`
    - Set `set_timeout(TCP_DEAD_PEER_TIMEOUT)` (60 s) on every stream
    - _Requirements: 1.1, 1.2, 1.3, 1.5, 1.8_
  - [x] 2.3 Verify TCP checksums and count drops
    - Check TCP checksums in `classify_ipv4`; count failures in the new `NetCounters::rx_dropped_tcp`
    - _Requirements: 1.6_
  - [x] 2.4 Add a two-stack test link
    - A test helper that moves frames between two `MemDevice`s while polling both stacks, so TCP can be tested end to end on the host
    - _Requirements: 9.1_
  - [x] 2.5 Write property test for TCP byte stream integrity
    - **Property 1: TCP byte stream integrity**
    - **Validates: Requirements 1.1, 1.2, 1.8**
  - [x] 2.6 Write property test for bounded buffers
    - **Property 2: Buffers stay bounded**
    - **Validates: Requirements 1.5**
  - [x] 2.7 Extend the frame accounting property test
    - **Property 3: Frame accounting includes TCP**
    - **Validates: Requirements 1.6**
  - [x] 2.8 Write property test for the backlog
    - **Property 4: Backlog**
    - **Validates: Requirements 1.3**
  - [x] 2.9 Example tests for the stack
    - SYN to a port without a listener gets a reset
    - The SYN-ACK MSS equals the MTU minus 40
    - A TCP connection completes when the peer's ARP reply reaches the other stack only through `inject_arp`
    - _Requirements: 1.4, 1.7, 1.9_

- [x] 3. Checkpoint: `quack-net` host tests
  - Run `cargo test -p quack-net -p quack-config -p quack-app` and `cargo clippy` for them, and make sure all pass. Ask the user if questions arise.

- [x] 4. The TCP_Server in `quack-https`
  - [x] 4.1 Create the crate
    - Add `quack-https` to the workspace (host-testable, in `default-members`) with the dependencies in the design; no `tokio` `net` feature
    - `TcpServerConfig`, `AltSvc`, the `Listener` trait, `LocalExec`, `TcpDrainHandle`, and counter registration (`tcp_accepted`, `tcp_refused`, `tcp_closed`, `tls_handshake_failed`, `http1_requests`, `http2_requests`, `http_tcp_errors`)
    - _Requirements: 5.3, 7.2, 8.1, 8.2_
  - [x] 4.2 TLS acceptor and ALPN
    - `tls.rs`: build the `SslAcceptor` from `quack_http3::TlsCredentials`; minimum TLS 1.2; ALPN select callback per the design
    - Example tests over `tokio::io::duplex` with a boring client: handshake succeeds; a TLS 1.1-only client is refused; a client that stalls past `handshake_timeout` is closed and counted (paused tokio clock); logs contain no PEM
    - _Requirements: 2.1, 2.2, 2.5, 2.6_
  - [x] 4.3 Write property test for ALPN selection
    - **Property 6: ALPN selection**
    - **Validates: Requirements 2.3, 2.4**
  - [x] 4.4 `AltSvcLayer`
    - `alt_svc.rs`: a tower layer that adds `h3=":<quic_port>"; ma=<max_age>` when the response has no `Alt-Svc`
    - _Requirements: 4.1, 4.2, 4.3, 4.5_
  - [x] 4.5 Write property test for the Alt-Svc rule
    - **Property 5: Alt-Svc rule**
    - **Validates: Requirements 4.1, 4.2, 4.3, 4.5**
  - [x] 4.6 Connection task
    - `conn.rs`: handshake under timeout, then hyper `http2` (with `LocalExec`, `max_concurrent_streams`, `max_header_list_size`) or `http1` (keep-alive, `max_buf_size`, `header_read_timeout` via `TokioTimer`) by ALPN result
    - `Activity` wrapper for in-flight requests; idle watchdog and drain notification both call `graceful_shutdown()`
    - Open and close log lines with peer, protocol, and duration; request and error counters
    - Example tests: the same Router answers HTTP/1.1 and HTTP/2 with the same body; HTTP/2 SETTINGS advertise the stream limit; oversized headers are rejected; a bad HTTP/2 preface closes the connection and counts an error; idle connections close; drain sends `GOAWAY` and lets in-flight requests finish
    - _Requirements: 3.1, 3.2, 3.3, 3.4, 3.5, 3.6, 5.2, 5.3, 7.1_
  - [x] 4.7 Accept loop and connection limit
    - `server.rs`: `TcpServer::{new, drain_handle, run}`; run creates the `LocalSet`; accept, enforce the per-core limit with `abort()`, stop and drop the listener on drain
    - _Requirements: 5.1, 5.3, 8.4_
  - [x] 4.8 Write property test for the connection limit
    - **Property 7: Connection limit**
    - **Validates: Requirements 5.1**
  - [x] 4.9 `quack-net` adapter and full-stack test
    - `io.rs`: `NetStream`, the tokio `AsyncRead`/`AsyncWrite` adapter over `quack_net::TcpStream`, and `Listener` for `quack_net::TcpListener`
    - Example test: a `TcpServer` on one `NetStack` serves an HTTP/1.1 and an HTTP/2 request from a client on a second `NetStack`, over the two-stack link from 2.4, with real TLS
    - _Requirements: 3.1, 3.2, 9.2_

- [x] 5. Checkpoint: `quack-https` host tests
  - Run `cargo test -p quack-https` and the workspace clippy, and make sure all pass. Ask the user if questions arise.

- [x] 6. App integration
  - [x] 6.1 Poller changes in `quack-app`
    - Pass a per-core seed from `quack_kernel::rng::getrandom` to `NetStack::new`
    - Add the `Drainable` trait for `quack_http3::DrainHandle` and `TcpDrainHandle`; keep a list per core; sum open connections and drain every entry
    - Add `tcp <open>` to the heartbeat; mirror `rx_dropped_tcp` as `net_rx_dropped_tcp`
    - Example test: the poller sums QUIC and TCP open connections and drains both
    - _Requirements: 1.10, 5.4, 5.5, 7.2, 7.3_
  - [x] 6.2 Start the TCP_Server in `serve`
    - When `TCP_ENABLED`: bind the listener, build the server from the shared credentials, register its drain handle, and `tokio::join!` it with the QUIC_Server; on bind or credential failure, log and serve QUIC only
    - Without `TCP_ENABLED`, keep today's behavior
    - _Requirements: 3.3, 4.4, 6.2, 8.4_
  - [x] 6.3 Memory budget in the size report
    - `cargo xtask build` prints the TCP memory budget from the design's formula when TCP is enabled; example test on the formula
    - _Requirements: 6.4_

- [x] 7. QEMU, hardware validation, and CI
  - [x] 7.1 QEMU forwarding and smoke test
    - `cargo xtask qemu` adds `hostfwd=tcp::<port>-:<port>`; enable `[tcp]` in `xtask/smoke/quack.toml`
    - The smoke test sends `curl --http1.1` and `curl --http2` requests and checks status 200 and the `Alt-Svc` value
    - _Requirements: 9.3_
  - [x] 7.2 `graviton-validate.sh` TCP checks
    - `TCP_CHECKS` (default 1): HTTP/2 and HTTP/1.1 requests from the client, checking protocol version, status, and `Alt-Svc`; document the inbound TCP rule in the header
    - _Requirements: 9.4_
  - [x] 7.3 CI dependency check
    - `scripts/ci-checks.sh tree` fails if `tokio`'s `net` feature is enabled in the image's dependency graph; confirm `cargo deny` passes with the new crates
    - _Requirements: 8.1, 8.3_

- [x] 8. Documentation
  - [x] 8.1 Update the `quack-unikernel` requirements
    - Requirement 13.4: drop TCP, HTTP/1.1, and HTTP/2 from the out-of-scope list and point to this spec
  - [x] 8.2 Update `README.md`
    - The `[tcp]` section and defaults, the memory budget formula, the inbound TCP security group rule, `Alt-Svc`, and the new crate in the crate table
    - _Requirements: 6.4, 9.4_

- [x] 9. Final checkpoint
  - CI passes on the PR. Boot an image with `[tcp]` enabled on a Graviton instance and run `scripts/graviton-validate.sh` with TCP checks: HTTP/3, HTTP/2, and HTTP/1.1 requests succeed and TCP responses carry `Alt-Svc`. Ask the user before launching instances.
  - Build a hardware image first, never reuse `target/` output from the QEMU smoke test: unset `QUACK_KERNEL_FEATURES` (no `qemu` feature), run `cargo xtask build --config xtask/smoke/quack.toml` (it sets `[tcp] enabled = true` on port 8443), then `cargo xtask package` and `cargo xtask ami --name quack-tcp-$(date +%s) --region us-west-2`. Use the printed AMI id as `AMI_ID`, with `QUACK_PORT=8443` and `REQUEST_PATH=/site/`.
  - Before running the validation, confirm the kernel was built without the `qemu` feature (the console must not print `no virtio-net device found`). If the boot line or ENA bring-up check fails, stop the run instead of letting it retry, and make sure the instance is terminated.

## Notes

- Property tests use `proptest` with at least 100 cases, tagged `Feature: tcp-alt-svc, Property N`.
- `quack-https` is generic over `Listener`, so tasks 4.2 to 4.8 need no network stack; task 4.9 is the only one that joins it to `quack-net`.
- Tasks 1 and 2 can proceed in parallel. Task 4 depends on task 2 only for 4.9. Within task 4, 4.6 needs 4.2 and 4.4, and 4.7 needs 4.6.
- 6.2 needs 6.1 (the `Drainable` list) and 1.3 (the constants); the QEMU smoke test (7.1) needs 6.2.

```json
{
  "waves": [
    { "id": 0, "tasks": ["1.1", "2.1"] },
    { "id": 1, "tasks": ["1.2", "1.3", "2.2", "2.3", "2.4"] },
    { "id": 2, "tasks": ["2.5", "2.6", "2.7", "2.8", "2.9", "4.1"] },
    { "id": 3, "tasks": ["3", "4.2", "4.4"] },
    { "id": 4, "tasks": ["4.3", "4.5", "4.6"] },
    { "id": 5, "tasks": ["4.7"] },
    { "id": 6, "tasks": ["4.8", "4.9"] },
    { "id": 7, "tasks": ["5"] },
    { "id": 8, "tasks": ["6.1", "6.3", "7.2", "7.3", "8.1"] },
    { "id": 9, "tasks": ["6.2", "8.2"] },
    { "id": 10, "tasks": ["7.1"] },
    { "id": 11, "tasks": ["9"] }
  ]
}
```
