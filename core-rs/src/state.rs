//! Shared application state.
//! Source-available, All Rights Reserved (see LICENSE).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use sqlx::SqlitePool;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::auth;
use crate::config::Config;
use crate::error::AppError;
use crate::throttle::LoginThrottle;

/// Maximum number of Argon2 operations allowed to run concurrently.
const MAX_CONCURRENT_HASHES: usize = 8;
/// Maximum number of site syncs running at once (across all sites).
const MAX_CONCURRENT_SYNCS: usize = 4;

/// Deterministic synchronization gate for regression tests. Production code
/// only pays an `Option` check; when a gate is installed it pauses the first
/// armed request at a named hook until the test releases it, so race tests
/// need no sleeps.
pub struct TestGate {
    armed: AtomicBool,
    reached: Notify,
    proceed: Notify,
}

impl TestGate {
    /// Create a disarmed gate; call [`TestGate::arm`] immediately before the
    /// request that should pause at the hook.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            armed: AtomicBool::new(false),
            reached: Notify::new(),
            proceed: Notify::new(),
        })
    }

    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    pub async fn pass(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.proceed.notified().await;
        }
    }

    pub async fn wait_reached(&self) {
        self.reached.notified().await;
    }

    pub fn release(&self) {
        self.proceed.notify_one();
    }
}

/// Test-only hook points (`#[doc(hidden)]`); unset in normal deployments.
#[derive(Clone, Default)]
pub struct TestHooks {
    pub after_login_verify: Option<Arc<TestGate>>,
    pub after_password_change_verify: Option<Arc<TestGate>>,
    pub after_admin_extract: Option<Arc<TestGate>>,
    pub after_sync_authorize: Option<Arc<TestGate>>,
    pub after_create_site_commit: Option<Arc<TestGate>>,
}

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
    site_locks: Arc<std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>,
    /// Deterministic test hook points; empty in production.
    #[doc(hidden)]
    pub test_hooks: TestHooks,
}

pub struct SiteSyncLock {
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    site_id: String,
    locks: Arc<std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>,
}

impl SiteSyncLock {
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock
            .as_ref()
            .expect("lock exists until drop")
            .lock()
            .await
    }
}

impl Drop for SiteSyncLock {
    fn drop(&mut self) {
        let mut locks = self.locks.lock().expect("site lock map poisoned");
        let lock = self.lock.take().expect("lock exists until drop");
        if Arc::strong_count(&lock) == 1 {
            locks.remove(&self.site_id);
        }
        drop(lock);
    }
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
            test_hooks: TestHooks::default(),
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

    /// Serialize syncs while retaining map entries only for active users.
    pub fn site_sync_lock(&self, site_id: &str) -> SiteSyncLock {
        let mut map = self.site_locks.lock().expect("site lock map poisoned");
        let lock = map.get(site_id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            map.insert(site_id.to_string(), Arc::downgrade(&lock));
            lock
        });
        SiteSyncLock {
            lock: Some(lock),
            site_id: site_id.to_string(),
            locks: Arc::clone(&self.site_locks),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn site_locks_are_shared_and_reclaimed_after_last_user() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let state = AppState::new(pool, Config::for_tests("unused.db"));
        let first = state.site_sync_lock("site");
        let second = state.site_sync_lock("site");
        let guard = first.lock().await;
        assert!(second.lock.as_ref().unwrap().try_lock().is_err());
        drop(guard);
        drop(first);
        assert_eq!(state.site_locks.lock().unwrap().len(), 1);
        drop(second);
        assert!(state.site_locks.lock().unwrap().is_empty());
        for n in 0..1000 {
            drop(state.site_sync_lock(&n.to_string()));
        }
        assert!(state.site_locks.lock().unwrap().is_empty());
    }
}
