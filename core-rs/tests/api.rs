//! End-to-end HTTP tests against the real router and a temp SQLite store.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::body::Body;
use axum::http::header::{self, HeaderMap};
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use castellan_core::{auth, config::Config, db, routes, state::AppState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tower::ServiceExt;

const ADMIN_USER: &str = "owner";
const ADMIN_PASSWORD: &str = "correct horse battery staple";
const USER_PASSWORD: &str = "another long password 42";

struct Harness {
    app: Router,
    pool: SqlitePool,
    _dir: TempDir,
}

async fn harness_with_ttl(ttl_secs: i64) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::for_tests(dir.path().join("castellan-test.db"));
    config.session_ttl_secs = ttl_secs;
    let pool = db::connect(&config.db_path).await.expect("db connect");
    let app = routes::router(AppState::new(pool.clone(), config));
    Harness {
        app,
        pool,
        _dir: dir,
    }
}

async fn harness() -> Harness {
    harness_with_ttl(3600).await
}

async fn harness_with_cookie_secure(cookie_secure: bool) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::for_tests(dir.path().join("castellan-test.db"));
    config.cookie_secure = cookie_secure;
    let pool = db::connect(&config.db_path).await.expect("db connect");
    let app = routes::router(AppState::new(pool.clone(), config));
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
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, headers, value)
}

fn set_cookie(headers: &HeaderMap) -> String {
    headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("set-cookie utf8")
        .to_string()
}

fn session_token(headers: &HeaderMap) -> String {
    let pair = set_cookie(headers)
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string();
    pair.strip_prefix("__Host-castellan_session=")
        .or_else(|| pair.strip_prefix("castellan_session="))
        .expect("session cookie name")
        .to_string()
}

async fn login(app: &Router, username: &str, password: &str) -> String {
    let (status, headers, body) = call(
        app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": username, "password": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login failed: {body}");
    assert!(headers.contains_key(header::SET_COOKIE));
    session_token(&headers)
}

async fn bootstrap(h: &Harness) {
    let created = auth::bootstrap_admin(&h.pool, ADMIN_USER, ADMIN_PASSWORD)
        .await
        .expect("bootstrap");
    assert!(created);
}

async fn admin_cookie(h: &Harness) -> String {
    if !auth::bootstrap_admin(&h.pool, ADMIN_USER, ADMIN_PASSWORD)
        .await
        .expect("bootstrap")
    {
        // already bootstrapped
    }
    login(&h.app, ADMIN_USER, ADMIN_PASSWORD).await
}

/// Create a user through the API and return its id.
async fn create_user(
    h: &Harness,
    admin: &str,
    username: &str,
    password: &str,
    is_admin: bool,
) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(admin),
        Some(json!({ "username": username, "password": password, "is_admin": is_admin })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create user failed: {body}");
    body["id"].as_str().expect("user id").to_string()
}

