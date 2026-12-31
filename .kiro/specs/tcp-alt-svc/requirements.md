# Requirements Document

## Introduction

QUACK serves HTTP/3 over QUIC only. Most browsers do not open a QUIC connection to an origin they have not seen before. They connect over TCP with HTTP/1.1 or HTTP/2, and switch to HTTP/3 only after a response carries an `Alt-Svc` header that advertises it. Without TCP, those clients cannot reach QUACK at all.

This feature adds TCP to the Network_Stack, a TLS-over-TCP server that serves HTTP/1.1 and HTTP/2 to the same Service_Router as HTTP/3, and an `Alt-Svc` header on every TCP response that advertises the HTTP/3 endpoint. It amends Requirement 13.4 of the `quack-unikernel` spec, which listed TCP, HTTP/1.1, and HTTP/2 as outside the prototype.

The TCP path follows the existing design. Each core owns its own TCP listener and connections in its own Network_Stack, as it does for UDP and QUIC (design decision D4), and ENA RSS steers each TCP flow to one queue. The Service_Router, Service_Modules, and TLS_Credentials are shared with the QUIC_Server.

Assumptions:
- The TCP path is opt-in. An Image built from a `quack.toml` without a `[tcp]` section behaves exactly as today.
- The TCP port defaults to the QUIC port (`server.port`). A browser then finds HTTP/3 at `h3=":443"` on the same host.
- HTTP/1.1 and HTTP/2 are served only over TLS. Cleartext HTTP, `h2c`, the HTTP/1.1 `Upgrade` header, and a port-80 redirect are out of scope.
- TLS over TCP accepts TLS 1.2 and TLS 1.3, for compatibility with older clients. QUIC remains TLS 1.3 only.
- The `Alt-Svc` header is the only HTTP/3 discovery mechanism in scope. DNS `HTTPS` records are configured outside QUACK.
- IPv6 stays out of scope, as do ENA checksum and segmentation offloads.

## Glossary

- **TCP_Stack**: The TCP support added to the Network_Stack: segments, connection state, and per-connection buffers.
- **TCP_Listener**: A per-core object that accepts TCP connections on the configured TCP port.
- **TCP_Stream**: One established TCP connection, exposed to Executor tasks as an async byte stream.
- **TCP_Server**: The component that accepts TCP_Streams, completes TLS, and serves HTTP/1.1 and HTTP/2 to the Service_Router.
- **Alt_Svc_Header**: The `Alt-Svc` response header that advertises the HTTP/3 endpoint, in the form `h3=":<port>"; ma=<seconds>`.
- **Drain**: The existing state, entered on shutdown or when the address changes, in which a server stops accepting new connections and lets open ones finish within the grace period.
- Other terms (Network_Stack, QUIC_Server, Service_Router, Service_Module, TLS_Credentials, Executor, Build_System, Console, Client) are defined in the `quack-unikernel` requirements.

## Requirements

### Requirement 1: TCP in the Network_Stack

**User Story:** As a service developer, I want TCP connections available to Executor tasks, so that HTTP/1.1 and HTTP/2 can run on the same stack as QUIC.

#### Acceptance Criteria

1. THE Network_Stack SHALL provide a TCP_Listener that accepts connections on a given port, and a TCP_Stream interface for reading, writing, and closing a connection from Executor tasks.
2. WHEN a Client opens a TCP connection to a port with a TCP_Listener, THE Network_Stack SHALL complete the TCP handshake and hand the connection to the TCP_Listener.
3. THE TCP_Listener SHALL accept several simultaneous handshakes on its port, up to a configured backlog per core.
4. WHEN a TCP segment arrives for a port without a TCP_Listener, THE Network_Stack SHALL answer with a reset.
5. THE Network_Stack SHALL bound the receive and send buffer of each TCP_Stream to configured sizes.
6. IF the Network_Stack receives a TCP segment with an invalid checksum or a malformed header, THEN THE Network_Stack SHALL discard it and increment a drop counter.
7. THE Network_Stack SHALL derive the TCP maximum segment size from the device MTU.
8. WHEN a TCP_Stream is closed by either side, THE Network_Stack SHALL release its buffers once the connection leaves the TCP state machine.
9. THE Network_Stack SHALL keep TCP connections working when an ARP reply for a peer arrives on another core's receive queue, as it does for UDP.
10. THE Network_Stack of each core SHALL seed TCP initial sequence numbers and ephemeral ports from the Kernel_Runtime entropy source, so that they are unpredictable and differ between cores.

