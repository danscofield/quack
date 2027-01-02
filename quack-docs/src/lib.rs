//! Example service module that serves the documentation site in `docs/site`.
//!
//! `build.rs` compiles every file under `docs/site` into the image. `GET /` returns
//! `index.html`, and every other file is served at its path below `docs/site`
//! (for example `/architecture/heap.html`). Pages link to each other with relative
//! links, so the site works when this module is mounted at `/` and when the files
//! are opened straight from disk.
use axum::Router;
use quack_service::{ModuleContext, ServiceModule};
use quack_static::{Resource, StaticStore, static_router};

/// Default mount path of the documentation site.
pub const MOUNT_PATH: &str = "/";

include!(concat!(env!("OUT_DIR"), "/site.rs"));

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
        let body = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        (status, headers, body.to_vec())
    }

    fn is_html(path: &str) -> bool {
        std::path::Path::new(path).extension().is_some_and(|e| e == "html")
    }

    fn body_of(path: &str) -> &'static [u8] {
        STORE.lookup(path).expect(path).body
    }

    #[test]
    fn resources_sorted_unique_and_typed() {
        assert!(RESOURCES.windows(2).all(|w| w[0].path < w[1].path));
        for r in &RESOURCES {
            assert!(r.path.starts_with('/'), "{}", r.path);
            assert!(!r.path.contains(' '), "{}", r.path);
            if is_html(r.path) {
                assert_eq!(r.content_type, "text/html; charset=utf-8", "{}", r.path);
            }
        }
        for page in ["/index.html", "/styles.css", "/architecture/index.html", "/performance.html"] {
            assert!(STORE.lookup(page).is_some(), "{page}");
        }
    }

    /// Every relative `href` and `src` in every page names an embedded file, and every
    /// `#fragment` names an `id` in the target page.
    #[test]
    fn internal_links_resolve() {
        for page in RESOURCES.iter().filter(|r| is_html(r.path)) {
            let html = std::str::from_utf8(page.body).unwrap();
            for link in links(html) {
                if link.contains("://") || link.starts_with("mailto:") {
                    continue;
                }
                let (file, frag) = link.split_once('#').unwrap_or((link, ""));
                let target = if file.is_empty() {
                    page.path.to_owned()
                } else {
                    resolve(page.path, file)
                };
                let res = STORE
                    .lookup(&target)
                    .unwrap_or_else(|| panic!("{}: broken link {link} ({target})", page.path));
                if !frag.is_empty() {
                    let body = std::str::from_utf8(res.body).unwrap();
                    assert!(
                        body.contains(&format!("id=\"{frag}\"")),
                        "{}: no id {frag} in {target}",
                        page.path
                    );
                }
            }
        }
    }

    /// Values of `href="..."` and `src="..."` attributes.
    fn links(html: &str) -> Vec<&str> {
        let mut out = Vec::new();
        for attr in ["href=\"", "src=\""] {
            let mut rest = html;
            while let Some(i) = rest.find(attr) {
                rest = &rest[i + attr.len()..];
                let end = rest.find('"').unwrap();
                out.push(&rest[..end]);
                rest = &rest[end..];
            }
        }
        out
    }

    /// Resolves a relative link against the page's URL path.
    fn resolve(page: &str, link: &str) -> String {
        if link.starts_with('/') {
            return link.to_owned();
        }
        let mut parts: Vec<&str> = page.split('/').collect();
        parts.pop();
        for seg in link.split('/') {
            match seg {
                ".." => {
                    parts.pop();
                }
                "." | "" => {}
                s => parts.push(s),
            }
        }
        let mut out = parts.join("/");
        if link.ends_with('/') {
            out.push('/');
        }
        out
    }

    #[tokio::test]
    async fn serves_pages_and_assets_at_root() {
        let (ctx, _) = test_context();
        let m = module();
        assert_eq!((m.name(), m.mount_path()), ("docs", "/"));
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(m)];
        let app = assemble(&mods, &ctx).unwrap();

        let (status, headers, body) = get(app.clone(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let html = String::from_utf8(body).unwrap();
        assert!(html.contains("<title>QUACK"));
        assert_eq!(html.as_bytes(), body_of("/index.html"));

        let (status, headers, body) = get(app.clone(), "/styles.css").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert_eq!(body, body_of("/styles.css"));

        for path in ["/architecture/", "/architecture", "/architecture/heap.html", "/guides/"] {
            let (status, headers, _) = get(app.clone(), path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8", "{path}");
        }

        let (status, _, _) = get(app, "/missing.html").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn root_docs_do_not_swallow_stats() {
        let (ctx, _) = test_context();
        ctx.stats.register("rx_packets").add(3);
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(module()), Box::new(StatsModule)];
        let app = assemble(&mods, &ctx).unwrap();

        let (status, _, body) = get(app.clone(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, body_of("/index.html"));

        let (status, headers, body) = get(app.clone(), "/_quack/stats").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(body, br#"{"rx_packets":3}"#);

        let (status, _, body) = get(app, "/styles.css").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, body_of("/styles.css"));
    }
}
