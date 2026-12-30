//! Deterministic regression tests for dashboard action authorization and
//! truthful read-back semantics.
//! Source-available, All Rights Reserved (see LICENSE).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};

use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use castellan_core::auth::{self, CurrentUser};
use castellan_core::config::Config;
use castellan_core::db;
use castellan_core::error::AppError;
use castellan_core::live::perform_action;
use castellan_core::models::UserView;
use castellan_core::state::AppState;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tempfile::TempDir;

const ENV_NAME: &str = "TEST_LIVE_ACTION_HA_TOKEN";
const HA_TOKEN: &str = "live-action-test-token";
const SITE_ID: &str = "live-site";
const USER_ID: &str = "live-user";
const BUCKET_ID: &str = "live-bucket";
const ENTITY_ID: &str = "light.hallway";

static SET_ENV: Once = Once::new();

// --- mock Home Assistant ---------------------------------------------------

struct MockHa {
    token: String,
    calls: AtomicUsize,
    state: Mutex<String>,
    fail_readback: AtomicBool,
}

impl MockHa {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn set_fail_readback(&self, fail: bool) {
        self.fail_readback.store(fail, Ordering::SeqCst);
    }
}

async fn service_handler(
    State(mock): State<Arc<MockHa>>,
    headers: HeaderMap,
    Json(_body): Json<Value>,
) -> Response {
    if !authorized(&headers, &mock) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    mock.calls.fetch_add(1, Ordering::SeqCst);
    // Deliberately leave the reported state unchanged: the action endpoint may
    // be called against a slow/stale Home Assistant read-back, so the response
    // must report the observed state without claiming a verified transition.
    Json(json!([])).into_response()
}

async fn state_handler(State(mock): State<Arc<MockHa>>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &mock) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if mock.fail_readback.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let state = mock.state.lock().unwrap().clone();
    Json(json!({
        "entity_id": ENTITY_ID,
        "state": state,
        "attributes": { "friendly_name": "Hallway Light", "brightness": 180 },
        "last_updated": "2026-12-22T10:00:00+00:00"
    }))
    .into_response()
}

fn authorized(headers: &HeaderMap, mock: &MockHa) -> bool {
    let expected = format!("Bearer {}", mock.token);
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some(expected.as_str())
}

struct MockServer {
    addr: SocketAddr,
    mock: Arc<MockHa>,
    task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_mock() -> MockServer {
    let mock = Arc::new(MockHa {
        token: HA_TOKEN.to_string(),
        calls: AtomicUsize::new(0),
        state: Mutex::new("on".to_string()),
        fail_readback: AtomicBool::new(false),
    });
    let app = Router::new()
        .route("/api/services/{domain}/{service}", post(service_handler))
        .route("/api/states/{entity_id}", get(state_handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock HA");
    let addr = listener.local_addr().expect("mock HA addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockServer { addr, mock, task }
}

// --- fixture ---------------------------------------------------------------

struct Fixture {
    state: AppState,
    mock: MockServer,
    _dir: TempDir,
}

struct StoredSession {
    current: CurrentUser,
}

async fn fixture() -> (Fixture, StoredSession) {
    SET_ENV.call_once(|| std::env::set_var(ENV_NAME, HA_TOKEN));
    let mock = start_mock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::for_tests(dir.path().join("live-actions.db"));
    config.allowed_token_envs = vec![ENV_NAME.to_string()];
    let pool = db::connect(&config.db_path).await.expect("db connect");
    let state = AppState::new(pool.clone(), config);

    let now = auth::now_iso();
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES (?, 'liveuser', 'not-a-hash', 0, 1, ?, ?)",
    )
    .bind(USER_ID)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO buckets (id, name, parent_id, is_system, created_at, updated_at) \
         VALUES (?, 'Live bucket', NULL, 0, ?, ?)",
    )
    .bind(BUCKET_ID)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES (?, ?, 'interacter')",
    )
    .bind(BUCKET_ID)
    .bind(USER_ID)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES (?, 'Live site', ?, ?, ?, ?)",
    )
    .bind(SITE_ID)
    .bind(mock.base_url())
    .bind(ENV_NAME)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO devices (site_id, device_id, name, bucket_id, carries_camera) VALUES (?, 'dev1', 'Hall Lamp', ?, 0)",
    )
    .bind(SITE_ID)
    .bind(BUCKET_ID)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) \
         VALUES (?, ?, 'light', 'Hallway Light', 'on', 'dev1')",
    )
    .bind(SITE_ID)
    .bind(ENTITY_ID)
    .execute(&pool)
    .await
    .unwrap();

    let (token, _) = auth::create_session(&pool, USER_ID, 3600)
        .await
        .expect("create session");
    let stored = stored_session(&pool, &token).await;
    (
        Fixture {
            state,
            mock,
            _dir: dir,
        },
        stored,
    )
}

