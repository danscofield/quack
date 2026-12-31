# Design Document

## Overview

This feature adds a second way into QUACK next to QUIC. A Client connects over TCP, completes TLS, and speaks HTTP/1.1 or HTTP/2 to the same axum Service_Router that HTTP/3 uses. Every TCP response carries `Alt-Svc: h3=":<quic port>"; ma=<seconds>`, so browsers switch to HTTP/3 on later requests.

The work spans four existing crates and one new crate:

- `quack-net` gains smoltcp's TCP socket, a per-core `TcpListener` with a pool of listening sockets, and a `TcpStream` with poll-based read, write, and close. The stack is seeded from the kernel CSPRNG.
- `quack-https` (new) is the TCP_Server. It wraps each `TcpStream` in a tokio I/O adapter, completes TLS with `tokio-boring`, and serves the connection with hyper's HTTP/1.1 or HTTP/2 server, picked by ALPN. A tower layer adds the Alt_Svc_Header. Connection limits, idle timeouts, and draining live here.
- `quack-http3` shares its `TlsCredentials` parsing with `quack-https`. Its QUIC path does not change.
- `quack-config`, `quack-app`, `xtask`, and the scripts read the new `[tcp]` section, start the TCP_Server on each core, and test it.

### Key Decisions

| # | Decision | Rationale | Alternatives rejected |
|---|----------|-----------|-----------------------|
| T1 | Use smoltcp's TCP socket, one `Interface` per core as today. | smoltcp already runs every core's stack and ships a TCP implementation. RSS steers each TCP 4-tuple to one queue, so per-core stacks need no coordination beyond the existing lease and ARP sharing. | A separate TCP implementation; one shared TCP stack behind a lock (breaks D4). |
| T2 | Pool of `backlog` listening sockets per core per port. | A smoltcp TCP socket that is listening accepts one handshake and then becomes that connection. Several pending handshakes need several listening sockets. `accept` hands out an established socket and puts a fresh listening one in its place. | One listening socket (serializes handshakes); a custom SYN queue (reimplements smoltcp). |
| T3 | TLS with `tokio-boring` over the `boring` crate that quiche already links. | Same BoringSSL build, same credentials, no second crypto library (Requirement 8.2). `tokio-boring` needs only tokio's `time` feature and the I/O traits. | rustls (adds ring or aws-lc-rs); hand-rolled BIO glue. |
| T4 | hyper 1.x `server::conn::http1` and `http2` builders chosen by the ALPN result, not hyper-util's `auto` builder. | ALPN already decides the protocol, so no sniffing is needed. Fewer features and dependencies. | `hyper_util::server::conn::auto` (protocol sniffing we do not need). |
| T5 | Run TCP_Server tasks on a per-core `tokio::task::LocalSet`, with a `LocalExec` that implements hyper's executor through `spawn_local`. | `TcpStream` holds an `Rc` to the core's stack, so it is `!Send`. hyper supports `!Send` executors for HTTP/2. The QUIC_Server already runs in a `LocalSet`. | Making the stack `Send + Sync` (locks on the packet path); a multi-thread runtime (D4). |
| T6 | Add the Alt_Svc_Header with a tower layer on a TCP-only clone of the Router. | The QUIC path stays untouched (Requirement 4.4). The layer sees the module's response, so it can leave a module's own `Alt-Svc` alone (Requirement 4.3). | Setting the header in each module; a hyper-level hook. |
| T7 | Count TCP checksum failures in a new `rx_dropped_tcp` counter, not `rx_dropped_net`. | Keeps the frame accounting property (every frame in exactly one `rx_*` counter) and makes TCP drops visible on their own (Requirement 7.2). | Folding them into `rx_dropped_net` (hides them). |
| T8 | One `Drainable` trait for the QUIC and TCP servers in the poller. | The poller now drives two servers per core through the same drain and open-connection logic (Requirements 5.3 to 5.5). | A second, parallel set of drain hooks. |

## Architecture

