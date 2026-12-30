//! Feature: quack-unikernel, Property 23: Byte range.
//!
//! **Validates: Requirements 11.8**
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use quack_static::{Resource, StaticStore, static_router};
use tower::ServiceExt;

fn store(body: Vec<u8>) -> StaticStore {
    let body: &'static [u8] = Box::leak(body.into_boxed_slice());
    let table: &'static [Resource] = Box::leak(Box::new([Resource {
        path: "/f.bin",
        content_type: "application/octet-stream",
        etag: "\"e\"",
        body,
        encodings: &[],
    }]));
    StaticStore { resources: table }
}

/// Returns the range header value and the expected inclusive (start, end).
fn range_for(len: usize, kind: u8, a: usize, b: usize) -> (String, usize, usize) {
    let s = a % len;
    match kind % 3 {
        0 => {
            let e = s + b % (len - s);
            (format!("bytes={s}-{e}"), s, e)
        }
        // End beyond the length is clamped.
        1 => (format!("bytes={s}-{}", len + b), s, len - 1),
        2 => (format!("bytes={s}-"), s, len - 1),
        _ => unreachable!(),
    }
}

fn run(body: Vec<u8>, header_value: &str) -> (StatusCode, Option<String>, Vec<u8>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let req = Request::builder()
            .uri("/f.bin")
            .header(header::RANGE, header_value)
            .body(Body::empty())
            .unwrap();
        let resp = static_router(store(body)).oneshot(req).await.unwrap();
        let status = resp.status();
        let cr = resp
            .headers()
            .get(header::CONTENT_RANGE)
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, cr, bytes)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn satisfiable_range_returns_slice(
        body in proptest::collection::vec(any::<u8>(), 1..512),
        kind in 0u8..3,
        a in any::<usize>(),
        b in 0usize..1024,
        suffix in any::<bool>(),
    ) {
        let len = body.len();
        let (hv, s, e) = if suffix {
            let n = 1 + a % (len + 8);
            let n_eff = n.min(len);
            (format!("bytes=-{n}"), len - n_eff, len - 1)
        } else {
            range_for(len, kind, a, b)
        };
        let expected = body[s..=e].to_vec();
        let (status, cr, got) = run(body, &hv);
        prop_assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        prop_assert_eq!(cr, Some(format!("bytes {s}-{e}/{len}")));
        prop_assert_eq!(got, expected);
    }
}
