//! Visibility rules and shared read helpers for site inventory.
//!
//! Fail closed: admins see everything. A non-admin user sees a device only
//! when they hold an effective viewer/interacter role on that device's bucket
//! (the highest of any direct bucket_user_roles row and any bucket_group_roles
//! row for a group they belong to) and the device is currently present (not
//! marked absent). A device carrying any camera additionally requires rule 2
//! permission for at least one of its cameras; camera entities themselves
//! follow only rule 2 (explicit per-camera selection, active user, and never an
//! indoor camera for a child/guest). Bucket roles never inherit from ancestor
//! buckets. Entities without a device_id are admin-only. Sites are visible when
//! they contain at least one visible present device or permitted camera.
//! All permission SQL is composed here and reused by REST, MCP, live,
//! history, self-filling lists and actions. Source-available, All Rights
//! Reserved (see LICENSE).

use std::collections::HashSet;

use serde::Serialize;
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection};

use crate::error::AppError;
use crate::models::{SiteSummary, SiteView, UserView, SITE_COLUMNS};
use crate::state::AppState;

pub const DEFAULT_PAGE_LIMIT: i64 = 100;
pub const MAX_PAGE_LIMIT: i64 = 500;
pub const UNASSIGNED_BUCKET_ID: &str = "00000000-0000-0000-0000-000000000001";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessLevel {
    Hidden,
    View,
    Control,
}

/// Shared SQL rule for camera access (rule 2). Expects the cameras row to be
/// aliased `c` and binds the user id once. A camera is permitted only when the
/// user is active, individually selected for that camera, and either the
/// camera is outdoor or the user is an adult. Bucket and group roles never
/// appear here.
pub(crate) fn push_camera_rule(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push(
        "EXISTS (SELECT 1 FROM camera_selected_users csu \
         JOIN users cu ON cu.id = csu.user_id \
         WHERE csu.site_id = c.site_id AND csu.entity_id = c.entity_id \
           AND csu.user_id = ",
    )
    .push_bind(user_id)
    .push(" AND cu.is_active = 1 AND (c.outdoor = 1 OR cu.kind = 'adult'))");
}

/// Rule 2 applied to an entity row aliased `e`: only camera-domain entities
/// match. Binds the user id once.
pub(crate) fn push_camera_entity_access(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push(
        "(e.domain = 'camera' AND EXISTS (SELECT 1 FROM cameras c \
         WHERE c.site_id = e.site_id AND c.entity_id = e.entity_id AND ",
    );
    push_camera_rule(qb, user_id);
    qb.push("))");
}

/// Effective bucket `interacter` role for a device table alias (direct or group).
fn push_device_interacter(qb: &mut QueryBuilder<Sqlite>, device_alias: &str, user_id: &str) {
    qb.push(format!(
        "(EXISTS (SELECT 1 FROM bucket_user_roles bur WHERE bur.bucket_id = {device_alias}.bucket_id AND bur.user_id = "
    ))
    .push_bind(user_id)
    .push(format!(
        " AND bur.role = 'interacter') OR EXISTS (SELECT 1 FROM bucket_group_roles bgr JOIN group_members gm ON gm.group_id = bgr.group_id WHERE bgr.bucket_id = {device_alias}.bucket_id AND gm.user_id = "
    ))
    .push_bind(user_id)
    .push(" AND bgr.role = 'interacter'))");
}

/// Effective bucket role (viewer or interacter) for a device table alias.
fn push_device_bucket_role(qb: &mut QueryBuilder<Sqlite>, device_alias: &str, user_id: &str) {
    qb.push(format!(
        "(EXISTS (SELECT 1 FROM bucket_user_roles bur WHERE bur.bucket_id = {device_alias}.bucket_id AND bur.user_id = "
    ))
    .push_bind(user_id)
    .push(format!(
        ") OR EXISTS (SELECT 1 FROM bucket_group_roles bgr JOIN group_members gm ON gm.group_id = bgr.group_id WHERE bgr.bucket_id = {device_alias}.bucket_id AND gm.user_id = "
    ))
    .push_bind(user_id)
    .push("))");
}

