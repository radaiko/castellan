//! HTTP routes. Source-available, All Rights Reserved (see LICENSE).

pub mod api_tokens;
pub mod auth;
pub mod dashboards;
pub mod groups;
pub mod mcp;
pub mod sites;
pub mod users;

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

/// Defense-in-depth CSRF check for state-changing methods: a request carrying
/// an `Origin` (or `Sec-Fetch-Site: cross-site`) that does not match the host
/// it was sent to is rejected before it reaches a handler. Requests without an
/// `Origin` header (curl, same-origin navigations) are allowed; browsers always
/// send `Origin` on cross-origin POST/PUT/PATCH/DELETE.
fn origin_allowed(req: &Request) -> bool {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    if let Some(site) = req.headers().get("sec-fetch-site") {
        if let Ok(site) = site.to_str() {
            if site.eq_ignore_ascii_case("cross-site") {
                return false;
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
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
}

/// Applied to every response: API data must never be cached by intermediaries,
/// the usual browser hardening headers are set even though this is a JSON API,
/// and cross-origin state-changing requests are rejected.
async fn security_headers(req: Request, next: Next) -> Response {
    if !origin_allowed(&req) {
        let mut response = (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden", "message": "cross-origin request rejected" })),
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
        .route("/healthz", get(healthz))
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
        .route("/api/v1/sites/{id}/entities", get(sites::list_entities))
        .route("/api/v1/sites/{id}/areas", get(sites::list_areas))
        .route("/api/v1/sites/{id}/devices", get(sites::list_devices))
        .route(
            "/api/v1/sites/{id}/devices/{device_id}/groups",
            get(sites::get_device_groups).put(sites::put_device_groups),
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
            "/api/v1/api-tokens",
            get(api_tokens::list_tokens).post(api_tokens::create_token),
        )
        .route(
            "/api/v1/api-tokens/{id}",
            axum::routing::delete(api_tokens::revoke_token),
        )
        .route("/mcp", post(mcp::mcp_endpoint))
        .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// Liveness/readiness: also touches the database so a detached or read-only
/// volume turns the container unhealthy instead of silently reporting OK.
/// Deliberately exposes no version/build information.
async fn healthz(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.pool)
        .await?;
    Ok(Json(json!({ "ok": true })))
}
