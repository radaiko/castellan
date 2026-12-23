//! Deterministic regression tests for authentication and session
//! authorization races, synchronized with explicit test gates (no sleeps).
//! Source-available, All Rights Reserved (see LICENSE).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{self, HeaderMap};
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use castellan_core::state::{AppState, TestGate};
use castellan_core::{auth, config::Config, db, routes};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tower::ServiceExt;

const ADMIN_USER: &str = "owner";
const ADMIN_PASSWORD: &str = "correct horse battery staple";
const USER_PASSWORD: &str = "another long password 42";
const NEW_PASSWORD: &str = "stale replacement password 99";
const RESET_PASSWORD: &str = "admin reset password 77";

struct Harness {
    app: Router,
    pool: SqlitePool,
    _dir: TempDir,
}

async fn harness(
    login_gate: Option<Arc<TestGate>>,
    change_gate: Option<Arc<TestGate>>,
    admin_gate: Option<Arc<TestGate>>,
    create_site_gate: Option<Arc<TestGate>>,
) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::for_tests(dir.path().join("castellan-test.db"));
    config.allowed_token_envs = vec!["TEST_HA_TOKEN".to_string()];
    let pool = db::connect(&config.db_path).await.expect("db connect");
    let mut state = AppState::new(pool.clone(), config);
    state.test_hooks.after_login_verify = login_gate;
    state.test_hooks.after_password_change_verify = change_gate;
    state.test_hooks.after_admin_extract = admin_gate.clone();
    state.test_hooks.after_sync_authorize = admin_gate;
    state.test_hooks.after_create_site_commit = create_site_gate;
    let app = routes::router(state);
    Harness {
        app,
        pool,
        _dir: dir,
    }
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = cookie {
        builder = builder.header(header::COOKIE, format!("__Host-castellan_session={token}"));
    }
    let request = match body {
        Some(value) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(value.to_string()))
            .expect("request"),
        None => builder.body(Body::empty()).expect("request"),
    };
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, value)
}

fn session_token(headers: &HeaderMap) -> String {
    let cookie = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("set-cookie utf8");
    let pair = cookie.split(';').next().expect("cookie pair");
    pair.strip_prefix("__Host-castellan_session=")
        .or_else(|| pair.strip_prefix("castellan_session="))
        .expect("session cookie name")
        .to_string()
}

async fn login(h: &Harness, username: &str, password: &str) -> String {
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": username, "password": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    session_token(&headers)
}

async fn wait_gate(gate: &TestGate) {
    tokio::time::timeout(Duration::from_secs(20), gate.wait_reached())
        .await
        .expect("request did not reach gate");
}

async fn bootstrap_admin(h: &Harness) -> String {
    assert!(auth::bootstrap_admin(&h.pool, ADMIN_USER, ADMIN_PASSWORD)
        .await
        .expect("bootstrap"));
    login(h, ADMIN_USER, ADMIN_PASSWORD).await
}

async fn create_user(
    h: &Harness,
    admin_cookie: &str,
    username: &str,
    password: &str,
    is_admin: bool,
) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(admin_cookie),
        Some(json!({
            "username": username,
            "password": password,
            "is_admin": is_admin
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    body["id"].as_str().expect("user id").to_string()
}

async fn create_group(h: &Harness, admin_cookie: &str, name: &str) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/groups",
        Some(admin_cookie),
        Some(json!({ "name": name, "description": "race test group" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    body["id"].as_str().expect("group id").to_string()
}

#[tokio::test]
async fn old_password_login_verifying_before_admin_reset_is_rejected_after_reset() {
    let gate = TestGate::new();
    let h = harness(Some(gate.clone()), None, None, None).await;
    let admin = bootstrap_admin(&h).await;
    let bob_id = create_user(&h, &admin, "bob", USER_PASSWORD, false).await;

    let app = h.app.clone();
    gate.arm();
    let target = tokio::spawn(async move {
        call(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "username": "bob", "password": USER_PASSWORD })),
        )
        .await
    });
    wait_gate(&gate).await;

    // Admin reset commits while the old-password login is paused after its
    // out-of-transaction Argon2 verification.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/users/{bob_id}/password"),
        Some(&admin),
        Some(json!({ "password": RESET_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    gate.release();

    let (status, headers, _) = target.await.expect("login task");
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::SET_COOKIE));

    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = ?")
        .bind(&bob_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0, "rejected login must not insert a session");

    // Read-back: only the reset password is accepted.
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "bob", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::SET_COOKIE));

    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "bob", "password": RESET_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key(header::SET_COOKIE));
}

