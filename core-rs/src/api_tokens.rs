//! Scoped API tokens for the MCP endpoint.
//!
//! Tokens are random `cst_` + 64 hex characters; only the SHA-256 hash is
//! stored. Plaintext is returned exactly once on creation and never logged,
//! listed or stored.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::http::header::AUTHORIZATION;
use axum::http::HeaderMap;
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::auth;
use crate::error::AppError;
use crate::models::{UserView, USER_COLUMNS_ALIASED};

pub const SCOPE_READ_INVENTORY: &str = "read:inventory";
pub const SCOPE_WRITE_DASHBOARDS: &str = "write:dashboards";
pub const SCOPE_WRITE_BUCKETS: &str = "write:buckets";
pub const ALLOWED_SCOPES: [&str; 3] = [
    SCOPE_READ_INVENTORY,
    SCOPE_WRITE_DASHBOARDS,
    SCOPE_WRITE_BUCKETS,
];

pub fn generate_api_token() -> String {
    format!("cst_{}", auth::generate_session_token())
}

pub fn validate_scopes(raw: &[String]) -> Result<Vec<String>, AppError> {
    if raw.is_empty() {
        return Err(AppError::Unprocessable(
            "scopes must be a non-empty array".to_string(),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut scopes = Vec::new();
    for scope in raw {
        if !ALLOWED_SCOPES.iter().any(|allowed| allowed == scope) {
            return Err(AppError::Unprocessable(format!("unknown scope: {scope}")));
        }
        if seen.insert(scope.clone()) {
            scopes.push(scope.clone());
        }
    }
    Ok(scopes)
}

pub fn encode_scopes(scopes: &[String]) -> String {
    serde_json::to_string(scopes).unwrap_or_else(|_| "[]".to_string())
}

pub fn decode_scopes(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

pub fn validate_token_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
        return Err(AppError::Unprocessable(
            "name must be 1-80 characters and contain no control characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

/// Authenticated MCP caller resolved from an `Authorization: Bearer` token.
pub struct ApiTokenAuth {
    pub token_id: String,
    pub token_hash: String,
    pub user: UserView,
    pub scopes: Vec<String>,
}

impl ApiTokenAuth {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }
}

fn unauthorized() -> AppError {
    AppError::Unauthorized("valid API bearer token required".to_string())
}

/// Extract and hash the bearer token from request headers. Does not touch the
/// database; callers that must wait for the request body to arrive should do
/// this first and only authenticate once the body has been fully read.
pub fn bearer_token_hash(headers: &HeaderMap) -> Result<String, AppError> {
    let raw_header = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(unauthorized)?;
    let (scheme, token) = raw_header.split_once(' ').ok_or_else(unauthorized)?;
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(unauthorized());
    }
    Ok(auth::sha256_hex(token))
}

/// Resolve the live caller for a token hash: token must be unrevoked and the
/// owner must still be active. Used for the post-body MCP authorization check.
pub async fn authenticate_bearer(
    pool: &SqlitePool,
    token_hash: &str,
) -> Result<ApiTokenAuth, AppError> {
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS_ALIASED}, t.id AS token_id, t.scopes AS token_scopes \
         FROM api_tokens t JOIN users u ON u.id = t.user_id \
         WHERE t.token_hash = ? AND t.revoked_at IS NULL AND u.is_active = 1"
    ));
    let row = sqlx::query(sql)
        .bind(token_hash)
        .fetch_optional(pool)
        .await?
        .ok_or_else(unauthorized)?;
    let token_id: String = row.try_get("token_id")?;
    let token_scopes: String = row.try_get("token_scopes")?;
    let user = UserView::from_row(&row)?;
    let _ = sqlx::query("UPDATE api_tokens SET last_used_at = ? WHERE id = ?")
        .bind(auth::now_iso())
        .bind(&token_id)
        .execute(pool)
        .await;
    Ok(ApiTokenAuth {
        token_id,
        token_hash: token_hash.to_string(),
        user,
        scopes: decode_scopes(&token_scopes),
    })
}

/// Re-read live token/owner state *inside* an already open write transaction
/// (BEGIN IMMEDIATE). This is the authorization linearization point for
/// privileged MCP mutations: a revocation/demotion committed before the
/// transaction began is observed here and rejects the write before any
/// mutation runs; a concurrent revocation must wait for this writer to commit.
pub async fn verify_token_in_tx(
    conn: &mut SqliteConnection,
    token_hash: &str,
) -> Result<ApiTokenAuth, AppError> {
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS_ALIASED}, t.id AS token_id, t.scopes AS token_scopes \
         FROM api_tokens t JOIN users u ON u.id = t.user_id \
         WHERE t.token_hash = ? AND t.revoked_at IS NULL AND u.is_active = 1"
    ));
    let row = sqlx::query(sql)
        .bind(token_hash)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(unauthorized)?;
    let token_id: String = row.try_get("token_id")?;
    let token_scopes: String = row.try_get("token_scopes")?;
    let user = UserView::from_row(&row)?;
    Ok(ApiTokenAuth {
        token_id,
        token_hash: token_hash.to_string(),
        user,
        scopes: decode_scopes(&token_scopes),
    })
}
