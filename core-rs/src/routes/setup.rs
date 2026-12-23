//! First-run onboarding: create the initial administrator account.
//! Source-available, All Rights Reserved (see LICENSE).
//!
//! These routes are unauthenticated only because no account can exist yet.
//! Once the first user is created, status reports `needs_setup: false` and the
//! POST route refuses to create anything else.

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Serialize)]
pub struct SetupStatus {
    pub needs_setup: bool,
}

#[derive(Deserialize)]
pub struct SetupAdminRequest {
    pub username: String,
    pub password: String,
}

#[derive(Serialize)]
pub struct SetupAdminResponse {
    pub created: bool,
}

/// Whether the store has no users yet. This is intentionally the only
/// unauthenticated information exposed, and only as a boolean.
pub async fn setup_status(State(state): State<AppState>) -> Result<Json<SetupStatus>, AppError> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&state.pool)
        .await?;
    Ok(Json(SetupStatus {
        needs_setup: count == 0,
    }))
}

/// Create the first administrator if and only if no users exist. The
/// emptiness check and insert are serialized by `bootstrap_admin` inside a
/// `BEGIN IMMEDIATE` transaction, so concurrent first-run requests cannot both
/// create an administrator.
pub async fn setup_admin(
    State(state): State<AppState>,
    Json(req): Json<SetupAdminRequest>,
) -> Result<(StatusCode, Json<SetupAdminResponse>), AppError> {
    // Bound concurrent Argon2 work; an unauthenticated caller must not be able
    // to exhaust the blocking hash pool while setup is still pending.
    let _slot = state.try_hash_slot()?;
    let created = auth::bootstrap_admin(&state.pool, &req.username, &req.password).await?;
    if !created {
        return Err(AppError::Conflict(
            "setup has already been completed; sign in instead".to_string(),
        ));
    }
    Ok((
        StatusCode::CREATED,
        Json(SetupAdminResponse { created: true }),
    ))
}