async fn create_group(h: &Harness, admin: &str, name: &str) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/groups",
        Some(admin),
        Some(json!({ "name": name, "description": "test group" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create group failed: {body}");
    body["id"].as_str().expect("group id").to_string()
}

fn assert_no_secrets(body: &Value, secret: &str) {
    let text = body.to_string();
    assert!(!text.contains(secret), "response leaked a secret");
    assert!(
        !text.contains("password_hash"),
        "response leaked password_hash"
    );
    if let Some(object) = body.as_object() {
        assert!(
            !object.contains_key("password"),
            "response has password field"
        );
    }
}

// --- tests ----------------------------------------------------------------

#[tokio::test]
async fn healthz_ok_without_version_disclosure() {
    let h = harness().await;
    let (status, _, body) = call(&h.app, Method::GET, "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], json!(true));
    assert!(
        body.get("version").is_none(),
        "healthz must not disclose the version: {body}"
    );
}

#[tokio::test]
async fn first_run_onboarding_creates_only_one_admin_then_closes() {
    let h = harness().await;

    let (status, _, body) = call(&h.app, Method::GET, "/api/v1/setup/status", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["needs_setup"], json!(true));

    // Existing login is still rejected before setup.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Validation errors do not consume the one-time setup.
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/setup/admin",
        None,
        Some(json!({ "username": "x", "password": "short" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");

    // Concurrent first-run requests cannot both create an administrator.
    let req = |username: &str| json!({ "username": username, "password": ADMIN_PASSWORD });
    let (a, b) = tokio::join!(
        call(
            &h.app,
            Method::POST,
            "/api/v1/setup/admin",
            None,
            Some(req(ADMIN_USER))
        ),
        call(
            &h.app,
            Method::POST,
            "/api/v1/setup/admin",
            None,
            Some(req("intruder"))
        ),
    );
    let statuses = [a.0, b.0];
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::CREATED)
            .count(),
        1,
        "exactly one concurrent setup may succeed: {statuses:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::CONFLICT)
            .count(),
        1,
        "the losing concurrent setup must conflict: {statuses:?}"
    );
    let winner = if a.0 == StatusCode::CREATED {
        ADMIN_USER
    } else {
        "intruder"
    };
    assert_no_secrets(&a.2, ADMIN_PASSWORD);
    assert_no_secrets(&b.2, ADMIN_PASSWORD);

    let (status, _, body) = call(&h.app, Method::GET, "/api/v1/setup/status", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["needs_setup"], json!(false));

    // Onboarding closes permanently, even for a different username.
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/setup/admin",
        None,
        Some(json!({ "username": "second", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");

    // The created account is an active administrator and can sign in.
    let cookie = login(&h.app, winner, ADMIN_PASSWORD).await;
    let (status, _, me) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&cookie), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["username"], json!(winner));
    assert_eq!(me["is_admin"], json!(true));
    assert_eq!(me["is_active"], json!(true));

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&h.pool)
        .await
        .expect("user count");
    assert_eq!(count, 1, "only the first administrator may exist");
}

#[tokio::test]
async fn bootstrap_login_cookie_flags_and_me() {
    let h = harness().await;

    // No users yet: any login is rejected generically.
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["message"], "invalid username or password");

    bootstrap(&h).await;

    // Wrong password and unknown user return the same generic error, no cookie.
    for (username, password) in [
        (ADMIN_USER, "wrong password here"),
        ("nobody", ADMIN_PASSWORD),
    ] {
        let (status, headers, body) = call(
            &h.app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "username": username, "password": password })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["message"], "invalid username or password");
        assert!(!headers.contains_key(header::SET_COOKIE));
    }

    // Username is case-insensitive on login.
    let (status, headers, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "  Owner ", "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = set_cookie(&headers);
    assert!(
        cookie.starts_with("__Host-castellan_session="),
        "__Host- cookie name required: {cookie}"
    );
    assert!(cookie.contains("HttpOnly"), "cookie: {cookie}");
    assert!(cookie.contains("SameSite=Strict"), "cookie: {cookie}");
    assert!(cookie.contains("Secure"), "cookie: {cookie}");
    assert!(cookie.contains("Path=/"), "cookie: {cookie}");
    assert_eq!(body["user"]["username"], json!("owner"));
    assert_eq!(body["user"]["is_admin"], json!(true));
    assert_eq!(body["user"]["is_active"], json!(true));
    assert_no_secrets(&body, ADMIN_PASSWORD);
    let keys: Vec<&String> = body["user"].as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 8, "unexpected user fields: {keys:?}");

    // Read-back: session and me.
    let token = session_token(&headers);
    let (status, _, me) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["username"], json!("owner"));
    assert!(me["last_login_at"].is_string());

    // Read-back: the stored hash is Argon2id and never plaintext; session stored hashed.
    let hash: String =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE username = 'owner'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert!(hash.starts_with("$argon2id$"), "unexpected hash format");
    assert!(!hash.contains(ADMIN_PASSWORD));
    let stored_token_hash: String = sqlx::query_scalar("SELECT token_hash FROM sessions LIMIT 1")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(stored_token_hash.len(), 64);
    assert_ne!(stored_token_hash, token);
}

#[tokio::test]
async fn concurrent_first_admin_bootstrap_creates_exactly_one_admin() {
    let h = harness().await;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(4));
    let mut tasks = Vec::new();
    for i in 0..4 {
        let pool = h.pool.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            auth::bootstrap_admin(&pool, &format!("admin{i}"), "concurrent long password 42")
                .await
                .expect("bootstrap")
        }));
    }
    let mut created = 0;
    for task in tasks {
        if task.await.expect("bootstrap task") {
            created += 1;
        }
    }
    assert_eq!(created, 1, "exactly one concurrent bootstrap may win");
    let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(users, 1);
    let (username, is_admin): (String, i64) =
        sqlx::query_as("SELECT username, is_admin FROM users")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert!(username.starts_with("admin"));
    assert_eq!(is_admin, 1);
}