/// Effective bucket role CASE expression for a device alias (4 user-id binds).
/// Kept in one place so REST, live and action checks agree.
pub(crate) fn push_device_role_case(
    qb: &mut QueryBuilder<Sqlite>,
    device_alias: &str,
    user_id: &str,
) {
    qb.push("CASE WHEN ");
    push_device_interacter(qb, device_alias, user_id);
    qb.push(" THEN 'interacter' WHEN ");
    push_device_bucket_role(qb, device_alias, user_id);
    qb.push(" THEN 'viewer' ELSE NULL END");
}

/// True when device alias `d` carries a camera according to the persisted HA
/// entity-registry flag (or a cached camera entity, as defense in depth).
fn push_device_carries_camera(qb: &mut QueryBuilder<Sqlite>) {
    qb.push(
        "(d.carries_camera = 1 OR EXISTS (SELECT 1 FROM entities ce \
         WHERE ce.site_id = d.site_id AND ce.device_id = d.device_id \
           AND ce.domain = 'camera'))",
    );
}

/// True when the user is permitted for at least one camera on device `d`
/// (rule 2, one user-id bind).
fn push_device_camera_permitted(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push(
        "EXISTS (SELECT 1 FROM entities ce \
         JOIN cameras c ON c.site_id = ce.site_id AND c.entity_id = ce.entity_id \
         WHERE ce.site_id = d.site_id AND ce.device_id = d.device_id \
           AND ce.domain = 'camera' AND ",
    );
    push_camera_rule(qb, user_id);
    qb.push(")");
}

/// Device rule for a non-admin with alias `d`, ignoring presence: a device
/// that carries any camera is allowed only with a normal bucket role AND rule
/// 2 permission for at least one of its cameras. Other devices need only the
/// bucket role. Binds the user id three times (bucket role twice, camera once).
fn push_device_allowed_non_admin(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push("(");
    push_device_bucket_role(qb, "d", user_id);
    qb.push(" AND (NOT ");
    push_device_carries_camera(qb);
    qb.push(" OR ");
    push_device_camera_permitted(qb, user_id);
    qb.push("))");
}

/// Present, visible device for a non-admin (alias `d`).
fn push_device_visible_non_admin(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push("(d.absent = 0 AND ");
    push_device_allowed_non_admin(qb, user_id);
    qb.push(")");
}

/// Present, visible device for either admin (all present devices) or a
/// non-admin (normal bucket rule plus the camera-device restriction).
pub(crate) fn push_device_visible(qb: &mut QueryBuilder<Sqlite>, admin: bool, user_id: &str) {
    qb.push("(d.absent = 0 AND (")
        .push_bind(admin as i64)
        .push(" = 1 OR ");
    push_device_allowed_non_admin(qb, user_id);
    qb.push("))");
}

/// Non-camera entity visibility for a non-admin: it must belong to a present
/// visible device (which includes the camera-device restriction).
fn push_non_camera_entity_visible_non_admin(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push(
        "(e.domain <> 'camera' AND e.device_id IS NOT NULL AND EXISTS ( \
            SELECT 1 FROM devices d \
            WHERE d.site_id = e.site_id AND d.device_id = e.device_id AND ",
    );
    push_device_visible_non_admin(qb, user_id);
    qb.push("))");
}

/// Entity visibility for a non-admin, entity alias `e`: camera entities follow
/// only rule 2 (no bucket role needed); every other entity must belong to a
/// present visible device (which includes the camera-device restriction).
pub(crate) fn push_entity_visible_non_admin(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push("(");
    push_camera_entity_access(qb, user_id);
    qb.push(" OR ");
    push_non_camera_entity_visible_non_admin(qb, user_id);
    qb.push(")");
}

/// Entity visibility for admins (everything) or non-admins (shared rule).
pub(crate) fn push_entity_visible(qb: &mut QueryBuilder<Sqlite>, admin: bool, user_id: &str) {
    qb.push("(").push_bind(admin as i64).push(" = 1 OR ");
    push_entity_visible_non_admin(qb, user_id);
    qb.push(")");
}

