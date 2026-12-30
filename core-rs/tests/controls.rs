//! Slider actions: fixed server-side limits, interacter role, exact payloads.
//! Source-available, All Rights Reserved (see LICENSE).

use std::sync::{Arc, Mutex};

use axum::extract::Path;
use axum::routing::{get, post};
use axum::{Json, Router};
use castellan_core::auth::{self, CurrentUser};
use castellan_core::config::Config;
use castellan_core::db;
use castellan_core::error::AppError;
use castellan_core::live::perform_value_action;
use castellan_core::models::UserView;
use castellan_core::state::AppState;
use serde_json::{json, Value};

const ENV_NAME: &str = "TEST_CONTROLS_HA_TOKEN";

struct Fixture {
    state: AppState,
    user: CurrentUser,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    _dir: tempfile::TempDir,
}

async fn fixture(unit: &'static str, role: &str, climate: Value) -> Fixture {
    std::env::set_var(ENV_NAME, "controls-test-token");
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let recorded = calls.clone();
    let app =
        Router::new()
            .route(
                "/api/config",
                get(move || async move { Json(json!({ "unit_system": { "temperature": unit } })) }),
            )
            .route(
                "/api/states/{id}",
                get(move |Path(id): Path<String>| async move {
                    Json(json!({ "entity_id": id, "state": "heat", "attributes": climate }))
                }),
            )
            .route(
                "/api/services/{domain}/{service}",
                post(
                    move |Path((domain, service)): Path<(String, String)>,
                          Json(body): Json<Value>| async move {
                        recorded
                            .lock()
                            .unwrap()
                            .push((format!("{domain}.{service}"), body));
                        Json(json!([]))
                    },
                ),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_tests(dir.path().join("controls.db"));
    config.allowed_token_envs = vec![ENV_NAME.to_string()];
    let pool = db::connect(&config.db_path).await.unwrap();
    let state = AppState::new(pool.clone(), config);
    let now = auth::now_iso();
    for sql in [
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES ('u', 'person', 'x', 0, 1, ?1, ?1)",
        "INSERT INTO buckets (id, name, is_system, created_at, updated_at) VALUES ('b', 'B', 0, ?1, ?1)",
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) VALUES ('s', 'S', ?2, ?3, ?1, ?1)",
        "INSERT INTO devices (site_id, device_id, name, bucket_id, carries_camera) VALUES ('s', 'd', 'D', 'b', 0)",
        "INSERT INTO entities (site_id, entity_id, domain, device_id) VALUES ('s', 'light.l', 'light', 'd')",
        "INSERT INTO entities (site_id, entity_id, domain, device_id) VALUES ('s', 'climate.c', 'climate', 'd')",
    ] {
        sqlx::query(sql)
            .bind(&now)
            .bind(format!("http://{addr}"))
            .bind(ENV_NAME)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES ('b', 'u', ?)")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    let (token, _) = auth::create_session(&pool, "u", 3600).await.unwrap();
    let security_version: i64 =
        sqlx::query_scalar("SELECT security_version FROM users WHERE id = 'u'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let row = sqlx::query(
        "SELECT id, username, display_name, is_admin, is_active, kind, created_at, updated_at, last_login_at \
         FROM users WHERE id = 'u'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    Fixture {
        state,
        user: CurrentUser {
            user: UserView::from_row(&row).unwrap(),
            token_hash: auth::sha256_hex(&token),
            security_version,
        },
        calls,
        _dir: dir,
    }
}

impl Fixture {
    async fn run(&self, entity: &str, action: &str, value: Option<f64>) -> Result<Value, AppError> {
        perform_value_action(&self.state, "s", &self.user, entity, action, value).await
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

fn thermostat() -> Value {
    json!({ "temperature": 20.0, "min_temp": 7.0, "max_temp": 35.0 })
}

#[tokio::test]
async fn values_within_limits_are_sent_exactly() {
    let f = fixture("°C", "interacter", thermostat()).await;
    f.run("light.l", "set_brightness", Some(40.0))
        .await
        .unwrap();
    f.run("climate.c", "set_temperature", Some(21.5))
        .await
        .unwrap();
    assert_eq!(
        f.calls(),
        vec![
            (
                "light.turn_on".into(),
                json!({"entity_id": "light.l", "brightness_pct": 40})
            ),
            (
                "climate.set_temperature".into(),
                json!({"entity_id": "climate.c", "temperature": 21.5})
            ),
        ]
    );
}

#[tokio::test]
async fn bad_values_and_mismatched_actions_never_reach_home_assistant() {
    let f = fixture("°C", "interacter", thermostat()).await;
    for (entity, action, value) in [
        ("light.l", "set_brightness", None),
        ("light.l", "set_brightness", Some(0.0)),
        ("light.l", "set_brightness", Some(101.0)),
        ("light.l", "set_brightness", Some(50.5)),
        ("light.l", "set_brightness", Some(f64::NAN)),
        ("light.l", "set_temperature", Some(20.0)),
        ("light.l", "toggle", Some(1.0)),
        ("climate.c", "set_temperature", Some(30.5)),
        ("climate.c", "set_temperature", Some(6.5)),
        ("climate.c", "set_temperature", Some(20.3)),
        ("climate.c", "turn_off", None),
    ] {
        let err = f.run(entity, action, value).await;
        assert!(
            matches!(err, Err(AppError::Unprocessable(_))),
            "{action} {value:?}: {err:?}"
        );
    }
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn viewers_cannot_move_sliders() {
    let f = fixture("°C", "viewer", thermostat()).await;
    for (entity, action) in [
        ("light.l", "set_brightness"),
        ("climate.c", "set_temperature"),
    ] {
        let err = f.run(entity, action, Some(20.0)).await;
        assert!(matches!(err, Err(AppError::Forbidden(_))), "{err:?}");
    }
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn temperature_limits_follow_unit_and_device() {
    let f = fixture(
        "°F",
        "interacter",
        json!({"temperature": 70, "min_temp": 45, "max_temp": 95}),
    )
    .await;
    f.run("climate.c", "set_temperature", Some(72.0))
        .await
        .unwrap();
    assert!(f
        .run("climate.c", "set_temperature", Some(90.0))
        .await
        .is_err());
    assert_eq!(f.calls().len(), 1);

    // Unknown unit, or no single target temperature: fail closed.
    for (unit, attributes) in [("K", thermostat()), ("°C", json!({"target_temp_low": 18}))] {
        let f = fixture(unit, "interacter", attributes).await;
        assert!(f
            .run("climate.c", "set_temperature", Some(20.0))
            .await
            .is_err());
        assert!(f.calls().is_empty());
    }
}
