//! HTTP routes. Source-available, All Rights Reserved (see LICENSE).

pub mod auth;
pub mod groups;
pub mod users;

use axum::extract::State;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::state::AppState;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/v1/auth/login", post(auth::login))
        .route("/api/v1/auth/logout", post(auth::logout))
        .route("/api/v1/auth/me", get(auth::me))
        .route("/api/v1/auth/password", post(auth::change_own_password))
        .route(
            "/api/v1/users",
            get(users::list_users).post(users::create_user),
        )
        .route(
            "/api/v1/users/{id}",
            get(users::get_user)
                .patch(users::update_user)
                .delete(users::delete_user),
        )
        .route(
            "/api/v1/users/{id}/password",
            post(users::admin_set_password),
        )
        .route("/api/v1/users/{id}/groups", get(users::user_groups))
        .route(
            "/api/v1/groups",
            get(groups::list_groups).post(groups::create_group),
        )
        .route(
            "/api/v1/groups/{id}",
            get(groups::get_group)
                .patch(groups::update_group)
                .delete(groups::delete_group),
        )
        .route("/api/v1/groups/{id}/members", get(groups::list_members))
        .route(
            "/api/v1/groups/{id}/members/{user_id}",
            put(groups::add_member).delete(groups::remove_member),
        )
        .with_state(state)
}

async fn healthz(State(_state): State<AppState>) -> Json<Value> {
    Json(json!({ "ok": true, "version": crate::VERSION }))
}
