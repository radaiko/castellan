//! A hanging site must not stack list requests behind one another.
//! Source-available, All Rights Reserved (see LICENSE).

use std::time::{Duration, Instant};

use axum::routing::get;
use axum::Router;
use castellan_core::auth;
use castellan_core::config::Config;
use castellan_core::dashboards::DashboardScope;
use castellan_core::db;
use castellan_core::live::live_config_global;
use castellan_core::models::UserView;
use castellan_core::state::AppState;

const ENV_NAME: &str = "TEST_LISTS_HA_TOKEN";

#[tokio::test]
async fn a_hanging_site_does_not_serialize_list_requests() {
    std::env::set_var(ENV_NAME, "lists-test-token");
    let app = Router::new().route(
        "/api/states",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            "[]"
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_tests(dir.path().join("lists.db"));
    config.allowed_token_envs = vec![ENV_NAME.to_string()];
    let pool = db::connect(&config.db_path).await.unwrap();
    let state = AppState::new(pool.clone(), config);
    let now = auth::now_iso();
    for sql in [
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES ('u', 'admin', 'x', 1, 1, ?1, ?1)",
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) VALUES ('s', 'S', ?2, ?3, ?1, ?1)",
        "INSERT INTO entities (site_id, entity_id, domain) VALUES ('s', 'light.l', 'light')",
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
    let user = UserView::from_row(&row).unwrap();
    let html = "<div data-castellan-widget=\"list\" data-castellan-list=\"domain=light\"></div>";

    let started = Instant::now();
    let one = || async {
        let out = live_config_global(&state, &user, html, &DashboardScope::Global)
            .await
            .unwrap();
        assert_eq!(out["lists"]["domain=light"]["offline"], true);
    };
    tokio::join!(one(), one(), one(), one());
    assert!(
        started.elapsed() < Duration::from_secs(18),
        "{:?}",
        started.elapsed()
    );
    // The failure is remembered, so the next request does not wait again.
    let again = Instant::now();
    one().await;
    assert!(
        again.elapsed() < Duration::from_secs(1),
        "{:?}",
        again.elapsed()
    );
}
