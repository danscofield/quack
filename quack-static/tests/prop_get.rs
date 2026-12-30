//! Property 20: GET returns the resource.
//!
//! **Validates: Requirements 11.4, 11.5**
use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use quack_static::{Resource, StaticStore, static_router};
use tower::ServiceExt;

fn leak<T>(v: T) -> &'static T {
    Box::leak(Box::new(v))
}

/// Builds a leaked, sorted, unique store. `dirs` get an `index.html` too.
fn build(files: &BTreeMap<String, Vec<u8>>, dirs: &[String]) -> StaticStore {
    let mut all: BTreeMap<String, Vec<u8>> = files.clone();
    for d in dirs {
        all.insert(
            format!("/{d}/index.html"),
            format!("index of {d}").into_bytes(),
        );
    }
    let table: Vec<Resource> = all
        .into_iter()
        .map(|(p, b)| {
            let etag: &'static str =
                Box::leak(format!("\"{:x}\"", b.len() ^ p.len()).into_boxed_str());
            Resource {
                path: Box::leak(p.into_boxed_str()),
                content_type: "application/x-test",
                etag,
                body: Box::leak(b.into_boxed_slice()),
                encodings: &[],
            }
        })
        .collect();
    StaticStore {
        resources: leak(table).as_slice(),
    }
}

async fn get(store: StaticStore, path: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::builder().uri(path).body(Body::empty()).unwrap();
    let resp = static_router(store).oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, usize::MAX).await.unwrap().to_vec(),
    )
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

fn segment() -> impl Strategy<Value = String> {
    "[a-z0-9_-]{1,8}"
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn get_returns_resource(
        names in proptest::collection::btree_map(
            (segment(), segment()).prop_map(|(d, f)| format!("/{d}/{f}.bin")),
            proptest::collection::vec(any::<u8>(), 0..64),
            1..8,
        ),
        dirs in proptest::collection::vec(segment().prop_map(|d| format!("idx-{d}")), 0..4),
    ) {
        let store = build(&names, &dirs);
        let rt = rt();
        for r in store.resources {
            let (status, headers, body) = rt.block_on(get(store, r.path));
            prop_assert_eq!(status, StatusCode::OK);
            prop_assert_eq!(&body[..], r.body);
            prop_assert_eq!(headers[header::CONTENT_TYPE].to_str().unwrap(), r.content_type);
            prop_assert_eq!(headers[header::ETAG].to_str().unwrap(), r.etag);
        }
        for d in &dirs {
            let idx = store.lookup(&format!("/{d}/index.html")).unwrap();
            let (status, headers, body) = rt.block_on(get(store, &format!("/{d}/")));
            prop_assert_eq!(status, StatusCode::OK);
            prop_assert_eq!(&body[..], idx.body);
            prop_assert_eq!(headers[header::CONTENT_TYPE].to_str().unwrap(), idx.content_type);
            prop_assert_eq!(headers[header::ETAG].to_str().unwrap(), idx.etag);
            let (status, headers, body) = rt.block_on(get(store, &format!("/{d}")));
            prop_assert_eq!(status, StatusCode::OK);
            prop_assert_eq!(&body[..], idx.body);
            prop_assert_eq!(headers[header::ETAG].to_str().unwrap(), idx.etag);
        }
    }
}
