//! Stats service module: serves `GET /_quack/stats` as JSON.
//!
//! The registry itself lives in `quack-counters` (re-exported here) so that
//! `quack-service` can hold a registry without depending on this module.
use std::fmt::Write as _;

use axum::Router;
use axum::http::header::CONTENT_TYPE;
use axum::routing::get;
use quack_service::{ModuleContext, ServiceModule};

pub use quack_counters::{Counter, StatsRegistry};

/// Mount path of the stats module.
pub const MOUNT_PATH: &str = "/_quack";

/// Renders the registry as a JSON object of counter name to value, sorted by name.
#[must_use]
pub fn render_json(stats: &StatsRegistry) -> String {
    let mut out = String::from("{");
    for (i, (name, value)) in stats.snapshot().iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        for c in name.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c if c < ' ' => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        let _ = write!(out, "\":{value}");
    }
    out.push('}');
    out
}

/// The stats `ServiceModule`.
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsModule;

impl ServiceModule for StatsModule {
    fn name(&self) -> &'static str {
        "stats"
    }

    fn mount_path(&self) -> &'static str {
        MOUNT_PATH
    }

    fn router(&self, ctx: &ModuleContext) -> Router {
        let stats = ctx.stats.clone();
        Router::new().route(
            "/stats",
            get(move || {
                let body = render_json(&stats);
                async move { ([(CONTENT_TYPE, "application/json")], body) }
            }),
        )
    }
}

/// The stats module, as the generated `modules.rs` expects.
#[must_use]
pub const fn module() -> StatsModule {
    StatsModule
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use quack_service::test_harness::test_context;
    use quack_service::assemble;
    use tower::ServiceExt;

    #[tokio::test]
    async fn stats_endpoint_matches_registry_values() {
        let (ctx, _) = test_context();
        let rx = ctx.stats.register("rx_packets");
        let tx = ctx.stats.register("tx_packets");
        rx.add(5);
        tx.inc();
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(StatsModule)];
        let app = assemble(&mods, &ctx).unwrap();

        let resp = app
            .oneshot(Request::get("/_quack/stats").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[CONTENT_TYPE], "application/json");
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(body, r#"{"rx_packets":5,"tx_packets":1}"#);
        assert_eq!(body, render_json(&ctx.stats).as_bytes());
    }

    #[test]
    fn empty_registry_and_escaping() {
        let r = StatsRegistry::new();
        assert_eq!(render_json(&r), "{}");
        r.register("a\"b").add(2);
        assert_eq!(render_json(&r), r#"{"a\"b":2}"#);
    }
}