### Requirement 2: TLS over TCP

**User Story:** As an operator, I want TCP connections secured with the same credentials as QUIC, so that one certificate serves every protocol.

#### Acceptance Criteria

1. WHEN a TCP_Stream is accepted, THE TCP_Server SHALL complete a TLS handshake using the TLS_Credentials.
2. THE TCP_Server SHALL accept TLS 1.2 and TLS 1.3 and SHALL refuse older protocol versions.
3. THE TCP_Server SHALL negotiate the ALPN protocols `h2` and `http/1.1`, preferring `h2`.
4. IF a Client offers no ALPN protocol, THEN THE TCP_Server SHALL use HTTP/1.1.
5. IF the TLS handshake fails or does not finish within a configured timeout, THEN THE TCP_Server SHALL close the connection and increment a handshake failure counter.
6. THE QUACK SHALL NOT write the TLS_Credentials private key to the Console from the TCP path.

### Requirement 3: HTTP/1.1 and HTTP/2

**User Story:** As a Client, I want to reach the service over HTTP/1.1 or HTTP/2, so that I can use it without QUIC support.

#### Acceptance Criteria

1. WHEN a TCP connection negotiates `h2`, THE TCP_Server SHALL serve HTTP/2 and pass each request to the Service_Router.
2. WHEN a TCP connection negotiates `http/1.1` or no ALPN protocol, THE TCP_Server SHALL serve HTTP/1.1 with persistent connections and pass each request to the Service_Router.
3. THE TCP_Server SHALL use the same Service_Router as the QUIC_Server, so that every Service_Module is reachable over HTTP/1.1, HTTP/2, and HTTP/3 with the same responses apart from protocol-specific headers.
4. THE TCP_Server SHALL limit the number of concurrent HTTP/2 streams per connection to the same limit the QUIC_Server uses for bidirectional streams.
5. IF a Client violates the HTTP/1.1 or HTTP/2 protocol, THEN THE TCP_Server SHALL close the connection (with a `GOAWAY` and the matching error code for HTTP/2) and increment an error counter.
6. THE TCP_Server SHALL bound the size of request headers it accepts and SHALL reject larger requests with an error response or by closing the connection.

### Requirement 4: Alt-Svc advertisement

**User Story:** As an operator, I want browsers that arrive over TCP to learn about HTTP/3, so that they switch to QUIC on later requests.

#### Acceptance Criteria

1. WHERE Alt-Svc is enabled, THE TCP_Server SHALL add an Alt_Svc_Header to every HTTP/1.1 and HTTP/2 response.
2. THE Alt_Svc_Header SHALL advertise `h3` on the configured QUIC port, with the configured max-age, in the form `h3=":<port>"; ma=<seconds>`.
3. IF a Service_Module sets an `Alt-Svc` header on a response, THEN THE TCP_Server SHALL keep the module's header and not add its own.
4. THE QUIC_Server SHALL NOT add an Alt_Svc_Header to HTTP/3 responses.
5. WHERE Alt-Svc is disabled, THE TCP_Server SHALL send responses without an Alt_Svc_Header.

### Requirement 5: Connection limits, timeouts, and draining

**User Story:** As an operator, I want TCP connections bounded and shut down cleanly, so that the TCP path cannot exhaust memory and stops gracefully like QUIC.

#### Acceptance Criteria

