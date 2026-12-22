//! SQLite pool setup and embedded migrations.
//! Source-available, All Rights Reserved (see LICENSE).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Connection, SqlitePool};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Temporary directory holding a private copy used for safe inspection.
struct InspectDir {
    path: PathBuf,
}

impl InspectDir {
    fn create() -> Result<Self, BoxError> {
        for _ in 0..10 {
            let path =
                std::env::temp_dir().join(format!("castellan-db-inspect-{}", uuid::Uuid::new_v4()));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ =
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
                    }
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Err("could not create a private temporary directory to inspect the database".into())
    }
}

impl Drop for InspectDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn copy_sidecar_if_present(source: &Path, target: &Path) -> std::io::Result<()> {
    match std::fs::copy(source, target) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Preflight an existing database *before* opening it with SQLite's writable
/// connect options. `journal_mode(Wal)` can rewrite the database header and
/// create `-wal`/`-shm` sidecars just by connecting, so checking after that
/// would already have modified a legacy database we are supposed to reject.
///
/// To inspect committed-but-uncheckpointed WAL frames without touching the
/// original, this copies the main database file plus any `-wal`/`-journal`
/// sidecar into a private temporary directory and inspects that copy with
/// SQLite. The original file bytes, header, permissions and sidecars are never
/// opened writable, checkpointed or locked. It refuses non-SQLite files and any
/// SQLite database that already has schema tables without Rust's
/// `_sqlx_migrations` history (for example the legacy Python core's
/// `castellan.db`), including tables that only exist in committed WAL frames.
async fn reject_incompatible_existing_database(path: &Path) -> Result<(), BoxError> {
    use std::io::Read;

    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_file() {
        return Err(format!(
            "database path {} is not a regular file; refusing to modify it",
            path.display()
        )
        .into());
    }
    if metadata.len() == 0 {
        return Ok(());
    }

    let mut header = [0u8; 16];
    let mut file = std::fs::File::open(path)?;
    let read = file.read(&mut header)?;
    if read < header.len() || &header != SQLITE_HEADER {
        return Err(format!(
            "database {} is not a SQLite database (or its header is truncated); \
             refusing to modify it",
            path.display()
        )
        .into());
    }
    drop(file);

    let inspect_dir = InspectDir::create()?;
    let inspect_path = inspect_dir.path.join("inspect.db");
    std::fs::copy(path, &inspect_path)?;
    for suffix in ["-wal", "-journal"] {
        let mut source = path.as_os_str().to_os_string();
        source.push(suffix);
        let source = PathBuf::from(source);
        let mut target = inspect_path.as_os_str().to_os_string();
        target.push(suffix);
        let target = PathBuf::from(target);
        copy_sidecar_if_present(&source, &target)?;
    }

    // The copy is disposable: opening it normally lets SQLite recover/apply
    // committed WAL frames (creating its own `-shm` in the private directory),
    // so the schema check below sees committed WAL contents without modifying
    // the original database or its sidecars.
    let options = SqliteConnectOptions::new()
        .filename(&inspect_path)
        .create_if_missing(false);
    let mut conn = match sqlx::SqliteConnection::connect_with(&options).await {
        Ok(conn) => conn,
        Err(err) => {
            return Err(format!(
                "database {} could not be inspected safely as SQLite ({}); \
                 refusing to modify it",
                path.display(),
                err
            )
            .into());
        }
    };
    let inspected = async {
        let tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_one(&mut conn)
        .await?;
        let has_migration_history: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = '_sqlx_migrations'",
        )
        .fetch_one(&mut conn)
        .await?;
        Ok::<_, sqlx::Error>((tables, has_migration_history))
    }
    .await;
    let inspected = match inspected {
        Ok(inspected) => inspected,
        Err(err) => {
            let _ = conn.close().await;
            return Err(format!(
                "database {} could not be inspected safely as SQLite ({}); \
                 refusing to modify it",
                path.display(),
                err
            )
            .into());
        }
    };
    let _ = conn.close().await;
    drop(inspect_dir);
    let (tables, has_migration_history) = inspected;
    if tables > 0 && has_migration_history == 0 {
        return Err(format!(
            "database {} already contains tables but no Rust migration history; \
             it may be a legacy Python (or foreign) database. Rust Core requires \
             its own distinct CASTELLAN_DB file; the existing data was left untouched",
            path.display()
        )
        .into());
    }
    Ok(())
}

pub async fn connect(path: &Path) -> Result<SqlitePool, BoxError> {
    reject_incompatible_existing_database(path).await?;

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
