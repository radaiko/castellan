//! Authentication primitives: password policy/hashing, session tokens,
//! cookies, request extractors and first-run admin bootstrap.
//! Source-available, All Rights Reserved (see LICENSE).

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::FromRequestParts;
use axum::http::header::COOKIE;
use axum::http::request::Parts;
use axum::http::HeaderMap;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::error::AppError;
use crate::models::{UserView, USER_COLUMNS_ALIASED};
use crate::state::AppState;

pub const SESSION_COOKIE: &str = "castellan_session";
/// `__Host-` prefixed name used whenever the cookie carries `Secure`. Browsers
/// only accept `__Host-` cookies with `Secure; Path=/` and no `Domain`, so a
/// compromised sibling subdomain cannot set or shadow the session cookie.
pub const HOST_SESSION_COOKIE: &str = "__Host-castellan_session";

pub fn session_cookie_name(secure: bool) -> &'static str {
    if secure {
        HOST_SESSION_COOKIE
    } else {
        SESSION_COOKIE
    }
}

pub fn now_iso() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

// --- validation -----------------------------------------------------------

/// Trim and lowercase a username. Stored normalised, so login is
/// case-insensitive by construction.
pub fn normalize_username(raw: &str) -> Result<String, AppError> {
    let name = raw.trim().to_ascii_lowercase();
    let mut chars = name.chars();
    let valid = (3..=32).contains(&name.len())
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'));
    if !valid {
        return Err(AppError::Unprocessable(
            "username must be 3-32 characters, start with a letter or digit, and contain only letters, digits, '_', '-', '.'"
                .to_string(),
        ));
    }
    Ok(name)
}

pub fn validate_password(password: &str) -> Result<(), AppError> {
    let len = password.chars().count();
    if !(10..=256).contains(&len) {
        return Err(AppError::Unprocessable(
            "password must be 10-256 characters".to_string(),
        ));
    }
    Ok(())
}

pub fn validate_display_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(AppError::Unprocessable(
            "display_name must be 1-100 characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

// --- password hashing (Argon2id) ------------------------------------------

pub fn hash_password_blocking(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|err| err.to_string())
}

pub fn verify_password_blocking(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// Hash off the async runtime (Argon2 is CPU-bound).
pub async fn hash_password(password: String) -> Result<String, AppError> {
    tokio::task::spawn_blocking(move || hash_password_blocking(&password))
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "password hashing task failed");
            AppError::Internal("internal error".to_string())
        })?
        .map_err(|err| {
            tracing::error!(error = %err, "password hashing failed");
            AppError::Internal("internal error".to_string())
        })
}

pub async fn verify_password(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || verify_password_blocking(&password, &hash))
        .await
        .unwrap_or(false)
}

// --- session tokens -------------------------------------------------------

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn sha256_hex(input: &str) -> String {
    hex_encode(&Sha256::digest(input.as_bytes()))
}

pub fn generate_session_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

/// Create a session row on an existing connection/transaction. Only the
/// SHA-256 hash of the token is stored. Returns `(token, expires_at_unix_secs)`.
pub async fn create_session_conn(
    conn: &mut SqliteConnection,
    user_id: &str,
    ttl_secs: i64,
) -> Result<(String, i64), AppError> {
    let now_unix = OffsetDateTime::now_utc().unix_timestamp();
    // Opportunistic cleanup of expired sessions.
    let _ = sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now_unix)
        .execute(&mut *conn)
        .await;
    // Cap session rows per user: keep the 19 most recent before inserting the
    // new one (20 total), so repeated logins cannot accumulate stale sessions.
    let _ = sqlx::query(
        "DELETE FROM sessions WHERE user_id = ? AND id NOT IN \
         (SELECT id FROM sessions WHERE user_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 19)",
    )
    .bind(user_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await;

    let token = generate_session_token();
    let token_hash = sha256_hex(&token);
    let id = uuid::Uuid::new_v4().to_string();
    let expires_at = now_unix.saturating_add(ttl_secs);
    sqlx::query(
        "INSERT INTO sessions (id, user_id, token_hash, created_at, expires_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(&token_hash)
    .bind(now_iso())
    .bind(expires_at)
    .execute(&mut *conn)
    .await?;
    Ok((token, expires_at))
}

/// Create a session row. Only the SHA-256 hash of the token is stored.
/// Returns `(token, expires_at_unix_secs)`.
pub async fn create_session(
    pool: &SqlitePool,
    user_id: &str,
    ttl_secs: i64,
) -> Result<(String, i64), AppError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let created = create_session_conn(&mut tx, user_id, ttl_secs).await?;
    tx.commit().await?;
    Ok(created)
}

