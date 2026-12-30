//! Deterministic mock tests for global live dashboard fetch concurrency and
//! bounded admission. The mock Home Assistant blocks every state response on a
//! release signal so saturation and cancellation are observed without relying
//! on timing races. Source-available, All Rights Reserved (see LICENSE).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use castellan_core::config::Config;
use castellan_core::db;
use castellan_core::error::AppError;
use castellan_core::live::live_config;
use castellan_core::models::UserView;
use castellan_core::state::{AppState, MAX_CONCURRENT_LIVE_FETCHES, MAX_CONCURRENT_LIVE_REQUESTS};
use serde_json::json;
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::sync::watch;

const ENV_NAME: &str = "TEST_LIVE_LIMIT_HA_TOKEN";
const HA_TOKEN: &str = "live-limit-test-token";
const SITE_ID: &str = "limit-site";
const ADMIN_ID: &str = "limit-admin";
const VIEWER_ID: &str = "limit-viewer";
const BUCKET_ID: &str = "limit-bucket";

static SET_ENV: Once = Once::new();

// --- gated mock Home Assistant ---------------------------------------------

struct MockHa {
    token: String,
    total_fetches: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    arrived: tokio::sync::Notify,
    release_tx: watch::Sender<bool>,
}

impl MockHa {
    fn total_fetches(&self) -> usize {
        self.total_fetches.load(Ordering::SeqCst)
    }

    fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    fn release_all(&self) {
        self.release_tx.send_replace(true);
    }
}

