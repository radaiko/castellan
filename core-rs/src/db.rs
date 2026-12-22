//! SQLite pool setup and embedded migrations.
//! Source-available, All Rights Reserved (see LICENSE).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Connection, SqlitePool};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Private staging directory beside the database file holding a copy used for
/// safe inspection. Staging on the database's own writable volume avoids
/// depending on a small/read-only `/tmp` (for example a size-limited tmpfs in a
/// container) and avoids cross-filesystem copies.
struct InspectDir {
    path: Option<PathBuf>,
}

impl InspectDir {
    fn create(parent: &Path) -> Result<Self, BoxError> {
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = std::fs::DirBuilder::new();
            // Applied atomically at mkdir time (never a broad directory that is
            // narrowed afterwards), then verified below before use.
            builder.mode(0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();

        for _ in 0..10 {
            let path = parent.join(format!(".castellan-db-inspect-{}", uuid::Uuid::new_v4()));
            // `create` refuses an existing path (including a symlink).
            match builder.create(&path) {
                Ok(()) => {
                    let metadata = match std::fs::symlink_metadata(&path) {
                        Ok(metadata) => metadata,
                        Err(err) => {
                            let _ = std::fs::remove_dir_all(&path);
                            return Err(format!(
                                "could not verify inspection staging directory {}: {}",
                                path.display(),
                                err
                            )
                            .into());
                        }
                    };
                    if !metadata.is_dir() {
                        let _ = std::fs::remove_dir_all(&path);
                        return Err(format!(
                            "inspection staging path {} is not a directory",
                            path.display()
                        )
                        .into());
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = metadata.permissions().mode() & 0o777;
                        if mode != 0o700 {
                            let _ = std::fs::remove_dir_all(&path);
                            return Err(format!(
                                "inspection staging directory {} has mode {:o}, expected 0700; \
                                 refusing to stage database contents",
                                path.display(),
                                mode
                            )
                            .into());
                        }
                    }
                    return Ok(Self { path: Some(path) });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!(
                        "could not create a private inspection directory in {}: {}",
                        parent.display(),
                        err
                    )
                    .into())
                }
            }
        }
        Err(format!(
            "could not create a private inspection directory in {}",
            parent.display()
        )
        .into())
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("inspection directory is present until cleanup")
    }

    /// Remove the staging directory and everything in it, reporting failure so
    /// the caller does not silently leave a copy of the database behind.
    fn cleanup(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                self.path = None;
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.path = None;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

impl Drop for InspectDir {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Directory containing the database file, used as the staging parent. A bare
/// relative filename has an empty parent; stage in the current directory.
fn staging_parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Copy a database file into the private staging directory. The destination is
/// created with `create_new` (refusing pre-existing files/symlinks) and, on
/// Unix, mode 0600 rather than inheriting the source's permissions, which may
/// be world-readable.
fn copy_private_file(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::io::Write;

    let mut source_file = std::fs::File::open(source)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut target_file = options.open(target)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = target_file.metadata()?.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "inspection copy {} has mode {:o}, expected 0600; refusing to continue",
                    target.display(),
                    mode
                ),
            ));
        }
    }
    std::io::copy(&mut source_file, &mut target_file)?;
    target_file.flush()?;
    Ok(())
}

