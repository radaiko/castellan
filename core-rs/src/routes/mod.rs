//! HTTP routes. Source-available, All Rights Reserved (see LICENSE).

pub mod api_tokens;
pub mod auth;
pub mod buckets;
pub mod cameras;
pub mod dashboards;
pub mod groups;
pub mod mcp;
pub mod setup;
pub mod sites;
pub mod users;
pub mod web;

use axum::extract::{Request, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::error::AppError;
use crate::state::AppState;

fn split_host_port(raw: &str) -> (String, Option<String>) {
    let lower = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('[') {
        if let Some(idx) = rest.find(']') {
            let host = format!("[{}]", &rest[..idx]);
            let port = rest[idx + 1..]
                .strip_prefix(':')
                .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                .map(str::to_string);
            return (host, port);
        }
    }
    if let Some((host, port)) = lower.rsplit_once(':') {
        if !host.contains(':') && !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            return (host.to_string(), Some(port.to_string()));
        }
    }
    (lower, None)
}

/// Validate the Host header against the configured allowlist. Missing Host is
/// tolerated for HTTP/1.0-style request builders; browsers always send it, so
/// an attacker-controlled DNS name is rejected before reaching a handler.
pub fn host_allowed(req: &Request, allowed: &[String]) -> bool {
    let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
    else {
        return true;
    };
    let (host_name, host_port) = split_host_port(host);
    allowed.iter().any(|entry| {
        let (allowed_name, allowed_port) = split_host_port(entry);
        if host_name != allowed_name {
            return false;
        }
        allowed_port.is_none() || allowed_port == host_port
    })
}

/// Defense-in-depth CSRF check: a request carrying an `Origin` that does not
/// match the host it was sent to is rejected before it reaches a handler.
/// Requests without `Origin` (curl, same-origin navigations) are allowed;
/// cross-site state-changing requests are also rejected via `Sec-Fetch-Site`.
fn origin_allowed(req: &Request) -> bool {
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        if let Some(site) = req.headers().get("sec-fetch-site") {
            if let Ok(site) = site.to_str() {
                if site.eq_ignore_ascii_case("cross-site") {
                    return false;
                }
            }
        }
    }
    let Some(origin) = req.headers().get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Some((_, authority)) = origin.split_once("://") else {
        return false;
    };
    let authority = authority.trim_end_matches('/');
    let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
    else {
        return false;
    };
    authority.eq_ignore_ascii_case(host)
}

fn harden_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    // Several routes (the dashboard HTML iframe) may set a narrower value;
    // default to DENY everywhere else.
    if !headers.contains_key(header::X_FRAME_OPTIONS) {
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    }
}