/// Visibility for dashboard self-filling lists: camera entities require rule 2
/// permission for every account (including admins), while non-camera entities
/// follow the normal admin/non-admin rules.
pub(crate) fn push_entity_visible_strict_camera(
    qb: &mut QueryBuilder<Sqlite>,
    admin: bool,
    user_id: &str,
) {
    qb.push("(");
    push_camera_entity_access(qb, user_id);
    qb.push(" OR (")
        .push_bind(admin as i64)
        .push(" = 1 AND e.domain <> 'camera') OR ");
    push_non_camera_entity_visible_non_admin(qb, user_id);
    qb.push(")");
}

/// Site visibility for a non-admin: at least one visible present device or at
/// least one permitted camera entity (even without a bucket role).
fn push_site_visible_non_admin(qb: &mut QueryBuilder<Sqlite>, user_id: &str) {
    qb.push("(EXISTS (SELECT 1 FROM devices d WHERE d.site_id = s.id AND ");
    push_device_visible_non_admin(qb, user_id);
    qb.push(") OR EXISTS (SELECT 1 FROM entities e WHERE e.site_id = s.id AND ");
    push_camera_entity_access(qb, user_id);
    qb.push(
        " AND NOT EXISTS (SELECT 1 FROM devices d \
         WHERE d.site_id = e.site_id AND d.device_id = e.device_id AND d.absent = 1)))",
    );
}

/// Site visibility for admins (all sites) or non-admins (shared rule).
fn push_site_visible(qb: &mut QueryBuilder<Sqlite>, admin: bool, user_id: &str) {
    qb.push("(").push_bind(admin as i64).push(" = 1 OR ");
    push_site_visible_non_admin(qb, user_id);
    qb.push(")");
}

/// Rule 2 check for one existing camera entity. Applies to every user,
/// including administrators: a picture requires an explicit selection. Missing
/// entities, non-camera entities and absent camera devices all fail closed.
pub async fn camera_permitted(
    conn: &mut SqliteConnection,
    user: &UserView,
    site_id: &str,
    entity_id: &str,
) -> Result<bool, AppError> {
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT 1 FROM entities e \
         JOIN cameras c ON c.site_id = e.site_id AND c.entity_id = e.entity_id \
         WHERE e.site_id = ",
    );
    qb.push_bind(site_id)
        .push(" AND e.entity_id = ")
        .push_bind(entity_id)
        .push(
            " AND e.domain = 'camera' \
             AND NOT EXISTS (SELECT 1 FROM devices d \
                 WHERE d.site_id = e.site_id AND d.device_id = e.device_id \
                   AND d.absent = 1) \
             AND ",
        );
    push_camera_rule(&mut qb, &user.id);
    qb.push(" LIMIT 1");
    let found: Option<i64> = qb.build_query_scalar().fetch_optional(&mut *conn).await?;
    Ok(found.is_some())
}

