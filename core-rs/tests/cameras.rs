//! End-to-end camera access tests: user kinds, per-camera selection, sync
//! resets, every read path and the permission-checked snapshot relay.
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
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;

const ADMIN_USER: &str = "owner";
const ADMIN_PASSWORD: &str = "correct horse battery staple";
const USER_PASSWORD: &str = "another long password 42";
const HA_TOKEN: &str = "ha-camera-test-token-81c2";
const LIVE_SECRET: &str = "ha-live-secret-token-4f2a";

struct CameraGate {
    arrived: Notify,
    release: Notify,
}

// --- mock Home Assistant ---------------------------------------------------

struct MockHa {
    token: String,
    states: Vec<Value>,
    entity_registry: Vec<Value>,
    device_registry: Vec<Value>,
    area_registry: Vec<Value>,
    floor_registry: Vec<Value>,
    camera_status: u16,
    camera_content_type: String,
    camera_body: Vec<u8>,
    camera_redirect: Option<String>,
    camera_gate: Option<Arc<CameraGate>>,
    state_gate: Option<Arc<CameraGate>>,
    states_gate: Option<Arc<CameraGate>>,
    history_gate: Option<Arc<CameraGate>>,
    camera_hits: usize,
    state_hits: Vec<String>,
    states_hits: usize,
    history_hits: usize,
    service_calls: Vec<Value>,
}

impl MockHa {
    fn new() -> Self {
        Self {
            token: HA_TOKEN.to_string(),
            states: vec![
                json!({ "entity_id": "camera.front", "state": "idle",
                    "attributes": {
                        "friendly_name": "Front Door Cam",
                        "access_token": LIVE_SECRET,
                        "entity_picture": format!("/api/camera_proxy/camera.front?token={LIVE_SECRET}"),
                        "supported_features": 0
                    },
                    "last_updated": "2026-12-22T10:00:00+00:00" }),
                json!({ "entity_id": "sensor.motion", "state": "on",
                    "attributes": { "friendly_name": "Front Motion" },
                    "last_updated": "2026-12-22T10:00:01+00:00" }),
                json!({ "entity_id": "switch.cam_light", "state": "off",
                    "attributes": { "friendly_name": "Camera Light" },
                    "last_updated": "2026-12-22T10:00:02+00:00" }),
                json!({ "entity_id": "light.hall", "state": "on",
                    "attributes": {
                        "friendly_name": "Kitchen Light",
                        "brightness": 180,
                        "access_token": LIVE_SECRET,
                        "entity_picture": format!("/api/camera_proxy/light.hall?token={LIVE_SECRET}")
                    },
                    "last_updated": "2026-12-22T10:00:03+00:00" }),
            ],
            entity_registry: vec![
                json!({ "entity_id": "camera.front", "device_id": "dev1" }),
                json!({ "entity_id": "sensor.motion", "device_id": "dev1" }),
                json!({ "entity_id": "switch.cam_light", "device_id": "dev1" }),
                json!({ "entity_id": "light.hall", "device_id": "dev2" }),
            ],
            device_registry: vec![
                json!({ "id": "dev1", "name": "Front Camera Device", "area_id": "hall" }),
                json!({ "id": "dev2", "name": "Kitchen Light", "area_id": "kitchen" }),
            ],
            area_registry: vec![
                json!({ "area_id": "hall", "name": "Hall", "floor_id": "ground" }),
                json!({ "area_id": "kitchen", "name": "Kitchen", "floor_id": "ground" }),
            ],
            floor_registry: vec![json!({ "floor_id": "ground", "name": "Ground floor" })],
            camera_status: 200,
            camera_content_type: "image/png".to_string(),
            camera_body: b"test-png-still-bytes".to_vec(),
            camera_redirect: None,
            camera_gate: None,
            state_gate: None,
            states_gate: None,
            history_gate: None,
            camera_hits: 0,
            state_hits: Vec::new(),
            states_hits: 0,
            history_hits: 0,
            service_calls: Vec::new(),
        }
    }

    fn remove_camera_state_only(&mut self) {
        self.states.retain(|s| s["entity_id"] != "camera.front");
    }

    fn remove_device(&mut self, device_id: &str) {
        self.device_registry.retain(|d| d["id"] != device_id);
    }

    fn restore_device(&mut self, device_id: &str, name: &str) {
        if !self.device_registry.iter().any(|d| d["id"] == device_id) {
            self.device_registry
                .push(json!({ "id": device_id, "name": name }));
        }
    }

    fn remove_camera(&mut self) {
        self.states.retain(|s| s["entity_id"] != "camera.front");
        self.entity_registry
            .retain(|e| e["entity_id"] != "camera.front");
    }

    fn restore_camera(&mut self, device_id: &str) {
        if !self.states.iter().any(|s| s["entity_id"] == "camera.front") {
            self.states.push(json!({
                "entity_id": "camera.front", "state": "idle",
                "attributes": { "friendly_name": "Front Door Cam" },
                "last_updated": "2026-12-22T10:00:00+00:00"
            }));
        }
        if !self
            .entity_registry
            .iter()
            .any(|e| e["entity_id"] == "camera.front")
        {
            self.entity_registry
                .push(json!({ "entity_id": "camera.front", "device_id": device_id }));
        }
        if !self.device_registry.iter().any(|d| d["id"] == device_id) {
            self.device_registry
                .push(json!({ "id": device_id, "name": "Replaced Camera Device" }));
        }
    }

