//! `ServiceModule` trait, `ModuleContext`, and mount validation.
//!
//! Modules depend only on this crate, axum, and tokio, so they build and test
//! on a Linux host without the ``Kernel_Runtime``. [`test_harness`] provides a
//! [`ModuleContext`] with a fake clock for that purpose.
use std::sync::Arc;

use axum::Router;
use quack_log::Logger;
use quack_counters::StatsRegistry;

/// Monotonic time source, in microseconds since boot.
pub trait Clock: Send + Sync {
    /// Returns the current monotonic time in microseconds.
    fn now_micros(&self) -> u64;
}

/// Resources the platform gives to each module.
#[derive(Clone, Debug)]
pub struct ModuleContext {
    /// Monotonic clock.
    pub clock: Arc<dyn Clock>,
    /// QUACK logging facility (`Logger` is not `Clone`, so it is shared by reference).
    pub log: &'static Logger,
    /// Handle to the Executor, used to spawn tasks.
    pub spawner: tokio::runtime::Handle,
    /// Shared counter registry.
    pub stats: StatsRegistry,
}

impl core::fmt::Debug for dyn Clock {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("dyn Clock")
    }
}

/// A linked-in web service mounted at a path prefix.
pub trait ServiceModule: Send + Sync + 'static {
    /// Module name, used in error messages.
    fn name(&self) -> &'static str;
    /// `"/"` or `"/prefix"`, with no trailing slash except for the root.
    fn mount_path(&self) -> &'static str;
    /// Builds the module's router. Routes are relative to the mount path.
    fn router(&self, ctx: &ModuleContext) -> Router;
}

/// A module served at the mount path from `quack.toml` instead of its own default.
/// The generated `modules.rs` wraps every configured module in one.
#[derive(Debug, Clone, Copy)]
pub struct Mounted<M> {
    inner: M,
    mount: &'static str,
}

impl<M: ServiceModule> Mounted<M> {
    /// Serves `inner` at `mount`.
    #[must_use]
    pub const fn new(inner: M, mount: &'static str) -> Self {
        Self { inner, mount }
    }
}

impl<M: ServiceModule> ServiceModule for Mounted<M> {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn mount_path(&self) -> &'static str {
        self.mount
    }
    fn router(&self, ctx: &ModuleContext) -> Router {
        self.inner.router(ctx)
    }
}

/// Mount validation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountError {
    /// Two modules have equal prefixes, or one is a path-segment prefix of the other.
    Overlap {
        /// Name of the first module.
        a: String,
        /// Name of the second module.
        b: String,
    },
    /// A module's mount path is malformed.
    Invalid {
        /// Name of the offending module.
        module: String,
        /// Why the path is rejected.
        reason: &'static str,
    },
}

impl core::fmt::Display for MountError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Overlap { a, b } => write!(f, "modules `{a}` and `{b}` have overlapping mount paths"),
            Self::Invalid { module, reason } => write!(f, "module `{module}` has an invalid mount path: {reason}"),
        }
    }
}

impl std::error::Error for MountError {}

fn check_prefix(prefix: &str) -> Result<(), &'static str> {
    if prefix == "/" {
        return Ok(());
    }
    if !prefix.starts_with('/') {
        return Err("must start with `/`");
    }
    if prefix.ends_with('/') {
        return Err("must not end with `/` unless it is the root");
    }
    if prefix[1..].split('/').any(str::is_empty) {
        return Err("contains an empty segment");
    }
    if prefix.contains(['{', '}', '*', '?', '#']) {
        return Err("contains a reserved character");
    }
    Ok(())
}

