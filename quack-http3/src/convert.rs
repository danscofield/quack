//! Pure conversion between HTTP/3 header lists and `http` messages (RFC 9114 section 4.3).

use alloc::vec::Vec;
use bytes::Bytes;
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Uri,
    header::{CONNECTION, HOST, TE, TRANSFER_ENCODING, UPGRADE},
    response::Parts,
    uri::{PathAndQuery, Scheme},
};
use quiche::h3::{Header, NameValue};

/// Why an HTTP/3 header list could not be turned into a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeError {
    /// A required pseudo-header (`:method`, `:scheme`, `:path`) is absent.
    MissingPseudoHeader(&'static str),
    /// A pseudo-header appears more than once.
    DuplicatePseudoHeader,
    /// A pseudo-header is not valid in a request (for example `:status`) or is unknown.
    InvalidPseudoHeader,
    /// A pseudo-header appears after a regular header.
    PseudoHeaderAfterRegular,
    /// A pseudo-header value is empty or malformed.
    InvalidPseudoValue,
    /// A header name is malformed or contains uppercase characters.
    InvalidHeaderName,
    /// A header value is malformed.
    InvalidHeaderValue,
    /// A connection-specific header that HTTP/3 forbids.
    ForbiddenHeader,
}

impl core::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingPseudoHeader(n) => write!(f, "missing pseudo-header {n}"),
            Self::DuplicatePseudoHeader => f.write_str("duplicate pseudo-header"),
            Self::InvalidPseudoHeader => f.write_str("invalid pseudo-header for a request"),
            Self::PseudoHeaderAfterRegular => {
                f.write_str("pseudo-header after a regular header")
            }
            Self::InvalidPseudoValue => f.write_str("malformed pseudo-header value"),
            Self::InvalidHeaderName => f.write_str("malformed header name"),
            Self::InvalidHeaderValue => f.write_str("malformed header value"),
            Self::ForbiddenHeader => f.write_str("connection-specific header forbidden in HTTP/3"),
        }
    }
}

impl core::error::Error for BridgeError {}

/// Headers that carry HTTP/1 connection semantics and must not appear in HTTP/3.
fn is_connection_specific(name: &HeaderName) -> bool {
    const KEEP_ALIVE: &str = "keep-alive";
    const PROXY_CONNECTION: &str = "proxy-connection";
    name == CONNECTION
        || name == TRANSFER_ENCODING
        || name == UPGRADE
        || name.as_str() == KEEP_ALIVE
        || name.as_str() == PROXY_CONNECTION
}

/// Build an `http::Request` from a decoded HTTP/3 request header list and body.
///
/// Requires exactly one each of `:method`, `:scheme` and `:path`, allows one
/// `:authority` (mapped to `Host` when no `Host` header is present), and rejects
/// any other pseudo-header, pseudo-headers after regular headers, uppercase header
/// names, and connection-specific headers. The request URI holds the path and query.
///
/// # Errors
///
/// Returns a [`BridgeError`] describing the first violation found.
pub fn h3_headers_to_request(
    hdrs: &[Header],
    body: Bytes,
) -> Result<Request<Bytes>, BridgeError> {
    let mut method = None;
    let mut scheme = None;
    let mut path = None;
    let mut authority: Option<&[u8]> = None;
    let mut headers = HeaderMap::new();
    let mut seen_regular = false;

    for h in hdrs {
        let (name, value) = (h.name(), h.value());
        if name.first() == Some(&b':') {
            if seen_regular {
                return Err(BridgeError::PseudoHeaderAfterRegular);
            }
            let slot_taken = match name {
                b":method" => method.replace(value).is_some(),
                b":scheme" => scheme.replace(value).is_some(),
                b":path" => path.replace(value).is_some(),
                b":authority" => authority.replace(value).is_some(),
                _ => return Err(BridgeError::InvalidPseudoHeader),
            };
            if slot_taken {
                return Err(BridgeError::DuplicatePseudoHeader);
            }
            continue;
        }
        seen_regular = true;
        if name.iter().any(u8::is_ascii_uppercase) {
            return Err(BridgeError::InvalidHeaderName);
        }
        let name = HeaderName::from_bytes(name).map_err(|_| BridgeError::InvalidHeaderName)?;
        if is_connection_specific(&name) {
            return Err(BridgeError::ForbiddenHeader);
        }
        let value = HeaderValue::from_bytes(value).map_err(|_| BridgeError::InvalidHeaderValue)?;
        if name == TE && value != "trailers" {
            return Err(BridgeError::ForbiddenHeader);
        }
        headers.append(name, value);
    }

    let method = method.ok_or(BridgeError::MissingPseudoHeader(":method"))?;
    let scheme = scheme.ok_or(BridgeError::MissingPseudoHeader(":scheme"))?;
    let path = path.ok_or(BridgeError::MissingPseudoHeader(":path"))?;

    let method = Method::from_bytes(method).map_err(|_| BridgeError::InvalidPseudoValue)?;
    Scheme::try_from(scheme).map_err(|_| BridgeError::InvalidPseudoValue)?;
    if path.is_empty() {
        return Err(BridgeError::InvalidPseudoValue);
    }
    let path = PathAndQuery::from_maybe_shared(Bytes::copy_from_slice(path))
        .map_err(|_| BridgeError::InvalidPseudoValue)?;
    let uri = Uri::from(path);

    if let Some(auth) = authority {
        if auth.is_empty() {
            return Err(BridgeError::InvalidPseudoValue);
        }
        if !headers.contains_key(HOST) {
            let v = HeaderValue::from_bytes(auth).map_err(|_| BridgeError::InvalidPseudoValue)?;
            headers.insert(HOST, v);
        }
    }

    let mut req = Request::new(body);
    *req.method_mut() = method;
    *req.uri_mut() = uri;
    *req.headers_mut() = headers;
    Ok(req)
}

