use quack_counters::{Counter, StatsRegistry};

/// The TCP server's counters, registered by name.
#[derive(Debug, Clone)]
pub struct TcpStats {
    /// Connections accepted from the listener.
    pub accepted: Counter,
    /// Connections refused because the core was at `max_connections`.
    pub refused: Counter,
    /// Connections that have ended.
    pub closed: Counter,
    /// TLS handshakes that failed or timed out.
    pub tls_handshake_failed: Counter,
    /// HTTP/1.1 requests served.
    pub http1_requests: Counter,
    /// HTTP/2 requests served.
    pub http2_requests: Counter,
    /// HTTP protocol errors on TCP connections.
    pub http_tcp_errors: Counter,
}

impl TcpStats {
    /// Register every counter in `reg`.
    #[must_use]
    pub fn register(reg: &StatsRegistry) -> Self {
        Self {
            accepted: reg.register("tcp_accepted"),
            refused: reg.register("tcp_refused"),
            closed: reg.register("tcp_closed"),
            tls_handshake_failed: reg.register("tls_handshake_failed"),
            http1_requests: reg.register("http1_requests"),
            http2_requests: reg.register("http2_requests"),
            http_tcp_errors: reg.register("http_tcp_errors"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_all_names() {
        let reg = StatsRegistry::new();
        let s = TcpStats::register(&reg);
        s.accepted.inc();
        let snap = reg.snapshot();
        for name in [
            "tcp_accepted",
            "tcp_refused",
            "tcp_closed",
            "tls_handshake_failed",
            "http1_requests",
            "http2_requests",
            "http_tcp_errors",
        ] {
            assert!(snap.iter().any(|(n, _)| n == name), "missing {name}");
        }
        assert_eq!(snap.iter().find(|(n, _)| n == "tcp_accepted").unwrap().1, 1);
    }
}
