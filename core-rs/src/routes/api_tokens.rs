//! Admin-only API token management. Plaintext tokens are returned once on
//! creation and never listed or logged; only the SHA-256 hash is stored.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::api_tokens;
use crate::auth::{self, AdminUser};
use crate::error::AppError;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct CreateTokenRequest {
    pub user_id: String,
    pub name: String,
    pub scopes: Vec<String>,
}

#[derive(Serialize)]
pub struct TokenMetadata {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

impl TokenMetadata {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Self, sqlx::Error> {
        let scopes_raw: String = row.try_get("scopes")?;
        Ok(Self {
            id: row.try_get("id")?,
            user_id: row.try_get("user_id")?,
            name: row.try_get("name")?,
            scopes: api_tokens::decode_scopes(&scopes_raw),
            created_at: row.try_get("created_at")?,
            last_used_at: row.try_get("last_used_at")?,
            revoked_at: row.try_get("revoked_at")?,
        })
    }
}

/// Creation response: this is the only place the plaintext token ever exists
/// outside the requester's memory. No `Debug` implementation on purpose.
#[derive(Serialize)]
pub struct CreateTokenResponse {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
    pub token: String,
}

const TOKEN_COLUMNS: &str = "id, user_id, name, scopes, created_at, last_used_at, revoked_at";

pub async fn create_token(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateTokenRequest>,
) -> Result<(StatusCode, Json<CreateTokenResponse>), AppError> {
    let name = api_tokens::validate_token_name(&req.name)?;
    let scopes = api_tokens::validate_scopes(&req.scopes)?;

    let id = uuid::Uuid::new_v4().to_string();
    let now = auth::now_iso();
    let token = api_tokens::generate_api_token();
    let token_hash = auth::sha256_hex(&token);

    // Admin authorization, owner validation and token insertion share one
    // BEGIN IMMEDIATE write transaction, the same serialization point used by
    // user demotion/deactivation and password resets. Either the token is
    // inserted before those account changes (and their revocation then covers
    // it), or it is created after them against the new state.
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let row = sqlx::query("SELECT is_admin, is_active FROM users WHERE id = ?")
        .bind(&req.user_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(
            "user_id does not reference an existing user".to_string(),
        ));
    };
    let owner_is_admin: i64 = row.try_get("is_admin")?;
    let owner_is_active: i64 = row.try_get("is_active")?;
    if owner_is_active == 0 {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(
            "user_id references an inactive user; reactivate the user before issuing tokens"
                .to_string(),
        ));
    }
    for required in [
        api_tokens::SCOPE_WRITE_DASHBOARDS,
        api_tokens::SCOPE_WRITE_BUCKETS,
    ] {
        if scopes.iter().any(|s| s == required) && owner_is_admin == 0 {
            tx.rollback().await?;
            return Err(AppError::Unprocessable(format!(
                "{required} requires an admin token owner"
            )));
        }
    }

    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_hash, scopes, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&req.user_id)
    .bind(&name)
    .bind(&token_hash)
    .bind(api_tokens::encode_scopes(&scopes))
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(CreateTokenResponse {
            id,
            user_id: req.user_id,
            name,
            scopes,
            created_at: now,
            last_used_at: None,
            revoked_at: None,
            token,
        }),
    ))
}

#[derive(Deserialize)]
pub struct ListParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn list_tokens(
    State(state): State<AppState>,
    _admin: AdminUser,
    Query(params): Query<ListParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (limit, offset) = crate::visibility::validate_page(params.limit, params.offset)?;
    let mut tx = state.pool.begin().await?;
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens")
        .fetch_one(&mut *tx)
        .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {TOKEN_COLUMNS} FROM api_tokens ORDER BY created_at, id LIMIT ? OFFSET ?"
    )))
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let tokens = rows
        .iter()
        .map(TokenMetadata::from_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(Json(serde_json::json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "tokens": tokens,
    })))
}

pub async fn revoke_token(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    auth::authorize_admin_in_tx(&mut tx, &admin.0).await?;
    let result =
        sqlx::query("UPDATE api_tokens SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ?")
            .bind(auth::now_iso())
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AppError::NotFound("token not found".to_string()));
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
