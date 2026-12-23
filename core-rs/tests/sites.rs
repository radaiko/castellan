//! End-to-end tests for sites, the read-only HA connector and inventory.
//! Source-available, All Rights Reserved (see LICENSE).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::header::{self, HeaderMap};
use axum::http::{Method, Request, Response, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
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
const HA_TOKEN: &str = "ha-mock-secret-token-9d2f";

// --- mock Home Assistant ---------------------------------------------------

struct MockHa {
    token: String,
    fail_status: Option<u16>,
    redirect_to: Option<String>,
    hits: Vec<String>,
    /// If set, every WS registry command is denied with this untrusted error
    /// code (used to prove it is never reflected into logs/status/API).
    deny_error_code: Option<String>,
    /// If set, WS registry results are `null` instead of the registry lists.
    malformed_registry: bool,
    /// If set, the area registry contains an over-long area_id.
    invalid_area_id: bool,
    /// Artificial delay before answering, to exercise sync races.
    delay_ms: u64,
    /// Optional signal fired when a delayed request has been received.
    notify: Option<Arc<tokio::sync::Notify>>,
}

impl MockHa {
    fn new(redirect_to: Option<String>) -> Self {
        Self {
            token: HA_TOKEN.to_string(),
            fail_status: None,
            redirect_to,
            hits: Vec::new(),
            deny_error_code: None,
            malformed_registry: false,
            invalid_area_id: false,
            delay_ms: 0,
            notify: None,
        }
    }
}

fn text_response(message: Value) -> Message {
    Message::Text(message.to_string().into())
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(mock): State<Arc<Mutex<MockHa>>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, mock))
}

