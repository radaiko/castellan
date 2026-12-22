//! Visibility rules and shared read helpers for site inventory.
//!
//! Fail closed: admins see everything. A non-admin user sees a device only
//! when a group they belong to has a `device_group_access` row for that
//! site+device and the device is currently present (not marked absent).
//! Entities without a device_id are admin-only. Sites are visible only when
//! they contain at least one visible present device.
//! Source-available, All Rights Reserved (see LICENSE).

use std::collections::HashSet;

use serde::Serialize;
use sqlx::{QueryBuilder, Transaction};
use sqlx::{Row, Sqlite, SqliteConnection};

use crate::auth::CurrentUser;
use crate::error::AppError;
use crate::models::{SiteSummary, SiteView, UserView, SITE_COLUMNS};
use crate::state::AppState;

pub const DEFAULT_PAGE_LIMIT: i64 = 100;
pub const MAX_PAGE_LIMIT: i64 = 500;

#[derive(Debug, Clone, Serialize)]
pub struct DeviceView {
    pub device_id: String,
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub area_id: Option<String>,
    pub area_name: Option<String>,
    pub floor_id: Option<String>,
    pub floor_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EntityView {
    pub entity_id: String,
    pub domain: String,
    pub friendly_name: Option<String>,
    pub state: Option<String>,
    pub device_id: Option<String>,
    pub area_id: Option<String>,
    pub area_name: Option<String>,
    pub floor_id: Option<String>,
    pub floor_name: Option<String>,
    pub last_updated: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EntityPage {
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub entities: Vec<EntityView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AreasPage {
    pub total_areas: i64,
    pub total_floors: i64,
    /// Legacy shared pagination fields, kept for backwards compatibility and
    /// equal to the area page values. New clients should use the explicit
    /// `area_*` / `floor_*` fields below, which are paginated independently.
    pub limit: i64,
    pub offset: i64,
    pub area_limit: i64,
    pub area_offset: i64,
    pub floor_limit: i64,
    pub floor_offset: i64,
    pub has_more_areas: bool,
    pub has_more_floors: bool,
    pub areas: Vec<serde_json::Value>,
    pub floors: Vec<serde_json::Value>,
}

/// Resolve independent area/floor page bounds. `limit`/`offset` remain the
/// legacy shared defaults; explicit `area_*`/`floor_*` values override them
/// per collection so walking one collection never skips the other.
pub fn validate_area_page_params(
    limit: Option<i64>,
    offset: Option<i64>,
    area_limit: Option<i64>,
    area_offset: Option<i64>,
    floor_limit: Option<i64>,
    floor_offset: Option<i64>,
) -> Result<(i64, i64, i64, i64), AppError> {
    let (legacy_limit, legacy_offset) = validate_page(limit, offset)?;
    let (area_limit, area_offset) = validate_page(
        Some(area_limit.unwrap_or(legacy_limit)),
        Some(area_offset.unwrap_or(legacy_offset)),
    )?;
    let (floor_limit, floor_offset) = validate_page(
        Some(floor_limit.unwrap_or(legacy_limit)),
        Some(floor_offset.unwrap_or(legacy_offset)),
    )?;
    Ok((area_limit, area_offset, floor_limit, floor_offset))
}

#[derive(Debug, Clone)]
pub struct EntityFilters {
    pub domain: Option<String>,
    pub area_id: Option<String>,
    pub q: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

/// Validate pagination bounds identically for every list endpoint.
pub fn validate_page(limit: Option<i64>, offset: Option<i64>) -> Result<(i64, i64), AppError> {
    let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT);
    let offset = offset.unwrap_or(0).max(0);
    Ok((limit, offset))
}

/// Validate entity list filters identically for REST and MCP.
pub fn validate_entity_filters(
    domain: Option<&str>,
    area_id: Option<&str>,
    q: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<EntityFilters, AppError> {
    let (limit, offset) = validate_page(limit, offset)?;
    let domain = domain
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    if domain.as_deref().is_some_and(|d| d.len() > 64) {
        return Err(AppError::Unprocessable(
            "domain must be at most 64 characters".to_string(),
        ));
    }
    let area_id = area_id
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty());
    if area_id.as_deref().is_some_and(|a| a.len() > 128) {
        return Err(AppError::Unprocessable(
            "area_id must be at most 128 characters".to_string(),
        ));
    }
    let q = q.map(|q| q.trim().to_lowercase()).filter(|q| !q.is_empty());
    if q.as_deref().is_some_and(|q| q.chars().count() > 128) {
        return Err(AppError::Unprocessable(
            "q must be at most 128 characters".to_string(),
        ));
    }
    Ok(EntityFilters {
        domain,
        area_id,
        q,
        limit,
        offset,
    })
}

/// Render a site for the caller: admins get the full status/configuration
/// record; everyone else gets only id/name/ok (no URL, token_env, error,
/// counts, location or HA metadata).
pub fn site_json_for_user(site: &SiteView, user: &UserView) -> serde_json::Value {
    if user.is_admin {
        serde_json::to_value(site).unwrap_or(serde_json::Value::Null)
    } else {
        serde_json::to_value(SiteSummary::from(site)).unwrap_or(serde_json::Value::Null)
    }
}

async fn site_visible_in(
    conn: &mut SqliteConnection,
    site_id: &str,
    user: &UserView,
) -> Result<bool, AppError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Ok(false);
    }
    if user.is_admin {
        return Ok(true);
    }
    let granted: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM device_group_access dga \
         JOIN devices d ON d.site_id = dga.site_id AND d.device_id = dga.device_id \
           AND d.absent = 0 \
         JOIN group_members gm ON gm.group_id = dga.group_id \
         WHERE dga.site_id = ? AND gm.user_id = ? LIMIT 1",
    )
    .bind(site_id)
    .bind(&user.id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(granted.is_some())
}

/// True when the site exists and is visible to the user.
pub async fn site_visible(
    state: &AppState,
    site_id: &str,
    user: &UserView,
) -> Result<bool, AppError> {
    let mut conn = state.pool.acquire().await?;
    site_visible_in(&mut conn, site_id, user).await
}

/// Paginated visible sites. Count and rows run in one read transaction so the
/// page and total describe the same snapshot.
pub async fn list_visible_sites_page(
    state: &AppState,
    user: &UserView,
    limit: i64,
    offset: i64,
) -> Result<(i64, Vec<SiteView>), AppError> {
    let admin = user.is_admin as i64;
    let visible = "? = 1 OR EXISTS ( \
        SELECT 1 FROM devices d \
        JOIN device_group_access dga ON dga.site_id = d.site_id AND dga.device_id = d.device_id \
        JOIN group_members gm ON gm.group_id = dga.group_id \
        WHERE d.site_id = s.id AND d.absent = 0 AND gm.user_id = ?)";
    let mut tx = state.pool.begin().await?;
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM sites s WHERE {visible}"
    )))
    .bind(admin)
    .bind(&user.id)
    .fetch_one(&mut *tx)
    .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SITE_COLUMNS} FROM sites s LEFT JOIN site_status st ON st.site_id = s.id \
         WHERE {visible} ORDER BY s.created_at, s.name LIMIT ? OFFSET ?"
    )))
    .bind(admin)
    .bind(&user.id)
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let sites = rows
        .iter()
        .map(SiteView::from_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok((total, sites))
}

