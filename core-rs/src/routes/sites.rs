//! Site registry and read-only inventory routes. Mutations are admin-only;
//! site/inventory reads are authenticated and filtered by device visibility.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth::{self, AdminUser, CurrentUser};
use crate::connector;
use crate::error::{is_unique_violation, AppError};
use crate::models::{SiteView, SITE_COLUMNS};
use crate::state::AppState;
use crate::sync;
use crate::visibility;

fn validate_site_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
        return Err(AppError::Unprocessable(
            "name must be 1-80 characters and contain no control characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

/// Only an environment variable *name* is stored. A name must be well formed,
/// not a reserved Castellan/system variable, and present in the operator's
/// allowlist (`CASTELLAN_TOKEN_ENVS`) so a site can never be pointed at
/// unrelated process secrets even with an attacker-controlled destination.
pub fn validate_token_env(raw: &str, allowed: &[String]) -> Result<String, AppError> {
    let name = crate::config::validate_token_env_name(raw).map_err(AppError::Unprocessable)?;
    if !allowed.iter().any(|a| a == &name) {
        return Err(AppError::Unprocessable(
            "token_env must be listed in the operator allowlist CASTELLAN_TOKEN_ENVS".to_string(),
        ));
    }
    Ok(name)
}

fn validate_url(raw: &str) -> Result<String, AppError> {
    connector::validate_base_url(raw).map_err(AppError::Unprocessable)
}

pub async fn list_sites(
    State(state): State<AppState>,
    current: CurrentUser,
    Query(params): Query<ListParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (limit, offset) = visibility::validate_page(params.limit, params.offset)?;
    let (total, sites) =
        visibility::list_visible_sites_page(&state, &current.user, limit, offset).await?;
    let sites: Vec<_> = sites
        .iter()
        .map(|site| visibility::site_json_for_user(site, &current.user))
        .collect();
    Ok(Json(serde_json::json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "sites": sites,
    })))
}

#[derive(Deserialize)]
pub struct ListParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Deserialize)]
pub struct CreateSiteRequest {
    pub name: String,
    pub url: String,
    pub token_env: String,
}

pub async fn create_site(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateSiteRequest>,
) -> Result<(StatusCode, Json<SiteView>), AppError> {
    let name = validate_site_name(&req.name)?;
    let url = validate_url(&req.url)?;
    let token_env = validate_token_env(&req.token_env, &state.config.allowed_token_envs)?;
    // Reserve a sync slot before writing anything so a saturated sync queue
    // returns 429 without leaving a persisted site behind.
    let slot = state.try_sync_slot()?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = auth::now_iso();

    // Site and its initial status row are created atomically, so a failure
    // cannot leave a site without status (the later sync then always has a
    // status row to update). Admin authorization is revalidated under the same
    // write lock, so a stale admin cannot create a site after demotion.
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let result = sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&url)
    .bind(&token_env)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await?;
            return Err(AppError::Conflict("site name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    sqlx::query("INSERT INTO site_status (site_id) VALUES (?)")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if let Some(gate) = &state.test_hooks.after_create_site_commit {
        gate.pass().await;
    }

    // Creation is already committed and is the authorization linearization
    // point: never turn a post-commit sync failure (for example the admin was
    // demoted while this request was in flight) into a failure of the create.
    // The outbound sync request itself cannot be cancelled retroactively, but
    // any sync write is still re-authorized/revision-gated inside its own
    // transaction. Return an actual read-back of the stored site/status so the
    // caller sees accurate sync state (ok=false if the sync did not commit).
    match sync::sync_site_with_slot(&state, &id, slot, Some(&admin.0)).await {
        Ok(site) => Ok((StatusCode::CREATED, Json(site))),
        Err(sync_err) => match sync::load_site(&state, &id).await? {
            Some(site) => Ok((StatusCode::CREATED, Json(site))),
            None => Err(sync_err),
        },
    }
}

pub async fn get_site(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let site = visibility::get_visible_site(&state, &id, &current.user)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;
    Ok(Json(visibility::site_json_for_user(&site, &current.user)))
}

#[derive(Deserialize)]
pub struct UpdateSiteRequest {
    pub name: Option<String>,
    pub url: Option<String>,
    pub token_env: Option<String>,
}

