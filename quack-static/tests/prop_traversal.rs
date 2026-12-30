//! Property 24: Unknown paths and traversal.
//!
//! **Validates: Requirements 11.9, 11.10**
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use proptest::prelude::*;
use quack_static::{Resource, StaticStore, static_router};
use tower::ServiceExt;

const fn res(path: &'static str) -> Resource {
    Resource {
        path,
        content_type: "text/plain",
        etag: "\"x\"",
        body: b"SECRET",
        encodings: &[],
    }
}

static TABLE: [Resource; 5] = [
    res("/a b.txt"),
    res("/dir/index.html"),
    res("/dir/z.txt"),
    res("/index.html"),
    res("/z.txt"),
];
const STORE: StaticStore = StaticStore { resources: &TABLE };

/// Independent oracle: decode once, reject dot segments/NUL/backslash, map a
/// trailing slash to `index.html`, then look up in the table.
fn oracle(path: &str) -> Option<&'static str> {
    let b = path.as_bytes();
    let mut d = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            d.push(u8::try_from(h * 16 + l).unwrap());
            i += 3;
        } else {
            d.push(b[i]);
            i += 1;
        }
    }
    if d.contains(&0) || d.contains(&b'\\') || d.split(|&c| c == b'/').any(|s| s == b"." || s == b"..") {
        return None;
    }
    if d.last() == Some(&b'/') {
        d.extend_from_slice(b"index.html");
    }
    TABLE.iter().find(|r| r.path.as_bytes() == d).map(|r| r.path)
}

fn get(path: &str) -> (StatusCode, Vec<u8>) {
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(async {
        let r = static_router(STORE)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = r.status();
        (status, to_bytes(r.into_body(), 1 << 16).await.unwrap().to_vec())
    })
}

fn dot_segment() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        ".", "..", "%2e", "%2E", "%2e%2e", "%2E%2E", ".%2e", "%2e.", "..%2fz.txt", "..%5cz.txt",
    ])
}

fn plain_segment() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["a%20b.txt", "dir", "z.txt", "index.html", "x", "..."])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Any path with a `.`/`..` segment (raw or encoded), NUL, or backslash is 404 with no body.
    #[test]
    fn traversal_is_404(
        before in prop::collection::vec(plain_segment(), 0..3),
        dots in dot_segment(),
        after in prop::collection::vec(plain_segment(), 0..3),
        trailing in any::<bool>(),
    ) {
        let mut segs: Vec<&str> = before;
        segs.push(dots);
        segs.extend(after);
        let mut path = format!("/{}", segs.join("/"));
        if trailing { path.push('/'); }
        prop_assert!(STORE.lookup(&path).is_none(), "{path}");
        let (status, body) = get(&path);
        prop_assert_eq!(status, StatusCode::NOT_FOUND, "{}", path);
        prop_assert!(body.is_empty());
    }

    /// For arbitrary paths, a Resource resolves only when the single-decoded path
    /// names it (or its directory index); everything else is 404 with no body.
    #[test]
    fn unknown_paths_are_404(path in "/[a-zA-Z0-9._%/-]{0,24}") {
        let expected = oracle(&path);
        prop_assert_eq!(STORE.lookup(&path).map(|r| r.path), expected, "{}", path);
        let (status, body) = get(&path);
        if expected.is_some() {
            prop_assert_eq!(status, StatusCode::OK);
        } else {
            prop_assert_eq!(status, StatusCode::NOT_FOUND, "{}", path);
            prop_assert!(body.is_empty());
        }
    }
}