```mermaid
flowchart TD
  subgraph core[Each core]
    ENAQ[ENA queue pair] --> NS[NetStack: smoltcp Interface]
    NS -->|UDP| QS[QUIC_Server quack-http3]
    NS -->|TCP| TL[TcpListener pool]
    TL --> TS[TcpStream]
    TS --> IO[TokioIo adapter]
    IO --> TLS[tokio-boring TLS, ALPN h2 / http/1.1]
    TLS -->|h2| H2[hyper http2]
    TLS -->|http/1.1| H1[hyper http1]
    H1 --> AS[AltSvc layer]
    H2 --> AS
  end
  QS --> R[Service_Router shared]
  AS --> R
  R --> M[Service_Modules]
  P[Poller per core] -->|drain, open count| QS
  P -->|drain, open count| HS[TCP_Server]
```

A connection never leaves the core that accepted it (Requirement 8.4). ENA RSS hashes the TCP 4-tuple, so the SYN and every later segment of a connection reach the same queue. The ARP reply forwarding added for QUIC covers TCP unchanged, because it works at the frame level (Requirement 1.9).

### Request path

1. A SYN arrives on core N's queue. `NetStack::poll` passes it to smoltcp. A listening socket in core N's pool moves to `SynReceived`, then to `Established`.
2. The `accept` future, woken by the stack, takes the established socket out of the pool, puts a new listening socket in its place, and returns a `TcpStream`.
3. The TCP_Server checks the connection limit, then spawns a connection task on the `LocalSet`.
4. The task runs the TLS handshake under `handshake_timeout`, reads the ALPN result, and serves the connection with hyper. Requests go through the AltSvc layer into the Router.
5. When the connection ends, hyper drops the stream. `TcpStream::drop` closes the socket, and the stack removes it after smoltcp's state machine reaches `Closed` (Requirement 1.8).

## Components and Interfaces

### `quack-net`: TCP

`Cargo.toml` adds the smoltcp `socket-tcp` feature.

```rust
/// Buffer sizes for one TCP connection.
pub struct TcpBuffers { pub rx: usize, pub tx: usize }

pub struct TcpListener<D: NetDevice> { /* stack, port, pool: Vec<SocketHandle>, buffers */ }
impl<D: NetDevice> TcpListener<D> {
    /// Opens `backlog` listening sockets on `port`.
    pub fn bind(stack: &SharedStack<D>, port: u16, backlog: usize, buffers: TcpBuffers) -> Result<Self, BindError>;
    /// Waits for an established connection.
    pub async fn accept(&mut self) -> Result<(TcpStream<D>, SocketAddrV4), TcpError>;
}
// Dropping the listener aborts its listening sockets, so new SYNs get a reset.

pub struct TcpStream<D: NetDevice> { /* stack, handle */ }
impl<D: NetDevice> TcpStream<D> {
    pub fn peer(&self) -> SocketAddrV4;
    pub fn poll_read(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<Result<usize, TcpError>>; // Ok(0) at EOF
    pub fn poll_write(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize, TcpError>>;
    pub fn poll_close(&self, cx: &mut Context<'_>) -> Poll<Result<(), TcpError>>;  // sends FIN, waits for the send queue to drain
    pub fn abort(&self);                                                          // sends RST
}
// Dropping a stream closes it (FIN). The socket stays in the SocketSet until smoltcp reports
// `Closed`; the stack reaps such orphaned sockets on every poll.
```

`NetStack` changes:

- `NetStack::new` takes a `random_seed: u64` and passes it to `smoltcp::iface::Config` (Requirement 1.10). The app draws it from `quack_kernel::rng` for each core.
- The existing `Waiter` table, which wakes UDP tasks at the end of `poll`, extends to TCP sockets and listeners. For a stream it wakes the reader on `can_recv() || !may_recv()` and the writer on `can_send() || !may_send()`. For a listener it wakes the acceptor when any pool socket is `Established` or has failed.
- A reap step runs at the end of `poll` and removes orphaned sockets whose state is `Closed`.
- `classify_ipv4` verifies TCP checksums like UDP and ICMP. A failure counts in the new `rx_dropped_tcp` counter (decision T7).
- smoltcp answers a SYN to a port without a listening socket with a reset (Requirement 1.4). It derives the MSS from the interface MTU (Requirement 1.7). Each stream gets `set_timeout(TCP_DEAD_PEER_TIMEOUT)` (60 s), so a peer that disappears is eventually dropped even without HTTP activity.