pub async fn update_site(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateSiteRequest>,
) -> Result<Json<SiteView>, AppError> {
    use sqlx::Row;
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let row = sqlx::query("SELECT name, url, token_env, revision FROM sites WHERE id = ?")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;
    let old_name: String = row.try_get("name")?;
    let old_url: String = row.try_get("url")?;
    let old_token_env: String = row.try_get("token_env")?;
    let name = match &req.name {
        Some(raw) => validate_site_name(raw)?,
        None => old_name,
    };
    let url = match &req.url {
        Some(raw) => validate_url(raw)?,
        None => old_url.clone(),
    };
    let token_env = match &req.token_env {
        Some(raw) => validate_token_env(raw, &state.config.allowed_token_envs)?,
        None => old_token_env.clone(),
    };
    let connection_changed = url != old_url || token_env != old_token_env;
    let result = sqlx::query(
        "UPDATE sites SET name = ?, url = ?, token_env = ?, updated_at = ?, \
         revision = revision + 1 WHERE id = ?",
    )
    .bind(&name)
    .bind(&url)
    .bind(&token_env)
    .bind(auth::now_iso())
    .bind(&id)
    .execute(&mut *tx)
    .await;
    match result {
        Ok(done) if done.rows_affected() == 1 => {}
        Ok(_) => return Err(AppError::NotFound("site not found".to_string())),
        Err(err) if is_unique_violation(&err) => {
            return Err(AppError::Conflict("site name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    if connection_changed {
        // The old inventory belongs to the previous HA destination/token. A
        // replacement instance can reuse the same HA device IDs, so keeping
        // grants or entities would transfer access to different physical
        // devices. Clear everything transactionally; the revision bump above
        // also causes any in-flight sync for the old configuration to discard
        // its result.
        sqlx::query("DELETE FROM device_group_access WHERE site_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM entities WHERE site_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM areas WHERE site_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM floors WHERE site_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM devices WHERE site_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE site_status SET ok = 0, error = 'configuration changed; sync pending', \
             ha_version = NULL, location_name = NULL, entity_count = 0, \
             unavailable_count = 0, area_count = 0, floor_count = 0, last_seen_at = NULL \
             WHERE site_id = ?",
        )
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    sync::load_site(&state, &id)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))
}

pub async fn delete_site(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let result = sqlx::query("DELETE FROM sites WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AppError::NotFound("site not found".to_string()));
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn trigger_sync(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<SiteView>, AppError> {
    // Authorize against the live admin session/serialization point before
    // attempting any outbound sync work.
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    tx.commit().await?;
    if let Some(gate) = &state.test_hooks.after_sync_authorize {
        gate.pass().await;
    }
    Ok(Json(sync::sync_site(&state, &id, Some(&admin.0)).await?))
}

#[derive(Deserialize)]
pub struct EntityParams {
    pub domain: Option<String>,
    pub q: Option<String>,
    pub area_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Serialize)]
pub struct EntityView {
    pub entity_id: String,
    pub domain: String,
    pub friendly_name: Option<String>,
    pub state: Option<String>,
    pub device_id: Option<String>,
    pub area_id: Option<String>,
    pub area_name: Option<String>,
    pub floor_id: Option<String>,
    pub floor_name: Option<String>,
    pub last_updated: Option<String>,
}

pub async fn list_entities(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
    Query(params): Query<EntityParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let filters = visibility::validate_entity_filters(
        params.domain.as_deref(),
        params.area_id.as_deref(),
        params.q.as_deref(),
        params.limit,
        params.offset,
    )?;
    let page = visibility::list_visible_entities(&state, &id, &current.user, &filters)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;
    Ok(Json(serde_json::json!({
        "total": page.total,
        "limit": page.limit,
        "offset": page.offset,
        "entities": page.entities,
    })))
}

#[derive(Deserialize)]
pub struct PageParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Areas and floors use independent pagination so offset/limit for one
/// collection never truncates or skips the other.
#[derive(Deserialize)]
pub struct AreasParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub area_limit: Option<i64>,
    pub area_offset: Option<i64>,
    pub floor_limit: Option<i64>,
    pub floor_offset: Option<i64>,
}

pub async fn list_areas(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
    Query(params): Query<AreasParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (area_limit, area_offset, floor_limit, floor_offset) =
        visibility::validate_area_page_params(
            params.limit,
            params.offset,
            params.area_limit,
            params.area_offset,
            params.floor_limit,
            params.floor_offset,
        )?;
    let page = visibility::list_visible_areas_page(
        &state,
        &id,
        &current.user,
        area_limit,
        area_offset,
        floor_limit,
        floor_offset,
    )
    .await?
    .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;
    Ok(Json(
        serde_json::to_value(page).unwrap_or(serde_json::Value::Null),
    ))
}

pub async fn list_devices(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
    Query(params): Query<PageParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (limit, offset) = visibility::validate_page(params.limit, params.offset)?;
    let (total, devices) =
        visibility::list_visible_devices_page(&state, &id, &current.user, limit, offset)
            .await?
            .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;
    Ok(Json(serde_json::json!({
        "site_id": id,
        "total": total,
        "limit": limit,
        "offset": offset,
        "devices": devices,
    })))
}

#[derive(Deserialize)]
pub struct DeviceGroupsRequest {
    pub group_ids: Vec<String>,
}

pub async fn get_device_groups(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path((site_id, device_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let group_ids = visibility::list_device_groups(&state, &site_id, &device_id)
        .await?
        .ok_or_else(|| AppError::NotFound("device not found".to_string()))?;
    Ok(Json(serde_json::json!({
        "site_id": site_id,
        "device_id": device_id,
        "group_ids": group_ids,
    })))
}

pub async fn put_device_groups(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((site_id, device_id)): Path<(String, String)>,
    Json(req): Json<DeviceGroupsRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let group_ids =
        visibility::set_device_groups(&state, &admin.0, &site_id, &device_id, &req.group_ids)
            .await?
            .ok_or_else(|| AppError::NotFound("device not found".to_string()))?;
    Ok(Json(serde_json::json!({
        "site_id": site_id,
        "device_id": device_id,
        "group_ids": group_ids,
    })))
}

// Referenced so the shared column list stays single-sourced.
#[allow(dead_code)]
const _SITE_COLUMNS: &str = SITE_COLUMNS;
