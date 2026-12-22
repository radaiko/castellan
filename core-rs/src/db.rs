//! SQLite pool setup and embedded migrations.
//! Source-available, All Rights Reserved (see LICENSE).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub async fn connect(path: &Path) -> Result<SqlitePool, BoxError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }

    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10));

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    // Refuse to run Rust migrations over a non-Rust/legacy database (for
    // example the Python core's `castellan.db`). Its schema overlaps but is
    // not migration-compatible; failing here with a clear message preserves
    // the existing file untouched instead of attempting a destructive or
    // half-applied migration. Rust deployments must use a distinct DB path.
    let tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_one(&pool)
    .await?;
    let has_migration_history: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master \
         WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(&pool)
    .await?;
    if tables > 0 && has_migration_history == 0 {
        pool.close().await;
        return Err(format!(
            "database {} already contains tables but no Rust migration history; \
             it may be a legacy Python (or foreign) database. Rust Core requires \
             its own distinct CASTELLAN_DB file; the existing data was left untouched",
            path.display()
        )
        .into());
    }

    sqlx::migrate!("./migrations").run(&pool).await?;
    restrict_db_permissions(path);
    Ok(pool)
}

/// The database stores password hashes and session-token hashes, so keep it
/// (and its WAL/SHM sidecars) readable only by the service user.
fn restrict_db_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sidecar = |suffix: &str| -> PathBuf {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            PathBuf::from(name)
        };
        for candidate in [path.to_path_buf(), sidecar("-wal"), sidecar("-shm")] {
            if candidate.exists() {
                let _ =
                    std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}