### `quack-https` (new crate): the TCP_Server

```rust
pub struct TcpServerConfig {
    pub port: u16,
    pub max_connections: usize,       // per core
    pub backlog: usize,
    pub buffers: TcpBuffers,
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_concurrent_streams: u32,  // same as QUIC's max_streams_bidi
    pub max_header_bytes: usize,      // 16 KiB
    pub alt_svc: Option<AltSvc>,      // None when disabled
}
pub struct AltSvc { pub quic_port: u16, pub max_age_secs: u32 }

pub struct TcpServer { /* acceptor: SslAcceptor, cfg, stats, log, ctl: TcpDrainHandle */ }
impl TcpServer {
    pub fn new(cfg: TcpServerConfig, creds: &TlsCredentials, stats: &StatsRegistry, log: &'static Logger) -> Result<Self, TlsError>;
    pub fn drain_handle(&self) -> TcpDrainHandle;
    /// Accepts and serves until drained. Generic so host tests can use in-memory streams.
    pub async fn run<L: Listener>(self, listener: L, router: Router) -> RunError;
}

/// What `run` needs from a listener: `quack_net::TcpListener` on the target, an in-memory
/// listener of `tokio::io::DuplexStream`s in host tests.
pub trait Listener {
    type Stream: AsyncRead + AsyncWrite + Unpin + 'static;
    async fn accept(&mut self) -> Result<(Self::Stream, SocketAddrV4), AcceptError>;
}
```

Modules:

- `io.rs`: `NetStream<D>`, the tokio `AsyncRead`/`AsyncWrite` adapter over `quack_net::TcpStream`, and the `Listener` impl for `quack_net::TcpListener`.
- `tls.rs`: builds the `SslAcceptor` from the shared `ParsedCredentials`. Minimum version TLS 1.2. The ALPN select callback picks `h2`, then `http/1.1`, from the client's list. A client that offers ALPN but neither protocol fails with `no_application_protocol`. A client that offers none gets HTTP/1.1 (Requirements 2.2 to 2.4).
- `alt_svc.rs`: `AltSvcLayer`, a tower `Layer` that adds `h3=":<quic_port>"; ma=<max_age>` to any response without an `Alt-Svc` header (Requirement 4).
- `conn.rs`: one connection task:
  1. `tokio::time::timeout(handshake_timeout, tokio_boring::accept(&acceptor, stream))`. On failure, count `tls_handshake_failed` and drop the stream.
  2. Wrap the TLS stream in `hyper_util::rt::TokioIo` and the router (with `AltSvcLayer`) in `TowerToHyperService`, through an `Activity` wrapper that counts in-flight requests and records the last request end.
  3. Build `http2::Builder::new(LocalExec)` with `max_concurrent_streams` and `max_header_list_size`, or `http1::Builder::new()` with `keep_alive(true)`, `max_buf_size`, and `header_read_timeout(idle_timeout)` through `hyper_util::rt::TokioTimer`.
  4. `select!` the connection future against the drain notification and an idle watchdog. Either one calls `graceful_shutdown()`, which sends `GOAWAY` on HTTP/2 and closes HTTP/1.1 after the current response, then keeps polling the connection until it finishes (Requirements 5.2, 5.3).
  5. Log open and close with peer, protocol, and duration (Requirement 7.1). Count requests by protocol, and protocol errors from hyper's error kind (Requirement 3.5).
- `server.rs`: the accept loop. It stops accepting and drops the listener when the drain handle fires. It counts `tcp_accepted`, and when the core is at `max_connections` it calls `abort()` on the new stream and counts `tcp_refused` (Requirement 5.1).
- `drain.rs`: `TcpDrainHandle { draining: Rc<Cell<bool>>, open: Rc<Cell<usize>>, notify: Rc<Notify> }` with `drain()` and `open_connections()`.

`LocalExec` implements `hyper::rt::Executor<F>` for any `F: Future + 'static` by calling `tokio::task::spawn_local`. `run` creates the `LocalSet`, as `QuicServer::run` does.