#[tokio::test]
async fn stale_self_password_change_cannot_overwrite_admin_reset() {
    let gate = TestGate::new();
    let h = harness(None, Some(gate.clone()), None, None).await;
    let admin = bootstrap_admin(&h).await;
    let bob_id = create_user(&h, &admin, "bob", USER_PASSWORD, false).await;
    let bob_cookie = login(&h, "bob", USER_PASSWORD).await;

    let app = h.app.clone();
    gate.arm();
    let cookie = bob_cookie.clone();
    let target = tokio::spawn(async move {
        call(
            &app,
            Method::POST,
            "/api/v1/auth/password",
            Some(&cookie),
            Some(json!({
                "current_password": USER_PASSWORD,
                "new_password": NEW_PASSWORD
            })),
        )
        .await
    });
    wait_gate(&gate).await;

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/users/{bob_id}/password"),
        Some(&admin),
        Some(json!({ "password": RESET_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let hash_after_reset: String =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
            .bind(&bob_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    gate.release();

    let (status, _, _) = target.await.expect("change password task");
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let hash_after_stale_change: String =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
            .bind(&bob_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(
        hash_after_stale_change, hash_after_reset,
        "stale self-service change must not overwrite the admin reset hash"
    );

    // The wrong-password response must be generic and carry no session.
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "bob", "password": NEW_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::SET_COOKIE));

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "bob", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "bob", "password": RESET_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key(header::SET_COOKIE));
}

#[tokio::test]
async fn privileged_mutations_reject_admin_demoted_while_paused_after_extractor() {
    let gate = TestGate::new();
    let h = harness(None, None, Some(gate.clone()), None).await;
    let owner = bootstrap_admin(&h).await;

    // Two admins: `actor` is transiently demoted while one of its requests is
    // paused after the AdminUser extractor succeeded.
    let actor_id = create_user(&h, &owner, "actor", USER_PASSWORD, true).await;
    let actor = login(&h, "actor", USER_PASSWORD).await;
    let victim_id = create_user(&h, &owner, "victim", USER_PASSWORD, false).await;
    let victim_hash_before: String =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
            .bind(&victim_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    let group_id = create_group(&h, &owner, "baseline-group").await;
    let (status, _, _) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/groups/{group_id}/members/{victim_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Deterministic site/device seed for site, sync and device-group mutations.
    let now = auth::now_iso();
    let site_id = "race-site";
    sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES (?, 'baseline-site', 'http://127.0.0.1:1', 'TEST_HA_TOKEN', ?, ?)",
    )
    .bind(site_id)
    .bind(&now)
    .bind(&now)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO site_status (site_id) VALUES (?)")
        .bind(site_id)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices (site_id, device_id, name, bucket_id) \
         VALUES (?, 'dev1', 'Baseline Device', '00000000-0000-0000-0000-000000000001')",
    )
    .bind(site_id)
    .execute(&h.pool)
    .await
    .unwrap();
    let (status, _, bucket) = call(
        &h.app,
        Method::POST,
        "/api/v1/buckets",
        Some(&owner),
        Some(json!({ "name": "baseline-bucket" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bucket}");
    let bucket_id = bucket["id"].as_str().expect("bucket id").to_string();

    let (status, _, dashboard) = call(
        &h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&owner),
        Some(json!({
            "site_id": site_id,
            "name": "baseline-dashboard",
            "html": "<p>baseline</p>"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let dashboard_id = dashboard["id"].as_str().expect("dashboard id").to_string();

    let (status, _, created_token) = call(
        &h.app,
        Method::POST,
        "/api/v1/api-tokens",
        Some(&owner),
        Some(json!({
            "user_id": owner_user_id(&h).await,
            "name": "baseline-token",
            "scopes": ["read:inventory"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let token_id = created_token["id"].as_str().expect("token id").to_string();

    let cases: Vec<(Method, String, Option<Value>)> = vec![
        (
            Method::POST,
            "/api/v1/users".to_string(),
            Some(json!({
                "username": "stalecreated",
                "password": USER_PASSWORD,
                "is_admin": true
            })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/users/{victim_id}"),
            Some(json!({ "display_name": "hijacked" })),
        ),
        (Method::DELETE, format!("/api/v1/users/{victim_id}"), None),
        (
            Method::POST,
            format!("/api/v1/users/{victim_id}/password"),
            Some(json!({ "password": NEW_PASSWORD })),
        ),
        (
            Method::POST,
            "/api/v1/groups".to_string(),
            Some(json!({ "name": "stale-group" })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/groups/{group_id}"),
            Some(json!({ "name": "stale-renamed-group" })),
        ),
        (Method::DELETE, format!("/api/v1/groups/{group_id}"), None),
        (
            Method::PUT,
            format!("/api/v1/groups/{group_id}/members/{victim_id}"),
            None,
        ),
        (
            Method::DELETE,
            format!("/api/v1/groups/{group_id}/members/{victim_id}"),
            None,
        ),
        (
            Method::POST,
            "/api/v1/sites".to_string(),
            Some(json!({
                "name": "stale-site",
                "url": "http://127.0.0.1:1",
                "token_env": "TEST_HA_TOKEN"
            })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/sites/{site_id}"),
            Some(json!({ "name": "stale-renamed-site" })),
        ),
        (Method::DELETE, format!("/api/v1/sites/{site_id}"), None),
        (Method::POST, format!("/api/v1/sites/{site_id}/sync"), None),
        (
            Method::PUT,
            format!("/api/v1/sites/{site_id}/devices/dev1/bucket"),
            Some(json!({ "bucket_id": bucket_id })),
        ),
        (
            Method::POST,
            "/api/v1/buckets".to_string(),
            Some(json!({ "name": "stale-bucket" })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/buckets/{bucket_id}"),
            Some(json!({ "name": "stale-renamed-bucket" })),
        ),
        (Method::DELETE, format!("/api/v1/buckets/{bucket_id}"), None),
        (
            Method::PUT,
            format!("/api/v1/buckets/{bucket_id}/users/{victim_id}"),
            Some(json!({ "role": "interacter" })),
        ),
        (
            Method::DELETE,
            format!("/api/v1/buckets/{bucket_id}/users/{victim_id}"),
            None,
        ),
        (
            Method::POST,
            "/api/v1/dashboards".to_string(),
            Some(json!({
                "site_id": site_id,
                "name": "stale-dashboard",
                "html": "<p>stale</p>"
            })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/dashboards/{dashboard_id}"),
            Some(json!({ "expected_revision": 1, "name": "stale-renamed-dashboard" })),
        ),
        (
            Method::DELETE,
            format!("/api/v1/dashboards/{dashboard_id}"),
            None,
        ),
        (
            Method::PUT,
            format!("/api/v1/dashboards/{dashboard_id}/groups"),
            Some(json!({
                "group_ids": [group_id],
                "acknowledge_data_disclosure": true
            })),
        ),
        (
            Method::POST,
            "/api/v1/api-tokens".to_string(),
            Some(json!({
                "user_id": owner_user_id(&h).await,
                "name": "stale-token",
                "scopes": ["read:inventory"]
            })),
        ),
        (
            Method::DELETE,
            format!("/api/v1/api-tokens/{token_id}"),
            None,
        ),
    ];

    for (method, path, body) in cases {
        gate.arm();
        let app = h.app.clone();
        let actor_cookie = actor.clone();
        let path_for_task = path.clone();
        let method_for_task = method.clone();
        let target = tokio::spawn(async move {
            call(
                &app,
                method_for_task,
                &path_for_task,
                Some(&actor_cookie),
                body,
            )
            .await
        });
        wait_gate(&gate).await;

        let (status, _, _) = call(
            &h.app,
            Method::PATCH,
            &format!("/api/v1/users/{actor_id}"),
            Some(&owner),
            Some(json!({ "is_admin": false })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "demote actor failed");
        gate.release();

        let (status, _, _) = target.await.expect("mutation task");
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "stale admin mutation must be rejected: {method} {path}"
        );

        let (status, _, _) = call(
            &h.app,
            Method::PATCH,
            &format!("/api/v1/users/{actor_id}"),
            Some(&owner),
            Some(json!({ "is_admin": true })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "re-promote actor failed");
    }

    // Read-back: none of the rejected mutations committed any state.
    let stale_users: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = 'stalecreated'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(stale_users, 0);

    let (victim_display, victim_hash_after): (Option<String>, String) =
        sqlx::query_as("SELECT display_name, password_hash FROM users WHERE id = ?")
            .bind(&victim_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(victim_display, None);
    assert_eq!(victim_hash_after, victim_hash_before);

    let (group_name, group_count): (String, i64) = (
        sqlx::query_scalar("SELECT name FROM groups WHERE id = ?")
            .bind(&group_id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM groups")
            .fetch_one(&h.pool)
            .await
            .unwrap(),
    );
    assert_eq!(group_name, "baseline-group");
    assert_eq!(group_count, 1);
    let member_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE group_id = ? AND user_id = ?")
            .bind(&group_id)
            .bind(&victim_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(member_count, 1);

    let (site_name, site_count): (String, i64) = (
        sqlx::query_scalar("SELECT name FROM sites WHERE id = ?")
            .bind(site_id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM sites")
            .fetch_one(&h.pool)
            .await
            .unwrap(),
    );
    assert_eq!(site_name, "baseline-site");
    assert_eq!(site_count, 1);
    let (site_ok, last_seen): (i64, Option<String>) =
        sqlx::query_as("SELECT ok, last_seen_at FROM site_status WHERE site_id = ?")
            .bind(site_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(site_ok, 0);
    assert_eq!(last_seen, None);
    let stale_bucket: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM buckets WHERE name = 'stale-bucket'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(stale_bucket, 0);
    let bucket_roles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bucket_user_roles")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(bucket_roles, 0);
    let bucket_name: String = sqlx::query_scalar("SELECT name FROM buckets WHERE id = ?")
        .bind(&bucket_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(bucket_name, "baseline-bucket");

    let (dashboard_name, dashboard_revision, dashboard_count): (String, i64, i64) = (
        sqlx::query_scalar("SELECT name FROM dashboards WHERE id = ?")
            .bind(&dashboard_id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT revision FROM dashboards WHERE id = ?")
            .bind(&dashboard_id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM dashboards")
            .fetch_one(&h.pool)
            .await
            .unwrap(),
    );
    assert_eq!(dashboard_name, "baseline-dashboard");
    assert_eq!(dashboard_revision, 1);
    assert_eq!(dashboard_count, 1);
    let dashboard_grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboard_group_access")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(dashboard_grants, 0);

    let (token_revoked, token_count): (Option<String>, i64) = (
        sqlx::query_scalar("SELECT revoked_at FROM api_tokens WHERE id = ?")
            .bind(&token_id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens")
            .fetch_one(&h.pool)
            .await
            .unwrap(),
    );
    assert_eq!(token_revoked, None);
    assert_eq!(token_count, 1);
}

#[tokio::test]
async fn sync_writes_reject_admin_demoted_after_precheck() {
    let gate = TestGate::new();
    let h = harness(None, None, Some(gate.clone()), None).await;
    let owner = bootstrap_admin(&h).await;
    let actor_id = create_user(&h, &owner, "actor", USER_PASSWORD, true).await;
    let actor = login(&h, "actor", USER_PASSWORD).await;

    let now = auth::now_iso();
    let site_id = "sync-race-site";
    sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES (?, 'sync-race-site', 'http://127.0.0.1:1', 'TEST_HA_TOKEN', ?, ?)",
    )
    .bind(site_id)
    .bind(&now)
    .bind(&now)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO site_status (site_id) VALUES (?)")
        .bind(site_id)
        .execute(&h.pool)
        .await
        .unwrap();

    gate.arm();
    let app = h.app.clone();
    let cookie = actor.clone();
    let target = tokio::spawn(async move {
        call(
            &app,
            Method::POST,
            "/api/v1/sites/sync-race-site/sync",
            Some(&cookie),
            None,
        )
        .await
    });
    // First pause: after AdminUser extraction, before the handler's precheck.
    wait_gate(&gate).await;
    // Rearm so the request pauses again after the precheck commit, before any
    // sync write transaction runs.
    gate.arm();
    gate.release();
    wait_gate(&gate).await;

    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{actor_id}"),
        Some(&owner),
        Some(json!({ "is_admin": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    gate.release();

    let (status, _, _) = target.await.expect("sync task");
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (site_ok, error, last_seen): (i64, Option<String>, Option<String>) =
        sqlx::query_as("SELECT ok, error, last_seen_at FROM site_status WHERE site_id = ?")
            .bind(site_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(site_ok, 0);
    assert_eq!(error, None);
    assert_eq!(last_seen, None);
}

#[tokio::test]
async fn create_site_reports_committed_creation_when_sync_loses_admin_race() {
    let gate = TestGate::new();
    let h = harness(None, None, None, Some(gate.clone())).await;
    let owner = bootstrap_admin(&h).await;
    let actor_id = create_user(&h, &owner, "actor", USER_PASSWORD, true).await;
    let actor = login(&h, "actor", USER_PASSWORD).await;

    gate.arm();
    let app = h.app.clone();
    let cookie = actor.clone();
    let target = tokio::spawn(async move {
        call(
            &app,
            Method::POST,
            "/api/v1/sites",
            Some(&cookie),
            Some(json!({
                "name": "race-created-site",
                "url": "http://127.0.0.1:1",
                "token_env": "TEST_HA_TOKEN"
            })),
        )
        .await
    });
    // Pause after the create transaction committed, before the handler sync.
    wait_gate(&gate).await;

    let committed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sites WHERE name = 'race-created-site'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(committed, 1, "site must already be committed at the gate");

    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{actor_id}"),
        Some(&owner),
        Some(json!({ "is_admin": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    gate.release();

    let (status, _, created) = target.await.expect("create site task");
    assert_eq!(
        status,
        StatusCode::CREATED,
        "committed creation must not become a post-commit authorization error: {created}"
    );
    assert_eq!(created["name"], json!("race-created-site"));
    assert_eq!(created["ok"], json!(false), "sync must not claim success");
    let id = created["id"].as_str().expect("site id").to_string();

    // Read-back via REST and SQL confirms the committed site/status remained
    // and accurately records an unsynced site rather than an error response.
    let (status, _, read_back) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_back, created);

    let (site_rows, status_rows, ok, error, last_seen): (
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
    ) = (
        sqlx::query_scalar("SELECT COUNT(*) FROM sites WHERE id = ?")
            .bind(&id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM site_status WHERE site_id = ?")
            .bind(&id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT ok FROM site_status WHERE site_id = ?")
            .bind(&id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT error FROM site_status WHERE site_id = ?")
            .bind(&id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT last_seen_at FROM site_status WHERE site_id = ?")
            .bind(&id)
            .fetch_one(&h.pool)
            .await
            .unwrap(),
    );
    assert_eq!(site_rows, 1);
    assert_eq!(status_rows, 1);
    assert_eq!(ok, 0);
    assert_eq!(error, None);
    assert_eq!(last_seen, None);
}

async fn owner_user_id(h: &Harness) -> String {
    sqlx::query_scalar("SELECT id FROM users WHERE username = ?")
        .bind(ADMIN_USER)
        .fetch_one(&h.pool)
        .await
        .unwrap()
}
