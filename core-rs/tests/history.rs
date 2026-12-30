//! History authorization: bound entities only, per-viewer visibility.
//! Source-available, All Rights Reserved (see LICENSE).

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
use serde_json::json;

const ENV_NAME: &str = "TEST_HISTORY_HA_TOKEN";
const HTML: &str =
    "<div data-castellan-widget=\"history\" data-castellan-entity=\"sensor.temp\"></div>";

struct Fixture {
    state: AppState,
    user: UserView,
    _dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    std::env::set_var(ENV_NAME, "history-test-token");
    let app = Router::new().route(
        "/api/history/period/{start}",
        get(|| async {
            Json(json!([[{"state": "21.5", "last_changed": "2000-01-01T00:00:00+00:00"}]]))
        }),
    );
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
        _dir: dir,
    }
}

impl Fixture {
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

    sqlx::query(
        "INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES ('b', 'u', 'viewer')",
    )
    .execute(&f.state.pool)
    .await
    .unwrap();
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
