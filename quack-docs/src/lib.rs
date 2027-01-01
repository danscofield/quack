//! Example service module that serves the documentation site in `docs/site`.
//!
//! The files are compiled into the image. `GET /` returns `index.html`, and
//! `/styles.css` and `/app.js` return those assets. The page uses relative
//! asset links, so it works when this module is mounted at `/`.
use axum::Router;
use quack_service::{ModuleContext, ServiceModule};
use quack_static::{Resource, StaticStore, static_router};

/// Default mount path of the documentation site.
pub const MOUNT_PATH: &str = "/";

const INDEX_HTML: &[u8] = include_bytes!("../../docs/site/index.html");
const STYLES_CSS: &[u8] = include_bytes!("../../docs/site/styles.css");
const APP_JS: &[u8] = include_bytes!("../../docs/site/app.js");
const README_MD: &[u8] = include_bytes!("../../docs/site/README.md");

/// Embedded site files, sorted by path for [`StaticStore::lookup`].
static RESOURCES: [Resource; 4] = [
    Resource {
        path: "/README.md",
        content_type: "text/markdown; charset=utf-8",
        etag: "\"docs-readme\"",
        body: README_MD,
        encodings: &[],
    },
    Resource {
        path: "/app.js",
        content_type: "text/javascript; charset=utf-8",
        etag: "\"docs-app\"",
        body: APP_JS,
        encodings: &[],
    },
    Resource {
        path: "/index.html",
        content_type: "text/html; charset=utf-8",
        etag: "\"docs-index\"",
        body: INDEX_HTML,
        encodings: &[],
    },
    Resource {
        path: "/styles.css",
        content_type: "text/css; charset=utf-8",
        etag: "\"docs-css\"",
        body: STYLES_CSS,
        encodings: &[],
    },
];

/// Store of the documentation site files.
pub static STORE: StaticStore = StaticStore {
    resources: &RESOURCES,
};

/// The documentation-site `ServiceModule`.
#[derive(Clone, Copy, Debug, Default)]
pub struct DocsModule;

impl ServiceModule for DocsModule {
    fn name(&self) -> &'static str {
        "docs"
    }

    fn mount_path(&self) -> &'static str {
        MOUNT_PATH
    }

    fn router(&self, _ctx: &ModuleContext) -> Router {
        static_router(STORE)
    }
}

/// The documentation-site module, as the generated `modules.rs` expects.
#[must_use]
pub const fn module() -> DocsModule {
    DocsModule
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use quack_service::assemble;
    use quack_service::test_harness::test_context;
    use quack_stats::StatsModule;
    use tower::ServiceExt;

    async fn get(app: Router, path: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let resp = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        (status, headers, body.to_vec())
    }

    #[tokio::test]
    async fn serves_index_css_and_js_at_root() {
        let (ctx, _) = test_context();
        let m = module();
        assert_eq!((m.name(), m.mount_path()), ("docs", "/"));
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(m)];
        let app = assemble(&mods, &ctx).unwrap();

        let (status, headers, body) = get(app.clone(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let html = String::from_utf8(body).unwrap();
        assert!(html.contains("QUACK: Nitro-compatible HTTP3 Unikernel"));
        assert_eq!(html.as_bytes(), INDEX_HTML);

        let (status, headers, body) = get(app.clone(), "/styles.css").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert_eq!(body, STYLES_CSS);

        let (status, headers, body) = get(app, "/app.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(body, APP_JS);
    }

    #[tokio::test]
    async fn root_docs_do_not_swallow_stats() {
        let (ctx, _) = test_context();
        ctx.stats.register("rx_packets").add(3);
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(module()), Box::new(StatsModule)];
        let app = assemble(&mods, &ctx).unwrap();

        let (status, _, body) = get(app.clone(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, INDEX_HTML);

        let (status, headers, body) = get(app.clone(), "/_quack/stats").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(body, br#"{"rx_packets":3}"#);

        let (status, _, body) = get(app, "/styles.css").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, STYLES_CSS);
    }
}