/// Full site view when visible to the user, resolved and authorised in one
/// SQL statement (no check-then-read race).
pub async fn get_visible_site(
    state: &AppState,
    site_id: &str,
    user: &UserView,
) -> Result<Option<SiteView>, AppError> {
    let admin = user.is_admin as i64;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SITE_COLUMNS} FROM sites s LEFT JOIN site_status st ON st.site_id = s.id \
         WHERE s.id = ? AND (? = 1 OR EXISTS ( \
           SELECT 1 FROM devices d \
           JOIN device_group_access dga ON dga.site_id = d.site_id AND dga.device_id = d.device_id \
           JOIN group_members gm ON gm.group_id = dga.group_id \
           WHERE d.site_id = s.id AND d.absent = 0 AND gm.user_id = ?))"
    )))
    .bind(site_id)
    .bind(admin)
    .bind(&user.id)
    .fetch_optional(&state.pool)
    .await?;
    row.as_ref()
        .map(SiteView::from_row)
        .transpose()
        .map_err(Into::into)
}

/// Devices visible to the user for a site, or `None` when the site does not
/// exist or is not visible (both map to 404 on REST). Absent devices are
/// retained in storage but filtered out of inventory.
pub async fn list_visible_devices_page(
    state: &AppState,
    site_id: &str,
    user: &UserView,
    limit: i64,
    offset: i64,
) -> Result<Option<(i64, Vec<DeviceView>)>, AppError> {
    let mut tx = state.pool.begin().await?;
    if !site_visible_in(&mut tx, site_id, user).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let admin = user.is_admin as i64;
    let visible = "d.absent = 0 AND (? = 1 OR EXISTS ( \
        SELECT 1 FROM device_group_access dga \
        JOIN group_members gm ON gm.group_id = dga.group_id \
        WHERE dga.site_id = d.site_id AND dga.device_id = d.device_id AND gm.user_id = ?))";
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM devices d WHERE d.site_id = ? AND {visible}"
    )))
    .bind(site_id)
    .bind(admin)
    .bind(&user.id)
    .fetch_one(&mut *tx)
    .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT d.device_id AS device_id, d.name AS name, d.manufacturer AS manufacturer, \
         d.model AS model, d.area_id AS area_id, a.name AS area_name, a.floor_id AS floor_id, \
         a.floor_name AS floor_name \
         FROM devices d \
         LEFT JOIN areas a ON a.site_id = d.site_id AND a.area_id = d.area_id \
         WHERE d.site_id = ? AND {visible} ORDER BY d.device_id LIMIT ? OFFSET ?"
    )))
    .bind(site_id)
    .bind(admin)
    .bind(&user.id)
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let devices = rows
        .iter()
        .map(|row| {
            Ok(DeviceView {
                device_id: row.try_get("device_id")?,
                name: row.try_get("name")?,
                manufacturer: row.try_get("manufacturer")?,
                model: row.try_get("model")?,
                area_id: row.try_get("area_id")?,
                area_name: row.try_get("area_name")?,
                floor_id: row.try_get("floor_id")?,
                floor_name: row.try_get("floor_name")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(Some((total, devices)))
}

pub async fn list_visible_entities(
    state: &AppState,
    site_id: &str,
    user: &UserView,
    filters: &EntityFilters,
) -> Result<Option<EntityPage>, AppError> {
    let mut tx = state.pool.begin().await?;
    if !site_visible_in(&mut tx, site_id, user).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let admin = user.is_admin as i64;
    let visible_clause = "? = 1 OR (entities.device_id IS NOT NULL AND EXISTS ( \
        SELECT 1 FROM device_group_access dga \
        JOIN devices d ON d.site_id = dga.site_id AND d.device_id = dga.device_id \
          AND d.absent = 0 \
        JOIN group_members gm ON gm.group_id = dga.group_id \
        WHERE dga.site_id = ? AND dga.device_id = entities.device_id AND gm.user_id = ?))";
    let filter_clause = "AND (? IS NULL OR domain = ?) \
        AND (? IS NULL OR area_id = ?) \
        AND (? IS NULL OR instr(lower(entity_id), ?) > 0 \
             OR instr(lower(coalesce(friendly_name, '')), ?) > 0) \
        AND NOT EXISTS (SELECT 1 FROM devices d \
             WHERE d.site_id = entities.site_id AND d.device_id = entities.device_id \
               AND d.absent = 1)";

    let count_sql = format!(
        "SELECT COUNT(*) FROM entities WHERE site_id = ? AND ({visible_clause}) {filter_clause}"
    );
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
        .bind(site_id)
        .bind(admin)
        .bind(site_id)
        .bind(&user.id)
        .bind(filters.domain.as_deref())
        .bind(filters.domain.as_deref())
        .bind(filters.area_id.as_deref())
        .bind(filters.area_id.as_deref())
        .bind(filters.q.as_deref())
        .bind(filters.q.as_deref())
        .bind(filters.q.as_deref())
        .fetch_one(&mut *tx)
        .await?;

    let rows_sql = format!(
        "SELECT entity_id, domain, friendly_name, state, device_id, area_id, area_name, \
         floor_id, floor_name, last_updated FROM entities \
         WHERE site_id = ? AND ({visible_clause}) {filter_clause} \
         ORDER BY entity_id LIMIT ? OFFSET ?"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(rows_sql))
        .bind(site_id)
        .bind(admin)
        .bind(site_id)
        .bind(&user.id)
        .bind(filters.domain.as_deref())
        .bind(filters.domain.as_deref())
        .bind(filters.area_id.as_deref())
        .bind(filters.area_id.as_deref())
        .bind(filters.q.as_deref())
        .bind(filters.q.as_deref())
        .bind(filters.q.as_deref())
        .bind(filters.limit)
        .bind(filters.offset)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let entities = rows
        .iter()
        .map(|row| {
            Ok(EntityView {
                entity_id: row.try_get("entity_id")?,
                domain: row.try_get("domain")?,
                friendly_name: row.try_get("friendly_name")?,
                state: row.try_get("state")?,
                device_id: row.try_get("device_id")?,
                area_id: row.try_get("area_id")?,
                area_name: row.try_get("area_name")?,
                floor_id: row.try_get("floor_id")?,
                floor_name: row.try_get("floor_name")?,
                last_updated: row.try_get("last_updated")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(Some(EntityPage {
        total,
        limit: filters.limit,
        offset: filters.offset,
        entities,
    }))
}

/// Areas (and floors) visible to the user for a site, paginated with a
/// snapshot-consistent total. Non-admin areas are those containing at least
/// one visible present device; floors are restricted to floors referenced by
/// visible areas.
pub async fn list_visible_areas_page(
    state: &AppState,
    site_id: &str,
    user: &UserView,
    area_limit: i64,
    area_offset: i64,
    floor_limit: i64,
    floor_offset: i64,
) -> Result<Option<AreasPage>, AppError> {
    let mut tx = state.pool.begin().await?;
    if !site_visible_in(&mut tx, site_id, user).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let admin = user.is_admin as i64;
    let area_visible = "? = 1 OR EXISTS ( \
        SELECT 1 FROM devices d \
        JOIN device_group_access dga ON dga.site_id = d.site_id AND dga.device_id = d.device_id \
        JOIN group_members gm ON gm.group_id = dga.group_id \
        WHERE d.site_id = a.site_id AND d.area_id = a.area_id \
          AND d.area_id IS NOT NULL AND d.absent = 0 AND gm.user_id = ?)";
    let total_areas: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM areas a WHERE a.site_id = ? AND ({area_visible})"
    )))
    .bind(site_id)
    .bind(admin)
    .bind(&user.id)
    .fetch_one(&mut *tx)
    .await?;
    let area_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT a.area_id AS area_id, a.name AS name, a.floor_id AS floor_id, \
         a.floor_name AS floor_name FROM areas a \
         WHERE a.site_id = ? AND ({area_visible}) ORDER BY a.area_id LIMIT ? OFFSET ?"
    )))
    .bind(site_id)
    .bind(admin)
    .bind(&user.id)
    .bind(area_limit)
    .bind(area_offset)
    .fetch_all(&mut *tx)
    .await?;
    let areas = area_rows
        .iter()
        .map(|row| {
            Ok(serde_json::json!({
                "area_id": row.try_get::<String, _>("area_id")?,
                "name": row.try_get::<Option<String>, _>("name")?,
                "floor_id": row.try_get::<Option<String>, _>("floor_id")?,
                "floor_name": row.try_get::<Option<String>, _>("floor_name")?,
            }))
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;

    let floor_visible = "? = 1 OR EXISTS ( \
        SELECT 1 FROM areas a \
        JOIN devices d ON d.site_id = a.site_id AND d.area_id = a.area_id \
        JOIN device_group_access dga ON dga.site_id = d.site_id AND dga.device_id = d.device_id \
        JOIN group_members gm ON gm.group_id = dga.group_id \
        WHERE a.site_id = f.site_id AND a.floor_id = f.floor_id \
          AND d.absent = 0 AND gm.user_id = ?)";
    let total_floors: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM floors f WHERE f.site_id = ? AND ({floor_visible})"
    )))
    .bind(site_id)
    .bind(admin)
    .bind(&user.id)
    .fetch_one(&mut *tx)
    .await?;
    let floor_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT f.floor_id AS floor_id, f.name AS name FROM floors f \
         WHERE f.site_id = ? AND ({floor_visible}) ORDER BY f.floor_id LIMIT ? OFFSET ?"
    )))
    .bind(site_id)
    .bind(admin)
    .bind(&user.id)
    .bind(floor_limit)
    .bind(floor_offset)
    .fetch_all(&mut *tx)
    .await?;
    let floors = floor_rows
        .iter()
        .map(|row| {
            Ok(serde_json::json!({
                "floor_id": row.try_get::<String, _>("floor_id")?,
                "name": row.try_get::<Option<String>, _>("name")?,
            }))
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    let has_more_areas = area_offset.saturating_add(area_limit) < total_areas;
    let has_more_floors = floor_offset.saturating_add(floor_limit) < total_floors;
    tx.commit().await?;

    Ok(Some(AreasPage {
        total_areas,
        total_floors,
        limit: area_limit,
        offset: area_offset,
        area_limit,
        area_offset,
        floor_limit,
        floor_offset,
        has_more_areas,
        has_more_floors,
        areas,
        floors,
    }))
}

/// Deduplicate and validate group ids inside an open transaction. Unknown
/// groups and over-100 lists are rejected (fail closed, no partial writes).
pub async fn validate_group_ids(
    conn: &mut SqliteConnection,
    raw: &[String],
) -> Result<Vec<String>, AppError> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for id in raw {
        if seen.insert(id.clone()) {
            ids.push(id.clone());
        }
    }
    if ids.len() > 100 {
        return Err(AppError::Unprocessable(
            "at most 100 groups may be assigned".to_string(),
        ));
    }
    for id in &ids {
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM groups WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
        if exists.is_none() {
            return Err(AppError::Unprocessable(format!("unknown group id: {id}")));
        }
    }
    Ok(ids)
}