Dependencies: `hyper` (`server`, `http1`, `http2`), `hyper-util` (`tokio`, `service`), `tokio-boring` 5, `boring` 5, `tokio` (`rt`, `time`, `sync`, `macros`, `io-util`), `tower`, `axum`, `http`, and `quack-net`, `quack-http3` (for `TlsCredentials`), `quack-log`, `quack-counters`. No `tokio::net` (Requirement 8.1).

### `quack-http3`

`TlsCredentials`, `ParsedCredentials`, and `Secret` are already public. `quack-https` reuses them. No behavior change. The QUIC path never applies `AltSvcLayer` (Requirement 4.4).

### `quack-app`

- `build.rs` emits `TCP_ENABLED`, `TCP_PORT`, `TCP_MAX_CONNECTIONS`, `TCP_BACKLOG`, `TCP_RX_BUFFER_BYTES`, `TCP_TX_BUFFER_BYTES`, `TCP_HANDSHAKE_TIMEOUT_SECS`, `TCP_IDLE_TIMEOUT_SECS`, `ALT_SVC`, and `ALT_SVC_MAX_AGE_SECS` into `config.rs`, with the same defaults as `quack-config`.
- `poller::install` passes a per-core seed from `quack_kernel::rng::getrandom` to `NetStack::new`.
- `serve(core)` builds the Router once. When `TCP_ENABLED`, it binds the `TcpListener`, creates the `TcpServer`, registers its drain handle, and runs the TCP and QUIC servers concurrently with `tokio::join!`. Without TCP it runs the QUIC_Server alone, as today (Requirement 6.2).
- `poller`: `set_drain` takes a `Box<dyn Drainable>` and the slot keeps a list. `track_connections` sums open connections over the list, and `track_address` and shutdown call `drain()` on every entry (decision T8). The heartbeat adds `tcp <open>` (Requirement 7.3).
- `stats.rs` mirrors `rx_dropped_tcp` as `net_rx_dropped_tcp`.

### `quack-config`

A new `TcpConfig` with the fields of Requirement 6.1, parsed from an optional `[tcp]` table.

| Field | Default | Valid range |
|---|---|---|
| `enabled` | `false` | bool |
| `port` | `server.port` | 1 to 65535 |
| `max_connections` | 1024 | 1 to 65535, at least the core count at runtime |
| `backlog` | 16 | 1 to 256 |
| `rx_buffer_bytes` | 65536 | 4096 to 1048576 |
| `tx_buffer_bytes` | 65536 | 4096 to 1048576 |
| `handshake_timeout_secs` | 10 | 1 to 300 |
| `idle_timeout_secs` | `server.idle_timeout_secs` | 1 to 3600 |
| `alt_svc` | `true` | bool |
| `alt_svc_max_age_secs` | 86400 | 0 to 2147483647 |

Errors name the field as `tcp.<field>` (Requirement 6.3).

### Memory budget

Per connection: `rx_buffer_bytes + tx_buffer_bytes` for smoltcp, plus an estimated 48 KiB for BoringSSL record buffers and hyper's read and write buffers. Per core, `backlog` listening sockets hold their smoltcp buffers up front.

```
budget = (rx + tx + 48 KiB) * (max_connections + backlog * cores)
```

With the defaults on 2 cores: (64 + 64 + 48) KiB * (1024 + 32) ≈ 182 MiB. `cargo xtask build` prints this figure in its size report when TCP is enabled, and the README documents the formula (Requirement 6.4). The defaults suit instances with 2 GiB or more. Smaller instances should lower `max_connections` or the buffer sizes.

### `xtask` and scripts

- `cargo xtask qemu` adds `hostfwd=tcp::<port>-:<port>` next to the UDP forward.
- `xtask/smoke/quack.toml` enables `[tcp]`. The QEMU smoke test sends one `curl --http1.1` and one `curl --http2` request and checks status 200 and the `Alt-Svc` value (Requirement 9.3).
- `scripts/graviton-validate.sh` gains `TCP_CHECKS=1` (default on). It runs HTTP/2 and HTTP/1.1 requests from the client, checks the protocol version, the status, and `Alt-Svc`, and documents the inbound TCP rule in its header (Requirement 9.4).
- `.kiro/specs/quack-unikernel/requirements.md` 13.4 drops TCP, HTTP/1.1, and HTTP/2 from the out-of-scope list and points to this spec.