async fn stored_session(pool: &SqlitePool, token: &str) -> StoredSession {
    let security_version: i64 =
        sqlx::query_scalar("SELECT security_version FROM users WHERE id = ?")
            .bind(USER_ID)
            .fetch_one(pool)
            .await
            .unwrap();
    let row = sqlx::query(
        "SELECT id, username, display_name, is_admin, is_active, kind, created_at, updated_at, last_login_at \
         FROM users WHERE id = ?",
    )
    .bind(USER_ID)
    .fetch_one(pool)
    .await
    .unwrap();
    let user = UserView::from_row(&row).expect("user view");
    StoredSession {
        current: CurrentUser {
            user,
            token_hash: auth::sha256_hex(token),
            security_version,
        },
    }
}

async fn assert_no_service_call(mock: &MockServer) {
    assert_eq!(mock.mock.calls(), 0, "rejected action must not call HA");
}

async fn assert_unauthorized_no_call(f: &Fixture, current: &CurrentUser) -> AppError {
    let err = perform_action(&f.state, SITE_ID, current, ENTITY_ID, "toggle")
        .await
        .expect_err("stale authorization must be rejected");
    assert!(matches!(err, AppError::Unauthorized(_)), "{err:?}");
    assert_no_service_call(&f.mock).await;
    err
}

// --- tests -----------------------------------------------------------------

#[tokio::test]
async fn session_revoked_after_extract_is_rejected_before_ha_call() {
    let (f, stored) = fixture().await;
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
        .bind(&stored.current.token_hash)
        .execute(&f.state.pool)
        .await
        .unwrap();

    assert_unauthorized_no_call(&f, &stored.current).await;
}

