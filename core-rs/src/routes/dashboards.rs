//! Sandboxed HTML dashboard routes. Admin-only authoring/mutations; reads are
//! authenticated and filtered by group grants. Stored HTML is arbitrary
//! (possibly AI-generated) content: the sandbox CSP isolates it from Castellan,
//! but does NOT permission-filter the data copied into it for viewers.
//! Sharing or changing HTML of a shared dashboard therefore requires an
//! explicit disclosure acknowledgement from a trusted admin.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, Query, State};
use axum::http::header::{
    HeaderValue, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;

use crate::auth::{AdminUser, CurrentUser};
use crate::dashboards::{self, CreateDashboardInput, DashboardView, UpdateDashboardInput};
use crate::error::AppError;
use crate::state::AppState;
use crate::visibility;

/// Scripts are disabled entirely for now: even "sandboxed" scripts can copy
/// dashboard content and navigate themselves to an attacker URL to exfiltrate
/// it. `sandbox` without `allow-scripts`/`allow-same-origin` gives the document
/// an opaque origin with no script execution; the remaining directives block
/// network fetch, form submission, child frames, plugins, objects and base-URL
/// escape. `navigate-to 'none'` is retained only as a forward-compatible extra;
/// browsers do not broadly support it, so it is NOT relied on. Static HTML can
/// still contain links or meta refreshes that navigate the iframe itself (and
/// cannot navigate the top-level page under `sandbox`), which is treated as
/// deliberate static content rather than a script escape hatch.
pub const DASHBOARD_CSP: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'; frame-src 'none'; child-src 'none'; object-src 'none'; navigate-to 'none'; frame-ancestors 'self'";

#[derive(Deserialize)]
pub struct CreateDashboardRequest {
    pub site_id: String,
    pub name: String,
    pub html: String,
    pub slug: Option<String>,
    pub group_ids: Option<Vec<String>>,
    #[serde(default)]
    pub acknowledge_data_disclosure: bool,
}

pub async fn create_dashboard(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateDashboardRequest>,
) -> Result<(StatusCode, Json<DashboardView>), AppError> {
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    let view = dashboards::create_dashboard(
        &state,
        &admin.0.user.id,
        CreateDashboardInput {
            site_id: req.site_id,
            name: req.name,
            html: req.html,
            slug: req.slug,
            group_ids: req.group_ids,
            acknowledge_data_disclosure: req.acknowledge_data_disclosure,
        },
        Some(&write_auth),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(view)))
}

#[derive(Deserialize)]
pub struct ListParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn list_dashboards(
    State(state): State<AppState>,
    current: CurrentUser,
    Query(params): Query<ListParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (limit, offset) = visibility::validate_page(params.limit, params.offset)?;
    let (total, list) = dashboards::list_dashboards(&state, &current.user, limit, offset).await?;
    Ok(Json(serde_json::json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "dashboards": list,
    })))
}

pub async fn get_dashboard(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<DashboardView>, AppError> {
    dashboards::get_dashboard(&state, &id, &current.user)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))
}

#[derive(Deserialize)]
pub struct UpdateDashboardRequest {
    pub expected_revision: Option<i64>,
    pub name: Option<String>,
    pub slug: Option<String>,
    pub html: Option<String>,
    pub group_ids: Option<Vec<String>>,
    #[serde(default)]
    pub acknowledge_data_disclosure: bool,
}

pub async fn update_dashboard(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateDashboardRequest>,
) -> Result<Json<DashboardView>, AppError> {
    let expected_revision = req.expected_revision.ok_or_else(|| {
        AppError::Unprocessable(
            "expected_revision is required for dashboard updates; load the dashboard first \
             and send its current revision"
                .to_string(),
        )
    })?;
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    let view = dashboards::update_dashboard(
        &state,
        &id,
        UpdateDashboardInput {
            expected_revision,
            name: req.name,
            slug: req.slug,
            html: req.html,
            group_ids: req.group_ids,
            acknowledge_data_disclosure: req.acknowledge_data_disclosure,
        },
        Some(&write_auth),
    )
    .await?;
    Ok(Json(view))
}

pub async fn delete_dashboard(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    if dashboards::delete_dashboard(&state, &id, Some(&write_auth)).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::NotFound("dashboard not found".to_string()))
    }
}

#[derive(Deserialize)]
pub struct DashboardGroupsRequest {
    pub group_ids: Vec<String>,
    #[serde(default)]
    pub acknowledge_data_disclosure: bool,
}

pub async fn put_dashboard_groups(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<DashboardGroupsRequest>,
) -> Result<Json<DashboardView>, AppError> {
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    dashboards::set_dashboard_groups(
        &state,
        &id,
        &req.group_ids,
        req.acknowledge_data_disclosure,
        Some(&write_auth),
    )
    .await?
    .map(Json)
    .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))
}

pub async fn get_dashboard_html(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let html = dashboards::get_dashboard_html(&state, &id, &current.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    let mut response = Response::new(axum::body::Body::from(html));
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DASHBOARD_CSP),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // Same-origin framing is required so the Castellan PWA can render the
    // sandboxed HTML in an iframe; other responses keep X-Frame-Options: DENY.
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
    Ok(response)
}