## Data Models

```rust
// quack-config
pub struct TcpConfig {
    pub enabled: bool,
    pub port: u16,
    pub max_connections: u32,
    pub backlog: u16,
    pub rx_buffer_bytes: u32,
    pub tx_buffer_bytes: u32,
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub alt_svc: bool,
    pub alt_svc_max_age_secs: u32,
}
// BuildConfig gains `pub tcp: TcpConfig`.

// quack-net
pub enum TcpError { Closed, Reset, BadHandle }
pub struct NetCounters { /* existing fields */ pub rx_dropped_tcp: u64 }

// quack-https: counters registered by name
// tcp_accepted, tcp_refused, tcp_closed, tls_handshake_failed,
// http1_requests, http2_requests, http_tcp_errors
```

## Error Handling

| Situation | Handling |
|---|---|
| `[tcp]` field invalid | Build fails naming `tcp.<field>` |
| Credentials missing or unparsable | `TcpServer::new` fails; the app logs the reason and runs QUIC only (QUIC already refuses to start in that case, Requirement 9.2 of `quack-unikernel`) |
| Bind fails (port in use by another listener) | Logged per core; that core serves QUIC only |
| Pool socket fails during the handshake (reset, timeout) | The listener replaces it with a fresh listening socket |
| Connection limit reached | `abort()` (RST), `tcp_refused` += 1 |
| TLS handshake fails or times out | Close, `tls_handshake_failed` += 1, no log of key material |
| ALPN offered without `h2` or `http/1.1` | Handshake fails with `no_application_protocol` |
| HTTP protocol error | hyper closes the connection (`GOAWAY` with the error code on HTTP/2); `http_tcp_errors` += 1 |
| Peer disappears | smoltcp `set_timeout` (60 s) ends the socket; the read or write returns an error; the task ends |
| Drain | Stop accepting, `graceful_shutdown` on every connection, power-off waits within the existing grace period |
| Panic in a connection task | Unwinds to tokio's task boundary (existing panic policy); that connection ends, the core continues |

## Testing Strategy

Property-based tests use `proptest` with at least 100 cases each, tagged `Feature: tcp-alt-svc, Property N`.

| Requirement | Strategy |
|---|---|
| 1.1, 1.2, 1.8 | Property 1 (two `NetStack`s over a `MemDevice` pair) |
| 1.3 | Property 4 |
| 1.4 | Example: SYN to a closed port gets RST |
| 1.5 | Property 2 |
| 1.6 | Property 3 (frame accounting, extended) |
| 1.7 | Example: SYN-ACK MSS equals MTU minus 40 |
| 1.9 | Example: ARP reply injected into the second stack, TCP connects (extends the existing ARP test) |
| 1.10 | Example: two seeds give different ISNs in the SYN-ACK |
| 2.1, 2.5 | Example tests over `tokio::io::duplex` with a boring client: handshake succeeds; a stalled client times out and is counted |
| 2.2, 2.3, 2.4 | Property 6 (ALPN selection) plus a TLS 1.1 client example that is refused |
| 2.6 | Existing redaction property covers `TlsCredentials`; example that TCP logs contain no PEM |
| 3.1, 3.2, 3.3 | Example: the same Router answers HTTP/1.1, HTTP/2 (host, in-memory) and HTTP/3 (existing loopback test) with the same body |
| 3.4, 3.6 | Examples: stream limit advertised in HTTP/2 SETTINGS; oversized headers rejected |
| 3.5 | Example: malformed HTTP/2 preface closes the connection and counts an error |
| 4.1, 4.2, 4.3, 4.5 | Property 5 |
| 4.4 | Example: an HTTP/3 response through the existing loopback test has no `Alt-Svc` |
| 5.1 | Property 7 |
| 5.2, 5.3 | Examples with tokio's paused clock: idle close; drain sends `GOAWAY` and finishes in-flight requests |
| 5.4, 5.5 | Example: the poller sums QUIC and TCP open connections and drains both |
| 6.1, 6.2, 6.3, 6.4 | Property 8, an example that an absent `[tcp]` yields `enabled = false`, and a size-report example |
| 7.1, 7.2, 7.3 | Examples on log lines, counter names, and the heartbeat line |
| 8.1, 8.3 | `scripts/ci-checks.sh tree` and `cargo deny` in CI; a check that `tokio`'s `net` feature is off in the image's graph |
| 8.2, 8.4 | Review plus the `!Send` type of `TcpStream` (a compile-time guarantee that it stays on its core) |
| 9.1 to 9.4 | The tests above, the QEMU smoke test, and `graviton-validate.sh` |

