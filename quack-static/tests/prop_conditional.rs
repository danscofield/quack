//! Property 22: Conditional request.
//!
//! **Validates: Requirements 11.7**
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use quack_static::{Resource, StaticStore, static_router};
use tower::ServiceExt;

fn get(store: StaticStore, inm: &str) -> (StatusCode, Option<String>, Vec<u8>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let req = Request::get("/r.bin")
            .header(header::IF_NONE_MATCH, inm)
            .body(Body::empty())
            .unwrap();
        let r = static_router(store).oneshot(req).await.unwrap();
        let status = r.status();
        let etag = r
            .headers()
            .get(header::ETAG)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, etag, body)
    })
}

fn store(etag: String, body: Vec<u8>) -> StaticStore {
    let etag: &'static str = Box::leak(etag.into_boxed_str());
    let body: &'static [u8] = Box::leak(body.into_boxed_slice());
    let table: &'static [Resource] = Box::leak(Box::new([Resource {
        path: "/r.bin",
        content_type: "application/octet-stream",
        etag,
        body,
        encodings: &[],
    }]));
    StaticStore { resources: table }
}

fn tag() -> impl Strategy<Value = String> {
    "\"[A-Za-z0-9_-]{1,16}\""
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn matching_etag_gives_304_without_body(
        etag in tag(),
        body in proptest::collection::vec(any::<u8>(), 1..256),
        weak in any::<bool>(),
    ) {
        let inm = if weak { format!("W/{etag}") } else { etag.clone() };
        let (status, got_etag, got_body) = get(store(etag.clone(), body), &inm);
        prop_assert_eq!(status, StatusCode::NOT_MODIFIED);
        prop_assert_eq!(got_etag, Some(etag));
        prop_assert!(got_body.is_empty());
    }

    #[test]
    fn different_etag_gives_200_with_body(
        etag in tag(),
        other in tag(),
        body in proptest::collection::vec(any::<u8>(), 1..256),
    ) {
        prop_assume!(etag != other);
        let (status, _, got_body) = get(store(etag, body.clone()), &other);
        prop_assert_eq!(status, StatusCode::OK);
        prop_assert_eq!(got_body, body);
    }
}
