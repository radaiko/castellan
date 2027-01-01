//! Deterministic mock tests for global live dashboard fetch concurrency and
//! bounded admission. The mock Home Assistant blocks every state response on a
//! release signal so saturation and cancellation are observed without relying
//! on timing races. Source-available, All Rights Reserved (see LICENSE).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use castellan_core::config::Config;
use castellan_core::dashboards::DashboardScope;
use castellan_core::db;
use castellan_core::error::AppError;
use castellan_core::live::{live_config, live_config_global};
use castellan_core::models::UserView;
use castellan_core::state::{AppState, MAX_CONCURRENT_LIVE_FETCHES, MAX_CONCURRENT_LIVE_REQUESTS};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::sync::watch;

const ENV_NAME: &str = "TEST_LIVE_LIMIT_HA_TOKEN";
const HA_TOKEN: &str = "live-limit-test-token";
const SITE_ID: &str = "limit-site";
const SITE_ID_2: &str = "limit-site-2";
const ADMIN_ID: &str = "limit-admin";
const VIEWER_ID: &str = "limit-viewer";
const BUCKET_ID: &str = "limit-bucket";

static SET_ENV: Once = Once::new();

// --- gated mock Home Assistant ---------------------------------------------

struct MockHa {
    token: String,
    states: Mutex<Vec<Value>>,
    fail_states: AtomicUsize,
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

    fn set_state(&self, entity_id: &str, state: &str) {
        for item in self.states.lock().unwrap().iter_mut() {
            if item["entity_id"].as_str() == Some(entity_id) {
                item["state"] = json!(state);
            }
        }
    }
}

async fn states_handler(State(mock): State<Arc<MockHa>>, headers: HeaderMap) -> Response {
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
    if mock.fail_states.load(Ordering::SeqCst) != 0 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let states = mock.states.lock().unwrap().clone();
    Json(json!(states)).into_response()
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

async fn start_mock(entity_ids: &[String]) -> MockServer {
    let (release_tx, _release_rx) = watch::channel(false);
    let states = entity_ids
        .iter()
        .map(|entity_id| {
            json!({
                "entity_id": entity_id,
                "state": "on",
                "attributes": { "friendly_name": entity_id },
                "last_updated": "2026-12-22T10:00:00+00:00"
            })
        })
        .collect();
    let mock = Arc::new(MockHa {
        token: HA_TOKEN.to_string(),
        states: Mutex::new(states),
        fail_states: AtomicUsize::new(0),
        total_fetches: AtomicUsize::new(0),
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
        arrived: tokio::sync::Notify::new(),
        release_tx,
    });
    let app = Router::new()
        .route("/api/states", get(states_handler))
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
    let mut all_ids = vec!["sensor.visible".to_string(), "sensor.hidden".to_string()];
    all_ids.extend(extras.iter().cloned());
    all_ids.push("sensor.second".to_string());
    let mock = start_mock(&all_ids).await;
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
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES (?, 'Limit site 2', ?, ?, ?, ?)",
    )
    .bind(SITE_ID_2)
    .bind(mock.base_url())
    .bind(ENV_NAME)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .expect("insert site 2");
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
    sqlx::query(
        "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state) \
         VALUES (?, 'sensor.second', 'sensor', 'second', '1')",
    )
    .bind(SITE_ID_2)
    .execute(&pool)
    .await
    .expect("insert site 2 entity");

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
    assert_eq!(entities["sensor.visible"]["site_id"], SITE_ID);
    assert_eq!(f.mock.mock.total_fetches(), 1);
    assert_eq!(f.mock.mock.max_in_flight(), 1);

    drop(held);
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS
    );
}

#[tokio::test]
async fn many_bindings_use_one_batch_fetch_and_keep_256() {
    let extras = Fixture::entity_ids("m", 256);
    let f = fixture(&extras).await;
    f.mock.mock.release_all();
    let html = Fixture::html(&extras);
    let config = live_config(&f.state, SITE_ID, &f.admin, &html)
        .await
        .expect("live config");
    let entities = config["entities"].as_object().expect("entities map");
    assert_eq!(entities.len(), 256, "{config}");
    assert!(entities.values().all(|entry| entry["live"] == true));
    assert_eq!(
        f.mock.mock.total_fetches(),
        1,
        "all bindings on one site must use one batched states request"
    );
    assert_eq!(f.mock.mock.max_in_flight(), 1);
}

