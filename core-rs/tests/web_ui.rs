//! Built-in web UI static assets, security headers and embedded script checks.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::body::Body;
use axum::http::header::{self, HeaderMap};
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use castellan_core::{config::Config, db, routes, state::AppState};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const EXPECTED_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; connect-src 'self'; frame-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

struct Harness {
    app: Router,
    _dir: tempfile::TempDir,
}

async fn harness() -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = Config::for_tests(dir.path().join("castellan-web.db"));
    let pool = db::connect(&config.db_path).await.expect("db connect");
    let app = routes::router(AppState::new(pool, config));
    Harness { app, _dir: dir }
}

async fn get_raw(app: &Router, path: &str, host: Option<&str>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(Method::GET).uri(path);
    if let Some(host) = host {
        builder = builder.header(header::HOST, host);
    }
    let request = builder.body(Body::empty()).expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

async fn get_json(
    app: &Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = cookie {
        builder = builder.header(header::COOKIE, format!("__Host-castellan_session={token}"));
    }
    let request = match body {
        Some(value) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(value.to_string()))
            .expect("request"),
        None => builder.body(Body::empty()).expect("request"),
    };
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, headers, value)
}

fn assert_hardened_headers(headers: &HeaderMap) {
    assert_eq!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("CSP")
            .to_str()
            .unwrap(),
        EXPECTED_CSP
    );
    assert_eq!(
        headers
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .expect("nosniff")
            .to_str()
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .expect("cache-control")
            .to_str()
            .unwrap(),
        "no-store"
    );
    assert_eq!(
        headers
            .get(header::X_FRAME_OPTIONS)
            .expect("frame options")
            .to_str()
            .unwrap(),
        "DENY"
    );
    assert_eq!(
        headers
            .get(header::REFERRER_POLICY)
            .expect("referrer policy")
            .to_str()
            .unwrap(),
        "no-referrer"
    );
}

#[tokio::test]
async fn static_routes_serve_embedded_assets_with_strict_headers() {
    let h = harness().await;
    let cases = [
        (
            "/",
            "text/html; charset=utf-8",
            include_str!("../web/index.html"),
        ),
        (
            "/app.css",
            "text/css; charset=utf-8",
            include_str!("../web/app.css"),
        ),
        (
            "/app.js",
            "text/javascript; charset=utf-8",
            include_str!("../web/app.js"),
        ),
        (
            "/cameras.js",
            "text/javascript; charset=utf-8",
            include_str!("../web/cameras.js"),
        ),
    ];
    for (path, content_type, expected_body) in cases {
        let (status, headers, bytes) = get_raw(&h.app, path, None).await;
        assert_eq!(status, StatusCode::OK, "GET {path}");
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .expect("content-type")
                .to_str()
                .unwrap(),
            content_type,
            "content type for {path}"
        );
        assert_hardened_headers(&headers);
        assert_eq!(
            String::from_utf8(bytes).expect("utf8 body"),
            expected_body,
            "embedded body for {path}"
        );
    }
}

