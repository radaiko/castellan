//! History authorization: bound entities only, per-viewer visibility.
//! Source-available, All Rights Reserved (see LICENSE).

use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use castellan_core::auth;
use castellan_core::config::Config;
use castellan_core::dashboards::DashboardScope;
use castellan_core::db;
use castellan_core::error::AppError;
use castellan_core::history::dashboard_history;
use castellan_core::models::UserView;
use castellan_core::state::AppState;
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

const ENV_NAME: &str = "TEST_HISTORY_HA_TOKEN";
const HA_TOKEN: &str = "history-test-token";
const HTML: &str =
    "<div data-castellan-widget=\"history\" data-castellan-entity=\"sensor.temp\"></div>";
const HTML_TWO: &str =
    "<div data-castellan-widget=\"history\" data-castellan-entity=\"sensor.temp\"></div>\
    <div data-castellan-entity=\"sensor.other\"></div>";

#[derive(Default)]
struct MockHistory {
    /// Result for `recorder/statistics_during_period`; `None` answers failure.
    stats: Option<Value>,
    reject_ws_auth: bool,
    commands: Vec<Value>,
    http_hits: usize,
}

fn text_response(value: Value) -> Message {
    Message::Text(value.to_string().into())
}

async fn history_http(State(mock): State<Arc<Mutex<MockHistory>>>) -> Json<Value> {
    mock.lock().unwrap().http_hits += 1;
    Json(json!([[{"state": "21.5", "last_changed": "2000-01-01T00:00:00+00:00"}]]))
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(mock): State<Arc<Mutex<MockHistory>>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, mock))
}

async fn handle_ws(mut socket: WebSocket, mock: Arc<Mutex<MockHistory>>) {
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
                let reject = mock.lock().unwrap().reject_ws_auth;
                if reject || value.get("access_token").and_then(Value::as_str) != Some(HA_TOKEN) {
                    let _ = socket
                        .send(text_response(json!({ "type": "auth_invalid" })))
                        .await;
                    return;
                }
                authed = true;
                if socket
                    .send(text_response(json!({ "type": "auth_ok" })))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Some("recorder/statistics_during_period") if authed => {
                let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
                let stats = {
                    let mut mock = mock.lock().unwrap();
                    mock.commands.push(value.clone());
                    mock.stats.clone()
                };
                let reply = match stats {
                    Some(result) => json!({
                        "id": id, "type": "result", "success": true, "result": result
                    }),
                    None => json!({
                        "id": id, "type": "result", "success": false,
                        "error": { "code": "unknown_error", "message": "no statistics" }
                    }),
                };
                if socket.send(text_response(reply)).await.is_err() {
                    return;
                }
            }
            _ => {}
        }
    }
}

struct Fixture {
    state: AppState,
    user: UserView,
    mock: Arc<Mutex<MockHistory>>,
    _dir: tempfile::TempDir,
}

