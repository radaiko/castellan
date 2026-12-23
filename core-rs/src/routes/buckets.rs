//! Device bucket administration and device-to-bucket assignment.
//!
//! Buckets are organizational only: roles are explicit per bucket and never
//! inherited from ancestors. All mutations are admin-only and revalidate the
//! admin inside the same `BEGIN IMMEDIATE` transaction as every write.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection};

use crate::auth::{self, AdminUser};
use crate::dashboards::WriteAuth;
use crate::error::{is_unique_violation, AppError};
use crate::state::AppState;
use crate::visibility;

const MAX_DEPTH: usize = 8;

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct BucketRoleView {
    pub user_id: String,
    pub username: String,
    pub display_name: Option<String>,
    pub role: String,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct BucketGroupRoleView {
    pub group_id: String,
    pub name: String,
    pub description: Option<String>,
    pub role: String,
}

#[derive(Serialize, Debug, Clone)]
pub struct BucketView {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub is_system: bool,
    pub device_count: i64,
    pub child_count: i64,
    pub roles: Vec<BucketRoleView>,
    pub group_roles: Vec<BucketGroupRoleView>,
}

#[derive(Deserialize)]
pub struct CreateBucketRequest {
    pub name: String,
    pub parent_id: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateBucketRequest {
    pub name: Option<String>,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub clear_parent: bool,
}

#[derive(Deserialize)]
pub struct RoleRequest {
    pub role: String,
}

#[derive(Deserialize)]
pub struct DeviceBucketRequest {
    pub bucket_id: String,
}

fn validate_bucket_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
        return Err(AppError::Unprocessable(
            "bucket name must be 1-80 characters and contain no control characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

fn validate_role(raw: &str) -> Result<&'static str, AppError> {
    match raw.trim() {
        "viewer" => Ok("viewer"),
        "interacter" => Ok("interacter"),
        _ => Err(AppError::Unprocessable(
            "role must be viewer or interacter".to_string(),
        )),
    }
}

async fn bucket_brief(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<(String, String, Option<String>, bool)>, AppError> {
    let row = sqlx::query("SELECT id, name, parent_id, is_system FROM buckets WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    row.map(|r| {
        Ok::<_, sqlx::Error>((
            r.try_get("id")?,
            r.try_get("name")?,
            r.try_get("parent_id")?,
            r.try_get::<i64, _>("is_system")? != 0,
        ))
    })
    .transpose()
    .map_err(Into::into)
}

/// Validate a proposed parent for `bucket_id` (None for create). Checks
/// existence, self-parenting, cycles and maximum depth inside the write tx.
async fn validate_parent(
    conn: &mut SqliteConnection,
    bucket_id: Option<&str>,
    parent_id: Option<&str>,
) -> Result<(), AppError> {
    let Some(parent_id) = parent_id else {
        return Ok(());
    };
    if let Some(bucket_id) = bucket_id {
        if bucket_id == parent_id {
            return Err(AppError::Unprocessable(
                "a bucket cannot be its own parent".to_string(),
            ));
        }
    }
    // Walk the ancestor chain of the proposed parent.
    let mut current = Some(parent_id.to_string());
    let mut parent_depth = 0usize;
    while let Some(id) = current {
        parent_depth += 1;
        if let Some(bucket_id) = bucket_id {
            if id == bucket_id {
                return Err(AppError::Unprocessable(
                    "bucket parent would create a cycle".to_string(),
                ));
            }
        }
        if parent_depth >= MAX_DEPTH {
            return Err(AppError::Unprocessable(format!(
                "bucket nesting may be at most {MAX_DEPTH} levels deep"
            )));
        }
        let found: Option<Option<String>> =
            sqlx::query_scalar("SELECT parent_id FROM buckets WHERE id = ?")
                .bind(&id)
                .fetch_optional(&mut *conn)
                .await?;
        match found {
            Some(parent) => current = parent,
            None => {
                return Err(AppError::Unprocessable(
                    "parent bucket does not exist".to_string(),
                ))
            }
        }
    }
    // Moving an existing bucket must also keep its whole subtree within the
    // depth bound.
    if let Some(bucket_id) = bucket_id {
        let subtree: (i64,) = sqlx::query_as(
            "WITH RECURSIVE sub(id, d) AS ( \
                 SELECT id, 0 FROM buckets WHERE id = ? \
                 UNION ALL \
                 SELECT c.id, sub.d + 1 FROM buckets c JOIN sub ON c.parent_id = sub.id \
                 WHERE sub.d < 32) \
             SELECT COALESCE(MAX(d), 0) FROM sub",
        )
        .bind(bucket_id)
        .fetch_one(&mut *conn)
        .await?;
        let new_depth = parent_depth + 1;
        if new_depth + subtree.0 as usize > MAX_DEPTH {
            return Err(AppError::Unprocessable(format!(
                "bucket nesting may be at most {MAX_DEPTH} levels deep"
            )));
        }
    }
    Ok(())
}

pub(crate) async fn bucket_view(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<BucketView, AppError> {
    let row = sqlx::query(
        "SELECT b.id AS id, b.name AS name, b.parent_id AS parent_id, \
                b.is_system AS is_system, \
                (SELECT COUNT(*) FROM devices d WHERE d.bucket_id = b.id) AS device_count, \
                (SELECT COUNT(*) FROM buckets c WHERE c.parent_id = b.id) AS child_count \
         FROM buckets b WHERE b.id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::NotFound("bucket not found".to_string()))?;
    let role_rows = sqlx::query(
        "SELECT bur.user_id AS user_id, u.username AS username, \
                u.display_name AS display_name, bur.role AS role \
         FROM bucket_user_roles bur JOIN users u ON u.id = bur.user_id \
         WHERE bur.bucket_id = ? ORDER BY u.username",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let roles = role_rows
        .iter()
        .map(|r| {
            Ok(BucketRoleView {
                user_id: r.try_get("user_id")?,
                username: r.try_get("username")?,
                display_name: r.try_get("display_name")?,
                role: r.try_get("role")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    let group_role_rows = sqlx::query(
        "SELECT bgr.group_id AS group_id, g.name AS name, g.description AS description, \
                bgr.role AS role \
         FROM bucket_group_roles bgr JOIN groups g ON g.id = bgr.group_id \
         WHERE bgr.bucket_id = ? ORDER BY g.name",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let group_roles = group_role_rows
        .iter()
        .map(|r| {
            Ok(BucketGroupRoleView {
                group_id: r.try_get("group_id")?,
                name: r.try_get("name")?,
                description: r.try_get("description")?,
                role: r.try_get("role")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(BucketView {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        parent_id: row.try_get("parent_id")?,
        is_system: row.try_get::<i64, _>("is_system")? != 0,
        device_count: row.try_get("device_count")?,
        child_count: row.try_get("child_count")?,
        roles,
        group_roles,
    })
}

/// All bucket views (including roles and group_roles), ordered by name. Shared
/// by the admin REST listing and the MCP `list_buckets` tool.
pub async fn list_bucket_views(state: &AppState) -> Result<Vec<BucketView>, AppError> {
    let mut tx = state.pool.begin().await?;
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM buckets ORDER BY name, id")
        .fetch_all(&mut *tx)
        .await?;
    let mut buckets = Vec::with_capacity(ids.len());
    for id in ids {
        buckets.push(bucket_view(&mut tx, &id).await?);
    }
    tx.commit().await?;
    Ok(buckets)
}

/// Create a bucket inside an immediate transaction, authorizing the session or
/// API-token write credential live before any write.
pub async fn create_bucket_authorized(
    state: &AppState,
    write_auth: &WriteAuth<'_>,
    name: &str,
    parent_id: Option<&str>,
) -> Result<BucketView, AppError> {
    let name = validate_bucket_name(name)?;
    let parent_id = parent_id
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let id = uuid::Uuid::new_v4().to_string();
    let now = auth::now_iso();
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    crate::dashboards::authorize_write_in_tx(&mut tx, Some(write_auth)).await?;
    validate_parent(&mut tx, None, parent_id.as_deref()).await?;
    let result = sqlx::query(
        "INSERT INTO buckets (id, name, parent_id, is_system, created_at, updated_at) \
         VALUES (?, ?, ?, 0, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&parent_id)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            return Err(AppError::Conflict("bucket name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    let view = bucket_view(&mut tx, &id).await?;
    tx.commit().await?;
    Ok(view)
}

pub async fn update_bucket_authorized(
    state: &AppState,
    write_auth: &WriteAuth<'_>,
    id: &str,
    req: UpdateBucketRequest,
) -> Result<BucketView, AppError> {
    if req.parent_id.is_some() && req.clear_parent {
        return Err(AppError::Unprocessable(
            "send either parent_id or clear_parent, not both".to_string(),
        ));
    }
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    crate::dashboards::authorize_write_in_tx(&mut tx, Some(write_auth)).await?;
    let Some((_, existing_name, existing_parent, is_system)) = bucket_brief(&mut tx, id).await?
    else {
        return Err(AppError::NotFound("bucket not found".to_string()));
    };
    let name = match &req.name {
        Some(raw) => validate_bucket_name(raw)?,
        None => existing_name.clone(),
    };
    let parent_change = req.clear_parent || req.parent_id.is_some();
    let new_parent = if req.clear_parent {
        None
    } else if let Some(raw) = req.parent_id.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    } else {
        existing_parent.clone()
    };
    if is_system && (name != existing_name || parent_change) {
        return Err(AppError::Unprocessable(
            "the system Unassigned bucket cannot be renamed or reparented".to_string(),
        ));
    }
    if parent_change {
        validate_parent(&mut tx, Some(id), new_parent.as_deref()).await?;
    }
    let result =
        sqlx::query("UPDATE buckets SET name = ?, parent_id = ?, updated_at = ? WHERE id = ?")
            .bind(&name)
            .bind(&new_parent)
            .bind(auth::now_iso())
            .bind(id)
            .execute(&mut *tx)
            .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            return Err(AppError::Conflict("bucket name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    let view = bucket_view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

/// Assign a device to a bucket inside an immediate transaction, authorizing
/// the credential live and returning the stored (read-back) assignment.
pub async fn set_device_bucket_authorized(
    state: &AppState,
    write_auth: &WriteAuth<'_>,
    site_id: &str,
    device_id: &str,
    bucket_id: &str,
) -> Result<(String, String), AppError> {
    let bucket_id = bucket_id.trim();
    if bucket_id.is_empty() {
        return Err(AppError::Unprocessable("bucket_id is required".to_string()));
    }
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    crate::dashboards::authorize_write_in_tx(&mut tx, Some(write_auth)).await?;
    let stored = visibility::set_device_bucket(&mut tx, site_id, device_id, bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound("device not found".to_string()))?;
    tx.commit().await?;
    Ok(stored)
}

pub async fn list_buckets(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let buckets = list_bucket_views(&state).await?;
    Ok(Json(serde_json::json!({
        "total": buckets.len(),
        "buckets": buckets,
    })))
}

pub async fn create_bucket(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateBucketRequest>,
) -> Result<(StatusCode, Json<BucketView>), AppError> {
    let write_auth = WriteAuth::session(&admin.0);
    let view =
        create_bucket_authorized(&state, &write_auth, &req.name, req.parent_id.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(view)))
}

pub async fn update_bucket(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateBucketRequest>,
) -> Result<Json<BucketView>, AppError> {
    let write_auth = WriteAuth::session(&admin.0);
    let view = update_bucket_authorized(&state, &write_auth, &id, req).await?;
    Ok(Json(view))
}

pub async fn delete_bucket(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = auth::authorize_admin_in_tx(&mut tx, &admin.0).await {
        tx.rollback().await?;
        return Err(err);
    }
    let Some((_, _, _, is_system)) = bucket_brief(&mut tx, &id).await? else {
        tx.rollback().await?;
        return Err(AppError::NotFound("bucket not found".to_string()));
    };
    if is_system {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(
            "the system Unassigned bucket cannot be deleted".to_string(),
        ));
    }
    let children: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM buckets WHERE parent_id = ?")
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    let devices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE bucket_id = ?")
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    if children > 0 || devices > 0 {
        tx.rollback().await?;
        return Err(AppError::Conflict(
            "bucket must be empty and have no child buckets before deletion".to_string(),
        ));
    }
    sqlx::query("DELETE FROM buckets WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn put_bucket_role_authorized(
    state: &AppState,
    write_auth: &WriteAuth<'_>,
    bucket_id: &str,
    user_id: &str,
    raw_role: &str,
) -> Result<serde_json::Value, AppError> {
    let role = validate_role(raw_role)?;
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = crate::dashboards::authorize_write_in_tx(&mut tx, Some(write_auth)).await {
        tx.rollback().await?;
        return Err(err);
    }
    if bucket_brief(&mut tx, bucket_id).await?.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("bucket not found".to_string()));
    }
    let user_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    if user_exists.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("user not found".to_string()));
    }
    sqlx::query(
        "INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES (?, ?, ?) \
         ON CONFLICT(bucket_id, user_id) DO UPDATE SET role = excluded.role",
    )
    .bind(bucket_id)
    .bind(user_id)
    .bind(role)
    .execute(&mut *tx)
    .await?;
    let stored: String = sqlx::query_scalar(
        "SELECT role FROM bucket_user_roles WHERE bucket_id = ? AND user_id = ?",
    )
    .bind(bucket_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if stored != role {
        tx.rollback().await?;
        return Err(AppError::Internal(
            "stored bucket role did not match the requested role".to_string(),
        ));
    }
    tx.commit().await?;
    Ok(serde_json::json!({
        "bucket_id": bucket_id,
        "user_id": user_id,
        "role": stored,
    }))
}

pub async fn delete_bucket_role_authorized(
    state: &AppState,
    write_auth: &WriteAuth<'_>,
    bucket_id: &str,
    user_id: &str,
) -> Result<serde_json::Value, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = crate::dashboards::authorize_write_in_tx(&mut tx, Some(write_auth)).await {
        tx.rollback().await?;
        return Err(err);
    }
    if bucket_brief(&mut tx, bucket_id).await?.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("bucket not found".to_string()));
    }
    let removed = sqlx::query("DELETE FROM bucket_user_roles WHERE bucket_id = ? AND user_id = ?")
        .bind(bucket_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    if removed.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AppError::NotFound("role assignment not found".to_string()));
    }
    let still_present: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM bucket_user_roles WHERE bucket_id = ? AND user_id = ?")
            .bind(bucket_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if still_present.is_some() {
        tx.rollback().await?;
        return Err(AppError::Internal(
            "bucket role assignment remained after delete".to_string(),
        ));
    }
    tx.commit().await?;
    Ok(serde_json::json!({
        "bucket_id": bucket_id,
        "user_id": user_id,
        "removed": true,
    }))
}

pub async fn put_bucket_role(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((bucket_id, user_id)): Path<(String, String)>,
    Json(req): Json<RoleRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let write_auth = WriteAuth::session(&admin.0);
    let stored =
        put_bucket_role_authorized(&state, &write_auth, &bucket_id, &user_id, &req.role).await?;
    Ok(Json(stored))
}

pub async fn delete_bucket_role(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((bucket_id, user_id)): Path<(String, String)>,
) -> Result<StatusCode, AppError> {
    let write_auth = WriteAuth::session(&admin.0);
    delete_bucket_role_authorized(&state, &write_auth, &bucket_id, &user_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_device_bucket(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path((site_id, device_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.pool.begin().await?;
    let (bucket_id, bucket_name) = visibility::get_device_bucket(&mut tx, &site_id, &device_id)
        .await?
        .ok_or_else(|| AppError::NotFound("device not found".to_string()))?;
    tx.commit().await?;
    Ok(Json(serde_json::json!({
        "site_id": site_id,
        "device_id": device_id,
        "bucket_id": bucket_id,
        "bucket_name": bucket_name,
    })))
}

pub async fn put_device_bucket(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((site_id, device_id)): Path<(String, String)>,
    Json(req): Json<DeviceBucketRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let write_auth = WriteAuth::session(&admin.0);
    let stored =
        set_device_bucket_authorized(&state, &write_auth, &site_id, &device_id, &req.bucket_id)
            .await?;
    Ok(Json(serde_json::json!({
        "site_id": site_id,
        "device_id": device_id,
        "bucket_id": stored.0,
        "bucket_name": stored.1,
    })))
}

/// Assign/update a group's role on a bucket (admin-only, live admin check
/// inside the write transaction).
pub async fn put_bucket_group_role_authorized(
    state: &AppState,
    write_auth: &WriteAuth<'_>,
    bucket_id: &str,
    group_id: &str,
    raw_role: &str,
) -> Result<serde_json::Value, AppError> {
    let role = validate_role(raw_role)?;
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = crate::dashboards::authorize_write_in_tx(&mut tx, Some(write_auth)).await {
        tx.rollback().await?;
        return Err(err);
    }
    if bucket_brief(&mut tx, bucket_id).await?.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("bucket not found".to_string()));
    }
    let group_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM groups WHERE id = ?")
        .bind(group_id)
        .fetch_optional(&mut *tx)
        .await?;
    if group_exists.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("group not found".to_string()));
    }
    sqlx::query(
        "INSERT INTO bucket_group_roles (bucket_id, group_id, role) VALUES (?, ?, ?) \
         ON CONFLICT(bucket_id, group_id) DO UPDATE SET role = excluded.role",
    )
    .bind(bucket_id)
    .bind(group_id)
    .bind(role)
    .execute(&mut *tx)
    .await?;
    let stored: String = sqlx::query_scalar(
        "SELECT role FROM bucket_group_roles WHERE bucket_id = ? AND group_id = ?",
    )
    .bind(bucket_id)
    .bind(group_id)
    .fetch_one(&mut *tx)
    .await?;
    if stored != role {
        tx.rollback().await?;
        return Err(AppError::Internal(
            "stored bucket group role did not match the requested role".to_string(),
        ));
    }
    tx.commit().await?;
    Ok(serde_json::json!({
        "bucket_id": bucket_id,
        "group_id": group_id,
        "role": stored,
    }))
}

pub async fn delete_bucket_group_role_authorized(
    state: &AppState,
    write_auth: &WriteAuth<'_>,
    bucket_id: &str,
    group_id: &str,
) -> Result<serde_json::Value, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = crate::dashboards::authorize_write_in_tx(&mut tx, Some(write_auth)).await {
        tx.rollback().await?;
        return Err(err);
    }
    if bucket_brief(&mut tx, bucket_id).await?.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("bucket not found".to_string()));
    }
    let group_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM groups WHERE id = ?")
        .bind(group_id)
        .fetch_optional(&mut *tx)
        .await?;
    if group_exists.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("group not found".to_string()));
    }
    let removed =
        sqlx::query("DELETE FROM bucket_group_roles WHERE bucket_id = ? AND group_id = ?")
            .bind(bucket_id)
            .bind(group_id)
            .execute(&mut *tx)
            .await?;
    if removed.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AppError::NotFound(
            "group role assignment not found".to_string(),
        ));
    }
    let still_present: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM bucket_group_roles WHERE bucket_id = ? AND group_id = ?")
            .bind(bucket_id)
            .bind(group_id)
            .fetch_optional(&mut *tx)
            .await?;
    if still_present.is_some() {
        tx.rollback().await?;
        return Err(AppError::Internal(
            "bucket group role assignment remained after delete".to_string(),
        ));
    }
    tx.commit().await?;
    Ok(serde_json::json!({
        "bucket_id": bucket_id,
        "group_id": group_id,
        "removed": true,
    }))
}

pub async fn put_bucket_group_role(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((bucket_id, group_id)): Path<(String, String)>,
    Json(req): Json<RoleRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let write_auth = WriteAuth::session(&admin.0);
    let stored =
        put_bucket_group_role_authorized(&state, &write_auth, &bucket_id, &group_id, &req.role)
            .await?;
    Ok(Json(stored))
}

pub async fn delete_bucket_group_role(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((bucket_id, group_id)): Path<(String, String)>,
) -> Result<StatusCode, AppError> {
    let write_auth = WriteAuth::session(&admin.0);
    delete_bucket_group_role_authorized(&state, &write_auth, &bucket_id, &group_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_bucket_names_and_roles() {
        assert_eq!(validate_bucket_name("  Home  ").unwrap(), "Home");
        assert!(validate_bucket_name("   ").is_err());
        assert!(validate_bucket_name(&"x".repeat(81)).is_err());
        assert!(validate_bucket_name("bad\nname").is_err());
        assert_eq!(validate_role("viewer").unwrap(), "viewer");
        assert_eq!(validate_role("interacter").unwrap(), "interacter");
        assert!(validate_role("admin").is_err());
    }
}