#[tokio::test]
async fn static_routes_respect_host_allowlist() {
    let h = harness().await;
    let (status, headers, bytes) = get_raw(&h.app, "/", Some("attacker.example")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_hardened_headers_no_csp(&headers);
    let body: Value = serde_json::from_slice(&bytes).expect("json error envelope");
    assert_eq!(body["error"], "forbidden");
    assert!(body["message"].is_string());
}

fn assert_hardened_headers_no_csp(headers: &HeaderMap) {
    assert_eq!(
        headers
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .expect("nosniff")
            .to_str()
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .expect("cache-control")
            .to_str()
            .unwrap(),
        "no-store"
    );
    assert_eq!(
        headers
            .get(header::X_FRAME_OPTIONS)
            .expect("frame options")
            .to_str()
            .unwrap(),
        "DENY"
    );
}

#[test]
fn embedded_ui_has_no_inline_script_or_unsafe_rendering() {
    let html = include_str!("../web/index.html");
    let css = include_str!("../web/app.css");
    let js = include_str!("../web/app.js");
    let camera_js = include_str!("../web/cameras.js");

    assert!(html.contains("<script src=\"/app.js\" defer></script>"));
    assert!(html.contains("<script src=\"/cameras.js\" defer></script>"));
    assert!(html.contains("<link rel=\"stylesheet\" href=\"/app.css\">"));
    assert!(html.contains("acknowledge"));
    assert!(html.contains("Dashboard HTML (live bindings supported; custom scripts are blocked)"));
    assert!(html.contains("never automatic"));
    assert!(html.contains("shown only once"));
    assert!(html.contains("Reload latest"));
    assert!(html.contains("existing slug cannot be cleared"));
    assert!(html.contains("id=\"dashboard-public\""));
    assert!(html.contains("id=\"dashboard-groups\""));
    assert!(!html.contains("id=\"dashboard-site\""));
    assert!(html.contains("site_id:sensor.example"));
    assert!(!html.contains("<style"));
    assert!(!html.contains(" style="));
    assert!(!html.contains("javascript:"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    for attr in [
        "onclick=",
        "onload=",
        "onerror=",
        "onchange=",
        "onsubmit=",
        "oninput=",
    ] {
        assert!(
            !html.contains(attr),
            "inline handler {attr} must not appear"
        );
    }
    let script_open_count = html.matches("<script").count();
    assert_eq!(
        script_open_count, 2,
        "only the external app and camera scripts are allowed"
    );
    assert!(!html.contains("<script>"));

    assert!(!css.contains("@import"));
    assert!(!css.contains("url("));
    assert!(!css.contains("http://"));
    assert!(!css.contains("https://"));

    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "document.writeln",
        "eval(",
        "new Function",
        "localStorage",
        "sessionStorage",
        "console.",
        "javascript:",
        "dangerouslySetInnerHTML",
        "<script",
        "<div",
        "<iframe",
    ] {
        assert!(
            !js.contains(forbidden),
            "app.js must not contain unsafe token: {forbidden}"
        );
    }
    assert!(!js.contains("`"), "app.js avoids HTML template literals");
    assert!(js.contains("createElement"));
    assert!(js.contains("textContent"));
    assert!(js.contains("appendChild"));
    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "document.writeln",
        "eval(",
        "new Function",
        "localStorage",
        "sessionStorage",
        "console.",
        "javascript:",
        "dangerouslySetInnerHTML",
        "<script",
        "<div",
        "<iframe",
    ] {
        assert!(
            !camera_js.contains(forbidden),
            "cameras.js must not contain unsafe token: {forbidden}"
        );
    }
    assert!(
        !camera_js.contains("`"),
        "cameras.js avoids HTML template literals"
    );
    assert!(camera_js.contains("createElement"));
    assert!(camera_js.contains("textContent"));
    assert!(camera_js.contains("appendChild"));
    assert!(camera_js.contains("/api/v1/cameras/permitted"));
    assert!(camera_js.contains("createObjectURL"));
    assert!(camera_js.contains("revokeObjectURL"));
    assert!(camera_js.contains("Picture unavailable"));
    assert!(camera_js.contains("Updated "));
    assert!(camera_js.contains("visibilitychange"));
    assert!(js.contains("acknowledge_data_disclosure"));
    assert!(js.contains("navigator.clipboard"));
    assert!(html.contains("id=\"login-form\""));
    assert!(html.contains("id=\"setup-view\""));
    assert!(html.contains("id=\"setup-form\""));
    assert!(html.contains("id=\"setup-username\""));
    assert!(html.contains("id=\"setup-password\""));
    assert!(html.contains("id=\"setup-confirm\""));
    assert!(js.contains("/api/v1/setup/status"));
    assert!(js.contains("/api/v1/setup/admin"));
    assert!(js.contains("showAuthView"));
    assert!(js.contains("onSetupSubmit"));
    assert!(js.contains("/api/v1/auth/login"));
    assert!(js.contains("/api/v1/auth/me"));
    assert!(js.contains("/api/v1/auth/logout"));
    assert!(js.contains("/api/v1/auth/password"));
    assert!(js.contains("/api/v1/dashboards"));
    assert!(js.contains("/api/v1/sites"));
    assert!(js.contains("/api/v1/groups"));
    assert!(js.contains("/api/v1/users"));
    assert!(js.contains("/api/v1/api-tokens"));
    assert!(js.contains("/api/v1/buckets"));
    assert!(js.contains("castellan:action"));
    assert!(js.contains("startDashboardLive"));
    assert!(html.contains("id=\"tab-buckets\""));
    assert!(html.contains("id=\"section-buckets\""));
    assert!(html.contains("sandbox=\"allow-scripts\""));
    assert!(js.contains("read:inventory"));
    assert!(js.contains("write:dashboards"));
    assert!(js.contains("write:buckets"));
    assert!(js.contains("errorValue.message"));
    assert!(!js.contains("window.confirm("));
    assert!(!js.contains("confirm("));
    // UI/UX polish hooks: disclosure, pill nav, skeleton, busy states, toasts,
    // hold-to-confirm destructive actions and reduced-motion handling.
    assert!(html.contains("id=\"toast-region\""));
    assert!(html.contains("aria-live=\"polite\""));
    assert!(html.contains("role=\"tablist\""));
    assert!(html.contains("id=\"tab-pill\""));
    assert!(html.contains("class=\"disclosure\""));
    assert!(html.contains("aria-expanded=\"false\""));
    assert!(html.contains("class=\"form-error\""));
    assert!(html.contains("role=\"alert\""));
    assert!(html.contains("hold-btn"));
    assert!(html.contains("hold-label"));
    assert!(
        !html.contains("novalidate"),
        "native form constraint validation must remain active"
    );
    assert!(html.contains("pattern=\"[a-z0-9][a-z0-9._-]{2,31}\""));
    assert!(html.contains("minlength=\"3\""));
    assert!(html.contains("minlength=\"10\""));
    assert!(html.contains("type=\"url\""));
    assert!(html.contains(
        "id=\"page-dashboards\" class=\"app-page\" aria-label=\"Dashboard\" tabindex=\"0\""
    ));
    assert!(
        html.contains("id=\"page-settings\" class=\"app-page\" aria-labelledby=\"settings-heading\" tabindex=\"0\" hidden")
    );
    assert!(html.contains("id=\"toast-region\" class=\"toast-region\" role=\"region\""));
    assert!(!html.contains("id=\"toast-region\" class=\"toast-region\" aria-live"));
    // Two-page shell with collapsible sidebar and settings subtabs.
    assert!(html.contains("id=\"app-shell\" class=\"app-shell\" hidden"));
    assert!(
        !html.contains("app-header"),
        "top navigation bar must be removed"
    );
    assert!(html.contains("id=\"sidebar\" class=\"sidebar\""));
    assert!(html.contains("id=\"sidebar-nav\" class=\"sidebar-nav\" aria-label=\"Primary\""));
    assert!(html.contains(
        "class=\"side-nav-item is-active\" data-page=\"dashboards\" aria-current=\"page\""
    ));
    assert!(html.contains("class=\"side-nav-item\" data-page=\"settings\""));
    assert!(html.contains("id=\"sidebar-toggle\" type=\"button\""));
    assert!(html.contains(
        "aria-controls=\"sidebar-nav\" aria-expanded=\"true\" aria-label=\"Collapse sidebar\""
    ));
    assert!(html.contains("id=\"menu-toggle\" type=\"button\""));
    assert!(html.contains(
        "aria-label=\"Open navigation\" aria-expanded=\"false\" aria-controls=\"sidebar\""
    ));
    assert!(html.contains("id=\"sidebar-close\""));
    assert!(html.contains("id=\"sidebar-backdrop\" class=\"sidebar-backdrop\" hidden"));
    assert!(html.contains("class=\"mobile-bar\""));
    assert!(html.contains("class=\"sidebar-footer\""));
    assert!(html.contains("id=\"user-label\""));
    assert!(html.contains("id=\"user-role\""));
    assert!(html.contains("id=\"logout-btn\""));
    assert!(html.contains(
        "class=\"tabs settings-tabs\" role=\"tablist\" aria-label=\"Settings sections\""
    ));
    assert!(html.contains("id=\"tab-sites\""));
    assert!(html.contains("id=\"tab-dashboards\""));
    assert!(html.contains("id=\"section-dashboards\""));
    assert!(html.contains("id=\"dashboard-nav\""));
    assert!(html.contains("id=\"dashboard-placeholder\""));
    assert!(html.contains("id=\"dashboard-menu-btn\""));
    assert!(html.contains("class=\"side-nav-group\""));
    assert!(js.contains("renderDashboardNav"));
    assert!(js.contains("loadDashboardTree"));
    assert!(js.contains("updateDashboardNavActive"));
    assert!(css.contains(".dashboard-nav"));
    assert!(js.contains("is-dashboard-view"));
    assert!(css.contains("body.is-dashboard-view"));
    assert!(!html.contains("technical notice are removed"));
    assert!(!html.contains("Opaque-origin sandboxed iframe"));
    assert!(html.contains("data-castellan-decimals=\"1\""));
    assert!(html.contains("id=\"tab-users\""));
    assert!(html.contains("id=\"tab-cameras\""));
    assert!(html.contains("id=\"section-cameras\""));
    assert!(html.contains("Only the accounts you select see a camera."));
    assert!(html.contains("id=\"page-cameras\""));
    assert!(html.contains("id=\"nav-cameras\""));
    assert!(html.contains("id=\"user-kind\""));
    assert!(
        html.contains("Changing an existing account's kind signs that account's API tokens out.")
    );
    assert!(html.contains("id=\"tab-tokens\""));
    assert!(html.contains("id=\"tab-account\""));
    assert!(html.contains("data-settings-tab=\"sites\""));
    assert!(html.contains("data-settings-tab=\"users\""));
    assert!(html.contains("data-settings-tab=\"tokens\""));
    assert!(html.contains("data-settings-tab=\"account\""));
    assert!(html.contains("class=\"nav-tab admin-only\" data-settings-tab=\"users\""));
    assert!(html.contains("class=\"nav-tab admin-only\" data-settings-tab=\"tokens\""));
    assert!(html.contains("role=\"tabpanel\" aria-labelledby=\"sites-heading\" tabindex=\"0\""));
    assert!(
        html.contains("role=\"tabpanel\" aria-labelledby=\"users-heading\" tabindex=\"0\" hidden")
    );
    assert!(
        html.contains("role=\"tabpanel\" aria-labelledby=\"tokens-heading\" tabindex=\"0\" hidden")
    );
    assert!(html
        .contains("role=\"tabpanel\" aria-labelledby=\"account-heading\" tabindex=\"0\" hidden"));
    assert!(html.contains("<svg class=\"icon\" viewBox=\"0 0 24 24\""));
    assert!(
        !html.contains("xmlns="),
        "inline SVG must not rely on external namespaces"
    );
    assert!(css.contains(".hold-fill"));
    assert!(css.contains(".tab-pill"));
    assert!(css.contains(".skeleton-row"));
    assert!(css.contains(".toast-region"));
    assert!(css.contains(".disclosure.is-open"));
    assert!(css.contains(".btn.is-busy"));
    assert!(css.contains("prefers-reduced-motion: reduce"));
    assert!(css.contains("min-height: 44px"));
    assert!(css.contains("min-width: 44px"));
    assert!(css.contains("env(safe-area-inset-bottom"));
    assert!(css.contains(".confirm-dialog"));
    assert!(css.contains(".app-shell"));
    assert!(css.contains(".sidebar"));
    assert!(css.contains(".app-shell.is-collapsed .sidebar"));
    assert!(css.contains("width: 240px"));
    assert!(css.contains("width: 64px"));
    assert!(css.contains(".sidebar-backdrop"));
    assert!(css.contains(".mobile-bar"));
    assert!(css.contains(".settings-layout"));
    assert!(css.contains(".settings-tabs"));
    assert!(css.contains(".app-shell.is-drawer-open .sidebar"));
    assert!(css.contains("transform: translateX(-100%)"));
    assert!(css.contains("transition: width"));
    assert!(css.contains("transition: transform"));
    assert!(css.contains("@media (max-width: 900px)"));
    assert!(js.contains("showSkeleton"));
    assert!(js.contains("aria-busy"));
    assert!(js.contains("finishList"));
    assert!(js.contains("beginBusy"));
    assert!(js.contains("endBusy"));
    assert!(js.contains("makeHoldButton"));
    assert!(js.contains("attachHoldBehavior"));
    assert!(js.contains("HOLD_MS = 720"));
    assert!(js.contains("pointerdown"));
    assert!(js.contains("pointerleave"));
    assert!(js.contains("pointermove"));
    assert!(js.contains("setPointerCapture"));
    assert!(js.contains("visibilitychange"));
    assert!(js.contains("requestAccessibleConfirm"));
    assert!(js.contains("activeHoldCancels"));
    assert!(js.contains("Escape"));
    assert!(js.contains("setDisclosure"));
    assert!(js.contains("bindDisclosure"));
    assert!(js.contains("toast-region"));
    assert!(js.contains("toast-check"));
    assert!(js.contains("updateTabPill"));
    assert!(js.contains("scrollTabIntoView"));
    assert!(js.contains("setProperty"));
    assert!(js.contains("aria-selected"));
    assert!(js.contains("aria-expanded"));
    assert!(js.contains("aria-current"));
    // Two-page state, collapsible sidebar, mobile drawer and settings subtabs.
    assert!(js.contains("activePage"));
    assert!(js.contains("settingsTab"));
    assert!(js.contains("sidebarCollapsed"));
    assert!(js.contains("drawerOpen"));
    assert!(js.contains("PRIMARY_PAGES"));
    assert!(js.contains("SETTINGS_TABS"));
    assert!(js.contains("MOBILE_QUERY"));
    assert!(js.contains("switchPage"));
    assert!(js.contains("switchSettingsTab"));
    assert!(js.contains("sanitizeSettingsTab"));
    assert!(js.contains("loadSettingsTab"));
    assert!(js.contains("updatePrimaryNav"));
    assert!(js.contains("updateSettingsTabs"));
    assert!(js.contains("applySidebarState"));
    assert!(js.contains("is-collapsed"));
    assert!(js.contains("is-drawer-open"));
    assert!(js.contains("sidebar-toggle"));
    assert!(js.contains("menu-toggle"));
    assert!(js.contains("sidebar-close"));
    assert!(js.contains("sidebar-backdrop"));
    assert!(js.contains("openDrawer"));
    assert!(js.contains("closeDrawer"));
    assert!(js.contains("toggleDrawer"));
    assert!(js.contains("handleDrawerKeydown"));
    assert!(js.contains("getDrawerFocusables"));
    assert!(js.contains("data-page"));
    assert!(js.contains("data-settings-tab"));
    assert!(js.contains("inert"));
    assert!(js.contains("isMobileLayout"));
    assert!(js.contains("matchMedia"));
    assert!(js.contains("announce("));
    assert!(js.contains("showFormError"));
    assert!(js.contains("friendlyValidationMessage"));
    assert!(js.contains("bindFormValidation"));
    assert!(js.contains("clearAllFormErrors"));
    assert!(js.contains("clearAllNotifications"));
    assert!(js.contains("listGenerations"));
    assert!(js.contains("beginListLoad"));
    assert!(js.contains("isCurrent()"));
    assert!(js.contains("toast._hovered"));
    assert!(js.contains("toast._focused"));
    assert!(js.contains("encodeURIComponent"));
    // Dashboard optimistic concurrency / diff-patch / conflict recovery and
    // global/free-for-all sharing UI.
    assert!(js.contains("expected_revision"));
    assert!(js.contains("dashboardOriginal"));
    assert!(js.contains("showDashboardConflict"));
    assert!(js.contains("err.status === 409"));
    assert!(js.contains("err.status === 403"));
    assert!(js.contains("Reload latest"));
    assert!(js.contains("sameStringSet"));
    assert!(js.contains("is_public"));
    assert!(js.contains("syncDashboardSharingControls"));
    assert!(js.contains("selectedDashboardGroupIds"));
    assert!(js.contains("parseDashboardBinding"));
    assert!(js.contains("/api/v1/auth/me"));
    // Out-of-order response guards, pagination truncation/offset clamping and
    // attribute allowlist validation.
    assert!(js.contains("dashboardEditGeneration"));
    assert!(js.contains("deviceListGeneration"));
    assert!(js.contains("reloadIfOffsetClamped"));
    assert!(js.contains("refusing to use an incomplete list"));
    assert!(js.contains("assertSafeProperty"));
    assert!(js.contains("SAFE_PROPERTIES"));
    assert!(js.contains("permissions changed"));
    assert!(js.contains("admin controls were hidden"));
}

#[test]
fn app_shell_csp_denies_framing_while_dashboard_csp_allows_self() {
    let shell = castellan_core::routes::web::APP_CSP;
    assert!(
        shell.contains("frame-ancestors 'none'"),
        "app shell must not be frameable: {shell}"
    );
    assert!(
        !shell.contains("frame-ancestors 'self'"),
        "app shell must not allow same-origin framing: {shell}"
    );
    assert!(
        shell.contains("frame-src 'self'"),
        "shell embeds dashboard iframe"
    );
    let dashboard = castellan_core::routes::dashboards::dashboard_csp("test-nonce");
    assert!(
        dashboard.contains("sandbox allow-scripts"),
        "dashboard must run only the nonce-protected trusted runtime: {dashboard}"
    );
    assert!(dashboard.contains("script-src 'nonce-test-nonce'"));
    assert!(!dashboard.contains("allow-same-origin"));
    assert!(!dashboard.contains("script-src 'unsafe-inline'"));
    assert!(
        dashboard.contains("frame-ancestors 'self'"),
        "dashboard HTML must stay frameable by the same-origin shell: {dashboard}"
    );
}

#[tokio::test]
async fn ui_error_envelopes_and_auth_contracts_are_safe_to_parse() {
    let h = harness().await;
    let (status, headers, body) =
        get_json(&h.app, Method::GET, "/api/v1/auth/me", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_hardened_headers_no_csp(&headers);
    assert_eq!(body["error"]["code"], "unauthorized");
    assert!(body["error"]["message"].is_string());

    let (status, _, body) = get_json(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(serde_json::json!({ "username": "owner", "password": "wrong password value" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");
    assert_eq!(body["error"]["message"], "invalid username or password");

    let (status, _, body) = get_json(
        &h.app,
        Method::POST,
        "/api/v1/dashboards",
        None,
        Some(serde_json::json!({
            "site_id": "missing",
            "name": "x",
            "html": "<p>x</p>",
            "group_ids": ["missing"],
            "acknowledge_data_disclosure": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");
    assert!(body["error"]["message"].is_string());
}
