//! User management routes (admin-only).
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth::{self, AdminUser};
use crate::error::{is_unique_violation, AppError};
use crate::models::{GroupView, UserView, USER_COLUMNS, USER_COLUMNS_ALIASED};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct ListParams {
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

fn validate_kind(raw: Option<&str>) -> Result<String, AppError> {
    let kind = raw.unwrap_or("adult").trim().to_ascii_lowercase();
    match kind.as_str() {
        "adult" | "child" | "guest" => Ok(kind),
        _ => Err(AppError::Unprocessable(
            "kind must be adult, child or guest".to_string(),
        )),
    }
}

fn page_bounds(limit: Option<i64>, offset: Option<i64>) -> (i64, i64) {
    let limit = limit.unwrap_or(100).clamp(1, 500);
    let offset = offset.unwrap_or(0).max(0);
    (limit, offset)
}

#[derive(Serialize)]
pub struct UserPage {
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub users: Vec<UserView>,
}

pub async fn list_users(
    State(state): State<AppState>,
    _admin: AdminUser,
    Query(params): Query<ListParams>,
) -> Result<Json<UserPage>, AppError> {
    let (limit, offset) = page_bounds(params.limit, params.offset);
    let needle = params
        .q
        .map(|q| q.trim().to_lowercase())
        .filter(|q| !q.is_empty());
    if needle.as_deref().is_some_and(|q| q.len() > 128) {
        return Err(AppError::Unprocessable(
            "q must be at most 128 characters".to_string(),
        ));
    }

    let mut tx = state.pool.begin().await?;
    let (total, rows) = match &needle {
        Some(needle) => {
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM users WHERE instr(username, ?) > 0 \
                 OR instr(lower(coalesce(display_name, '')), ?) > 0",
            )
            .bind(needle)
            .bind(needle)
            .fetch_one(&mut *tx)
            .await?;
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {USER_COLUMNS} FROM users WHERE instr(username, ?) > 0 \
                 OR instr(lower(coalesce(display_name, '')), ?) > 0 \
                 ORDER BY username LIMIT ? OFFSET ?"
            )))
            .bind(needle)
            .bind(needle)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            (total, rows)
        }
        None => {
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
                .fetch_one(&mut *tx)
                .await?;
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {USER_COLUMNS} FROM users ORDER BY username LIMIT ? OFFSET ?"
            )))
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            (total, rows)
        }
    };
    tx.commit().await?;

    let users = rows
        .iter()
        .map(UserView::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(UserPage {
        total,
        limit,
        offset,
        users,
    }))
}

async fn get_user_or_404(state: &AppState, id: &str) -> Result<UserView, AppError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM users WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    match row {
        Some(row) => Ok(UserView::from_row(&row)?),
        None => Err(AppError::NotFound("user not found".to_string())),
    }
}

pub async fn get_user(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<UserView>, AppError> {
    Ok(Json(get_user_or_404(&state, &id).await?))
}

#[derive(Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub display_name: Option<String>,
    #[serde(default)]
    pub is_admin: bool,
    #[serde(default)]
    pub kind: Option<String>,
}

pub async fn create_user(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateUserRequest>,
) -> Result<(StatusCode, Json<UserView>), AppError> {
    let username = auth::normalize_username(&req.username)?;
    auth::validate_password(&req.password)?;
    let display_name = match &req.display_name {
        Some(name) => Some(auth::validate_display_name(name)?),
        None => None,
    };
    let kind = validate_kind(req.kind.as_deref())?;
    let _slot = state.try_hash_slot()?;
    let hash = auth::hash_password(req.password).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = auth::now_iso();

    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let result = sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, is_admin, is_active, kind, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 1, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&username)
    .bind(&display_name)
    .bind(&hash)
    .bind(req.is_admin as i64)
    .bind(&kind)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await;

    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await?;
            return Err(AppError::Conflict("username already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(get_user_or_404(&state, &id).await?),
    ))
}

#[derive(Deserialize)]
pub struct UpdateUserRequest {
    pub display_name: Option<String>,
    pub is_admin: Option<bool>,
    pub is_active: Option<bool>,
    pub kind: Option<String>,
}