/// Encode response parts as an HTTP/3 header list: `:status` first, then the
/// regular headers with names in lowercase. Connection-specific headers are dropped.
#[must_use]
pub fn response_to_h3_headers(parts: &Parts) -> Vec<Header> {
    let mut out = Vec::with_capacity(parts.headers.len() + 1);
    out.push(Header::new(b":status", parts.status.as_str().as_bytes()));
    for (name, value) in &parts.headers {
        if is_connection_specific(name) {
            continue;
        }
        out.push(Header::new(name.as_str().as_bytes(), value.as_bytes()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Response, StatusCode};

    fn h(n: &str, v: &str) -> Header {
        Header::new(n.as_bytes(), v.as_bytes())
    }

    fn base() -> Vec<Header> {
        alloc::vec![
            h(":method", "POST"),
            h(":scheme", "https"),
            h(":path", "/a/b?x=1"),
            h(":authority", "example.com"),
            h("x-test", "1"),
        ]
    }

    #[test]
    fn valid_request_converts() {
        let req = h3_headers_to_request(&base(), Bytes::from_static(b"hi")).unwrap();
        assert_eq!(req.method(), Method::POST);
        assert_eq!(req.uri().path(), "/a/b");
        assert_eq!(req.uri().query(), Some("x=1"));
        assert_eq!(req.headers()["x-test"], "1");
        assert_eq!(req.headers()[HOST], "example.com");
        assert_eq!(req.body().as_ref(), b"hi");
    }

    #[test]
    fn rejects_invalid_pseudo_headers() {
        let cases: [(Vec<Header>, BridgeError); 6] = [
            (
                [base(), alloc::vec![]].concat().into_iter().filter(|x| x.name() != b":path").collect(),
                BridgeError::MissingPseudoHeader(":path"),
            ),
            (
                [alloc::vec![h(":status", "200")], base()].concat(),
                BridgeError::InvalidPseudoHeader,
            ),
            (
                [alloc::vec![h(":method", "GET")], base()].concat(),
                BridgeError::DuplicatePseudoHeader,
            ),
            (
                [base(), alloc::vec![h(":foo", "x")]].concat(),
                BridgeError::PseudoHeaderAfterRegular,
            ),
            (
                alloc::vec![h(":method", "GET"), h(":scheme", "https"), h(":path", "")],
                BridgeError::InvalidPseudoValue,
            ),
            (
                [base(), alloc::vec![h("X-Upper", "1")]].concat(),
                BridgeError::InvalidHeaderName,
            ),
        ];
        for (hdrs, want) in cases {
            assert_eq!(h3_headers_to_request(&hdrs, Bytes::new()).unwrap_err(), want);
        }
    }

    #[test]
    fn rejects_connection_specific_headers() {
        for bad in [h("connection", "close"), h("transfer-encoding", "chunked"), h("te", "gzip")] {
            let hdrs = [base(), alloc::vec![bad]].concat();
            assert_eq!(
                h3_headers_to_request(&hdrs, Bytes::new()).unwrap_err(),
                BridgeError::ForbiddenHeader
            );
        }
        let ok = [base(), alloc::vec![h("te", "trailers")]].concat();
        assert!(h3_headers_to_request(&ok, Bytes::new()).is_ok());
    }

    #[test]
    fn response_headers_start_with_status_and_drop_connection_headers() {
        let (parts, ()) = Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", "text/plain")
            .header("connection", "close")
            .body(())
            .unwrap()
            .into_parts();
        let hdrs = response_to_h3_headers(&parts);
        assert_eq!(hdrs, alloc::vec![h(":status", "404"), h("content-type", "text/plain")]);
    }

    mod props {
        use super::*;
        use alloc::string::String;
        use proptest::prelude::*;

        fn name_strategy() -> impl Strategy<Value = String> {
            "[a-z][a-z0-9-]{0,10}".prop_filter("reserved header name", |n| {
                let name = HeaderName::from_bytes(n.as_bytes()).unwrap();
                !is_connection_specific(&name) && name != TE && name != HOST
            })
        }

        fn headers_strategy() -> impl Strategy<Value = Vec<(String, String)>> {
            proptest::collection::vec((name_strategy(), "[!-~]{0,16}"), 0..8)
        }

        fn sorted(mut v: Vec<(String, String)>) -> Vec<(String, String)> {
            v.sort();
            v
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]

            /// **Property 12: HTTP/3 message conversion round trip**
            ///
            /// **Validates: Requirements 8.3, 8.4**
            #[test]
            fn request_round_trip(
                method in prop::sample::select(alloc::vec!["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"]),
                path in "/[a-z0-9/]{0,12}(\\?[a-z0-9=&]{0,8})?",
                authority in proptest::option::of("[a-z]{1,8}\\.example"),
                headers in headers_strategy(),
                body in proptest::collection::vec(any::<u8>(), 0..64),
            ) {
                let mut hdrs = alloc::vec![h(":method", method), h(":scheme", "https"), h(":path", &path)];
                if let Some(a) = &authority {
                    hdrs.push(h(":authority", a));
                }
                hdrs.extend(headers.iter().map(|(n, v)| h(n, v)));
                let req = h3_headers_to_request(&hdrs, Bytes::from(body.clone())).unwrap();

                prop_assert_eq!(req.method().as_str(), method);
                let expected_path = if path.is_empty() { "/" } else { path.as_str() };
                prop_assert_eq!(req.uri().path_and_query().unwrap().as_str(), expected_path);
                prop_assert_eq!(req.body().as_ref(), body.as_slice());

                let mut got: Vec<(String, String)> = req
                    .headers()
                    .iter()
                    .filter(|(n, _)| **n != HOST)
                    .map(|(n, v)| (n.as_str().into(), String::from_utf8(v.as_bytes().to_vec()).unwrap()))
                    .collect();
                got.sort();
                prop_assert_eq!(got, sorted(headers));
                match authority {
                    Some(a) => prop_assert_eq!(req.headers()[HOST].as_bytes(), a.as_bytes()),
                    None => prop_assert!(!req.headers().contains_key(HOST)),
                }
            }

            /// **Property 12: HTTP/3 message conversion round trip**
            ///
            /// **Validates: Requirements 8.3, 8.4**
            #[test]
            fn response_round_trip(
                status in 200u16..600,
                headers in headers_strategy(),
            ) {
                let mut b = Response::builder().status(status);
                for (n, v) in &headers {
                    b = b.header(n.as_str(), v.as_str());
                }
                let (parts, ()) = b.body(()).unwrap().into_parts();
                let out = response_to_h3_headers(&parts);

                prop_assert_eq!(out[0].name(), b":status".as_slice());
                let parsed = StatusCode::from_bytes(out[0].value()).unwrap();
                prop_assert_eq!(parsed.as_u16(), status);
                let got: Vec<(String, String)> = out[1..]
                    .iter()
                    .map(|x| {
                        prop_assert!(x.name().first() != Some(&b':'));
                        Ok((
                            String::from_utf8(x.name().to_vec()).unwrap(),
                            String::from_utf8(x.value().to_vec()).unwrap(),
                        ))
                    })
                    .collect::<Result<_, TestCaseError>>()?;
                prop_assert_eq!(sorted(got), sorted(headers));
            }
        }
    }
}
