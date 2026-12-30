//! API view models. Password hashes never appear in these types.
//! Source-available, All Rights Reserved (see LICENSE).

use serde::Serialize;
use sqlx::sqlite::SqliteRow;
use sqlx::Row;

#[derive(Debug, Clone, Serialize)]
pub struct UserView {
    pub id: String,
    pub username: String,
    pub display_name: Option<String>,
    pub is_admin: bool,
    pub is_active: bool,
    /// Account kind: `adult`, `child` or `guest`.
    pub kind: String,
    pub created_at: String,
    pub updated_at: String,
    pub last_login_at: Option<String>,
}

impl UserView {
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            username: row.try_get("username")?,
            display_name: row.try_get("display_name")?,
            is_admin: row.try_get::<i64, _>("is_admin")? != 0,
            is_active: row.try_get::<i64, _>("is_active")? != 0,
            kind: row.try_get("kind")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            last_login_at: row.try_get("last_login_at")?,
        })
    }
}

/// Internal user record including the password hash. Deliberately has no
/// `Debug` implementation so it cannot be logged accidentally.
#[derive(Clone)]
pub struct UserRecord {
    pub view: UserView,
    pub password_hash: String,
    /// Monotonic account security version (see migration 0005).
    pub security_version: i64,
}

impl UserRecord {
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            view: UserView::from_row(row)?,
            password_hash: row.try_get("password_hash")?,
            security_version: row.try_get("security_version")?,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub member_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

impl GroupView {
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            member_count: row.try_get("member_count")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// Column list for sites joined with site_status (aliased `s` / `st`).
pub const SITE_COLUMNS: &str = "s.id AS id, s.name AS name, s.url AS url, \
    s.token_env AS token_env, s.token_ciphertext IS NOT NULL AS token_stored, \
    s.created_at AS created_at, s.updated_at AS updated_at, \
    coalesce(st.ok, 0) AS ok, st.ha_version AS ha_version, st.location_name AS location_name, \
    coalesce(st.entity_count, 0) AS entity_count, \
    coalesce(st.unavailable_count, 0) AS unavailable_count, \
    coalesce(st.area_count, 0) AS area_count, coalesce(st.floor_count, 0) AS floor_count, \
    st.last_seen_at AS last_seen_at, st.error AS error";

#[derive(Debug, Clone, Serialize)]
pub struct SiteView {
    pub id: String,
    pub name: String,
    pub url: String,
    /// Legacy environment variable name (never the token). `None` when the
    /// token is stored encrypted in the database instead.
    pub token_env: Option<String>,
    /// True when an encrypted Home Assistant token is stored for this site.
    /// The token itself is never returned by the API.
    pub token_stored: bool,
    pub created_at: String,
    pub updated_at: String,
    pub ok: bool,
    pub ha_version: Option<String>,
    pub location_name: Option<String>,
    pub entity_count: i64,
    pub unavailable_count: i64,
    pub area_count: i64,
    pub floor_count: i64,
    pub last_seen_at: Option<String>,
    pub error: Option<String>,
}

impl SiteView {
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let token_stored = row.try_get::<i64, _>("token_stored")? != 0;
        let raw_token_env: String = row.try_get("token_env")?;
        let token_env = if token_stored {
            None
        } else {
            Some(raw_token_env)
        };
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            url: row.try_get("url")?,
            token_env,
            token_stored,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            ok: row.try_get::<i64, _>("ok")? != 0,
            ha_version: row.try_get("ha_version")?,
            location_name: row.try_get("location_name")?,
            entity_count: row.try_get("entity_count")?,
            unavailable_count: row.try_get("unavailable_count")?,
            area_count: row.try_get("area_count")?,
            floor_count: row.try_get("floor_count")?,
            last_seen_at: row.try_get("last_seen_at")?,
            error: row.try_get("error")?,
        })
    }
}

/// Reduced non-admin representation of a site. Deliberately excludes the
/// connection URL, token environment-variable name, HA version/location,
/// error text and aggregate inventory counts (counts could reveal devices the
/// caller has no grant for).
#[derive(Debug, Clone, Serialize)]
pub struct SiteSummary {
    pub id: String,
    pub name: String,
    pub ok: bool,
}

impl From<&SiteView> for SiteSummary {
    fn from(site: &SiteView) -> Self {
        Self {
            id: site.id.clone(),
            name: site.name.clone(),
            ok: site.ok,
        }
    }
}

/// Internal sync record (no status). Has no `Debug` to keep it out of logs.
#[derive(Clone)]
pub struct SiteRecord {
    pub id: String,
    pub url: String,
    pub token_env: String,
    /// Sealed token (`v1:<nonce>:<ciphertext>`); never logged.
    pub token_ciphertext: Option<String>,
    /// Bumped on every site PATCH; in-flight syncs for older revisions are
    /// discarded instead of overwriting newer state.
    pub revision: i64,
}

/// Column list shared by user queries (no password_hash).
pub const USER_COLUMNS: &str =
    "id, username, display_name, is_admin, is_active, kind, created_at, updated_at, last_login_at";

/// Column list for `users` aliased as `u` in joins (no password_hash).
pub const USER_COLUMNS_ALIASED: &str = "u.id AS id, u.username AS username, \
    u.display_name AS display_name, u.is_admin AS is_admin, u.is_active AS is_active, \
    u.kind AS kind, \
    u.created_at AS created_at, u.updated_at AS updated_at, u.last_login_at AS last_login_at";
