//! Embedded built-in admin/dashboard UI.
//! Source-available, All Rights Reserved (see LICENSE).
//!
//! The web assets are compiled into the binary with `include_str!` so the
//! container image needs no extra files at runtime and the service has no
//! build-time asset pipeline, package manager, CDN or external font. The app
//! shell uses a strict self-only CSP; dashboard documents are served separately
//! by the sandboxed `/api/v1/dashboards/{id}/html` route.

use axum::body::Body;
use axum::http::header::{
    HeaderValue, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::response::Response;

pub const INDEX_HTML: &str = include_str!("../../web/index.html");
pub const APP_CSS: &str = include_str!("../../web/app.css");
pub const APP_JS: &str = include_str!("../../web/app.js");
pub const CAMERAS_JS: &str = include_str!("../../web/cameras.js");

/// Strict self-only policy for the Castellan app shell. No inline script or
/// style is allowed; all resources come from the same origin. The shell may
/// embed the sandboxed dashboard HTML (`frame-src 'self'`), but the shell
/// itself must never be framed by any origin (`frame-ancestors 'none'` plus
/// `X-Frame-Options: DENY`), so there is no clickjacking surface.
pub const APP_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; connect-src 'self'; frame-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

fn static_asset(body: &'static str, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(APP_CSP));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // The global middleware also defaults every response to DENY; set it
    // explicitly here so the UI asset contract is self-contained.
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

pub async fn index() -> Response {
    static_asset(INDEX_HTML, "text/html; charset=utf-8")
}

pub async fn app_css() -> Response {
    static_asset(APP_CSS, "text/css; charset=utf-8")
}

pub async fn app_js() -> Response {
    static_asset(APP_JS, "text/javascript; charset=utf-8")
}

pub async fn cameras_js() -> Response {
    static_asset(CAMERAS_JS, "text/javascript; charset=utf-8")
}
