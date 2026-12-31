//! End-to-end tests for device visibility, dashboards, API tokens and MCP.
//! Source-available, All Rights Reserved (see LICENSE).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{self, HeaderMap};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use castellan_core::{auth, config::Config, db, routes, state::AppState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::{Connection, SqliteConnection, SqlitePool};
use tempfile::TempDir;
use tower::ServiceExt;

const ADMIN_USER: &str = "owner";
const ADMIN_PASSWORD: &str = "correct horse battery staple";
const USER_PASSWORD: &str = "another long password 42";
const HA_TOKEN: &str = "test-ha-token-77a1";
const ENV_NAME: &str = "TEST_FEATURE_HA_TOKEN";

// --- mock Home Assistant ---------------------------------------------------

struct MockHa {
    token: String,
    invalid_device: bool,
    /// 0 = all three devices, 1 = dev2 removed, 2 = empty registry.
    device_mode: u8,
    light_on: bool,
    service_calls: Vec<Value>,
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
                if value.get("access_token").and_then(Value::as_str) == Some(token.as_str()) {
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
                let (invalid_device, device_mode) = {
                    let m = mock.lock().unwrap();
                    (m.invalid_device, m.device_mode)
                };
                let result = match cmd {
                    "config/entity_registry/list" => json!([
                        { "entity_id": "light.hallway", "device_id": "dev1" },
                        { "entity_id": "sensor.temp", "device_id": "dev2" },
                        { "entity_id": "camera.garage", "device_id": "dev3" },
                        { "entity_id": "sensor.orphan" }
                    ]),
                    "config/device_registry/list" if invalid_device => json!([
                        { "id": "", "name": "Broken" }
                    ]),
                    "config/device_registry/list" => match device_mode {
                        1 => json!([
                            { "id": "dev1", "name": "Hall Lamp", "name_by_user": "Hall Lamp Custom",
                              "manufacturer": "Acme", "model": "L1", "area_id": "hall" },
                            { "id": "dev3", "name": "Garage Cam" }
                        ]),
                        2 => json!([]),
                        _ => json!([
                            { "id": "dev1", "name": "Hall Lamp", "name_by_user": "Hall Lamp Custom",
                              "manufacturer": "Acme", "model": "L1", "area_id": "hall" },
                            { "id": "dev2", "name": "Kitchen Sensor",
                              "manufacturer": "Beta", "model": "S2", "area_id": "kitchen" },
                            { "id": "dev3", "name": "Garage Cam" }
                        ]),
                    },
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

async fn authorized(headers: &HeaderMap, mock: &Arc<Mutex<MockHa>>) -> bool {
    let expected = format!("Bearer {}", mock.lock().unwrap().token);
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&expected)
}

async fn state_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    AxumPath(entity_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response<Body> {
    if !authorized(&headers, &mock).await {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .unwrap();
    }
    let light_on = mock.lock().unwrap().light_on;
    let body = match entity_id.as_str() {
        "light.hallway" => json!({
            "entity_id": "light.hallway",
            "state": if light_on { "on" } else { "off" },
            "attributes": { "friendly_name": "Hallway Light", "brightness": 180 },
            "last_updated": "2026-12-22T10:00:00+00:00"
        }),
        "sensor.temp" => json!({
            "entity_id": "sensor.temp",
            "state": "21.5",
            "attributes": { "friendly_name": "Hall Temp", "unit_of_measurement": "C" },
            "last_updated": "2026-12-22T10:00:01+00:00"
        }),
        "camera.garage" => json!({
            "entity_id": "camera.garage",
            "state": "idle",
            "attributes": { "friendly_name": "Garage Cam" }
        }),
        _ => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap();
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn service_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    AxumPath((domain, service)): AxumPath<(String, String)>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response<Body> {
    if !authorized(&headers, &mock).await {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .unwrap();
    }
    {
        let mut m = mock.lock().unwrap();
        m.service_calls.push(json!({
            "domain": domain,
            "service": service,
            "body": body,
        }));
        if domain == "light" && body["entity_id"] == "light.hallway" {
            if service == "toggle" {
                m.light_on = !m.light_on;
            } else if service == "turn_on" {
                m.light_on = true;
            } else if service == "turn_off" {
                m.light_on = false;
            }
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("[]"))
        .unwrap()
}

async fn config_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    headers: HeaderMap,
) -> Response<Body> {
    let expected = format!("Bearer {}", mock.lock().unwrap().token);
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        != Some(&expected)
    {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .unwrap();
    }
    let body = json!({ "version": "2026.12.2", "location_name": "Feature Home" });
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
    let (expected, light_on) = {
        let m = mock.lock().unwrap();
        (format!("Bearer {}", m.token), m.light_on)
    };
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        != Some(&expected)
    {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .unwrap();
    }
    let body = json!([
        { "entity_id": "light.hallway", "state": if light_on { "on" } else { "off" },
          "attributes": { "friendly_name": "Hallway Light", "brightness": 180 }, "last_updated": "2026-12-22T10:00:00+00:00" },
        { "entity_id": "sensor.temp", "state": "21.5",
          "attributes": { "friendly_name": "Hall Temp", "unit_of_measurement": "C" }, "last_updated": "2026-12-22T10:00:01+00:00" },
        { "entity_id": "camera.garage", "state": "idle",
          "attributes": { "friendly_name": "Garage Cam" }, "last_updated": "2026-12-22T10:00:02+00:00" },
        { "entity_id": "sensor.orphan", "state": "1",
          "attributes": { "friendly_name": "Orphan Sensor" }, "last_updated": "2026-12-22T10:00:03+00:00" }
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
}

async fn start_mock() -> MockServer {
    let mock = Arc::new(Mutex::new(MockHa {
        token: HA_TOKEN.to_string(),
        invalid_device: false,
        device_mode: 0,
        light_on: true,
        service_calls: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/config", get(config_handler))
        .route("/api/states", get(states_handler))
        .route("/api/states/{entity_id}", get(state_handler))
        .route("/api/services/{domain}/{service}", post(service_handler))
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

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn harness() -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::for_tests(dir.path().join("castellan-features.db"));
    config.allowed_token_envs = vec![ENV_NAME.to_string()];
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

async fn call_bearer(
    app: &Router,
    token: Option<&str>,
    payload: &str,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder
        .body(Body::from(payload.to_string()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

async fn call_raw_cookie(
    app: &Router,
    path: &str,
    cookie: &str,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(header::COOKIE, format!("__Host-castellan_session={cookie}"))
        .body(Body::empty())
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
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

async fn create_user(h: &Harness, admin: &str, username: &str) -> (String, String) {
    let (status, _, created) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(admin),
        Some(json!({ "username": username, "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "username": username, "password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    (id, session_token(&headers))
}

async fn create_group(h: &Harness, admin: &str, name: &str) -> String {
    let (status, _, group) = call(
        &h.app,
        Method::POST,
        "/api/v1/groups",
        Some(admin),
        Some(json!({ "name": name, "description": "feature group" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{group}");
    group["id"].as_str().unwrap().to_string()
}

async fn add_member(h: &Harness, admin: &str, group_id: &str, user_id: &str) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/groups/{group_id}/members/{user_id}"),
        Some(admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

async fn create_bucket(h: &Harness, admin: &str, name: &str, parent: Option<&str>) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/buckets",
        Some(admin),
        Some(json!({ "name": name, "parent_id": parent })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn set_bucket_role(
    h: &Harness,
    admin: &str,
    bucket_id: &str,
    user_id: &str,
    role: &str,
) -> (StatusCode, Value) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/buckets/{bucket_id}/users/{user_id}"),
        Some(admin),
        Some(json!({ "role": role })),
    )
    .await;
    (status, body)
}

async fn set_bucket_group_role(
    h: &Harness,
    admin: &str,
    bucket_id: &str,
    group_id: &str,
    role: &str,
) -> (StatusCode, Value) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/buckets/{bucket_id}/groups/{group_id}"),
        Some(admin),
        Some(json!({ "role": role })),
    )
    .await;
    (status, body)
}

async fn set_device_bucket(
    h: &Harness,
    admin: &str,
    site_id: &str,
    device_id: &str,
    bucket_id: &str,
) -> (StatusCode, Value) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/sites/{site_id}/devices/{device_id}/bucket"),
        Some(admin),
        Some(json!({ "bucket_id": bucket_id })),
    )
    .await;
    (status, body)
}

struct World {
    h: Harness,
    mock: MockServer,
    site1: String,
    site2: String,
    admin_cookie: String,
    admin_id: String,
    group_a: String,
    group_b: String,
    bucket_a: String,
    bucket_b: String,
    alice_id: String,
    alice_cookie: String,
    bob_id: String,
    bob_cookie: String,
    eve_id: String,
    eve_cookie: String,
}

async fn setup_world() -> World {
    let mock = start_mock().await;
    let h = harness().await;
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
    let admin_cookie = session_token(&headers);
    let (_, _, me) = call(
        &h.app,
        Method::GET,
        "/api/v1/auth/me",
        Some(&admin_cookie),
        None,
    )
    .await;
    let admin_id = me["id"].as_str().unwrap().to_string();

    let group_a = create_group(&h, &admin_cookie, "Group A").await;
    let group_b = create_group(&h, &admin_cookie, "Group B").await;
    let (alice_id, alice_cookie) = create_user(&h, &admin_cookie, "alice").await;
    let (bob_id, bob_cookie) = create_user(&h, &admin_cookie, "bob").await;
    let (eve_id, eve_cookie) = create_user(&h, &admin_cookie, "eve").await;
    add_member(&h, &admin_cookie, &group_a, &alice_id).await;
    add_member(&h, &admin_cookie, &group_b, &bob_id).await;
    let bucket_a = create_bucket(&h, &admin_cookie, "Group A", None).await;
    let bucket_b = create_bucket(&h, &admin_cookie, "Group B", None).await;
    let (status, body) = set_bucket_role(&h, &admin_cookie, &bucket_a, &alice_id, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = set_bucket_role(&h, &admin_cookie, &bucket_b, &bob_id, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut site_ids = Vec::new();
    for name in ["Home", "House"] {
        let (status, _, site) = call(
            &h.app,
            Method::POST,
            "/api/v1/sites",
            Some(&admin_cookie),
            Some(json!({
                "name": name,
                "url": mock.base_url(),
                "token_env": ENV_NAME
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{site}");
        assert_eq!(site["ok"], true, "{site}");
        assert_eq!(site["entity_count"], 4);
        site_ids.push(site["id"].as_str().unwrap().to_string());
    }
    let site1 = site_ids[0].clone();
    let site2 = site_ids[1].clone();

    let (status, body) = set_device_bucket(&h, &admin_cookie, &site1, "dev1", &bucket_a).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bucket_id"], bucket_a.as_str());
    let (status, body) = set_device_bucket(&h, &admin_cookie, &site1, "dev2", &bucket_b).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    World {
        h,
        mock,
        site1,
        site2,
        admin_cookie,
        admin_id,
        group_a,
        group_b,
        bucket_a,
        bucket_b,
        alice_id,
        alice_cookie,
        bob_id,
        bob_cookie,
        eve_id,
        eve_cookie,
    }
}

// --- device inventory + visibility ----------------------------------------

#[tokio::test]
async fn device_sync_and_visibility_matrix() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Admin sees all devices with area/floor names resolved.
    let (status, _, devices) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{devices}");
    let list = devices["devices"].as_array().unwrap();
    assert_eq!(list.len(), 3, "{devices}");
    let dev1 = list.iter().find(|d| d["device_id"] == "dev1").unwrap();
    assert_eq!(dev1["name"], "Hall Lamp Custom");
    assert_eq!(dev1["manufacturer"], "Acme");
    assert_eq!(dev1["model"], "L1");
    assert_eq!(dev1["area_id"], "hall");
    assert_eq!(dev1["area_name"], "Hall");
    assert_eq!(dev1["floor_id"], "ground");
    assert_eq!(dev1["floor_name"], "Ground floor");
    let dev2 = list.iter().find(|d| d["device_id"] == "dev2").unwrap();
    assert_eq!(dev2["name"], "Kitchen Sensor");
    let dev3 = list.iter().find(|d| d["device_id"] == "dev3").unwrap();
    assert!(dev3["area_id"].is_null());
    assert!(dev3["area_name"].is_null());

    // Device search and filters work for admins, including entity names.
    let (status, _, filtered) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?q=hallway", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["total"], 1, "{filtered}");
    assert_eq!(filtered["devices"][0]["device_id"], "dev1", "{filtered}");
    let (_, _, by_floor) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?floor_id=ground", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(by_floor["total"], 2, "{by_floor}");
    let (_, _, by_area) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?area_id=kitchen", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(by_area["total"], 1, "{by_area}");
    assert_eq!(by_area["devices"][0]["device_id"], "dev2", "{by_area}");
    let (_, _, by_bucket) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?bucket_id={}", w.site1, w.bucket_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(by_bucket["total"], 1, "{by_bucket}");
    assert_eq!(by_bucket["devices"][0]["device_id"], "dev1", "{by_bucket}");
    let (_, _, combined) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?q=acme&area_id=hall", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(combined["total"], 1, "{combined}");
    let (_, _, no_match) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?q=garage&area_id=hall", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(no_match["total"], 0, "{no_match}");
    let long_q = "x".repeat(129);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?q={long_q}", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Admin sees all entities including the one with NULL device_id.
    let (_, _, entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(entities["total"], 4, "{entities}");
    let ent = entities["entities"].as_array().unwrap();
    let hall = ent
        .iter()
        .find(|e| e["entity_id"] == "light.hallway")
        .unwrap();
    assert_eq!(hall["device_id"], "dev1");
    let temp = ent
        .iter()
        .find(|e| e["entity_id"] == "sensor.temp")
        .unwrap();
    assert_eq!(temp["device_id"], "dev2");
    let orphan = ent
        .iter()
        .find(|e| e["entity_id"] == "sensor.orphan")
        .unwrap();
    assert!(orphan["device_id"].is_null());
    let (_, _, areas) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/areas", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(areas["areas"].as_array().unwrap().len(), 2);
    assert_eq!(areas["floors"].as_array().unwrap().len(), 1);

    // Admin sees both sites.
    let (_, _, sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(sites["sites"].as_array().unwrap().len(), 2);

    // Alice (group A, granted dev1 on site1 only).
    let (_, _, alice_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    let visible = alice_sites["sites"].as_array().unwrap();
    assert_eq!(visible.len(), 1, "{visible:?}");
    assert_eq!(visible[0]["id"], w.site1.as_str());
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}", w.site2),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, alice_devices) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let alice_devices = alice_devices["devices"].as_array().unwrap();
    assert_eq!(alice_devices.len(), 1);
    assert_eq!(alice_devices[0]["device_id"], "dev1");
    // Filters stay inside the caller's visible scope and never surface hidden
    // devices, even when the search text or bucket matches one.
    for query in [
        "q=beta".to_string(),
        format!("bucket_id={}", w.bucket_b),
        "area_id=kitchen".to_string(),
    ] {
        let (status, _, hidden) = call(
            &w.h.app,
            Method::GET,
            &format!("/api/v1/sites/{}/devices?{query}", w.site1),
            Some(&w.alice_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{hidden}");
        assert_eq!(hidden["total"], 0, "{query}: {hidden}");
    }
    let (_, _, alice_filtered) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?q=hallway", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_filtered["total"], 1, "{alice_filtered}");
    assert_eq!(
        alice_filtered["devices"][0]["device_id"], "dev1",
        "{alice_filtered}"
    );
    let (status, _, alice_entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alice_entities["total"], 1, "{alice_entities}");
    assert_eq!(alice_entities["entities"][0]["entity_id"], "light.hallway");
    let (status, _, alice_areas) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/areas", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alice_areas["areas"].as_array().unwrap().len(), 1);
    assert_eq!(alice_areas["areas"][0]["area_id"], "hall");
    assert_eq!(alice_areas["floors"].as_array().unwrap().len(), 1);

    // Bob (group B, granted dev2).
    let (_, _, bob_devices) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    let bob_devices = bob_devices["devices"].as_array().unwrap();
    assert_eq!(bob_devices.len(), 1);
    assert_eq!(bob_devices[0]["device_id"], "dev2");
    let (_, _, bob_entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities", w.site1),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(bob_entities["total"], 1);
    assert_eq!(bob_entities["entities"][0]["entity_id"], "sensor.temp");
    let (_, _, bob_areas) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/areas", w.site1),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(bob_areas["areas"].as_array().unwrap().len(), 1);
    assert_eq!(bob_areas["areas"][0]["area_id"], "kitchen");

    // Ungranted user sees nothing and gets 404 for the site and inventory.
    let (status, _, eve_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.eve_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(eve_sites["sites"].as_array().unwrap().len(), 0);
    for path in [
        format!("/api/v1/sites/{}", w.site1),
        format!("/api/v1/sites/{}/devices", w.site1),
        format!("/api/v1/sites/{}/entities", w.site1),
        format!("/api/v1/sites/{}/areas", w.site1),
    ] {
        let (status, _, _) = call(&w.h.app, Method::GET, &path, Some(&w.eve_cookie), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }

    // Entity filters continue to apply on the filtered path.
    let (_, _, filtered) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities?domain=sensor", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(filtered["total"], 2);

    // Malformed device registry entry fails the sync and keeps the old snapshot.
    w.mock.mock.lock().unwrap().invalid_device = true;
    let (status, _, failed) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(failed["ok"], false);
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("invalid device identifier"));
    assert_eq!(failed["entity_count"], 4);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE site_id = ?")
        .bind(&w.site1)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(count, 3);
}

// --- device bucket assignment ---------------------------------------------

#[tokio::test]
async fn device_bucket_assignment_validation_and_non_admin_denied() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Read back the stored bucket assignment.
    let (status, _, body) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev1/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bucket_id"], w.bucket_a.as_str());
    assert_eq!(body["bucket_name"], "Group A");

    // Admin device list includes bucket info; non-admin list does not.
    let (_, _, admin_devices) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    let dev1 = admin_devices["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device_id"] == "dev1")
        .unwrap();
    assert_eq!(dev1["bucket_id"], w.bucket_a.as_str());
    let (_, _, alice_devices) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    let alice_dev = &alice_devices["devices"][0];
    assert!(alice_dev.get("bucket_id").is_none());
    assert!(alice_dev.get("bucket_name").is_none());

    // Unknown bucket is rejected and leaves the stored assignment intact.
    let (status, _) =
        set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev1", "no-such-bucket").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, _, readback) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev1/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(readback["bucket_id"], w.bucket_a.as_str());

    // Unknown device / site -> 404.
    let (status, _) =
        set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "missing-dev", &w.bucket_a).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) =
        set_device_bucket(&w.h, &w.admin_cookie, "missing-site", "dev1", &w.bucket_a).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/missing-dev/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Moving a device to another bucket immediately changes who sees it:
    // dev1 moved to bucket_b where only bob has viewer.
    let (status, body) =
        set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev1", &w.bucket_b).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bucket_id"], w.bucket_b.as_str());
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "alice must lose direct bucket role access"
    );
    let (_, _, bob_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(bob_devs["total"], 2);

    // Assigning the system Unassigned bucket is allowed, and users without a
    // role there still cannot see the device.
    let (status, body) = set_device_bucket(
        &w.h,
        &w.admin_cookie,
        &w.site1,
        "dev1",
        "00000000-0000-0000-0000-000000000001",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bucket_name"], "Unassigned");

    // Site delete cascades devices.
    let (status, _) = set_device_bucket(&w.h, &w.admin_cookie, &w.site2, "dev1", &w.bucket_a).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/sites/{}", w.site2),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let devices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE site_id = ?")
        .bind(&w.site2)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(devices, 0);

    // Non-admins cannot read or mutate device buckets.
    for (method, path, body) in [
        (
            Method::GET,
            format!("/api/v1/sites/{}/devices/dev1/bucket", w.site1),
            None,
        ),
        (
            Method::PUT,
            format!("/api/v1/sites/{}/devices/dev1/bucket", w.site1),
            Some(json!({ "bucket_id": w.bucket_a.clone() })),
        ),
        (Method::GET, "/api/v1/buckets".to_string(), None),
        (
            Method::POST,
            "/api/v1/buckets".to_string(),
            Some(json!({ "name": "Nope" })),
        ),
        (
            Method::PUT,
            format!("/api/v1/buckets/{}/users/{}", w.bucket_a, w.alice_id),
            Some(json!({ "role": "interacter" })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/sites/{}", w.site1),
            Some(json!({ "name": "Renamed" })),
        ),
        (Method::DELETE, format!("/api/v1/sites/{}", w.site1), None),
        (
            Method::POST,
            format!("/api/v1/sites/{}/sync", w.site1),
            None,
        ),
    ] {
        let (status, _, _) =
            call(&w.h.app, method.clone(), &path, Some(&w.alice_cookie), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
}

// --- bucket roles and nesting ---------------------------------------------

#[tokio::test]
async fn bucket_roles_are_explicit_no_inheritance_and_removal_hides() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Bucket roles control device visibility, but a device carrying a camera
    // also needs a camera selection; select Alice for dev3's camera first.
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/sites/{}/cameras/camera.garage", w.site1),
        Some(&w.admin_cookie),
        Some(json!({ "outdoor": false, "selected_user_ids": [w.alice_id] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let parent = create_bucket(&w.h, &w.admin_cookie, "Radlingmayr", None).await;
    let child = create_bucket(&w.h, &w.admin_cookie, "Camera", Some(&parent)).await;
    let (status, body) = set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev3", &child).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bucket_name"], "Camera");

    // A role on the parent does NOT grant access to the child bucket. Alice
    // keeps access to dev1 through her own Group A role, but still cannot see
    // dev3 in Camera.
    let (status, body) =
        set_bucket_role(&w.h, &w.admin_cookie, &parent, &w.alice_id, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["role"], "viewer");
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 1);
    assert_eq!(alice_devs["devices"][0]["device_id"], "dev1");

    // Direct role on the child grants access and interacter is stored/read
    // back through the admin bucket list.
    let (status, body) =
        set_bucket_role(&w.h, &w.admin_cookie, &child, &w.alice_id, "interacter").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["role"], "interacter");
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 2);
    let ids: Vec<&str> = alice_devs["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["device_id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&"dev1") && ids.contains(&"dev3"),
        "{alice_devs}"
    );
    let (_, _, buckets) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    let camera = buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == child.as_str())
        .unwrap();
    assert_eq!(camera["parent_id"], parent.as_str());
    assert_eq!(camera["device_count"], 1);
    assert_eq!(camera["roles"][0]["user_id"], w.alice_id.as_str());
    assert_eq!(camera["roles"][0]["role"], "interacter");

    // Removing the direct child role immediately hides dev3, even though the
    // parent role remains.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/users/{}", child, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 1);
    assert_eq!(alice_devs["devices"][0]["device_id"], "dev1");

    // Removing the parent role does not affect Alice's separate direct role on
    // Group A (dev1), while dev3 stays hidden.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/users/{}", parent, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 1);
    assert_eq!(alice_devs["devices"][0]["device_id"], "dev1");

    // Removing Alice's direct Group A role hides her last visible device/site.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/users/{}", w.bucket_a, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 0);
    // The selected camera entity is still visible without a bucket role, so
    // its site remains listed until the camera selection is also removed.
    let (_, _, alice_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_sites["total"], 1);
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/sites/{}/cameras/camera.garage", w.site1),
        Some(&w.admin_cookie),
        Some(json!({ "outdoor": false, "selected_user_ids": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, alice_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_sites["total"], 0);
}

#[tokio::test]
async fn bucket_tree_validation_system_protection_and_delete_rules() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let unassigned = "00000000-0000-0000-0000-000000000001";

    // Duplicate names are case-insensitive conflicts; missing parents and
    // invalid roles/users are rejected.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        Some(json!({ "name": " group a " })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        Some(json!({ "name": "Orphan", "parent_id": "missing-parent" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) =
        set_bucket_role(&w.h, &w.admin_cookie, &w.bucket_a, &w.alice_id, "admin").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) =
        set_bucket_role(&w.h, &w.admin_cookie, &w.bucket_a, "missing-user", "viewer").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = set_bucket_role(
        &w.h,
        &w.admin_cookie,
        "missing-bucket",
        &w.alice_id,
        "viewer",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/users/{}", w.bucket_a, w.bob_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // System bucket cannot be renamed, reparented or deleted.
    for (method, path, body) in [
        (
            Method::PATCH,
            format!("/api/v1/buckets/{unassigned}"),
            Some(json!({ "name": "Renamed" })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/buckets/{unassigned}"),
            Some(json!({ "parent_id": w.bucket_a })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/buckets/{unassigned}"),
            Some(json!({ "clear_parent": true })),
        ),
        (
            Method::DELETE,
            format!("/api/v1/buckets/{unassigned}"),
            None,
        ),
    ] {
        let (status, _, body) =
            call(&w.h.app, method.clone(), &path, Some(&w.admin_cookie), body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{method} {path} {body}"
        );
    }

    // Cycles/self-parent are rejected, as are deleting buckets with children
    // or assigned devices.
    let first = create_bucket(&w.h, &w.admin_cookie, "First", None).await;
    let second = create_bucket(&w.h, &w.admin_cookie, "Second", Some(&first)).await;
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/buckets/{first}"),
        Some(&w.admin_cookie),
        Some(json!({ "parent_id": second })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/buckets/{first}"),
        Some(&w.admin_cookie),
        Some(json!({ "parent_id": first })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{first}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}", w.bucket_b),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Reparenting and renaming work and read back; deleting leaves works.
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/buckets/{second}"),
        Some(&w.admin_cookie),
        Some(json!({ "name": "Second renamed", "clear_parent": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Second renamed");
    assert!(body["parent_id"].is_null());
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{first}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{second}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Depth is bounded at 8 levels including Unassigned.
    let mut parent = Some(unassigned.to_string());
    for i in 1..=7 {
        let id = create_bucket(
            &w.h,
            &w.admin_cookie,
            &format!("Depth {i}"),
            parent.as_deref(),
        )
        .await;
        parent = Some(id);
    }
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        Some(json!({ "name": "Too deep", "parent_id": parent })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

// --- dashboards ------------------------------------------------------------

#[tokio::test]
async fn dashboards_crud_visibility_and_csp() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let html = "<html><body><script>alert('x')</script><h1>Hi</h1>\
        <!--><meta http-equiv=\"refresh\" content=\"0;url=https://attacker.example/\">\
        <iframe src=\"https://attacker.example/\">fallback</iframe></body></html>";

    // Sharing dashboard HTML with a group discloses arbitrary (potentially
    // privileged) copied data, so it requires an explicit admin ack.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Unacknowledged Share",
            "html": html,
            "group_ids": [w.group_a.clone()]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let saved: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboards WHERE name = ?")
        .bind("Unacknowledged Share")
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(saved, 0);

    // Create with derived unique slug + group grant.
    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "  Home Board  ",
            "html": html,
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");
    let dash_id = dash["id"].as_str().unwrap().to_string();
    assert_eq!(dash["name"], "Home Board");
    let slug = dash["slug"].as_str().unwrap();
    assert!(slug.starts_with("dash-"), "{slug}");
    assert_eq!(slug.len(), 13);
    assert_eq!(dash["revision"], 1);
    assert_eq!(dash["has_html"], true);
    assert_eq!(dash["group_ids"], json!([w.group_a.clone()]));
    assert!(dash.get("html").is_none());
    assert!(!dash.to_string().contains(html));

    // Explicit slug, duplicate conflict, validation.
    let (status, _, dash2) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Board Two",
            "html": "<p>two</p>",
            "slug": "board-two",
            "group_ids": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash2}");
    let dash2_id = dash2["id"].as_str().unwrap().to_string();
    assert_eq!(dash2["slug"], "board-two");
    let (status, _, _) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Dup",
            "html": "<p>x</p>",
            "slug": "board-two"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    for bad in [
        json!({ "name": "", "html": "<p>x</p>" }),
        json!({ "name": "bad\nname", "html": "<p>x</p>" }),
        json!({ "name": "ok", "html": "" }),
        json!({ "name": "ok", "html": "a".repeat(1_000_001) }),
        json!({ "name": "ok", "html": "<p>x</p>", "slug": "Bad Slug" }),
        json!({ "name": "ok", "html": "<p>x</p>", "slug": "UPPER" }),
        json!({ "name": "ok", "html": "<p>site_id</p>", "site_id": "no-such-site" }),
        json!({ "name": "ok", "html": "<p>x</p>", "group_ids": ["no-such-group"], "acknowledge_data_disclosure": true }),
    ] {
        let (status, _, body) = call(
            &w.h.app,
            Method::POST,
            "/api/v1/dashboards",
            Some(&w.admin_cookie),
            Some(bad.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "payload: {body}");
    }

    // Admin list/detail (no html body; group_ids on detail).
    let (status, _, list) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["dashboards"].as_array().unwrap().len(), 2);
    for d in list["dashboards"].as_array().unwrap() {
        assert!(d.get("html").is_none());
    }
    let (status, _, detail) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["group_ids"], json!([w.group_a.clone()]));
    assert!(detail.get("html").is_none());

    // Group A member (alice) sees only the granted dashboard and gets raw HTML
    // with exact sandbox headers; HTML is not rewritten/sanitized.
    let (status, _, alice_list) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/dashboards",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alice_list["dashboards"].as_array().unwrap().len(), 1);
    assert_eq!(alice_list["dashboards"][0]["id"], dash_id.as_str());
    let (status, _, alice_detail) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(alice_detail.get("group_ids").is_none());
    let (status, headers, body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.alice_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    let csp = headers
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.starts_with("sandbox allow-scripts; default-src 'none'; script-src 'nonce-"));
    assert!(csp.contains("frame-ancestors 'self'"));
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        headers.get(header::X_FRAME_OPTIONS).unwrap(),
        "SAMEORIGIN",
        "dashboard HTML must be frameable by the same-origin Castellan PWA"
    );
    assert!(!csp.contains("allow-same-origin"));
    assert!(csp.contains("script-src 'nonce-"));
    assert!(!csp.contains("script-src 'unsafe-inline'"));
    let rendered = String::from_utf8(body).unwrap();
    assert!(
        rendered.contains("<h1>Hi</h1>"),
        "dashboard markup must be retained"
    );
    assert!(!rendered.contains("<script>alert('x')</script>"));
    assert!(!rendered.contains("alert('x')"));
    assert!(!rendered.contains("attacker.example"));
    assert!(!rendered.contains("http-equiv"));
    assert!(!rendered.to_ascii_lowercase().contains("<iframe"));
    assert!(!rendered.contains("fallback"));
    assert!(rendered.contains("window.__CASTELLAN_LIVE__"));
    assert!(rendered.contains("Castellan trusted dashboard runtime"));

    // Bob (group B) and ungrouped eve cannot see either dashboard.
    for cookie in [&w.bob_cookie, &w.eve_cookie] {
        let (_, _, list) = call(
            &w.h.app,
            Method::GET,
            "/api/v1/dashboards",
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(list["dashboards"].as_array().unwrap().len(), 0);
        for id in [&dash_id, &dash2_id] {
            let (status, _, _) = call(
                &w.h.app,
                Method::GET,
                &format!("/api/v1/dashboards/{id}"),
                Some(cookie),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let (status, _, _) =
                call_raw_cookie(&w.h.app, &format!("/api/v1/dashboards/{id}/html"), cookie).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }

    // Non-admins cannot mutate dashboards or grants.
    for (method, path, body) in [
        (
            Method::POST,
            "/api/v1/dashboards".to_string(),
            Some(json!({ "name": "x", "html": "<p>x</p>" })),
        ),
        (
            Method::PATCH,
            format!("/api/v1/dashboards/{dash_id}"),
            Some(json!({ "name": "hacked" })),
        ),
        (
            Method::DELETE,
            format!("/api/v1/dashboards/{dash_id}"),
            None,
        ),
        (
            Method::PUT,
            format!("/api/v1/dashboards/{dash_id}/groups"),
            Some(json!({ "group_ids": [] })),
        ),
    ] {
        let (status, _, _) =
            call(&w.h.app, method.clone(), &path, Some(&w.alice_cookie), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    // Admin PATCH updates content/metadata and bumps revision.
    let (status, _, patched) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 1,
            "name": "Home Board v2",
            "html": "<h1>Updated</h1><style>body{color:red}</style>",
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["revision"], 2);
    assert_eq!(patched["name"], "Home Board v2");
    let (_, _, html_body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.admin_cookie,
    )
    .await;
    let updated_html = String::from_utf8(html_body).unwrap();
    assert!(updated_html.starts_with("<!doctype html>"));
    assert!(updated_html.contains("<h1>Updated</h1>"));
    assert!(updated_html.contains("<style>body{color:red}</style>"));
    assert!(updated_html.contains("window.__CASTELLAN_LIVE__"));

    // Changing HTML of an already-shared dashboard also needs explicit ack.
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "expected_revision": 2, "html": "<p>unacknowledged change</p>" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (_, _, unchanged) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.admin_cookie,
    )
    .await;
    let unchanged = String::from_utf8(unchanged).unwrap();
    assert!(unchanged.starts_with("<!doctype html>"));
    assert!(unchanged.contains("<h1>Updated</h1>"));
    assert!(unchanged.contains("<style>body{color:red}</style>"));

    // Replacing grants with a non-empty set needs explicit ack; old grants
    // remain intact after rejection.
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/dashboards/{dash_id}/groups"),
        Some(&w.admin_cookie),
        Some(json!({ "group_ids": [w.group_b.clone()] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (_, _, unchanged_detail) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(unchanged_detail["group_ids"], json!([w.group_a.clone()]));

    // Replace grants via PUT /groups; read back both API and visibility.
    let (status, _, regrant) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/dashboards/{dash_id}/groups"),
        Some(&w.admin_cookie),
        Some(json!({
            "group_ids": [w.group_b.clone(), w.group_b.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{regrant}");
    assert_eq!(regrant["group_ids"], json!([w.group_b.clone()]));
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.bob_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Clearing grants makes it admin-only again.
    let (status, _, cleared) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/dashboards/{dash_id}/groups"),
        Some(&w.admin_cookie),
        Some(json!({ "group_ids": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["group_ids"], json!([]));
    for cookie in [&w.bob_cookie, &w.alice_cookie, &w.eve_cookie] {
        let (status, _, _) = call(
            &w.h.app,
            Method::GET,
            &format!("/api/v1/dashboards/{dash_id}"),
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (status, _, _) = call(
        &w.h.app,
        Method::PUT,
        "/api/v1/dashboards/missing/groups",
        Some(&w.admin_cookie),
        Some(json!({ "group_ids": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete + read-back; unknown delete is 404.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // dash2 remains admin-only and is still visible to admin.
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash2_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

// --- dashboard optimistic concurrency / diff updates -----------------------

#[tokio::test]
async fn dashboard_update_revision_conflict_and_field_diff() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    let html = "<h1>shared</h1>";
    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Shared Board",
            "html": html,
            "slug": "shared-board",
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");
    let dash_id = dash["id"].as_str().unwrap().to_string();
    assert_eq!(dash["revision"], 1);

    // Rename-only update on a shared dashboard sends no html/group_ids, so it
    // does not require a disclosure acknowledgement.
    let (status, _, renamed) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "expected_revision": 1, "name": "Shared Renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["revision"], 2);
    assert_eq!(renamed["name"], "Shared Renamed");
    assert_eq!(renamed["group_ids"], json!([w.group_a.clone()]));
    let (_, _, raw_html) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.admin_cookie,
    )
    .await;
    let raw_rendered = String::from_utf8(raw_html).unwrap();
    assert!(raw_rendered.starts_with("<!doctype html>"));
    assert!(raw_rendered.contains(html));
    assert!(raw_rendered.contains("window.__CASTELLAN_LIVE__"));

    // Missing expected_revision is rejected without mutating.
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "name": "No Revision" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("expected_revision"));

    // Stale expected_revision returns 409 and leaves stored data unchanged.
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "expected_revision": 1, "name": "Stale Overwrite" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "conflict");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("revision conflict"), "{message}");
    assert!(message.contains("expected revision 1"), "{message}");
    let (_, _, unchanged) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(unchanged["name"], "Shared Renamed");
    assert_eq!(unchanged["revision"], 2);

    // Empty slug is rejected; an existing slug cannot be cleared.
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "expected_revision": 2, "slug": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("slug"));
    let (_, _, unchanged) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(unchanged["slug"], "shared-board");
    assert_eq!(unchanged["revision"], 2);

    // Slug update with the current revision succeeds and bumps revision.
    let (status, _, slugged) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "expected_revision": 2, "slug": "shared-renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{slugged}");
    assert_eq!(slugged["slug"], "shared-renamed");
    assert_eq!(slugged["revision"], 3);

    // Grant changes also bump revision, so a stale metadata edit cannot
    // overwrite state loaded before the grant change.
    let (status, _, grouped) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/dashboards/{dash_id}/groups"),
        Some(&w.admin_cookie),
        Some(json!({
            "group_ids": [w.group_b.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{grouped}");
    assert_eq!(grouped["revision"], 4);
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "expected_revision": 3, "name": "After Grant Change" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Two concurrent edits loaded at revision 4: exactly one succeeds and the
    // other gets 409; the stored name is the winner's, with no silent loss.
    let path = format!("/api/v1/dashboards/{dash_id}");
    let mut handles = Vec::new();
    for name in ["Concurrent A", "Concurrent B"] {
        let app = w.h.app.clone();
        let cookie = w.admin_cookie.clone();
        let path = path.clone();
        handles.push(tokio::spawn(async move {
            call(
                &app,
                Method::PATCH,
                &path,
                Some(&cookie),
                Some(json!({ "expected_revision": 4, "name": name })),
            )
            .await
        }));
    }
    let first = handles.remove(0).await.unwrap();
    let second = handles.remove(0).await.unwrap();
    let mut statuses = [first.0, second.0];
    statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let winner = if first.0 == StatusCode::OK {
        first.2
    } else {
        second.2
    };
    assert_eq!(winner["revision"], 5);
    let (_, _, final_detail) =
        call(&w.h.app, Method::GET, &path, Some(&w.admin_cookie), None).await;
    assert_eq!(final_detail["revision"], 5);
    assert_eq!(final_detail["name"], winner["name"]);
    assert_eq!(final_detail["slug"], "shared-renamed");
    let (_, _, final_html) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.admin_cookie,
    )
    .await;
    let final_rendered = String::from_utf8(final_html).unwrap();
    assert!(final_rendered.starts_with("<!doctype html>"));
    assert!(final_rendered.contains(html));

    // MCP updates enforce the same required revision and stale conflict.
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();

    let missing = mcp_tool(
        &w.h.app,
        &token,
        "update_dashboard",
        json!({ "id": dash_id, "name": "MCP No Revision" }),
    )
    .await;
    assert_eq!(missing["isError"], true);
    assert!(missing["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("expected_revision"));

    let stale = mcp_tool(
        &w.h.app,
        &token,
        "update_dashboard",
        json!({ "id": dash_id, "expected_revision": 1, "name": "MCP Stale" }),
    )
    .await;
    assert_eq!(stale["isError"], true);
    assert!(stale["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("revision conflict"));

    let mcp_ok = tool_text(
        &mcp_tool(
            &w.h.app,
            &token,
            "update_dashboard",
            json!({
                "id": dash_id,
                "expected_revision": 5,
                "name": "MCP Fresh",
                "slug": "mcp-fresh"
            }),
        )
        .await,
    );
    assert_eq!(mcp_ok["revision"], 6);
    assert_eq!(mcp_ok["name"], "MCP Fresh");
    assert_eq!(mcp_ok["slug"], "mcp-fresh");
    let (_, _, readback) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(readback["revision"], 6);
    assert_eq!(readback["name"], "MCP Fresh");
    assert_eq!(readback["slug"], "mcp-fresh");
    assert_eq!(readback["group_ids"], json!([w.group_b.clone()]));
}

// --- API tokens + MCP ------------------------------------------------------
async fn create_token(
    h: &Harness,
    admin: &str,
    user_id: &str,
    scopes: &[&str],
) -> (StatusCode, Value) {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/api-tokens",
        Some(admin),
        Some(json!({
            "user_id": user_id,
            "name": "mcp client",
            "scopes": scopes
        })),
    )
    .await;
    (status, body)
}

async fn mcp_tool(app: &Router, token: &str, tool: &str, args: Value) -> Value {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let (status, _, bytes) = call_bearer(app, Some(token), &payload.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&bytes).expect("json rpc response");
    assert!(
        response.get("error").is_none(),
        "unexpected JSON-RPC error: {}",
        response["error"]
    );
    response["result"].clone()
}

fn tool_text(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "{result}");
    let text = result["content"][0]["text"].as_str().expect("text content");
    serde_json::from_str(text).expect("tool text is JSON")
}

#[tokio::test]
async fn api_tokens_and_mcp_enforcement() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Create admin read token; plaintext returned once.
    let (status, created) = create_token(
        &w.h,
        &w.admin_cookie,
        &w.admin_id,
        &["read:inventory", "read:inventory"],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let admin_read_token = created["token"].as_str().unwrap().to_string();
    assert!(admin_read_token.starts_with("cst_"));
    assert_eq!(admin_read_token.len(), 68);
    let admin_read_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["scopes"], json!(["read:inventory"]));
    assert!(created["last_used_at"].is_null());
    assert!(created["revoked_at"].is_null());

    // Token validation failures.
    for (user_id, scopes) in [
        (w.admin_id.clone(), vec![]),
        (w.admin_id.clone(), vec!["read:inventory", "bogus:scope"]),
        ("missing-user".to_string(), vec!["read:inventory"]),
    ] {
        let (status, _, body) = call(
            &w.h.app,
            Method::POST,
            "/api/v1/api-tokens",
            Some(&w.admin_cookie),
            Some(json!({ "user_id": user_id, "name": "bad", "scopes": scopes })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    // Non-admin cannot own write:dashboards.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/api-tokens",
        Some(&w.admin_cookie),
        Some(json!({
            "user_id": w.alice_id,
            "name": "nope",
            "scopes": ["write:dashboards"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Non-admin may own read:inventory.
    let (status, created_a) =
        create_token(&w.h, &w.admin_cookie, &w.alice_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created_a}");
    let alice_token = created_a["token"].as_str().unwrap().to_string();
    let alice_token_id = created_a["id"].as_str().unwrap().to_string();
    let (status, created_b) =
        create_token(&w.h, &w.admin_cookie, &w.bob_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_token = created_b["token"].as_str().unwrap().to_string();
    // Admin write token and a write-only admin token.
    let (status, created_aw) = create_token(
        &w.h,
        &w.admin_cookie,
        &w.admin_id,
        &["read:inventory", "write:dashboards"],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created_aw}");
    let admin_write_token = created_aw["token"].as_str().unwrap().to_string();
    let (status, created_wo) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let write_only_token = created_wo["token"].as_str().unwrap().to_string();

    // Stored as SHA-256 hash only; listing never exposes token or hash.
    let stored_hash: String = sqlx::query_scalar("SELECT token_hash FROM api_tokens WHERE id = ?")
        .bind(&admin_read_id)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(stored_hash, auth::sha256_hex(&admin_read_token));
    assert_eq!(stored_hash.len(), 64);
    let (status, _, listed) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/api-tokens",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed_text = listed.to_string();
    assert!(!listed_text.contains(&admin_read_token));
    assert!(!listed_text.contains(&alice_token));
    assert!(!listed_text.contains("token_hash"));
    for entry in listed["tokens"].as_array().unwrap() {
        assert!(entry.get("token").is_none());
        assert!(entry.get("token_hash").is_none());
    }

    // MCP auth rejects missing/invalid tokens with 401.
    let (status, _, _) = call_bearer(&w.h.app, None, "{}").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call_bearer(&w.h.app, Some("cst_not-a-real-token"), "{}").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // JSON-RPC handshake and metadata.
    let (status, _, bytes) = call_bearer(
        &w.h.app,
        Some(&admin_write_token),
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let init: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert_eq!(init["result"]["serverInfo"]["name"], "castellan");

    // last_used_at updates on successful auth.
    let last_used: Option<String> =
        sqlx::query_scalar("SELECT last_used_at FROM api_tokens WHERE id = ?")
            .bind(&admin_read_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert!(last_used.is_none(), "admin_read token not used yet");

    let (status, _, bytes) = call_bearer(
        &w.h.app,
        Some(&admin_read_token),
        &json!({"jsonrpc":"2.0","id":2,"method":"ping"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pong: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(pong["result"].is_object());
    let last_used: Option<String> =
        sqlx::query_scalar("SELECT last_used_at FROM api_tokens WHERE id = ?")
            .bind(&admin_read_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert!(last_used.is_some(), "last_used_at should be set after auth");

    let (status, _, bytes) = call_bearer(
        &w.h.app,
        Some(&admin_write_token),
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(bytes.is_empty());

    let (status, _, bytes) = call_bearer(
        &w.h.app,
        Some(&admin_write_token),
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "list_sites",
        "list_devices",
        "list_entities",
        "list_areas",
        "list_groups",
        "list_dashboards",
        "create_dashboard",
        "update_dashboard",
    ] {
        assert!(names.contains(&expected), "missing tool {expected}");
    }

    // JSON-RPC errors.
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&admin_write_token), "{not json").await;
    assert_eq!(status, StatusCode::OK);
    let err: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err["error"]["code"], -32700);
    let (_, _, bytes) = call_bearer(
        &w.h.app,
        Some(&admin_write_token),
        &json!({"jsonrpc":"2.0","id":4,"method":"no/such"}).to_string(),
    )
    .await;
    let err: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err["error"]["code"], -32601);
    let (_, _, bytes) = call_bearer(
        &w.h.app,
        Some(&admin_write_token),
        &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"nope","arguments":{}}}).to_string(),
    )
    .await;
    let err: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err["error"]["code"], -32602);

    // Truthful, filtered reads: admin sees all; alice (group A) only group-A.
    let admin_sites =
        tool_text(&mcp_tool(&w.h.app, &admin_write_token, "list_sites", json!({})).await);
    assert_eq!(admin_sites["sites"].as_array().unwrap().len(), 2);
    let alice_sites = tool_text(&mcp_tool(&w.h.app, &alice_token, "list_sites", json!({})).await);
    let alice_visible = alice_sites["sites"].as_array().unwrap();
    assert_eq!(alice_visible.len(), 1);
    assert_eq!(alice_visible[0]["id"], w.site1.as_str());
    let bob_sites = tool_text(&mcp_tool(&w.h.app, &bob_token, "list_sites", json!({})).await);
    assert_eq!(bob_sites["sites"].as_array().unwrap().len(), 1);

    let admin_devices = tool_text(
        &mcp_tool(
            &w.h.app,
            &admin_write_token,
            "list_devices",
            json!({ "site_id": w.site1 }),
        )
        .await,
    );
    assert_eq!(admin_devices["devices"].as_array().unwrap().len(), 3);
    let alice_devices = tool_text(
        &mcp_tool(
            &w.h.app,
            &alice_token,
            "list_devices",
            json!({ "site_id": w.site1 }),
        )
        .await,
    );
    let alice_devs = alice_devices["devices"].as_array().unwrap();
    assert_eq!(alice_devs.len(), 1);
    assert_eq!(alice_devs[0]["device_id"], "dev1");

    let admin_entities = tool_text(
        &mcp_tool(
            &w.h.app,
            &admin_write_token,
            "list_entities",
            json!({ "site_id": w.site1 }),
        )
        .await,
    );
    assert_eq!(admin_entities["total"], 4);
    let alice_entities = tool_text(
        &mcp_tool(
            &w.h.app,
            &alice_token,
            "list_entities",
            json!({ "site_id": w.site1 }),
        )
        .await,
    );
    assert_eq!(alice_entities["total"], 1);
    assert_eq!(alice_entities["entities"][0]["entity_id"], "light.hallway");
    let bob_entities = tool_text(
        &mcp_tool(
            &w.h.app,
            &bob_token,
            "list_entities",
            json!({ "site_id": w.site1, "domain": "sensor" }),
        )
        .await,
    );
    assert_eq!(bob_entities["total"], 1);
    assert_eq!(bob_entities["entities"][0]["entity_id"], "sensor.temp");

    let alice_areas = tool_text(
        &mcp_tool(
            &w.h.app,
            &alice_token,
            "list_areas",
            json!({ "site_id": w.site1 }),
        )
        .await,
    );
    assert_eq!(alice_areas["areas"].as_array().unwrap().len(), 1);
    assert_eq!(alice_areas["areas"][0]["area_id"], "hall");
    let admin_areas = tool_text(
        &mcp_tool(
            &w.h.app,
            &admin_write_token,
            "list_areas",
            json!({ "site_id": w.site1 }),
        )
        .await,
    );
    assert_eq!(admin_areas["areas"].as_array().unwrap().len(), 2);

    // Validation errors and invisibility are tool errors, not data leaks.
    let bad_tool = mcp_tool(&w.h.app, &alice_token, "list_devices", json!({})).await;
    assert_eq!(bad_tool["isError"], true);
    let hidden_site = mcp_tool(
        &w.h.app,
        &alice_token,
        "list_devices",
        json!({ "site_id": w.site2 }),
    )
    .await;
    assert_eq!(hidden_site["isError"], true);

    // Scope enforcement: read-only cannot call write tools; write-only cannot read.
    let no_write = mcp_tool(&w.h.app, &admin_read_token, "list_groups", json!({})).await;
    assert_eq!(no_write["isError"], true);
    assert!(no_write["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("write:dashboards"));
    let no_write_create = mcp_tool(
        &w.h.app,
        &admin_read_token,
        "create_dashboard",
        json!({ "name": "x", "html": "<p>x</p>" }),
    )
    .await;
    assert_eq!(no_write_create["isError"], true);
    let no_read = mcp_tool(&w.h.app, &write_only_token, "list_sites", json!({})).await;
    assert_eq!(no_read["isError"], true);
    assert!(no_read["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("read:inventory"));
    let alice_write = mcp_tool(
        &w.h.app,
        &alice_token,
        "create_dashboard",
        json!({ "name": "x", "html": "<p>x</p>" }),
    )
    .await;
    assert_eq!(alice_write["isError"], true);

    // Admin write token can list groups.
    let groups = tool_text(&mcp_tool(&w.h.app, &admin_write_token, "list_groups", json!({})).await);
    let group_names: Vec<&str> = groups["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert!(group_names.contains(&"Group A"));
    assert!(group_names.contains(&"Group B"));

    // A REST-created dashboard granted to group A is visible through MCP to
    // alice's token only (metadata, no HTML body).
    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Shared Board",
            "html": "<p>shared</p>",
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let shared_id = dash["id"].as_str().unwrap().to_string();
    let admin_dash =
        tool_text(&mcp_tool(&w.h.app, &admin_read_token, "list_dashboards", json!({})).await);
    assert_eq!(admin_dash["dashboards"].as_array().unwrap().len(), 1);
    assert!(admin_dash["dashboards"][0].get("html").is_none());
    let alice_dash =
        tool_text(&mcp_tool(&w.h.app, &alice_token, "list_dashboards", json!({})).await);
    assert_eq!(alice_dash["dashboards"].as_array().unwrap().len(), 1);
    assert_eq!(alice_dash["dashboards"][0]["id"], shared_id.as_str());
    let bob_dash = tool_text(&mcp_tool(&w.h.app, &bob_token, "list_dashboards", json!({})).await);
    assert_eq!(bob_dash["dashboards"].as_array().unwrap().len(), 0);

    // Sharing via MCP without explicit admin ack is rejected.
    let unacked = mcp_tool(
        &w.h.app,
        &admin_write_token,
        "create_dashboard",
        json!({
            "name": "MCP Unacked",
            "html": "<h1>secret</h1>",
            "group_ids": [w.group_a.clone()]
        }),
    )
    .await;
    assert_eq!(unacked["isError"], true);

    // create_dashboard via MCP persists and is visible only as assigned.
    let created_tool = tool_text(
        &mcp_tool(
            &w.h.app,
            &admin_write_token,
            "create_dashboard",
            json!({
                "name": "MCP Board",
                "html": "<h1>AI</h1>",
                "slug": "mcp-board",
                "group_ids": [w.group_a.clone()],
                "acknowledge_data_disclosure": true
            }),
        )
        .await,
    );
    let mcp_dash_id = created_tool["id"].as_str().unwrap().to_string();
    assert_eq!(created_tool["slug"], "mcp-board");
    assert_eq!(created_tool["revision"], 1);
    assert_eq!(created_tool["group_ids"], json!([w.group_a.clone()]));
    // REST read-back as admin.
    let (status, _, readback) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{mcp_dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{readback}");
    assert_eq!(readback["name"], "MCP Board");
    assert_eq!(readback["group_ids"], json!([w.group_a.clone()]));
    let (status, _, html_body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{mcp_dash_id}/html"),
        &w.alice_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mcp_rendered = String::from_utf8(html_body).unwrap();
    assert!(mcp_rendered.starts_with("<!doctype html>"));
    assert!(mcp_rendered.contains("<h1>AI</h1>"));
    assert!(mcp_rendered.contains("window.__CASTELLAN_LIVE__"));
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{mcp_dash_id}"),
        Some(&w.eve_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{mcp_dash_id}"),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Invalid tool args are isError.
    let invalid = mcp_tool(
        &w.h.app,
        &admin_write_token,
        "create_dashboard",
        json!({ "name": "empty", "html": "" }),
    )
    .await;
    assert_eq!(invalid["isError"], true);

    // Updating shared HTML via MCP without explicit ack is rejected.
    let unacked = mcp_tool(
        &w.h.app,
        &admin_write_token,
        "update_dashboard",
        json!({ "id": mcp_dash_id, "expected_revision": 1, "html": "<h1>unacked</h1>" }),
    )
    .await;
    assert_eq!(unacked["isError"], true);

    // update_dashboard via MCP changes name/html/grants, bumps revision, and
    // moves visibility from group A to group B.
    let updated_tool = tool_text(
        &mcp_tool(
            &w.h.app,
            &admin_write_token,
            "update_dashboard",
            json!({
                "id": mcp_dash_id,
                "expected_revision": 1,
                "name": "MCP Board v2",
                "html": "<h1>AI v2</h1>",
                "group_ids": [w.group_b.clone()],
                "acknowledge_data_disclosure": true
            }),
        )
        .await,
    );
    assert_eq!(updated_tool["revision"], 2);
    assert_eq!(updated_tool["name"], "MCP Board v2");
    assert_eq!(updated_tool["group_ids"], json!([w.group_b.clone()]));
    let (status, _, _) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{mcp_dash_id}/html"),
        &w.alice_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, html_body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{mcp_dash_id}/html"),
        &w.bob_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mcp_rendered_v2 = String::from_utf8(html_body).unwrap();
    assert!(mcp_rendered_v2.starts_with("<!doctype html>"));
    assert!(mcp_rendered_v2.contains("<h1>AI v2</h1>"));
    let (status, _, detail) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{mcp_dash_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["revision"], 2);

    // Revoke alice's token: 204, list shows revoked_at, MCP rejects with 401.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/api-tokens/{alice_token_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/api-tokens/{alice_token_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "revoke is idempotent");
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        "/api/v1/api-tokens/missing-token",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, _, listed) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/api-tokens",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    let revoked = listed["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == alice_token_id.as_str())
        .unwrap();
    assert!(revoked["revoked_at"].is_string());
    let (status, _, _) = call_bearer(
        &w.h.app,
        Some(&alice_token),
        &json!({"jsonrpc":"2.0","id":6,"method":"ping"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Inactive token owner is rejected with 401 even for a valid token.
    let (status, eve_token_created) =
        create_token(&w.h, &w.admin_cookie, &w.eve_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let eve_token = eve_token_created["token"].as_str().unwrap().to_string();
    let (status, _, _) = call_bearer(
        &w.h.app,
        Some(&eve_token),
        &json!({"jsonrpc":"2.0","id":7,"method":"ping"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/users/{}", w.eve_id),
        Some(&w.admin_cookie),
        Some(json!({ "is_active": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call_bearer(
        &w.h.app,
        Some(&eve_token),
        &json!({"jsonrpc":"2.0","id":8,"method":"ping"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Token management routes are admin-only.
    for (method, path, body) in [
        (Method::GET, "/api/v1/api-tokens".to_string(), None),
        (
            Method::POST,
            "/api/v1/api-tokens".to_string(),
            Some(json!({ "user_id": w.admin_id, "name": "self", "scopes": ["read:inventory"] })),
        ),
        (
            Method::DELETE,
            format!("/api/v1/api-tokens/{admin_read_id}"),
            None,
        ),
    ] {
        let (status, _, _) = call(&w.h.app, method.clone(), &path, Some(&w.eve_cookie), body).await;
        // eve is deactivated so her session is gone -> 401 (still no access).
        assert!(
            status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
            "{method} {path}: {status}"
        );
    }
    for (method, path, body) in [
        (Method::GET, "/api/v1/api-tokens".to_string(), None),
        (
            Method::POST,
            "/api/v1/api-tokens".to_string(),
            Some(json!({ "user_id": w.admin_id, "name": "self", "scopes": ["read:inventory"] })),
        ),
        (
            Method::DELETE,
            format!("/api/v1/api-tokens/{admin_read_id}"),
            None,
        ),
    ] {
        let (status, _, _) = call(&w.h.app, method.clone(), &path, Some(&w.bob_cookie), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
}

// --- security regressions --------------------------------------------------

async fn token_is_revoked(pool: &SqlitePool, token_id: &str) -> bool {
    let revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM api_tokens WHERE id = ?")
            .bind(token_id)
            .fetch_one(pool)
            .await
            .unwrap();
    revoked.is_some()
}

async fn ping_with_bearer(app: &Router, token: &str) -> StatusCode {
    let (status, _, _) = call_bearer(
        app,
        Some(token),
        &json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string(),
    )
    .await;
    status
}

fn object_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value.as_object().expect("object").keys().cloned().collect();
    keys.sort();
    keys
}

#[tokio::test]
async fn api_tokens_revoked_on_password_and_role_changes() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Self-service password change: caller's session stays valid, every API
    // token for that user is revoked.
    let (status, alice_created) =
        create_token(&w.h, &w.admin_cookie, &w.alice_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let alice_tid = alice_created["id"].as_str().unwrap().to_string();
    let alice_tok = alice_created["token"].as_str().unwrap().to_string();
    assert_eq!(ping_with_bearer(&w.h.app, &alice_tok).await, StatusCode::OK);
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/auth/password",
        Some(&w.alice_cookie),
        Some(json!({
            "current_password": USER_PASSWORD,
            "new_password": "brand new passphrase 999"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(token_is_revoked(&w.h.pool, &alice_tid).await);
    assert_eq!(
        ping_with_bearer(&w.h.app, &alice_tok).await,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/auth/me",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Admin password reset revokes tokens and all of the target's sessions.
    let (status, bob_created) =
        create_token(&w.h, &w.admin_cookie, &w.bob_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_tid = bob_created["id"].as_str().unwrap().to_string();
    let bob_tok = bob_created["token"].as_str().unwrap().to_string();
    assert_eq!(ping_with_bearer(&w.h.app, &bob_tok).await, StatusCode::OK);
    let (status, _, _) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/users/{}/password", w.bob_id),
        Some(&w.admin_cookie),
        Some(json!({ "password": "reset passphrase for bob 99" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(token_is_revoked(&w.h.pool, &bob_tid).await);
    assert_eq!(
        ping_with_bearer(&w.h.app, &bob_tok).await,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/auth/me",
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Deactivation and reactivation both revoke: a token issued before
    // deactivation cannot revive, and even a token created while inactive is
    // revoked by the reactivation transition.
    let (status, bob_after_reset) =
        create_token(&w.h, &w.admin_cookie, &w.bob_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_tid2 = bob_after_reset["id"].as_str().unwrap().to_string();
    let bob_tok2 = bob_after_reset["token"].as_str().unwrap().to_string();
    assert_eq!(ping_with_bearer(&w.h.app, &bob_tok2).await, StatusCode::OK);
    let (status, _, _) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/users/{}", w.bob_id),
        Some(&w.admin_cookie),
        Some(json!({ "is_active": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(token_is_revoked(&w.h.pool, &bob_tid2).await);
    assert_eq!(
        ping_with_bearer(&w.h.app, &bob_tok2).await,
        StatusCode::UNAUTHORIZED
    );
    // Inactive owners are rejected at token creation (before any insert), so
    // no inactive-owner token can ever exist.
    let (status, inactive_created) =
        create_token(&w.h, &w.admin_cookie, &w.bob_id, &["read:inventory"]).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{inactive_created}"
    );
    assert!(inactive_created.get("token").is_none());
    let inactive_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_tokens WHERE user_id = ? AND revoked_at IS NULL",
    )
    .bind(&w.bob_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(inactive_rows, 0);
    let (status, _, _) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/users/{}", w.bob_id),
        Some(&w.admin_cookie),
        Some(json!({ "is_active": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Reactivation still revokes any pre-deactivation token.
    assert!(token_is_revoked(&w.h.pool, &bob_tid2).await);
    assert_eq!(
        ping_with_bearer(&w.h.app, &bob_tok2).await,
        StatusCode::UNAUTHORIZED
    );

    // Admin demotion revokes a privileged token owned by the demoted admin.
    let (status, _, created_admin) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/users",
        Some(&w.admin_cookie),
        Some(json!({
            "username": "secondadmin",
            "password": USER_PASSWORD,
            "is_admin": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created_admin}");
    let second_admin_id = created_admin["id"].as_str().unwrap().to_string();
    let (status, admin_created) = create_token(
        &w.h,
        &w.admin_cookie,
        &second_admin_id,
        &["read:inventory", "write:dashboards"],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let admin_tid = admin_created["id"].as_str().unwrap().to_string();
    let admin_tok = admin_created["token"].as_str().unwrap().to_string();
    assert_eq!(ping_with_bearer(&w.h.app, &admin_tok).await, StatusCode::OK);
    let (status, _, _) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/users/{second_admin_id}"),
        Some(&w.admin_cookie),
        Some(json!({ "is_admin": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(token_is_revoked(&w.h.pool, &admin_tid).await);
    assert_eq!(
        ping_with_bearer(&w.h.app, &admin_tok).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn site_summary_redaction_and_snapshot_pagination() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Admin retains full configuration/status metadata.
    let (status, _, admin_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admin_sites["total"], 2);
    assert_eq!(admin_sites["limit"], 100);
    assert_eq!(admin_sites["offset"], 0);
    assert_eq!(admin_sites["sites"].as_array().unwrap().len(), 2);
    let admin_site = &admin_sites["sites"][0];
    assert!(admin_site["url"].is_string());
    assert_eq!(admin_site["token_env"], ENV_NAME);
    assert_eq!(admin_site["entity_count"], 4);
    assert!(admin_site.get("error").is_some());

    // Alice sees only site1 (dev1 grant) with a reduced representation.
    let (status, _, alice_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alice_sites["total"], 1);
    assert_eq!(alice_sites["sites"].as_array().unwrap().len(), 1);
    assert_eq!(alice_sites["sites"][0]["id"], w.site1.as_str());
    assert_eq!(
        object_keys(&alice_sites["sites"][0]),
        vec!["id".to_string(), "name".to_string(), "ok".to_string()]
    );
    let alice_text = alice_sites.to_string();
    for forbidden in [
        "token_env",
        "url",
        "error",
        "entity_count",
        "unavailable_count",
        "area_count",
        "floor_count",
        "ha_version",
        "location_name",
        "last_seen_at",
    ] {
        assert!(
            !alice_text.contains(forbidden),
            "leaked {forbidden}: {alice_text}"
        );
    }
    let (status, _, alice_detail) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        object_keys(&alice_detail),
        vec!["id".to_string(), "name".to_string(), "ok".to_string()]
    );
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}", w.site2),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, eve_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.eve_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(eve_sites["total"], 0);
    assert_eq!(eve_sites["sites"].as_array().unwrap().len(), 0);

    // MCP gets the exact same redaction for non-admin tokens.
    let (status, alice_token_created) =
        create_token(&w.h, &w.admin_cookie, &w.alice_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let alice_token = alice_token_created["token"].as_str().unwrap().to_string();
    let mcp_sites = tool_text(&mcp_tool(&w.h.app, &alice_token, "list_sites", json!({})).await);
    assert_eq!(mcp_sites["total"], 1);
    assert_eq!(
        object_keys(&mcp_sites["sites"][0]),
        vec!["id".to_string(), "name".to_string(), "ok".to_string()]
    );
    assert_eq!(mcp_sites["sites"][0]["id"], w.site1.as_str());

    // Site listing pagination (admin) and per-page total consistency.
    let (_, _, page1) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites?limit=1&offset=0",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(page1["total"], 2);
    assert_eq!(page1["limit"], 1);
    assert_eq!(page1["sites"].as_array().unwrap().len(), 1);
    let (_, _, page2) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites?limit=1&offset=1",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(page2["total"], 2);
    assert_eq!(page2["sites"].as_array().unwrap().len(), 1);
    assert_ne!(page1["sites"][0]["id"], page2["sites"][0]["id"]);
    let (_, _, page3) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites?limit=1&offset=2",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(page3["total"], 2);
    assert_eq!(page3["sites"].as_array().unwrap().len(), 0);

    // Device counts never include ungranted/absent devices.
    let (_, _, admin_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?limit=2&offset=0", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(admin_devs["total"], 3);
    assert_eq!(admin_devs["devices"].as_array().unwrap().len(), 2);
    let (_, _, admin_devs2) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?limit=2&offset=2", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(admin_devs2["total"], 3);
    assert_eq!(admin_devs2["devices"].as_array().unwrap().len(), 1);
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 1);
    assert_eq!(alice_devs["devices"].as_array().unwrap().len(), 1);
    let (_, _, bob_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(bob_devs["total"], 1);
    assert_eq!(bob_devs["devices"][0]["device_id"], "dev2");

    // Entity/area totals are scoped to the caller's visible devices.
    let (_, _, admin_entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities?limit=1&offset=0", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(admin_entities["total"], 4);
    assert_eq!(admin_entities["entities"].as_array().unwrap().len(), 1);
    let (_, _, alice_entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_entities["total"], 1);
    assert_eq!(alice_entities["entities"][0]["entity_id"], "light.hallway");
    let (_, _, alice_areas) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/areas", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_areas["total_areas"], 1);
    assert_eq!(alice_areas["total_floors"], 1);

    // Groups and members are paginated too.
    let _ = create_group(&w.h, &w.admin_cookie, "Group C").await;
    let _ = create_group(&w.h, &w.admin_cookie, "Group D").await;
    let (_, _, groups1) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/groups?limit=2&offset=0",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(groups1["total"], 4);
    assert_eq!(groups1["groups"].as_array().unwrap().len(), 2);
    let (_, _, groups2) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/groups?limit=2&offset=2",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(groups2["total"], 4);
    assert_eq!(groups2["groups"].as_array().unwrap().len(), 2);
    for g in groups1["groups"].as_array().unwrap() {
        assert!(!groups2["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["id"] == g["id"]));
    }
    add_member(&w.h, &w.admin_cookie, &w.group_a, &w.bob_id).await;
    let (_, _, members1) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/groups/{}/members?limit=1&offset=0", w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(members1["total"], 2);
    assert_eq!(members1["members"].as_array().unwrap().len(), 1);
    let (_, _, members2) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/groups/{}/members?limit=1&offset=1", w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(members2["total"], 2);
    assert_eq!(members2["members"].as_array().unwrap().len(), 1);
    assert_ne!(members1["members"][0]["id"], members2["members"][0]["id"]);

    // API token listing is paginated and clamped.
    for i in 0..3 {
        let (status, _) =
            create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
        assert_eq!(status, StatusCode::CREATED, "token {i}");
    }
    let (_, _, tokens1) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/api-tokens?limit=2&offset=0",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    // alice's token from above + three new admin tokens = 4 total.
    assert_eq!(tokens1["total"], 4);
    assert_eq!(tokens1["tokens"].as_array().unwrap().len(), 2);
    let (_, _, tokens2) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/api-tokens?limit=2&offset=3",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(tokens2["total"], 4);
    assert_eq!(tokens2["tokens"].as_array().unwrap().len(), 1);
    let (_, _, clamped) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/api-tokens?limit=1000&offset=-5",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(clamped["limit"], 500);
    assert_eq!(clamped["offset"], 0);
    assert_eq!(clamped["total"], 4);
}

#[tokio::test]
async fn absent_devices_fail_closed_and_return_without_implicit_grants() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // dev2 disappears: row and grants are retained (admin can inspect), but it
    // is filtered from inventory and all non-admin visibility/counts.
    w.mock.mock.lock().unwrap().device_mode = 1;
    let (status, _, synced) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    assert_eq!(synced["ok"], true);
    let (status, _, devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(devs["total"], 2);
    assert!(devs["devices"]
        .as_array()
        .unwrap()
        .iter()
        .all(|d| d["device_id"] != "dev2"));
    let (status, _, groups) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev2/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(groups["bucket_id"], w.bucket_b.as_str());
    let (status, _, entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(entities["total"], 3, "absent device entities filtered");
    let (_, _, bob_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(bob_sites["total"], 0, "old grant must not imply visibility");
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}", w.site1),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 1);
    assert_eq!(alice_devs["devices"][0]["device_id"], "dev1");

    // An absent device cannot be reassigned until a sync confirms it.
    let (status, _) = set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev2", &w.bucket_a).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, _, still) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev2/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(still["bucket_id"], w.bucket_b.as_str());

    // dev2 returns: it is reset to Unassigned before it becomes present, while
    // dev1's bucket assignment survives because dev1 was continuously present.
    w.mock.mock.lock().unwrap().device_mode = 0;
    let (status, _, synced) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(synced["ok"], true);
    let (_, _, returning_groups) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev2/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(
        returning_groups["bucket_id"],
        "00000000-0000-0000-0000-000000000001"
    );
    let (_, _, stable_groups) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev1/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(stable_groups["bucket_id"], w.bucket_a.as_str());
    let (_, _, bob_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(
        bob_sites["total"], 0,
        "returned device needs explicit re-grant"
    );
    let (_, _, alice_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_devs["total"], 1);

    // Explicit reassignment restores access.
    let (status, body) =
        set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev2", &w.bucket_b).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, bob_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(bob_sites["total"], 1);

    // Empty device registry marks every device absent (fail closed), keeps
    // grants for admin inspection, and hides all non-admin sites.
    w.mock.mock.lock().unwrap().device_mode = 2;
    let (status, _, synced) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    let (_, _, empty_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(empty_devs["total"], 0);
    for user in [&w.alice_cookie, &w.bob_cookie] {
        let (_, _, sites) = call(&w.h.app, Method::GET, "/api/v1/sites", Some(user), None).await;
        assert_eq!(sites["total"], 0);
        let (status, _, _) = call(
            &w.h.app,
            Method::GET,
            &format!("/api/v1/sites/{}", w.site1),
            Some(user),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (_, _, held_groups) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev1/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(held_groups["bucket_id"], w.bucket_a.as_str());

    // All devices return after being absent: every old grant is cleared.
    w.mock.mock.lock().unwrap().device_mode = 0;
    let (status, _, synced) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    let (_, _, all_devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(all_devs["total"], 3);
    for id in ["dev1", "dev2"] {
        let (_, _, groups) = call(
            &w.h.app,
            Method::GET,
            &format!("/api/v1/sites/{}/devices/{id}/bucket", w.site1),
            Some(&w.admin_cookie),
            None,
        )
        .await;
        assert_eq!(
            groups["bucket_id"], "00000000-0000-0000-0000-000000000001",
            "{id} retained stale bucket"
        );
    }
    for user in [&w.alice_cookie, &w.bob_cookie] {
        let (_, _, sites) = call(&w.h.app, Method::GET, "/api/v1/sites", Some(user), None).await;
        assert_eq!(sites["total"], 0);
    }
}

#[tokio::test]
async fn connection_replacement_clears_inventory_and_grants() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Point site1 at a different HA instance (same device IDs could be
    // reassigned to different physical devices there).
    let new_mock = start_mock().await;
    let (status, _, changed) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{}", w.site1),
        Some(&w.admin_cookie),
        Some(json!({ "url": new_mock.base_url() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["ok"], false);
    assert_eq!(changed["error"], "configuration changed; sync pending");
    assert_eq!(changed["entity_count"], 0);
    assert_eq!(changed["area_count"], 0);
    assert_eq!(changed["floor_count"], 0);
    for table in ["devices", "entities", "areas", "floors"] {
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE site_id = ?"
        )))
        .bind(&w.site1)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "{table} not cleared");
    }
    let (_, _, alice_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_sites["total"], 0);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, _, devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(devs["total"], 0);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev1/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // New instance exposes overlapping device IDs; inventory repopulates but
    // old grants are not carried over, so non-admins stay denied.
    let (status, _, synced) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    assert_eq!(synced["ok"], true);
    let (_, _, devs) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(devs["total"], 3);
    for id in ["dev1", "dev2"] {
        let (status, _, groups) = call(
            &w.h.app,
            Method::GET,
            &format!("/api/v1/sites/{}/devices/{id}/bucket", w.site1),
            Some(&w.admin_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(groups["bucket_id"], "00000000-0000-0000-0000-000000000001");
    }
    for user in [&w.alice_cookie, &w.bob_cookie] {
        let (_, _, sites) = call(&w.h.app, Method::GET, "/api/v1/sites", Some(user), None).await;
        assert_eq!(sites["total"], 0);
    }

    // Only an explicit new admin bucket assignment restores alice's access.
    let (status, body) =
        set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev1", &w.bucket_a).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, alice_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(alice_sites["total"], 1);
}

#[tokio::test]
async fn escaped_json_with_one_megabyte_html_is_accepted() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Valid 1,000,000-byte HTML made of control chars expands ~6x when JSON
    // encoded, exceeding the old 4 MiB limit while remaining valid input.
    let html = "\u{0001}".repeat(1_000_000);
    let payload = json!({
        "name": "Max Escaped HTML",
        "html": html,
        "group_ids": []
    });
    let encoded = payload.to_string();
    assert!(
        encoded.len() > 4 * 1024 * 1024,
        "test payload not large enough"
    );
    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");
    let dash_id = dash["id"].as_str().unwrap();
    let (status, headers, body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.admin_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    assert!(body.len() >= 1_000_000);
    let rendered = String::from_utf8(body).unwrap();
    assert!(rendered.starts_with("<!doctype html>"));
    assert!(rendered.contains("window.__CASTELLAN_LIVE__"));
    assert!(rendered.len() < 1_300_000);
}

// --- security/integration regressions -------------------------------------

#[tokio::test]
async fn token_creation_serializes_with_account_changes() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Account change (deactivation) holds the BEGIN IMMEDIATE writer lock;
    // token creation must wait for it and then validate the committed owner
    // state instead of racing a stale pre-check.
    let mut tx = w.h.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("UPDATE users SET is_active = 0 WHERE id = ?")
        .bind(&w.bob_id)
        .execute(&mut *tx)
        .await
        .unwrap();

    let app = w.h.app.clone();
    let cookie = w.admin_cookie.clone();
    let bob_id = w.bob_id.clone();
    let handle = tokio::spawn(async move {
        call(
            &app,
            Method::POST,
            "/api/v1/api-tokens",
            Some(&cookie),
            Some(json!({
                "user_id": bob_id,
                "name": "race token",
                "scopes": ["read:inventory"]
            })),
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        !handle.is_finished(),
        "token creation must block on the account writer transaction"
    );
    tx.commit().await.unwrap();
    let (status, _, body) = handle.await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_tokens WHERE user_id = ? AND name = 'race token'",
    )
    .bind(&w.bob_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(rows, 0, "rejected token must not be inserted");

    // Reactivate for the opposite-ordering check.
    let (status, _, _) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/users/{}", w.bob_id),
        Some(&w.admin_cookie),
        Some(json!({ "is_active": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Opposite ordering: a token created while the user is active is
    // subsequently revoked by deactivation (existing route behavior).
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.bob_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let tid = created["id"].as_str().unwrap().to_string();
    let (status, _, _) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/users/{}", w.bob_id),
        Some(&w.admin_cookie),
        Some(json!({ "is_active": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(token_is_revoked(&w.h.pool, &tid).await);
}

#[tokio::test]
async fn mcp_batch_challenge_and_stalled_body_revocation() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();

    // 401 challenge header on missing/invalid bearer tokens.
    for missing in [None, Some("cst_not-a-real-token")] {
        let (status, headers, _) = call_bearer(&w.h.app, missing, "{}").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            headers.get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer realm=\"castellan\""
        );
    }

    // JSON-RPC 2025-03-26 batch: responses only for requests; notifications
    // produce no entry; invalid entries yield Invalid Request objects.
    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "ping"},
        42
    ]);
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &batch.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let responses: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = responses.as_array().unwrap();
    assert_eq!(responses.len(), 3, "{responses:?}");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[2]["id"], Value::Null);
    assert_eq!(responses[2]["error"]["code"], -32600);

    let only_notification = json!([
        {"jsonrpc": "2.0", "method": "notifications/initialized"}
    ]);
    let (status, _, bytes) =
        call_bearer(&w.h.app, Some(&token), &only_notification.to_string()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(bytes.is_empty());

    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), "[]").await;
    assert_eq!(status, StatusCode::OK);
    let err: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err["error"]["code"], -32600);

    // Stalled body: authentication must not run until the full body arrives,
    // so a token revoked while the client is still sending cannot be used.
    let (status, stalled_created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{stalled_created}");
    let stalled_token = stalled_created["token"].as_str().unwrap().to_string();
    let stalled_id = stalled_created["id"].as_str().unwrap().to_string();
    let payload = json!({"jsonrpc":"2.0","id":9,"method":"ping"}).to_string();
    let (first, second) = payload.split_at(payload.len() / 2);
    let (body_tx, mut body_rx) =
        tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
    body_tx
        .send(Ok(axum::body::Bytes::from(first.to_string())))
        .await
        .unwrap();
    let stream = futures_util::stream::poll_fn(move |cx| body_rx.poll_recv(cx));
    let request = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {stalled_token}"))
        .body(Body::from_stream(stream))
        .unwrap();
    let app = w.h.app.clone();
    let handle = tokio::spawn(async move { app.clone().oneshot(request).await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let last_used: Option<String> =
        sqlx::query_scalar("SELECT last_used_at FROM api_tokens WHERE id = ?")
            .bind(&stalled_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert!(
        last_used.is_none(),
        "authentication must not run before the body is fully read"
    );
    sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE id = ?")
        .bind(auth::now_iso())
        .bind(&stalled_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
    body_tx
        .send(Ok(axum::body::Bytes::from(second.to_string())))
        .await
        .unwrap();
    drop(body_tx);
    let response = handle.await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
        "Bearer realm=\"castellan\""
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(!body.is_empty());
    let last_used: Option<String> =
        sqlx::query_scalar("SELECT last_used_at FROM api_tokens WHERE id = ?")
            .bind(&stalled_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert!(last_used.is_none());
}

#[tokio::test]
async fn mcp_dashboard_write_rechecks_live_token_in_transaction() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let dashboards_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboards")
        .fetch_one(&w.h.pool)
        .await
        .unwrap();

    // Token valid at request entry but revoked before the locked mutation
    // transaction starts must fail the in-transaction live check.
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();
    let token_id = created["id"].as_str().unwrap().to_string();
    let token_hash = auth::sha256_hex(&token);
    sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE id = ?")
        .bind(auth::now_iso())
        .bind(&token_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
    let state = AppState::new(
        w.h.pool.clone(),
        Config::for_tests(w.h._dir.path().join("x.db")),
    );
    let write_auth = castellan_core::dashboards::WriteAuth::token(
        &token_hash,
        castellan_core::api_tokens::SCOPE_WRITE_DASHBOARDS,
        true,
    );
    let err = castellan_core::dashboards::create_dashboard(
        &state,
        &w.admin_id,
        castellan_core::dashboards::CreateDashboardInput {
            name: "revoked write".to_string(),
            html: "<p>revoked</p>".to_string(),
            slug: None,
            group_ids: None,
            is_public: false,
            acknowledge_data_disclosure: false,
        },
        Some(&write_auth),
    )
    .await
    .expect_err("revoked token must not write");
    assert!(
        matches!(err, castellan_core::error::AppError::Unauthorized(_)),
        "{err:?}"
    );

    // Live owner demotion (even with token row still unrevoked) fails the
    // admin requirement inside the transaction.
    let (status, active) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{active}");
    let active_hash = auth::sha256_hex(active["token"].as_str().unwrap());
    sqlx::query("UPDATE users SET is_admin = 0 WHERE id = ?")
        .bind(&w.admin_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
    let demoted_auth = castellan_core::dashboards::WriteAuth::token(
        &active_hash,
        castellan_core::api_tokens::SCOPE_WRITE_DASHBOARDS,
        true,
    );
    let err = castellan_core::dashboards::create_dashboard(
        &state,
        &w.admin_id,
        castellan_core::dashboards::CreateDashboardInput {
            name: "demoted write".to_string(),
            html: "<p>demoted</p>".to_string(),
            slug: None,
            group_ids: None,
            is_public: false,
            acknowledge_data_disclosure: false,
        },
        Some(&demoted_auth),
    )
    .await
    .expect_err("non-admin token owner must not write");
    assert!(
        matches!(err, castellan_core::error::AppError::Forbidden(_)),
        "{err:?}"
    );
    sqlx::query("UPDATE users SET is_admin = 1 WHERE id = ?")
        .bind(&w.admin_id)
        .execute(&w.h.pool)
        .await
        .unwrap();

    // Missing scope fails even for a live admin token.
    let (status, read_only) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{read_only}");
    let read_hash = auth::sha256_hex(read_only["token"].as_str().unwrap());
    let missing_scope = castellan_core::dashboards::WriteAuth::token(
        &read_hash,
        castellan_core::api_tokens::SCOPE_WRITE_DASHBOARDS,
        true,
    );
    let err = castellan_core::dashboards::create_dashboard(
        &state,
        &w.admin_id,
        castellan_core::dashboards::CreateDashboardInput {
            name: "scope write".to_string(),
            html: "<p>scope</p>".to_string(),
            slug: None,
            group_ids: None,
            is_public: false,
            acknowledge_data_disclosure: false,
        },
        Some(&missing_scope),
    )
    .await
    .expect_err("read-only token must not write");
    assert!(
        matches!(err, castellan_core::error::AppError::Forbidden(_)),
        "{err:?}"
    );

    let dashboards_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboards")
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(dashboards_before, dashboards_after);
}

#[tokio::test]
async fn mcp_initialize_lifecycle_and_jsonrpc_response_messages() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();

    // Proper MCP lifecycle: initialize -> initialized notification -> tools/list.
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "lifecycle-test", "version": "1.0" }
        }
    });
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &initialize.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let init: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );

    // Version negotiation returns the advertised supported version when the
    // client asks for one this server does not support.
    let older = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "lifecycle-test", "version": "1.0" }
        }
    });
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &older.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let neg: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(neg["result"]["protocolVersion"], "2025-03-26");
    let bad_init = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "initialize",
        "params": { "protocolVersion": 123 }
    });
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &bad_init.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let bad: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(bad["error"]["code"], -32602);

    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &initialized.to_string()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(bytes.is_empty());

    let tools_list = json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"});
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &tools_list.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 17);

    let guide = json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "get_dashboard_guide", "arguments": {}}});
    let (_, _, bytes) = call_bearer(&w.h.app, Some(&token), &guide.to_string()).await;
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("data-castellan-show-when"), "{body}");

    // Valid JSON-RPC response messages (replies to server requests) are
    // accepted with 202 and no body, alone or in a batch.
    let response_messages = [
        json!({"jsonrpc": "2.0", "id": 7, "result": { "ok": true }}),
        json!({"jsonrpc": "2.0", "id": "abc", "error": { "code": -32601, "message": "nope" }}),
        json!([
            {"jsonrpc": "2.0", "id": 8, "result": {}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"}
        ]),
    ];
    for payload in response_messages {
        let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &payload.to_string()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{payload}");
        assert!(bytes.is_empty(), "{payload}");
    }

    // In a mixed batch, response/notification entries are omitted and only
    // request responses remain.
    let mixed = json!([
        {"jsonrpc": "2.0", "id": 9, "result": {}},
        {"jsonrpc": "2.0", "id": 10, "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"}
    ]);
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &mixed.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let responses: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = responses.as_array().unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["id"], 10);

    // Malformed response-shaped messages (missing id, or both result+error)
    // are invalid requests rather than silently accepted.
    for invalid in [
        json!({"jsonrpc": "2.0", "result": {}}),
        json!({"jsonrpc": "2.0", "id": 11, "result": {}, "error": {"code": -1, "message": "x"}}),
    ] {
        let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &invalid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{invalid}");
        let err: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(err["error"]["code"], -32600, "{invalid}");
    }
}

#[tokio::test]
async fn mcp_oversized_batch_and_output_caps_reject_before_effects() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();

    // Batch length is checked before any item runs: an overlong batch whose
    // first item is a write must not create the dashboard.
    let mut overlong = vec![json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "create_dashboard",
            "arguments": {
                "name": "must not exist",
                "html": "<p>nope</p>",
                "slug": "must-not-exist"
            }
        }
    })];
    for id in 2..=(castellan_core::routes::mcp::MAX_MCP_BATCH_ITEMS + 1) {
        overlong.push(json!({"jsonrpc": "2.0", "id": id, "method": "ping"}));
    }
    assert_eq!(
        overlong.len(),
        castellan_core::routes::mcp::MAX_MCP_BATCH_ITEMS + 1
    );
    let (status, _, bytes) =
        call_bearer(&w.h.app, Some(&token), &json!(overlong).to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let err: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err["error"]["code"], -32600);
    let dashboards: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboards")
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(
        dashboards, 0,
        "overlong batch must not execute its first item"
    );

    // Seed enough groups/description bytes that several list_groups calls
    // exceed the aggregate output cap. A following write in the same batch
    // must not be executed once the batch response budget is exhausted.
    let long_description = "d".repeat(500);
    let mut tx = w.h.pool.begin().await.unwrap();
    for i in 0..500 {
        sqlx::query(
            "INSERT INTO groups (id, name, description, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(format!("bulk-group-{i:04}"))
        .bind(format!("Bulk Group {i:04}"))
        .bind(&long_description)
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    let mut batch = Vec::new();
    for id in 1..=12 {
        batch.push(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "list_groups", "arguments": { "limit": 500 } }
        }));
    }
    batch.push(json!({
        "jsonrpc": "2.0",
        "id": 13,
        "method": "tools/call",
        "params": {
            "name": "create_dashboard",
            "arguments": {
                "name": "after cap",
                "html": "<p>after cap</p>",
                "slug": "after-cap"
            }
        }
    }));
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&token), &json!(batch).to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(bytes.len() <= castellan_core::routes::mcp::MAX_MCP_RESPONSE_BYTES);
    let responses: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = responses.as_array().unwrap();
    assert!(
        responses.len() < batch.len(),
        "batch must stop at the output cap: {}",
        responses.len()
    );
    assert_eq!(responses[0]["result"]["isError"], false);
    let last = responses.last().unwrap();
    assert_eq!(last["error"]["code"], -32603);
    assert_eq!(last["error"]["message"], "response output limit exceeded");
    let dashboards: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboards")
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(
        dashboards, 0,
        "write after exhausted output cap must not run"
    );
}

#[tokio::test]
async fn mcp_sequential_writes_revocation_and_batch_auth_preservation() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Sequential MCP writes: first succeeds and persists, then token revocation
    // makes the next write fail with 401 without creating anything.
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();
    let token_id = created["id"].as_str().unwrap().to_string();
    let first_result = mcp_tool(
        &w.h.app,
        &token,
        "create_dashboard",
        json!({
            "name": "Sequential one",
            "html": "<p>one</p>",
            "slug": "sequential-one"
        }),
    )
    .await;
    assert_eq!(tool_text(&first_result)["slug"], "sequential-one");

    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/api-tokens/{token_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let blocked = json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "tools/call",
        "params": {
            "name": "create_dashboard",
            "arguments": {
                "name": "Sequential two",
                "html": "<p>two</p>",
                "slug": "sequential-two"
            }
        }
    });
    let (status, _, _) = call_bearer(&w.h.app, Some(&token), &blocked.to_string()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let slugs: Vec<String> = sqlx::query_scalar("SELECT slug FROM dashboards ORDER BY slug")
        .fetch_all(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(slugs, vec!["sequential-one".to_string()]);

    // Batch write preservation: a trigger revokes this token inside the first
    // write transaction (simulating an intervening revocation). The first
    // item's success response must remain visible alongside the second item's
    // authorization error, and later items must not run.
    let (status, created_batch) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created_batch}");
    let batch_token = created_batch["token"].as_str().unwrap().to_string();
    let batch_token_id = created_batch["id"].as_str().unwrap().to_string();
    // The id is a server-generated UUID from the token creation response.
    let trigger_sql = format!(
        "CREATE TRIGGER revoke_token_after_first_dashboard \
         AFTER INSERT ON dashboards BEGIN \
           UPDATE api_tokens SET revoked_at = '2026-12-22T23:59:59Z' WHERE id = '{batch_token_id}'; \
         END"
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(&w.h.pool)
        .await
        .unwrap();

    let batch = json!([
        {
            "jsonrpc": "2.0",
            "id": 31,
            "method": "tools/call",
            "params": {
                "name": "create_dashboard",
                "arguments": {
                    "name": "Batch one",
                    "html": "<p>batch one</p>",
                    "slug": "batch-one"
                }
            }
        },
        {
            "jsonrpc": "2.0",
            "id": 32,
            "method": "tools/call",
            "params": {
                "name": "create_dashboard",
                "arguments": {
                    "name": "Batch two",
                    "html": "<p>batch two</p>",
                    "slug": "batch-two"
                }
            }
        },
        {
            "jsonrpc": "2.0",
            "id": 33,
            "method": "tools/call",
            "params": {
                "name": "create_dashboard",
                "arguments": {
                    "name": "Batch three",
                    "html": "<p>batch three</p>",
                    "slug": "batch-three"
                }
            }
        }
    ]);
    let (status, _, bytes) = call_bearer(&w.h.app, Some(&batch_token), &batch.to_string()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "earlier responses must be preserved"
    );
    let responses: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = responses.as_array().unwrap();
    assert_eq!(responses.len(), 2, "{responses:?}");
    assert_eq!(responses[0]["id"], 31);
    assert_eq!(responses[0]["result"]["isError"], false);
    assert_eq!(responses[1]["id"], 32);
    assert_eq!(responses[1]["error"]["code"], -32001);
    assert!(
        responses[1].get("result").is_none(),
        "failed item must not claim success"
    );

    let slugs: Vec<String> = sqlx::query_scalar("SELECT slug FROM dashboards ORDER BY slug")
        .fetch_all(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(
        slugs,
        vec!["batch-one".to_string(), "sequential-one".to_string()],
        "only the first batch write may commit"
    );
    let revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM api_tokens WHERE id = ?")
            .bind(&batch_token_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert!(revoked.is_some());

    // Subsequent request with the now-revoked token stays rejected.
    let (status, _, _) = call_bearer(
        &w.h.app,
        Some(&batch_token),
        &json!({"jsonrpc": "2.0", "id": 40, "method": "ping"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn group_membership_expansion_requires_disclosure_acknowledgement() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let (zoe_id, _) = create_user(&w.h, &w.admin_cookie, "zoe").await;

    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Group A shared board",
            "html": "<p>shared secret</p>",
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");

    // Adding to a group with shared dashboards requires explicit ack.
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/groups/{}/members/{zoe_id}", w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("acknowledge_data_disclosure"));
    let member_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE group_id = ? AND user_id = ?")
            .bind(&w.group_a)
            .bind(&zoe_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(member_rows, 0);

    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/groups/{}/members/{zoe_id}", w.group_a),
        Some(&w.admin_cookie),
        Some(json!({ "acknowledge_data_disclosure": true })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let member_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE group_id = ? AND user_id = ?")
            .bind(&w.group_a)
            .bind(&zoe_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(member_rows, 1);

    // Removing membership still works without an ack.
    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/groups/{}/members/{zoe_id}", w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // Group B has no shared dashboards: ordinary membership management is
    // unaffected and still works without an ack payload.
    add_member(&w.h, &w.admin_cookie, &w.group_b, &zoe_id).await;
    let member_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE group_id = ? AND user_id = ?")
            .bind(&w.group_b)
            .bind(&zoe_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(member_rows, 1);
}

#[tokio::test]
async fn areas_and_floors_paginate_independently() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    for i in 1..=4 {
        sqlx::query("INSERT INTO floors (site_id, floor_id, name) VALUES (?, ?, ?)")
            .bind(&w.site1)
            .bind(format!("floor-{i}"))
            .bind(format!("Floor {i}"))
            .execute(&w.h.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO areas (site_id, area_id, name, floor_id, floor_name) VALUES (?, ?, ?, ?, ?)")
            .bind(&w.site1)
            .bind(format!("area-{i}"))
            .bind(format!("Area {i}"))
            .bind(format!("floor-{i}"))
            .bind(format!("Floor {i}"))
            .execute(&w.h.pool)
            .await
            .unwrap();
    }
    // 6 areas, 5 floors in site1.
    let (status, _, page) = call(
        &w.h.app,
        Method::GET,
        &format!(
            "/api/v1/sites/{}/areas?area_limit=2&area_offset=0&floor_limit=1&floor_offset=0",
            w.site1
        ),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total_areas"], 6);
    assert_eq!(page["total_floors"], 5);
    assert_eq!(page["areas"].as_array().unwrap().len(), 2);
    assert_eq!(page["floors"].as_array().unwrap().len(), 1);
    assert_eq!(page["area_limit"], 2);
    assert_eq!(page["floor_limit"], 1);
    assert_eq!(page["limit"], 2);
    assert_eq!(page["has_more_areas"], true);
    assert_eq!(page["has_more_floors"], true);

    // Walking each collection with its own offset is complete and duplicate-free.
    let mut area_ids = Vec::new();
    let mut offset = 0;
    loop {
        let (status, _, page) = call(
            &w.h.app,
            Method::GET,
            &format!(
                "/api/v1/sites/{}/areas?area_limit=2&area_offset={offset}",
                w.site1
            ),
            Some(&w.admin_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        for area in page["areas"].as_array().unwrap() {
            area_ids.push(area["area_id"].as_str().unwrap().to_string());
        }
        if page["has_more_areas"] == false {
            break;
        }
        offset += 2;
    }
    area_ids.sort();
    area_ids.dedup();
    assert_eq!(area_ids.len(), 6, "{area_ids:?}");

    let mut floor_ids = Vec::new();
    for offset in 0..5 {
        let (status, _, page) = call(
            &w.h.app,
            Method::GET,
            &format!(
                "/api/v1/sites/{}/areas?floor_limit=1&floor_offset={offset}",
                w.site1
            ),
            Some(&w.admin_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["floors"].as_array().unwrap().len(), 1);
        floor_ids.push(page["floors"][0]["floor_id"].as_str().unwrap().to_string());
    }
    floor_ids.sort();
    floor_ids.dedup();
    assert_eq!(floor_ids.len(), 5, "{floor_ids:?}");

    // Legacy shared params remain accepted.
    let (status, _, legacy) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/areas?limit=1&offset=0", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{legacy}");
    assert_eq!(legacy["areas"].as_array().unwrap().len(), 1);
    assert_eq!(legacy["floors"].as_array().unwrap().len(), 1);
    assert_eq!(legacy["limit"], 1);
    assert_eq!(legacy["offset"], 0);

    // MCP list_areas exposes the same independent pagination.
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();
    let mcp_page = tool_text(
        &mcp_tool(
            &w.h.app,
            &token,
            "list_areas",
            json!({
                "site_id": w.site1,
                "area_limit": 1,
                "area_offset": 4,
                "floor_limit": 2,
                "floor_offset": 3
            }),
        )
        .await,
    );
    assert_eq!(mcp_page["areas"].as_array().unwrap().len(), 1);
    assert_eq!(mcp_page["floors"].as_array().unwrap().len(), 2);
    assert_eq!(mcp_page["area_limit"], 1);
    assert_eq!(mcp_page["area_offset"], 4);
    assert_eq!(mcp_page["floor_limit"], 2);
    assert_eq!(mcp_page["floor_offset"], 3);
    assert_eq!(mcp_page["has_more_floors"], false);
    assert_eq!(mcp_page["total_areas"], 6);
    assert_eq!(mcp_page["total_floors"], 5);
}

#[tokio::test]
async fn healthcheck_host_allowlist_and_healthz_storage_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_tests(dir.path().join("health.db"));
    config.allowed_hosts = vec!["castellan.example".to_string(), "127.0.0.1".to_string()];
    let pool = db::connect(&config.db_path).await.unwrap();
    let app = routes::router(AppState::new(pool.clone(), config.clone()));

    let probe_host = castellan_core::config::healthcheck_host(Some("castellan.example"))
        .expect("healthcheck host");
    let request = Request::builder()
        .method(Method::GET)
        .uri("/healthz")
        .header(header::HOST, &probe_host)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The old hardcoded "localhost" probe would be rejected in this config.
    let request = Request::builder()
        .method(Method::GET)
        .uri("/healthz")
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let request = Request::builder()
        .method(Method::GET)
        .uri("/healthz")
        .header(header::HOST, "evil.example")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // A closed pool / unavailable storage must fail readiness rather than
    // reporting OK from a constant SELECT 1.
    pool.close().await;
    let request = Request::builder()
        .method(Method::GET)
        .uri("/healthz")
        .header(header::HOST, &probe_host)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn legacy_python_database_is_rejected_without_modification() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let raw = SqlitePool::connect_with(options).await.unwrap();
    sqlx::query("CREATE TABLE users (id TEXT PRIMARY KEY, username TEXT)")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username) VALUES ('legacy-1', 'python-admin')")
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;

    let bytes_before = std::fs::read(&path).unwrap();
    let header_before: [u8; 16] = bytes_before[..16].try_into().unwrap();
    assert_eq!(&header_before, b"SQLite format 3\0");
    // The legacy fixture must be in rollback-journal mode before the call;
    // opening it with WAL would flip these header bytes.
    assert_eq!((bytes_before[18], bytes_before[19]), (1, 1));
    #[cfg(unix)]
    let mode_before = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&path).unwrap().permissions().mode()
    };

    let err = db::connect(&path)
        .await
        .expect_err("legacy Python DB must be rejected");
    let message = err.to_string();
    assert!(
        message.contains("legacy Python") && message.contains("distinct"),
        "{message}"
    );

    // Rejection must be byte-for-byte inert: no WAL header rewrite, no
    // sidecars, no data/permission changes before returning the error.
    let bytes_after = std::fs::read(&path).unwrap();
    assert_eq!(bytes_before, bytes_after);
    assert_eq!(
        (bytes_after[18], bytes_after[19]),
        (1, 1),
        "legacy DB header must not be rewritten to WAL"
    );
    let wal = dir.path().join("legacy.db-wal");
    let shm = dir.path().join("legacy.db-shm");
    assert!(!wal.exists(), "rejection must not create a WAL sidecar");
    assert!(!shm.exists(), "rejection must not create an SHM sidecar");
    assert_no_inspection_staging_leftovers(dir.path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode_after = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode_before, mode_after, "rejection must not chmod DB");
    }

    // Existing data is preserved and no Rust migration table was created.
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
    let raw = SqlitePool::connect_with(options).await.unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    let migration_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations'",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    assert_eq!(migration_tables, 0);
    raw.close().await;
}

/// Assert that no private inspection staging directories were left beside the
/// database after preflight (success or rejection).
fn assert_no_inspection_staging_leftovers(parent: &std::path::Path) {
    let leftovers: Vec<String> = std::fs::read_dir(parent)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".castellan-db-inspect-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "inspection staging directories left behind: {leftovers:?}"
    );
}

/// Create a copy of `source` plus its real uncheckpointed `-wal` (and `-shm`
/// when present) files at `target`, while `conn` keeps the source WAL open.
fn copy_wal_database(
    source: &std::path::Path,
    target: &std::path::Path,
    include_shm: bool,
) -> (std::path::PathBuf, Option<std::path::PathBuf>) {
    std::fs::copy(source, target).expect("copy main db");
    let sidecar = |base: &std::path::Path, suffix: &str| {
        let mut name = base.as_os_str().to_os_string();
        name.push(suffix);
        std::path::PathBuf::from(name)
    };
    let source_wal = sidecar(source, "-wal");
    let target_wal = sidecar(target, "-wal");
    assert!(source_wal.exists(), "fixture must have a real WAL sidecar");
    std::fs::copy(&source_wal, &target_wal).expect("copy WAL");
    let target_shm = if include_shm {
        let source_shm = sidecar(source, "-shm");
        let target_shm = sidecar(target, "-shm");
        if source_shm.exists() {
            std::fs::copy(&source_shm, &target_shm).expect("copy SHM");
            Some(target_shm)
        } else {
            None
        }
    } else {
        None
    };
    (target_wal, target_shm)
}

#[tokio::test]
async fn legacy_database_with_committed_uncheckpointed_wal_is_rejected_without_modification() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("legacy-wal-source.db");
    let target = dir.path().join("legacy-wal.db");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&source)
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
    sqlx::query("PRAGMA wal_autocheckpoint = 0")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE users (id TEXT PRIMARY KEY, username TEXT)")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username) VALUES ('legacy-wal-1', 'python-admin')")
        .execute(&mut conn)
        .await
        .unwrap();

    // Copy while the writer connection is still open so the committed table
    // and row remain only in the uncheckpointed WAL sidecar.
    let (target_wal, target_shm) = copy_wal_database(&source, &target, true);
    conn.close().await.unwrap();

    // Prove the fixture really has its committed schema only in the WAL: an
    // immutable reader of the main file alone sees no `users` table.
    let main_only_options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&target)
        .create_if_missing(false)
        .read_only(true)
        .immutable(true);
    let mut main_only = SqliteConnection::connect_with(&main_only_options)
        .await
        .unwrap();
    let main_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'users'",
    )
    .fetch_one(&mut main_only)
    .await
    .unwrap();
    assert_eq!(main_tables, 0, "fixture table must live only in the WAL");
    main_only.close().await.unwrap();

    let bytes_before = std::fs::read(&target).unwrap();
    let wal_before = std::fs::read(&target_wal).unwrap();
    assert!(!wal_before.is_empty());
    let shm_before = target_shm.as_ref().map(|p| std::fs::read(p).unwrap());
    #[cfg(unix)]
    let modes_before = {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode();
        (mode(&target), mode(&target_wal))
    };

    let err = db::connect(&target)
        .await
        .expect_err("legacy WAL database must be rejected");
    let message = err.to_string();
    assert!(
        message.contains("legacy Python") && message.contains("distinct"),
        "{message}"
    );

    // Rejection is inert for the main file, the WAL sidecar, an existing SHM
    // sidecar, and their permissions; no new sidecars are created.
    assert_eq!(std::fs::read(&target).unwrap(), bytes_before);
    assert_eq!(std::fs::read(&target_wal).unwrap(), wal_before);
    if let (Some(path), Some(before)) = (&target_shm, &shm_before) {
        assert_eq!(
            &std::fs::read(path).unwrap(),
            before,
            "SHM must be unchanged"
        );
    }
    assert!(!dir.path().join("legacy-wal.db-journal").exists());
    assert_no_inspection_staging_leftovers(dir.path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode();
        assert_eq!(modes_before, (mode(&target), mode(&target_wal)));
    }
}

#[tokio::test]
async fn valid_rust_database_with_uncheckpointed_wal_is_accepted_and_data_is_visible() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("valid-source.db");
    let target = dir.path().join("valid-wal.db");
    let initial = db::connect(&source).await.unwrap();
    initial.close().await;

    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&source)
        .create_if_missing(false)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
    sqlx::query("PRAGMA wal_autocheckpoint = 0")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO users \
         (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES ('wal-user', 'waluser', 'not-a-real-hash', 0, 1, \
                 '2026-12-22T00:00:00Z', '2026-12-22T00:00:00Z')",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    let (target_wal, _) = copy_wal_database(&source, &target, false);
    conn.close().await.unwrap();

    // The new user is only in the WAL sidecar of the copied fixture.
    let main_only_options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&target)
        .create_if_missing(false)
        .read_only(true)
        .immutable(true);
    let mut main_only = SqliteConnection::connect_with(&main_only_options)
        .await
        .unwrap();
    let main_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = 'waluser'")
            .fetch_one(&mut main_only)
            .await
            .unwrap();
    assert_eq!(main_rows, 0, "inserted row must live only in the WAL");
    main_only.close().await.unwrap();
    assert!(!std::fs::read(&target_wal).unwrap().is_empty());

    let pool = db::connect(&target)
        .await
        .expect("valid Rust database with committed WAL must be accepted");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = 'waluser'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        rows, 1,
        "committed WAL contents must not be ignored or lost"
    );
    let migrations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(migrations > 0);
    pool.close().await;
    assert_no_inspection_staging_leftovers(dir.path());
}

/// Child-process helper for the TMPDIR-independence regression test. Invoked
/// with TMPDIR pointing at a regular file, so any attempt to stage the
/// inspection copy in the system temp directory would fail.
#[tokio::test]
#[ignore = "helper invoked in a child process by db_preflight_does_not_depend_on_tmpdir"]
async fn db_preflight_child_without_tmpdir() {
    let db_path = std::env::var("CASTELLAN_TEST_PREFLIGHT_DB")
        .expect("child test requires CASTELLAN_TEST_PREFLIGHT_DB");
    let target = std::path::PathBuf::from(db_path);
    let pool = db::connect(&target)
        .await
        .expect("preflight must not depend on the system temp directory");
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = 'wal-user-no-tmp'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 1, "committed WAL row must be visible after preflight");
    pool.close().await;
    assert_no_inspection_staging_leftovers(target.parent().unwrap());
}

/// Regression: WAL preflight must stage its inspection copy beside the database
/// on the database's writable volume, not in the system temp directory (which
/// may be a small tmpfs or unavailable in a read-only container), and must
/// clean the staging directory up again.
#[test]
fn db_preflight_does_not_depend_on_tmpdir() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source-no-tmp.db");
    let target = dir.path().join("valid-wal-no-tmp.db");

    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let initial = db::connect(&source).await.unwrap();
        initial.close().await;

        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&source)
            .create_if_missing(false)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
        sqlx::query("PRAGMA wal_autocheckpoint = 0")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO users \
             (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES ('wal-no-tmp', 'wal-user-no-tmp', 'not-a-real-hash', 0, 1, \
                     '2026-12-22T00:00:00Z', '2026-12-22T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let (target_wal, _) = copy_wal_database(&source, &target, false);
        assert_ne!(target_wal.metadata().unwrap().len(), 0);
        conn.close().await.unwrap();
    });

    // An unusable TMPDIR: a regular file, so `temp_dir()/...` cannot be created.
    let unusable_tmp = dir.path().join("tmp-is-a-file");
    std::fs::write(&unusable_tmp, b"not a directory").unwrap();

    let exe = std::env::current_exe().unwrap();
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "db_preflight_child_without_tmpdir",
            "--ignored",
            "--nocapture",
        ])
        .env("CASTELLAN_TEST_PREFLIGHT_DB", &target)
        .env("TMPDIR", &unusable_tmp)
        .output()
        .expect("spawn child preflight test");
    assert!(
        output.status.success(),
        "preflight failed with an unusable TMPDIR; staging must be beside the DB\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "child test filter did not execute the expected helper:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_inspection_staging_leftovers(dir.path());
}

#[tokio::test]
async fn live_dashboard_values_and_actions_are_permission_filtered_and_verified() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    let site_prefix = format!("{}:", w.site1);
    let html = format!(
        r#"<h1>Live</h1>
        <span data-castellan-entity="{site_prefix}light.hallway"></span>
        <span data-castellan-entity="{site_prefix}sensor.temp" data-castellan-field="attributes.unit_of_measurement"></span>
        <span data-castellan-entity="{site_prefix}camera.garage"></span>
        <span data-castellan-entity="{site_prefix}sensor.orphan"></span>
        <button data-castellan-entity="{site_prefix}light.hallway" data-castellan-action="toggle">Hallway</button>"#
    );
    let (status, _, made) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Live board",
            "html": html,
            "group_ids": [w.group_a.clone(), w.group_b.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let dash_id = made["id"].as_str().unwrap().to_string();

    let (status, _, unshared) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({ "name": "Private live", "html": html })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{unshared}");
    let private_dash_id = unshared["id"].as_str().unwrap().to_string();

    fn live_config(rendered: &str) -> Value {
        let marker = "window.__CASTELLAN_LIVE__ = ";
        let start = rendered.find(marker).expect("live config") + marker.len();
        let end = rendered[start..]
            .find(";</script>")
            .expect("live config terminator")
            + start;
        serde_json::from_str(&rendered[start..end]).expect("valid live config JSON")
    }

    // Alice is a viewer on dev1's bucket (light.hallway) only. She sees live
    // state for that entity but no entries for Bob's sensor, dev3's camera or
    // the orphan entity, and cannot control.
    let (status, headers, body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.alice_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let csp = headers
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("script-src 'nonce-"));
    let rendered = String::from_utf8(body).unwrap();
    let nonce_start = csp.find("'nonce-").unwrap() + "'nonce-".len();
    let nonce_end = nonce_start + csp[nonce_start..].find('\'').unwrap();
    let nonce = &csp[nonce_start..nonce_end];
    assert!(rendered.contains(&format!("nonce=\"{nonce}\"")));
    let alice_live = live_config(&rendered);
    let alice_entities = alice_live["entities"].as_object().unwrap();
    assert_eq!(alice_entities.len(), 1, "{alice_live}");
    let light_key = format!("{site_prefix}light.hallway");
    let hallway = &alice_entities[&light_key];
    assert_eq!(hallway["state"], "on");
    assert_eq!(hallway["live"], true);
    assert_eq!(hallway["can_control"], false);
    assert_eq!(hallway["attributes"]["brightness"], 180);

    // Bob is viewer on dev2's bucket only -> sensor.temp only (live attribute).
    let (status, _, body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.bob_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let bob_live = live_config(&String::from_utf8(body).unwrap());
    let bob_entities = bob_live["entities"].as_object().unwrap();
    assert_eq!(bob_entities.len(), 1, "{bob_live}");
    let temp_key = format!("{site_prefix}sensor.temp");
    assert_eq!(bob_entities[&temp_key]["state"], "21.5");
    assert_eq!(bob_entities[&temp_key]["can_control"], false);

    // Admin sees every bound site1 entity; the orphan (no device) stays
    // read-only while its live state comes from the site's batched states.
    let (status, _, body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.admin_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admin_live = live_config(&String::from_utf8(body).unwrap());
    let admin_entities = admin_live["entities"].as_object().unwrap();
    let camera_key = format!("{site_prefix}camera.garage");
    let orphan_key = format!("{site_prefix}sensor.orphan");
    assert!(admin_entities.contains_key(&light_key));
    assert!(admin_entities.contains_key(&temp_key));
    assert!(admin_entities.contains_key(&camera_key));
    assert_eq!(admin_entities[&light_key]["can_control"], true);
    assert_eq!(admin_entities[&orphan_key]["can_control"], false);
    assert_eq!(admin_entities[&orphan_key]["live"], true);
    assert_eq!(admin_entities[&orphan_key]["state"], "1");

    let service_calls =
        |mock: &MockServer| -> Vec<Value> { mock.mock.lock().unwrap().service_calls.clone() };
    assert!(service_calls(&w.mock).is_empty());

    // Viewer action is refused without calling Home Assistant.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.alice_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(service_calls(&w.mock).is_empty());

    // Unsupported domains/actions and malformed entity ids fail before HA.
    for (entity, action, expected) in [
        ("sensor.orphan", "toggle", StatusCode::UNPROCESSABLE_ENTITY),
        ("lock.front", "toggle", StatusCode::UNPROCESSABLE_ENTITY),
        ("light.hallway", "delete", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "light.hallway;drop",
            "toggle",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, _, body) = call(
            &w.h.app,
            Method::POST,
            &format!("/api/v1/dashboards/{dash_id}/actions"),
            Some(&w.admin_cookie),
            Some(json!({ "entity_id": entity, "action": action })),
        )
        .await;
        assert_eq!(status, expected, "{entity} {action}: {body}");
    }
    assert!(service_calls(&w.mock).is_empty());

    // An unshared dashboard is not visible even to its bound entities.
    let (status, _, _) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{private_dash_id}/actions"),
        Some(&w.alice_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(service_calls(&w.mock).is_empty());

    // Admin action calls the allowlisted service and verifies by read-back.
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({
            "site_id": w.site1,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["site_id"], w.site1);
    // Read-back reports the observed state; it does not claim the action caused
    // a transition.
    assert_eq!(result["read_back"], true);
    assert_eq!(result["verified"], false);
    assert_eq!(result["state"], "off");
    let calls = service_calls(&w.mock);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["domain"], "light");
    assert_eq!(calls[0]["service"], "toggle");
    assert_eq!(calls[0]["body"]["entity_id"], "light.hallway");

    // Bob gains interacter on dev1's bucket -> action now succeeds; an
    // explicit role change is required (viewer on his own bucket is irrelevant).
    let (status, body) =
        set_bucket_role(&w.h, &w.admin_cookie, &w.bucket_a, &w.bob_id, "interacter").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.bob_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["state"], "on");
    assert_eq!(service_calls(&w.mock).len(), 2);
}

#[tokio::test]
async fn global_dashboards_public_access_is_exclusive_acknowledged_and_migratable() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let html = "<h1>Global board</h1>";

    // Free-for-all sharing discloses the HTML to every active user and must be
    // acknowledged. It cannot be combined with group grants.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Public unacked",
            "html": html,
            "is_public": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Public with groups",
            "html": html,
            "is_public": true,
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let saved: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboards")
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(saved, 0);

    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Public board",
            "html": html,
            "is_public": true,
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");
    assert_eq!(dash["is_public"], true);
    assert_eq!(dash["group_ids"], json!([]));
    let dash_id = dash["id"].as_str().unwrap().to_string();

    // Every active authenticated user sees a free-for-all dashboard, including
    // an ungrouped user; group_ids stay hidden from non-admins.
    for cookie in [
        &w.admin_cookie,
        &w.alice_cookie,
        &w.bob_cookie,
        &w.eve_cookie,
    ] {
        let (status, _, list) = call(
            &w.h.app,
            Method::GET,
            "/api/v1/dashboards",
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["dashboards"].as_array().unwrap().len(), 1, "{list}");
        assert_eq!(list["dashboards"][0]["is_public"], true);
    }
    let (status, _, eve_detail) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.eve_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{eve_detail}");
    assert_eq!(eve_detail["is_public"], true);
    assert!(eve_detail.get("group_ids").is_none());
    let (status, _, _) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.eve_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Editing shared HTML still requires an explicit acknowledgement.
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 1,
            "html": "<h1>Changed</h1>"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, patched) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 1,
            "html": "<h1>Changed</h1>",
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["revision"], 2);
    assert_eq!(patched["is_public"], true);

    // Adding groups while public is rejected; switching to selected groups is
    // explicit, acknowledged and removes free-for-all visibility.
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/dashboards/{dash_id}/groups"),
        Some(&w.admin_cookie),
        Some(json!({
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 2,
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, switched) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 2,
            "is_public": false,
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    assert_eq!(switched["is_public"], false);
    assert_eq!(switched["group_ids"], json!([w.group_a.clone()]));
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.eve_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Switching back to free-for-all clears group grants, requires ack, and
    // reopens visibility to all active users.
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 3,
            "is_public": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, reopened) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 3,
            "is_public": true,
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reopened}");
    assert_eq!(reopened["is_public"], true);
    assert_eq!(reopened["group_ids"], json!([]));
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}"),
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // MCP exposes the same tri-state semantics: omitted is_public stays false,
    // explicit true requires ack, and update can switch it back off.
    let (status, created) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();
    let mcp_public = tool_text(
        &mcp_tool(
            &w.h.app,
            &token,
            "create_dashboard",
            json!({
                "name": "MCP public",
                "html": "<h1>MCP public</h1>",
                "slug": "mcp-public",
                "is_public": true,
                "acknowledge_data_disclosure": true
            }),
        )
        .await,
    );
    assert_eq!(mcp_public["is_public"], true);
    let mcp_id = mcp_public["id"].as_str().unwrap().to_string();
    let mcp_private = tool_text(
        &mcp_tool(
            &w.h.app,
            &token,
            "update_dashboard",
            json!({
                "id": mcp_id,
                "expected_revision": 1,
                "is_public": false
            }),
        )
        .await,
    );
    assert_eq!(mcp_private["is_public"], false);
}

#[tokio::test]
async fn live_bindings_and_actions_disambiguate_sites_and_authorize_per_site() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let site1_binding = format!("{}:light.hallway", w.site1);
    let site2_binding = format!("{}:light.hallway", w.site2);
    let html = format!(
        "<span data-castellan-entity=\"light.hallway\"></span>\
         <span data-castellan-entity=\"{site1_binding}\"></span>\
         <span data-castellan-entity=\"{site2_binding}\"></span>\
         <button data-castellan-entity=\"light.hallway\" data-castellan-action=\"toggle\">All</button>\
         <button data-castellan-entity=\"{site1_binding}\" data-castellan-action=\"toggle\">Site 1</button>\
         <button data-castellan-entity=\"{site2_binding}\" data-castellan-action=\"toggle\">Site 2</button>"
    );
    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Cross-site board",
            "html": html,
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");
    let dash_id = dash["id"].as_str().unwrap().to_string();

    fn live_config(rendered: &str) -> Value {
        let marker = "window.__CASTELLAN_LIVE__ = ";
        let start = rendered.find(marker).expect("live config") + marker.len();
        let end = rendered[start..]
            .find(";</script>")
            .expect("live config terminator")
            + start;
        serde_json::from_str(&rendered[start..end]).expect("valid live config JSON")
    }

    // Admin sees both sites (same entity id on each). The unqualified binding
    // is ambiguous and omitted; explicit site-qualified bindings resolve to
    // their respective sites.
    let (status, _, body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.admin_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admin_live = live_config(&String::from_utf8(body).unwrap());
    let admin_entities = admin_live["entities"].as_object().unwrap();
    assert!(
        !admin_entities.contains_key("light.hallway"),
        "ambiguous unqualified binding must be omitted: {admin_live}"
    );
    assert!(admin_entities.contains_key(&site1_binding), "{admin_live}");
    assert!(admin_entities.contains_key(&site2_binding), "{admin_live}");
    assert_eq!(admin_entities[&site1_binding]["can_control"], true);
    assert_eq!(admin_entities[&site2_binding]["can_control"], true);

    // Alice only has a role on site1's dev1 bucket. Unqualified resolves to
    // her one visible site, while the site2 binding is omitted entirely.
    let (status, _, body) = call_raw_cookie(
        &w.h.app,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        &w.alice_cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let alice_live = live_config(&String::from_utf8(body).unwrap());
    let alice_entities = alice_live["entities"].as_object().unwrap();
    assert_eq!(
        alice_entities.len(),
        2,
        "unqualified plus site1, not site2: {alice_live}"
    );
    assert_eq!(alice_entities["light.hallway"]["state"], "on");
    assert_eq!(alice_entities["light.hallway"]["can_control"], false);
    assert!(alice_entities.contains_key(&site1_binding));
    assert!(!alice_entities.contains_key(&site2_binding));

    // Viewer cannot act, even when selecting a site explicitly.
    let service_calls =
        |mock: &MockServer| -> Vec<Value> { mock.mock.lock().unwrap().service_calls.clone() };
    for site in [&w.site1, &w.site2] {
        let (status, _, body) = call(
            &w.h.app,
            Method::POST,
            &format!("/api/v1/dashboards/{dash_id}/actions"),
            Some(&w.alice_cookie),
            Some(json!({
                "site_id": site,
                "entity_id": "light.hallway",
                "action": "toggle"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{site}: {body}");
    }
    assert!(service_calls(&w.mock).is_empty());

    // With interacter on site1's dev1 bucket, alice can act on site1's
    // qualified binding but not site2's (no role there), and the unqualified
    // binding is ambiguous for an admin (two visible sites) before any call.
    let (status, body) = set_bucket_role(
        &w.h,
        &w.admin_cookie,
        &w.bucket_a,
        &w.alice_id,
        "interacter",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.alice_cookie),
        Some(json!({
            "site_id": w.site2,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.alice_cookie),
        Some(json!({
            "site_id": w.site1,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["site_id"], w.site1);
    assert_eq!(result["read_back"], true);
    assert_eq!(result["verified"], false);
    assert_eq!(result["state"], "off");
    assert_eq!(service_calls(&w.mock).len(), 1);

    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    let ambiguity_message = body["error"]["message"].as_str().unwrap();
    assert!(
        ambiguity_message.contains("qualify the HTML binding")
            && ambiguity_message.contains("site_id:entity_id")
            && !ambiguity_message.contains("specify site_id"),
        "unqualified action ambiguity must instruct qualifying the HTML binding: {ambiguity_message}"
    );
    assert_eq!(service_calls(&w.mock).len(), 1);

    // Admin explicit site2 action targets site2's connection and is read back.
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({
            "site_id": w.site2,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["site_id"], w.site2);
    assert_eq!(result["read_back"], true);
    assert_eq!(result["state"], "on");
    assert_eq!(service_calls(&w.mock).len(), 2);

    // Malformed site selection and non-allowlisted domains fail closed before
    // calling Home Assistant.
    let invalid_requests = [
        json!({ "site_id": "bad site", "entity_id": "light.hallway", "action": "toggle" }),
        json!({ "site_id": "x".repeat(81), "entity_id": "light.hallway", "action": "toggle" }),
        json!({ "site_id": w.site1, "entity_id": "lock.front", "action": "toggle" }),
        json!({ "site_id": w.site1, "entity_id": "light.hallway", "action": "delete" }),
    ];
    for payload in invalid_requests {
        let (status, _, body) = call(
            &w.h.app,
            Method::POST,
            &format!("/api/v1/dashboards/{dash_id}/actions"),
            Some(&w.admin_cookie),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{payload}: {body}"
        );
    }
    assert_eq!(service_calls(&w.mock).len(), 2);
}

#[tokio::test]
async fn legacy_dashboards_keep_original_site_scope_across_migration_edges() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let service_calls =
        |mock: &MockServer| -> Vec<Value> { mock.mock.lock().unwrap().service_calls.clone() };

    let legacy_html = r#"<h1>Legacy</h1>
        <span data-castellan-entity="light.hallway"></span>
        <button data-castellan-entity="light.hallway" data-castellan-action="toggle">Toggle</button>"#;
    let now = "2026-01-01T00:00:00Z";
    sqlx::query(
        "INSERT INTO dashboards (id, name, slug, html, created_by_user_id, created_at, updated_at, \
         revision, is_public, legacy_site_id, legacy_scoped) \
         VALUES ('legacy-dash', 'Legacy', 'legacy', ?, ?, ?, ?, 1, 0, ?, 1)",
    )
    .bind(legacy_html)
    .bind(&w.admin_id)
    .bind(now)
    .bind(now)
    .bind(&w.site1)
    .execute(&w.h.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO dashboard_group_access (dashboard_id, group_id) VALUES ('legacy-dash', ?)",
    )
    .bind(&w.group_a)
    .execute(&w.h.pool)
    .await
    .unwrap();

    async fn live(app: &Router, cookie: &str) -> Value {
        let (status, _, body) = call(
            app,
            Method::GET,
            "/api/v1/dashboards/legacy-dash/live",
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    // Admin sees light.hallway on both sites. A new global dashboard would omit
    // the ambiguous unqualified binding, but the migrated dashboard stays
    // pinned to its original site and resolves there.
    let admin_live = live(&w.h.app, &w.admin_cookie).await;
    assert!(
        admin_live["entities"].get("light.hallway").is_some(),
        "legacy binding must resolve on its original site: {admin_live}"
    );
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards/legacy-dash/actions",
        Some(&w.admin_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result["site_id"], w.site1,
        "legacy unqualified action must target the original site"
    );
    assert_eq!(service_calls(&w.mock).len(), 1);

    // Alice initially sees only site1's light. If site2 becomes her only
    // visible site (and she can control it), the legacy binding must still
    // target site1: it is omitted and actions are refused, never retargeted.
    let (status, _, alice_live) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/dashboards/legacy-dash/live",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{alice_live}");
    assert!(alice_live["entities"].get("light.hallway").is_some());
    assert_eq!(
        alice_live["entities"]["light.hallway"]["can_control"],
        false
    );

    let bucket_c = create_bucket(&w.h, &w.admin_cookie, "Site Two", None).await;
    let (status, body) =
        set_device_bucket(&w.h, &w.admin_cookie, &w.site2, "dev1", &bucket_c).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) =
        set_bucket_role(&w.h, &w.admin_cookie, &bucket_c, &w.alice_id, "interacter").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query("DELETE FROM bucket_user_roles WHERE bucket_id = ? AND user_id = ?")
        .bind(&w.bucket_a)
        .bind(&w.alice_id)
        .execute(&w.h.pool)
        .await
        .unwrap();

    let (status, _, alice_live) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/dashboards/legacy-dash/live",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{alice_live}");
    assert!(
        alice_live["entities"].get("light.hallway").is_none(),
        "visibility change must not retarget a legacy binding to site2: {alice_live}"
    );
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards/legacy-dash/actions",
        Some(&w.alice_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(service_calls(&w.mock).len(), 1);

    // Original entity disappears from site1 while site2 still has the same id.
    sqlx::query("DELETE FROM entities WHERE site_id = ? AND entity_id = 'light.hallway'")
        .bind(&w.site1)
        .execute(&w.h.pool)
        .await
        .unwrap();
    let admin_live = live(&w.h.app, &w.admin_cookie).await;
    assert!(
        admin_live["entities"].get("light.hallway").is_none(),
        "disappeared original entity must fail closed, not resolve site2: {admin_live}"
    );
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards/legacy-dash/actions",
        Some(&w.admin_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(service_calls(&w.mock).len(), 1);

    // A new dashboard is not restricted: the same unqualified binding resolves
    // to the only remaining visible site (site2) and can act on it.
    let (status, _, global) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Global duplicate",
            "html": legacy_html,
            "group_ids": [w.group_a.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{global}");
    let global_id = global["id"].as_str().unwrap().to_string();
    let (status, _, global_live) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{global_id}/live"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{global_live}");
    assert!(
        global_live["entities"].get("light.hallway").is_some(),
        "new global dashboard must still resolve the remaining site: {global_live}"
    );
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{global_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["site_id"], w.site2);
    assert_eq!(service_calls(&w.mock).len(), 2);

    // HTML updates keep the legacy scope, while explicit site-qualified
    // bindings in the new HTML still target their named site.
    let updated_html = format!(
        r#"<p>Edited</p>
        <span data-castellan-entity="light.hallway"></span>
        <span data-castellan-entity="{}:light.hallway"></span>"#,
        w.site2
    );
    let (status, _, patched) = call(
        &w.h.app,
        Method::PATCH,
        "/api/v1/dashboards/legacy-dash",
        Some(&w.admin_cookie),
        Some(json!({
            "expected_revision": 1,
            "html": updated_html,
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["revision"], 2);
    let (legacy_site_id, legacy_scoped): (Option<String>, i64) = sqlx::query_as(
        "SELECT legacy_site_id, legacy_scoped FROM dashboards WHERE id = 'legacy-dash'",
    )
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!((legacy_site_id, legacy_scoped), (Some(w.site1.clone()), 1));

    let admin_live = live(&w.h.app, &w.admin_cookie).await;
    assert!(
        admin_live["entities"].get("light.hallway").is_none(),
        "edited HTML still pins unqualified bindings to the legacy site: {admin_live}"
    );
    let explicit_key = format!("{}:light.hallway", w.site2);
    assert!(
        admin_live["entities"].get(&explicit_key).is_some(),
        "explicit site-qualified binding must still target site2: {admin_live}"
    );
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards/legacy-dash/actions",
        Some(&w.admin_cookie),
        Some(json!({
            "site_id": w.site2,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["site_id"], w.site2);
    assert_eq!(service_calls(&w.mock).len(), 3);

    // Deleting the former site clears only legacy_site_id; legacy_scoped
    // remains set so unqualified bindings fail closed instead of becoming global.
    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/sites/{}", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (legacy_site_id, legacy_scoped): (Option<String>, i64) = sqlx::query_as(
        "SELECT legacy_site_id, legacy_scoped FROM dashboards WHERE id = 'legacy-dash'",
    )
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(legacy_site_id, None);
    assert_eq!(legacy_scoped, 1);

    let admin_live = live(&w.h.app, &w.admin_cookie).await;
    assert!(
        admin_live["entities"].get("light.hallway").is_none(),
        "deleted former site must not make a legacy binding global: {admin_live}"
    );
    assert!(admin_live["entities"].get(&explicit_key).is_some());
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards/legacy-dash/actions",
        Some(&w.admin_cookie),
        Some(json!({ "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(service_calls(&w.mock).len(), 3);
}

#[tokio::test]
async fn dashboard_actions_are_narrowed_to_actual_html_bindings() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let service_calls =
        |mock: &MockServer| -> Vec<Value> { mock.mock.lock().unwrap().service_calls.clone() };

    let site2_binding = format!("{}:light.hallway", w.site2);
    let html = format!("<span data-castellan-entity=\"{site2_binding}\"></span>");
    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({ "name": "Bound only to site2", "html": html })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");
    let dash_id = dash["id"].as_str().unwrap().to_string();

    // Admin can control site1's light, but this dashboard does not bind it.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({
            "site_id": w.site1,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(service_calls(&w.mock).is_empty());

    // An entity that is not bound at all is rejected before any HA call even
    // when the actor would otherwise be allowed to control it.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({ "entity_id": "light.other", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(service_calls(&w.mock).is_empty());

    // The actual bound site works.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({
            "site_id": w.site2,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["site_id"], w.site2);
    assert_eq!(service_calls(&w.mock).len(), 1);

    // Bindings stripped by sanitization (here inside a removed script) do not
    // count as actual dashboard bindings.
    let hidden_html =
        format!("<script>var x = 'data-castellan-entity=\"{site2_binding}\"';</script><p>none</p>");
    let (status, _, hidden) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({ "name": "Script binding", "html": hidden_html })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{hidden}");
    let hidden_id = hidden["id"].as_str().unwrap().to_string();
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{hidden_id}/actions"),
        Some(&w.admin_cookie),
        Some(json!({
            "site_id": w.site2,
            "entity_id": "light.hallway",
            "action": "toggle"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(service_calls(&w.mock).len(), 1);
}

#[tokio::test]
async fn bucket_group_roles_inventory_precedence_union_and_immediate_revocation() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    let alice_devices = |cookie: String| {
        let app = w.h.app.clone();
        let site = w.site1.clone();
        async move {
            let (status, _, body) = call(
                &app,
                Method::GET,
                &format!("/api/v1/sites/{site}/devices"),
                Some(&cookie),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }
    };

    // Alice's direct viewer role on bucket_a exposes dev1 only, not bucket_b.
    let before = alice_devices(w.alice_cookie.clone()).await;
    assert_eq!(before["total"], 1, "{before}");
    assert_eq!(before["devices"][0]["device_id"], "dev1");

    // Group viewer role on bucket_b extends her visibility to dev2 while the
    // direct role is untouched.
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bucket_id"], w.bucket_b.as_str());
    assert_eq!(body["group_id"], w.group_a.as_str());
    assert_eq!(body["role"], "viewer");
    let with_group = alice_devices(w.alice_cookie.clone()).await;
    assert_eq!(with_group["total"], 2, "{with_group}");
    let ids: Vec<&str> = with_group["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["device_id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&"dev1") && ids.contains(&"dev2"),
        "{with_group}"
    );

    // Device filters/totals, entities, areas and floors all apply the same
    // effective access rule.
    let (status, _, filtered) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices?bucket_id={}", w.site1, w.bucket_b),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["total"], 1, "{filtered}");
    assert_eq!(filtered["devices"][0]["device_id"], "dev2");
    let (status, _, entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{entities}");
    assert_eq!(entities["total"], 2, "{entities}");
    let (status, _, areas) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/areas", w.site1),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{areas}");
    assert_eq!(areas["areas"].as_array().unwrap().len(), 2, "{areas}");
    assert_eq!(areas["floors"].as_array().unwrap().len(), 1, "{areas}");

    // Admin bucket listing exposes group_roles alongside direct roles.
    let (_, _, buckets) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    let bucket_b = buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert_eq!(bucket_b["roles"][0]["user_id"], w.bob_id.as_str());
    assert_eq!(bucket_b["group_roles"].as_array().unwrap().len(), 1);
    assert_eq!(bucket_b["group_roles"][0]["group_id"], w.group_a.as_str());
    assert_eq!(bucket_b["group_roles"][0]["name"], "Group A");
    assert_eq!(bucket_b["group_roles"][0]["description"], "feature group");
    assert_eq!(bucket_b["group_roles"][0]["role"], "viewer");

    // Union of roles from different groups plus the direct role: replacing the
    // direct bucket_a role with a group_a role gives Alice both buckets through
    // two separate groups.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/users/{}", w.bucket_a, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_a, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    add_member(&w.h, &w.admin_cookie, &w.group_b, &w.alice_id).await;
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_b, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_b, w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let union = alice_devices(w.alice_cookie.clone()).await;
    assert_eq!(union["total"], 2, "{union}");

    // Removing Alice from group_b immediately hides dev2 while group_a still
    // grants dev1.
    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/groups/{}/members/{}", w.group_b, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let after_membership = alice_devices(w.alice_cookie.clone()).await;
    assert_eq!(after_membership["total"], 1, "{after_membership}");
    assert_eq!(after_membership["devices"][0]["device_id"], "dev1");

    // Removing the group role revokes access immediately; no direct roles left.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_a, w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, empty_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(empty_sites["total"], 0, "{empty_sites}");

    // Group role on bucket_b via group_a (Alice is still a member): visible.
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let via_group = alice_devices(w.alice_cookie.clone()).await;
    assert_eq!(via_group["total"], 1, "{via_group}");
    assert_eq!(via_group["devices"][0]["device_id"], "dev2");

    // Deleting the group cascades its bucket role and revokes access.
    let temp_group = create_group(&w.h, &w.admin_cookie, "Temp Bucket Group").await;
    add_member(&w.h, &w.admin_cookie, &temp_group, &w.alice_id).await;
    let (status, body) = set_bucket_group_role(
        &w.h,
        &w.admin_cookie,
        &w.bucket_b,
        &temp_group,
        "interacter",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(alice_devices(w.alice_cookie.clone()).await["total"], 1);
    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/groups/{temp_group}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // group_a's role still grants dev2; delete it too to confirm the temp group
    // was the only extra grant.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_b, w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, final_sites) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/sites",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(final_sites["total"], 0, "{final_sites}");
}

#[tokio::test]
async fn bucket_group_role_endpoints_admin_only_validation_and_unknown_refs() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Non-admin callers cannot read or mutate group bucket roles.
    let (status, _, _) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_b, w.group_a),
        Some(&w.alice_cookie),
        Some(json!({ "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_b, w.group_a),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Role validation.
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_b, w.group_a),
        Some(&w.admin_cookie),
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Unknown bucket/group references are 404.
    let (status, _, _) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/buckets/missing-bucket/groups/{}", w.group_a),
        Some(&w.admin_cookie),
        Some(json!({ "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/buckets/{}/groups/missing-group", w.bucket_b),
        Some(&w.admin_cookie),
        Some(json!({ "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/missing-group", w.bucket_b),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        "/api/v1/buckets/missing-bucket/groups/whatever",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Save, update (upsert) and read back through the admin bucket view.
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["role"], "viewer");
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_a, "interacter").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["role"], "interacter");
    let (_, _, buckets) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    let bucket_b = buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert_eq!(bucket_b["group_roles"].as_array().unwrap().len(), 1);
    assert_eq!(bucket_b["group_roles"][0]["role"], "interacter");
    // Existing direct user role contract is preserved.
    assert_eq!(bucket_b["roles"][0]["user_id"], w.bob_id.as_str());
    assert_eq!(bucket_b["roles"][0]["role"], "viewer");

    // Delete and second delete 404 (group exists, assignment does not).
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_b, w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, buckets) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{buckets}");
    let bucket_b = buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert_eq!(
        bucket_b["group_roles"].as_array().unwrap().len(),
        0,
        "deleted group role must be absent on read-back: {buckets}"
    );
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", w.bucket_b, w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn group_roles_apply_to_live_values_precedence_and_dashboard_actions() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;
    let site_prefix = format!("{}:", w.site1);
    let html = format!(
        r#"<span data-castellan-entity="{site_prefix}light.hallway"></span>
        <span data-castellan-entity="{site_prefix}sensor.temp"></span>
        <button data-castellan-entity="{site_prefix}light.hallway" data-castellan-action="toggle">Toggle</button>"#
    );
    let (status, _, made) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Group role board",
            "html": html,
            "group_ids": [w.group_b.clone()],
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let dash_id = made["id"].as_str().unwrap().to_string();
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/groups/{}/members/{}", w.group_b, w.alice_id),
        Some(&w.admin_cookie),
        Some(json!({ "acknowledge_data_disclosure": true })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    async fn live(app: &Router, dash_id: &str, cookie: &str) -> Value {
        let (status, _, body) = call(
            app,
            Method::GET,
            &format!("/api/v1/dashboards/{dash_id}/live"),
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    let light_key = format!("{site_prefix}light.hallway");
    let temp_key = format!("{site_prefix}sensor.temp");

    // Alice is a direct viewer on bucket_a (light.hallway) and nothing on
    // bucket_b (sensor.temp).
    let initial = live(&w.h.app, &dash_id, &w.alice_cookie).await;
    assert_eq!(initial["entities"].as_object().unwrap().len(), 1);
    assert_eq!(initial["entities"][&light_key]["can_control"], false);

    // Direct viewer + group interacter on bucket_b -> sensor.temp is present
    // and controllable (max role wins); light stays view-only.
    let (_, _) = set_bucket_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.alice_id, "viewer").await;
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_a, "interacter").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let elevated = live(&w.h.app, &dash_id, &w.alice_cookie).await;
    assert_eq!(elevated["entities"].as_object().unwrap().len(), 2);
    assert_eq!(elevated["entities"][&temp_key]["state"], "21.5");
    assert_eq!(elevated["entities"][&temp_key]["can_control"], true);
    assert_eq!(elevated["entities"][&light_key]["can_control"], false);

    // Reverse precedence: direct interacter + group viewer on bucket_b ->
    // sensor.temp remains controllable.
    let (_, _) = set_bucket_role(
        &w.h,
        &w.admin_cookie,
        &w.bucket_b,
        &w.alice_id,
        "interacter",
    )
    .await;
    let (_, _) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_a, "viewer").await;
    let reverse = live(&w.h.app, &dash_id, &w.alice_cookie).await;
    assert_eq!(reverse["entities"][&temp_key]["can_control"], true);

    // Group interacter on bucket_a lets Alice toggle light.hallway even though
    // her direct role on bucket_a is viewer only.
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_a, &w.group_a, "interacter").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.alice_cookie),
        Some(json!({ "site_id": w.site1, "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["read_back"], true);
    let calls = w.mock.mock.lock().unwrap().service_calls.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");

    // Downgrading the group role to viewer revokes control before any HA call.
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_a, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.alice_cookie),
        Some(json!({ "site_id": w.site1, "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{result}");
    assert_eq!(w.mock.mock.lock().unwrap().service_calls.len(), 1);

    // Restore interacter, then remove Alice from the group: action denied with
    // no HA call and live snapshot loses control.
    let (_, _) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_a, &w.group_a, "interacter").await;
    let (status, _, body) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/groups/{}/members/{}", w.group_a, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _, result) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.alice_cookie),
        Some(json!({ "site_id": w.site1, "entity_id": "light.hallway", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{result}");
    assert_eq!(w.mock.mock.lock().unwrap().service_calls.len(), 1);
    let after_removal = live(&w.h.app, &dash_id, &w.alice_cookie).await;
    assert_eq!(after_removal["entities"][&light_key]["can_control"], false);
}

#[tokio::test]
async fn mcp_bucket_tools_scope_admin_revocation_readback_and_rest_equivalence() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Scope validation: write:buckets requires an admin owner.
    let (status, body) = create_token(&w.h, &w.admin_cookie, &w.alice_id, &["write:buckets"]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, created) = create_token(
        &w.h,
        &w.admin_cookie,
        &w.admin_id,
        &["read:inventory", "write:buckets"],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["scopes"],
        json!(["read:inventory", "write:buckets"])
    );
    let token = created["token"].as_str().unwrap().to_string();

    // Seed a group role via REST so list_buckets proves group_roles are exposed.
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let listed = mcp_tool(&w.h.app, &token, "list_buckets", json!({})).await;
    let listed = tool_text(&listed);
    assert!(listed["total"].as_i64().unwrap() >= 3, "{listed}");
    let bucket_b = listed["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert_eq!(bucket_b["roles"][0]["user_id"], w.bob_id.as_str());
    assert_eq!(bucket_b["group_roles"][0]["group_id"], w.group_a.as_str());
    assert_eq!(bucket_b["group_roles"][0]["name"], "Group A");
    assert_eq!(bucket_b["group_roles"][0]["role"], "viewer");

    // create_bucket via MCP, verified by REST read-back.
    let made = mcp_tool(
        &w.h.app,
        &token,
        "create_bucket",
        json!({ "name": "MCP Bucket", "parent_id": w.bucket_a }),
    )
    .await;
    let made = tool_text(&made);
    let new_id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["name"], "MCP Bucket");
    assert_eq!(made["parent_id"], w.bucket_a.as_str());
    assert_eq!(made["roles"].as_array().unwrap().len(), 0);
    assert_eq!(made["group_roles"].as_array().unwrap().len(), 0);
    let (_, _, rest_buckets) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    let rest_bucket = rest_buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == new_id.as_str())
        .expect("MCP-created bucket returned by REST");
    assert_eq!(rest_bucket["name"], "MCP Bucket");
    assert_eq!(rest_bucket["parent_id"], w.bucket_a.as_str());

    // update_bucket: rename and reparent, then clear_parent; both read back.
    let updated = mcp_tool(
        &w.h.app,
        &token,
        "update_bucket",
        json!({ "id": new_id, "name": "MCP Renamed", "parent_id": w.bucket_b }),
    )
    .await;
    let updated = tool_text(&updated);
    assert_eq!(updated["name"], "MCP Renamed");
    assert_eq!(updated["parent_id"], w.bucket_b.as_str());
    let cleared = mcp_tool(
        &w.h.app,
        &token,
        "update_bucket",
        json!({ "id": new_id, "clear_parent": true }),
    )
    .await;
    let cleared = tool_text(&cleared);
    assert_eq!(cleared["name"], "MCP Renamed");
    assert!(cleared["parent_id"].is_null(), "{cleared}");

    // set_device_bucket via MCP: response is the stored assignment, matching
    // REST GET and REST PUT equivalents.
    let moved = mcp_tool(
        &w.h.app,
        &token,
        "set_device_bucket",
        json!({ "site_id": w.site1, "device_id": "dev3", "bucket_id": new_id }),
    )
    .await;
    let moved = tool_text(&moved);
    assert_eq!(moved["site_id"], w.site1.as_str());
    assert_eq!(moved["device_id"], "dev3");
    assert_eq!(moved["bucket_id"], new_id.as_str());
    assert_eq!(moved["bucket_name"], "MCP Renamed");
    let (status, _, rest_read) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices/dev3/bucket", w.site1),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rest_read}");
    assert_eq!(rest_read["bucket_id"], new_id.as_str());
    assert_eq!(rest_read["bucket_name"], "MCP Renamed");
    let (status, _, rest_put) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/sites/{}/devices/dev3/bucket", w.site1),
        Some(&w.admin_cookie),
        Some(json!({ "bucket_id": w.bucket_b })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rest_put}");
    assert_eq!(rest_put["bucket_id"], w.bucket_b.as_str());
    assert_eq!(rest_put["bucket_name"], "Group B");
    let rest_put_moved = mcp_tool(
        &w.h.app,
        &token,
        "set_device_bucket",
        json!({ "site_id": w.site1, "device_id": "dev3", "bucket_id": new_id }),
    )
    .await;
    assert_eq!(tool_text(&rest_put_moved)["bucket_id"], new_id.as_str());

    // Scope enforcement: a write:dashboards token cannot call bucket write tools.
    let (status, dash_token) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{dash_token}");
    let dash_token = dash_token["token"].as_str().unwrap().to_string();
    let denied = mcp_tool(
        &w.h.app,
        &dash_token,
        "create_bucket",
        json!({ "name": "Should Not Exist" }),
    )
    .await;
    assert_eq!(denied["isError"], true, "{denied}");
    assert!(
        denied["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("missing required scope: write:buckets"),
        "{denied}"
    );

    // Admin-owner enforcement: a non-admin read token cannot list buckets.
    let (status, alice_read) =
        create_token(&w.h, &w.admin_cookie, &w.alice_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{alice_read}");
    let alice_read = alice_read["token"].as_str().unwrap().to_string();
    let denied_list = mcp_tool(&w.h.app, &alice_read, "list_buckets", json!({})).await;
    assert_eq!(denied_list["isError"], true, "{denied_list}");
    assert!(
        denied_list["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("admin token owner required"),
        "{denied_list}"
    );

    // Revocation: revoking the write:buckets token blocks the next MCP write.
    let (status, revocable) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:buckets"]).await;
    assert_eq!(status, StatusCode::CREATED, "{revocable}");
    let revocable_token = revocable["token"].as_str().unwrap().to_string();
    let revocable_id = revocable["id"].as_str().unwrap().to_string();
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/api-tokens/{revocable_id}"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let blocked = json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "tools/call",
        "params": { "name": "create_bucket", "arguments": { "name": "Revoked Write" } }
    });
    let (status, _, _) = call_bearer(&w.h.app, Some(&revocable_token), &blocked.to_string()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM buckets WHERE name = 'Revoked Write'")
            .fetch_optional(&w.h.pool)
            .await
            .unwrap();
    assert!(exists.is_none());

    // Live owner demotion inside the write transaction: even an unrevoked
    // write:buckets token whose owner is demoted cannot create a bucket.
    let (status, demotable) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:buckets"]).await;
    assert_eq!(status, StatusCode::CREATED, "{demotable}");
    let demoted_hash = auth::sha256_hex(demotable["token"].as_str().unwrap());
    sqlx::query("UPDATE users SET is_admin = 0 WHERE id = ?")
        .bind(&w.admin_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
    let state = AppState::new(
        w.h.pool.clone(),
        Config::for_tests(w.h._dir.path().join("x.db")),
    );
    let demoted_auth = castellan_core::dashboards::WriteAuth::token(
        &demoted_hash,
        castellan_core::api_tokens::SCOPE_WRITE_BUCKETS,
        true,
    );
    let err = castellan_core::routes::buckets::create_bucket_authorized(
        &state,
        &demoted_auth,
        "Demoted Write",
        None,
    )
    .await
    .expect_err("demoted token owner must not create buckets");
    assert!(
        matches!(err, castellan_core::error::AppError::Forbidden(_)),
        "{err:?}"
    );
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM buckets WHERE name = 'Demoted Write'")
            .fetch_optional(&w.h.pool)
            .await
            .unwrap();
    assert!(exists.is_none());
    sqlx::query("UPDATE users SET is_admin = 1 WHERE id = ?")
        .bind(&w.admin_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn mcp_bucket_role_tools_manage_direct_and_group_roles_with_readback() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    let (status, created) = create_token(
        &w.h,
        &w.admin_cookie,
        &w.admin_id,
        &["read:inventory", "write:buckets"],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();

    // Assign and change a direct user bucket role through MCP, then read it
    // back through both MCP and REST bucket listings.
    let assigned = mcp_tool(
        &w.h.app,
        &token,
        "set_bucket_user_role",
        json!({
            "bucket_id": w.bucket_b,
            "user_id": w.alice_id,
            "role": "viewer"
        }),
    )
    .await;
    let assigned = tool_text(&assigned);
    assert_eq!(assigned["bucket_id"], w.bucket_b.as_str());
    assert_eq!(assigned["user_id"], w.alice_id.as_str());
    assert_eq!(assigned["role"], "viewer");

    let changed = mcp_tool(
        &w.h.app,
        &token,
        "set_bucket_user_role",
        json!({
            "bucket_id": w.bucket_b,
            "user_id": w.alice_id,
            "role": "interacter"
        }),
    )
    .await;
    assert_eq!(tool_text(&changed)["role"], "interacter");

    let (status, _, rest) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    let bucket_b = rest["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert!(bucket_b["roles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["user_id"] == w.alice_id.as_str() && r["role"] == "interacter"));

    // Invalid roles are rejected without changing the stored assignment.
    let invalid = mcp_tool(
        &w.h.app,
        &token,
        "set_bucket_user_role",
        json!({
            "bucket_id": w.bucket_b,
            "user_id": w.alice_id,
            "role": "admin"
        }),
    )
    .await;
    assert_eq!(invalid["isError"], true, "{invalid}");

    // Remove the direct assignment via MCP and verify absence through list_buckets.
    let removed = mcp_tool(
        &w.h.app,
        &token,
        "remove_bucket_user_role",
        json!({ "bucket_id": w.bucket_b, "user_id": w.alice_id }),
    )
    .await;
    let removed = tool_text(&removed);
    assert_eq!(removed["removed"], true);
    let listed = tool_text(&mcp_tool(&w.h.app, &token, "list_buckets", json!({})).await);
    let bucket_b = listed["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert!(!bucket_b["roles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["user_id"] == w.alice_id.as_str()));

    // Assign, change, and remove a group bucket role through MCP with readback.
    let assigned = mcp_tool(
        &w.h.app,
        &token,
        "set_bucket_group_role",
        json!({
            "bucket_id": w.bucket_b,
            "group_id": w.group_a,
            "role": "viewer"
        }),
    )
    .await;
    let assigned = tool_text(&assigned);
    assert_eq!(assigned["bucket_id"], w.bucket_b.as_str());
    assert_eq!(assigned["group_id"], w.group_a.as_str());
    assert_eq!(assigned["role"], "viewer");

    let changed = mcp_tool(
        &w.h.app,
        &token,
        "set_bucket_group_role",
        json!({
            "bucket_id": w.bucket_b,
            "group_id": w.group_a,
            "role": "interacter"
        }),
    )
    .await;
    assert_eq!(tool_text(&changed)["role"], "interacter");
    let listed = tool_text(&mcp_tool(&w.h.app, &token, "list_buckets", json!({})).await);
    let bucket_b = listed["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert!(bucket_b["group_roles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["group_id"] == w.group_a.as_str() && r["role"] == "interacter"));

    let removed = mcp_tool(
        &w.h.app,
        &token,
        "remove_bucket_group_role",
        json!({ "bucket_id": w.bucket_b, "group_id": w.group_a }),
    )
    .await;
    assert_eq!(tool_text(&removed)["removed"], true);
    let listed = tool_text(&mcp_tool(&w.h.app, &token, "list_buckets", json!({})).await);
    let bucket_b = listed["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert!(!bucket_b["group_roles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["group_id"] == w.group_a.as_str()));

    // A write:dashboards token cannot call bucket role tools.
    let (status, dash_token) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["write:dashboards"]).await;
    assert_eq!(status, StatusCode::CREATED, "{dash_token}");
    let dash_token = dash_token["token"].as_str().unwrap().to_string();
    let denied = mcp_tool(
        &w.h.app,
        &dash_token,
        "set_bucket_group_role",
        json!({
            "bucket_id": w.bucket_b,
            "group_id": w.group_b,
            "role": "viewer"
        }),
    )
    .await;
    assert_eq!(denied["isError"], true, "{denied}");
}

#[tokio::test]
async fn bucket_group_roles_null_group_description_lists_via_rest_and_mcp() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Create a group with no description so groups.description is actually NULL.
    let (status, _, created) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/groups",
        Some(&w.admin_cookie),
        Some(json!({ "name": "Null Description Group" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert!(created["description"].is_null(), "{created}");
    let group_id = created["id"].as_str().unwrap().to_string();
    let stored_null: Option<i64> =
        sqlx::query_scalar("SELECT description IS NULL FROM groups WHERE id = ?")
            .bind(&group_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(stored_null, Some(1), "description must be stored as NULL");

    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &w.bucket_b, &group_id, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // REST bucket listing must serialize the nullable description and not fail.
    let (status, _, buckets) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{buckets}");
    let bucket_b = buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert_eq!(bucket_b["group_roles"][0]["group_id"], group_id.as_str());
    assert_eq!(bucket_b["group_roles"][0]["name"], "Null Description Group");
    assert!(
        bucket_b["group_roles"][0]["description"].is_null(),
        "{buckets}"
    );
    assert_eq!(bucket_b["group_roles"][0]["role"], "viewer");

    // MCP list_buckets uses the same view and must succeed with a NULL description.
    let (status, created_token) =
        create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
    assert_eq!(status, StatusCode::CREATED, "{created_token}");
    let token = created_token["token"].as_str().unwrap().to_string();
    let listed = mcp_tool(&w.h.app, &token, "list_buckets", json!({})).await;
    let listed = tool_text(&listed);
    let bucket_b = listed["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == w.bucket_b.as_str())
        .unwrap();
    assert_eq!(bucket_b["group_roles"][0]["group_id"], group_id.as_str());
    assert!(
        bucket_b["group_roles"][0]["description"].is_null(),
        "{listed}"
    );
    assert_eq!(bucket_b["group_roles"][0]["role"], "viewer");
}

#[tokio::test]
async fn bucket_group_roles_do_not_inherit_parent_child_and_delete_reads_back() {
    let _env = ENV_LOCK.lock().await;
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let w = setup_world().await;

    // Select Alice for dev3's camera so only bucket roles determine whether
    // dev3 is visible in this test.
    let (status, _, body) = call(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/sites/{}/cameras/camera.garage", w.site1),
        Some(&w.admin_cookie),
        Some(json!({ "outdoor": false, "selected_user_ids": [w.alice_id] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let parent = create_bucket(&w.h, &w.admin_cookie, "Group Parent", None).await;
    let child = create_bucket(&w.h, &w.admin_cookie, "Group Child", Some(&parent)).await;
    let (status, body) = set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev1", &parent).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = set_device_bucket(&w.h, &w.admin_cookie, &w.site1, "dev3", &child).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Remove Alice's direct role so only group roles can grant visibility.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/users/{}", w.bucket_a, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let alice_device_ids = || {
        let app = w.h.app.clone();
        let site = w.site1.clone();
        let cookie = w.alice_cookie.clone();
        async move {
            let (status, _, body) = call(
                &app,
                Method::GET,
                &format!("/api/v1/sites/{site}/devices"),
                Some(&cookie),
                None,
            )
            .await;
            if status == StatusCode::NOT_FOUND {
                return Vec::new();
            }
            assert_eq!(status, StatusCode::OK, "{body}");
            body["devices"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["device_id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };

    // Group role on the parent grants dev1 only; the child's dev3 is not inherited.
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &parent, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(alice_device_ids().await, vec!["dev1"]);

    // Moving the group role to the child grants dev3 only; the parent's dev1 is
    // not inherited upward either.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", parent, w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) =
        set_bucket_group_role(&w.h, &w.admin_cookie, &child, &w.group_a, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(alice_device_ids().await, vec!["dev3"]);

    // Delete the child group role and verify removal by read-back and device list.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/groups/{}", child, w.group_a),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, buckets) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/buckets",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{buckets}");
    let child_view = buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == child.as_str())
        .unwrap();
    assert!(
        child_view["group_roles"].as_array().unwrap().is_empty(),
        "{buckets}"
    );
    assert!(alice_device_ids().await.is_empty());
}