#[tokio::test]
async fn second_bootstrap_is_a_noop() {
    let h = harness().await;
    bootstrap(&h).await;
    let second = auth::bootstrap_admin(&h.pool, "intruder", "another long password")
        .await
        .expect("second bootstrap");
    assert!(!second);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let _ = login(&h.app, ADMIN_USER, ADMIN_PASSWORD).await;
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "intruder", "password": "another long password" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_endpoints_require_auth_and_admin_role() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;

    // Missing / bogus session.
    for cookie in [
        None,
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
    ] {
        let (status, _, body) = call(&h.app, Method::GET, "/api/v1/users", cookie, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], json!("unauthorized"));
    }

    // A non-admin logs in and is fenced off from management routes.
    create_user(&h, &admin, "alice", USER_PASSWORD, false).await;
    let alice = login(&h.app, "alice", USER_PASSWORD).await;
    let (status, _, me) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["is_admin"], json!(false));
    for (method, path, body) in [
        (Method::GET, "/api/v1/users".to_string(), None),
        (
            Method::POST,
            "/api/v1/users".to_string(),
            Some(json!({"username":"mallory","password":"a long password"})),
        ),
        (Method::GET, "/api/v1/groups".to_string(), None),
        (
            Method::POST,
            "/api/v1/groups".to_string(),
            Some(json!({"name":"ops"})),
        ),
    ] {
        let (status, _, body) = call(&h.app, method.clone(), &path, Some(&alice), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(body["error"]["code"], json!("forbidden"));
    }

    // Every per-resource admin route is guarded too, not just the collections.
    let (status, _, created) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(&admin),
        Some(json!({"username": "victim", "password": USER_PASSWORD})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let victim_id = created["id"].as_str().unwrap().to_string();
    let (status, _, group) = call(
        &h.app,
        Method::POST,
        "/api/v1/groups",
        Some(&admin),
        Some(json!({"name": "ops-team"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let group_id = group["id"].as_str().unwrap().to_string();
    let user_path = format!("/api/v1/users/{victim_id}");
    let user_password_path = format!("/api/v1/users/{victim_id}/password");
    let user_groups_path = format!("/api/v1/users/{victim_id}/groups");
    let group_path = format!("/api/v1/groups/{group_id}");
    let members_path = format!("/api/v1/groups/{group_id}/members");
    let member_path = format!("/api/v1/groups/{group_id}/members/{victim_id}");
    for (method, path, body) in [
        (Method::GET, user_path.clone(), None),
        (
            Method::PATCH,
            user_path.clone(),
            Some(json!({"display_name": "x"})),
        ),
        (Method::DELETE, user_path.clone(), None),
        (
            Method::POST,
            user_password_path,
            Some(json!({"password": "another long password"})),
        ),
        (Method::GET, user_groups_path, None),
        (Method::GET, group_path.clone(), None),
        (
            Method::PATCH,
            group_path.clone(),
            Some(json!({"description": "x"})),
        ),
        (Method::DELETE, group_path.clone(), None),
        (Method::GET, members_path, None),
        (Method::PUT, member_path.clone(), None),
        (Method::DELETE, member_path, None),
    ] {
        let (status, _, body) = call(&h.app, method.clone(), &path, Some(&alice), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(body["error"]["code"], json!("forbidden"));
    }
}

#[tokio::test]
async fn user_crud_and_validation() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;

    // Create with normalisation of username and display name.
    let (status, _, created) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(&admin),
        Some(json!({ "username": "Alice", "password": USER_PASSWORD, "display_name": "  Alice A  " })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["username"], json!("alice"));
    assert_eq!(created["display_name"], json!("Alice A"));
    assert_eq!(created["is_admin"], json!(false));
    assert_eq!(created["is_active"], json!(true));
    assert_no_secrets(&created, USER_PASSWORD);
    let alice_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(alice_id.len(), 36, "expected UUID");

    // Duplicate (case-insensitive) → 409.
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(&admin),
        Some(json!({ "username": "ALICE", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], json!("conflict"));

    // Validation failures.
    for payload in [
        json!({ "username": "ab", "password": USER_PASSWORD }),
        json!({ "username": "bad name", "password": USER_PASSWORD }),
        json!({ "username": "validname", "password": "short" }),
        json!({ "username": "validname", "password": USER_PASSWORD, "display_name": "x".repeat(101) }),
    ] {
        let (status, _, body) = call(
            &h.app,
            Method::POST,
            "/api/v1/users",
            Some(&admin),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "payload {payload}: {body}"
        );
        assert_eq!(body["error"]["code"], json!("validation_error"));
    }
    // None of the rejected payloads were stored.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(count, 2, "only the bootstrap admin and alice should exist");

    // List, pagination and search.
    let (status, _, page) = call(&h.app, Method::GET, "/api/v1/users", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["total"], json!(2));
    let names: Vec<&str> = page["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["username"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["alice", "owner"]);
    let (_, _, page) = call(
        &h.app,
        Method::GET,
        "/api/v1/users?q=ali",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(page["total"], json!(1));
    assert_eq!(page["users"][0]["username"], json!("alice"));
    let (_, _, page) = call(
        &h.app,
        Method::GET,
        "/api/v1/users?limit=1&offset=1",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(page["total"], json!(2));
    assert_eq!(page["users"].as_array().unwrap().len(), 1);

    // Get one; unknown id → 404.
    let (status, _, one) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/users/{alice_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(one["username"], json!("alice"));
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        "/api/v1/users/does-not-exist",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Patch display name, promote, then read back as admin and as alice.
    let (status, _, patched) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{alice_id}"),
        Some(&admin),
        Some(json!({ "display_name": "Alice Baker", "is_admin": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["display_name"], json!("Alice Baker"));
    assert_eq!(patched["is_admin"], json!(true));
    let alice = login(&h.app, "alice", USER_PASSWORD).await;
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/users", Some(&alice), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "promoted user should reach admin routes"
    );

    // Deactivate alice: her session dies and she can no longer log in.
    let (status, _, patched) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{alice_id}"),
        Some(&admin),
        Some(json!({ "is_active": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["is_active"], json!(false));
    assert_eq!(
        patched["display_name"],
        json!("Alice Baker"),
        "untouched fields preserved"
    );
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&alice), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "alice", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["message"], "invalid username or password");

    // Delete: 204, then 404 on read-back.
    let (status, _, _) = call(
        &h.app,
        Method::DELETE,
        &format!("/api/v1/users/{alice_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/users/{alice_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn last_admin_and_self_protection() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;
    let (_, _, me) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&admin), None).await;
    let admin_id = me["id"].as_str().unwrap().to_string();

    // Last active admin cannot be demoted, deactivated or deleted (by anyone).
    for (method, body) in [
        (Method::PATCH, Some(json!({ "is_admin": false }))),
        (Method::PATCH, Some(json!({ "is_active": false }))),
        (Method::DELETE, None),
    ] {
        let (status, _, resp) = call(
            &h.app,
            method.clone(),
            &format!("/api/v1/users/{admin_id}"),
            Some(&admin),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{method}: {resp}");
    }

    // With a second active admin, the first can step down; admin routes then reject him.
    let bob_id = create_user(&h, &admin, "bob", USER_PASSWORD, true).await;
    let bob = login(&h.app, "bob", USER_PASSWORD).await;
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{admin_id}"),
        Some(&bob),
        Some(json!({ "is_admin": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/users", Some(&admin), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Deactivating the remaining active admin is blocked while the only other admin is inactive.
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{bob_id}"),
        Some(&bob),
        Some(json!({ "is_admin": false })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Bob restores admin of the first account, then an admin can deactivate the other admin.
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{admin_id}"),
        Some(&bob),
        Some(json!({ "is_admin": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admin = login(&h.app, ADMIN_USER, ADMIN_PASSWORD).await;
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{bob_id}"),
        Some(&admin),
        Some(json!({ "is_active": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // ...and delete him (inactive admin, another active admin remains).
    let (status, _, _) = call(
        &h.app,
        Method::DELETE,
        &format!("/api/v1/users/{bob_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn admin_password_reset_invalidates_sessions() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;
    let bob_id = create_user(&h, &admin, "bob", USER_PASSWORD, false).await;
    let bob = login(&h.app, "bob", USER_PASSWORD).await;

    // Invalid new password is rejected and nothing changes.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/users/{bob_id}/password"),
        Some(&admin),
        Some(json!({ "password": "short" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let _ = login(&h.app, "bob", USER_PASSWORD).await;

    // Unknown user → 404.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/users/nope/password",
        Some(&admin),
        Some(json!({ "password": "a brand new long password" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Valid reset: old session and old password stop working, new password works.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/users/{bob_id}/password"),
        Some(&admin),
        Some(json!({ "password": "a brand new long password" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&bob), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "bob", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = login(&h.app, "bob", "a brand new long password").await;

    // Admin resetting his own password keeps his current session alive.
    let (_, _, me) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&admin), None).await;
    let admin_id = me["id"].as_str().unwrap().to_string();
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/users/{admin_id}/password"),
        Some(&admin),
        Some(json!({ "password": "a rotated admin password 1" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&admin), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "own session should survive own reset"
    );
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = login(&h.app, ADMIN_USER, "a rotated admin password 1").await;
}

#[tokio::test]
async fn self_password_change_keeps_current_session_only() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;
    create_user(&h, &admin, "carol", USER_PASSWORD, false).await;
    let first = login(&h.app, "carol", USER_PASSWORD).await;
    let second = login(&h.app, "carol", USER_PASSWORD).await;
    assert_ne!(first, second);

    // Wrong current password → 401, nothing changes.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/password",
        Some(&first),
        Some(json!({ "current_password": "not the password", "new_password": "a fresh long password" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = login(&h.app, "carol", USER_PASSWORD).await;

    // Weak new password → 422, nothing changes.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/password",
        Some(&first),
        Some(json!({ "current_password": USER_PASSWORD, "new_password": "short" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Valid change.
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/password",
        Some(&first),
        Some(json!({ "current_password": USER_PASSWORD, "new_password": "a fresh long password" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&first), None).await;
    assert_eq!(status, StatusCode::OK, "current session should stay valid");
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&second), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "other sessions should be revoked"
    );
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "carol", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = login(&h.app, "carol", "a fresh long password").await;
}

#[tokio::test]
async fn logout_clears_session_and_cookie() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;

    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/logout",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cookie = set_cookie(&headers);
    assert!(
        cookie.starts_with("__Host-castellan_session=;"),
        "logout must clear the active Secure cookie name: {cookie}"
    );
    assert!(cookie.contains("Max-Age=0"), "cookie: {cookie}");
    assert!(cookie.contains("HttpOnly"), "cookie: {cookie}");
    assert!(cookie.contains("Secure"), "cookie: {cookie}");
    assert!(cookie.contains("SameSite=Strict"), "cookie: {cookie}");
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&admin), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0, "session row should be gone");

    // Logout without a session is still 204 and clears the cookie.
    let (status, headers, _) = call(&h.app, Method::POST, "/api/v1/auth/logout", None, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(set_cookie(&headers).contains("Max-Age=0"));
}

async fn request_with_raw_cookie(
    app: &Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
) -> StatusCode {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(value) = cookie {
        builder = builder.header(header::COOKIE, value);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("response");
    response.status()
}

#[tokio::test]
async fn secure_cookie_name_is_mode_specific_and_logout_clears_that_cookie() {
    // Secure mode: only `__Host-castellan_session` is accepted. The plain
    // sibling-subdomain-shadowable name must not authenticate, even with a
    // valid token.
    let h = harness_with_cookie_secure(true).await;
    assert!(auth::bootstrap_admin(&h.pool, ADMIN_USER, ADMIN_PASSWORD)
        .await
        .unwrap());
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let set = set_cookie(&headers);
    assert!(
        set.starts_with("__Host-castellan_session="),
        "cookie: {set}"
    );
    assert!(set.contains("; Secure"), "cookie: {set}");
    let token = session_token(&headers);
    assert_eq!(
        request_with_raw_cookie(
            &h.app,
            Method::GET,
            "/api/v1/auth/me",
            Some(&format!("castellan_session={token}")),
        )
        .await,
        StatusCode::UNAUTHORIZED,
        "plain cookie name must be ignored when Secure is enabled"
    );
    assert_eq!(
        request_with_raw_cookie(
            &h.app,
            Method::GET,
            "/api/v1/auth/me",
            Some(&format!("__Host-castellan_session={token}")),
        )
        .await,
        StatusCode::OK
    );
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/logout",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cleared = set_cookie(&headers);
    assert!(
        cleared.starts_with("__Host-castellan_session=;"),
        "logout must clear the configured Secure cookie: {cleared}"
    );
    assert!(cleared.contains("; Secure"), "cookie: {cleared}");
    assert!(cleared.contains("Max-Age=0"), "cookie: {cleared}");
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0);

    // Plain-HTTP development mode: the plain name is issued/accepted and the
    // `__Host-` name is not accepted under that configuration.
    let h = harness_with_cookie_secure(false).await;
    assert!(auth::bootstrap_admin(&h.pool, ADMIN_USER, ADMIN_PASSWORD)
        .await
        .unwrap());
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let set = set_cookie(&headers);
    assert!(set.starts_with("castellan_session="), "cookie: {set}");
    assert!(!set.contains("; Secure"), "cookie: {set}");
    let token = session_token(&headers);
    assert_eq!(
        request_with_raw_cookie(
            &h.app,
            Method::GET,
            "/api/v1/auth/me",
            Some(&format!("__Host-castellan_session={token}")),
        )
        .await,
        StatusCode::UNAUTHORIZED,
        "Secure-prefixed cookie name must be ignored when Secure is disabled"
    );
    assert_eq!(
        request_with_raw_cookie(
            &h.app,
            Method::GET,
            "/api/v1/auth/me",
            Some(&format!("castellan_session={token}")),
        )
        .await,
        StatusCode::OK
    );
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/auth/logout")
        .header(header::COOKIE, format!("castellan_session={token}"))
        .body(Body::empty())
        .unwrap();
    let response = h.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let cleared = set_cookie(response.headers());
    assert!(
        cleared.starts_with("castellan_session=;"),
        "logout must clear the plain configured cookie: {cleared}"
    );
    assert!(!cleared.contains("; Secure"), "cookie: {cleared}");
    assert!(cleared.contains("Max-Age=0"), "cookie: {cleared}");
}

#[tokio::test]
async fn role_transitions_keep_sessions_but_apply_privileges_live() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;
    let bob_id = create_user(&h, &admin, "bob", USER_PASSWORD, false).await;
    let bob = login(&h.app, "bob", USER_PASSWORD).await;

    // Promotion makes the existing session admin without re-login.
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{bob_id}"),
        Some(&admin),
        Some(json!({ "is_admin": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/users", Some(&bob), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "promoted session reaches admin route"
    );

    // Demotion invalidates only admin privileges, not the session row itself:
    // the user stays authenticated for non-admin routes and is immediately
    // fenced off from admin routes.
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{bob_id}"),
        Some(&admin),
        Some(json!({ "is_admin": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, me) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&bob), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "role change must not delete the session"
    );
    assert_eq!(me["is_admin"], json!(false));
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/users", Some(&bob), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = ?")
        .bind(&bob_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(sessions, 1);
}

#[tokio::test]
async fn groups_and_membership() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;

    // Create, validation, duplicate.
    let (status, _, group) = call(
        &h.app,
        Method::POST,
        "/api/v1/groups",
        Some(&admin),
        Some(json!({ "name": "  Family  ", "description": "Household members" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(group["name"], json!("Family"));
    assert_eq!(group["description"], json!("Household members"));
    assert_eq!(group["member_count"], json!(0));
    let group_id = group["id"].as_str().unwrap().to_string();

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/groups",
        Some(&admin),
        Some(json!({ "name": "Family" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    for payload in [
        json!({ "name": "   " }),
        json!({ "name": "x".repeat(81) }),
        json!({ "name": "ok", "description": "d".repeat(501) }),
    ] {
        let (status, _, _) = call(
            &h.app,
            Method::POST,
            "/api/v1/groups",
            Some(&admin),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "payload {payload}"
        );
    }

    let guests_id = create_group(&h, &admin, "Guests").await;

    // List + search.
    let (status, _, page) = call(&h.app, Method::GET, "/api/v1/groups", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["total"], json!(2));
    let (_, _, page) = call(
        &h.app,
        Method::GET,
        "/api/v1/groups?q=fam",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(page["total"], json!(1));
    assert_eq!(page["groups"][0]["id"], json!(group_id));

    // Get and patch.
    let (status, _, one) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(one["name"], json!("Family"));
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        "/api/v1/groups/nope",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, patched) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        Some(json!({ "description": "Everyone at home" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["name"], json!("Family"));
    assert_eq!(patched["description"], json!("Everyone at home"));
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        Some(json!({ "name": "Guests" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "rename onto an existing group name"
    );

    // Membership.
    let alice_id = create_user(&h, &admin, "alice", USER_PASSWORD, false).await;
    let bob_id = create_user(&h, &admin, "bob", USER_PASSWORD, false).await;
    let path = format!("/api/v1/groups/{group_id}/members/{alice_id}");
    let (status, _, _) = call(&h.app, Method::PUT, &path, Some(&admin), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(&h.app, Method::PUT, &path, Some(&admin), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "adding twice is idempotent");
    let (status, _, _) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/groups/{group_id}/members/missing-user"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/groups/missing-group/members/{alice_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Read back member count and member list.
    let (_, _, one) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(one["member_count"], json!(1));
    let (status, _, members) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{group_id}/members"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(members["total"], json!(1));
    assert_eq!(members["members"][0]["username"], json!("alice"));
    assert_no_secrets(&members, USER_PASSWORD);

    // Reverse lookup: user → groups.
    let (status, _, user_groups) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/users/{alice_id}/groups"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(user_groups["groups"].as_array().unwrap().len(), 1);
    assert_eq!(user_groups["groups"][0]["id"], json!(group_id));

    // Add bob to Guests, then deleting bob cascades membership.
    let (status, _, _) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/groups/{guests_id}/members/{bob_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &h.app,
        Method::DELETE,
        &format!("/api/v1/users/{bob_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, members) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{guests_id}/members"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(members["total"], json!(0));
    let (_, _, guests) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{guests_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(guests["member_count"], json!(0));

    // Remove member; removing again is 404.
    let (status, _, _) = call(&h.app, Method::DELETE, &path, Some(&admin), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(&h.app, Method::DELETE, &path, Some(&admin), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, _, one) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(one["member_count"], json!(0));

    // Delete group; members list is gone too.
    let (status, _, _) = call(
        &h.app,
        Method::DELETE,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups/{group_id}/members"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &h.app,
        Method::DELETE,
        &format!("/api/v1/groups/{group_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn expired_session_is_rejected() {
    let h = harness_with_ttl(-1).await;
    let admin = admin_cookie(&h).await;
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&admin), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn security_headers_present_on_all_responses() {
    let h = harness().await;
    for (method, path, body) in [
        (Method::GET, "/healthz", None),
        (
            Method::POST,
            "/api/v1/auth/login",
            Some(json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD })),
        ),
        (Method::GET, "/api/v1/users", None),
    ] {
        let (_, headers, _) = call(&h.app, method, path, None, body).await;
        assert_eq!(
            headers.get(header::CACHE_CONTROL).unwrap(),
            "no-store",
            "{path}"
        );
        assert_eq!(
            headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff",
            "{path}"
        );
        assert_eq!(
            headers.get(header::REFERRER_POLICY).unwrap(),
            "no-referrer",
            "{path}"
        );
        assert_eq!(
            headers.get(header::X_FRAME_OPTIONS).unwrap(),
            "DENY",
            "{path}"
        );
    }
}

#[tokio::test]
async fn login_throttle_locks_after_ten_failures_and_resets_on_success() {
    let h = harness().await;
    bootstrap(&h).await;

    let bad_login = |username: &'static str, password: &'static str| {
        let app = h.app.clone();
        async move {
            call(
                &app,
                Method::POST,
                "/api/v1/auth/login",
                None,
                Some(json!({ "username": username, "password": password })),
            )
            .await
        }
    };

    // Nine failures, then a success resets the counter.
    for _ in 0..9 {
        let (status, _, _) = bad_login(ADMIN_USER, "wrong password").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let _ = login(&h.app, ADMIN_USER, ADMIN_PASSWORD).await;

    // Ten more failures lock the username.
    for i in 0..10 {
        let (status, _, body) = bad_login(ADMIN_USER, "wrong password").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {i}: {body}");
    }
    let (status, headers, body) = bad_login(ADMIN_USER, ADMIN_PASSWORD).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], json!("too_many_requests"));
    assert!(headers.get(header::RETRY_AFTER).is_some());

    // Unknown usernames are throttled identically (no account enumeration).
    for _ in 0..10 {
        let (status, _, _) = bad_login("ghost", "wrong password").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _, _) = bad_login("ghost", "wrong password").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // An over-long username is rejected without being tracked.
    let long_username = "a".repeat(129);
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": long_username, "password": "whatever long password" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn search_query_length_is_capped() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;
    let long_q = "x".repeat(129);
    let (status, _, body) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/users?q={long_q}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], json!("validation_error"));
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/groups?q={long_q}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn concurrent_admin_demotions_cannot_remove_all_admins() {
    let h = harness().await;
    let owner = admin_cookie(&h).await;
    let (_, _, me) = call(&h.app, Method::GET, "/api/v1/auth/me", Some(&owner), None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    let second_id = create_user(&h, &owner, "second", USER_PASSWORD, true).await;
    let second = login(&h.app, "second", USER_PASSWORD).await;

    // Each admin tries to demote the other at the same time.
    let second_path = format!("/api/v1/users/{second_id}");
    let owner_path = format!("/api/v1/users/{owner_id}");
    let (a, b) = tokio::join!(
        call(
            &h.app,
            Method::PATCH,
            &second_path,
            Some(&owner),
            Some(json!({ "is_admin": false })),
        ),
        call(
            &h.app,
            Method::PATCH,
            &owner_path,
            Some(&second),
            Some(json!({ "is_admin": false })),
        ),
    );
    let statuses = [a.0, b.0];
    assert_eq!(
        statuses.iter().filter(|s| **s == StatusCode::OK).count(),
        1,
        "exactly one demotion should succeed: {statuses:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::FORBIDDEN)
            .count(),
        1,
        "the other demotion must fail live admin revalidation: {statuses:?}"
    );

    // Read-back: at least one active admin remains.
    let active_admins: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE is_admin = 1 AND is_active = 1")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(active_admins, 1);
}

#[tokio::test]
async fn concurrent_display_name_update_does_not_resurrect_deactivated_user() {
    let h = harness().await;
    let admin = admin_cookie(&h).await;
    let bob_id = create_user(&h, &admin, "bob", USER_PASSWORD, false).await;
    let bob_path = format!("/api/v1/users/{bob_id}");

    // Race a deactivation against a display-name rename. With the serialised
    // transaction both must land: the user ends up inactive AND renamed.
    let (rename, deactivate) = tokio::join!(
        call(
            &h.app,
            Method::PATCH,
            &bob_path,
            Some(&admin),
            Some(json!({ "display_name": "Renamed Bob" })),
        ),
        call(
            &h.app,
            Method::PATCH,
            &bob_path,
            Some(&admin),
            Some(json!({ "is_active": false })),
        ),
    );
    assert_eq!(rename.0, StatusCode::OK, "{:?}", rename.2);
    assert_eq!(deactivate.0, StatusCode::OK, "{:?}", deactivate.2);

    let (_, _, readback) = call(&h.app, Method::GET, &bob_path, Some(&admin), None).await;
    assert_eq!(readback["is_active"], json!(false));
    assert_eq!(readback["display_name"], json!("Renamed Bob"));
}

#[tokio::test]
async fn cross_origin_mutations_are_rejected() {
    let h = harness().await;
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/auth/login")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD }).to_string(),
        ))
        .expect("request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // DNS-rebinding-style Host not on the allowlist is rejected even when the
    // Origin matches it.
    let request = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/sites")
        .header(header::HOST, "evil.example")
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::empty())
        .expect("request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Same-origin request is allowed through to normal handling (401 unauth).
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/auth/login")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD }).to_string(),
        ))
        .expect("request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sessions_per_user_are_capped() {
    let h = harness().await;
    bootstrap(&h).await;
    for _ in 0..23 {
        let _ = login(&h.app, ADMIN_USER, ADMIN_PASSWORD).await;
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert!(count <= 20, "session rows must be capped, got {count}");
}

#[cfg(unix)]
#[tokio::test]
async fn database_file_permissions_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("perms.db");
    let pool = db::connect(&path).await.expect("db connect");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "db file must be 0600, got {mode:o}");
    pool.close().await;
}
