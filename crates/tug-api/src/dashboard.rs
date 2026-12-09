//! Static web dashboard assets embedded directly in the binary (zero build
//! step) and served on the opt-in TCP control listener with strict CSP and
//! anti-clickjacking headers.

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderName};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::Response;

const INDEX_HTML: &str = include_str!("../../../apps/dashboard/index.html");
const APP_CSS: &str = include_str!("../../../apps/dashboard/app.css");
const APP_JS: &str = include_str!("../../../apps/dashboard/app.js");

/// Strict Content-Security-Policy with zero `'unsafe-inline'` and clickjacking
/// blocked via `frame-ancestors 'none'`.
pub(crate) const DASHBOARD_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");
const CONTENT_SECURITY_POLICY: HeaderName = HeaderName::from_static("content-security-policy");

/// True when `path` is one of the unauthenticated static dashboard assets.
pub(crate) fn is_static_asset(path: &str) -> bool {
    matches!(path, "/" | "/dashboard" | "/app.css" | "/app.js")
}

/// Serves one static dashboard asset on `GET` or `HEAD`, or `405` for other
/// methods on those paths. Returns `None` for non-asset paths.
pub(crate) fn serve_asset(method: &Method, path: &str) -> Option<Response> {
    let (content_type, body) = match path {
        "/" | "/dashboard" => ("text/html; charset=utf-8", INDEX_HTML),
        "/app.css" => ("text/css; charset=utf-8", APP_CSS),
        "/app.js" => ("application/javascript; charset=utf-8", APP_JS),
        _ => return None,
    };
    if method != Method::GET && method != Method::HEAD {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
        response.headers_mut().insert(
            axum::http::header::ALLOW,
            HeaderValue::from_static("GET, HEAD"),
        );
        apply_security_headers(&mut response);
        return Some(response);
    }
    let payload = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
    let mut response = Response::new(payload);
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    apply_security_headers(&mut response);
    Some(response)
}

fn apply_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DASHBOARD_CSP),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_assets_carry_strict_csp_and_no_inline_code_or_inner_html() {
        for path in ["/", "/dashboard", "/app.css", "/app.js"] {
            assert!(is_static_asset(path), "{path}");
            let response = serve_asset(&Method::GET, path).unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            for (header, expected) in [
                (CONTENT_SECURITY_POLICY, DASHBOARD_CSP),
                (CACHE_CONTROL, "no-store"),
                (X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (REFERRER_POLICY, "no-referrer"),
            ] {
                assert_eq!(response.headers().get(header).unwrap(), expected, "{path}");
            }
        }
        assert_eq!(
            serve_asset(&Method::POST, "/").unwrap().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        for (source, forbidden) in [
            (INDEX_HTML, "<style"),
            (INDEX_HTML, "style="),
            (APP_JS, "innerHTML"),
            (APP_JS, "outerHTML"),
            (APP_JS, "insertAdjacentHTML"),
        ] {
            assert!(!source.contains(forbidden), "{forbidden}");
        }
    }
}
