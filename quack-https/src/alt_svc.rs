use crate::AltSvc;
use alloc::boxed::Box;
use alloc::format;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use http::Response;
use http::header::{ALT_SVC, HeaderValue};
use tower::{Layer, Service};

/// Tower layer that adds an `Alt-Svc` header to responses that have none.
///
/// The header is `h3=":<quic_port>"; ma=<max_age_secs>`. A response that already
/// carries an `Alt-Svc` header is left unchanged. When `Alt-Svc` is disabled
/// (`TcpServerConfig::alt_svc` is `None`), the caller does not apply this layer.
#[derive(Debug, Clone)]
pub struct AltSvcLayer {
    value: HeaderValue,
}

impl AltSvcLayer {
    /// Creates a layer that advertises `alt_svc`.
    #[must_use]
    pub fn new(alt_svc: AltSvc) -> Self {
        let text = format!("h3=\":{}\"; ma={}", alt_svc.quic_port, alt_svc.max_age_secs);
        // Digits, quotes, colon, semicolon, `=`, `h`, `3`, `m`, `a` and space are valid header bytes.
        let value = HeaderValue::from_str(&text).unwrap_or_else(|_| HeaderValue::from_static(""));
        Self { value }
    }
}

impl<S> Layer<S> for AltSvcLayer {
    type Service = AltSvcService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AltSvcService {
            inner,
            value: self.value.clone(),
        }
    }
}

/// Service produced by [`AltSvcLayer`].
#[derive(Debug, Clone)]
pub struct AltSvcService<S> {
    inner: S,
    value: HeaderValue,
}

impl<S, Req, B: 'static> Service<Req> for AltSvcService<S>
where
    S: Service<Req, Response = Response<B>>,
    S::Future: 'static,
    S::Response: 'static,
    S::Error: 'static,
{
    type Response = Response<B>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>>>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Req) -> Self::Future {
        let fut = self.inner.call(req);
        let value = self.value.clone();
        Box::pin(async move {
            let mut resp = fut.await?;
            if !resp.headers().contains_key(ALT_SVC) {
                resp.headers_mut().insert(ALT_SVC, value);
            }
            Ok(resp)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::Infallible;
    use tower::ServiceExt;

    fn run(set: Option<&'static str>, layer: Option<AltSvcLayer>) -> Response<()> {
        let inner = tower::service_fn(move |(): ()| async move {
            let mut b = Response::builder();
            if let Some(v) = set {
                b = b.header(ALT_SVC, v);
            }
            Ok::<_, Infallible>(b.body(()).unwrap())
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        match layer {
            Some(l) => rt.block_on(l.layer(inner).oneshot(())).unwrap(),
            None => rt.block_on(inner.oneshot(())).unwrap(),
        }
    }

    fn layer() -> AltSvcLayer {
        AltSvcLayer::new(AltSvc {
            quic_port: 4433,
            max_age_secs: 86400,
        })
    }

    #[test]
    fn adds_header_when_absent() {
        let r = run(None, Some(layer()));
        let all: alloc::vec::Vec<_> = r.headers().get_all(ALT_SVC).iter().collect();
        assert_eq!(all, ["h3=\":4433\"; ma=86400"]);
    }

    #[test]
    fn keeps_module_header() {
        let r = run(Some("h2=\":1\""), Some(layer()));
        let all: alloc::vec::Vec<_> = r.headers().get_all(ALT_SVC).iter().collect();
        assert_eq!(all, ["h2=\":1\""]);
    }

    #[test]
    fn disabled_leaves_headers_unchanged() {
        assert!(run(None, None).headers().get(ALT_SVC).is_none());
    }
}
