//! Group management and membership routes (admin-only).
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth::{self, AdminUser};
use crate::error::{is_unique_violation, AppError};
use crate::models::{GroupView, UserView, USER_COLUMNS_ALIASED};
use crate::state::AppState;

const GROUP_SELECT: &str = "SELECT g.id AS id, g.name AS name, g.description AS description, \
    g.created_at AS created_at, g.updated_at AS updated_at, \
    (SELECT COUNT(*) FROM group_members gm WHERE gm.group_id = g.id) AS member_count \
    FROM groups g";

fn validate_group_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(AppError::Unprocessable(
            "group name must be 1-80 characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

fn validate_description(raw: &str) -> Result<String, AppError> {
    let description = raw.trim();
    if description.chars().count() > 500 {
        return Err(AppError::Unprocessable(
            "description must be at most 500 characters".to_string(),
        ));
    }
    Ok(description.to_string())
}

async fn get_group_or_404(state: &AppState, id: &str) -> Result<GroupView, AppError> {
    // GROUP_SELECT is a compile-time constant; values are bound.
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{GROUP_SELECT} WHERE g.id = ?"
    )))
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    match row {
        Some(row) => Ok(GroupView::from_row(&row)?),
        None => Err(AppError::NotFound("group not found".to_string())),
    }
}

#[derive(Deserialize)]
pub struct ListParams {
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Serialize)]
pub struct GroupPage {
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub groups: Vec<GroupView>,
}

pub async fn list_groups(
    State(state): State<AppState>,
    _admin: AdminUser,
    Query(params): Query<ListParams>,
) -> Result<Json<GroupPage>, AppError> {
    let limit = params.limit.unwrap_or(100).clamp(1, 500);
    let offset = params.offset.unwrap_or(0).max(0);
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
                "SELECT COUNT(*) FROM groups WHERE instr(lower(name), ?) > 0 \
                 OR instr(lower(coalesce(description, '')), ?) > 0",
            )
            .bind(needle)
            .bind(needle)
            .fetch_one(&mut *tx)
            .await?;
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "{GROUP_SELECT} WHERE instr(lower(g.name), ?) > 0 \
                 OR instr(lower(coalesce(g.description, '')), ?) > 0 \
                 ORDER BY g.name LIMIT ? OFFSET ?"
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
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM groups")
                .fetch_one(&mut *tx)
                .await?;
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "{GROUP_SELECT} ORDER BY g.name LIMIT ? OFFSET ?"
            )))
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            (total, rows)
        }
    };
    tx.commit().await?;

    let groups = rows
        .iter()
        .map(GroupView::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(GroupPage {
        total,
        limit,
        offset,
        groups,
    }))
}