#[tokio::test]
async fn failed_batch_folds_back_to_cached_entries() {
    let f = fixture(&[]).await;
    f.mock.mock.fail_states.store(1, Ordering::SeqCst);
    f.mock.mock.release_all();
    let html = Fixture::html(&["sensor.visible".to_string(), "sensor.hidden".to_string()]);
    let config = live_config(&f.state, SITE_ID, &f.admin, &html)
        .await
        .expect("live config");
    let entities = config["entities"].as_object().expect("entities map");
    assert_eq!(entities.len(), 2, "{config}");
    for id in ["sensor.visible", "sensor.hidden"] {
        assert_eq!(entities[id]["live"], false, "{config}");
        assert_eq!(entities[id]["state"], "1", "{config}");
        assert_eq!(entities[id]["attributes"], json!({}), "{config}");
    }
    assert_eq!(f.mock.mock.total_fetches(), 1);
}

#[tokio::test]
async fn global_dashboard_batches_once_per_involved_site() {
    let extras = Fixture::entity_ids("g", 8);
    let f = fixture(&extras).await;
    f.mock.mock.release_all();
    let mut bindings: Vec<String> = extras.iter().map(|id| format!("{SITE_ID}:{id}")).collect();
    bindings.push(format!("{SITE_ID_2}:sensor.second"));
    let html = Fixture::html(&bindings);
    let config = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("global live config");
    let entities = config["entities"].as_object().expect("entities map");
    assert_eq!(entities.len(), bindings.len(), "{config}");
    assert!(entities.values().all(|entry| entry["live"] == true));
    assert_eq!(
        f.mock.mock.total_fetches(),
        2,
        "one states batch per involved site"
    );
    assert!(f.mock.mock.max_in_flight() <= 2);
}