fn copy_sidecar_if_present(source: &Path, target: &Path) -> std::io::Result<()> {
    match copy_private_file(source, target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Copy the database and its journal sidecars into `inspect_dir`, then inspect
/// the disposable copy with SQLite. The copy is opened read-write inside the
/// private directory so SQLite can recover committed WAL frames there (creating
/// its own `-shm` sidecar in that directory) without modifying the original.
async fn inspect_staged_copy(
    path: &Path,
    inspect_dir: &InspectDir,
) -> Result<(i64, i64), BoxError> {
    let inspect_path = inspect_dir.path().join("inspect.db");
    copy_private_file(path, &inspect_path)?;
    for suffix in ["-wal", "-journal"] {
        let mut source = path.as_os_str().to_os_string();
        source.push(suffix);
        let source = PathBuf::from(source);
        let mut target = inspect_path.as_os_str().to_os_string();
        target.push(suffix);
        let target = PathBuf::from(target);
        copy_sidecar_if_present(&source, &target)?;
    }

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
    let _ = conn.close().await;
    match inspected {
        Ok(inspected) => Ok(inspected),
        Err(err) => Err(format!(
            "database {} could not be inspected safely as SQLite ({}); \
             refusing to modify it",
            path.display(),
            err
        )
        .into()),
    }
}

/// Preflight an existing database *before* opening it with SQLite's writable
/// connect options. `journal_mode(Wal)` can rewrite the database header and
/// create `-wal`/`-shm` sidecars just by connecting, so checking after that
/// would already have modified a legacy database we are supposed to reject.
///
/// To inspect committed-but-uncheckpointed WAL frames without touching the
/// original, this copies the main database file plus any `-wal`/`-journal`
/// sidecar into a private 0700 staging directory beside the database file (same
/// writable volume, so staging does not depend on `/tmp`) and inspects that copy
/// with SQLite. The original file bytes, header, permissions and sidecars are
/// never opened writable, checkpointed or locked. It refuses non-SQLite files
/// and any SQLite database that already has schema tables without Rust's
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

    let mut inspect_dir = InspectDir::create(staging_parent(path))?;
    let inspected = inspect_staged_copy(path, &inspect_dir).await;
    let cleanup = inspect_dir.cleanup();
    let (tables, has_migration_history) = match (inspected, cleanup) {
        (Ok(inspected), Ok(())) => inspected,
        (Ok(_), Err(err)) => {
            return Err(format!(
                "database {} was inspected but the staging directory could not be removed ({})",
                path.display(),
                err
            )
            .into());
        }
        (Err(err), Ok(())) => return Err(err),
        (Err(err), Err(cleanup_err)) => {
            return Err(format!(
                "{}; additionally could not remove the inspection staging directory ({})",
                err, cleanup_err
            )
            .into());
        }
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_parent_for_bare_filename_is_current_directory() {
        assert_eq!(staging_parent(Path::new("castellan.db")), Path::new("."));
        assert_eq!(
            staging_parent(Path::new("/data/castellan.db")),
            Path::new("/data")
        );
    }

    #[test]
    fn staging_directory_is_created_private_beside_database_and_cleaned_up() {
        let parent = tempfile::tempdir().unwrap();
        let mut stage = InspectDir::create(parent.path()).unwrap();
        let path = stage.path().to_path_buf();
        assert_eq!(path.parent(), Some(parent.path()));
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o700,
                "staging directory must be owner-only"
            );
        }

        // A loosely-permissioned source database must not make the inspection
        // copy world-readable, and the original must not be chmodded.
        let source = parent.path().join("source.db");
        std::fs::write(&source, b"source database bytes").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let target = path.join("inspect.db");
        copy_private_file(&source, &target).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&target), 0o600, "inspection copy must be owner-only");
            assert_eq!(
                mode(&source),
                0o644,
                "original database mode must stay unchanged"
            );
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"source database bytes");

        stage.cleanup().unwrap();
        assert!(!path.exists(), "cleanup must remove the staging directory");
        drop(stage);
        assert!(!path.exists());
    }

    #[test]
    fn staging_directory_drop_cleans_up_after_error() {
        let parent = tempfile::tempdir().unwrap();
        let stage = InspectDir::create(parent.path()).unwrap();
        let path = stage.path().to_path_buf();
        let copy = path.join("inspect.db");
        std::fs::write(parent.path().join("source.db"), b"data").unwrap();
        copy_private_file(&parent.path().join("source.db"), &copy).unwrap();
        assert!(copy.exists());
        drop(stage);
        assert!(
            !path.exists(),
            "dropping after an error must remove the copy"
        );
    }
}