/// Resolve an active, non-expired session token to its (active) user and the
/// account's current security version.
pub async fn user_and_security_for_session_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<(UserView, i64)>, AppError> {
    let token_hash = sha256_hex(token);
    // Only compile-time column constants are interpolated; all values are bound.
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS_ALIASED}, u.security_version AS security_version \
         FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.token_hash = ? AND s.expires_at > ? AND u.is_active = 1"
    ));
    let row = sqlx::query(sql)
        .bind(&token_hash)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => {
            let security_version: i64 = sqlx::Row::try_get(&row, "security_version")?;
            Ok(Some((UserView::from_row(&row)?, security_version)))
        }
        None => Ok(None),
    }
}

/// Re-read the caller's live session, active user, admin role (optional) and
/// security version *inside* an already open write transaction. This is the
/// authorization linearization point for sensitive REST mutations and
/// self-service password changes: any demotion, deactivation, session
/// revocation or password reset committed before the transaction is observed
/// here, while a concurrent event must wait for this writer to commit.
pub async fn revalidate_session_in_tx(
    conn: &mut SqliteConnection,
    token_hash: &str,
    expected_user_id: &str,
    expected_security_version: i64,
    require_admin: bool,
) -> Result<UserView, AppError> {
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS_ALIASED}, u.security_version AS security_version \
         FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.token_hash = ? AND s.expires_at > ? AND u.is_active = 1"
    ));
    let row = sqlx::query(sql)
        .bind(token_hash)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| AppError::Unauthorized("authentication required".to_string()))?;
    let user = UserView::from_row(&row)?;
    if user.id != expected_user_id {
        return Err(AppError::Unauthorized(
            "authentication required".to_string(),
        ));
    }
    if require_admin && !user.is_admin {
        return Err(AppError::Forbidden("admin role required".to_string()));
    }
    let security_version: i64 = sqlx::Row::try_get(&row, "security_version")?;
    if security_version != expected_security_version {
        return Err(AppError::Unauthorized(
            "session is no longer valid".to_string(),
        ));
    }
    Ok(user)
}

/// Require that the transaction-opening admin session is still live, active
/// and an admin with the same security version observed at extraction.
pub async fn authorize_admin_in_tx(
    conn: &mut SqliteConnection,
    current: &CurrentUser,
) -> Result<UserView, AppError> {
    revalidate_session_in_tx(
        conn,
        &current.token_hash,
        &current.user.id,
        current.security_version,
        true,
    )
    .await
}

/// Resolve an active, non-expired session token to its (active) user.
pub async fn user_for_session_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<UserView>, AppError> {
    Ok(user_and_security_for_session_token(pool, token)
        .await?
        .map(|(user, _)| user))
}