async fn state_handler(
    State(mock): State<Arc<MockHa>>,
    Path(entity_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &mock) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    mock.total_fetches.fetch_add(1, Ordering::SeqCst);
    let current = mock.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    mock.max_in_flight.fetch_max(current, Ordering::SeqCst);
    mock.arrived.notify_waiters();
    // Hold the response until the test releases the mock. If the client
    // request is cancelled this handler is simply abandoned with the server.
    let mut rx = mock.release_tx.subscribe();
    let _ = rx.wait_for(|released| *released).await;
    mock.in_flight.fetch_sub(1, Ordering::SeqCst);
    Json(json!({
        "entity_id": entity_id,
        "state": "on",
        "attributes": { "friendly_name": entity_id },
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

/// Wait until `ready` holds, using the mock's arrival notification rather than
/// sleeps. `Notified::enable` registers before the predicate check so no wakeup
/// can be lost between the check and the await.
async fn wait_until(mock: &MockHa, mut ready: impl FnMut() -> bool) {
    loop {
        let notified = mock.arrived.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if ready() {
            return;
        }
        notified.await;
    }
}

async fn wait_for_in_flight(mock: &MockHa, target: usize) {
    wait_until(mock, || mock.in_flight() >= target).await;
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
    let (release_tx, _release_rx) = watch::channel(false);
    let mock = Arc::new(MockHa {
        token: HA_TOKEN.to_string(),
        total_fetches: AtomicUsize::new(0),
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
        arrived: tokio::sync::Notify::new(),
        release_tx,
    });
    let app = Router::new()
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
    admin: UserView,
    viewer: UserView,
    _dir: TempDir,
}

impl Fixture {
    fn html(ids: &[String]) -> String {
        ids.iter()
            .map(|id| format!("<span data-castellan-entity=\"{id}\"></span>"))
            .collect()
    }

    fn entity_ids(prefix: &str, count: usize) -> Vec<String> {
        (0..count).map(|n| format!("sensor.{prefix}{n}")).collect()
    }
}

async fn load_user(pool: &SqlitePool, id: &str) -> UserView {
    let row = sqlx::query(
        "SELECT id, username, display_name, is_admin, is_active, kind, created_at, updated_at, last_login_at \
         FROM users WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("load user");
    UserView::from_row(&row).expect("user view")
}

async fn insert_entity(pool: &SqlitePool, entity_id: &str, device_id: Option<&str>) {
    let domain = entity_id
        .split_once('.')
        .map(|(d, _)| d)
        .unwrap_or("sensor");
    let friendly = entity_id.to_string();
    sqlx::query(
        "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) \
         VALUES (?, ?, ?, ?, '1', ?)",
    )
    .bind(SITE_ID)
    .bind(entity_id)
    .bind(domain)
    .bind(friendly)
    .bind(device_id)
    .execute(pool)
    .await
    .expect("insert entity");
}

/// `extras` are entities with no device: visible to the admin, hidden from the
/// viewer. `sensor.visible` is on the viewer's bucket device; `sensor.hidden`
/// is not, so it must never be fetched for the viewer.
async fn fixture(extras: &[String]) -> Fixture {
    SET_ENV.call_once(|| std::env::set_var(ENV_NAME, HA_TOKEN));
    let mock = start_mock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::for_tests(dir.path().join("live-limits.db"));
    config.allowed_token_envs = vec![ENV_NAME.to_string()];
    let pool = db::connect(&config.db_path).await.expect("db connect");
    let state = AppState::new(pool.clone(), config);
    let now = castellan_core::auth::now_iso();

    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES (?, 'limitadmin', 'not-a-hash', 1, 1, ?, ?)",
    )
    .bind(ADMIN_ID)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .expect("insert admin");
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES (?, 'limitviewer', 'not-a-hash', 0, 1, ?, ?)",
    )
    .bind(VIEWER_ID)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .expect("insert viewer");
    sqlx::query(
        "INSERT INTO buckets (id, name, parent_id, is_system, created_at, updated_at) \
         VALUES (?, 'Limit bucket', NULL, 0, ?, ?)",
    )
    .bind(BUCKET_ID)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .expect("insert bucket");
    sqlx::query("INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES (?, ?, 'viewer')")
        .bind(BUCKET_ID)
        .bind(VIEWER_ID)
        .execute(&pool)
        .await
        .expect("insert bucket role");
    sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES (?, 'Limit site', ?, ?, ?, ?)",
    )
    .bind(SITE_ID)
    .bind(mock.base_url())
    .bind(ENV_NAME)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .expect("insert site");
    sqlx::query(
        "INSERT INTO devices (site_id, device_id, name, bucket_id, carries_camera) VALUES (?, 'dev1', 'Limit lamp', ?, 0)",
    )
    .bind(SITE_ID)
    .bind(BUCKET_ID)
    .execute(&pool)
    .await
    .expect("insert device");

    insert_entity(&pool, "sensor.visible", Some("dev1")).await;
    insert_entity(&pool, "sensor.hidden", None).await;
    for id in extras {
        insert_entity(&pool, id, None).await;
    }

    let admin = load_user(&pool, ADMIN_ID).await;
    let viewer = load_user(&pool, VIEWER_ID).await;
    Fixture {
        state,
        mock,
        admin,
        viewer,
        _dir: dir,
    }
}

// --- tests -----------------------------------------------------------------

#[tokio::test]
async fn saturated_admission_rejects_before_database_or_ha_fetch() {
    let f = fixture(&[]).await;
    let mut held = Vec::new();
    for n in 0..MAX_CONCURRENT_LIVE_REQUESTS {
        held.push(
            f.state
                .try_live_request_slot()
                .unwrap_or_else(|_| panic!("admission slot {n} should be available")),
        );
    }
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        0,
        "admission semaphore must be fully occupied"
    );

    let html = Fixture::html(&["sensor.visible".to_string(), "sensor.hidden".to_string()]);
    let err = live_config(&f.state, SITE_ID, &f.viewer, &html)
        .await
        .expect_err("saturated admission must fail fast");
    assert!(
        matches!(
            err,
            AppError::TooManyRequests {
                retry_after_secs: 1
            }
        ),
        "{err:?}"
    );
    assert_eq!(
        f.mock.mock.total_fetches(),
        0,
        "rejected admission must not call Home Assistant"
    );

    // Releasing one admission slot lets the request through; authorization is
    // unchanged, so only the viewer-visible entity is fetched.
    held.pop();
    f.mock.mock.release_all();
    let config = live_config(&f.state, SITE_ID, &f.viewer, &html)
        .await
        .expect("admitted request should succeed");
    let entities = config["entities"].as_object().expect("entities map");
    assert_eq!(entities.len(), 1, "{config}");
    assert!(entities.contains_key("sensor.visible"));
    assert!(!entities.contains_key("sensor.hidden"));
    assert_eq!(entities["sensor.visible"]["live"], true);
    assert_eq!(f.mock.mock.total_fetches(), 1);
    assert_eq!(f.mock.mock.max_in_flight(), 1);

    drop(held);
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS
    );
}

#[tokio::test]
async fn global_fetch_bound_holds_across_concurrent_dashboard_requests() {
    let extras = Fixture::entity_ids("a", 24);
    let f = fixture(&extras).await;
    let groups: Vec<Vec<String>> = extras.chunks(8).map(|chunk| chunk.to_vec()).collect();
    assert_eq!(groups.len(), 3);

    let handles: Vec<_> = groups
        .iter()
        .map(|id_set| {
            let state = f.state.clone();
            let admin = f.admin.clone();
            let html = Fixture::html(id_set);
            tokio::spawn(async move { live_config(&state, SITE_ID, &admin, &html).await })
        })
        .collect();

    // The mock holds every response, so exactly the global fetch bound can be
    // in flight even though three dashboards each requested eight entities.
    wait_for_in_flight(&f.mock.mock, MAX_CONCURRENT_LIVE_FETCHES).await;
    assert_eq!(f.mock.mock.max_in_flight(), MAX_CONCURRENT_LIVE_FETCHES);
    assert_eq!(
        f.mock.mock.total_fetches(),
        MAX_CONCURRENT_LIVE_FETCHES,
        "queued fetches must wait for a global slot"
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            wait_for_in_flight(&f.mock.mock, MAX_CONCURRENT_LIVE_FETCHES + 1),
        )
        .await
        .is_err(),
        "no fetch may exceed the global concurrency bound"
    );
    assert_eq!(f.mock.mock.total_fetches(), MAX_CONCURRENT_LIVE_FETCHES);

    f.mock.mock.release_all();
    for handle in handles {
        let config = handle.await.expect("dashboard task").expect("live config");
        let entities = config["entities"].as_object().expect("entities map");
        assert_eq!(entities.len(), 8, "{config}");
        assert!(entities.values().all(|entry| entry["live"] == true));
    }
    assert_eq!(
        f.mock.mock.total_fetches(),
        24,
        "every admitted entity is eventually fetched once"
    );
    assert_eq!(
        f.mock.mock.max_in_flight(),
        MAX_CONCURRENT_LIVE_FETCHES,
        "observed concurrency never exceeded the bound"
    );
    assert_eq!(f.mock.mock.in_flight(), 0);
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES
    );
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS
    );
}