/// Applied to every response: Host/Origin validation against CSRF and DNS
/// rebinding, API data must never be cached by intermediaries, and the usual
/// browser hardening headers are set.
async fn security_headers(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if !host_allowed(&req, &state.config.allowed_hosts) || !origin_allowed(&req) {
        let mut response = (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden", "message": "request host or origin rejected" })),
        )
            .into_response();
        harden_headers(&mut response);
        return response;
    }
    let mut response = next.run(req).await;
    harden_headers(&mut response);
    response
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(web::index))
        .route("/app.css", get(web::app_css))
        .route("/app.js", get(web::app_js))
        .route("/cameras.js", get(web::cameras_js))
        .route("/healthz", get(healthz))
        .route("/api/v1/setup/status", get(setup::setup_status))
        .route("/api/v1/setup/admin", post(setup::setup_admin))
        .route("/api/v1/auth/login", post(auth::login))
        .route("/api/v1/auth/logout", post(auth::logout))
        .route("/api/v1/auth/me", get(auth::me))
        .route("/api/v1/auth/password", post(auth::change_own_password))
        .route(
            "/api/v1/users",
            get(users::list_users).post(users::create_user),
        )
        .route(
            "/api/v1/users/{id}",
            get(users::get_user)
                .patch(users::update_user)
                .delete(users::delete_user),
        )
        .route(
            "/api/v1/users/{id}/password",
            post(users::admin_set_password),
        )
        .route("/api/v1/users/{id}/groups", get(users::user_groups))
        .route(
            "/api/v1/groups",
            get(groups::list_groups).post(groups::create_group),
        )
        .route(
            "/api/v1/groups/{id}",
            get(groups::get_group)
                .patch(groups::update_group)
                .delete(groups::delete_group),
        )
        .route("/api/v1/groups/{id}/members", get(groups::list_members))
        .route(
            "/api/v1/groups/{id}/members/{user_id}",
            put(groups::add_member).delete(groups::remove_member),
        )
        .route(
            "/api/v1/sites",
            get(sites::list_sites).post(sites::create_site),
        )
        .route(
            "/api/v1/sites/{id}",
            get(sites::get_site)
                .patch(sites::update_site)
                .delete(sites::delete_site),
        )
        .route("/api/v1/sites/{id}/sync", post(sites::trigger_sync))
        .route("/api/v1/cameras", get(cameras::list_all_cameras))
        .route(
            "/api/v1/cameras/permitted",
            get(cameras::list_permitted_cameras),
        )
        .route(
            "/api/v1/sites/{id}/cameras/{entity_id}",
            put(cameras::update_camera),
        )
        .route(
            "/api/v1/sites/{id}/cameras/{entity_id}/snapshot",
            get(cameras::camera_snapshot),
        )
        .route("/api/v1/sites/{id}/entities", get(sites::list_entities))
        .route("/api/v1/sites/{id}/areas", get(sites::list_areas))
        .route("/api/v1/sites/{id}/devices", get(sites::list_devices))
        .route(
            "/api/v1/sites/{id}/devices/{device_id}/bucket",
            get(buckets::get_device_bucket).put(buckets::put_device_bucket),
        )
        .route(
            "/api/v1/buckets",
            get(buckets::list_buckets).post(buckets::create_bucket),
        )
        .route(
            "/api/v1/buckets/{id}",
            axum::routing::patch(buckets::update_bucket).delete(buckets::delete_bucket),
        )
        .route(
            "/api/v1/buckets/{id}/users/{user_id}",
            put(buckets::put_bucket_role).delete(buckets::delete_bucket_role),
        )
        .route(
            "/api/v1/buckets/{id}/groups/{group_id}",
            put(buckets::put_bucket_group_role).delete(buckets::delete_bucket_group_role),
        )
        .route(
            "/api/v1/dashboards",
            get(dashboards::list_dashboards).post(dashboards::create_dashboard),
        )
        .route(
            "/api/v1/dashboards/{id}",
            get(dashboards::get_dashboard)
                .patch(dashboards::update_dashboard)
                .delete(dashboards::delete_dashboard),
        )
        .route(
            "/api/v1/dashboards/{id}/groups",
            put(dashboards::put_dashboard_groups),
        )
        .route(
            "/api/v1/dashboards/{id}/html",
            get(dashboards::get_dashboard_html),
        )
        .route(
            "/api/v1/dashboards/{id}/live",
            get(dashboards::get_dashboard_live),
        )
        .route(
            "/api/v1/dashboards/{id}/history",
            get(dashboards::get_dashboard_history),
        )
        .route(
            "/api/v1/dashboards/{id}/cycle",
            get(dashboards::get_dashboard_cycle),
        )
        .route(
            "/api/v1/dashboards/{id}/source",
            get(dashboards::get_dashboard_source),
        )
        .route(
            "/api/v1/dashboards/{id}/actions",
            post(dashboards::dashboard_action),
        )
        .route(
            "/api/v1/api-tokens",
            get(api_tokens::list_tokens).post(api_tokens::create_token),
        )
        .route(
            "/api/v1/api-tokens/{id}",
            axum::routing::delete(api_tokens::revoke_token),
        )
        .route("/mcp", post(mcp::mcp_endpoint))
        .layer(axum::extract::DefaultBodyLimit::max(
            crate::dashboards::MAX_JSON_BODY_BYTES,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers,
        ))
        .with_state(state)
}

/// Liveness/readiness: reads real schema/table data from the SQLite file so a
/// missing, corrupt or detached database fails readiness, unlike `SELECT 1`.
/// This does not perform a write probe (to avoid harmful/noisy writes), so it
/// proves the database is present, readable and at the expected schema — not
/// that the filesystem is currently writable. Deliberately discloses no
/// version/build or row-count information.
async fn healthz(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    // Requires the `users` table (proves the schema exists and a real file
    // page is readable) and the sqlx migration history table.
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM users")
        .fetch_one(&state.pool)
        .await?;
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(&state.pool)
        .await?;
    Ok(Json(json!({ "ok": true })))
}
