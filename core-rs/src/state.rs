//! Shared application state.
//! Source-available, All Rights Reserved (see LICENSE).

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::SqlitePool;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::auth;
use crate::config::Config;
use crate::error::AppError;
use crate::throttle::LoginThrottle;

/// Maximum number of Argon2 operations allowed to run concurrently.
const MAX_CONCURRENT_HASHES: usize = 8;
/// Maximum number of site syncs running at once (across all sites).
const MAX_CONCURRENT_SYNCS: usize = 4;

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    /// A throwaway Argon2id hash used to keep login timing comparable when the
    /// username does not exist. Never matches any real password.
    pub dummy_hash: Arc<String>,
    pub login_throttle: Arc<LoginThrottle>,
    /// Bounds concurrent Argon2 operations so unauthenticated login traffic
    /// cannot exhaust CPU/memory or the blocking thread pool.
    pub argon2_slots: Arc<Semaphore>,
    /// Shared HTTP client for read-only Home Assistant connector calls.
    pub http: reqwest::Client,
    /// Bounds concurrent syncs so hostile/slow HA endpoints cannot pile up
    /// memory or hold the SQLite writer indefinitely.
    pub sync_slots: Arc<Semaphore>,
    /// Per-site async mutex family: serializes syncs for the same site.
    site_locks: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl AppState {
    pub fn new(pool: SqlitePool, config: Config) -> Self {
        // Fail closed: a broken dummy hash would break timing equalisation for
        // unknown usernames, so refuse to start instead of silently degrading.
        let dummy_hash = auth::hash_password_blocking("castellan-dummy-password-timing-equalizer")
            .expect("Argon2 dummy hash generation must succeed");
        assert!(
            !auth::verify_password_blocking("not the dummy password", &dummy_hash)
                && dummy_hash.starts_with("$argon2id$"),
            "dummy hash must be a valid Argon2id hash"
        );
        let parallelism = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let slots = parallelism.clamp(1, MAX_CONCURRENT_HASHES);
        Self {
            pool,
            config: Arc::new(config),
            dummy_hash: Arc::new(dummy_hash),
            login_throttle: Arc::new(LoginThrottle::new()),
            argon2_slots: Arc::new(Semaphore::new(slots)),
            http: crate::connector::build_client()
                .expect("HTTP client configuration must be valid"),
            sync_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SYNCS)),
            site_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Reserve a sync slot without queueing; saturated syncs fail fast with
    /// HTTP 429 instead of piling up.
    pub fn try_sync_slot(&self) -> Result<OwnedSemaphorePermit, AppError> {
        Arc::clone(&self.sync_slots)
            .try_acquire_owned()
            .map_err(|_| AppError::TooManyRequests {
                retry_after_secs: 5,
            })
    }

    /// Per-site lock that serializes syncs of one site. The entry is kept for
    /// the process lifetime (bounded by the number of sites ever created).
    pub fn site_sync_lock(&self, site_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.site_locks.lock().expect("site lock map poisoned");
        Arc::clone(
            map.entry(site_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Drop a site's lock entry once no sync holds or waits on it, so deleted
    /// sites do not accumulate in the map.
    pub fn remove_site_sync_lock(&self, site_id: &str) {
        let mut map = self.site_locks.lock().expect("site lock map poisoned");
        if let Some(lock) = map.get(site_id) {
            if Arc::strong_count(lock) == 1 {
                map.remove(site_id);
            }
        }
    }

    /// Reserve a password-hashing slot without queueing: when saturated the
    /// request is rejected with HTTP 429 + `Retry-After` instead of piling up
    /// expensive Argon2 jobs.
    pub fn try_hash_slot(&self) -> Result<OwnedSemaphorePermit, AppError> {
        Arc::clone(&self.argon2_slots)
            .try_acquire_owned()
            .map_err(|_| AppError::TooManyRequests {
                retry_after_secs: 1,
            })
    }
}