pub async fn delete_session(pool: &SqlitePool, token: &str) -> Result<(), AppError> {
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
        .bind(sha256_hex(token))
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete all sessions for a user, optionally keeping one token hash
/// (the caller's own current session).
pub async fn delete_user_sessions_except(
    pool: &SqlitePool,
    user_id: &str,
    keep_token_hash: Option<&str>,
) -> Result<(), AppError> {
    match keep_token_hash {
        Some(keep) => {
            sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token_hash != ?")
                .bind(user_id)
                .bind(keep)
                .execute(pool)
                .await?;
        }
        None => {
            sqlx::query("DELETE FROM sessions WHERE user_id = ?")
                .bind(user_id)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

/// Delete a user's sessions on an existing connection/transaction, optionally
/// keeping the caller's own current session.
pub async fn delete_user_sessions_except_conn(
    conn: &mut sqlx::SqliteConnection,
    user_id: &str,
    keep_token_hash: Option<&str>,
) -> Result<(), sqlx::Error> {
    match keep_token_hash {
        Some(keep) => {
            sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token_hash != ?")
                .bind(user_id)
                .bind(keep)
                .execute(&mut *conn)
                .await?;
        }
        None => {
            sqlx::query("DELETE FROM sessions WHERE user_id = ?")
                .bind(user_id)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// Revoke every active API token owned by a user. Called transactionally on
/// password change/reset, deactivation, reactivation and admin role changes so
/// credentials issued before a security event never survive it.
pub async fn revoke_user_api_tokens_conn(
    conn: &mut sqlx::SqliteConnection,
    user_id: &str,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE api_tokens SET revoked_at = COALESCE(revoked_at, ?) \
         WHERE user_id = ? AND revoked_at IS NULL",
    )
    .bind(now_iso())
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

// --- cookies --------------------------------------------------------------

pub fn read_session_token(headers: &HeaderMap, secure: bool) -> Option<String> {
    // Accept only the cookie name that matches the current configuration:
    // `__Host-` when Secure is on (a compromised sibling subdomain must not be
    // able to shadow it with a plain cookie), the plain name for local
    // plain-HTTP development.
    let wanted = session_cookie_name(secure);
    for value in headers.get_all(COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            if let Some((name, val)) = part.trim().split_once('=') {
                if name.trim() == wanted {
                    let token = val.trim();
                    if !token.is_empty() {
                        return Some(token.to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn session_cookie_header(token: &str, max_age_secs: i64, secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    let name = session_cookie_name(secure);
    format!(
        "{name}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_secs}{secure_attr}"
    )
}

pub fn clear_session_cookie_header(secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    let name = session_cookie_name(secure);
    format!(
        "{name}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT{secure_attr}"
    )
}

// --- request extractors ---------------------------------------------------

/// Authenticated, active user resolved from the session cookie.
pub struct CurrentUser {
    pub user: UserView,
    /// SHA-256 hash of the caller's session token (for "keep current session").
    pub token_hash: String,
    /// Account security version observed when the session was authenticated.
    pub security_version: i64,
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let unauthorized = || AppError::Unauthorized("authentication required".to_string());
        let token = read_session_token(&parts.headers, state.config.cookie_secure)
            .ok_or_else(unauthorized)?;
        let (user, security_version) = user_and_security_for_session_token(&state.pool, &token)
            .await?
            .ok_or_else(unauthorized)?;
        let token_hash = sha256_hex(&token);
        let _ = sqlx::query("UPDATE sessions SET last_seen_at = ? WHERE token_hash = ?")
            .bind(now_iso())
            .bind(&token_hash)
            .execute(&state.pool)
            .await;
        Ok(Self {
            user,
            token_hash,
            security_version,
        })
    }
}

/// Authenticated user who must hold the built-in admin role.
pub struct AdminUser(pub CurrentUser);

impl FromRequestParts<AppState> for AdminUser {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let current = CurrentUser::from_request_parts(parts, state).await?;
        if !current.user.is_admin {
            return Err(AppError::Forbidden("admin role required".to_string()));
        }
        if let Some(gate) = &state.test_hooks.after_admin_extract {
            gate.pass().await;
        }
        Ok(AdminUser(current))
    }
}

// --- first-run admin bootstrap --------------------------------------------

/// Create the first admin user if (and only if) no users exist yet.
pub async fn bootstrap_admin(
    pool: &SqlitePool,
    username: &str,
    password: &str,
) -> Result<bool, AppError> {
    // Cheap fast path for the normal case where the store is already
    // initialised. This is only a hint: the authoritative emptiness check is
    // repeated inside the BEGIN IMMEDIATE transaction below, after the
    // expensive password hash, so two concurrent first-run bootstraps cannot
    // both create an admin.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await?;
    if count > 0 {
        return Ok(false);
    }
    let normalized = normalize_username(username)?;
    validate_password(password)?;
    let hash = hash_password(password.to_string()).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = now_iso();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&mut *tx)
        .await?;
    if count > 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES (?, ?, ?, 1, 1, ?, ?)",
    )
    .bind(&id)
    .bind(&normalized)
    .bind(&hash)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(username = %normalized, "bootstrapped first admin user");
    Ok(true)
}

/// Convenience: look up a session row count for tests/debugging is not exposed
/// over the API; this helper is only compiled for tests inside the crate.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_normalisation() {
        assert_eq!(normalize_username("  Owner ").unwrap(), "owner");
        assert!(normalize_username("ab").is_err());
        assert!(normalize_username("has space").is_err());
        assert!(normalize_username("-leading").is_err());
        assert!(normalize_username("a_b-c.d").is_ok());
        assert!(normalize_username(&"a".repeat(33)).is_err());
    }

    #[test]
    fn password_policy() {
        assert!(validate_password("short").is_err());
        assert!(validate_password("0123456789").is_ok());
        assert!(validate_password(&"x".repeat(257)).is_err());
    }

    #[test]
    fn hash_and_verify_roundtrip() {
        let hash = hash_password_blocking("correct horse battery staple").unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password_blocking(
            "correct horse battery staple",
            &hash
        ));
        assert!(!verify_password_blocking("wrong password", &hash));
        assert!(!verify_password_blocking("anything", "not-a-hash"));
    }

    #[test]
    fn token_hash_is_stable_and_token_is_random() {
        let a = generate_session_token();
        let b = generate_session_token();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
