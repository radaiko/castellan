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
/// Maximum number of live dashboard snapshot requests admitted at once
/// (global, all users, all sites). Requests over this bound fail fast with
/// HTTP 429 instead of queueing unbounded fan-out work.
pub const MAX_CONCURRENT_LIVE_REQUESTS: usize = 8;
/// Maximum number of outbound Home Assistant state fetches in flight at once
/// from live dashboard snapshots (global, all users, all sites). This caps the
/// total request amplification across concurrent dashboards regardless of how
/// many entity bindings each dashboard contains.
pub const MAX_CONCURRENT_LIVE_FETCHES: usize = 16;
/// Maximum concurrent outbound allowlisted dashboard actions. Bounds
/// simultaneous HA service calls; callers over the bound get HTTP 429.
const MAX_CONCURRENT_HISTORY: usize = 4;
const MAX_HISTORY_PER_USER: usize = 2;
pub const MAX_CONCURRENT_ACTIONS: usize = 8;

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

/// One in-flight history request; released on drop.
pub struct HistorySlot {
    users: Arc<std::sync::Mutex<HashMap<String, usize>>>,
    user_id: String,
    _permit: OwnedSemaphorePermit,
}

impl Drop for HistorySlot {
    fn drop(&mut self) {
        let mut users = self.users.lock().expect("history users");
        if let Some(count) = users.get_mut(&self.user_id) {
            *count -= 1;
            if *count == 0 {
                users.remove(&self.user_id);
            }
        }
    }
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
    /// Shared HTTP client for Home Assistant connector calls (read-only sync plus
    /// the allowlisted dashboard action path).
    pub http: reqwest::Client,
    /// Bounds concurrent syncs so hostile/slow HA endpoints cannot pile up
    /// memory or hold the SQLite writer indefinitely.
    pub sync_slots: Arc<Semaphore>,
    /// Bounds concurrent live dashboard snapshot requests (admission). Kept
    /// separate from `live_fetch_slots` so an admitted request can wait for
    /// fetch capacity without holding an unbounded queue of requests.
    pub live_request_slots: Arc<Semaphore>,
    /// Global cap on concurrent outbound HA state fetches issued by live
    /// dashboard snapshots.
    pub live_fetch_slots: Arc<Semaphore>,
    /// Briefly shared per-site state lists for dashboard list widgets.
    pub states_cache: Arc<crate::lists::StatesCache>,
    /// Global cap on concurrent history requests (large bodies).
    pub history_slots: Arc<Semaphore>,
    /// In-flight history requests per user id.
    history_users: Arc<std::sync::Mutex<HashMap<String, usize>>>,
    /// Global cap on concurrent outbound dashboard service calls.
    pub action_slots: Arc<Semaphore>,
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
            live_request_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_LIVE_REQUESTS)),
            live_fetch_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_LIVE_FETCHES)),
            states_cache: Arc::default(),
            history_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_HISTORY)),
            history_users: Arc::default(),
            action_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_ACTIONS)),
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

    /// Reserve a live dashboard snapshot admission slot without queueing: when
    /// saturated the request fails fast with HTTP 429 + `Retry-After` instead
    /// of piling up outbound Home Assistant fan-out work.
    pub fn try_live_request_slot(&self) -> Result<OwnedSemaphorePermit, AppError> {
        Arc::clone(&self.live_request_slots)
            .try_acquire_owned()
            .map_err(|_| AppError::TooManyRequests {
                retry_after_secs: 1,
            })
    }

    /// Fail fast when too many history requests are in flight, overall or for
    /// this user.
    pub fn try_history_slot(&self, user_id: &str) -> Result<HistorySlot, AppError> {
        let busy = || AppError::TooManyRequests {
            retry_after_secs: 2,
        };
        let permit = Arc::clone(&self.history_slots)
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let mut users = self.history_users.lock().expect("history users");
        let count = users.entry(user_id.to_string()).or_default();
        if *count >= MAX_HISTORY_PER_USER {
            return Err(busy());
        }
        *count += 1;
        Ok(HistorySlot {
            users: Arc::clone(&self.history_users),
            user_id: user_id.to_string(),
            _permit: permit,
        })
    }

    /// Reserve an outbound dashboard action slot without queueing.
    pub fn try_action_slot(&self) -> Result<OwnedSemaphorePermit, AppError> {
        Arc::clone(&self.action_slots)
            .try_acquire_owned()
            .map_err(|_| AppError::TooManyRequests {
                retry_after_secs: 1,
            })
    }

    /// Reserve one global outbound live-fetch slot. Waiting is bounded by the
    /// admission bound above; dropping the returned permit or cancelling the
    /// awaiting future releases the slot without leaks.
    pub async fn acquire_live_fetch_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.live_fetch_slots)
            .acquire_owned()
            .await
            .expect("live fetch slots are never closed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_user_cannot_hold_every_history_slot() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let state = AppState::new(pool, Config::for_tests("unused.db"));
        let first = state.try_history_slot("a").unwrap();
        let _second = state.try_history_slot("a").unwrap();
        assert!(state.try_history_slot("a").is_err());
        let _other = state.try_history_slot("b").unwrap();
        drop(first);
        assert!(state.try_history_slot("a").is_ok());
    }

    #[tokio::test]
    async fn action_slots_fail_fast_and_release_on_drop() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let state = AppState::new(pool, Config::for_tests("unused.db"));
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_ACTIONS {
            permits.push(state.try_action_slot().expect("slot available"));
        }
        assert!(matches!(
            state.try_action_slot(),
            Err(AppError::TooManyRequests { .. })
        ));
        drop(permits);
        assert!(state.try_action_slot().is_ok());
    }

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

    #[tokio::test]
    async fn live_request_admission_fails_fast_and_releases_on_drop() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let state = AppState::new(pool, Config::for_tests("unused.db"));
        assert_eq!(
            state.live_request_slots.available_permits(),
            MAX_CONCURRENT_LIVE_REQUESTS
        );
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_LIVE_REQUESTS {
            held.push(state.try_live_request_slot().expect("slot available"));
        }
        assert_eq!(state.live_request_slots.available_permits(), 0);
        let err = state
            .try_live_request_slot()
            .expect_err("saturated admission must fail fast");
        assert!(matches!(
            err,
            AppError::TooManyRequests {
                retry_after_secs: 1
            }
        ));
        // Dropping one admitted request's permit frees exactly one slot.
        held.pop();
        assert_eq!(state.live_request_slots.available_permits(), 1);
        let extra = state.try_live_request_slot().expect("slot released");
        drop(extra);
        drop(held);
        assert_eq!(
            state.live_request_slots.available_permits(),
            MAX_CONCURRENT_LIVE_REQUESTS
        );
    }

    #[tokio::test]
    async fn live_fetch_bound_holds_and_cancelled_waiter_does_not_consume_slot() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let state = AppState::new(pool, Config::for_tests("unused.db"));
        assert_eq!(
            state.live_fetch_slots.available_permits(),
            MAX_CONCURRENT_LIVE_FETCHES
        );

        // Occupy every global fetch slot and keep the holders alive.
        let holders = Arc::new(Notify::new());
        let acquired = Arc::new(tokio::sync::Semaphore::new(0));
        let mut tasks = Vec::new();
        for _ in 0..MAX_CONCURRENT_LIVE_FETCHES {
            let state = state.clone();
            let holders = Arc::clone(&holders);
            let acquired = Arc::clone(&acquired);
            tasks.push(tokio::spawn(async move {
                let permit = state.acquire_live_fetch_slot().await;
                acquired.add_permits(1);
                holders.notified().await;
                drop(permit);
            }));
        }
        let mut acquired_witnesses = Vec::new();
        for _ in 0..MAX_CONCURRENT_LIVE_FETCHES {
            acquired_witnesses.push(acquired.acquire().await.unwrap());
        }
        assert_eq!(acquired.available_permits(), 0);
        assert_eq!(state.live_fetch_slots.available_permits(), 0);

        // A further acquirer must queue rather than exceed the global bound.
        let waiter_slot = Arc::new(tokio::sync::Semaphore::new(0));
        let waiting_state = state.clone();
        let waiting_acquired = Arc::clone(&waiter_slot);
        let mut waiter = tokio::spawn(async move {
            let _permit = waiting_state.acquire_live_fetch_slot().await;
            waiting_acquired.add_permits(1);
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut waiter)
                .await
                .is_err(),
            "17th fetch must stay queued while all 16 slots are held"
        );
        assert_eq!(waiter_slot.available_permits(), 0);

        // Cancelling the queued acquirer must not leak or consume a slot.
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert_eq!(state.live_fetch_slots.available_permits(), 0);

        // Releasing the holders restores every slot; the cancelled waiter never
        // took one.
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        assert_eq!(
            state.live_fetch_slots.available_permits(),
            MAX_CONCURRENT_LIVE_FETCHES
        );
        assert_eq!(waiter_slot.available_permits(), 0);
        let reclaimed = state.acquire_live_fetch_slot().await;
        assert_eq!(
            state.live_fetch_slots.available_permits(),
            MAX_CONCURRENT_LIVE_FETCHES - 1
        );
        drop(reclaimed);
        assert_eq!(
            state.live_fetch_slots.available_permits(),
            MAX_CONCURRENT_LIVE_FETCHES
        );
    }
}
