//! Login, logout, current-user and self-service password routes.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::State;
use axum::http::header::{HeaderMap, HeaderValue, SET_COOKIE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::auth::{self, CurrentUser};
use crate::error::AppError;
use crate::models::{UserRecord, UserView};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Serialize)]
struct LoginResponse {
    user: UserView,
    expires_at: i64,
}

fn set_cookie_header(resp: &mut Response, value: Result<String, AppError>) -> Result<(), AppError> {
    let cookie = value?;
    let header = HeaderValue::from_str(&cookie)
        .map_err(|_| AppError::Internal("failed to build session cookie".to_string()))?;
    resp.headers_mut().insert(SET_COOKIE, header);
    Ok(())
}

pub async fn login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> Result<Response, AppError> {
    let invalid = || AppError::Unauthorized("invalid username or password".to_string());
    if req.username.len() > 128 || req.username.trim().is_empty() {
        return Err(invalid());
    }
    let username = match auth::normalize_username(&req.username) {
        Ok(username) => username,
        Err(_) => return Err(invalid()),
    };
    if let Some(retry_after_secs) = state.login_throttle.check(&username) {
        return Err(AppError::TooManyRequests { retry_after_secs });
    }
    let fail = || {
        state.login_throttle.record_failure(&username);
        invalid()
    };
    if req.password.is_empty() || req.password.len() > 1024 {
        return Err(fail());
    }

    let row = sqlx::query(
        "SELECT id, username, display_name, password_hash, is_admin, is_active, created_at, updated_at, last_login_at \
         FROM users WHERE username = ?",
    )
    .bind(&username)
    .fetch_optional(&state.pool)
    .await?;

    // Bound concurrent Argon2 work: reject overload with 429 rather than
    // queueing expensive hashes behind the blocking pool.
    let _slot = state.try_hash_slot()?;
    let record = match row {
        Some(row) => UserRecord::from_row(&row)?,
        None => {
            // Burn comparable time for unknown usernames.
            let _ = auth::verify_password(req.password.clone(), state.dummy_hash.as_ref().clone())
                .await;
            return Err(fail());
        }
    };

    let password_ok =
        auth::verify_password(req.password.clone(), record.password_hash.clone()).await;
    if !password_ok || !record.view.is_active {
        return Err(fail());
    }

    state.login_throttle.record_success(&username);
    let (token, expires_at) =
        auth::create_session(&state.pool, &record.view.id, state.config.session_ttl_secs).await?;
    let now = auth::now_iso();
    sqlx::query("UPDATE users SET last_login_at = ? WHERE id = ?")
        .bind(&now)
        .bind(&record.view.id)
        .execute(&state.pool)
        .await?;

    let mut view = record.view;
    view.last_login_at = Some(now);
    let mut resp = Json(LoginResponse {
        user: view,
        expires_at,
    })
    .into_response();
    set_cookie_header(
        &mut resp,
        Ok(auth::session_cookie_header(
            &token,
            state.config.session_ttl_secs,
            state.config.cookie_secure,
        )),
    )?;
    Ok(resp)
}

pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if let Some(token) = auth::read_session_token(&headers) {
        auth::delete_session(&state.pool, &token).await?;
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    set_cookie_header(
        &mut resp,
        Ok(auth::clear_session_cookie_header(
            state.config.cookie_secure,
        )),
    )?;
    Ok(resp)
}

pub async fn me(CurrentUser { user, .. }: CurrentUser) -> Json<UserView> {
    Json(user)
}

#[derive(Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

pub async fn change_own_password(
    State(state): State<AppState>,
    current: CurrentUser,
    Json(req): Json<ChangePasswordRequest>,
) -> Result<StatusCode, AppError> {
    auth::validate_password(&req.new_password)?;
    let throttle_key = format!("password-change:{}", current.user.id);
    if let Some(retry_after_secs) = state.login_throttle.check(&throttle_key) {
        return Err(AppError::TooManyRequests { retry_after_secs });
    }
    let row = sqlx::query("SELECT password_hash FROM users WHERE id = ?")
        .bind(&current.user.id)
        .fetch_one(&state.pool)
        .await?;
    let hash: String = row.try_get("password_hash")?;
    let _slot = state.try_hash_slot()?;
    if !auth::verify_password(req.current_password, hash).await {
        state.login_throttle.record_failure(&throttle_key);
        return Err(AppError::Unauthorized(
            "current password is incorrect".to_string(),
        ));
    }
    state.login_throttle.record_success(&throttle_key);
    let new_hash = auth::hash_password(req.new_password).await?;
    // Changing the password invalidates all other sessions and every API
    // token, atomically with the password update. The caller's own session
    // stays valid; API tokens are never exempt from this security event.
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE users SET password_hash = ?, updated_at = ? WHERE id = ?")
        .bind(&new_hash)
        .bind(auth::now_iso())
        .bind(&current.user.id)
        .execute(&mut *tx)
        .await?;
    auth::delete_user_sessions_except_conn(&mut tx, &current.user.id, Some(&current.token_hash))
        .await?;
    auth::revoke_user_api_tokens_conn(&mut tx, &current.user.id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
