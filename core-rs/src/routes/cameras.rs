//! Camera access settings and the permission-checked snapshot relay.
//!
//! Camera access is per camera and cookie-session only: API tokens and MCP
//! cannot fetch pictures or change camera access. Pictures are fetched from
//! Home Assistant server-side, checked before and after the fetch, never stored
//! or logged, and returned with no-store/nosniff headers.
//! Source-available, All Rights Reserved (see LICENSE).

use std::collections::{HashMap, HashSet};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Row, Sqlite};

use crate::auth::{self, AdminUser, CurrentUser};
use crate::error::AppError;
use crate::state::AppState;
use crate::visibility;

#[derive(Debug, Clone, Serialize)]
pub struct AdminCameraView {
    pub site_id: String,
    pub site_name: String,
    pub entity_id: String,
    pub name: String,
    pub device_id: Option<String>,
    pub outdoor: bool,
    pub selected_user_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PermittedCameraView {
    pub site_id: String,
    pub site_name: String,
    pub entity_id: String,
    pub name: String,
    pub device_id: Option<String>,
    pub outdoor: bool,
    pub snapshot_url: String,
}

fn camera_not_found() -> AppError {
    AppError::NotFound("camera not found".to_string())
}

fn admin_camera_view(row: &sqlx::sqlite::SqliteRow) -> Result<AdminCameraView, sqlx::Error> {
    Ok(AdminCameraView {
        site_id: row.try_get("site_id")?,
        site_name: row.try_get("site_name")?,
        entity_id: row.try_get("entity_id")?,
        name: row.try_get("name")?,
        device_id: row.try_get("device_id")?,
        outdoor: row.try_get::<i64, _>("outdoor")? != 0,
        selected_user_ids: Vec::new(),
    })
}

/// Admin-only: list every current camera with its site, name, outdoor flag and
/// selected user ids (camera names/settings are visible for management).
pub async fn list_all_cameras(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let rows = sqlx::query(
        "SELECT e.site_id AS site_id, s.name AS site_name, e.entity_id AS entity_id, \
                COALESCE(e.friendly_name, e.entity_id) AS name, \
                COALESCE(c.device_id, e.device_id) AS device_id, \
                COALESCE(c.outdoor, 0) AS outdoor \
         FROM entities e JOIN sites s ON s.id = e.site_id \
         LEFT JOIN cameras c ON c.site_id = e.site_id AND c.entity_id = e.entity_id \
         WHERE e.domain = 'camera' \
         ORDER BY s.name, e.site_id, e.entity_id",
    )
    .fetch_all(&state.pool)
    .await?;
    let selected_rows = sqlx::query(
        "SELECT site_id, entity_id, user_id FROM camera_selected_users \
         ORDER BY site_id, entity_id, user_id",
    )
    .fetch_all(&state.pool)
    .await?;
    let mut selected: HashMap<(String, String), Vec<String>> = HashMap::new();
    for row in &selected_rows {
        let key = (
            row.try_get::<String, _>("site_id")?,
            row.try_get::<String, _>("entity_id")?,
        );
        selected
            .entry(key)
            .or_default()
            .push(row.try_get("user_id")?);
    }
    let mut cameras = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut view = admin_camera_view(row)?;
        view.selected_user_ids = selected
            .remove(&(view.site_id.clone(), view.entity_id.clone()))
            .unwrap_or_default();
        cameras.push(view);
    }
    Ok(Json(serde_json::json!({
        "total": cameras.len(),
        "cameras": cameras,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateCameraRequest {
    pub outdoor: bool,
    pub selected_user_ids: Vec<String>,
}

fn normalize_user_ids(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for id in raw {
        if seen.insert(id.clone()) {
            ids.push(id.clone());
        }
    }
    ids
}

/// Admin-only: replace one camera's outdoor flag and selected user list.
/// Unknown users and child/guest users on an indoor camera are rejected (422).
pub async fn update_camera(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((site_id, entity_id)): Path<(String, String)>,
    Json(req): Json<UpdateCameraRequest>,
) -> Result<Json<AdminCameraView>, AppError> {
    let selected_user_ids = normalize_user_ids(&req.selected_user_ids);
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let camera = sqlx::query(
        "SELECT e.device_id AS device_id FROM entities e \
         WHERE e.site_id = ? AND e.entity_id = ? AND e.domain = 'camera'",
    )
    .bind(&site_id)
    .bind(&entity_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(camera) = camera else {
        tx.rollback().await?;
        return Err(camera_not_found());
    };
    let device_id: Option<String> = camera.try_get("device_id")?;
    if !selected_user_ids.is_empty() {
        if let Some(device_id) = device_id.as_deref() {
            let present: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM devices \
                 WHERE site_id = ? AND device_id = ? AND absent = 0",
            )
            .bind(&site_id)
            .bind(device_id)
            .fetch_optional(&mut *tx)
            .await?;
            if present.is_none() {
                tx.rollback().await?;
                return Err(AppError::Unprocessable(
                    "camera device is absent or missing; wait for a sync to confirm it before selecting users"
                        .to_string(),
                ));
            }
        }
    }

    for user_id in &selected_user_ids {
        let row = sqlx::query("SELECT kind FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Err(AppError::Unprocessable(format!(
                "unknown user id: {user_id}"
            )));
        };
        let kind: String = row.try_get("kind")?;
        if !req.outdoor && kind != "adult" {
            tx.rollback().await?;
            return Err(AppError::Unprocessable(
                "child and guest users cannot be selected for an indoor camera".to_string(),
            ));
        }
    }

    sqlx::query(
        "INSERT INTO cameras (site_id, entity_id, device_id, outdoor) VALUES (?, ?, ?, ?) \
         ON CONFLICT(site_id, entity_id) DO UPDATE SET \
           device_id = excluded.device_id, outdoor = excluded.outdoor",
    )
    .bind(&site_id)
    .bind(&entity_id)
    .bind(&device_id)
    .bind(req.outdoor as i64)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM camera_selected_users WHERE site_id = ? AND entity_id = ?")
        .bind(&site_id)
        .bind(&entity_id)
        .execute(&mut *tx)
        .await?;
    let now = auth::now_iso();
    for user_id in &selected_user_ids {
        sqlx::query(
            "INSERT INTO camera_selected_users (site_id, entity_id, user_id, added_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&site_id)
        .bind(&entity_id)
        .bind(user_id)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }

    let row = sqlx::query(
        "SELECT e.site_id AS site_id, s.name AS site_name, e.entity_id AS entity_id, \
                COALESCE(e.friendly_name, e.entity_id) AS name, \
                COALESCE(c.device_id, e.device_id) AS device_id, \
                COALESCE(c.outdoor, 0) AS outdoor \
         FROM entities e JOIN sites s ON s.id = e.site_id \
         LEFT JOIN cameras c ON c.site_id = e.site_id AND c.entity_id = e.entity_id \
         WHERE e.site_id = ? AND e.entity_id = ? AND e.domain = 'camera'",
    )
    .bind(&site_id)
    .bind(&entity_id)
    .fetch_one(&mut *tx)
    .await?;
    let mut view = admin_camera_view(&row)?;
    let stored_ids: Vec<String> = sqlx::query_scalar(
        "SELECT user_id FROM camera_selected_users \
         WHERE site_id = ? AND entity_id = ? ORDER BY user_id",
    )
    .bind(&site_id)
    .bind(&entity_id)
    .fetch_all(&mut *tx)
    .await?;
    view.selected_user_ids = stored_ids;
    tx.commit().await?;
    Ok(Json(view))
}

/// Any signed-in user: the cameras they are currently permitted to see (rule 2
/// applied to every account, including admins). Empty when none.
pub async fn list_permitted_cameras(
    State(state): State<AppState>,
    current: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT e.site_id AS site_id, s.name AS site_name, e.entity_id AS entity_id, \
                COALESCE(e.friendly_name, e.entity_id) AS name, \
                COALESCE(c.device_id, e.device_id) AS device_id, \
                c.outdoor AS outdoor \
         FROM entities e \
         JOIN sites s ON s.id = e.site_id \
         JOIN cameras c ON c.site_id = e.site_id AND c.entity_id = e.entity_id \
         WHERE e.domain = 'camera' \
           AND NOT EXISTS (SELECT 1 FROM devices d \
             WHERE d.site_id = e.site_id AND d.device_id = e.device_id \
               AND d.absent = 1) AND ",
    );
    visibility::push_camera_rule(&mut qb, &current.user.id);
    qb.push(" ORDER BY s.name, e.site_id, e.entity_id");
    let rows = qb.build().fetch_all(&state.pool).await?;
    let cameras = rows
        .iter()
        .map(|row| {
            let site_id: String = row.try_get("site_id")?;
            let entity_id: String = row.try_get("entity_id")?;
            Ok(PermittedCameraView {
                snapshot_url: format!("/api/v1/sites/{site_id}/cameras/{entity_id}/snapshot"),
                site_id,
                site_name: row.try_get("site_name")?,
                entity_id,
                name: row.try_get("name")?,
                device_id: row.try_get("device_id")?,
                outdoor: row.try_get::<i64, _>("outdoor")? != 0,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(Json(serde_json::json!({
        "total": cameras.len(),
        "cameras": cameras,
    })))
}

/// Cookie-session-only snapshot relay. Permission is checked before the HA
/// fetch and again after it, before any bytes leave the server. Denial and a
/// nonexistent camera are the same 404.
pub async fn camera_snapshot(
    State(state): State<AppState>,
    current: CurrentUser,
    Path((site_id, entity_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    if !entity_id.starts_with("camera.") || !crate::live::valid_entity_id(&entity_id) {
        return Err(camera_not_found());
    }
    let permitted = {
        let mut conn = state.pool.acquire().await?;
        visibility::camera_permitted(&mut conn, &current.user, &site_id, &entity_id).await?
    };
    if !permitted {
        return Err(camera_not_found());
    }
    let Some((url, token)) = crate::live::load_connection(&state, &site_id).await? else {
        return Err(AppError::Internal(
            "camera snapshot unavailable".to_string(),
        ));
    };
    let snapshot =
        crate::connector::fetch_camera_snapshot(&state.http, &url, token.as_str(), &entity_id)
            .await
            .map_err(|_| AppError::Internal("camera snapshot unavailable".to_string()))?;
    // Revalidate the exact session, account security version and camera
    // permission after the fetch, before any bytes leave the server. Logout,
    // password reset, deactivation, kind change or revocation that happened
    // while Home Assistant answered must win.
    let still_permitted = {
        let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
        let live_user = match auth::revalidate_session_in_tx(
            &mut tx,
            &current.token_hash,
            &current.user.id,
            current.security_version,
            false,
        )
        .await
        {
            Ok(user) => user,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        let permitted =
            match visibility::camera_permitted(&mut tx, &live_user, &site_id, &entity_id).await {
                Ok(permitted) => permitted,
                Err(err) => {
                    let _ = tx.rollback().await;
                    return Err(err);
                }
            };
        tx.rollback().await?;
        permitted
    };
    if !still_permitted {
        return Err(camera_not_found());
    }
    let mut response = Response::new(Body::from(snapshot.bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(snapshot.content_type),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(response)
}