## Correctness Properties

### Property 1: TCP byte stream integrity

*For any* sequence of writes (sizes 0 to 3 × buffer size) from a client stack to a server stack over a lossless `MemDevice` pair, followed by a close, the server reads exactly the concatenation of the written bytes and then EOF. After both sides close and the stacks are polled past `TimeWait`, neither `SocketSet` holds the connection's socket.

**Validates: Requirements 1.1, 1.2, 1.8**

### Property 2: Buffers stay bounded

*For any* `TcpBuffers` and any interleaving of writes and reads, `poll_write` never accepts more bytes than the free space of the send buffer, and the bytes queued in each socket never exceed the configured `rx` and `tx` sizes.

**Validates: Requirements 1.5**

### Property 3: Frame accounting includes TCP

*For any* mix of valid frames, frames with bad IPv4, UDP, ICMP, or TCP checksums, oversize frames, and fragments, every received frame increments exactly one `rx_*` counter, and frames with a bad TCP checksum increment `rx_dropped_tcp`.

**Validates: Requirements 1.6**

### Property 4: Backlog

*For any* `backlog` B and any number K of clients that send a SYN before the server calls `accept`, min(K, B) handshakes complete and the rest are reset. After the server accepts them, the pool again holds B listening sockets.

**Validates: Requirements 1.3**

### Property 5: Alt-Svc rule

*For any* response produced by a handler, with or without its own `Alt-Svc` headers, and any `AltSvc { quic_port, max_age_secs }`: with the layer enabled, the response has the handler's `Alt-Svc` headers unchanged if it set any, and otherwise exactly one `Alt-Svc` header equal to `h3=":<quic_port>"; ma=<max_age_secs>`. With the layer disabled, the response headers are unchanged.

**Validates: Requirements 4.1, 4.2, 4.3, 4.5**

### Property 6: ALPN selection

*For any* client ALPN list: if it contains `h2`, the server selects `h2`. Otherwise, if it contains `http/1.1`, the server selects `http/1.1`. Otherwise, if the list is non-empty, the handshake fails. If the client sends no ALPN extension, the connection is served as HTTP/1.1.

**Validates: Requirements 2.3, 2.4**

### Property 7: Connection limit

*For any* per-core limit L and any sequence of connection opens and closes, the number of open connections never exceeds L, every connection opened while L are open is reset, and `tcp_accepted - tcp_closed` equals the number open.

**Validates: Requirements 5.1**

### Property 8: TCP configuration

*For any* `[tcp]` table built from valid and invalid values, parsing succeeds exactly when every field is in range, absent fields take the defaults in the table above, and the error names the first invalid field as `tcp.<field>`.

**Validates: Requirements 6.1, 6.3**

## Requirements Traceability

| Requirement | Design element |
|---|---|
| 1 TCP in the Network_Stack | `quack-net` `TcpListener`, `TcpStream`, waiters, reaper, seed, `rx_dropped_tcp` |
| 2 TLS over TCP | `quack-https` `tls.rs`, `tokio-boring`, shared `TlsCredentials` |
| 3 HTTP/1.1 and HTTP/2 | `quack-https` `conn.rs`, hyper builders, `LocalExec` |
| 4 Alt-Svc | `AltSvcLayer` on the TCP Router clone only |
| 5 Limits, timeouts, draining | `server.rs` limit, `conn.rs` idle watchdog and `graceful_shutdown`, `TcpDrainHandle`, `Drainable` in the poller |
| 6 Configuration | `quack-config` `TcpConfig`, `quack-app` `build.rs` constants, size report |
| 7 Observability | Connection logs, counters, heartbeat field |
| 8 Dependencies and constraints | T1, T3, T5; CI dependency checks |
| 9 Testing and validation | Testing Strategy; QEMU smoke test; `graviton-validate.sh` |