async fn fixture_with(mock: MockHistory) -> Fixture {
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let mock = Arc::new(Mutex::new(mock));
    let app = Router::new()
        .route("/api/history/period/{start}", get(history_http))
        .route("/api/websocket", get(ws_handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_tests(dir.path().join("history.db"));
    config.allowed_token_envs = vec![ENV_NAME.to_string()];
    let pool = db::connect(&config.db_path).await.unwrap();
    let state = AppState::new(pool.clone(), config);
    let now = auth::now_iso();
    for sql in [
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES ('u', 'viewer', 'x', 0, 1, ?1, ?1)",
        "INSERT INTO buckets (id, name, is_system, created_at, updated_at) VALUES ('b', 'B', 0, ?1, ?1)",
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) VALUES ('s', 'S', ?2, ?3, ?1, ?1)",
        "INSERT INTO devices (site_id, device_id, name, bucket_id, carries_camera) VALUES ('s', 'd', 'D', 'b', 0)",
        "INSERT INTO entities (site_id, entity_id, domain, device_id) VALUES ('s', 'sensor.temp', 'sensor', 'd')",
    ] {
        sqlx::query(sql)
            .bind(&now)
            .bind(format!("http://{addr}"))
            .bind(ENV_NAME)
            .execute(&pool)
            .await
            .unwrap();
    }
    let row = sqlx::query(
        "SELECT id, username, display_name, is_admin, is_active, kind, created_at, updated_at, last_login_at \
         FROM users WHERE id = 'u'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    Fixture {
        state,
        user: UserView::from_row(&row).unwrap(),
        mock,
        _dir: dir,
    }
}

async fn fixture() -> Fixture {
    fixture_with(MockHistory::default()).await
}

impl Fixture {
    async fn allow_viewer(&self) {
        sqlx::query(
            "INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES ('b', 'u', 'viewer')",
        )
        .execute(&self.state.pool)
        .await
        .unwrap();
    }

    async fn history(
        &self,
        html: &str,
        binding: &str,
        range: &str,
    ) -> Result<serde_json::Value, AppError> {
        let scope = DashboardScope::Global;
        dashboard_history(&self.state, html, &scope, &self.user, binding, range).await
    }
}

#[tokio::test]
async fn history_needs_a_bound_entity_and_a_bucket_role() {
    let f = fixture().await;
    let denied = f.history(HTML, "sensor.temp", "24h").await;
    assert!(matches!(denied, Err(AppError::Forbidden(_))), "{denied:?}");
    {
        let mock = f.mock.lock().unwrap();
        assert_eq!(mock.http_hits, 0);
        assert!(mock.commands.is_empty());
    }

    f.allow_viewer().await;
    let ok = f.history(HTML, "sensor.temp", "24h").await.unwrap();
    assert_eq!(ok["kind"], "number");
    assert_eq!(ok["max"], 21.5);

    for (html, binding, range) in [
        (HTML, "sensor.other", "24h"),
        (HTML, "sensor.temp", "1y"),
        (
            "<div data-castellan-show-when=\"sensor.temp > 1\">x</div>",
            "sensor.temp",
            "24h",
        ),
    ] {
        let err = f.history(html, binding, range).await;
        assert!(matches!(err, Err(AppError::Unprocessable(_))), "{err:?}");
    }
}

#[tokio::test]
async fn statistics_are_used_and_only_one_entity_is_requested() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let stats = json!({
        "sensor.temp": [
            {"start": (now - 80_000) * 1000, "end": (now - 40_000) * 1000,
             "mean": 10.0, "min": 8.0, "max": 12.0},
            {"start": (now - 30_000) * 1000, "end": (now - 5_000) * 1000,
             "mean": 20.0, "min": 15.0, "max": 25.0}
        ],
        "sensor.other": [
            {"start": (now - 86_400) * 1000, "end": now * 1000,
             "mean": 999.0, "min": 999.0, "max": 999.0}
        ]
    });
    let f = fixture_with(MockHistory {
        stats: Some(stats),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;

    let out = f.history(HTML_TWO, "sensor.temp", "24h").await.unwrap();
    assert_eq!(out["kind"], "number");
    assert_eq!(out["min"], 8.0);
    assert_eq!(out["max"], 25.0);
    assert_eq!(out["values"].as_array().unwrap().len(), 160);
    assert!(out["values"][0].is_null());
    assert_eq!(out["values"][20], 10.0);
    assert_eq!(out["values"][120], 20.0);
    assert!(out["values"][159].is_null());

    let out_7d = f.history(HTML_TWO, "sensor.temp", "7d").await.unwrap();
    assert_eq!(out_7d["kind"], "number");

    let (commands, http_hits) = {
        let mock = f.mock.lock().unwrap();
        (mock.commands.clone(), mock.http_hits)
    };
    assert_eq!(http_hits, 0);
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["type"], "recorder/statistics_during_period");
    assert_eq!(commands[0]["statistic_ids"], json!(["sensor.temp"]));
    assert_eq!(commands[0]["period"], "5minute");
    assert_eq!(commands[0]["types"], json!(["mean", "min", "max", "state"]));
    let start =
        OffsetDateTime::parse(commands[0]["start_time"].as_str().unwrap(), &Rfc3339).unwrap();
    let end = OffsetDateTime::parse(commands[0]["end_time"].as_str().unwrap(), &Rfc3339).unwrap();
    assert_eq!((end - start).whole_seconds(), 24 * 3600);
    assert_eq!(commands[1]["statistic_ids"], json!(["sensor.temp"]));
    assert_eq!(commands[1]["period"], "hour");
}

#[tokio::test]
async fn sum_statistics_use_state_rows_without_raw_history() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let stats = json!({
        "sensor.temp": [
            {"start": (now - 80_000) * 1000, "end": (now - 40_000) * 1000,
             "state": 100.0, "sum": 5.0},
            {"start": (now - 30_000) * 1000, "end": (now - 5_000) * 1000,
             "state": 150.0, "sum": 9.0}
        ]
    });
    let f = fixture_with(MockHistory {
        stats: Some(stats),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.history(HTML, "sensor.temp", "24h").await.unwrap();
    assert_eq!(out["kind"], "number");
    assert_eq!(out["min"], 100.0);
    assert_eq!(out["max"], 150.0);
    assert_eq!(out["values"].as_array().unwrap().len(), 160);
    assert_eq!(out["values"][20], 100.0);
    assert_eq!(out["values"][120], 150.0);
    let mock = f.mock.lock().unwrap();
    assert_eq!(mock.http_hits, 0);
    assert_eq!(mock.commands.len(), 1);
    assert_eq!(
        mock.commands[0]["types"],
        json!(["mean", "min", "max", "state"])
    );
}

#[tokio::test]
async fn statistics_without_means_fall_back_to_raw_history() {
    let cases = [
        json!({}),
        json!({"sensor.temp": [{"start": 0, "end": 300_000, "sum": 5}]}),
        json!({"sensor.temp": [{"start": 0, "end": 300_000, "mean": null, "sum": 5}]}),
    ];
    for stats in cases {
        let f = fixture_with(MockHistory {
            stats: Some(stats),
            ..Default::default()
        })
        .await;
        f.allow_viewer().await;
        let out = f.history(HTML, "sensor.temp", "24h").await.unwrap();
        assert_eq!(out["kind"], "number");
        assert_eq!(out["max"], 21.5);
        let mock = f.mock.lock().unwrap();
        assert_eq!(mock.http_hits, 1);
        assert_eq!(mock.commands.len(), 1);
    }
}

#[tokio::test]
async fn statistics_websocket_failure_falls_back_to_raw_history() {
    let f = fixture_with(MockHistory {
        reject_ws_auth: true,
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.history(HTML, "sensor.temp", "24h").await.unwrap();
    assert_eq!(out["kind"], "number");
    assert_eq!(out["max"], 21.5);
    let mock = f.mock.lock().unwrap();
    assert_eq!(mock.http_hits, 1);
    assert!(mock.commands.is_empty());
}
