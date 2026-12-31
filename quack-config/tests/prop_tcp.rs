//! Property 8: TCP configuration.
//!
//! Feature: tcp-alt-svc, Property 8
//!
//! **Validates: Requirements 6.1, 6.3**
use std::fmt::Write as _;
use std::time::Duration;

use proptest::prelude::*;
use quack_config::BuildConfig;

const SERVER_PORT: i64 = 443;
const SERVER_IDLE: i64 = 30;

const BASE: &str = r#"
[server]
port = 443
max_connections = 10000
idle_timeout_secs = 30
[tls]
dev_self_signed = true
[content]
dir = "site/"
[log]
lines_per_second = 200
[[module]]
name = "static"
crate = "quack-static"
mount = "/"
"#;

/// What a generated `[tcp]` field looks like.
#[derive(Debug, Clone)]
enum Field {
    Absent,
    Valid(i64),
    OutOfRange(i64),
    WrongType,
}

/// Integer field description: key, dotted name, (min, max), default.
struct IntSpec {
    key: &'static str,
    name: &'static str,
    range: (i64, i64),
    default: i64,
}

const INTS: [IntSpec; 8] = [
    IntSpec { key: "port", name: "tcp.port", range: (1, 65535), default: SERVER_PORT },
    IntSpec { key: "max_connections", name: "tcp.max_connections", range: (1, 65535), default: 1024 },
    IntSpec { key: "backlog", name: "tcp.backlog", range: (1, 256), default: 16 },
    IntSpec { key: "rx_buffer_bytes", name: "tcp.rx_buffer_bytes", range: (4096, 1_048_576), default: 65536 },
    IntSpec { key: "tx_buffer_bytes", name: "tcp.tx_buffer_bytes", range: (4096, 1_048_576), default: 65536 },
    IntSpec { key: "handshake_timeout_secs", name: "tcp.handshake_timeout_secs", range: (1, 300), default: 10 },
    IntSpec { key: "idle_timeout_secs", name: "tcp.idle_timeout_secs", range: (1, 3600), default: SERVER_IDLE },
    IntSpec { key: "alt_svc_max_age_secs", name: "tcp.alt_svc_max_age_secs", range: (0, 2_147_483_647), default: 86400 },
];

fn int_field(range: (i64, i64)) -> impl Strategy<Value = Field> {
    prop_oneof![
        3 => Just(Field::Absent),
        4 => (range.0..=range.1).prop_map(Field::Valid),
        1 => Just(Field::Valid(range.0)),
        1 => Just(Field::Valid(range.1)),
        2 => prop_oneof![
            (range.0 - 1_000_000..range.0).prop_map(Field::OutOfRange),
            (range.1 + 1..=range.1 + 1_000_000_000_000).prop_map(Field::OutOfRange),
            Just(Field::OutOfRange(range.0 - 1)),
            Just(Field::OutOfRange(range.1 + 1)),
        ],
        1 => Just(Field::WrongType),
    ]
}

/// Bool field: `Valid(0|1)` is false/true, `OutOfRange` is unused.
fn bool_field() -> impl Strategy<Value = Field> {
    prop_oneof![
        2 => Just(Field::Absent),
        2 => (0..=1i64).prop_map(Field::Valid),
        1 => Just(Field::WrongType),
    ]
}

fn render(out: &mut String, key: &str, f: &Field, is_bool: bool) {
    match f {
        Field::Absent => {}
        Field::Valid(n) if is_bool => {
            let _ = writeln!(out, "{key} = {}", *n == 1);
        }
        Field::Valid(n) | Field::OutOfRange(n) => {
            let _ = writeln!(out, "{key} = {n}");
        }
        Field::WrongType => {
            let _ = writeln!(out, "{key} = \"x\"");
        }
    }
}

fn is_valid(f: &Field) -> bool {
    matches!(f, Field::Absent | Field::Valid(_))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Feature: tcp-alt-svc, Property 8: TCP configuration
    #[test]
    fn tcp_configuration(
        enabled in bool_field(),
        alt_svc in bool_field(),
        ints in (
            int_field(INTS[0].range), int_field(INTS[1].range), int_field(INTS[2].range),
            int_field(INTS[3].range), int_field(INTS[4].range), int_field(INTS[5].range),
            int_field(INTS[6].range), int_field(INTS[7].range),
        ),
        table_present in proptest::bool::weighted(0.9),
    ) {
        let ints = [&ints.0, &ints.1, &ints.2, &ints.3, &ints.4, &ints.5, &ints.6, &ints.7];
        let mut tcp = String::new();
        render(&mut tcp, "enabled", &enabled, true);
        render(&mut tcp, "alt_svc", &alt_svc, true);
        for (spec, f) in INTS.iter().zip(ints) {
            render(&mut tcp, spec.key, f, false);
        }
        let text = if table_present { format!("{BASE}\n[tcp]\n{tcp}") } else { BASE.to_owned() };
        let result = BuildConfig::parse(&text);

        // The first invalid field in parse order: enabled, alt_svc, then the integers
        // in the order the parser reads them.
        let mut checks: Vec<(&str, &Field)> = vec![("tcp.enabled", &enabled), ("tcp.alt_svc", &alt_svc)];
        checks.extend(INTS.iter().map(|s| s.name).zip(ints.iter().copied()));
        let first_bad = if table_present {
            checks.iter().find(|(_, f)| !is_valid(f)).map(|(n, _)| *n)
        } else {
            None
        };

        match (result, first_bad) {
            (Err(e), Some(name)) => prop_assert_eq!(e.field(), name),
            (Err(e), None) => prop_assert!(false, "unexpected error: {e}"),
            (Ok(_), Some(name)) => prop_assert!(false, "accepted invalid {name}:\n{tcp}"),
            (Ok(cfg), None) => {
                let t = cfg.tcp;
                let eff = |f: &Field, default: i64| match (table_present, f) {
                    (true, Field::Valid(n)) => *n,
                    _ => default,
                };
                prop_assert_eq!(t.enabled, eff(&enabled, 0) == 1);
                prop_assert_eq!(t.alt_svc, eff(&alt_svc, 1) == 1);
                let v: Vec<i64> = INTS.iter().zip(ints).map(|(s, f)| eff(f, s.default)).collect();
                prop_assert_eq!(i64::from(t.port), v[0]);
                prop_assert_eq!(i64::from(t.max_connections), v[1]);
                prop_assert_eq!(i64::from(t.backlog), v[2]);
                prop_assert_eq!(i64::from(t.rx_buffer_bytes), v[3]);
                prop_assert_eq!(i64::from(t.tx_buffer_bytes), v[4]);
                prop_assert_eq!(t.handshake_timeout, Duration::from_secs(v[5].unsigned_abs()));
                prop_assert_eq!(t.idle_timeout, Duration::from_secs(v[6].unsigned_abs()));
                prop_assert_eq!(i64::from(t.alt_svc_max_age_secs), v[7]);
            }
        }
    }
}
