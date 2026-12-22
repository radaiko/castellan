//! Sandboxed HTML dashboard routes. Admin-only mutations; reads are
//! authenticated and filtered by group grants. Stored HTML is served as-is
//! under a strict sandboxing CSP (the security boundary).
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, State};
use axum::http::header::{
    HeaderValue, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;

use crate::auth::{AdminUser, CurrentUser};
use crate::dashboards::{self, CreateDashboardInput, DashboardView, UpdateDashboardInput};
use crate::error::AppError;
use crate::state::AppState;

pub const DASHBOARD_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; font-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'";

#[derive(Deserialize)]
pub struct CreateDashboardRequest {
    pub site_id: String,
    pub name: String,
    pub html: String,
    pub slug: Option<String>,
    pub group_ids: Option<Vec<String>>,
}

pub async fn create_dashboard(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateDashboardRequest>,
) -> Result<(StatusCode, Json<DashboardView>), AppError> {
    let view = dashboards::create_dashboard(
        &state,
        &admin.0.user.id,
        CreateDashboardInput {
            site_id: req.site_id,
            name: req.name,
            html: req.html,
            slug: req.slug,
            group_ids: req.group_ids,
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(view)))
}

pub async fn list_dashboards(
    State(state): State<AppState>,
    current: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let list = dashboards::list_dashboards(&state, &current.user).await?;
    Ok(Json(serde_json::json!({
        "total": list.len(),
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
    pub name: Option<String>,
    pub slug: Option<String>,
    pub html: Option<String>,
    pub group_ids: Option<Vec<String>>,
}

pub async fn update_dashboard(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateDashboardRequest>,
) -> Result<Json<DashboardView>, AppError> {
    let view = dashboards::update_dashboard(
        &state,
        &id,
        UpdateDashboardInput {
            name: req.name,
            slug: req.slug,
            html: req.html,
            group_ids: req.group_ids,
        },
    )
    .await?;
    Ok(Json(view))
}

pub async fn delete_dashboard(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    if dashboards::delete_dashboard(&state, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::NotFound("dashboard not found".to_string()))
    }
}

#[derive(Deserialize)]
pub struct DashboardGroupsRequest {
    pub group_ids: Vec<String>,
}

pub async fn put_dashboard_groups(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<DashboardGroupsRequest>,
) -> Result<Json<DashboardView>, AppError> {
    dashboards::set_dashboard_groups(&state, &id, &req.group_ids)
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
    Ok(response)
}
