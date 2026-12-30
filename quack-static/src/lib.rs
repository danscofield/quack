//! Static content service module.
use core::cmp::Ordering;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, Method, Request, Response, StatusCode, header};

/// Precompressed body encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Gzip,
    Brotli,
}

/// One embedded file. The `StaticStore` table is sorted by `path`, unique.
#[derive(Debug)]
pub struct Resource {
    pub path: &'static str,
    pub content_type: &'static str,
    pub etag: &'static str,
    pub body: &'static [u8],
    pub encodings: &'static [(Encoding, &'static [u8])],
}

/// Read-only table of resources sorted by path.
#[derive(Debug, Clone, Copy)]
pub struct StaticStore {
    pub resources: &'static [Resource],
}

const INDEX: &[u8] = b"index.html";

/// Iterator that percent-decodes a path once. A `%` not followed by two hex
/// digits is kept literally.
#[derive(Clone)]
struct Decoded<'a> {
    bytes: &'a [u8],
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl Iterator for Decoded<'_> {
    type Item = u8;
    fn next(&mut self) -> Option<u8> {
        let (&first, rest) = self.bytes.split_first()?;
        if first == b'%'
            && let [h, l, tail @ ..] = rest
            && let (Some(h), Some(l)) = (hex(*h), hex(*l))
        {
            self.bytes = tail;
            return Some(h << 4 | l);
        }
        self.bytes = rest;
        Some(first)
    }
}

/// Returns `Some(ends_with_slash)` if the decoded path is acceptable.
fn validate(path: &str) -> Option<bool> {
    let mut seg_len = 0usize;
    let mut all_dots = true;
    let mut last = 0u8;
    for b in (Decoded {
        bytes: path.as_bytes(),
    }) {
        if b == 0 || b == b'\\' {
            return None;
        }
        if b == b'/' {
            if all_dots && (seg_len == 1 || seg_len == 2) {
                return None;
            }
            seg_len = 0;
            all_dots = true;
        } else {
            seg_len += 1;
            all_dots &= b == b'.';
        }
        last = b;
    }
    if all_dots && (seg_len == 1 || seg_len == 2) {
        return None;
    }
    Some(last == b'/')
}

impl StaticStore {
    /// Looks up a request path (percent-encoded, no query). The path is decoded
    /// once; paths with `.`/`..` segments, NUL, or backslash never match. A path
    /// ending in `/` resolves to its `index.html`; without the slash an
    /// exact resource match wins, otherwise `<path>/index.html` is tried.
    #[must_use]
    pub fn lookup(&self, path: &str) -> Option<&'static Resource> {
        let dir = validate(path)?;
        if path.is_empty() {
            return None;
        }
        let find = |suffix: &[u8]| {
            let key = Decoded {
                bytes: path.as_bytes(),
            }
            .chain(suffix.iter().copied());
            self.resources
                .binary_search_by(|r| r.path.bytes().cmp(key.clone()).then(Ordering::Equal))
                .ok()
                .map(|i| &self.resources[i])
        };
        if dir {
            find(INDEX)
        } else {
            find(&[]).or_else(|| find(b"/index.html"))
        }
    }
}
/// Builds the router serving `store`. Only GET and HEAD are allowed. Bodies are
/// `Bytes::from_static`, so Resource data is never copied into the heap.
pub fn static_router(store: StaticStore) -> Router {
    Router::new().fallback(move |req: Request<Body>| async move { respond(store, &req) })
}

/// The store served by [`module`]. The application registers the generated store with
/// [`set_store`] before building the router.
static REGISTERED: std::sync::OnceLock<StaticStore> = std::sync::OnceLock::new();

/// Registers the store that [`StaticModule`] serves. Only the first call has an effect;
/// returns false if a store was already registered.
pub fn set_store(store: StaticStore) -> bool {
    REGISTERED.set(store).is_ok()
}

/// The static content `ServiceModule`. It serves the store given to [`set_store`], or
/// nothing (every path is a 404) when none was registered.
#[derive(Clone, Copy, Debug)]
pub struct StaticModule {
    mount: &'static str,
}

impl StaticModule {
    /// Serves the registered store at `mount` (`"/"` or `"/prefix"`).
    #[must_use]
    pub const fn with_mount(mount: &'static str) -> Self {
        Self { mount }
    }
}

/// The static module mounted at `/`, as the generated `modules.rs` expects.
#[must_use]
pub const fn module() -> StaticModule {
    StaticModule::with_mount("/")
}

impl quack_service::ServiceModule for StaticModule {
    fn name(&self) -> &'static str {
        "static"
    }
    fn mount_path(&self) -> &'static str {
        self.mount
    }
    fn router(&self, _ctx: &quack_service::ModuleContext) -> Router {
        static_router(
            REGISTERED
                .get()
                .copied()
                .unwrap_or(StaticStore { resources: &[] }),
        )
    }
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = status;
    r
}