#[tokio::test]
async fn account_deactivated_or_security_event_after_extract_is_rejected() {
    let (f, stored) = fixture().await;
    // Simulate a password reset/security version bump that commits after the
    // request was authenticated and before the action write boundary.
    sqlx::query("UPDATE users SET security_version = security_version + 1 WHERE id = ?")
        .bind(USER_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_unauthorized_no_call(&f, &stored.current).await;

    // Deactivation also removes the active account even if a stale session
    // object is still presented.
    let (f, stored) = fixture().await;
    sqlx::query(
        "UPDATE users SET is_active = 0, security_version = security_version + 1 WHERE id = ?",
    )
    .bind(USER_ID)
    .execute(&f.state.pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM sessions WHERE user_id = ?")
        .bind(USER_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_unauthorized_no_call(&f, &stored.current).await;
}

#[tokio::test]
async fn bucket_role_downgrade_after_extract_is_rejected_before_ha_call() {
    let (f, stored) = fixture().await;
    sqlx::query("UPDATE bucket_user_roles SET role = 'viewer' WHERE bucket_id = ? AND user_id = ?")
        .bind(BUCKET_ID)
        .bind(USER_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();

    let err = perform_action(&f.state, SITE_ID, &stored.current, ENTITY_ID, "toggle")
        .await
        .expect_err("downgraded role must be rejected");
    assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    assert_no_service_call(&f.mock).await;
}

#[tokio::test]
async fn legacy_user_view_principal_still_revalidates_profile_and_roles() {
    let (f, stored) = fixture().await;
    sqlx::query("UPDATE bucket_user_roles SET role = 'viewer' WHERE bucket_id = ? AND user_id = ?")
        .bind(BUCKET_ID)
        .bind(USER_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let err = perform_action(&f.state, SITE_ID, &stored.current.user, ENTITY_ID, "toggle")
        .await
        .expect_err("role change must be visible to UserView callers");
    assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    assert_no_service_call(&f.mock).await;

    let (f, stored) = fixture().await;
    sqlx::query("DELETE FROM sessions WHERE user_id = ?")
        .bind(USER_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let err = perform_action(&f.state, SITE_ID, &stored.current.user, ENTITY_ID, "toggle")
        .await
        .expect_err("revoked sessions must be visible to UserView callers");
    assert!(matches!(err, AppError::Unauthorized(_)), "{err:?}");
    assert_no_service_call(&f.mock).await;
}

#[tokio::test]
async fn action_read_back_reports_observed_state_without_claiming_verified_transition() {
    let (f, stored) = fixture().await;
    let result = perform_action(&f.state, SITE_ID, &stored.current, ENTITY_ID, "toggle")
        .await
        .expect("action should succeed");
    assert_eq!(f.mock.mock.calls(), 1, "service call must be sent once");
    assert_eq!(result["entity_id"], ENTITY_ID);
    assert_eq!(result["action"], "toggle");
    // Home Assistant reported the unchanged pre-action state; the response must
    // say exactly that and never claim a verified transition.
    assert_eq!(result["state"], "on");
    assert_eq!(result["attributes"]["brightness"], 180);
    assert_eq!(result["read_back"], true);
    assert_eq!(result["verified"], false);
    assert_eq!(result["can_control"], true);
}

#[tokio::test]
async fn group_interacter_allows_action_and_revocation_blocks_before_ha_call() {
    let (f, stored) = fixture().await;
    // Replace the direct interacter role with a direct viewer role plus a
    // group interacter role: effective access is the maximum (interacter).
    sqlx::query("UPDATE bucket_user_roles SET role = 'viewer' WHERE bucket_id = ? AND user_id = ?")
        .bind(BUCKET_ID)
        .bind(USER_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let now = auth::now_iso();
    sqlx::query(
        "INSERT INTO groups (id, name, description, created_at, updated_at) \
         VALUES ('g-live', 'Live group', 'group role test', ?, ?)",
    )
    .bind(&now)
    .bind(&now)
    .execute(&f.state.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO group_members (group_id, user_id, added_at) VALUES ('g-live', ?, ?)")
        .bind(USER_ID)
        .bind(&now)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO bucket_group_roles (bucket_id, group_id, role) VALUES (?, 'g-live', 'interacter')",
    )
    .bind(BUCKET_ID)
    .execute(&f.state.pool)
    .await
    .unwrap();

    let result = perform_action(&f.state, SITE_ID, &stored.current, ENTITY_ID, "toggle")
        .await
        .expect("group interacter must allow the action");
    assert_eq!(f.mock.mock.calls(), 1);
    assert_eq!(result["read_back"], true);

    // Downgrading the group role to viewer revokes control immediately and
    // makes no further HA call (direct viewer is not enough).
    sqlx::query(
        "UPDATE bucket_group_roles SET role = 'viewer' WHERE bucket_id = ? AND group_id = 'g-live'",
    )
    .bind(BUCKET_ID)
    .execute(&f.state.pool)
    .await
    .unwrap();
    let err = perform_action(&f.state, SITE_ID, &stored.current, ENTITY_ID, "toggle")
        .await
        .expect_err("group downgrade must be rejected");
    assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    assert_eq!(f.mock.mock.calls(), 1, "rejected action must not call HA");

    // Restore interacter, then remove group membership: control is revoked.
    sqlx::query("UPDATE bucket_group_roles SET role = 'interacter' WHERE bucket_id = ? AND group_id = 'g-live'")
        .bind(BUCKET_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM group_members WHERE group_id = 'g-live' AND user_id = ?")
        .bind(USER_ID)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let err = perform_action(&f.state, SITE_ID, &stored.current, ENTITY_ID, "toggle")
        .await
        .expect_err("membership removal must revoke control");
    assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    assert_eq!(f.mock.mock.calls(), 1);

    // Re-add membership, then delete the group: the cascading role removal
    // revokes control immediately.
    sqlx::query("INSERT INTO group_members (group_id, user_id, added_at) VALUES ('g-live', ?, ?)")
        .bind(USER_ID)
        .bind(&now)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM groups WHERE id = 'g-live'")
        .execute(&f.state.pool)
        .await
        .unwrap();
    let err = perform_action(&f.state, SITE_ID, &stored.current, ENTITY_ID, "toggle")
        .await
        .expect_err("group deletion must revoke control");
    assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    assert_eq!(f.mock.mock.calls(), 1);
}

#[tokio::test]
async fn read_back_failure_is_reported_as_error_not_verified_success() {
    let (f, stored) = fixture().await;
    f.mock.mock.set_fail_readback(true);
    let err = perform_action(&f.state, SITE_ID, &stored.current, ENTITY_ID, "toggle")
        .await
        .expect_err("failed read-back must not report success");
    assert!(matches!(err, AppError::Internal(_)), "{err:?}");
    assert_eq!(
        f.mock.mock.calls(),
        1,
        "service call was sent before failure"
    );
}
