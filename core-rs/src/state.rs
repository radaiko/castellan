//! Shared application state.
//! Source-available, All Rights Reserved (see LICENSE).

use std::sync::Arc;

use sqlx::SqlitePool;

use crate::auth;
use crate::config::Config;
use crate::throttle::LoginThrottle;

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    /// A throwaway Argon2id hash used to keep login timing comparable when the
    /// username does not exist. Never matches any real password.
    pub dummy_hash: Arc<String>,
    pub login_throttle: Arc<LoginThrottle>,
}

impl AppState {
    pub fn new(pool: SqlitePool, config: Config) -> Self {
        let dummy_hash = auth::hash_password_blocking("castellan-dummy-password-timing-equalizer")
            .unwrap_or_default();
        Self {
            pool,
            config: Arc::new(config),
            dummy_hash: Arc::new(dummy_hash),
            login_throttle: Arc::new(LoginThrottle::new()),
        }
    }
}