/// Effective access to one present device: the highest of the user's direct
/// bucket role and roles granted by any group the user belongs to
/// (`interacter` > `viewer` > none). `None` means the device does not exist
/// (or is absent); `Some(Hidden)` means it exists but this user has no role on
/// its bucket, or it carries a camera the user is not permitted to see.
/// Admins control everything.
pub async fn device_access(
    conn: &mut SqliteConnection,
    user: &UserView,
    site_id: &str,
    device_id: &str,
) -> Result<Option<AccessLevel>, AppError> {
    let mut qb = QueryBuilder::<Sqlite>::new("SELECT d.absent AS absent, ");
    push_device_role_case(&mut qb, "d", &user.id);
    qb.push(" AS role, ");
    qb.push("(");
    push_device_visible_non_admin(&mut qb, &user.id);
    qb.push(") AS visible FROM devices d WHERE d.site_id = ")
        .push_bind(site_id)
        .push(" AND d.device_id = ")
        .push_bind(device_id);
    let row = qb.build().fetch_optional(&mut *conn).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let absent: i64 = row.try_get("absent")?;
    if absent != 0 {
        return Ok(None);
    }
    if user.is_admin {
        return Ok(Some(AccessLevel::Control));
    }
    let visible: i64 = row.try_get("visible")?;
    if visible == 0 {
        return Ok(Some(AccessLevel::Hidden));
    }
    let role: Option<String> = row.try_get("role")?;
    Ok(Some(match role.as_deref() {
        Some("interacter") => AccessLevel::Control,
        Some("viewer") => AccessLevel::View,
        _ => AccessLevel::Hidden,
    }))
}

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket_name: Option<String>,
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
pub struct DeviceFilters {
    pub q: Option<String>,
    pub area_id: Option<String>,
    pub floor_id: Option<String>,
    pub bucket_id: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

/// Validate device list filters identically for REST and MCP.
pub fn validate_device_filters(
    q: Option<&str>,
    area_id: Option<&str>,
    floor_id: Option<&str>,
    bucket_id: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<DeviceFilters, AppError> {
    let (limit, offset) = validate_page(limit, offset)?;
    let q = q.map(|q| q.trim().to_lowercase()).filter(|q| !q.is_empty());
    if q.as_deref().is_some_and(|q| q.chars().count() > 128) {
        return Err(AppError::Unprocessable(
            "q must be at most 128 characters".to_string(),
        ));
    }
    fn clean_id(value: Option<&str>, field: &str) -> Result<Option<String>, AppError> {
        let cleaned = value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        if cleaned.as_deref().is_some_and(|v| v.len() > 128) {
            return Err(AppError::Unprocessable(format!(
                "{field} must be at most 128 characters"
            )));
        }
        Ok(cleaned)
    }
    Ok(DeviceFilters {
        q,
        area_id: clean_id(area_id, "area_id")?,
        floor_id: clean_id(floor_id, "floor_id")?,
        bucket_id: clean_id(bucket_id, "bucket_id")?,
        limit,
        offset,
    })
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
    let mut qb = QueryBuilder::<Sqlite>::new("SELECT 1 FROM sites s WHERE s.id = ");
    qb.push_bind(site_id).push(" AND ");
    push_site_visible_non_admin(&mut qb, &user.id);
    qb.push(" LIMIT 1");
    let granted: Option<i64> = qb.build_query_scalar().fetch_optional(&mut *conn).await?;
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
    let mut tx = state.pool.begin().await?;
    let mut count_qb = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM sites s WHERE ");
    push_site_visible(&mut count_qb, user.is_admin, &user.id);
    let total: i64 = count_qb.build_query_scalar().fetch_one(&mut *tx).await?;
    let mut rows_qb = QueryBuilder::<Sqlite>::new(format!(
        "SELECT {SITE_COLUMNS} FROM sites s LEFT JOIN site_status st ON st.site_id = s.id WHERE "
    ));
    push_site_visible(&mut rows_qb, user.is_admin, &user.id);
    rows_qb
        .push(" ORDER BY s.created_at, s.name LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = rows_qb.build().fetch_all(&mut *tx).await?;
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
    let mut qb = QueryBuilder::<Sqlite>::new(format!(
        "SELECT {SITE_COLUMNS} FROM sites s LEFT JOIN site_status st ON st.site_id = s.id \
         WHERE s.id = "
    ));
    qb.push_bind(site_id).push(" AND ");
    push_site_visible(&mut qb, user.is_admin, &user.id);
    let row = qb.build().fetch_optional(&state.pool).await?;
    row.as_ref()
        .map(SiteView::from_row)
        .transpose()
        .map_err(Into::into)
}

fn push_device_scope(
    qb: &mut QueryBuilder<Sqlite>,
    site_id: &str,
    user: &UserView,
    filters: &DeviceFilters,
) {
    qb.push(" WHERE d.site_id = ").push_bind(site_id);
    qb.push(" AND ");
    push_device_visible(qb, user.is_admin, &user.id);
    if let Some(q) = filters.q.as_deref() {
        qb.push(" AND (instr(lower(coalesce(d.name, '')), ")
            .push_bind(q);
        qb.push(") > 0 OR instr(lower(d.device_id), ").push_bind(q);
        qb.push(") > 0 OR instr(lower(coalesce(d.manufacturer, '')), ")
            .push_bind(q);
        qb.push(") > 0 OR instr(lower(coalesce(d.model, '')), ")
            .push_bind(q);
        qb.push(") > 0 OR instr(lower(coalesce(a.name, '')), ")
            .push_bind(q);
        qb.push(") > 0 OR instr(lower(coalesce(a.floor_name, '')), ")
            .push_bind(q);
        qb.push(
            ") > 0 OR EXISTS (SELECT 1 FROM entities e \
             WHERE e.site_id = d.site_id AND e.device_id = d.device_id \
               AND (instr(lower(e.entity_id), ",
        )
        .push_bind(q);
        qb.push(") > 0 OR instr(lower(coalesce(e.friendly_name, '')), ")
            .push_bind(q);
        qb.push(") > 0) AND ");
        push_entity_visible(qb, user.is_admin, &user.id);
        qb.push("))");
    }
    if let Some(area_id) = filters.area_id.as_deref() {
        qb.push(" AND d.area_id = ").push_bind(area_id);
    }
    if let Some(floor_id) = filters.floor_id.as_deref() {
        qb.push(" AND a.floor_id = ").push_bind(floor_id);
    }
    if let Some(bucket_id) = filters.bucket_id.as_deref() {
        qb.push(" AND d.bucket_id = ").push_bind(bucket_id);
    }
}

/// Devices visible to the user for a site, or `None` when the site does not
/// exist or is not visible (both map to 404 on REST). Absent devices are
/// retained in storage but filtered out of inventory. Filters run inside the
/// same visible-device scope so they never reveal hidden devices.
pub async fn list_visible_devices_page(
    state: &AppState,
    site_id: &str,
    user: &UserView,
    filters: &DeviceFilters,
) -> Result<Option<(i64, Vec<DeviceView>)>, AppError> {
    let mut tx = state.pool.begin().await?;
    if !site_visible_in(&mut tx, site_id, user).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let from_clause = " FROM devices d \
         LEFT JOIN areas a ON a.site_id = d.site_id AND a.area_id = d.area_id \
         JOIN buckets b ON b.id = d.bucket_id";
    let mut count_query = QueryBuilder::<Sqlite>::new("SELECT COUNT(*)");
    count_query.push(from_clause);
    push_device_scope(&mut count_query, site_id, user, filters);
    let total: i64 = count_query.build_query_scalar().fetch_one(&mut *tx).await?;
    let mut rows_query = QueryBuilder::<Sqlite>::new(
        "SELECT d.device_id AS device_id, d.name AS name, d.manufacturer AS manufacturer, \
         d.model AS model, d.area_id AS area_id, a.name AS area_name, a.floor_id AS floor_id, \
         a.floor_name AS floor_name, d.bucket_id AS bucket_id, b.name AS bucket_name",
    );
    rows_query.push(from_clause);
    push_device_scope(&mut rows_query, site_id, user, filters);
    rows_query
        .push(" ORDER BY d.device_id LIMIT ")
        .push_bind(filters.limit)
        .push(" OFFSET ")
        .push_bind(filters.offset);
    let rows = rows_query.build().fetch_all(&mut *tx).await?;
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
                bucket_id: if user.is_admin {
                    row.try_get("bucket_id")?
                } else {
                    None
                },
                bucket_name: if user.is_admin {
                    row.try_get("bucket_name")?
                } else {
                    None
                },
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
    let mut count_qb =
        QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM entities e WHERE e.site_id = ");
    count_qb.push_bind(site_id).push(" AND ");
    push_entity_visible(&mut count_qb, user.is_admin, &user.id);
    push_entity_filters(&mut count_qb, filters);
    let total: i64 = count_qb.build_query_scalar().fetch_one(&mut *tx).await?;
    let mut rows_qb = QueryBuilder::<Sqlite>::new(
        "SELECT e.entity_id AS entity_id, e.domain AS domain, \
         e.friendly_name AS friendly_name, e.state AS state, e.device_id AS device_id, \
         e.area_id AS area_id, e.area_name AS area_name, e.floor_id AS floor_id, \
         e.floor_name AS floor_name, e.last_updated AS last_updated, (",
    );
    push_camera_entity_access(&mut rows_qb, &user.id);
    rows_qb.push(") AS camera_permitted FROM entities e WHERE e.site_id = ");
    rows_qb.push_bind(site_id).push(" AND ");
    push_entity_visible(&mut rows_qb, user.is_admin, &user.id);
    push_entity_filters(&mut rows_qb, filters);
    rows_qb
        .push(" ORDER BY e.entity_id LIMIT ")
        .push_bind(filters.limit)
        .push(" OFFSET ")
        .push_bind(filters.offset);
    let rows = rows_qb.build().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let entities = rows
        .iter()
        .map(|row| {
            let domain: String = row.try_get("domain")?;
            let camera_permitted: i64 = row.try_get("camera_permitted")?;
            let redact_camera = domain == "camera" && camera_permitted == 0;
            Ok(EntityView {
                entity_id: row.try_get("entity_id")?,
                domain,
                friendly_name: row.try_get("friendly_name")?,
                state: if redact_camera {
                    None
                } else {
                    row.try_get("state")?
                },
                device_id: row.try_get("device_id")?,
                area_id: row.try_get("area_id")?,
                area_name: row.try_get("area_name")?,
                floor_id: row.try_get("floor_id")?,
                floor_name: row.try_get("floor_name")?,
                last_updated: if redact_camera {
                    None
                } else {
                    row.try_get("last_updated")?
                },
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

fn push_entity_filters(qb: &mut QueryBuilder<Sqlite>, filters: &EntityFilters) {
    qb.push(" AND (")
        .push_bind(filters.domain.as_deref())
        .push(" IS NULL OR e.domain = ")
        .push_bind(filters.domain.as_deref())
        .push(") AND (")
        .push_bind(filters.area_id.as_deref())
        .push(" IS NULL OR e.area_id = ")
        .push_bind(filters.area_id.as_deref())
        .push(") AND (")
        .push_bind(filters.q.as_deref())
        .push(" IS NULL OR instr(lower(e.entity_id), ")
        .push_bind(filters.q.as_deref())
        .push(") > 0 OR instr(lower(coalesce(e.friendly_name, '')), ")
        .push_bind(filters.q.as_deref())
        .push(") > 0) AND NOT EXISTS (SELECT 1 FROM devices d ")
        .push("WHERE d.site_id = e.site_id AND d.device_id = e.device_id AND d.absent = 1)");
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
    let mut total_areas_qb =
        QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM areas a WHERE a.site_id = ");
    total_areas_qb.push_bind(site_id).push(" AND (");
    total_areas_qb.push_bind(admin).push(
        " = 1 OR EXISTS (SELECT 1 FROM devices d \
         WHERE d.site_id = a.site_id AND d.area_id = a.area_id \
           AND d.area_id IS NOT NULL AND ",
    );
    push_device_visible_non_admin(&mut total_areas_qb, &user.id);
    total_areas_qb.push("))");
    let total_areas: i64 = total_areas_qb
        .build_query_scalar()
        .fetch_one(&mut *tx)
        .await?;
    let mut area_rows_qb = QueryBuilder::<Sqlite>::new(
        "SELECT a.area_id AS area_id, a.name AS name, a.floor_id AS floor_id, \
         a.floor_name AS floor_name FROM areas a WHERE a.site_id = ",
    );
    area_rows_qb.push_bind(site_id).push(" AND (");
    area_rows_qb.push_bind(admin).push(
        " = 1 OR EXISTS (SELECT 1 FROM devices d \
         WHERE d.site_id = a.site_id AND d.area_id = a.area_id \
           AND d.area_id IS NOT NULL AND ",
    );
    push_device_visible_non_admin(&mut area_rows_qb, &user.id);
    area_rows_qb
        .push(")) ORDER BY a.area_id LIMIT ")
        .push_bind(area_limit)
        .push(" OFFSET ")
        .push_bind(area_offset);
    let area_rows = area_rows_qb.build().fetch_all(&mut *tx).await?;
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

    let mut total_floors_qb =
        QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM floors f WHERE f.site_id = ");
    total_floors_qb.push_bind(site_id).push(" AND (");
    total_floors_qb.push_bind(admin).push(
        " = 1 OR EXISTS (SELECT 1 FROM areas a \
         JOIN devices d ON d.site_id = a.site_id AND d.area_id = a.area_id \
         WHERE a.site_id = f.site_id AND a.floor_id = f.floor_id AND ",
    );
    push_device_visible_non_admin(&mut total_floors_qb, &user.id);
    total_floors_qb.push("))");
    let total_floors: i64 = total_floors_qb
        .build_query_scalar()
        .fetch_one(&mut *tx)
        .await?;
    let mut floor_rows_qb = QueryBuilder::<Sqlite>::new(
        "SELECT f.floor_id AS floor_id, f.name AS name FROM floors f WHERE f.site_id = ",
    );
    floor_rows_qb.push_bind(site_id).push(" AND (");
    floor_rows_qb.push_bind(admin).push(
        " = 1 OR EXISTS (SELECT 1 FROM areas a \
         JOIN devices d ON d.site_id = a.site_id AND d.area_id = a.area_id \
         WHERE a.site_id = f.site_id AND a.floor_id = f.floor_id AND ",
    );
    push_device_visible_non_admin(&mut floor_rows_qb, &user.id);
    floor_rows_qb
        .push(")) ORDER BY f.floor_id LIMIT ")
        .push_bind(floor_limit)
        .push(" OFFSET ")
        .push_bind(floor_offset);
    let floor_rows = floor_rows_qb.build().fetch_all(&mut *tx).await?;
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

/// Read the bucket currently assigned to a device. Returns `None` when the
/// device does not exist.
pub async fn get_device_bucket(
    conn: &mut SqliteConnection,
    site_id: &str,
    device_id: &str,
) -> Result<Option<(String, String)>, AppError> {
    let row = sqlx::query(
        "SELECT d.bucket_id AS bucket_id, b.name AS bucket_name          FROM devices d JOIN buckets b ON b.id = d.bucket_id          WHERE d.site_id = ? AND d.device_id = ?",
    )
    .bind(site_id)
    .bind(device_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row
        .map(|r| {
            Ok::<_, sqlx::Error>((
                r.try_get::<String, _>("bucket_id")?,
                r.try_get("bucket_name")?,
            ))
        })
        .transpose()?)
}

/// Atomically assign a device to a bucket (admin-only). Absent devices cannot
/// be assigned: a returning device is reset to Unassigned by sync because its
/// HA device_id may have been reassigned, and must be assigned explicitly.
pub async fn set_device_bucket(
    conn: &mut SqliteConnection,
    site_id: &str,
    device_id: &str,
    bucket_id: &str,
) -> Result<Option<(String, String)>, AppError> {
    let bucket_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM buckets WHERE id = ?")
        .bind(bucket_id)
        .fetch_optional(&mut *conn)
        .await?;
    if bucket_exists.is_none() {
        return Err(AppError::Unprocessable("unknown bucket id".to_string()));
    }
    let updated = sqlx::query(
        "UPDATE devices SET bucket_id = ?          WHERE site_id = ? AND device_id = ? AND absent = 0",
    )
    .bind(bucket_id)
    .bind(site_id)
    .bind(device_id)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() == 0 {
        let exists: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM devices WHERE site_id = ? AND device_id = ?")
                .bind(site_id)
                .bind(device_id)
                .fetch_optional(&mut *conn)
                .await?;
        if exists.is_some() {
            return Err(AppError::Unprocessable(
                "device is marked absent; wait for a sync to confirm it before assigning a bucket"
                    .to_string(),
            ));
        }
        return Ok(None);
    }
    get_device_bucket(conn, site_id, device_id).await
}