#[tokio::test]
async fn mixed_binding_and_list_share_one_states_fetch_per_site() {
    let f = fixture(&[]).await;
    f.mock.mock.release_all();
    let list_key = format!("domain=sensor site={SITE_ID}");
    let html = format!(
        r#"<span data-castellan-entity="{SITE_ID}:sensor.visible"></span>
           <div data-castellan-widget="list" data-castellan-list="{list_key}"></div>"#
    );
    let config = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("mixed live config");
    assert_eq!(
        f.mock.mock.total_fetches(),
        1,
        "binding and list on one site must share a single states fetch"
    );
    assert_eq!(
        config["entities"][format!("{SITE_ID}:sensor.visible")]["live"],
        true
    );
    assert_eq!(
        config["entities"][format!("{SITE_ID}:sensor.visible")]["site_id"],
        SITE_ID
    );
    assert_eq!(config["lists"][&list_key]["offline"], false);
    assert!(config["lists"][&list_key]["total"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn mixed_bindings_only_fetch_sites_not_already_prefetched() {
    let f = fixture(&[]).await;
    f.mock.mock.release_all();
    let list_key = format!("domain=sensor site={SITE_ID}");
    let html = format!(
        r#"<span data-castellan-entity="{SITE_ID}:sensor.visible"></span>
           <span data-castellan-entity="{SITE_ID_2}:sensor.second"></span>
           <div data-castellan-widget="list" data-castellan-list="{list_key}"></div>"#
    );
    let config = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("mixed live config");
    assert_eq!(
        f.mock.mock.total_fetches(),
        2,
        "one fetch for the prefetched list site and one for the binding-only site"
    );
    assert_eq!(
        config["entities"][format!("{SITE_ID}:sensor.visible")]["live"],
        true
    );
    assert_eq!(
        config["entities"][format!("{SITE_ID_2}:sensor.second")]["live"],
        true
    );
    assert_eq!(
        config["entities"][format!("{SITE_ID_2}:sensor.second")]["site_id"],
        SITE_ID_2
    );
    assert_eq!(config["lists"][&list_key]["offline"], false);
}

#[tokio::test]
async fn failed_prefetched_site_is_reused_by_bindings_without_retry() {
    let f = fixture(&[]).await;
    f.mock.mock.fail_states.store(1, Ordering::SeqCst);
    f.mock.mock.release_all();
    let list_key = format!("domain=sensor site={SITE_ID}");
    let html = format!(
        r#"<span data-castellan-entity="{SITE_ID}:sensor.visible"></span>
           <span data-castellan-entity="{SITE_ID}:sensor.hidden"></span>
           <div data-castellan-widget="list" data-castellan-list="{list_key}"></div>"#
    );
    let config = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("mixed live config");
    assert_eq!(
        f.mock.mock.total_fetches(),
        1,
        "a failed prefetched site must not be fetched again for bindings"
    );
    for id in ["sensor.visible", "sensor.hidden"] {
        let entry = &config["entities"][format!("{SITE_ID}:{id}")];
        assert_eq!(entry["live"], false);
        assert_eq!(entry["state"], "1");
    }
    assert_eq!(config["lists"][&list_key]["offline"], true);
}

#[tokio::test]
async fn mixed_dashboard_fetches_fresh_each_refresh_past_list_cache() {
    let f = fixture(&[]).await;
    f.mock.mock.release_all();
    let list_key = format!("domain=sensor site={SITE_ID}");
    let html = format!(
        r#"<span data-castellan-entity="{SITE_ID}:sensor.visible"></span>
           <div data-castellan-widget="list" data-castellan-list="{list_key}"></div>"#
    );
    let entity_key = format!("{SITE_ID}:sensor.visible");
    f.mock.mock.set_state("sensor.visible", "on");
    let first = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("first mixed refresh");
    assert_eq!(f.mock.mock.total_fetches(), 1);
    assert_eq!(first["entities"][&entity_key]["state"], "on");
    assert_eq!(first["entities"][&entity_key]["live"], true);

    // Second refresh occurs inside the 10-second list cache window; a site
    // with a permitted live binding must still fetch fresh.
    f.mock.mock.set_state("sensor.visible", "off");
    let second = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("second mixed refresh");
    assert_eq!(
        f.mock.mock.total_fetches(),
        2,
        "each mixed refresh must issue one fresh GET for the site"
    );
    assert_eq!(second["entities"][&entity_key]["state"], "off");
    assert_eq!(second["entities"][&entity_key]["live"], true);
    let items = second["lists"][&list_key]["items"].as_array().unwrap();
    let listed = items
        .iter()
        .find(|item| item["name"] == "sensor.visible")
        .expect("bound entity appears in list");
    assert_eq!(listed["state"], "off");
}

#[tokio::test]
async fn mixed_dashboard_recovers_from_failed_refresh_on_next_poll() {
    let f = fixture(&[]).await;
    f.mock.mock.release_all();
    f.mock.mock.fail_states.store(1, Ordering::SeqCst);
    let list_key = format!("domain=sensor site={SITE_ID}");
    let html = format!(
        r#"<span data-castellan-entity="{SITE_ID}:sensor.visible"></span>
           <div data-castellan-widget="list" data-castellan-list="{list_key}"></div>"#
    );
    let entity_key = format!("{SITE_ID}:sensor.visible");
    let failed = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("failed mixed refresh");
    assert_eq!(f.mock.mock.total_fetches(), 1);
    assert_eq!(failed["entities"][&entity_key]["live"], false);
    assert_eq!(failed["entities"][&entity_key]["state"], "1");
    assert_eq!(failed["lists"][&list_key]["offline"], true);

    // The next refresh must not reuse the failed attempt from a list cache.
    f.mock.mock.fail_states.store(0, Ordering::SeqCst);
    f.mock.mock.set_state("sensor.visible", "on");
    let recovered = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("recovered mixed refresh");
    assert_eq!(f.mock.mock.total_fetches(), 2);
    assert_eq!(recovered["entities"][&entity_key]["live"], true);
    assert_eq!(recovered["entities"][&entity_key]["state"], "on");
    assert_eq!(recovered["lists"][&list_key]["offline"], false);
}

#[tokio::test]
async fn global_fetch_bound_holds_across_concurrent_dashboard_requests() {
    let f = fixture(&[]).await;
    let html = Fixture::html(&[
        format!("{SITE_ID}:sensor.visible"),
        format!("{SITE_ID_2}:sensor.second"),
    ]);
    let handles: Vec<_> = (0..MAX_CONCURRENT_LIVE_REQUESTS)
        .map(|_| {
            let state = f.state.clone();
            let admin = f.admin.clone();
            let html = html.clone();
            tokio::spawn(async move {
                live_config_global(&state, &admin, &html, &DashboardScope::Global).await
            })
        })
        .collect();

    // Each admitted dashboard requests one batch from each of two sites, so
    // the global fetch bound (16) is saturated without exceeding admission.
    let expected = MAX_CONCURRENT_LIVE_REQUESTS * 2;
    assert_eq!(expected, MAX_CONCURRENT_LIVE_FETCHES);
    wait_for_in_flight(&f.mock.mock, MAX_CONCURRENT_LIVE_FETCHES).await;
    assert_eq!(f.mock.mock.max_in_flight(), MAX_CONCURRENT_LIVE_FETCHES);
    assert_eq!(f.mock.mock.total_fetches(), MAX_CONCURRENT_LIVE_FETCHES);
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
        assert_eq!(entities.len(), 2, "{config}");
        assert!(entities.values().all(|entry| entry["live"] == true));
    }
    assert_eq!(
        f.mock.mock.total_fetches(),
        MAX_CONCURRENT_LIVE_FETCHES,
        "each dashboard fetches each involved site once"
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
    let f = fixture(&[]).await;
    let html = Fixture::html(&[
        format!("{SITE_ID}:sensor.visible"),
        format!("{SITE_ID_2}:sensor.second"),
    ]);

    let state = f.state.clone();
    let admin = f.admin.clone();
    let html_owned = html.clone();
    let handle = tokio::spawn(async move {
        live_config_global(&state, &admin, &html_owned, &DashboardScope::Global).await
    });

    wait_for_in_flight(&f.mock.mock, 2).await;
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS - 1,
        "in-flight snapshot holds one admission slot"
    );
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES - 2,
        "in-flight snapshot holds one fetch slot per site batch"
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
    let config = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("fresh snapshot after cancellation should succeed");
    let entities = config["entities"].as_object().expect("entities map");
    assert_eq!(entities.len(), 2, "{config}");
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
    // All 16 fetch slots are held, so an admitted dashboard waits for the
    // first site batch. Cancelling it must not issue any HA fetch and must
    // release its admission slot.
    let f = fixture(&[]).await;
    let html = Fixture::html(&[format!("{SITE_ID}:sensor.visible")]);

    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_LIVE_FETCHES {
        held.push(f.state.acquire_live_fetch_slot().await);
    }
    assert_eq!(f.state.live_fetch_slots.available_permits(), 0);

    let state = f.state.clone();
    let admin = f.admin.clone();
    let html_owned = html.clone();
    let mut third_handle = tokio::spawn(async move {
        live_config_global(&state, &admin, &html_owned, &DashboardScope::Global).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut third_handle)
            .await
            .is_err(),
        "snapshot must be waiting for fetch capacity"
    );
    assert_eq!(
        f.mock.mock.total_fetches(),
        0,
        "queued snapshot must not issue a fetch without a slot"
    );

    third_handle.abort();
    assert!(
        third_handle
            .await
            .expect_err("third request abort")
            .is_cancelled(),
        "queued snapshot must be cancellable"
    );
    assert_eq!(
        f.state.live_request_slots.available_permits(),
        MAX_CONCURRENT_LIVE_REQUESTS,
        "cancelled snapshot must release its admission slot"
    );
    assert_eq!(f.mock.mock.total_fetches(), 0);

    drop(held);
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES
    );
    f.mock.mock.release_all();
    let config = live_config_global(&f.state, &f.admin, &html, &DashboardScope::Global)
        .await
        .expect("snapshot after releasing slots should succeed");
    let entities = config["entities"].as_object().expect("entities map");
    assert_eq!(entities.len(), 1, "{config}");
    assert_eq!(entities[&format!("{SITE_ID}:sensor.visible")]["live"], true);
    assert_eq!(f.mock.mock.total_fetches(), 1);
    assert_eq!(
        f.state.live_fetch_slots.available_permits(),
        MAX_CONCURRENT_LIVE_FETCHES
    );
}
