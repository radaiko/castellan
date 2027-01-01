//! Billing-cycle totals authorization and statistics behavior.
//! Source-available, All Rights Reserved (see LICENSE).

use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use castellan_core::auth::{self, CurrentUser};
use castellan_core::config::Config;
use castellan_core::cycle::{cycle_window, dashboard_cycle};
use castellan_core::dashboards::DashboardScope;
use castellan_core::db;
use castellan_core::error::AppError;
use castellan_core::models::UserView;
use castellan_core::state::AppState;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use time::format_description::well_known::Rfc3339;
use time::{Date, Duration, Month, OffsetDateTime};

const ENV_NAME: &str = "TEST_CYCLE_HA_TOKEN";
const HA_TOKEN: &str = "cycle-test-token";
const HTML: &str = "<div data-castellan-widget=\"cycle\" data-castellan-entity=\"sensor.gas\" \
    data-castellan-cycle-start=\"06-13\"></div>";

#[derive(Default)]
struct MockCycle {
    stats: Option<Value>,
    daily: Option<Value>,
    hourly: Option<Value>,
    fail_hourly_at: Option<i64>,
    mutation: Option<String>,
    pool: Option<SqlitePool>,
    commands: Vec<Value>,
}

fn filter_stats(value: &Value, start: i64, end: i64) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = value.as_object() {
        for (entity, rows) in obj {
            let kept: Vec<Value> = rows
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| {
                    let row_start = row.get("start").and_then(Value::as_i64).unwrap_or(0) / 1000;
                    let row_end = row.get("end").and_then(Value::as_i64).unwrap_or(0) / 1000;
                    row_end > start && row_start < end
                })
                .cloned()
                .collect();
            out.insert(entity.clone(), Value::Array(kept));
        }
    }
    Value::Object(out)
}

fn text_response(value: Value) -> Message {
    Message::Text(value.to_string().into())
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(mock): State<Arc<Mutex<MockCycle>>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, mock))
}

async fn handle_ws(mut socket: WebSocket, mock: Arc<Mutex<MockCycle>>) {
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
                if value.get("access_token").and_then(Value::as_str) != Some(HA_TOKEN) {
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
                let start = value
                    .get("start_time")
                    .and_then(Value::as_str)
                    .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok())
                    .map(|at| at.unix_timestamp())
                    .unwrap_or(0);
                let end = value
                    .get("end_time")
                    .and_then(Value::as_str)
                    .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok())
                    .map(|at| at.unix_timestamp())
                    .unwrap_or(i64::MAX);
                let (stats, mutation, pool) = {
                    let mut mock = mock.lock().unwrap();
                    mock.commands.push(value.clone());
                    let chosen = match value.get("period").and_then(Value::as_str) {
                        Some("day") => mock.daily.clone().or_else(|| mock.stats.clone()),
                        Some("hour") => mock.hourly.clone().or_else(|| mock.stats.clone()),
                        _ => mock.stats.clone(),
                    };
                    (
                        chosen.map(|stats| filter_stats(&stats, start, end)),
                        mock.mutation.take(),
                        mock.pool.clone(),
                    )
                };
                if let (Some(sql), Some(pool)) = (mutation, pool) {
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .execute(&pool)
                        .await
                        .unwrap();
                }
                let failed_request = {
                    let mock = mock.lock().unwrap();
                    value.get("period").and_then(Value::as_str) == Some("hour")
                        && mock
                            .fail_hourly_at
                            .is_some_and(|at| start <= at && at <= end)
                };
                let reply = if failed_request {
                    json!({
                        "id": id, "type": "result", "success": false,
                        "error": { "code": "timeout", "message": "simulated timeout" }
                    })
                } else {
                    match stats {
                        Some(result) => json!({
                            "id": id, "type": "result", "success": true, "result": result
                        }),
                        None => json!({
                            "id": id, "type": "result", "success": false,
                            "error": { "code": "unknown_error", "message": "no statistics" }
                        }),
                    }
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
    mock: Arc<Mutex<MockCycle>>,
    _dir: tempfile::TempDir,
}