/// True if an `If-None-Match` value (`*` or a comma-separated tag list,
/// ignoring a weak `W/` prefix) matches `etag`.
fn etag_matches(value: &str, etag: &str) -> bool {
    value
        .split(',')
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == etag)
}

fn respond(store: StaticStore, req: &Request<Body>) -> Response<Body> {
    let head = req.method() == Method::HEAD;
    if !head && req.method() != Method::GET {
        let mut r = empty(StatusCode::METHOD_NOT_ALLOWED);
        r.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return r;
    }
    let Some(res) = store.lookup(req.uri().path()) else {
        return empty(StatusCode::NOT_FOUND);
    };
    let (Ok(etag), Ok(ctype)) = (
        HeaderValue::from_str(res.etag),
        HeaderValue::from_str(res.content_type),
    ) else {
        return empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let not_modified = req
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .any(|v| v.to_str().is_ok_and(|v| etag_matches(v, res.etag)));
    let (body, encoding) = select_encoding(res, req.headers());
    let mut r = if not_modified {
        empty(StatusCode::NOT_MODIFIED)
    } else {
        let range = single_header(req.headers(), header::RANGE).and_then(parse_range);
        let (status, slice, content_range) = match range.map(|r| r.resolve(body.len())) {
            Some(Resolved::Partial(s, e)) => (
                StatusCode::PARTIAL_CONTENT,
                &body[s..=e],
                Some(format!("bytes {s}-{e}/{}", body.len())),
            ),
            Some(Resolved::Unsatisfiable) => (
                StatusCode::RANGE_NOT_SATISFIABLE,
                &body[..0],
                Some(format!("bytes */{}", body.len())),
            ),
            None => (StatusCode::OK, body, None),
        };
        let unsat = status == StatusCode::RANGE_NOT_SATISFIABLE;
        let payload = if head || unsat {
            Body::empty()
        } else {
            Body::from(Bytes::from_static(slice))
        };
        let mut r = Response::new(payload);
        *r.status_mut() = status;
        let len = if unsat { 0 } else { slice.len() };
        r.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        if let Some(cr) = content_range
            && let Ok(v) = HeaderValue::from_str(&cr)
        {
            r.headers_mut().insert(header::CONTENT_RANGE, v);
        }
        r
    };
    let h = r.headers_mut();
    h.insert(header::ETAG, etag);
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if !res.encodings.is_empty() {
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if let Some(e) = encoding {
        h.insert(
            header::CONTENT_ENCODING,
            HeaderValue::from_static(e.token()),
        );
    }
    if !not_modified {
        h.insert(header::CONTENT_TYPE, ctype);
    }
    r
}

impl Encoding {
    const fn token(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Brotli => "br",
        }
    }
}

/// The value of a header that appears exactly once and is valid text.
fn single_header(h: &axum::http::HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut it = h.get_all(name).iter();
    let v = it.next()?;
    if it.next().is_some() {
        return None;
    }
    v.to_str().ok()
}

/// Parses a qvalue (`0`..`1` with up to three decimals) into thousandths.
fn parse_q(s: &str) -> Option<u32> {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let f = format!("{frac:0<3}").parse::<u32>().ok()?;
    match int {
        "0" => Some(f),
        "1" if f == 0 => Some(1000),
        _ => None,
    }
}

/// Quality the `Accept-Encoding` value assigns to `token` (explicit entry wins
/// over `*`). `None` when the coding is not mentioned.
fn quality(accept: &str, token: &str) -> Option<u32> {
    let mut star = None;
    let mut exact = None;
    for item in accept.split(',') {
        let mut parts = item.split(';').map(str::trim);
        let name = parts.next().unwrap_or("");
        let mut q = Some(1000);
        for p in parts {
            if let Some((k, v)) = p.split_once('=')
                && k.trim().eq_ignore_ascii_case("q")
            {
                q = parse_q(v.trim());
            }
        }
        let Some(q) = q else { continue };
        if name.eq_ignore_ascii_case(token) {
            exact = Some(q);
        } else if name == "*" {
            star = Some(q);
        }
    }
    exact.or(star)
}

/// Picks the body to serve: the stored encoding with the highest non-zero
/// quality (Brotli wins ties), else the identity body.
fn select_encoding(
    res: &'static Resource,
    headers: &axum::http::HeaderMap,
) -> (&'static [u8], Option<Encoding>) {
    let identity = (res.body, None);
    if res.encodings.is_empty() {
        return identity;
    }
    let mut accept = String::new();
    for v in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(v) = v.to_str() else { continue };
        accept.push_str(v);
        accept.push(',');
    }
    let mut best: Option<(u32, bool, &'static [u8], Encoding)> = None;
    for &(enc, bytes) in res.encodings {
        let Some(q) = quality(&accept, enc.token()).filter(|&q| q > 0) else {
            continue;
        };
        let key = (q, enc == Encoding::Brotli);
        if best.is_none_or(|(bq, bb, ..)| key > (bq, bb)) {
            best = Some((key.0, key.1, bytes, enc));
        }
    }
    best.map_or(identity, |(_, _, b, e)| (b, Some(e)))
}

/// A parsed single byte range, before it is resolved against a length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteRange {
    /// `first-` or `first-last`.
    From(u64, Option<u64>),
    /// `-n`.
    Suffix(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolved {
    /// Inclusive start and end offsets.
    Partial(usize, usize),
    Unsatisfiable,
}

impl ByteRange {
    fn resolve(self, len: usize) -> Resolved {
        let len64 = len as u64;
        let (s, e) = match self {
            Self::From(s, e) if s < len64 => (s, e.map_or(len64 - 1, |e| e.min(len64 - 1))),
            Self::Suffix(n) if n > 0 && len64 > 0 => (len64 - n.min(len64), len64 - 1),
            _ => return Resolved::Unsatisfiable,
        };
        match (usize::try_from(s), usize::try_from(e)) {
            (Ok(s), Ok(e)) => Resolved::Partial(s, e),
            _ => Resolved::Unsatisfiable,
        }
    }
}

/// Parses `bytes=first-last`, `bytes=first-`, or `bytes=-n`. Returns `None`
/// (header ignored) for anything else, including multiple ranges.
fn parse_range(value: &str) -> Option<ByteRange> {
    let spec = value.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (first, last) = spec.split_once('-')?;
    let (first, last) = (first.trim(), last.trim());
    let num = |s: &str| {
        (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())).then(|| s.parse::<u64>().ok())
    };
    match (first.is_empty(), last.is_empty()) {
        (true, true) => None,
        (true, false) => Some(ByteRange::Suffix(num(last)??)),
        (false, true) => Some(ByteRange::From(num(first)??, None)),
        (false, false) => {
            let (lo, hi) = (num(first)??, num(last)??);
            (lo <= hi).then_some(ByteRange::From(lo, Some(hi)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use tower::ServiceExt;

    const fn res(path: &'static str) -> Resource {
        Resource {
            path,
            content_type: "text/plain",
            etag: "\"x\"",
            body: b"x",
            encodings: &[],
        }
    }
    static TABLE: [Resource; 5] = [
        res("/a b.txt"),
        res("/dir/index.html"),
        res("/index.html"),
        res("/sub/%2e%2e"),
        res("/z.txt"),
    ];
    const STORE: StaticStore = StaticStore { resources: &TABLE };

    fn found(p: &str) -> Option<&'static str> {
        STORE.lookup(p).map(|r| r.path)
    }

    #[test]
    fn exact_and_decoded() {
        assert_eq!(found("/z.txt"), Some("/z.txt"));
        assert_eq!(found("/a%20b.txt"), Some("/a b.txt"));
        assert_eq!(found("/missing"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn directory_index() {
        assert_eq!(found("/"), Some("/index.html"));
        assert_eq!(found("/dir/"), Some("/dir/index.html"));
        assert_eq!(found("/dir"), Some("/dir/index.html"));
        assert_eq!(found("/nodir"), None);
    }

    #[test]
    fn rejects_dot_nul_backslash() {
        for p in [
            "/a/../z.txt",
            "/./z.txt",
            "/%2e%2e/z.txt",
            "/%2E/z.txt",
            "/a/%2e%2e",
            "/..",
            "/.",
            "/..%2fz.txt",
            "/z.txt%00",
            "/z%5c.txt",
            "/a\\b",
        ] {
            assert_eq!(found(p), None, "{p}");
        }
    }

    #[test]
    fn decoded_once() {
        // "%252e%252e" decodes once to "%2e%2e", a literal name, not "..".
        assert_eq!(found("/sub/%252e%252e"), Some("/sub/%2e%2e"));
        assert_eq!(found("/..."), None);
    }

    async fn send(method: &str, path: &str, inm: Option<&str>) -> Response<Body> {
        let mut b = Request::builder().method(method).uri(path);
        if let Some(v) = inm {
            b = b.header(header::IF_NONE_MATCH, v);
        }
        static_router(STORE)
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn get_head_404_405_304() {
        let r = send("GET", "/z.txt", None).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()[header::ETAG], "\"x\"");
        assert_eq!(r.headers()[header::CONTENT_TYPE], "text/plain");
        assert_eq!(r.headers()[header::ACCEPT_RANGES], "bytes");
        let get_headers = r.headers().clone();
        assert_eq!(&to_bytes(r.into_body(), 16).await.unwrap()[..], b"x");

        let r = send("GET", "/", None).await;
        assert_eq!(r.status(), 200);

        let r = send("HEAD", "/z.txt", None).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers(), &get_headers);
        assert!(to_bytes(r.into_body(), 16).await.unwrap().is_empty());

        assert_eq!(send("GET", "/nope", None).await.status(), 404);
        assert_eq!(send("GET", "/a/../z.txt", None).await.status(), 404);

        let r = send("POST", "/z.txt", None).await;
        assert_eq!(r.status(), 405);
        assert_eq!(r.headers()[header::ALLOW], "GET, HEAD");

        let r = send("GET", "/z.txt", Some("\"x\"")).await;
        assert_eq!(r.status(), 304);
        assert_eq!(r.headers()[header::ETAG], "\"x\"");
        assert!(to_bytes(r.into_body(), 16).await.unwrap().is_empty());
        assert_eq!(send("GET", "/z.txt", Some("\"y\"")).await.status(), 200);
    }

    static ENC: [Resource; 1] = [Resource {
        path: "/e.txt",
        content_type: "text/plain",
        etag: "\"e\"",
        body: b"0123456789",
        encodings: &[(Encoding::Gzip, b"GZ"), (Encoding::Brotli, b"BR")],
    }];

    async fn hdr(path: &str, h: &[(header::HeaderName, &str)]) -> Response<Body> {
        let mut b = Request::builder().uri(path);
        for (k, v) in h {
            b = b.header(k, *v);
        }
        static_router(StaticStore { resources: &ENC })
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn text(r: Response<Body>) -> Vec<u8> {
        to_bytes(r.into_body(), 64).await.unwrap().to_vec()
    }

    #[tokio::test]
    async fn ranges() {
        let r = hdr("/e.txt", &[(header::RANGE, "bytes=2-4")]).await;
        assert_eq!(r.status(), 206);
        assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes 2-4/10");
        assert_eq!(r.headers()[header::CONTENT_LENGTH], "3");
        assert_eq!(text(r).await, b"234");
        let r = hdr("/e.txt", &[(header::RANGE, "bytes=-3")]).await;
        assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes 7-9/10");
        let r = hdr("/e.txt", &[(header::RANGE, "bytes=8-99")]).await;
        assert_eq!(text(r).await, b"89");
        let r = hdr("/e.txt", &[(header::RANGE, "bytes=10-")]).await;
        assert_eq!(r.status(), 416);
        assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes */10");
        assert_eq!(r.headers()[header::ACCEPT_RANGES], "bytes");
        for bad in [
            "bytes=0-1,3-4",
            "bytes=5-2",
            "bytes=x-",
            "items=0-1",
            "bytes=-",
            "bytes=1",
        ] {
            let r = hdr("/e.txt", &[(header::RANGE, bad)]).await;
            assert_eq!(r.status(), 200, "{bad}");
            assert_eq!(text(r).await, b"0123456789");
        }
    }

    #[tokio::test]
    async fn encodings() {
        let r = hdr("/e.txt", &[]).await;
        assert!(r.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(r.headers()[header::VARY], "Accept-Encoding");
        assert_eq!(text(r).await, b"0123456789");
        let r = hdr("/e.txt", &[(header::ACCEPT_ENCODING, "gzip, br")]).await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "br");
        assert_eq!(text(r).await, b"BR");
        let r = hdr(
            "/e.txt",
            &[(header::ACCEPT_ENCODING, "br;q=0.1, gzip;q=0.8")],
        )
        .await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "gzip");
        let r = hdr("/e.txt", &[(header::ACCEPT_ENCODING, "br;q=0, gzip;q=0")]).await;
        assert!(r.headers().get(header::CONTENT_ENCODING).is_none());
        let r = hdr("/e.txt", &[(header::ACCEPT_ENCODING, "*;q=0, gzip")]).await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "gzip");
        // Range applies to the selected (compressed) body.
        let r = hdr(
            "/e.txt",
            &[
                (header::ACCEPT_ENCODING, "gzip"),
                (header::RANGE, "bytes=1-1"),
            ],
        )
        .await;
        assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes 1-1/2");
        assert_eq!(text(r).await, b"Z");
        // No Vary for resources without stored encodings.
        assert!(
            send("GET", "/z.txt", None)
                .await
                .headers()
                .get(header::VARY)
                .is_none()
        );
    }

    #[tokio::test]
    async fn module_serves_registered_store_at_root() {
        use quack_service::{ServiceModule, test_harness::test_context};
        let m = module();
        assert_eq!((m.name(), m.mount_path()), ("static", "/"));
        let (ctx, _) = test_context();
        // Nothing registered yet in this test binary (set_store is only called here).
        let empty = m.router(&ctx);
        let r = empty
            .oneshot(Request::get("/index.html").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert!(set_store(STORE));
        assert!(!set_store(STORE));
        let r = m
            .router(&ctx)
            .oneshot(Request::get("/z.txt").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }
}
