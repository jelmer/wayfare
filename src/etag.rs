//! Conditional GETs for the JSON API.
//!
//! A client that polls (the Android app refreshing a trip list) mostly
//! gets back what it already has. Each successful GET is given an
//! `ETag` hashed from its body, and a request whose `If-None-Match`
//! names it is answered 304 with no body. The response is still built
//! in full to hash it, so this saves the transfer, not the work.
//!
//! The responses also say `Cache-Control: no-cache`: a cache may keep
//! them but must ask again before reusing one, since the data behind
//! them (flight status especially) changes without the URL changing.

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

/// Middleware adding an `ETag` to 200 responses to GET and answering a
/// matching `If-None-Match` with 304.
///
/// HEAD is left alone: axum strips the body before a route layer sees
/// it, so there is nothing to hash.
pub async fn conditional_get(request: Request, next: Next) -> Response {
    if request.method() != Method::GET {
        return next.run(request).await;
    }
    let if_none_match: HeaderMap = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .map(|v| (header::IF_NONE_MATCH, v.clone()))
        .collect();
    let response = next.run(request).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::error!("buffering response body to hash it: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({ "error": format!("reading response body: {e}") })),
            )
                .into_response();
        }
    };
    let tag = etag(&bytes);
    let matched = matches(&if_none_match, &tag);
    parts.headers.insert(
        header::ETAG,
        HeaderValue::from_str(&tag).expect("a quoted hex digest is a valid header value"),
    );
    parts
        .headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-cache"));
    if matched {
        parts.status = StatusCode::NOT_MODIFIED;
        parts.headers.remove(header::CONTENT_LENGTH);
        return Response::from_parts(parts, Body::empty());
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// A strong entity tag for `body`: its SHA-256, quoted.
pub fn etag(body: &[u8]) -> String {
    format!("\"{}\"", crate::csrf::hex(&Sha256::digest(body)))
}

/// Whether `If-None-Match` in `headers` names `tag`, by the weak
/// comparison RFC 9110 section 13.1.2 asks for: `*` matches anything,
/// and a `W/` prefix is ignored.
///
/// A header that isn't visible ASCII can't name our tag, so it is
/// treated as not matching and the full response sent.
fn matches(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| match value.to_str() {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::debug!("ignoring unreadable If-None-Match: {e}");
                None
            }
        })
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for v in values {
            headers.append(header::IF_NONE_MATCH, HeaderValue::from_str(v).unwrap());
        }
        headers
    }

    #[test]
    fn etag_is_a_quoted_sha256() {
        assert_eq!(
            etag(b""),
            "\"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\""
        );
    }

    #[test]
    fn no_header_does_not_match() {
        assert!(!matches(&headers(&[]), "\"a\""));
    }

    #[test]
    fn exact_tag_matches() {
        assert!(matches(&headers(&["\"a\""]), "\"a\""));
        assert!(!matches(&headers(&["\"b\""]), "\"a\""));
    }

    #[test]
    fn star_matches_anything() {
        assert!(matches(&headers(&["*"]), "\"a\""));
    }

    #[test]
    fn any_tag_in_a_list_matches() {
        assert!(matches(&headers(&["\"b\", \"a\""]), "\"a\""));
        assert!(matches(&headers(&["\"b\",\"a\""]), "\"a\""));
        assert!(!matches(&headers(&["\"b\", \"c\""]), "\"a\""));
    }

    #[test]
    fn tags_across_repeated_headers_match() {
        assert!(matches(&headers(&["\"b\"", "\"a\""]), "\"a\""));
    }

    #[test]
    fn weak_tags_compare_weakly() {
        assert!(matches(&headers(&["W/\"a\""]), "\"a\""));
    }

    #[test]
    fn an_unquoted_tag_does_not_match() {
        assert!(!matches(&headers(&["a"]), "\"a\""));
    }
}
