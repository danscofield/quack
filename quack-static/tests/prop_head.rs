//! Property 21: HEAD matches GET.
//!
//! **Validates: Requirements 11.6**
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use proptest::prelude::*;
use quack_static::{Encoding, Resource, StaticStore, static_router};
use tower::ServiceExt;

type Response3 = (StatusCode, Vec<(String, Vec<u8>)>, Vec<u8>);

fn leak<T: ?Sized>(b: Box<T>) -> &'static T {
    Box::leak(b)
}

fn run(
    store: StaticStore,
    method: Method,
    path: &str,
    hdrs: &[(&str, String)],
) -> Response3 {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in hdrs {
            b = b.header(*k, v.as_str());
        }
        let resp = static_router(store)
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let mut h: Vec<(String, Vec<u8>)> = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().to_vec()))
            .collect();
        h.sort();
        let body = to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, h, body)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn head_matches_get(
        body in proptest::collection::vec(any::<u8>(), 0..64),
        gz in proptest::collection::vec(any::<u8>(), 1..32),
        br in proptest::collection::vec(any::<u8>(), 1..32),
        with_enc in any::<bool>(),
        name in "[a-z0-9]{1,8}",
        hit in any::<bool>(),
        dir in any::<bool>(),
        accept in prop::sample::select(vec!["", "gzip", "br", "gzip, br", "br;q=0, gzip", "identity", "*"]),
        inm in prop::option::of(prop::sample::select(vec!["\"e1\"", "\"other\"", "*"])),
        range in prop::option::of(prop::sample::select(vec!["bytes=0-0", "bytes=1-", "bytes=-2", "bytes=99-100", "bogus"])),
    ) {
        let path: &'static str = leak(format!("/{name}.txt").into_boxed_str());
        let encodings: &'static [(Encoding, &'static [u8])] = if with_enc {
            leak(vec![(Encoding::Gzip, leak(gz.into_boxed_slice())), (Encoding::Brotli, leak(br.into_boxed_slice()))].into_boxed_slice())
        } else {
            &[]
        };
        let table: &'static [Resource] = leak(vec![Resource {
            path,
            content_type: "text/plain",
            etag: "\"e1\"",
            body: leak(body.into_boxed_slice()),
            encodings,
        }].into_boxed_slice());
        let store = StaticStore { resources: table };
        let req_path = if hit { path.to_owned() } else if dir { format!("/{name}/") } else { format!("/{name}.missing") };

        let mut hdrs: Vec<(&str, String)> = vec![(header::ACCEPT_ENCODING.as_str(), accept.to_owned())];
        if let Some(v) = inm { hdrs.push((header::IF_NONE_MATCH.as_str(), v.to_owned())); }
        if let Some(v) = range { hdrs.push((header::RANGE.as_str(), v.to_owned())); }

        let (gs, gh, _gb) = run(store, Method::GET, &req_path, &hdrs);
        let (hs, hh, hb) = run(store, Method::HEAD, &req_path, &hdrs);
        prop_assert_eq!(gs, hs);
        prop_assert_eq!(gh, hh);
        prop_assert!(hb.is_empty());
    }
}
