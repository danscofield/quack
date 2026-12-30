//! Property 25: Method restriction.
//!
//! **Validates: Requirements 11.11**
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use proptest::prelude::*;
use quack_static::{Resource, StaticStore, static_router};
use tower::ServiceExt;

static TABLE: [Resource; 1] = [Resource {
    path: "/a.txt",
    content_type: "text/plain",
    etag: "\"e1\"",
    body: b"hello",
    encodings: &[],
}];

fn method_strategy() -> impl Strategy<Value = Method> {
    prop_oneof![
        prop::sample::select(vec![
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
            Method::OPTIONS,
            Method::TRACE,
            Method::CONNECT,
        ]),
        "[A-Z]{1,10}"
            .prop_filter("not GET/HEAD", |m| m != "GET" && m != "HEAD")
            .prop_map(|m| Method::from_bytes(m.as_bytes()).unwrap()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn non_get_head_is_405_with_allow(
        method in method_strategy(),
        hit in any::<bool>(),
        name in "[a-z0-9]{1,8}",
    ) {
        let path = if hit { "/a.txt".to_owned() } else { format!("/{name}.missing") };
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let resp = rt.block_on(async {
            static_router(StaticStore { resources: &TABLE })
                .oneshot(Request::builder().method(method).uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
        });
        prop_assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        let allow = resp.headers()[header::ALLOW].to_str().unwrap().to_owned();
        let mut items: Vec<&str> = allow.split(',').map(str::trim).collect();
        items.sort_unstable();
        prop_assert_eq!(items, vec!["GET", "HEAD"]);
    }
}