async fn device_absent(
    conn: &mut SqliteConnection,
    site_id: &str,
    device_id: &str,
) -> Result<Option<bool>, AppError> {
    let row: Option<i64> =
        sqlx::query_scalar("SELECT absent FROM devices WHERE site_id = ? AND device_id = ?")
            .bind(site_id)
            .bind(device_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(row.map(|absent| absent != 0))
}

pub async fn list_device_groups(
    state: &AppState,
    site_id: &str,
    device_id: &str,
) -> Result<Option<Vec<String>>, AppError> {
    let mut conn = state.pool.acquire().await?;
    if device_absent(&mut conn, site_id, device_id)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT group_id FROM device_group_access \
         WHERE site_id = ? AND device_id = ? ORDER BY group_id",
    )
    .bind(site_id)
    .bind(device_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(ids))
}

async fn replace_device_groups_tx(
    tx: &mut Transaction<'_, Sqlite>,
    site_id: &str,
    device_id: &str,
    group_ids: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM device_group_access WHERE site_id = ? AND device_id = ?")
        .bind(site_id)
        .bind(device_id)
        .execute(&mut **tx)
        .await?;
    let now = crate::auth::now_iso();
    for chunk in group_ids.chunks(100) {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
            "INSERT INTO device_group_access (site_id, device_id, group_id, created_at) ",
        );
        qb.push_values(chunk, |mut b, group_id| {
            b.push_bind(site_id)
                .push_bind(device_id)
                .push_bind(group_id)
                .push_bind(&now);
        });
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

/// Atomically replace a device's group grants. `None` means the site/device
/// does not exist (404). Absent devices keep their old grants but may only be
/// cleared, never granted: a device that returns must be explicitly re-granted
/// by an admin because HA device IDs may be reassigned. Returns the persisted
/// group ids after read-back.
pub async fn set_device_groups(
    state: &AppState,
    current: &CurrentUser,
    site_id: &str,
    device_id: &str,
    raw_group_ids: &[String],
) -> Result<Option<Vec<String>>, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = crate::auth::authorize_admin_in_tx(&mut tx, current).await {
        tx.rollback().await?;
        return Err(err);
    }
    let Some(absent) = device_absent(&mut tx, site_id, device_id).await? else {
        tx.rollback().await?;
        return Ok(None);
    };
    if absent && !raw_group_ids.is_empty() {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(
            "device is marked absent; its old grants cannot be restored implicitly; \
             wait for a sync to confirm the device and then re-grant groups explicitly"
                .to_string(),
        ));
    }
    let group_ids = validate_group_ids(&mut tx, raw_group_ids).await?;
    replace_device_groups_tx(&mut tx, site_id, device_id, &group_ids).await?;
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT group_id FROM device_group_access \
         WHERE site_id = ? AND device_id = ? ORDER BY group_id",
    )
    .bind(site_id)
    .bind(device_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(stored))
}