pub async fn update_user(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateUserRequest>,
) -> Result<Json<UserView>, AppError> {
    // Serialise the read-check-write sequence: BEGIN IMMEDIATE takes SQLite's
    // write lock up front, so a concurrent admin cannot deactivate or demote
    // the user between our read and our write (no lost update, and the
    // last-active-admin check below sees committed state).
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM users WHERE id = ?"
    )))
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let existing = match row {
        Some(row) => UserView::from_row(&row)?,
        None => return Err(AppError::NotFound("user not found".to_string())),
    };
    let display_name = match &req.display_name {
        Some(name) => Some(auth::validate_display_name(name)?),
        None => existing.display_name.clone(),
    };
    let is_admin = req.is_admin.unwrap_or(existing.is_admin);
    let is_active = req.is_active.unwrap_or(existing.is_active);
    let kind = match &req.kind {
        Some(raw) => validate_kind(Some(raw))?,
        None => existing.kind.clone(),
    };

    if !is_active && id == admin.0.user.id {
        return Err(AppError::Conflict(
            "cannot deactivate your own account".to_string(),
        ));
    }

    // Last-active-admin guard, evaluated under the IMMEDIATE write lock.
    if existing.is_admin && existing.is_active && !(is_admin && is_active) {
        let others: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM users WHERE is_admin = 1 AND is_active = 1 AND id != ?",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
        if others == 0 {
            return Err(AppError::Conflict(
                "cannot remove the last active admin".to_string(),
            ));
        }
    }

    let now = auth::now_iso();
    let transition =
        existing.is_admin != is_admin || existing.is_active != is_active || existing.kind != kind;
    sqlx::query(
        "UPDATE users SET display_name = ?, is_admin = ?, is_active = ?, kind = ?, updated_at = ?, \
         security_version = security_version + ? WHERE id = ?",
    )
    .bind(&display_name)
    .bind(is_admin as i64)
    .bind(is_active as i64)
    .bind(&kind)
    .bind(&now)
    .bind(transition as i64)
    .bind(&id)
    .execute(&mut *tx)
    .await?;

    if transition {
        // Any role, kind or activation transition bumps the security version
        // and invalidates prior API tokens, including deactivation (so tokens
        // cannot be used while inactive and cannot silently revive if the
        // account is later reactivated), reactivation itself (fails closed
        // against legacy tokens), admin promotion/demotion and adult/child/
        // guest changes.
        auth::revoke_user_api_tokens_conn(&mut tx, &id).await?;
    }
    if !is_active {
        auth::delete_user_sessions_except_conn(&mut tx, &id, None).await?;
    }

    let updated_row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM users WHERE id = ?"
    )))
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    let updated = UserView::from_row(&updated_row)?;
    tx.commit().await?;

    Ok(Json(updated))
}

pub async fn delete_user(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    if id == admin.0.user.id {
        return Err(AppError::Conflict(
            "cannot delete your own account".to_string(),
        ));
    }
    // Atomic guard: deleting the last active admin is refused in the statement
    // itself, not by a separate check-then-delete. The live admin authorization
    // check shares the same write transaction as the delete.
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let result = sqlx::query(
        "DELETE FROM users WHERE id = ? \
           AND (NOT (is_admin = 1 AND is_active = 1) \
                OR EXISTS (SELECT 1 FROM users u2 WHERE u2.is_admin = 1 AND u2.is_active = 1 AND u2.id != users.id))",
    )
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        if get_user_or_404(&state, &id).await.is_err() {
            return Err(AppError::NotFound("user not found".to_string()));
        }
        return Err(AppError::Conflict(
            "cannot remove the last active admin".to_string(),
        ));
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct SetPasswordRequest {
    pub password: String,
}

pub async fn admin_set_password(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<SetPasswordRequest>,
) -> Result<StatusCode, AppError> {
    get_user_or_404(&state, &id).await?;
    auth::validate_password(&req.password)?;
    let _slot = state.try_hash_slot()?;
    let hash = auth::hash_password(req.password).await?;
    // Password reset, session invalidation and API-token revocation are one
    // transaction, guarded by the live admin session revalidated under the
    // same write lock, so neither a stale admin nor a token issued before the
    // reset can survive it.
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let updated = sqlx::query(
        "UPDATE users SET password_hash = ?, updated_at = ?, \
         security_version = security_version + 1 WHERE id = ?",
    )
    .bind(&hash)
    .bind(auth::now_iso())
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AppError::NotFound("user not found".to_string()));
    }
    let keep = if id == admin.0.user.id {
        Some(admin.0.token_hash.as_str())
    } else {
        None
    };
    auth::delete_user_sessions_except_conn(&mut tx, &id, keep).await?;
    auth::revoke_user_api_tokens_conn(&mut tx, &id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct UserGroupsResponse {
    pub groups: Vec<GroupView>,
}

pub async fn user_groups(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<UserGroupsResponse>, AppError> {
    get_user_or_404(&state, &id).await?;
    let rows = sqlx::query(
        "SELECT g.id AS id, g.name AS name, g.description AS description, \
         g.created_at AS created_at, g.updated_at AS updated_at, \
         (SELECT COUNT(*) FROM group_members gm2 WHERE gm2.group_id = g.id) AS member_count \
         FROM groups g JOIN group_members gm ON gm.group_id = g.id \
         WHERE gm.user_id = ? ORDER BY g.name",
    )
    .bind(&id)
    .fetch_all(&state.pool)
    .await?;
    let groups = rows
        .iter()
        .map(GroupView::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(UserGroupsResponse { groups }))
}

// Keep the aliased column constant referenced so future joins use it.
#[allow(dead_code)]
fn _aliased_columns() -> &'static str {
    USER_COLUMNS_ALIASED
}
