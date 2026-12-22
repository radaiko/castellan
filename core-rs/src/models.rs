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
}

impl UserRecord {
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            view: UserView::from_row(row)?,
            password_hash: row.try_get("password_hash")?,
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

/// Column list shared by user queries (no password_hash).
pub const USER_COLUMNS: &str =
    "id, username, display_name, is_admin, is_active, created_at, updated_at, last_login_at";

/// Column list for `users` aliased as `u` in joins (no password_hash).
pub const USER_COLUMNS_ALIASED: &str = "u.id AS id, u.username AS username, \
    u.display_name AS display_name, u.is_admin AS is_admin, u.is_active AS is_active, \
    u.created_at AS created_at, u.updated_at AS updated_at, u.last_login_at AS last_login_at";