async fn fixture_with(mock: MockCycle) -> Fixture {
    std::env::set_var(ENV_NAME, HA_TOKEN);
    let mock = Arc::new(Mutex::new(mock));
    let app = Router::new()
        .route("/api/websocket", get(ws_handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_tests(dir.path().join("cycle.db"));
    config.allowed_token_envs = vec![ENV_NAME.to_string()];
    let pool = db::connect(&config.db_path).await.unwrap();
    mock.lock().unwrap().pool = Some(pool.clone());
    let state = AppState::new(pool.clone(), config);
    let now = auth::now_iso();
    for sql in [
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES ('u', 'viewer', 'x', 0, 1, ?1, ?1)",
        "INSERT INTO buckets (id, name, is_system, created_at, updated_at) VALUES ('b', 'B', 0, ?1, ?1)",
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) VALUES ('s', 'S', ?2, ?3, ?1, ?1)",
        "INSERT INTO devices (site_id, device_id, name, bucket_id, carries_camera) VALUES ('s', 'd', 'D', 'b', 0)",
        "INSERT INTO entities (site_id, entity_id, domain, device_id) VALUES ('s', 'sensor.gas', 'sensor', 'd')",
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
    fixture_with(MockCycle::default()).await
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

    async fn cycle(&self, html: &str, binding: &str, cycle_start: &str) -> Result<Value, AppError> {
        let scope = DashboardScope::Global;
        dashboard_cycle(
            &self.state,
            html,
            &scope,
            &self.user,
            binding,
            cycle_start,
            "s",
        )
        .await
    }

    async fn session_user(&self, token: &str) -> CurrentUser {
        let security_version: i64 =
            sqlx::query_scalar("SELECT security_version FROM users WHERE id = 'u'")
                .fetch_one(&self.state.pool)
                .await
                .unwrap();
        CurrentUser {
            user: self.user.clone(),
            token_hash: auth::sha256_hex(token),
            security_version,
        }
    }
}

fn test_cycle_start() -> String {
    let mut date = (OffsetDateTime::now_utc() - Duration::days(10)).date();
    if date.month() == Month::February && date.day() == 29 {
        date = date.previous_day().unwrap();
    }
    format!("{:02}-{:02}", u8::from(date.month()), date.day())
}

fn hourly(start: i64, change: f64, sum: f64) -> Value {
    json!({
        "start": start * 1000,
        "end": (start + 3600) * 1000,
        "change": change,
        "sum": sum,
        "state": {"secret": "raw-state-must-not-leak"},
        "attributes": {"secret": "raw-attributes-must-not-leak"}
    })
}

fn statistics(cycle_start: &str) -> (i64, i64, Value) {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let window = cycle_window(cycle_start, now).unwrap();
    let mut rows = vec![hourly(window.previous_start - 3600, 0.0, 0.0)];
    let mut at = window.previous_start;
    while at < window.current_start {
        let (change, sum) = if at == window.previous_start {
            (300.0, 300.0)
        } else if at == window.previous_start + 3600 {
            (100.0, 400.0)
        } else if at == window.current_start - 7200 {
            (25.0, 5.0)
        } else if at == window.current_start - 3600 {
            (725.0, 730.0)
        } else {
            (0.0, 0.0)
        };
        rows.push(hourly(at, change, sum));
        at += 3600;
    }
    let cutoff = window.current_start + ((now - window.current_start) / 3600) * 3600;
    let mut at = window.current_start;
    while at < cutoff {
        let (change, sum) = if at == window.current_start {
            (200.0, 200.0)
        } else if at == window.current_start + 3600 {
            (50.0, 250.0)
        } else {
            (0.0, 0.0)
        };
        rows.push(hourly(at, change, sum));
        at += 3600;
    }
    let stats = json!({
        "sensor.gas": rows,
        "sensor.other": [hourly(window.previous_start, 9999.0, 9999.0)]
    });
    (now, window.previous_start, stats)
}

#[tokio::test]
async fn cycle_needs_a_bound_entity_a_valid_start_and_a_bucket_role() {
    let start = test_cycle_start();
    let f = fixture().await;
    let denied = f.cycle(HTML, "sensor.gas", &start).await;
    assert!(matches!(denied, Err(AppError::Forbidden(_))), "{denied:?}");
    assert!(f.mock.lock().unwrap().commands.is_empty());

    f.allow_viewer().await;
    for (html, binding, cycle_start) in [
        (HTML, "sensor.other", start.as_str()),
        (HTML, "sensor.gas", "6-13"),
        (HTML, "sensor.gas", "13-01"),
        (HTML, "sensor.gas", "02-30"),
        (
            "<div data-castellan-show-when=\"sensor.gas > 1\">x</div>",
            "sensor.gas",
            start.as_str(),
        ),
    ] {
        let err = f.cycle(html, binding, cycle_start).await;
        assert!(matches!(err, Err(AppError::Unprocessable(_))), "{err:?}");
    }
    assert!(f.mock.lock().unwrap().commands.is_empty());
}

fn shifted_daily_and_hourly(cycle_start: &str) -> (i64, i64, Value, Value) {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let window = cycle_window(cycle_start, now).unwrap();
    let anchor = window.previous_start - 2 * 3600; // local midnight at UTC-2
    let mut daily = Vec::new();
    let mut hourly = Vec::new();
    let mut day = anchor;
    let mut day_sum = 0.0;
    while day < now + 86400 {
        let completed = day + 86400 <= now;
        let base_sum = day_sum;
        if completed {
            day_sum += 24.0;
            daily.push(json!({
                "start": day * 1000, "end": (day + 86400) * 1000,
                "change": 24.0, "sum": day_sum
            }));
        }
        for hour in 0..24 {
            let start = day + hour * 3600;
            if start >= now || (completed && start + 3600 > now) {
                break;
            }
            hourly.push(json!({
                "start": start * 1000, "end": (start + 3600) * 1000,
                "change": 1.0, "sum": base_sum + (hour + 1) as f64
            }));
        }
        day += 86400;
    }
    let cutoff = hourly
        .iter()
        .filter_map(|row| row["end"].as_i64())
        .map(|ms| ms / 1000)
        .filter(|end| *end <= now)
        .max()
        .unwrap();
    (
        now,
        cutoff,
        json!({ "sensor.gas": daily }),
        json!({ "sensor.gas": hourly }),
    )
}

#[tokio::test]
async fn sparse_recent_hourly_falls_back_without_double_counting() {
    let start = test_cycle_start();
    let (now, _cutoff, daily, hourly) = shifted_daily_and_hourly(&start);
    let recent_bound = now - 2 * 86400;
    let filtered: Vec<Value> = hourly["sensor.gas"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["end"].as_i64().unwrap() / 1000 <= recent_bound)
        .cloned()
        .collect();
    let daily_filtered: Vec<Value> = daily["sensor.gas"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["end"].as_i64().unwrap() / 1000 <= recent_bound)
        .cloned()
        .collect();
    let f = fixture_with(MockCycle {
        daily: Some(json!({ "sensor.gas": daily_filtered })),
        hourly: Some(json!({ "sensor.gas": filtered })),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.cycle(HTML, "sensor.gas", &start).await.unwrap();
    let window = cycle_window(&start, now).unwrap();
    let fallback_day = daily_filtered
        .iter()
        .max_by_key(|row| row["end"].as_i64().unwrap())
        .unwrap();
    let fallback_start = fallback_day["start"].as_i64().unwrap() / 1000;
    let fallback_end = fallback_day["end"].as_i64().unwrap() / 1000;
    let expected_current = (fallback_end - window.current_start) as f64 / 3600.0;
    let expected_previous = (window.current_start - window.previous_start) as f64 / 3600.0;
    assert_eq!(out["current"], expected_current);
    assert_eq!(out["previous"], expected_previous);
    assert_eq!(out["previous_to_date"], expected_current);
    assert_eq!(out["prediction"], expected_previous);
    let fetches = f
        .mock
        .lock()
        .unwrap()
        .commands
        .iter()
        .filter(|command| {
            if command["period"] != "hour" {
                return false;
            }
            let start = OffsetDateTime::parse(command["start_time"].as_str().unwrap(), &Rfc3339)
                .unwrap()
                .unix_timestamp();
            let end = OffsetDateTime::parse(command["end_time"].as_str().unwrap(), &Rfc3339)
                .unwrap()
                .unix_timestamp();
            start == fallback_start && end == fallback_end
        })
        .count();
    assert_eq!(fetches, 1);
}

#[tokio::test]
async fn first_cycle_day_with_only_hourly_coverage_is_available() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let today = OffsetDateTime::from_unix_timestamp(now).unwrap().date();
    let date = format!("{:02}-{:02}", u8::from(today.month()), today.day());
    // Skip at the exact UTC midnight; the test needs at least one hour elapsed.
    if now % 86400 < 3600 {
        return;
    }
    let window = cycle_window(&date, now).unwrap();
    let cutoff = (now / 3600) * 3600;
    let mut hourly = Vec::new();
    let local_start = window.current_start - 2 * 3600;
    let mut at = local_start;
    let mut sum = 0.0;
    while at < cutoff {
        sum += 1.0;
        hourly.push(json!({
            "start": at * 1000, "end": (at + 3600) * 1000,
            "change": 1.0, "sum": sum
        }));
        at += 3600;
    }
    let daily = json!({ "sensor.gas": [json!({
        "start": (local_start - 86400) * 1000,
        "end": local_start * 1000,
        "change": 24.0, "sum": 24.0
    })]});
    let f = fixture_with(MockCycle {
        daily: Some(daily),
        hourly: Some(json!({ "sensor.gas": hourly })),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.cycle(HTML, "sensor.gas", &date).await.unwrap();
    assert_eq!(
        out["current"],
        (cutoff - window.current_start) as f64 / 3600.0
    );
}

#[tokio::test]
async fn first_day_with_empty_daily_and_complete_hourly_is_available() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let today = OffsetDateTime::from_unix_timestamp(now).unwrap().date();
    let date = format!("{:02}-{:02}", u8::from(today.month()), today.day());
    if now % 86400 < 2 * 3600 {
        return;
    }
    let window = cycle_window(&date, now).unwrap();
    let hourly = json!({ "sensor.gas": [
        json!({"start": (window.current_start - 3600) * 1000,
               "end": window.current_start * 1000, "change": 0.0, "sum": 100.0}),
        json!({"start": window.current_start * 1000,
               "end": (window.current_start + 3600) * 1000, "change": 5.0, "sum": 105.0}),
        json!({"start": (window.current_start + 3600) * 1000,
               "end": (window.current_start + 7200) * 1000, "change": 3.0, "sum": 108.0})
    ]});
    let f = fixture_with(MockCycle {
        daily: Some(json!({ "sensor.gas": [] })),
        hourly: Some(hourly),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.cycle(HTML, "sensor.gas", &date).await.unwrap();
    assert_eq!(out["current"], 8.0);
    assert!(out["previous"].is_null(), "{out}");
    assert!(out["previous_to_date"].is_null(), "{out}");
    assert!(out["prediction"].is_null(), "{out}");
}

#[tokio::test]
async fn shifted_local_midnight_uses_hourly_boundaries_and_daily_interior() {
    let start = test_cycle_start();
    let (now, cutoff, daily, hourly) = shifted_daily_and_hourly(&start);
    let window = cycle_window(&start, now).unwrap();
    let f = fixture_with(MockCycle {
        daily: Some(daily),
        hourly: Some(hourly),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.cycle(HTML, "sensor.gas", &start).await.unwrap();
    let expected_current = (cutoff - window.current_start) as f64 / 3600.0;
    let expected_previous = (window.current_start - window.previous_start) as f64 / 3600.0;
    assert_eq!(out["current"], expected_current);
    assert_eq!(out["previous"], expected_previous);
    assert_eq!(out["previous_to_date"], expected_current);
    assert_eq!(out["prediction"], expected_previous);

    let commands = f.mock.lock().unwrap().commands.clone();
    assert!(commands.iter().any(|c| c["period"] == "day"));
    assert!(commands.iter().any(|c| c["period"] == "hour"));
    // Every hourly request should cover only a small boundary/recent region.
    for command in commands.iter().filter(|c| c["period"] == "hour") {
        let start =
            OffsetDateTime::parse(command["start_time"].as_str().unwrap(), &Rfc3339).unwrap();
        let end = OffsetDateTime::parse(command["end_time"].as_str().unwrap(), &Rfc3339).unwrap();
        assert!((end - start).whole_seconds() <= 4 * 86400);
    }
}

#[tokio::test]
async fn missing_previous_hourly_boundary_keeps_current_and_nulls_comparison() {
    let start = test_cycle_start();
    let (now, cutoff, daily, hourly) = shifted_daily_and_hourly(&start);
    let window = cycle_window(&start, now).unwrap();
    let f = fixture_with(MockCycle {
        daily: Some(daily),
        hourly: Some(hourly),
        fail_hourly_at: Some(window.previous_start),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.cycle(HTML, "sensor.gas", &start).await.unwrap();
    assert_eq!(
        out["current"],
        (cutoff - window.current_start) as f64 / 3600.0
    );
    assert!(out["previous"].is_null(), "{out}");
    assert!(out["previous_to_date"].is_null(), "{out}");
    assert!(out["prediction"].is_null(), "{out}");
}

#[tokio::test]
async fn cycle_totals_use_statistics_changes_and_leak_only_numbers() {
    let start = test_cycle_start();
    let (now, previous_start, stats) = statistics(&start);
    let f = fixture_with(MockCycle {
        stats: Some(stats),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let out = f.cycle(HTML, "sensor.gas", &start).await.unwrap();
    let object = out.as_object().unwrap();
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["current", "prediction", "previous", "previous_to_date"]
    );
    assert!(object.values().all(Value::is_number));
    assert_eq!(out["previous_to_date"], 400.0);
    assert_eq!(out["current"], 250.0);
    assert_eq!(out["previous"], 1150.0);
    let expected = 250.0 * 1150.0 / 400.0;
    assert!((out["prediction"].as_f64().unwrap() - expected).abs() < 1e-9);
    let text = out.to_string();
    assert!(!text.contains("sensor."));
    assert!(!text.contains("secret"));
    assert!(!text.contains("attributes"));

    let mock = f.mock.lock().unwrap();
    assert!(
        mock.commands.len() >= 2,
        "expected daily plus hourly requests"
    );
    assert!(mock.commands.iter().all(|command| {
        command["type"] == "recorder/statistics_during_period"
            && command["statistic_ids"] == json!(["sensor.gas"])
            && command["types"] == json!(["change", "sum"])
    }));
    let day = mock
        .commands
        .iter()
        .find(|command| command["period"] == "day")
        .expect("daily request");
    let sent_start = OffsetDateTime::parse(day["start_time"].as_str().unwrap(), &Rfc3339).unwrap();
    let sent_end = OffsetDateTime::parse(day["end_time"].as_str().unwrap(), &Rfc3339).unwrap();
    assert_eq!(sent_start.unix_timestamp(), previous_start - 2 * 86400);
    assert!((sent_end.unix_timestamp() - now).abs() <= 5);
    assert!(mock
        .commands
        .iter()
        .any(|command| command["period"] == "hour"));
}

#[tokio::test]
async fn cycle_reports_null_previous_and_prediction_when_previous_is_missing() {
    let start = test_cycle_start();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let window = cycle_window(&start, now).unwrap();
    let cutoff = window.current_start + ((now - window.current_start) / 3600) * 3600;
    let mut rows = vec![hourly(window.current_start - 3600, 0.0, 0.0)];
    let mut at = window.current_start;
    while at < cutoff {
        let change = if at == window.current_start { 5.0 } else { 0.0 };
        rows.push(hourly(at, change, change));
        at += 3600;
    }
    for partial in [false, true] {
        let mut case_rows = rows.clone();
        if partial {
            case_rows.push(hourly(window.previous_start + 7200, 1.0, 1.0));
        }
        let f = fixture_with(MockCycle {
            stats: Some(json!({ "sensor.gas": case_rows })),
            ..Default::default()
        })
        .await;
        f.allow_viewer().await;
        let out = f.cycle(HTML, "sensor.gas", &start).await.unwrap();
        assert_eq!(out["current"], 5.0);
        assert!(out["previous"].is_null(), "{out}");
        assert!(out["previous_to_date"].is_null(), "{out}");
        assert!(out["prediction"].is_null(), "{out}");
    }
}

#[tokio::test]
async fn cycle_rejects_when_data_is_unavailable() {
    let start = test_cycle_start();
    let f = fixture_with(MockCycle {
        stats: Some(json!({"sensor.gas": []})),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let err = f.cycle(HTML, "sensor.gas", &start).await;
    assert!(matches!(err, Err(AppError::Internal(_))), "{err:?}");
    assert!(!f.mock.lock().unwrap().commands.is_empty());
}

#[tokio::test]
async fn cycle_rejects_partial_current_coverage() {
    let start = test_cycle_start();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let window = cycle_window(&start, now).unwrap();
    let cutoff = window.current_start + ((now - window.current_start) / 3600) * 3600;
    let mut rows = Vec::new();
    let mut at = window.current_start + 3600;
    while at < cutoff {
        rows.push(hourly(at, 1.0, 1.0));
        at += 3600;
    }
    let f = fixture_with(MockCycle {
        stats: Some(json!({ "sensor.gas": rows })),
        ..Default::default()
    })
    .await;
    f.allow_viewer().await;
    let err = f.cycle(HTML, "sensor.gas", &start).await;
    assert!(matches!(err, Err(AppError::Internal(_))), "{err:?}");
}

#[tokio::test]
async fn cycle_rejects_after_session_revocation_or_role_demotion() {
    for (sql, forbidden_like) in [
        ("DELETE FROM sessions", "unauthorized"),
        ("DELETE FROM bucket_user_roles", "forbidden"),
    ] {
        // A fresh fixture per case keeps the mock mutation isolated.
        let start = test_cycle_start();
        let (_, _, stats) = statistics(&start);
        let f = fixture_with(MockCycle {
            stats: Some(stats),
            mutation: Some(sql.to_string()),
            ..Default::default()
        })
        .await;
        f.allow_viewer().await;
        let (token, _) = auth::create_session(&f.state.pool, "u", 3600)
            .await
            .unwrap();
        let current = f.session_user(&token).await;
        let scope = DashboardScope::Global;
        let result =
            dashboard_cycle(&f.state, HTML, &scope, &current, "sensor.gas", &start, "s").await;
        match forbidden_like {
            "unauthorized" => assert!(
                matches!(result, Err(AppError::Unauthorized(_))),
                "{result:?}"
            ),
            _ => assert!(matches!(result, Err(AppError::Forbidden(_))), "{result:?}"),
        }
        assert!(!f.mock.lock().unwrap().commands.is_empty());
    }
}

#[tokio::test]
async fn cycle_start_accepts_mm_dd_and_rejects_bad_values() {
    // Pure boundary check through the exported window helper.
    let now = OffsetDateTime::now_utc().unix_timestamp();
    assert!(cycle_window("06-13", now).is_ok());
    for bad in ["", "6-13", "06-32", "13-01", "06-13T00:00", "02-29"] {
        assert!(cycle_window(bad, now).is_err(), "{bad}");
    }
    // Keep Date/Month imports exercised for the helper's calendar semantics.
    let _ = Date::from_calendar_date(2024, Month::June, 13).unwrap();
}

#[tokio::test]
async fn cycle_rejects_a_mismatched_source_site_before_contacting_home_assistant() {
    let start = test_cycle_start();
    let f = fixture().await;
    f.allow_viewer().await;
    let scope = DashboardScope::Global;
    let result = dashboard_cycle(
        &f.state,
        HTML,
        &scope,
        &f.user,
        "sensor.gas",
        &start,
        "other-site",
    )
    .await;
    assert!(matches!(result, Err(AppError::Forbidden(_))), "{result:?}");
    assert!(f.mock.lock().unwrap().commands.is_empty());
}
