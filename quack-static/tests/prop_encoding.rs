//! Property 26: Encoding negotiation.
//!
//! **Validates: Requirements 11.13**
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use quack_static::{Encoding, Resource, StaticStore, static_router};
use tower::ServiceExt;

const IDENTITY: &[u8] = b"identity-body";
const GZ: &[u8] = b"gz-body";
const BR: &[u8] = b"br-body";

/// Quality (thousandths) the header assigns to `token`; exact entry beats `*`.
fn model_q(entries: &[(&'static str, Option<u32>)], token: &str) -> Option<u32> {
    let find = |t: &str| {
        entries
            .iter()
            .rev()
            .find(|(n, _)| *n == t)
            .map(|(_, q)| q.unwrap_or(1000))
    };
    find(token).or_else(|| find("*"))
}

fn fmt_q(q: u32) -> String {
    match q {
        0 => "0".into(),
        1000 => "1".into(),
        n => format!("0.{n:03}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn encoding_negotiation(
        has_gz in any::<bool>(),
        has_br in any::<bool>(),
        entries in proptest::collection::vec(
            (
                prop::sample::select(vec!["gzip", "br", "*", "identity", "deflate"]),
                prop::option::of(prop::sample::select(vec![0u32, 100, 500, 1000])),
            ),
            0..5,
        ),
        send_header in any::<bool>(),
    ) {
        let mut stored: Vec<(Encoding, &'static [u8])> = Vec::new();
        if has_gz { stored.push((Encoding::Gzip, GZ)); }
        if has_br { stored.push((Encoding::Brotli, BR)); }
        let stored: &'static [(Encoding, &'static [u8])] = Box::leak(stored.into_boxed_slice());
        let table: &'static [Resource] = Box::leak(
            vec![Resource {
                path: "/a.txt",
                content_type: "text/plain",
                etag: "\"e1\"",
                body: IDENTITY,
                encodings: stored,
            }]
            .into_boxed_slice(),
        );

        let value = entries
            .iter()
            .map(|(n, q)| match q {
                Some(q) => format!("{n};q={}", fmt_q(*q)),
                None => (*n).to_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ");

        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (status, headers, body) = rt.block_on(async {
            let mut b = Request::builder().uri("/a.txt");
            if send_header {
                b = b.header(header::ACCEPT_ENCODING, value.as_str());
            }
            let resp = static_router(StaticStore { resources: table })
                .oneshot(b.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
            (status, headers, body)
        });
        prop_assert_eq!(status, StatusCode::OK);

        // Entries actually sent (none when the header is absent).
        let sent: &[(&'static str, Option<u32>)] = if send_header { &entries } else { &[] };
        let permitted = |tok: &str| model_q(sent, tok).is_some_and(|q| q > 0);

        if let Some(ce) = headers.get(header::CONTENT_ENCODING) {
                let ce = ce.to_str().unwrap();
                let expected = match ce {
                    "gzip" => { prop_assert!(has_gz); GZ }
                    "br" => { prop_assert!(has_br); BR }
                    other => return Err(TestCaseError::fail(format!("unexpected coding {other}"))),
                };
                prop_assert!(permitted(ce), "served {} but header {:?} forbids it", ce, value);
                prop_assert_eq!(&body[..], expected);
        } else {
                prop_assert_eq!(&body[..], IDENTITY);
                prop_assert!(
                    !((has_gz && permitted("gzip")) || (has_br && permitted("br"))),
                    "stored encoding permitted by {:?} but identity served", value
                );
        }

        if has_gz || has_br {
            prop_assert_eq!(headers.get(header::VARY).map(axum::http::HeaderValue::as_bytes), Some(&b"Accept-Encoding"[..]));
        }
    }
}
