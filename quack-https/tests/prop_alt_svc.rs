//! Property test for the `Alt-Svc` rule.
use core::convert::Infallible;
use http::Response;
use http::header::{ALT_SVC, HeaderMap, HeaderValue};
use proptest::prelude::*;
use quack_https::{AltSvc, AltSvcLayer};
use tower::{Layer, ServiceExt};

/// Runs a handler that sets the given `Alt-Svc` values (and one unrelated header)
/// through the layer, or directly when `layer` is `None`.
fn run(own: &[String], layer: Option<AltSvcLayer>) -> HeaderMap {
    let own = own.to_vec();
    let inner = tower::service_fn(move |(): ()| {
        let own = own.clone();
        async move {
            let mut b = Response::builder().header("x-other", "1");
            for v in &own {
                b = b.header(ALT_SVC, v.as_str());
            }
            Ok::<_, Infallible>(b.body(()).unwrap())
        }
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let resp = match layer {
        Some(l) => rt.block_on(l.layer(inner).oneshot(())).unwrap(),
        None => rt.block_on(inner.oneshot(())).unwrap(),
    };
    resp.headers().clone()
}

fn values(h: &HeaderMap) -> Vec<HeaderValue> {
    h.get_all(ALT_SVC).iter().cloned().collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    // Feature: tcp-alt-svc, Property 5: Alt-Svc rule
    // **Validates: Requirements 4.1, 4.2, 4.3, 4.5**
    #[test]
    fn alt_svc_rule(
        quic_port in any::<u16>(),
        max_age_secs in any::<u32>(),
        own in proptest::collection::vec("[ -~]{1,24}", 0..4),
    ) {
        let alt = AltSvc { quic_port, max_age_secs };
        let own_values: Vec<HeaderValue> =
            own.iter().map(|s| HeaderValue::from_str(s).unwrap()).collect();

        // Enabled: handler headers kept unchanged, else exactly one generated header.
        let enabled = run(&own, Some(AltSvcLayer::new(alt)));
        if own.is_empty() {
            let expected = format!("h3=\":{quic_port}\"; ma={max_age_secs}");
            prop_assert_eq!(values(&enabled), vec![HeaderValue::from_str(&expected).unwrap()]);
        } else {
            prop_assert_eq!(values(&enabled), own_values.clone());
        }
        prop_assert_eq!(enabled.get("x-other").unwrap(), "1");

        // Disabled: the layer is not applied, headers are the handler's own.
        let disabled = run(&own, None);
        prop_assert_eq!(values(&disabled), own_values);
        prop_assert_eq!(disabled.get("x-other").unwrap(), "1");
    }
}