    fn change_camera_device(&mut self, device_id: &str) {
        for entry in &mut self.entity_registry {
            if entry["entity_id"] == "camera.front" {
                entry["device_id"] = json!(device_id);
            }
        }
        if !self.device_registry.iter().any(|d| d["id"] == device_id) {
            self.device_registry
                .push(json!({ "id": device_id, "name": "Replaced Camera Device" }));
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
                let result = {
                    let m = mock.lock().unwrap();
                    match cmd {
                        "config/entity_registry/list" => json!(m.entity_registry.clone()),
                        "config/device_registry/list" => json!(m.device_registry.clone()),
                        "config/area_registry/list" => json!(m.area_registry.clone()),
                        "config/floor_registry/list" => json!(m.floor_registry.clone()),
                        _ => json!([]),
                    }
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

async fn config_handler(State(mock): State<Arc<Mutex<MockHa>>>, headers: HeaderMap) -> Response {
    let ok = {
        let m = mock.lock().unwrap();
        authorized(&headers, &m.token)
    };
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let body = json!({ "version": "2026.12.3", "location_name": "Camera Home" });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn states_handler(State(mock): State<Arc<Mutex<MockHa>>>, headers: HeaderMap) -> Response {
    let (ok, states, gate) = {
        let mut m = mock.lock().unwrap();
        let ok = authorized(&headers, &m.token);
        if ok {
            m.states_hits += 1;
        }
        (ok, json!(m.states.clone()), m.states_gate.clone())
    };
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(gate) = gate {
        gate.arrived.notify_one();
        gate.release.notified().await;
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(states.to_string()))
        .unwrap()
}

async fn state_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    AxumPath(entity_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let (ok, state, gate) = {
        let mut m = mock.lock().unwrap();
        let ok = authorized(&headers, &m.token);
        if ok {
            m.state_hits.push(entity_id.clone());
        }
        (
            ok,
            m.states
                .iter()
                .find(|s| s["entity_id"] == entity_id.as_str())
                .cloned(),
            m.state_gate.clone(),
        )
    };
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(gate) = gate {
        gate.arrived.notify_one();
        gate.release.notified().await;
    }
    match state {
        Some(state) => axum::Json(state).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn history_handler(State(mock): State<Arc<Mutex<MockHa>>>, headers: HeaderMap) -> Response {
    let (ok, gate) = {
        let mut m = mock.lock().unwrap();
        if authorized(&headers, &m.token) {
            m.history_hits += 1;
            (true, m.history_gate.clone())
        } else {
            (false, None)
        }
    };
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(gate) = gate {
        gate.arrived.notify_one();
        gate.release.notified().await;
    }
    axum::Json(json!([[
        { "state": "on", "last_changed": "2000-01-01T00:00:00+00:00" }
    ]]))
    .into_response()
}

async fn service_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    AxumPath((domain, service)): AxumPath<(String, String)>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    {
        let mut m = mock.lock().unwrap();
        if !authorized(&headers, &m.token) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        m.service_calls.push(json!({
            "domain": domain,
            "service": service,
            "body": body,
        }));
    }
    axum::Json(json!([])).into_response()
}

async fn camera_proxy_handler(
    State(mock): State<Arc<Mutex<MockHa>>>,
    AxumPath(entity_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let (ok, gate, status, content_type, body, redirect) = {
        let mut m = mock.lock().unwrap();
        let ok = authorized(&headers, &m.token) && entity_id == "camera.front";
        if ok {
            m.camera_hits += 1;
        }
        (
            ok,
            m.camera_gate.clone(),
            m.camera_status,
            m.camera_content_type.clone(),
            m.camera_body.clone(),
            m.camera_redirect.clone(),
        )
    };
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(gate) = gate {
        gate.arrived.notify_one();
        gate.release.notified().await;
    }
    if let Some(location) = redirect {
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, location)
            .body(Body::empty())
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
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
    let mock = Arc::new(Mutex::new(MockHa::new()));
    let app = Router::new()
        .route("/api/config", get(config_handler))
        .route("/api/states", get(states_handler))
        .route("/api/states/{entity_id}", get(state_handler))
        .route("/api/history/period/{start}", get(history_handler))
        .route("/api/services/{domain}/{service}", post(service_handler))
        .route("/api/camera_proxy/{entity_id}", get(camera_proxy_handler))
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
    state: AppState,
    _dir: TempDir,
}

async fn harness() -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = Config::for_tests(dir.path().join("castellan-cameras.db"));
    let pool = db::connect(&config.db_path).await.expect("db connect");
    let state = AppState::new(pool.clone(), config);
    let app = routes::router(state.clone());
    Harness {
        app,
        pool,
        state,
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
    let (status, headers, bytes) = call_bytes(app, method, path, cookie, body).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, headers, value)
}

async fn call_bytes(
    app: &Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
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
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

async fn call_bearer_raw(
    app: &Router,
    method: Method,
    path: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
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
    session_token(&headers)
}

async fn bootstrap_admin(h: &Harness) -> String {
    auth::bootstrap_admin(&h.pool, ADMIN_USER, ADMIN_PASSWORD)
        .await
        .expect("bootstrap");
    login(&h.app, ADMIN_USER, ADMIN_PASSWORD).await
}

async fn create_user_with_kind(
    h: &Harness,
    admin: &str,
    username: &str,
    kind: &str,
) -> (String, String) {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/users",
        Some(admin),
        Some(json!({
            "username": username,
            "password": USER_PASSWORD,
            "kind": kind
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create user failed: {body}");
    assert_eq!(body["kind"], json!(kind));
    let id = body["id"].as_str().unwrap().to_string();
    let cookie = login(&h.app, username, USER_PASSWORD).await;
    (id, cookie)
}

async fn patch_user(h: &Harness, admin: &str, user_id: &str, body: Value) -> (StatusCode, Value) {
    let (status, _, value) = call(
        &h.app,
        Method::PATCH,
        &format!("/api/v1/users/{user_id}"),
        Some(admin),
        Some(body),
    )
    .await;
    (status, value)
}

async fn create_bucket(h: &Harness, admin: &str, name: &str) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/buckets",
        Some(admin),
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn set_device_bucket(h: &Harness, admin: &str, site: &str, device: &str, bucket: &str) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/sites/{site}/devices/{device}/bucket"),
        Some(admin),
        Some(json!({ "bucket_id": bucket })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn set_bucket_role(h: &Harness, admin: &str, bucket: &str, user: &str, role: &str) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/buckets/{bucket}/users/{user}"),
        Some(admin),
        Some(json!({ "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn create_group(h: &Harness, admin: &str, name: &str) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/groups",
        Some(admin),
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn add_group_member(h: &Harness, admin: &str, group: &str, user: &str) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/groups/{group}/members/{user}"),
        Some(admin),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

async fn set_group_bucket_role(h: &Harness, admin: &str, bucket: &str, group: &str, role: &str) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/buckets/{bucket}/groups/{group}"),
        Some(admin),
        Some(json!({ "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn put_camera(
    h: &Harness,
    admin: &str,
    site: &str,
    entity_id: &str,
    outdoor: bool,
    selected: &[String],
) -> (StatusCode, Value) {
    let (status, _, body) = call(
        &h.app,
        Method::PUT,
        &format!("/api/v1/sites/{site}/cameras/{entity_id}"),
        Some(admin),
        Some(json!({ "outdoor": outdoor, "selected_user_ids": selected })),
    )
    .await;
    (status, body)
}

async fn create_token(h: &Harness, admin: &str, user_id: &str, scopes: &[&str]) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/api-tokens",
        Some(admin),
        Some(json!({
            "user_id": user_id,
            "name": "camera-test",
            "scopes": scopes
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["token"].as_str().unwrap().to_string()
}

async fn mcp_tool(app: &Router, token: &str, tool: &str, args: Value) -> Value {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let (status, _, bytes) =
        call_bearer_raw(app, Method::POST, "/mcp", Some(token), Some(payload)).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&bytes).expect("rpc response");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    serde_json::from_str(text).expect("tool json")
}

async fn create_public_dashboard(h: &Harness, admin: &str, name: &str, html: &str) -> String {
    let (status, _, body) = call(
        &h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(admin),
        Some(json!({
            "name": name,
            "html": html,
            "is_public": true,
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

struct World {
    h: Harness,
    mock: MockServer,
    admin_id: String,
    admin_cookie: String,
    site_id: String,
    bucket_id: String,
    alice_id: String,
    alice_cookie: String,
    child_id: String,
    child_cookie: String,
    guest_id: String,
    guest_cookie: String,
    bob_cookie: String,
}

async fn setup_world() -> World {
    let mock = start_mock().await;
    let h = harness().await;
    let admin_cookie = bootstrap_admin(&h).await;
    let (_, _, me) = call(
        &h.app,
        Method::GET,
        "/api/v1/auth/me",
        Some(&admin_cookie),
        None,
    )
    .await;
    let admin_id = me["id"].as_str().unwrap().to_string();

    let (status, _, site) = call(
        &h.app,
        Method::POST,
        "/api/v1/sites",
        Some(&admin_cookie),
        Some(json!({
            "name": "Camera Home",
            "url": mock.base_url(),
            "token": HA_TOKEN
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    assert_eq!(site["ok"], json!(true), "{site}");
    let site_id = site["id"].as_str().unwrap().to_string();

    let bucket_id = create_bucket(&h, &admin_cookie, "Family").await;
    set_device_bucket(&h, &admin_cookie, &site_id, "dev1", &bucket_id).await;
    set_device_bucket(&h, &admin_cookie, &site_id, "dev2", &bucket_id).await;

    let (alice_id, alice_cookie) = create_user_with_kind(&h, &admin_cookie, "alice", "adult").await;
    let (child_id, child_cookie) = create_user_with_kind(&h, &admin_cookie, "child", "adult").await;
    let (guest_id, guest_cookie) = create_user_with_kind(&h, &admin_cookie, "guest", "adult").await;
    let (bob_id, bob_cookie) = create_user_with_kind(&h, &admin_cookie, "bob", "adult").await;

    set_bucket_role(&h, &admin_cookie, &bucket_id, &alice_id, "viewer").await;
    set_bucket_role(&h, &admin_cookie, &bucket_id, &child_id, "interacter").await;
    set_bucket_role(&h, &admin_cookie, &bucket_id, &guest_id, "viewer").await;
    let group = create_group(&h, &admin_cookie, "Camera Watchers").await;
    add_group_member(&h, &admin_cookie, &group, &bob_id).await;
    set_group_bucket_role(&h, &admin_cookie, &bucket_id, &group, "interacter").await;

    // All four are adults now, so selecting child/guest succeeds. Their kind
    // changes afterwards leave the selection rows in place while rule 2 must
    // still deny indoor access.
    let selected = vec![alice_id.clone(), child_id.clone(), guest_id.clone()];
    let (status, body) = put_camera(
        &h,
        &admin_cookie,
        &site_id,
        "camera.front",
        false,
        &selected,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for (id, kind) in [(&child_id, "child"), (&guest_id, "guest")] {
        let (status, body) = patch_user(&h, &admin_cookie, id, json!({ "kind": kind })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["kind"], json!(kind));
    }

    World {
        h,
        mock,
        admin_id,
        admin_cookie,
        site_id,
        bucket_id,
        alice_id,
        alice_cookie,
        child_id,
        child_cookie,
        guest_id,
        guest_cookie,
        bob_cookie,
    }
}

// --- tests -----------------------------------------------------------------

#[tokio::test]
async fn child_and_guest_see_no_camera_name_on_any_read_path() {
    let w = setup_world().await;
    let site_prefix = format!("{}:", w.site_id);

    // REST entity listing: only the non-camera device remains visible to the
    // child; hidden camera entities are excluded from totals, search, domain
    // and area filters.
    let entities_path = format!("/api/v1/sites/{}/entities", w.site_id);
    let (status, _, entities) = call(
        &w.h.app,
        Method::GET,
        &entities_path,
        Some(&w.child_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{entities}");
    assert_eq!(entities["total"], 1, "{entities}");
    assert_eq!(entities["entities"][0]["entity_id"], "light.hall");
    for query in [
        "?domain=camera",
        "?q=front",
        "?q=camera",
        "?area_id=hall",
        "?q=motion",
        "?q=cam_light",
    ] {
        let (status, _, body) = call(
            &w.h.app,
            Method::GET,
            &format!("{entities_path}{query}"),
            Some(&w.child_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(body["total"], 0, "{query}: {body}");
    }

    // REST device listing: dev1 carries a camera the child may not see, so
    // neither dev1 nor any of its entities appear, including in search/totals.
    let devices_path = format!("/api/v1/sites/{}/devices", w.site_id);
    let (status, _, devices) = call(
        &w.h.app,
        Method::GET,
        &devices_path,
        Some(&w.child_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{devices}");
    assert_eq!(devices["total"], 1, "{devices}");
    assert_eq!(devices["devices"][0]["device_id"], "dev2");
    for query in [
        "?q=front",
        "?q=diff",
        "?q=motion",
        "?area_id=hall",
        "?bucket_id=00000000-0000-0000-0000-000000000001",
    ] {
        let (status, _, body) = call(
            &w.h.app,
            Method::GET,
            &format!("{devices_path}{query}"),
            Some(&w.child_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(body["total"], 0, "{query}: {body}");
    }

    // Areas/floors are scoped through the same visible devices.
    let (status, _, areas) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/areas", w.site_id),
        Some(&w.child_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{areas}");
    assert_eq!(areas["total_areas"], 1, "{areas}");
    assert_eq!(areas["areas"][0]["area_id"], "kitchen");
    assert_eq!(areas["total_floors"], 1, "{areas}");

    // Guest has the same indoor denial.
    let (_, _, guest_entities) = call(
        &w.h.app,
        Method::GET,
        &entities_path,
        Some(&w.guest_cookie),
        None,
    )
    .await;
    assert_eq!(guest_entities["total"], 1, "{guest_entities}");
    assert!(!guest_entities.to_string().contains("camera"));

    // Unselected admin still sees camera names/settings for management.
    let (status, _, admin_entities) = call(
        &w.h.app,
        Method::GET,
        &entities_path,
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admin_entities["total"], 4);
    assert!(admin_entities.to_string().contains("Front Door Cam"));

    // MCP reuses the same visibility helpers.
    let child_token = create_token(&w.h, &w.admin_cookie, &w.child_id, &["read:inventory"]).await;
    let mcp_devices = mcp_tool(
        &w.h.app,
        &child_token,
        "list_devices",
        json!({ "site_id": w.site_id }),
    )
    .await;
    assert_eq!(mcp_devices["total"], 1, "{mcp_devices}");
    assert_eq!(mcp_devices["devices"][0]["device_id"], "dev2");
    let mcp_entities = mcp_tool(
        &w.h.app,
        &child_token,
        "list_entities",
        json!({ "site_id": w.site_id }),
    )
    .await;
    assert_eq!(mcp_entities["total"], 1, "{mcp_entities}");
    assert_eq!(mcp_entities["entities"][0]["entity_id"], "light.hall");
    let mcp_search = mcp_tool(
        &w.h.app,
        &child_token,
        "list_entities",
        json!({ "site_id": w.site_id, "q": "front" }),
    )
    .await;
    assert_eq!(mcp_search["total"], 0, "{mcp_search}");

    // Public dashboard with live bindings, self-filling lists and history.
    let html = format!(
        r#"<h1>Cameras</h1>
        <span data-castellan-entity="{site_prefix}camera.front"></span>
        <span data-castellan-entity="{site_prefix}sensor.motion"></span>
        <span data-castellan-entity="{site_prefix}switch.cam_light"></span>
        <span data-castellan-entity="{site_prefix}light.hall"></span>
        <button data-castellan-entity="{site_prefix}switch.cam_light" data-castellan-action="toggle">L</button>
        <div data-castellan-widget="list" data-castellan-list="domain=camera"></div>
        <div data-castellan-widget="list" data-castellan-list="domain=switch"></div>
        <div data-castellan-widget="list" data-castellan-list="domain=light"></div>"#
    );
    let (status, _, dash) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/dashboards",
        Some(&w.admin_cookie),
        Some(json!({
            "name": "Camera board",
            "html": html,
            "is_public": true,
            "acknowledge_data_disclosure": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dash}");
    let dash_id = dash["id"].as_str().unwrap().to_string();

    let (status, _, live) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}/live"),
        Some(&w.child_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{live}");
    let live_entities = live["entities"].as_object().unwrap();
    assert_eq!(live_entities.len(), 1, "{live}");
    assert!(live_entities.contains_key(&format!("{site_prefix}light.hall")));
    assert_eq!(live["lists"]["domain=camera"]["total"], 0, "{live}");
    assert!(live["lists"]["domain=camera"]["items"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(live["lists"]["domain=switch"]["total"], 0, "{live}");
    assert_eq!(live["lists"]["domain=light"]["total"], 1, "{live}");

    // History for hidden camera entities is refused before contacting HA.
    let history_before = w.mock.mock.lock().unwrap().history_hits;
    for binding in [
        format!("{site_prefix}camera.front"),
        format!("{site_prefix}sensor.motion"),
    ] {
        let (status, _, body) = call(
            &w.h.app,
            Method::GET,
            &format!(
                "/api/v1/dashboards/{dash_id}/history?entity={}&range=24h",
                binding.replace(':', "%3A")
            ),
            Some(&w.child_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{binding}: {body}");
    }
    assert_eq!(w.mock.mock.lock().unwrap().history_hits, history_before);

    // A live action on an entity of the hidden camera device is refused in the
    // existing live re-authorization, even though the child has interacter on
    // the bucket. No HA service call is sent.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.child_cookie),
        Some(json!({ "entity_id": "switch.cam_light", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(w.mock.mock.lock().unwrap().service_calls.is_empty());

    // Bucket/group role only (bob) also gets no camera name anywhere.
    let (_, _, bob_entities) = call(
        &w.h.app,
        Method::GET,
        &entities_path,
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_eq!(bob_entities["total"], 1, "{bob_entities}");
    assert!(!bob_entities.to_string().contains("camera"));
}

#[tokio::test]
async fn snapshot_requires_selection_kind_and_active_session() {
    let w = setup_world().await;
    let snapshot_path = format!("/api/v1/sites/{}/cameras/camera.front/snapshot", w.site_id);

    let hit_count = || w.mock.mock.lock().unwrap().camera_hits;
    let assert_denied = |status: StatusCode, body: &[u8]| {
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{}",
            String::from_utf8_lossy(body)
        );
    };

    // Selected active adult (alice) gets the still with hardened headers.
    let before = hit_count();
    let (status, headers, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"test-png-still-bytes");
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(hit_count(), before + 1);

    // JPEG is also accepted.
    w.mock.mock.lock().unwrap().camera_content_type = "image/jpeg".to_string();
    w.mock.mock.lock().unwrap().camera_body = b"jpeg-bytes".to_vec();
    let (status, headers, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(bytes, b"jpeg-bytes");
    w.mock.mock.lock().unwrap().camera_content_type = "image/png".to_string();
    w.mock.mock.lock().unwrap().camera_body = b"test-png-still-bytes".to_vec();

    // Unsupported image type and redirects are rejected, never relayed.
    let before = hit_count();
    w.mock.mock.lock().unwrap().camera_content_type = "text/html".to_string();
    let (status, _, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_ne!(status, StatusCode::OK);
    assert!(!bytes.starts_with(b"test-png"));
    w.mock.mock.lock().unwrap().camera_content_type = "image/png".to_string();
    w.mock.mock.lock().unwrap().camera_redirect = Some(w.mock.base_url());
    let (status, _, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_ne!(status, StatusCode::OK);
    assert!(!bytes.starts_with(b"test-png"));
    w.mock.mock.lock().unwrap().camera_redirect = None;
    assert!(hit_count() >= before);

    // Child and guest have selection rows for this indoor camera, but their
    // kind changed after selection: still denied with no HA fetch.
    let before = hit_count();
    for cookie in [&w.child_cookie, &w.guest_cookie] {
        let (status, _, bytes) =
            call_bytes(&w.h.app, Method::GET, &snapshot_path, Some(cookie), None).await;
        assert_denied(status, &bytes);
    }
    // Unselected admin: no picture without selection.
    let (status, _, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_denied(status, &bytes);
    // Group/bucket role only (bob): never grants camera access.
    let (status, _, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.bob_cookie),
        None,
    )
    .await;
    assert_denied(status, &bytes);
    // Nonexistent camera is the same 404.
    let (status, _, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &format!(
            "/api/v1/sites/{}/cameras/camera.missing/snapshot",
            w.site_id
        ),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_denied(status, &bytes);
    assert_eq!(hit_count(), before, "denied requests must not call HA");

    // API token cannot reach the picture route.
    let admin_token = create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
    let before = hit_count();
    let (status, _, _) = call_bearer_raw(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // API token also cannot change camera access.
    let (status, _, _) = call_bearer_raw(
        &w.h.app,
        Method::PUT,
        &format!("/api/v1/sites/{}/cameras/camera.front", w.site_id),
        Some(&admin_token),
        Some(json!({ "outdoor": false, "selected_user_ids": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(hit_count(), before);

    // Revoked selection denies the next snapshot.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_denied(status, &bytes);
    // Permitted camera list is empty for everyone when nobody is selected,
    // including the unselected admin.
    for cookie in [&w.alice_cookie, &w.admin_cookie, &w.child_cookie] {
        let (status, _, body) = call(
            &w.h.app,
            Method::GET,
            "/api/v1/cameras/permitted",
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 0, "{body}");
    }
    // The admin management list still includes the camera and shows no
    // selections; non-admins cannot read it.
    let (status, _, all) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/cameras",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["total"], 1, "{all}");
    assert_eq!(all["cameras"][0]["entity_id"], "camera.front");
    assert_eq!(all["cameras"][0]["site_id"], w.site_id);
    assert_eq!(all["cameras"][0]["name"], "Front Door Cam");
    assert_eq!(all["cameras"][0]["outdoor"], false);
    assert_eq!(all["cameras"][0]["selected_user_ids"], json!([]));
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/cameras",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Selected permitted list includes the camera for alice.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        std::slice::from_ref(&w.alice_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, permitted) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/cameras/permitted",
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{permitted}");
    assert_eq!(permitted["total"], 1, "{permitted}");
    assert_eq!(permitted["cameras"][0]["entity_id"], "camera.front");
    // Admin still gets no permitted picture/list entry without selection.
    let (status, _, admin_permitted) = call(
        &w.h.app,
        Method::GET,
        "/api/v1/cameras/permitted",
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{admin_permitted}");
    assert_eq!(admin_permitted["total"], 0);

    // Deactivated user is rejected (existing session is revoked/inactive).
    let (status, body) = patch_user(
        &w.h,
        &w.admin_cookie,
        &w.alice_id,
        json!({ "is_active": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = hit_count();
    let (status, _, _) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(hit_count(), before);
}

#[tokio::test]
async fn camera_admin_validation_and_outdoor_rule() {
    let w = setup_world().await;
    // Unknown user id is rejected with 422.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        &["missing-user".to_string()],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Child and guest on an indoor camera are rejected even if previously
    // selected rows exist from before the kind change.
    for id in [&w.child_id, &w.guest_id] {
        let (status, body) = put_camera(
            &w.h,
            &w.admin_cookie,
            &w.site_id,
            "camera.front",
            false,
            std::slice::from_ref(id),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // Marking the camera outdoor allows selecting a child, and the child may
    // then fetch that outdoor still.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        std::slice::from_ref(&w.child_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outdoor"], true);
    assert_eq!(body["selected_user_ids"], json!([w.child_id]));
    let snapshot_path = format!("/api/v1/sites/{}/cameras/camera.front/snapshot", w.site_id);
    let (status, _, bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &snapshot_path,
        Some(&w.child_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"test-png-still-bytes");

    // Unknown camera is 404.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.missing",
        false,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Kind changes bump the security version and revoke the user's API tokens.
    let token = create_token(&w.h, &w.admin_cookie, &w.guest_id, &["read:inventory"]).await;
    let version_before: i64 = sqlx::query_scalar("SELECT security_version FROM users WHERE id = ?")
        .bind(&w.guest_id)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    let (status, body) = patch_user(
        &w.h,
        &w.admin_cookie,
        &w.guest_id,
        json!({ "kind": "adult" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "adult");
    let version_after: i64 = sqlx::query_scalar("SELECT security_version FROM users WHERE id = ?")
        .bind(&w.guest_id)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(version_after, version_before + 1);
    let (status, _, _) = mcp_tool_raw(&w.h.app, &token, "list_sites", json!({})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Invalid kind is rejected by create and update.
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/users",
        Some(&w.admin_cookie),
        Some(json!({
            "username": "weird",
            "password": USER_PASSWORD,
            "kind": "robot"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = patch_user(
        &w.h,
        &w.admin_cookie,
        &w.guest_id,
        json!({ "kind": "robot" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

async fn mcp_tool_raw(
    app: &Router,
    token: &str,
    tool: &str,
    args: Value,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    call_bearer_raw(app, Method::POST, "/mcp", Some(token), Some(payload)).await
}

#[tokio::test]
async fn snapshot_rechecks_permission_after_ha_fetch() {
    enum Revoke {
        Selection,
        Logout,
        PasswordReset,
    }

    for scenario in [Revoke::Selection, Revoke::Logout, Revoke::PasswordReset] {
        let w = setup_world().await;
        // Alice is selected from setup_world; make sure of it.
        let (status, body) = put_camera(
            &w.h,
            &w.admin_cookie,
            &w.site_id,
            "camera.front",
            false,
            std::slice::from_ref(&w.alice_id),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let gate = Arc::new(CameraGate {
            arrived: Notify::new(),
            release: Notify::new(),
        });
        w.mock.mock.lock().unwrap().camera_gate = Some(gate.clone());
        let app = w.h.app.clone();
        let cookie = w.alice_cookie.clone();
        let path = format!("/api/v1/sites/{}/cameras/camera.front/snapshot", w.site_id);
        let handle =
            tokio::spawn(
                async move { call_bytes(&app, Method::GET, &path, Some(&cookie), None).await },
            );
        gate.arrived.notified().await;
        match scenario {
            Revoke::Selection => {
                let (status, body) = put_camera(
                    &w.h,
                    &w.admin_cookie,
                    &w.site_id,
                    "camera.front",
                    false,
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            Revoke::Logout => {
                let (status, _, _) = call(
                    &w.h.app,
                    Method::POST,
                    "/api/v1/auth/logout",
                    Some(&w.alice_cookie),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT);
            }
            Revoke::PasswordReset => {
                // Self password change keeps the current session row but bumps
                // the account security version, exercising exact session +
                // security-version revalidation.
                let (status, _, body) = call(
                    &w.h.app,
                    Method::POST,
                    "/api/v1/auth/password",
                    Some(&w.alice_cookie),
                    Some(json!({
                        "current_password": USER_PASSWORD,
                        "new_password": "another long password 99"
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            }
        }
        gate.release.notify_one();
        let (status, _, bytes) = handle.await.expect("snapshot task");
        match scenario {
            Revoke::Selection => assert_eq!(status, StatusCode::NOT_FOUND),
            Revoke::Logout | Revoke::PasswordReset => {
                assert_eq!(status, StatusCode::UNAUTHORIZED)
            }
        }
        assert!(!bytes.starts_with(b"test-png"));
    }
}

#[tokio::test]
async fn sync_resets_camera_settings_and_clears_on_site_change() {
    let w = setup_world().await;
    // Select alice, mark outdoor, and verify settings before sync mutations.
    let selected = vec![w.alice_id.clone()];
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        &selected,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let cameras_after_sync = |pool: SqlitePool, site: String| async move {
        let row = sqlx::query(
            "SELECT device_id, outdoor FROM cameras WHERE site_id = ? AND entity_id = 'camera.front'",
        )
        .bind(&site)
        .fetch_optional(&pool)
        .await
        .unwrap();
        row
    };

    // Camera removed by sync: row, selection and outdoor flag disappear.
    w.mock.mock.lock().unwrap().remove_camera();
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let gone: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cameras WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(gone, 0);
    let selections_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ?")
            .bind(&w.site_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(selections_count, 0);
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Camera returns (same entity_id): starts indoor with nobody selected.
    w.mock.mock.lock().unwrap().restore_camera("dev1");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = cameras_after_sync(w.h.pool.clone(), w.site_id.clone())
        .await
        .expect("camera row returned");
    use sqlx::Row;
    assert_eq!(
        row.try_get::<Option<String>, _>("device_id").unwrap(),
        Some("dev1".to_string())
    );
    assert_eq!(row.try_get::<i64, _>("outdoor").unwrap(), 0);
    let selected_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(selected_count, 0);
    // Snapshot is denied after return until selected again.
    let (status, _, _) = call_bytes(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/cameras/camera.front/snapshot", w.site_id),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Device_id change resets selections and outdoor flag.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        &selected,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.mock.mock.lock().unwrap().change_camera_device("dev1b");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let row = cameras_after_sync(w.h.pool.clone(), w.site_id.clone())
        .await
        .expect("camera row after device change");
    assert_eq!(
        row.try_get::<Option<String>, _>("device_id").unwrap(),
        Some("dev1b".to_string())
    );
    assert_eq!(row.try_get::<i64, _>("outdoor").unwrap(), 0);
    let selected_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(selected_count, 0);

    // User deletion cascades camera selections.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        &selected,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/users/{}", w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let selected_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM camera_selected_users WHERE user_id = ?")
            .bind(&w.alice_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(selected_count, 0);

    // Changing the site URL clears inventory and camera settings.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        std::slice::from_ref(&w.child_id),
    )
    .await;
    // Child selection on outdoor camera succeeds; make it indoor-free reset by
    // changing URL, which must remove cameras and selections entirely.
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::PATCH,
        &format!("/api/v1/sites/{}", w.site_id),
        Some(&w.admin_cookie),
        Some(json!({ "url": format!("{}/other", w.mock.base_url()) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cameras: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cameras WHERE site_id = ?")
        .bind(&w.site_id)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(cameras, 0);
    let selections_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ?")
            .bind(&w.site_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(selections_count, 0);

    // Site deletion cascades anything remaining.
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/sites/{}", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cameras: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cameras WHERE site_id = ?")
        .bind(&w.site_id)
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(cameras, 0);
}

#[tokio::test]
async fn migration_0010_preserves_existing_database_fail_closed() {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use sqlx::Row;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pre-0010.db");
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(10));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::migrate!("./migrations")
        .run_to(9, &pool)
        .await
        .unwrap();
    let now = "2026-01-01T00:00:00Z";
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at) \
         VALUES ('u-adult', 'adult', 'x', 0, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES ('s1', 'Home', 'http://127.0.0.1:1', 'HA', ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO devices (site_id, device_id, name, bucket_id) \
         VALUES ('s1', 'dev1', 'Cam', '00000000-0000-0000-0000-000000000001'), \
                ('s1', 'dev2', 'Lamp', '00000000-0000-0000-0000-000000000001')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entities (site_id, entity_id, domain, device_id) \
         VALUES ('s1', 'camera.front', 'camera', 'dev1')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entities (site_id, entity_id, domain, device_id) \
         VALUES ('s1', 'light.hall', 'light', 'dev1'), \
                ('s1', 'light.lamp', 'light', 'dev2')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let upgraded = db::connect(&path).await.unwrap();
    let kind: String = sqlx::query_scalar("SELECT kind FROM users WHERE id = 'u-adult'")
        .fetch_one(&upgraded)
        .await
        .unwrap();
    assert_eq!(kind, "adult");
    let camera = sqlx::query(
        "SELECT device_id, outdoor FROM cameras WHERE site_id = 's1' AND entity_id = 'camera.front'",
    )
    .fetch_one(&upgraded)
    .await
    .unwrap();
    assert_eq!(
        camera.try_get::<Option<String>, _>("device_id").unwrap(),
        Some("dev1".to_string())
    );
    assert_eq!(camera.try_get::<i64, _>("outdoor").unwrap(), 0);
    let selected: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM camera_selected_users")
        .fetch_one(&upgraded)
        .await
        .unwrap();
    assert_eq!(selected, 0);
    let carries: Vec<(String, i64)> = sqlx::query_as(
        "SELECT device_id, carries_camera FROM devices WHERE site_id = 's1' ORDER BY device_id",
    )
    .fetch_all(&upgraded)
    .await
    .unwrap();
    assert_eq!(
        carries,
        vec![("dev1".to_string(), 1), ("dev2".to_string(), 1)],
        "all pre-existing devices must start unverified/camera-carrying until sync"
    );
}

#[tokio::test]
async fn live_data_never_emits_camera_tokens_or_entity_picture() {
    let w = setup_world().await;
    let site_prefix = format!("{}:", w.site_id);
    let html = format!(
        r#"<span data-castellan-entity="{site_prefix}camera.front"></span>
        <span data-castellan-entity="{site_prefix}light.hall"></span>
        <button data-castellan-entity="{site_prefix}light.hall" data-castellan-action="toggle">L</button>
        <div data-castellan-widget="list" data-castellan-list="domain=camera"></div>"#
    );
    let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Leak check", &html).await;

    // Selected adult alice: camera state is allowed but its attributes are an
    // explicit empty allowlist; every domain strips access_token/entity_picture.
    let (status, _, alice_live) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}/live"),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{alice_live}");
    let alice_text = alice_live.to_string();
    assert!(!alice_text.contains(LIVE_SECRET), "{alice_text}");
    assert!(!alice_text.contains("access_token"), "{alice_text}");
    assert!(!alice_text.contains("entity_picture"), "{alice_text}");
    let alice_camera = &alice_live["entities"][format!("{site_prefix}camera.front")];
    assert_eq!(alice_camera["friendly_name"], "Front Door Cam");
    assert_eq!(alice_camera["state"], "idle");
    assert_eq!(alice_camera["attributes"], json!({}));
    let alice_light = &alice_live["entities"][format!("{site_prefix}light.hall")];
    assert_eq!(alice_light["attributes"]["brightness"], 180);
    assert!(alice_light["attributes"].get("access_token").is_none());
    assert!(alice_light["attributes"].get("entity_picture").is_none());
    assert_eq!(alice_live["lists"]["domain=camera"]["total"], 1);
    assert!(!alice_live["lists"]["domain=camera"]
        .to_string()
        .contains(LIVE_SECRET));

    // Embedded HTML response uses the same live config and leaks nothing.
    let (status, _, html_bytes) = call_bytes(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}/html"),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rendered = String::from_utf8(html_bytes).unwrap();
    assert!(!rendered.contains(LIVE_SECRET), "{rendered}");
    assert!(!rendered.contains("access_token"), "{rendered}");
    assert!(!rendered.contains("entity_picture"), "{rendered}");

    // Unselected admin gets only the camera name in live config, never state,
    // attributes, timestamps or a live fetch result; no camera list item either.
    let (status, _, admin_live) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{dash_id}/live"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{admin_live}");
    let admin_text = admin_live.to_string();
    assert!(!admin_text.contains(LIVE_SECRET), "{admin_text}");
    assert!(!admin_text.contains("access_token"), "{admin_text}");
    assert!(!admin_text.contains("entity_picture"), "{admin_text}");
    let admin_camera = &admin_live["entities"][format!("{site_prefix}camera.front")];
    assert_eq!(admin_camera["friendly_name"], "Front Door Cam");
    assert!(admin_camera["state"].is_null(), "{admin_live}");
    assert_eq!(admin_camera["attributes"], json!({}));
    assert!(admin_camera["last_updated"].is_null());
    assert_eq!(admin_camera["live"], false);
    assert_eq!(admin_camera["can_control"], false);
    assert_eq!(admin_live["lists"]["domain=camera"]["total"], 0);

    // A camera-only dashboard for an unselected admin must not issue a live
    // states fetch at all.
    let camera_only = format!(r#"<span data-castellan-entity="{site_prefix}camera.front"></span>"#);
    let camera_only_id =
        create_public_dashboard(&w.h, &w.admin_cookie, "Camera only", &camera_only).await;
    let hits_before = w.mock.mock.lock().unwrap().states_hits;
    let (status, _, camera_only_live) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/dashboards/{camera_only_id}/live"),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{camera_only_live}");
    assert_eq!(
        w.mock.mock.lock().unwrap().states_hits,
        hits_before,
        "unselected camera binding alone must not fetch live states"
    );
    let only_camera = &camera_only_live["entities"][format!("{site_prefix}camera.front")];
    assert!(only_camera["state"].is_null(), "{camera_only_live}");
    assert_eq!(only_camera["attributes"], json!({}));
    assert_eq!(only_camera["live"], false);

    // Selected camera history works and contains no attribute tokens; the
    // unselected admin is denied camera history beyond the name.
    let (status, _, history) = call(
        &w.h.app,
        Method::GET,
        &format!(
            "/api/v1/dashboards/{dash_id}/history?entity={}&range=24h",
            format!("{site_prefix}camera.front").replace(':', "%3A")
        ),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert!(!history.to_string().contains(LIVE_SECRET));
    let (status, _, _) = call(
        &w.h.app,
        Method::GET,
        &format!(
            "/api/v1/dashboards/{dash_id}/history?entity={}&range=24h",
            format!("{site_prefix}camera.front").replace(':', "%3A")
        ),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Action read-back strips sensitive attributes for non-camera domains too.
    let (status, _, action) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.child_cookie),
        Some(json!({ "entity_id": "light.hall", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{action}");
    assert!(!action.to_string().contains(LIVE_SECRET), "{action}");
    assert!(action["attributes"].get("access_token").is_none());
    assert!(action["attributes"].get("entity_picture").is_none());
    assert_eq!(action["attributes"]["brightness"], 180);
}

#[tokio::test]
async fn absent_camera_device_clears_settings_and_is_hidden_for_everyone() {
    let w = setup_world().await;
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        std::slice::from_ref(&w.alice_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Device disappears from the HA device registry while the camera entity
    // remains in /api/states.
    w.mock.mock.lock().unwrap().remove_device("dev1");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    use sqlx::Row;
    let camera =
        sqlx::query("SELECT outdoor FROM cameras WHERE site_id = ? AND entity_id = 'camera.front'")
            .bind(&w.site_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(camera.try_get::<i64, _>("outdoor").unwrap(), 0);
    let selected_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(selected_count, 0);
    let device = sqlx::query(
        "SELECT absent, carries_camera FROM devices WHERE site_id = ? AND device_id = 'dev1'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(device.try_get::<i64, _>("absent").unwrap(), 1);
    assert_eq!(device.try_get::<i64, _>("carries_camera").unwrap(), 1);

    // Even if stale settings existed, presence is enforced the same way for
    // admin and non-admin live data, and snapshot fails closed.
    let now = auth::now_iso();
    sqlx::query("UPDATE cameras SET outdoor = 1 WHERE site_id = ? AND entity_id = 'camera.front'")
        .bind(&w.site_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO camera_selected_users (site_id, entity_id, user_id, added_at) \
         VALUES (?, 'camera.front', ?, ?)",
    )
    .bind(&w.site_id)
    .bind(&w.alice_id)
    .bind(&now)
    .execute(&w.h.pool)
    .await
    .unwrap();

    let site_prefix = format!("{}:", w.site_id);
    let html = format!(r#"<span data-castellan-entity="{site_prefix}camera.front"></span>"#);
    let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Absent camera", &html).await;
    for cookie in [&w.alice_cookie, &w.admin_cookie] {
        let (status, _, live) = call(
            &w.h.app,
            Method::GET,
            &format!("/api/v1/dashboards/{dash_id}/live"),
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{live}");
        assert!(
            live["entities"].as_object().unwrap().is_empty(),
            "absent device camera must be omitted for everyone: {live}"
        );
    }
    let (status, _, _) = call_bytes(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/cameras/camera.front/snapshot", w.site_id),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn camera_missing_from_states_keeps_device_protected() {
    let w = setup_world().await;
    // Alice has bucket viewer on the family bucket and was selected for the
    // camera; remove only the camera from /api/states while keeping it in the
    // HA entity registry.
    w.mock.mock.lock().unwrap().remove_camera_state_only();
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    use sqlx::Row;
    let device =
        sqlx::query("SELECT carries_camera FROM devices WHERE site_id = ? AND device_id = 'dev1'")
            .bind(&w.site_id)
            .fetch_one(&w.h.pool)
            .await
            .unwrap();
    assert_eq!(device.try_get::<i64, _>("carries_camera").unwrap(), 1);
    let camera_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cameras WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(camera_rows, 0, "selection row must be cleared with camera");
    let selected_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(selected_count, 0);

    // The device still carries a camera (from the registry), so its name,
    // sensor and switch stay hidden from non-admins without a permitted camera.
    let (_, _, devices) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site_id),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(devices["total"], 1, "{devices}");
    assert_eq!(devices["devices"][0]["device_id"], "dev2");
    let (_, _, entities) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/entities", w.site_id),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(entities["total"], 1, "{entities}");
    assert_eq!(entities["entities"][0]["entity_id"], "light.hall");
    for query in ["?q=front", "?q=motion", "?q=cam_light", "?q=camera"] {
        let (_, _, body) = call(
            &w.h.app,
            Method::GET,
            &format!("/api/v1/sites/{}/entities{query}", w.site_id),
            Some(&w.alice_cookie),
            None,
        )
        .await;
        assert_eq!(body["total"], 0, "{query}: {body}");
    }
    // Actions on the hidden camera device are refused for the child too
    // (interacter on the bucket, but no permitted camera on the device).
    let site_prefix = format!("{}:", w.site_id);
    let html = format!(
        r#"<button data-castellan-entity="{site_prefix}switch.cam_light" data-castellan-action="toggle">L</button>"#
    );
    let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Missing camera", &html).await;
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/dashboards/{dash_id}/actions"),
        Some(&w.child_cookie),
        Some(json!({ "entity_id": "switch.cam_light", "action": "toggle" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(w.mock.mock.lock().unwrap().service_calls.is_empty());

    // Restoring the camera state does not restore old selections; only after
    // an explicit new selection does the device become visible again.
    w.mock.mock.lock().unwrap().restore_camera("dev1");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, still_hidden) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site_id),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(still_hidden["total"], 1, "{still_hidden}");
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        std::slice::from_ref(&w.alice_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, visible) = call(
        &w.h.app,
        Method::GET,
        &format!("/api/v1/sites/{}/devices", w.site_id),
        Some(&w.alice_cookie),
        None,
    )
    .await;
    assert_eq!(visible["total"], 2, "{visible}");
}

#[tokio::test]
async fn live_snapshot_rechecks_visibility_after_ha_fetch() {
    enum Change {
        Kind,
        Role,
    }
    for change in [Change::Kind, Change::Role] {
        let w = setup_world().await;
        let site_prefix = format!("{}:", w.site_id);
        let binding = match change {
            Change::Kind => format!("{site_prefix}camera.front"),
            Change::Role => format!("{site_prefix}light.hall"),
        };
        let html = format!(r#"<span data-castellan-entity="{binding}"></span>"#);
        let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Recheck live", &html).await;
        let gate = Arc::new(CameraGate {
            arrived: Notify::new(),
            release: Notify::new(),
        });
        w.mock.mock.lock().unwrap().states_gate = Some(gate.clone());
        let app = w.h.app.clone();
        let cookie = w.alice_cookie.clone();
        let path = format!("/api/v1/dashboards/{dash_id}/live");
        let handle =
            tokio::spawn(async move { call(&app, Method::GET, &path, Some(&cookie), None).await });
        gate.arrived.notified().await;
        match change {
            Change::Kind => {
                let (status, body) = patch_user(
                    &w.h,
                    &w.admin_cookie,
                    &w.alice_id,
                    json!({ "kind": "child" }),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            Change::Role => {
                let (status, _, _) = call(
                    &w.h.app,
                    Method::DELETE,
                    &format!("/api/v1/buckets/{}/users/{}", w.bucket_id, w.alice_id),
                    Some(&w.admin_cookie),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT);
            }
        }
        gate.release.notify_one();
        let (status, _, live) = handle.await.expect("live task");
        match change {
            Change::Kind => {
                // Kind change bumps the account security version, so the exact
                // session revalidation rejects the stale in-flight request.
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{live}");
            }
            Change::Role => {
                assert_eq!(status, StatusCode::OK, "{live}");
                assert!(
                    live["entities"].as_object().unwrap().is_empty(),
                    "in-flight permission change must remove the entry: {live}"
                );
            }
        }
    }
}

#[tokio::test]
async fn lists_recheck_visibility_after_ha_fetch() {
    let w = setup_world().await;
    let html = r#"<div data-castellan-widget="list" data-castellan-list="domain=camera"></div>
        <div data-castellan-widget="list" data-castellan-list="domain=light"></div>"#;
    let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Recheck lists", html).await;
    let gate = Arc::new(CameraGate {
        arrived: Notify::new(),
        release: Notify::new(),
    });
    w.mock.mock.lock().unwrap().states_gate = Some(gate.clone());
    let app = w.h.app.clone();
    let cookie = w.alice_cookie.clone();
    let path = format!("/api/v1/dashboards/{dash_id}/live");
    let handle =
        tokio::spawn(async move { call(&app, Method::GET, &path, Some(&cookie), None).await });
    gate.arrived.notified().await;
    // While the slow /api/states fetch is in flight, revoke alice's camera
    // selection and bucket role (neither bumps the security version).
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = call(
        &w.h.app,
        Method::DELETE,
        &format!("/api/v1/buckets/{}/users/{}", w.bucket_id, w.alice_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    gate.release.notify_one();
    let (status, _, live) = handle.await.expect("lists task");
    assert_eq!(status, StatusCode::OK, "{live}");
    assert_eq!(live["lists"]["domain=camera"]["total"], 0, "{live}");
    assert_eq!(live["lists"]["domain=light"]["total"], 0, "{live}");
}

#[tokio::test]
async fn camera_grants_rejected_when_device_absent_or_missing_and_cleared_on_return() {
    let w = setup_world().await;
    let selected = std::slice::from_ref(&w.alice_id);
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        selected,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Device marked absent by sync: PUT granting access is rejected, and
    // existing settings were cleared.
    w.mock.mock.lock().unwrap().remove_device("dev1");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        selected,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Stale settings written while absent must be cleared when the device
    // returns, before presence is restored for this sync.
    let now = auth::now_iso();
    sqlx::query(
        "INSERT INTO camera_selected_users (site_id, entity_id, user_id, added_at) \
         VALUES (?, 'camera.front', ?, ?)",
    )
    .bind(&w.site_id)
    .bind(&w.alice_id)
    .bind(&now)
    .execute(&w.h.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE cameras SET outdoor = 1 WHERE site_id = ? AND entity_id = 'camera.front'")
        .bind(&w.site_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
    w.mock
        .mock
        .lock()
        .unwrap()
        .restore_device("dev1", "Front Camera Device");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let (outdoor, present): (i64, i64) = sqlx::query_as(
        "SELECT c.outdoor, d.absent FROM cameras c \
         JOIN devices d ON d.site_id = c.site_id AND d.device_id = c.device_id \
         WHERE c.site_id = ? AND c.entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(
        (outdoor, present),
        (0, 0),
        "returning device clears settings"
    );
    let selected_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(selected_count, 0);

    // Camera whose associated device row is missing is also rejected; on its
    // return as a new row stale settings are cleared too.
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        selected,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query("DELETE FROM devices WHERE site_id = ? AND device_id = 'dev1'")
        .bind(&w.site_id)
        .execute(&w.h.pool)
        .await
        .unwrap();
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        selected,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        &format!("/api/v1/sites/{}/sync", w.site_id),
        Some(&w.admin_cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (outdoor, present): (i64, i64) = sqlx::query_as(
        "SELECT c.outdoor, d.absent FROM cameras c \
         JOIN devices d ON d.site_id = c.site_id AND d.device_id = c.device_id \
         WHERE c.site_id = ? AND c.entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(
        (outdoor, present),
        (0, 0),
        "stale settings cleared when missing device returns"
    );
    let selected_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM camera_selected_users WHERE site_id = ? AND entity_id = 'camera.front'",
    )
    .bind(&w.site_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    assert_eq!(selected_count, 0);
}

#[tokio::test]
async fn entity_listings_redact_unselected_admin_camera_state() {
    let w = setup_world().await;
    let path = format!("/api/v1/sites/{}/entities?domain=camera", w.site_id);

    // REST listing: unselected admin sees the camera name but no state or
    // last_updated; a selected adult sees full state metadata.
    let (status, _, admin_entities) =
        call(&w.h.app, Method::GET, &path, Some(&w.admin_cookie), None).await;
    assert_eq!(status, StatusCode::OK, "{admin_entities}");
    assert_eq!(admin_entities["total"], 1, "{admin_entities}");
    let admin_camera = &admin_entities["entities"][0];
    assert_eq!(admin_camera["entity_id"], "camera.front");
    assert_eq!(admin_camera["friendly_name"], "Front Door Cam");
    assert!(admin_camera["state"].is_null(), "{admin_entities}");
    assert!(admin_camera["last_updated"].is_null(), "{admin_entities}");

    let (status, _, alice_entities) =
        call(&w.h.app, Method::GET, &path, Some(&w.alice_cookie), None).await;
    assert_eq!(status, StatusCode::OK, "{alice_entities}");
    assert_eq!(alice_entities["entities"][0]["state"], "idle");
    assert!(alice_entities["entities"][0]["last_updated"].is_string());

    // MCP list_entities uses the same redaction.
    let token = create_token(&w.h, &w.admin_cookie, &w.admin_id, &["read:inventory"]).await;
    let mcp = mcp_tool(
        &w.h.app,
        &token,
        "list_entities",
        json!({ "site_id": w.site_id, "domain": "camera" }),
    )
    .await;
    assert_eq!(mcp["total"], 1, "{mcp}");
    let mcp_camera = &mcp["entities"][0];
    assert_eq!(mcp_camera["friendly_name"], "Front Door Cam");
    assert!(mcp_camera["state"].is_null(), "{mcp}");
    assert!(mcp_camera["last_updated"].is_null(), "{mcp}");
}

async fn create_second_admin(w: &World) -> (String, String) {
    let (status, _, body) = call(
        &w.h.app,
        Method::POST,
        "/api/v1/users",
        Some(&w.admin_cookie),
        Some(json!({
            "username": "secondadmin",
            "password": USER_PASSWORD,
            "is_admin": true,
            "kind": "adult"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let cookie = login(&w.h.app, "secondadmin", USER_PASSWORD).await;
    (id, cookie)
}

#[tokio::test]
async fn mixed_dashboard_reads_revalidate_session_after_all_outbound_reads() {
    let dashboard_html = |site: &str| {
        format!(
            r#"<span data-castellan-entity="{site}:light.hall"></span>
            <div data-castellan-widget="list" data-castellan-list="domain=light"></div>"#
        )
    };

    // Global /live: logout while the binding fetch is in flight; the list
    // fetch still completes before revalidation rejects the whole response.
    {
        let w = setup_world().await;
        let html = dashboard_html(&w.site_id);
        let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Mixed logout", &html).await;
        let states_gate = Arc::new(CameraGate {
            arrived: Notify::new(),
            release: Notify::new(),
        });
        w.mock.mock.lock().unwrap().states_gate = Some(states_gate.clone());
        let app = w.h.app.clone();
        let cookie = w.alice_cookie.clone();
        let path = format!("/api/v1/dashboards/{dash_id}/live");
        let handle =
            tokio::spawn(async move { call(&app, Method::GET, &path, Some(&cookie), None).await });
        states_gate.arrived.notified().await;
        let (status, _, _) = call(
            &w.h.app,
            Method::POST,
            "/api/v1/auth/logout",
            Some(&w.alice_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        states_gate.release.notify_one();
        states_gate.arrived.notified().await;
        states_gate.release.notify_one();
        let (status, _, body) = handle.await.expect("live task");
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(!body.to_string().contains("Kitchen Light"));
    }

    // Embedded /html: password reset bumps the security version while reads
    // are in flight; both binding and list fetches complete before 401.
    {
        let w = setup_world().await;
        let html = dashboard_html(&w.site_id);
        let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Mixed password", &html).await;
        let states_gate = Arc::new(CameraGate {
            arrived: Notify::new(),
            release: Notify::new(),
        });
        w.mock.mock.lock().unwrap().states_gate = Some(states_gate.clone());
        let app = w.h.app.clone();
        let cookie = w.alice_cookie.clone();
        let path = format!("/api/v1/dashboards/{dash_id}/html");
        let handle =
            tokio::spawn(
                async move { call_bytes(&app, Method::GET, &path, Some(&cookie), None).await },
            );
        states_gate.arrived.notified().await;
        let (status, _, body) = call(
            &w.h.app,
            Method::POST,
            "/api/v1/auth/password",
            Some(&w.alice_cookie),
            Some(json!({
                "current_password": USER_PASSWORD,
                "new_password": "another long password 99"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        states_gate.release.notify_one();
        states_gate.arrived.notified().await;
        states_gate.release.notify_one();
        let (status, _, bytes) = handle.await.expect("html task");
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!String::from_utf8_lossy(&bytes).contains("Kitchen Light"));
    }

    // Global /live: admin demoted while reads are in flight.
    {
        let w = setup_world().await;
        let (admin2_id, admin2_cookie) = create_second_admin(&w).await;
        let html = dashboard_html(&w.site_id);
        let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Mixed demote", &html).await;
        let states_gate = Arc::new(CameraGate {
            arrived: Notify::new(),
            release: Notify::new(),
        });
        w.mock.mock.lock().unwrap().states_gate = Some(states_gate.clone());
        let app = w.h.app.clone();
        let cookie = admin2_cookie.clone();
        let path = format!("/api/v1/dashboards/{dash_id}/live");
        let handle =
            tokio::spawn(async move { call(&app, Method::GET, &path, Some(&cookie), None).await });
        states_gate.arrived.notified().await;
        let (status, body) = patch_user(
            &w.h,
            &w.admin_cookie,
            &admin2_id,
            json!({ "is_admin": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        states_gate.release.notify_one();
        states_gate.arrived.notified().await;
        states_gate.release.notify_one();
        let (status, _, body) = handle.await.expect("demote task");
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
}

#[tokio::test]
async fn legacy_live_reloads_non_session_principal_after_fetch() {
    let w = setup_world().await;
    let (admin2_id, _admin2_cookie) = create_second_admin(&w).await;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM users WHERE id = ?",
        castellan_core::models::USER_COLUMNS
    )))
    .bind(&admin2_id)
    .fetch_one(&w.h.pool)
    .await
    .unwrap();
    let stale_admin = castellan_core::models::UserView::from_row(&row).expect("user view");
    assert!(stale_admin.is_admin);

    // Legacy live_config resolves bindings against the explicit site_id, so
    // the legacy HTML uses the unqualified entity id.
    let html = r#"<span data-castellan-entity="light.hall"></span>"#.to_string();
    let gate = Arc::new(CameraGate {
        arrived: Notify::new(),
        release: Notify::new(),
    });
    w.mock.mock.lock().unwrap().states_gate = Some(gate.clone());
    let state = w.h.state.clone();
    let site = w.site_id.clone();
    let user = stale_admin.clone();
    let html_for_task = html.clone();
    let handle = tokio::spawn(async move {
        castellan_core::live::live_config(&state, &site, &user, &html_for_task).await
    });
    gate.arrived.notified().await;
    let (status, body) = patch_user(
        &w.h,
        &w.admin_cookie,
        &admin2_id,
        json!({ "is_admin": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gate.release.notify_one();
    let config = handle
        .await
        .expect("legacy live task")
        .expect("live config");
    assert!(
        config["entities"].as_object().unwrap().is_empty(),
        "non-session principal must be reloaded and filtered after fetch: {config}"
    );
}

#[tokio::test]
async fn history_revalidates_session_and_permission_after_ha_fetch() {
    enum Change {
        Selection,
        Logout,
    }
    for change in [Change::Selection, Change::Logout] {
        let w = setup_world().await;
        let site_prefix = format!("{}:", w.site_id);
        let html = format!(r#"<span data-castellan-entity="{site_prefix}camera.front"></span>"#);
        let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "History gate", &html).await;
        let gate = Arc::new(CameraGate {
            arrived: Notify::new(),
            release: Notify::new(),
        });
        w.mock.mock.lock().unwrap().history_gate = Some(gate.clone());
        let app = w.h.app.clone();
        let cookie = w.alice_cookie.clone();
        let path = format!(
            "/api/v1/dashboards/{dash_id}/history?entity={}&range=24h",
            format!("{site_prefix}camera.front").replace(':', "%3A")
        );
        let handle =
            tokio::spawn(async move { call(&app, Method::GET, &path, Some(&cookie), None).await });
        gate.arrived.notified().await;
        match change {
            Change::Selection => {
                let (status, body) = put_camera(
                    &w.h,
                    &w.admin_cookie,
                    &w.site_id,
                    "camera.front",
                    false,
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            Change::Logout => {
                let (status, _, _) = call(
                    &w.h.app,
                    Method::POST,
                    "/api/v1/auth/logout",
                    Some(&w.alice_cookie),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT);
            }
        }
        gate.release.notify_one();
        let (status, _, body) = handle.await.expect("history task");
        match change {
            Change::Selection => assert_eq!(status, StatusCode::FORBIDDEN, "{body}"),
            Change::Logout => assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}"),
        }
    }
}

#[tokio::test]
async fn replaced_camera_under_the_same_entity_id_loses_access() {
    let w = setup_world().await;
    let identify = |unique: &str| {
        for entry in &mut w.mock.mock.lock().unwrap().entity_registry {
            if entry["entity_id"] == "camera.front" {
                entry["id"] = json!("reg1");
                entry["platform"] = json!("onvif");
                entry["unique_id"] = json!(unique);
            }
        }
    };
    let path = format!("/api/v1/sites/{}/sync", w.site_id);
    let sync = || call(&w.h.app, Method::POST, &path, Some(&w.admin_cookie), None);
    let selections = || {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM camera_selected_users")
            .fetch_one(&w.h.pool)
    };

    identify("serial-old");
    assert_eq!(sync().await.0, StatusCode::OK);
    let selected = vec![w.alice_id.clone()];
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        true,
        &selected,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(sync().await.0, StatusCode::OK);
    assert_eq!(selections().await.unwrap(), 1, "same camera keeps access");

    identify("serial-new");
    assert_eq!(sync().await.0, StatusCode::OK);
    assert_eq!(selections().await.unwrap(), 0);
    let outdoor: i64 = sqlx::query_scalar("SELECT outdoor FROM cameras")
        .fetch_one(&w.h.pool)
        .await
        .unwrap();
    assert_eq!(outdoor, 0);
}

#[tokio::test]
async fn action_read_back_rechecks_access() {
    let w = setup_world().await;
    set_bucket_role(
        &w.h,
        &w.admin_cookie,
        &w.bucket_id,
        &w.alice_id,
        "interacter",
    )
    .await;
    let html = format!(
        r#"<button data-castellan-entity="{}:switch.cam_light" data-castellan-action="toggle">L</button>"#,
        w.site_id
    );
    let dash_id = create_public_dashboard(&w.h, &w.admin_cookie, "Read back", &html).await;
    let gate = Arc::new(CameraGate {
        arrived: Notify::new(),
        release: Notify::new(),
    });
    w.mock.mock.lock().unwrap().state_gate = Some(gate.clone());
    let app = w.h.app.clone();
    let cookie = w.alice_cookie.clone();
    let path = format!("/api/v1/dashboards/{dash_id}/actions");
    let body = json!({ "site_id": w.site_id, "entity_id": "switch.cam_light", "action": "toggle" });
    let handle =
        tokio::spawn(
            async move { call(&app, Method::POST, &path, Some(&cookie), Some(body)).await },
        );
    gate.arrived.notified().await;
    let (status, body) = put_camera(
        &w.h,
        &w.admin_cookie,
        &w.site_id,
        "camera.front",
        false,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gate.release.notify_one();
    let (status, _, body) = handle.await.expect("action task");
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.get("state").is_none(), "{body}");
}