async fn handle_ws(mut socket: WebSocket, mock: Arc<Mutex<MockHa>>) {
    let token = { mock.lock().unwrap().token.clone() };
    if socket
        .send(text_response(json!({ "type": "auth_required" })))
        .await
        .is_err()
    {
        return;
    }
    let mut authed = false;
    while let Some(Ok(msg)) = socket.recv().await {
        let Message::Text(text) = msg else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("auth") => {
                let got = value.get("access_token").and_then(Value::as_str);
                if got == Some(token.as_str()) {
                    authed = true;
                    if socket
                        .send(text_response(json!({ "type": "auth_ok" })))
                        .await
                        .is_err()
                    {
                        return;
                    }
                } else {
                    let _ = socket
                        .send(text_response(json!({ "type": "auth_invalid" })))
                        .await;
                    return;
                }
            }
            Some(cmd) if authed => {
                let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
                let (deny, malformed, invalid_area, delay_ms, notify) = {
                    let m = mock.lock().unwrap();
                    (
                        m.deny_error_code.clone(),
                        m.malformed_registry,
                        m.invalid_area_id,
                        m.delay_ms,
                        m.notify.clone(),
                    )
                };
                if delay_ms > 0 {
                    if let Some(n) = notify {
                        n.notify_one();
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
                if let Some(code) = deny {
                    let reply = json!({
                        "id": id,
                        "type": "result",
                        "success": false,
                        "error": { "code": code, "message": code }
                    });
                    if socket.send(text_response(reply)).await.is_err() {
                        return;
                    }
                    continue;
                }
                if malformed {
                    let reply =
                        json!({ "id": id, "type": "result", "success": true, "result": null });
                    if socket.send(text_response(reply)).await.is_err() {
                        return;
                    }
                    continue;
                }
                let result = match cmd {
                    "config/entity_registry/list" => json!([
                        { "entity_id": "light.kitchen", "area_id": "kitchen" },
                        { "entity_id": "light.hallway", "device_id": "dev1" },
                        { "entity_id": "sensor.temp", "name": "Reg Temp" }
                    ]),
                    "config/device_registry/list" => json!([
                        { "id": "dev1", "area_id": "hall" }
                    ]),
                    "config/area_registry/list" if invalid_area => json!([
                        { "area_id": "x".repeat(129), "name": "Bad" }
                    ]),
                    "config/area_registry/list" => json!([
                        { "area_id": "kitchen", "name": "Kitchen", "floor_id": "ground" },
                        { "area_id": "hall", "name": "Hall", "floor_id": "ground" }
                    ]),
                    "config/floor_registry/list" => json!([
                        { "floor_id": "ground", "name": "Ground floor" }
                    ]),
                    _ => json!([]),
                };
                let reply =
                    json!({ "id": id, "type": "result", "success": true, "result": result });
                if socket.send(text_response(reply)).await.is_err() {
                    return;
                }
            }
            _ => {}
        }
    }
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(format!("Bearer {token}").as_str())
}

async fn config_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    headers: HeaderMap,
) -> Response<Body> {
    let (fail, redirect, ok, delay_ms, notify) = {
        let mut m = mock.lock().unwrap();
        m.hits.push("/api/config".to_string());
        (
            m.fail_status,
            m.redirect_to.clone(),
            authorized(&headers, &m.token),
            m.delay_ms,
            m.notify.clone(),
        )
    };
    if delay_ms > 0 {
        if let Some(n) = notify {
            n.notify_one();
        }
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    if let Some(location) = redirect {
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, location)
            .body(Body::empty())
            .unwrap();
    }
    if let Some(code) = fail {
        return Response::builder()
            .status(StatusCode::from_u16(code).unwrap())
            .body(Body::empty())
            .unwrap();
    }
    if !ok {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .unwrap();
    }
    let body = json!({ "version": "2026.12.1", "location_name": "Test Home" });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn states_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    headers: HeaderMap,
) -> Response<Body> {
    let (fail, ok) = {
        let mut m = mock.lock().unwrap();
        m.hits.push("/api/states".to_string());
        (m.fail_status, authorized(&headers, &m.token))
    };
    if let Some(code) = fail {
        return Response::builder()
            .status(StatusCode::from_u16(code).unwrap())
            .body(Body::empty())
            .unwrap();
    }
    if !ok {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .unwrap();
    }
    let body = json!([
        { "entity_id": "light.kitchen", "state": "on", "attributes": { "friendly_name": "Kitchen Light" }, "last_updated": "2026-12-22T10:00:00+00:00" },
        { "entity_id": "light.hallway", "state": "unavailable", "attributes": { "friendly_name": "Hallway Light" }, "last_updated": "2026-12-22T10:00:01+00:00" },
        { "entity_id": "sensor.temp", "state": "21.5", "attributes": {}, "last_updated": "2026-12-22T10:00:02+00:00" }
    ]);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

struct MockServer {
    addr: SocketAddr,
    mock: Arc<Mutex<MockHa>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockServer {
    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn hits(&self, path: &str) -> usize {
        self.mock
            .lock()
            .unwrap()
            .hits
            .iter()
            .filter(|h| h.as_str() == path)
            .count()
    }
}

async fn start_mock(port_target: Option<u16>) -> MockServer {
    let mock = Arc::new(Mutex::new(MockHa::new(
        port_target.map(|p| format!("http://127.0.0.1:{p}/stolen")),
    )));
    let app = Router::new()
        .route("/api/config", get(config_handler))
        .route("/api/states", get(states_handler))
        .route("/api/websocket", get(ws_handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockServer { addr, mock, task }
}

// --- app harness -----------------------------------------------------------

struct Harness {
    app: Router,
    pool: SqlitePool,
    _dir: TempDir,
}

// std::env is process-global; tests that read/set variables must not overlap.
// An async mutex keeps the guard usable across await points.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn env_guard() -> tokio::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().await
}

const ALLOWED_TOKEN_ENVS: [&str; 11] = [
    "TEST_HA_TOKEN_A",
    "TEST_HA_TOKEN_B",
    "TEST_HA_TOKEN_WRONG",
    "TEST_HA_TOKEN_MISSING",
    "TEST_HA_TOKEN_C",
    "TEST_HA_TOKEN_D",
    "TEST_HA_TOKEN_E",
    "TEST_HA_TOKEN_F",
    "TEST_HA_TOKEN_SLOW",
    "TEST_HA_TOKEN_RACE",
    "TEST_REDIRECT_TOKEN",
];

async fn harness() -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::for_tests(dir.path().join("castellan-test.db"));
    config.allowed_token_envs = ALLOWED_TOKEN_ENVS.iter().map(|s| s.to_string()).collect();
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
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, value)
}

fn session_token(headers: &HeaderMap) -> String {
    headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .to_string()
}

async fn bootstrap_admin(h: &Harness) -> String {
    auth::bootstrap_admin(&h.pool, ADMIN_USER, ADMIN_PASSWORD)
        .await
        .expect("bootstrap");
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": ADMIN_USER, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    session_token(&headers)
}

async fn create_regular_user(h: &Harness, admin_cookie: &str) -> String {
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(admin_cookie),
        Some(json!({ "username": "viewer", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": "viewer", "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    session_token(&headers)
}

// --- tests -----------------------------------------------------------------

#[tokio::test]
async fn sites_require_auth_and_admin() {
    let h = harness().await;
    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/sites", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let admin = bootstrap_admin(&h).await;
    let viewer = create_regular_user(&h, &admin).await;
    // Regular users get a filtered, authenticated view (no grants => empty).
    let (status, _, body) = call(&h.app, Method::GET, "/api/v1/sites", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["sites"].as_array().unwrap().len(), 0);
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&viewer),
        Some(json!({ "name": "x", "url": "http://127.0.0.1:1", "token_env": "SOME_TOKEN" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Invisible/nonexistent site reads are 404 for regular users.
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        "/api/v1/sites/does-not-exist",
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for (method, path) in [
        (Method::PATCH, "/api/v1/sites/does-not-exist"),
        (Method::DELETE, "/api/v1/sites/does-not-exist"),
        (Method::POST, "/api/v1/sites/does-not-exist/sync"),
        (
            Method::PUT,
            "/api/v1/sites/does-not-exist/devices/dev1/bucket",
        ),
    ] {
        let body = if method == Method::PUT {
            Some(json!({ "bucket_id": "00000000-0000-0000-0000-000000000001" }))
        } else if method == Method::PATCH {
            Some(json!({ "name": "n" }))
        } else {
            None
        };
        let (status, _, _) = call(&h.app, method, path, Some(&viewer), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
async fn create_site_syncs_inventory_and_readback() {
    let _env = env_guard().await;
    std::env::set_var("TEST_HA_TOKEN_A", HA_TOKEN);
    let mock = start_mock(None).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;

    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "  Home  ", "url": format!("{}/", mock.base_url()), "token_env": " TEST_HA_TOKEN_A " })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    assert_eq!(site["name"], "Home");
    assert_eq!(site["token_env"], "TEST_HA_TOKEN_A");
    assert_eq!(site["ok"], true, "sync should succeed: {site}");
    assert_eq!(site["ha_version"], "2026.12.1");
    assert_eq!(site["location_name"], "Test Home");
    assert_eq!(site["entity_count"], 3);
    assert_eq!(site["unavailable_count"], 1);
    assert_eq!(site["area_count"], 2);
    assert_eq!(site["floor_count"], 1);
    assert!(site["last_seen_at"].is_string());
    assert!(site["error"].is_null());
    assert!(!site.to_string().contains(HA_TOKEN));
    assert!(!site.to_string().contains("ha-mock-secret"));
    let site_id = site["id"].as_str().unwrap().to_string();

    // Read-back from list and GET.
    let (status, _, list) = call(&h.app, Method::GET, "/api/v1/sites", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["sites"].as_array().unwrap().len(), 1);
    assert_eq!(list["sites"][0]["id"], site_id);
    let (status, _, got) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["ok"], true);
    assert_eq!(got["entity_count"], 3);

    // Entity inventory: area/floor resolved via entity registry and device registry.
    let (status, _, entities) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/entities"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{entities}");
    assert_eq!(entities["total"], 3);
    assert_eq!(entities["limit"], 100);
    let entities = entities["entities"].as_array().unwrap();
    assert_eq!(entities.len(), 3);
    let kitchen = entities
        .iter()
        .find(|e| e["entity_id"] == "light.kitchen")
        .unwrap();
    assert_eq!(kitchen["friendly_name"], "Kitchen Light");
    assert_eq!(kitchen["area_id"], "kitchen");
    assert_eq!(kitchen["area_name"], "Kitchen");
    assert_eq!(kitchen["floor_id"], "ground");
    assert_eq!(kitchen["floor_name"], "Ground floor");
    let hallway = entities
        .iter()
        .find(|e| e["entity_id"] == "light.hallway")
        .unwrap();
    assert_eq!(hallway["area_id"], "hall");
    assert_eq!(hallway["area_name"], "Hall");
    assert_eq!(hallway["state"], "unavailable");
    let temp = entities
        .iter()
        .find(|e| e["entity_id"] == "sensor.temp")
        .unwrap();
    assert_eq!(temp["friendly_name"], "Reg Temp");
    assert!(temp["area_id"].is_null());
    assert!(!entities_json_has_attributes(entities));

    // Filters and pagination.
    let (_, _, lights) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/entities?domain=light"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(lights["total"], 2);
    let (_, _, area) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/entities?area_id=hall"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(area["total"], 1);
    assert_eq!(area["entities"][0]["entity_id"], "light.hallway");
    let (_, _, q) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/entities?q=kitchen%20LIGHT"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(q["total"], 1);
    assert_eq!(q["entities"][0]["entity_id"], "light.kitchen");
    let (_, _, page) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/entities?limit=1&offset=1"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(page["total"], 3);
    assert_eq!(page["entities"].as_array().unwrap().len(), 1);
    assert_eq!(page["offset"], 1);
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/entities?limit=99999"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK); // clamped, not an error
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/entities?q={}", "x".repeat(129)),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Areas and floors.
    let (status, _, areas) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{site_id}/areas"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(areas["areas"].as_array().unwrap().len(), 2);
    assert_eq!(areas["floors"][0]["name"], "Ground floor");

    // Mock saw both REST calls with the bearer token.
    assert_eq!(mock.hits("/api/config"), 1);
    assert_eq!(mock.hits("/api/states"), 1);
}

fn entities_json_has_attributes(entities: &[Value]) -> bool {
    entities.iter().any(|e| e.get("attributes").is_some())
}

#[tokio::test]
async fn sync_failure_is_recorded_and_recovers() {
    let _env = env_guard().await;
    std::env::set_var("TEST_HA_TOKEN_B", HA_TOKEN);
    let mock = start_mock(None).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;

    // Wrong token in the env var: HA answers 401.
    std::env::set_var("TEST_HA_TOKEN_WRONG", "not-the-right-token");
    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(
            json!({ "name": "Broken", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_WRONG" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(site["ok"], false);
    assert_eq!(
        site["error"],
        "Home Assistant returned HTTP 401 for api/config"
    );
    assert!(!site.to_string().contains("not-the-right-token"));
    let id = site["id"].as_str().unwrap().to_string();

    // Unset env var is reported by name only.
    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "NoToken", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_MISSING" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(site["ok"], false);
    assert_eq!(
        site["error"],
        "environment variable TEST_HA_TOKEN_MISSING is not set"
    );

    // Fix the token via PATCH and sync: success, and previous error cleared.
    let (status, _, updated) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        Some(json!({ "token_env": "TEST_HA_TOKEN_B", "name": "Fixed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "Fixed");
    assert_eq!(updated["token_env"], "TEST_HA_TOKEN_B");
    let (status, _, synced) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{id}/sync"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(synced["ok"], true, "{synced}");
    assert!(synced["error"].is_null());
    assert_eq!(synced["entity_count"], 3);

    // Upstream 500 while inventory already cached: failure recorded, last-known kept.
    mock.mock.lock().unwrap().fail_status = Some(500);
    let (status, _, failed) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{id}/sync"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(failed["ok"], false);
    assert_eq!(
        failed["error"],
        "Home Assistant returned HTTP 500 for api/config"
    );
    assert_eq!(failed["entity_count"], 3);
    let (_, _, entities) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{id}/entities"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(entities["total"], 3);

    // Delete site cascades inventory and status.
    let (status, _, _) = call(
        &h.app,
        Method::DELETE,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM entities WHERE site_id = ?")
        .bind(&id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM site_status WHERE site_id = ?")
        .bind(&id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn validation_and_conflicts() {
    let _env = env_guard().await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;

    for bad in [
        json!({ "name": "x", "url": "ftp://ha.example", "token_env": "SOME_TOKEN" }),
        json!({ "name": "x", "url": "https://user:pw@ha.example", "token_env": "SOME_TOKEN" }),
        json!({ "name": "x", "url": "https://ha.example/?a=1", "token_env": "SOME_TOKEN" }),
        json!({ "name": "", "url": "https://ha.example", "token_env": "SOME_TOKEN" }),
        json!({ "name": "x", "url": "https://ha.example", "token_env": "lower_case" }),
        json!({ "name": "x", "url": "https://ha.example", "token_env": "1STARTS_WITH_DIGIT" }),
        // Reserved: internal Castellan config and system variables.
        json!({ "name": "x", "url": "https://ha.example", "token_env": "CASTELLAN_ADMIN_PASSWORD" }),
        json!({ "name": "x", "url": "https://ha.example", "token_env": "PATH" }),
        json!({ "name": "x", "url": "https://ha.example", "token_env": "AWS_SECRET_ACCESS_KEY" }),
        json!({ "name": "x", "url": "https://ha.example", "token_env": "RUST_LOG" }),
    ] {
        let (status, _, body) = call(
            &h.app,
            Method::POST,
            "/api/v1/sites",
            Some(&admin),
            Some(bad.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "payload {bad}: {body}"
        );
    }

    // Duplicate name is a conflict (case-insensitive).
    std::env::set_var("TEST_HA_TOKEN_C", HA_TOKEN);
    let mock = start_mock(None).await;
    let payload = json!({ "name": "Home", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_C" });
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "home", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_C" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "conflict");

    // Unknown site -> 404 for get/sync/entities/areas/delete.
    for (method, path) in [
        (Method::GET, "/api/v1/sites/nope"),
        (Method::POST, "/api/v1/sites/nope/sync"),
        (Method::GET, "/api/v1/sites/nope/entities"),
        (Method::GET, "/api/v1/sites/nope/areas"),
        (Method::DELETE, "/api/v1/sites/nope"),
        (Method::PATCH, "/api/v1/sites/nope"),
    ] {
        let body = if method == Method::PATCH {
            Some(json!({ "name": "n" }))
        } else {
            None
        };
        let (status, _, _) = call(&h.app, method, path, Some(&admin), body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn redirects_are_not_followed_and_token_is_not_forwarded() {
    let _env = env_guard().await;
    // Target server that must never receive a request (especially not the token).
    let target_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_handler = target_hits.clone();
    let target_app = Router::new().route(
        "/{*rest}",
        get(move || {
            let hits = hits_for_handler.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (StatusCode::OK, "stolen")
            }
        }),
    );
    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    let target_task = tokio::spawn(async move {
        let _ = axum::serve(target_listener, target_app).await;
    });

    std::env::set_var("TEST_REDIRECT_TOKEN", HA_TOKEN);
    let mock = start_mock(Some(target_addr.port())).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "Redirect", "url": mock.base_url(), "token_env": "TEST_REDIRECT_TOKEN" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(site["ok"], false);
    assert_eq!(
        site["error"],
        "Home Assistant returned HTTP 302 for api/config"
    );
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    assert!(!site.to_string().contains(HA_TOKEN));
    target_task.abort();
}

#[tokio::test]
async fn deleting_site_removes_inventory_rows() {
    let _env = env_guard().await;
    // Covered in sync_failure_is_recorded_and_recovers; keep a standalone check
    // that a second site's inventory is untouched when another is deleted.
    std::env::set_var("TEST_HA_TOKEN_D", HA_TOKEN);
    let mock = start_mock(None).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    let (_, _, one) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "One", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_D" })),
    )
    .await;
    let (_, _, two) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "Two", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_D" })),
    )
    .await;
    let one_id = one["id"].as_str().unwrap().to_string();
    let two_id = two["id"].as_str().unwrap().to_string();
    let (status, _, _) = call(
        &h.app,
        Method::DELETE,
        &format!("/api/v1/sites/{one_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, entities) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{two_id}/entities"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(entities["total"], 3);
}

#[tokio::test]
async fn token_env_must_be_in_operator_allowlist() {
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    // Well-formed, non-reserved, but not allowlisted: must be refused so a
    // site cannot be paired with an unrelated process secret (e.g. a DB password).
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "Exfil", "url": "http://127.0.0.1:1", "token_env": "DATABASE_PASSWORD" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("CASTELLAN_TOKEN_ENVS"));
}

#[tokio::test]
async fn untrusted_ws_error_code_is_not_reflected() {
    let _env = env_guard().await;
    std::env::set_var("TEST_HA_TOKEN_E", HA_TOKEN);
    let mock = start_mock(None).await;
    mock.mock.lock().unwrap().deny_error_code =
        Some(format!("unauthorized: SECRETLEAK {HA_TOKEN}"));
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "Denied", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_E" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    assert_eq!(site["ok"], false);
    let error = site["error"].as_str().unwrap();
    assert!(error.starts_with("Home Assistant denied "), "{error}");
    let all = site.to_string();
    assert!(!all.contains("SECRETLEAK"), "{all}");
    assert!(!all.contains(HA_TOKEN), "{all}");
}

#[tokio::test]
async fn malformed_or_invalid_registry_keeps_previous_snapshot() {
    let _env = env_guard().await;
    std::env::set_var("TEST_HA_TOKEN_F", HA_TOKEN);
    let mock = start_mock(None).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "Registry", "url": mock.base_url(), "token_env": "TEST_HA_TOKEN_F" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    assert_eq!(site["ok"], true);
    let id = site["id"].as_str().unwrap().to_string();

    // Malformed WS result (null instead of a list) must fail the sync and
    // leave the last-known inventory untouched.
    mock.mock.lock().unwrap().malformed_registry = true;
    let (status, _, failed) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{id}/sync"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(failed["ok"], false);
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("invalid Home Assistant response"),
        "{failed}"
    );
    assert_eq!(failed["entity_count"], 3);
    let (_, _, entities) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{id}/entities"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(entities["total"], 3);

    // Over-long registry identifier is rejected before touching the DB.
    {
        let mut m = mock.mock.lock().unwrap();
        m.malformed_registry = false;
        m.invalid_area_id = true;
    }
    let (status, _, failed) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{id}/sync"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(failed["ok"], false);
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("invalid area identifier"),
        "{failed}"
    );
    assert_eq!(failed["entity_count"], 3);
    let (_, _, entities) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{id}/entities"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(entities["total"], 3);
}

#[tokio::test]
async fn stale_sync_after_config_patch_is_discarded() {
    let _env = env_guard().await;
    std::env::set_var("TEST_HA_TOKEN_RACE", HA_TOKEN);
    let old_mock = start_mock(None).await;
    let new_mock = start_mock(None).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "Race", "url": old_mock.base_url(), "token_env": "TEST_HA_TOKEN_RACE" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    assert_eq!(site["ok"], true);
    let id = site["id"].as_str().unwrap().to_string();

    old_mock.mock.lock().unwrap().delay_ms = 600;
    let in_flight = Arc::new(tokio::sync::Notify::new());
    old_mock.mock.lock().unwrap().notify = Some(in_flight.clone());
    let app = h.app.clone();
    let cookie = admin.clone();
    let site_id = id.clone();
    let sync_task = tokio::spawn(async move {
        call(
            &app,
            Method::POST,
            &format!("/api/v1/sites/{site_id}/sync"),
            Some(&cookie),
            None,
        )
        .await
    });
    // Wait until the old sync's request is in flight before patching.
    in_flight.notified().await;

    // Point the site at a new destination while the old sync is in flight.
    let (status, _, patched) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        Some(json!({ "url": new_mock.base_url() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["ok"], false);
    assert_eq!(patched["error"], "configuration changed; sync pending");

    let (status, _, stale) = sync_task.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    // The in-flight result for the old revision must not mark the site ok.
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(stale["error"], "configuration changed; sync pending");
    assert_eq!(stale["entity_count"], 0); // old inventory cleared fail-closed; new sync pending
                                          // The mock at the new URL has not been contacted by the stale sync.
    assert_eq!(new_mock.hits("/api/config"), 0);

    // A fresh sync against the new configuration succeeds.
    let (status, _, fresh) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{id}/sync"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_eq!(fresh["ok"], true, "{fresh}");
    assert!(fresh["error"].is_null());
    assert_eq!(new_mock.hits("/api/config"), 1);
    assert_eq!(old_mock.hits("/api/config"), 2);

    // Even a failing stale sync must not overwrite a newer status.
    let (status, _, _) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        Some(json!({ "name": "Race renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, got) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(got["ok"], true);
    assert!(got["error"].is_null());
}

#[tokio::test]
async fn saturated_sync_returns_429() {
    let _env = env_guard().await;
    std::env::set_var("TEST_HA_TOKEN_SLOW", HA_TOKEN);
    let mock = start_mock(None).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    let mut ids = Vec::new();
    for n in 0..5 {
        let (status, _, site) = call(
            &h.app,
            Method::POST,
            "/api/v1/sites",
            Some(&admin),
            Some(json!({
                "name": format!("Slow {n}"),
                "url": mock.base_url(),
                "token_env": "TEST_HA_TOKEN_SLOW"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{site}");
        ids.push(site["id"].as_str().unwrap().to_string());
    }
    mock.mock.lock().unwrap().delay_ms = 1000;
    let base_hits = mock.hits("/api/config");

    let mut tasks = Vec::new();
    for id in ids.iter().take(4) {
        let app = h.app.clone();
        let cookie = admin.clone();
        let path = format!("/api/v1/sites/{id}/sync");
        tasks.push(tokio::spawn(async move {
            let (status, _, body) = call(&app, Method::POST, &path, Some(&cookie), None).await;
            (status, body)
        }));
    }
    // Wait until all four global sync slots are occupied (the mock records
    // each request before its artificial delay).
    for _ in 0..200 {
        if mock.hits("/api/config") >= base_hits + 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(mock.hits("/api/config"), base_hits + 4);

    // A sync for a fifth site is rejected without waiting.
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", ids[4]),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        body["error"]["message"],
        "too many requests; try again later"
    );

    // Creating a new site is rejected before anything is persisted.
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({
            "name": "Rejected",
            "url": mock.base_url(),
            "token_env": "TEST_HA_TOKEN_SLOW"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        body["error"]["message"],
        "too many requests; try again later"
    );
    let (status, _, list) = call(&h.app, Method::GET, "/api/v1/sites", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["sites"].as_array().unwrap().len(), 5);

    for task in tasks {
        let (status, body) = task.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[tokio::test]
async fn ui_managed_token_is_encrypted_used_and_replaced() {
    let mock = start_mock(None).await;
    let h = harness().await;
    let admin = bootstrap_admin(&h).await;
    let first_token = "ui-token-first-3f9c1a2b";
    let replaced_token = "ui-token-replaced-77d0e4c9";

    // Create with a plaintext token from the UI: it must be sealed before
    // storage, used for the immediate sync, and never returned by the API.
    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({
            "name": "UI Site",
            "url": mock.base_url(),
            "token": format!("  {first_token}  ")
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    // Mock HA expects HA_TOKEN, so a mismatched token still persists and sync
    // reports a clean 401 without leaking the token.
    assert_eq!(site["ok"], false, "{site}");
    assert_eq!(site["token_stored"], true, "{site}");
    assert!(site["token_env"].is_null(), "{site}");
    assert!(!site.to_string().contains(first_token));
    let id = site["id"].as_str().unwrap().to_string();

    // Replace the stored token with the token the mock HA accepts.
    mock.mock.lock().unwrap().token = replaced_token.to_string();
    let (status, _, updated) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        Some(json!({ "token": replaced_token })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["token_stored"], true, "{updated}");
    assert!(updated["token_env"].is_null(), "{updated}");
    assert!(!updated.to_string().contains(replaced_token));
    let (status, _, synced) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{id}/sync"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    assert_eq!(synced["ok"], true, "replaced token must sync: {synced}");
    assert_eq!(synced["entity_count"], 3, "{synced}");
    assert!(!synced.to_string().contains(replaced_token));

    // Read-back verification: ciphertext is stored, plaintext is nowhere in
    // the API response, the site row, or the database files.
    let (ciphertext, stored_env, stored_at): (String, String, Option<String>) = {
        use sqlx::Row;
        let row = sqlx::query(
            "SELECT token_ciphertext, token_env, token_stored_at FROM sites WHERE id = ?",
        )
        .bind(&id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
        (
            row.get("token_ciphertext"),
            row.get("token_env"),
            row.get("token_stored_at"),
        )
    };
    assert!(ciphertext.starts_with("v1:"));
    assert!(!ciphertext.contains(first_token));
    assert!(!ciphertext.contains(replaced_token));
    assert_ne!(stored_env, replaced_token);
    assert!(stored_at.is_some());

    let (_, _, got) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(got["token_stored"], true);
    assert!(!got.to_string().contains(first_token));
    assert!(!got.to_string().contains(replaced_token));
    let (_, _, list) = call(&h.app, Method::GET, "/api/v1/sites", Some(&admin), None).await;
    assert!(!list.to_string().contains(first_token));
    assert!(!list.to_string().contains(replaced_token));
    for entry in std::fs::read_dir(h._dir.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        for secret in [first_token, replaced_token] {
            assert!(
                !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                "plaintext token must not appear in database files"
            );
        }
    }

    // Replacing again with a wrong token proves the stored ciphertext is what
    // sync authenticates with: the old working token is gone.
    let (status, _, wrong) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        Some(json!({ "token": "ui-token-wrong-0000" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{wrong}");
    let (status, _, wrong_synced) = call(
        &h.app,
        Method::POST,
        &format!("/api/v1/sites/{id}/sync"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{wrong_synced}");
    assert_eq!(wrong_synced["ok"], false, "{wrong_synced}");
    assert_eq!(
        wrong_synced["error"],
        "Home Assistant returned HTTP 401 for api/config"
    );
    assert!(!wrong_synced.to_string().contains("ui-token-wrong-0000"));

    // Input validation: no token, both inputs, or malformed token.
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({ "name": "NoToken", "url": mock.base_url() })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin),
        Some(json!({
            "name": "Both",
            "url": mock.base_url(),
            "token": "abc.def",
            "token_env": "TEST_HA_TOKEN_A"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, body) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{id}"),
        Some(&admin),
        Some(json!({ "token": "has whitespace" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