/// True when the prefixes are equal or one is a path-segment prefix of the other.
///
/// The root `/` is a catch-all. It overlaps another `/`, and it does not overlap a
/// more specific sibling such as `/_quack`. [`assemble`] nests those siblings first
/// so the root module cannot swallow them.
fn overlaps(a: &str, b: &str) -> bool {
    if a == "/" || b == "/" {
        return a == b;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    long == short || long.strip_prefix(short).is_some_and(|rest| rest.starts_with('/'))
}

/// Validates `(name, prefix)` pairs. Reports malformed prefixes first, then
/// the first overlapping pair in input order.
///
/// # Errors
/// Returns [`MountError::Invalid`] for a malformed prefix and
/// [`MountError::Overlap`] naming both modules for an overlapping pair.
pub fn validate_mounts(mods: &[(&str, &str)]) -> Result<(), MountError> {
    for (name, prefix) in mods {
        check_prefix(prefix).map_err(|reason| MountError::Invalid { module: (*name).into(), reason })?;
    }
    for (i, (na, pa)) in mods.iter().enumerate() {
        for (nb, pb) in &mods[i + 1..] {
            if overlaps(pa, pb) {
                return Err(MountError::Overlap { a: (*na).into(), b: (*nb).into() });
            }
        }
    }
    Ok(())
}

/// Builds the ``Service_Router`` by nesting each module at its prefix. Unmatched
/// paths get axum's default 404 fallback. A root module is merged, since axum
/// cannot nest at `/`. Non-root mounts are applied first so a root fallback
/// cannot swallow a sibling such as `/_quack`.
///
/// # Errors
/// Returns the [`MountError`] from [`validate_mounts`] (defensive boot-time check).
pub fn assemble(mods: &[Box<dyn ServiceModule>], ctx: &ModuleContext) -> Result<Router, MountError> {
    let pairs: Vec<(&str, &str)> = mods.iter().map(|m| (m.name(), m.mount_path())).collect();
    validate_mounts(&pairs)?;
    let mut app = Router::new();
    let mut root = None;
    for m in mods {
        let r = m.router(ctx);
        let p = m.mount_path();
        if p == "/" {
            root = Some(r);
        } else {
            // `nest` matches `<p>` and `<p>/<rest>` but not `<p>/`; route that to the
            // module as `/` so directory requests reach it (Requirement 9.5).
            app = app
                .route_service(&format!("{p}/"), tower::ServiceExt::map_request(r.clone(), to_module_root))
                .nest(p, r);
        }
    }
    if let Some(r) = root {
        app = app.merge(r);
    }
    Ok(app)
}

/// Rewrites a request for `<prefix>/` to the module-relative `/`, keeping the query.
fn to_module_root(mut req: axum::extract::Request) -> axum::extract::Request {
    let pq = match req.uri().query() {
        Some(q) => format!("/?{q}"),
        None => "/".to_owned(),
    };
    if let Ok(uri) = pq.parse() {
        *req.uri_mut() = uri;
    }
    req
}

/// Host-side helpers for unit-testing modules without the ``Kernel_Runtime``.
pub mod test_harness {
    use super::{Arc, Clock, ModuleContext};
    use core::sync::atomic::{AtomicU64, Ordering};
    use quack_log::{ConsoleSink, Level, LogClock, Logger};
    use quack_counters::StatsRegistry;

    /// A manually advanced clock.
    #[derive(Debug, Default)]
    pub struct FakeClock(AtomicU64);

    impl FakeClock {
        /// Creates a clock at time zero.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }
        /// Sets the current time in microseconds.
        pub fn set_micros(&self, t: u64) {
            self.0.store(t, Ordering::Relaxed);
        }
        /// Advances the time by `d` microseconds.
        pub fn advance_micros(&self, d: u64) {
            self.0.fetch_add(d, Ordering::Relaxed);
        }
    }

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl LogClock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    struct NullSink;
    impl ConsoleSink for NullSink {
        fn write_str(&self, _line: &str) {}
    }

    /// Builds a context with a fake clock, a discarding logger, and a fresh
    /// stats registry. Must be called inside a tokio runtime (for the spawner handle).
    ///
    /// The logger and its clock are leaked, which is fine for tests.
    ///
    /// # Panics
    /// Panics when called outside a tokio runtime.
    #[must_use]
    pub fn test_context() -> (ModuleContext, Arc<FakeClock>) {
        let clock = Arc::new(FakeClock::new());
        let log_clock: &'static FakeClock = Box::leak(Box::new(FakeClock::new()));
        let sink: &'static NullSink = &NullSink;
        let log: &'static Logger = Box::leak(Box::new(Logger::new(sink, log_clock, Level::Debug, 1000)));
        let ctx = ModuleContext {
            clock: clock.clone(),
            log,
            spawner: tokio::runtime::Handle::current(),
            stats: StatsRegistry::new(),
        };
        (ctx, clock)
    }
}

#[cfg(test)]
mod tests {
    use super::test_harness::test_context;
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    struct M(&'static str, &'static str);
    impl ServiceModule for M {
        fn name(&self) -> &'static str {
            self.0
        }
        fn mount_path(&self) -> &'static str {
            self.1
        }
        fn router(&self, ctx: &ModuleContext) -> Router {
            let name = self.0;
            let t = ctx.clock.now_micros();
            Router::new().route("/x", get(move || async move { format!("{name}@{t}") }))
        }
    }

    async fn status(app: &Router, path: &str) -> StatusCode {
        app.clone().oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap().status()
    }

    #[test]
    fn overlap_rules() {
        assert!(validate_mounts(&[("a", "/a"), ("b", "/ab")]).is_ok());
        assert_eq!(
            validate_mounts(&[("a", "/a"), ("b", "/a/b")]),
            Err(MountError::Overlap { a: "a".into(), b: "b".into() })
        );
        assert!(validate_mounts(&[("a", "/a"), ("b", "/a")]).is_err());
        assert!(validate_mounts(&[("r", "/"), ("b", "/b")]).is_ok());
        assert!(validate_mounts(&[("r", "/"), ("s", "/_quack")]).is_ok());
        assert!(validate_mounts(&[("r", "/"), ("s", "/")]).is_err());
        assert!(validate_mounts(&[("r", "/")]).is_ok());
        assert!(matches!(validate_mounts(&[("a", "/a/")]), Err(MountError::Invalid { .. })));
        assert!(matches!(validate_mounts(&[("a", "a")]), Err(MountError::Invalid { .. })));
    }

    #[tokio::test]
    async fn assemble_routes_by_prefix_and_404s() {
        let (ctx, clock) = test_context();
        clock.set_micros(7);
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(M("a", "/a")), Box::new(M("b", "/b/c"))];
        let app = assemble(&mods, &ctx).unwrap();
        assert_eq!(status(&app, "/a/x").await, StatusCode::OK);
        assert_eq!(status(&app, "/b/c/x").await, StatusCode::OK);
        assert_eq!(status(&app, "/b/x").await, StatusCode::NOT_FOUND);
        assert_eq!(status(&app, "/zzz").await, StatusCode::NOT_FOUND);
    }

    /// Module answering every path with the path and query it sees.
    struct Echo;
    impl ServiceModule for Echo {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn mount_path(&self) -> &'static str {
            "/site"
        }
        fn router(&self, _: &ModuleContext) -> Router {
            Router::new().fallback(|uri: axum::http::Uri| async move { uri.to_string() })
        }
    }

    #[tokio::test]
    async fn prefix_with_trailing_slash_reaches_module_root() {
        let (ctx, _) = test_context();
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(Echo)];
        let app = assemble(&mods, &ctx).unwrap();
        for (path, seen) in [("/site/", "/"), ("/site/?a=1", "/?a=1"), ("/site", "/"), ("/site/d/", "/d/")] {
            let resp = app.clone().oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], seen.as_bytes(), "{path}");
        }
        assert_eq!(status(&app, "/sitex/").await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn assemble_rejects_overlap_and_supports_sole_root() {
        let (ctx, _) = test_context();
        let bad: Vec<Box<dyn ServiceModule>> = vec![Box::new(M("a", "/a")), Box::new(M("b", "/a/b"))];
        assert!(assemble(&bad, &ctx).is_err());
        let root: Vec<Box<dyn ServiceModule>> = vec![Box::new(M("r", "/"))];
        let app = assemble(&root, &ctx).unwrap();
        assert_eq!(status(&app, "/x").await, StatusCode::OK);
        assert_eq!(status(&app, "/y").await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn root_mount_coexists_with_sibling_prefix() {
        let (ctx, _) = test_context();
        let mods: Vec<Box<dyn ServiceModule>> = vec![Box::new(M("r", "/")), Box::new(M("s", "/_quack"))];
        let app = assemble(&mods, &ctx).unwrap();
        assert_eq!(status(&app, "/x").await, StatusCode::OK);
        assert_eq!(status(&app, "/_quack/x").await, StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(Request::get("/_quack/x").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"s@0");
        assert_eq!(status(&app, "/y").await, StatusCode::NOT_FOUND);
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        fn segs(p: &str) -> Vec<&str> {
            p.split('/').filter(|s| !s.is_empty()).collect()
        }
        fn prefix_strategy() -> impl Strategy<Value = String> {
            // Small alphabet and shallow depth so overlaps occur often; includes the root.
            prop::collection::vec(prop::sample::select(vec!["a", "ab", "b"]), 0..4)
                .prop_map(|v| if v.is_empty() { "/".to_string() } else { format!("/{}", v.join("/")) })
        }

        fn path_strategy() -> impl Strategy<Value = String> {
            prop::collection::vec(prop::sample::select(vec!["a", "ab", "b", "x"]), 0..6)
                .prop_map(|v| format!("/{}", v.join("/")))
        }

        /// Keeps each prefix only if it does not overlap one already kept.
        fn non_overlapping(prefixes: Vec<String>) -> Vec<String> {
            let mut kept: Vec<String> = Vec::new();
            for p in prefixes {
                if kept.iter().all(|k| !overlaps(k, &p)) {
                    kept.push(p);
                }
            }
            kept
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]

            /// **Validates: Requirements 10.3, 10.5**
            #[test]
            fn routing_by_prefix(
                prefixes in prop::collection::vec(prefix_strategy(), 0..5),
                paths in prop::collection::vec(path_strategy(), 1..8),
            ) {
                let prefixes = non_overlapping(prefixes);
                // Leak names: `ServiceModule::name` needs `&'static str`.
                let mods: Vec<Box<dyn ServiceModule>> = prefixes
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let name: &'static str = Box::leak(format!("m{i}").into_boxed_str());
                        let mount: &'static str = Box::leak(p.clone().into_boxed_str());
                        Box::new(M(name, mount)) as Box<dyn ServiceModule>
                    })
                    .collect();
                let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
                rt.block_on(async {
                    let (ctx, _) = test_context();
                    let app = assemble(&mods, &ctx).unwrap();
                    for path in &paths {
                        let ps = segs(path);
                        // The test module serves only `<prefix>/x`.
                        let owner = prefixes.iter().position(|p| {
                            let s = segs(p);
                            ps.len() == s.len() + 1 && ps[..s.len()] == s[..] && ps[s.len()] == "x"
                        });
                        let resp = app
                            .clone()
                            .oneshot(Request::get(path.as_str()).body(Body::empty()).unwrap())
                            .await
                            .unwrap();
                        if let Some(i) = owner {
                            prop_assert_eq!(resp.status(), StatusCode::OK);
                            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
                            // Body is `<name>@<time>`; only the owning module may answer.
                            let text = String::from_utf8(body.to_vec()).unwrap();
                            prop_assert_eq!(text, format!("m{i}@0"));
                        } else {
                            prop_assert_eq!(resp.status(), StatusCode::NOT_FOUND);
                        }
                    }
                    Ok(())
                })?;
            }

            /// **Validates: Requirements 10.4**
            #[test]
            fn mount_overlap_detection(prefixes in prop::collection::vec(prefix_strategy(), 0..6)) {
                let names: Vec<String> = (0..prefixes.len()).map(|i| format!("m{i}")).collect();
                let mods: Vec<(&str, &str)> =
                    names.iter().map(String::as_str).zip(prefixes.iter().map(String::as_str)).collect();
                let pair_overlaps = |i: usize, j: usize| {
                    let (a, b) = (&prefixes[i], &prefixes[j]);
                    if a == "/" || b == "/" {
                        return a == b;
                    }
                    let (a, b) = (segs(a), segs(b));
                    let n = a.len().min(b.len());
                    a[..n] == b[..n]
                };
                let any_overlap = (0..mods.len()).any(|i| (i + 1..mods.len()).any(|j| pair_overlaps(i, j)));
                match validate_mounts(&mods) {
                    Ok(()) => prop_assert!(!any_overlap),
                    Err(MountError::Overlap { a, b }) => {
                        prop_assert!(any_overlap);
                        let i = names.iter().position(|n| *n == a).unwrap();
                        let j = names.iter().position(|n| *n == b).unwrap();
                        prop_assert!(i != j);
                        prop_assert!(pair_overlaps(i, j));
                    }
                    Err(e) => prop_assert!(false, "unexpected error {e:?}"),
                }
            }
        }
    }
}