#[tokio::test]
async fn cancelling_inflight_snapshot_releases_admission_and_fetch_slots() {
    let extras = Fixture::entity_ids("c", 8);
    let f = fixture(&extras).await;
    let html = Fixture::html(&extras);

    let state = f.state.clone();
    let admin = f.admin.clone();
    let html_owned = html.clone();
    let handle =
        tokio::spawn(async move { live_config(&state, SITE_ID, &admin, &html_owned).await });

    wait_for_in_flight(&f.mock.mock, extras.len()).await;
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS - 1,
        "in-flight snapshot holds one admission slot"
    );
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES - extras.len(),
        "in-flight snapshot holds one fetch slot per active fetch"
    );

    handle.abort();
    assert!(
        handle.await.expect_err("task abort").is_cancelled(),
        "snapshot task must be cancelled"
    );
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS,
        "cancellation must release the admission permit"
    );
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES,
        "cancellation must release every held fetch permit"
    );

    // The freed capacity is immediately usable by a fresh snapshot.
    f.mock.mock.release_all();
    let config = live_config(&f.state, SITE_ID, &f.admin, &html)
        .await
        .expect("fresh snapshot after cancellation should succeed");
    let entities = config["entities"].as_object().expect("entities map");
    assert_eq!(entities.len(), extras.len(), "{config}");
    assert!(entities.values().all(|entry| entry["live"] == true));
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS
    );
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES
    );
}

#[tokio::test]
async fn queued_snapshot_can_be_cancelled_while_waiting_for_fetch_capacity() {
    // Two dashboards occupy all 16 fetch slots; a third request is admitted but
    // has no fetch slots yet. Cancelling it must not issue any of its fetches.
    let extras = Fixture::entity_ids("q", 24);
    let f = fixture(&extras).await;
    let first = Fixture::html(&extras[0..8]);
    let second = Fixture::html(&extras[8..16]);
    let third = Fixture::html(&extras[16..24]);

    let spawn_snapshot = |html: String| {
        let state = f.state.clone();
        let admin = f.admin.clone();
        tokio::spawn(async move { live_config(&state, SITE_ID, &admin, &html).await })
    };
    let first_handle = spawn_snapshot(first);
    let second_handle = spawn_snapshot(second);
    wait_for_in_flight(&f.mock.mock, MAX_CONCURRENT_LIVE_FETCHES).await;
    assert_eq!(f.mock.mock.total_fetches(), MAX_CONCURRENT_LIVE_FETCHES);

    let mut third_handle = spawn_snapshot(third);
    // Give the third request time to reach the fetch semaphore queue; it must
    // not be able to issue a fetch while all slots are held.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut third_handle)
            .await
            .is_err(),
        "third snapshot must be waiting for fetch capacity"
    );
    assert_eq!(
        f.mock.mock.total_fetches(),
        MAX_CONCURRENT_LIVE_FETCHES,
        "queued snapshot must not exceed the fetch bound"
    );

    third_handle.abort();
    assert!(
        third_handle
            .await
            .expect_err("third request abort")
            .is_cancelled(),
        "queued snapshot must be cancellable"
    );

    // Releasing the first two completes both without ever fetching the third
    // request's entities.
    f.mock.mock.release_all();
    let first_result = first_handle
        .await
        .expect("first task")
        .expect("first config");
    let second_result = second_handle
        .await
        .expect("second task")
        .expect("second config");
    assert_eq!(first_result["entities"].as_object().unwrap().len(), 8);
    assert_eq!(second_result["entities"].as_object().unwrap().len(), 8);
    assert_eq!(
        f.mock.mock.total_fetches(),
        MAX_CONCURRENT_LIVE_FETCHES,
        "cancelled queued snapshot must never fetch"
    );
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS
    );
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES
    );
}