pub async fn get_group(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<GroupView>, AppError> {
    Ok(Json(get_group_or_404(&state, &id).await?))
}

#[derive(Deserialize)]
pub struct CreateGroupRequest {
    pub name: String,
    pub description: Option<String>,
}

pub async fn create_group(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateGroupRequest>,
) -> Result<(StatusCode, Json<GroupView>), AppError> {
    let name = validate_group_name(&req.name)?;
    let description = match &req.description {
        Some(d) => Some(validate_description(d)?),
        None => None,
    };
    let id = uuid::Uuid::new_v4().to_string();
    let now = auth::now_iso();
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let result = sqlx::query(
        "INSERT INTO groups (id, name, description, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&description)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await?;
            return Err(AppError::Conflict("group name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(get_group_or_404(&state, &id).await?),
    ))
}

#[derive(Deserialize)]
pub struct UpdateGroupRequest {
    pub name: Option<String>,
    pub description: Option<String>,
}

pub async fn update_group(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateGroupRequest>,
) -> Result<Json<GroupView>, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{GROUP_SELECT} WHERE g.id = ?"
    )))
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Err(AppError::NotFound("group not found".to_string()));
    };
    let existing = GroupView::from_row(&row)?;
    let name = match &req.name {
        Some(name) => validate_group_name(name)?,
        None => existing.name.clone(),
    };
    let description = match &req.description {
        Some(description) => Some(validate_description(description)?),
        None => existing.description.clone(),
    };
    let result =
        sqlx::query("UPDATE groups SET name = ?, description = ?, updated_at = ? WHERE id = ?")
            .bind(&name)
            .bind(&description)
            .bind(auth::now_iso())
            .bind(&id)
            .execute(&mut *tx)
            .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await?;
            return Err(AppError::Conflict("group name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    tx.commit().await?;
    Ok(Json(get_group_or_404(&state, &id).await?))
}

pub async fn delete_group(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let result = sqlx::query("DELETE FROM groups WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AppError::NotFound("group not found".to_string()));
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct MemberList {
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub members: Vec<UserView>,
}

#[derive(Deserialize)]
pub struct MemberListParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn list_members(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
    Query(params): Query<MemberListParams>,
) -> Result<Json<MemberList>, AppError> {
    get_group_or_404(&state, &id).await?;
    let (limit, offset) = crate::visibility::validate_page(params.limit, params.offset)?;
    let mut tx = state.pool.begin().await?;
    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM group_members gm WHERE gm.group_id = ?")
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS_ALIASED} FROM users u \
         JOIN group_members gm ON gm.user_id = u.id \
         WHERE gm.group_id = ? ORDER BY u.username LIMIT ? OFFSET ?"
    )))
    .bind(&id)
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let members = rows
        .iter()
        .map(UserView::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(MemberList {
        total,
        limit,
        offset,
        members,
    }))
}

#[derive(Deserialize, Default)]
pub struct AddMemberRequest {
    #[serde(default)]
    pub acknowledge_data_disclosure: bool,
}

const MEMBER_DISCLOSURE_HINT: &str = "this group has shared dashboards whose HTML can contain \
    copied privileged data not visible through device permissions; adding a member requires \
    acknowledge_data_disclosure=true confirming the shared dashboard content may be disclosed";

pub async fn add_member(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((group_id, user_id)): Path<(String, String)>,
    body: Option<Json<AddMemberRequest>>,
) -> Result<StatusCode, AppError> {
    let acknowledge = body.is_some_and(|Json(req)| req.acknowledge_data_disclosure);
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let group_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM groups WHERE id = ?")
        .bind(&group_id)
        .fetch_optional(&mut *tx)
        .await?;
    if group_exists.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("group not found".to_string()));
    }
    let user_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_optional(&mut *tx)
        .await?;
    if user_exists.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("user not found".to_string()));
    }
    let already_member: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM group_members WHERE group_id = ? AND user_id = ?")
            .bind(&group_id)
            .bind(&user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if already_member.is_some() {
        tx.commit().await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let shared_dashboards: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM dashboard_group_access WHERE group_id = ?")
            .bind(&group_id)
            .fetch_one(&mut *tx)
            .await?;
    if shared_dashboards > 0 && !acknowledge {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(MEMBER_DISCLOSURE_HINT.to_string()));
    }
    sqlx::query(
        "INSERT OR IGNORE INTO group_members (group_id, user_id, added_at) VALUES (?, ?, ?)",
    )
    .bind(&group_id)
    .bind(&user_id)
    .bind(auth::now_iso())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_member(
    State(state): State<AppState>,
    admin: AdminUser,
    Path((group_id, user_id)): Path<(String, String)>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let group_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM groups WHERE id = ?")
        .bind(&group_id)
        .fetch_optional(&mut *tx)
        .await?;
    if group_exists.is_none() {
        tx.rollback().await?;
        return Err(AppError::NotFound("group not found".to_string()));
    }
    let result = sqlx::query("DELETE FROM group_members WHERE group_id = ? AND user_id = ?")
        .bind(&group_id)
        .bind(&user_id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AppError::NotFound("member not found".to_string()));
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