1. THE TCP_Server SHALL enforce a configurable maximum number of concurrent TCP connections, split evenly across the cores that serve, and SHALL refuse connections beyond the limit by resetting them.
2. WHEN a TCP connection has no request in flight for longer than the configured idle timeout, THE TCP_Server SHALL close it.
3. WHEN Drain begins, THE TCP_Server SHALL stop accepting TCP connections, send `GOAWAY` on HTTP/2 connections and `Connection: close` on the next HTTP/1.1 response, and close each connection once its in-flight requests finish.
4. THE TCP_Server SHALL report its open connections to the shutdown logic, so that power-off waits for TCP connections within the existing grace period as it does for QUIC connections.
5. WHEN the instance address changes, THE TCP_Server SHALL Drain, as the QUIC_Server does.

### Requirement 6: Configuration

**User Story:** As an operator, I want to turn the TCP path on and tune it in `quack.toml`, so that existing images are unaffected and new ones need no code changes.

#### Acceptance Criteria

1. THE Build_System SHALL read an optional `[tcp]` section of `quack.toml` with these fields: `enabled` (default `false`), `port` (default `server.port`), `max_connections`, `backlog`, `rx_buffer_bytes`, `tx_buffer_bytes`, `handshake_timeout_secs`, `idle_timeout_secs`, `alt_svc` (default `true`), and `alt_svc_max_age_secs` (default 86400).
2. WHEN the `[tcp]` section is absent or `enabled` is `false`, THE QUACK SHALL not open a TCP port, and SHALL behave as an Image without this feature.
3. IF a `[tcp]` field has the wrong type or is out of range, THEN THE Build_System SHALL fail and name the field, as for the existing sections.
4. THE Build_System SHALL use defaults for the limits and buffer sizes that keep the TCP buffers of all connections within a documented memory budget.

### Requirement 7: Observability

**User Story:** As an operator, I want TCP activity visible in the same places as QUIC activity, so that I can debug it the same way.

#### Acceptance Criteria

1. WHEN the TCP_Server accepts or closes a connection, THE QUACK SHALL log the event with the peer address, the negotiated protocol, and the connection duration, subject to the existing log rate limit.
2. THE QUACK SHALL expose TCP_Stack and TCP_Server counters through the stats Service_Module: connections accepted, refused, and closed; TLS handshake failures; HTTP/1.1 and HTTP/2 requests; protocol errors; and TCP segments dropped.
3. THE per-core heartbeat SHALL include the number of open TCP connections on the core.

### Requirement 8: Dependencies and constraints

**User Story:** As a kernel developer, I want the TCP path to fit the existing architecture, so that it does not add syscall surface or filesystem code.

#### Acceptance Criteria

1. THE TCP_Server SHALL NOT use `tokio::net`, mio, or any socket API backed by syscalls, consistent with design decision D3.
2. THE TCP_Server SHALL reuse the BoringSSL already linked through the `boring` crate and SHALL NOT add a second TLS or crypto library.
3. THE dependency graph of the Image SHALL continue to pass the existing filesystem and block-device check and `cargo deny`.
4. THE TCP_Server SHALL run each connection on the core that accepted it, without moving TCP_Streams between cores.

### Requirement 9: Testing and validation

**User Story:** As a developer, I want the TCP path covered by the same kinds of tests as QUIC, so that regressions are caught before hardware.

#### Acceptance Criteria

1. THE TCP_Stack SHALL have host tests that exchange data between two Network_Stacks over in-memory devices, including handshake, data in both directions, close, reset on a closed port, and buffer limits.
2. THE TCP_Server SHALL have host tests that serve HTTP/1.1 and HTTP/2 requests to a Service_Router over an in-memory TLS connection, and check the Alt_Svc_Header rules of Requirement 4.
3. THE QEMU smoke test SHALL forward the TCP port and SHALL check one HTTP/1.1 and one HTTP/2 request, including the Alt_Svc_Header, when the image enables `[tcp]`.
4. THE Graviton validation script SHALL check HTTP/2 and HTTP/1.1 requests over TCP and the Alt_Svc_Header when TCP is enabled, and SHALL document the inbound TCP rule the security group needs.
