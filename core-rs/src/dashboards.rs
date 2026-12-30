//! Dashboard validation, persistence and visibility shared by the REST routes
//! and the MCP tools. Dashboards are stored as untrusted raw HTML; the sandbox
//! CSP applied when serving them is the security boundary.
//! Source-available, All Rights Reserved (see LICENSE).

use serde::Serialize;
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection, Transaction};

use crate::error::{is_unique_violation, AppError};
use crate::models::UserView;
use crate::state::AppState;

pub const MAX_HTML_BYTES: usize = 1_000_000;
/// Worst case JSON encoding expands a valid 1 MB HTML fragment to roughly six
/// bytes per byte (`\u00XX` escapes). The HTTP body limit is aligned to this
/// so every valid dashboard payload is actually accepted.
pub const MAX_JSON_BODY_BYTES: usize = 6 * MAX_HTML_BYTES + 64 * 1024;
pub const MAX_GROUPS: usize = 100;

const ACK_HINT: &str = "non-admin dashboard sharing requires acknowledge_data_disclosure=true \
    from a trusted admin confirming the HTML contains no privileged data that \
    group or all-user viewers may not see";

#[derive(Debug, Clone, Serialize)]
pub struct DashboardView {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub created_by_user_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub revision: i64,
    pub has_html: bool,
    pub is_public: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardScope {
    /// A dashboard created after global dashboards shipped: unqualified
    /// bindings resolve across the viewer's visible sites.
    Global,
    /// A migrated dashboard whose unqualified bindings stay pinned to the
    /// site that owned it before migration.
    LegacySite(String),
    /// A migrated dashboard whose original site was deleted. The legacy flag
    /// remains set, so unqualified bindings fail closed rather than becoming
    /// global and retargeting another site.
    LegacySiteRemoved,
}

pub struct StoredDashboard {
    pub html: String,
    pub scope: DashboardScope,
}

pub struct CreateDashboardInput {
    pub name: String,
    pub html: String,
    pub slug: Option<String>,
    pub group_ids: Option<Vec<String>>,
    pub is_public: bool,
    pub acknowledge_data_disclosure: bool,
}

pub struct UpdateDashboardInput {
    /// Revision the caller loaded before editing. Updates are optimistic-
    /// concurrency checked inside the write transaction; a stale value returns
    /// 409 instead of silently overwriting another admin's changes.
    pub expected_revision: i64,
    pub name: Option<String>,
    pub slug: Option<String>,
    pub html: Option<String>,
    pub group_ids: Option<Vec<String>>,
    pub is_public: Option<bool>,
    pub acknowledge_data_disclosure: bool,
}

/// Live authorization requirement enforced *inside* a dashboard write
/// transaction: either a session caller (REST) or an API-token caller (MCP).
/// Both are re-read under the same BEGIN IMMEDIATE transaction as the
/// mutation so revocation, demotion, deactivation, password reset or scope
/// removal that commits first is observed before any write.
pub enum WriteAuth<'a> {
    Session(&'a crate::auth::CurrentUser),
    Token {
        token_hash: &'a str,
        scope: &'a str,
        require_admin: bool,
    },
}

impl<'a> WriteAuth<'a> {
    pub fn session(current: &'a crate::auth::CurrentUser) -> Self {
        Self::Session(current)
    }

    pub fn token(token_hash: &'a str, scope: &'a str, require_admin: bool) -> Self {
        Self::Token {
            token_hash,
            scope,
            require_admin,
        }
    }
}

pub async fn authorize_write_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    write_auth: Option<&WriteAuth<'_>>,
) -> Result<(), AppError> {
    let Some(req) = write_auth else {
        return Ok(());
    };
    match req {
        WriteAuth::Session(current) => {
            crate::auth::authorize_admin_in_tx(&mut *tx, current).await?;
            Ok(())
        }
        WriteAuth::Token {
            token_hash,
            scope,
            require_admin,
        } => {
            let live = crate::api_tokens::verify_token_in_tx(&mut *tx, token_hash).await?;
            if *require_admin && !live.user.is_admin {
                return Err(AppError::Forbidden(format!(
                    "admin token owner required for {scope}"
                )));
            }
            if !live.has_scope(scope) {
                return Err(AppError::Forbidden(format!(
                    "missing required scope: {}",
                    scope
                )));
            }
            Ok(())
        }
    }
}

fn validate_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
        return Err(AppError::Unprocessable(
            "name must be 1-80 characters and contain no control characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

fn validate_slug(raw: &str) -> Result<String, AppError> {
    let valid = !raw.is_empty()
        && raw.len() <= 80
        && raw
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        return Err(AppError::Unprocessable(
            "slug must be 1-80 characters of [a-z0-9-]".to_string(),
        ));
    }
    Ok(raw.to_string())
}

fn validate_html(raw: &str) -> Result<(), AppError> {
    if raw.is_empty() || raw.len() > MAX_HTML_BYTES {
        return Err(AppError::Unprocessable(
            "html must be 1-1000000 bytes".to_string(),
        ));
    }
    Ok(())
}

fn validate_raw_group_ids(raw: &[String]) -> Result<(), AppError> {
    let mut seen = std::collections::HashSet::new();
    let unique = raw.iter().filter(|id| seen.insert(*id)).count();
    if unique > MAX_GROUPS {
        return Err(AppError::Unprocessable(
            "at most 100 groups may be assigned".to_string(),
        ));
    }
    Ok(())
}

async fn validate_group_ids_in(
    conn: &mut SqliteConnection,
    raw: &[String],
) -> Result<Vec<String>, AppError> {
    validate_raw_group_ids(raw)?;
    crate::visibility::validate_group_ids(conn, raw).await
}

const DASHBOARD_COLUMNS: &str = "id, name, slug, \
    CASE WHEN length(html) > 0 THEN 1 ELSE 0 END AS has_html, \
    created_by_user_id, created_at, updated_at, revision, is_public";

fn dashboard_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<DashboardView, sqlx::Error> {
    Ok(DashboardView {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        slug: row.try_get("slug")?,
        created_by_user_id: row.try_get("created_by_user_id")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        revision: row.try_get("revision")?,
        has_html: row.try_get::<i64, _>("has_html")? != 0,
        is_public: row.try_get::<i64, _>("is_public")? != 0,
        group_ids: None,
    })
}

async fn group_ids_for(
    conn: &mut SqliteConnection,
    dashboard_id: &str,
) -> Result<Vec<String>, AppError> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT group_id FROM dashboard_group_access WHERE dashboard_id = ? ORDER BY group_id",
    )
    .bind(dashboard_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids)
}

pub async fn list_dashboards(
    state: &AppState,
    user: &UserView,
    limit: i64,
    offset: i64,
) -> Result<(i64, Vec<DashboardView>), AppError> {
    let mut tx = state.pool.begin().await?;
    let (total, rows) = if user.is_admin {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboards")
            .fetch_one(&mut *tx)
            .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DASHBOARD_COLUMNS} FROM dashboards ORDER BY created_at, id LIMIT ? OFFSET ?"
        )))
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
        (total, rows)
    } else {
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM dashboards d WHERE d.is_public = 1 OR EXISTS ( \
               SELECT 1 FROM dashboard_group_access dga \
               JOIN group_members gm ON gm.group_id = dga.group_id \
               WHERE dga.dashboard_id = d.id AND gm.user_id = ? \
             )",
        )
        .bind(&user.id)
        .fetch_one(&mut *tx)
        .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DASHBOARD_COLUMNS} FROM dashboards d \
             WHERE d.is_public = 1 OR EXISTS ( \
               SELECT 1 FROM dashboard_group_access dga \
               JOIN group_members gm ON gm.group_id = dga.group_id \
               WHERE dga.dashboard_id = d.id AND gm.user_id = ? \
             ) ORDER BY created_at, id LIMIT ? OFFSET ?"
        )))
        .bind(&user.id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
        (total, rows)
    };
    tx.commit().await?;
    let dashboards = rows
        .iter()
        .map(dashboard_from_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok((total, dashboards))
}

/// Dashboard metadata when visible to the user, otherwise `None` (404).
/// Group ids are only disclosed to admins.
pub async fn get_dashboard(
    state: &AppState,
    id: &str,
    user: &UserView,
) -> Result<Option<DashboardView>, AppError> {
    let row = if user.is_admin {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DASHBOARD_COLUMNS} FROM dashboards WHERE id = ?"
        )))
        .bind(id)
        .fetch_optional(&state.pool)
        .await?
    } else {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DASHBOARD_COLUMNS} FROM dashboards d WHERE d.id = ? AND (d.is_public = 1 OR EXISTS ( \
               SELECT 1 FROM dashboard_group_access dga \
               JOIN group_members gm ON gm.group_id = dga.group_id \
               WHERE dga.dashboard_id = d.id AND gm.user_id = ? \
             ))"
        )))
        .bind(id)
        .bind(&user.id)
        .fetch_optional(&state.pool)
        .await?
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let mut view = dashboard_from_row(&row)?;
    if user.is_admin {
        let mut conn = state.pool.acquire().await?;
        view.group_ids = Some(group_ids_for(&mut conn, &view.id).await?);
    }
    Ok(Some(view))
}

pub async fn get_dashboard_content(
    state: &AppState,
    id: &str,
    user: &UserView,
) -> Result<Option<StoredDashboard>, AppError> {
    let row = if user.is_admin {
        sqlx::query("SELECT html, legacy_site_id, legacy_scoped FROM dashboards WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?
    } else {
        sqlx::query(
            "SELECT d.html, d.legacy_site_id, d.legacy_scoped FROM dashboards d \
             WHERE d.id = ? AND (d.is_public = 1 OR EXISTS ( \
               SELECT 1 FROM dashboard_group_access dga \
               JOIN group_members gm ON gm.group_id = dga.group_id \
               WHERE dga.dashboard_id = d.id AND gm.user_id = ? \
             ))",
        )
        .bind(id)
        .bind(&user.id)
        .fetch_optional(&state.pool)
        .await?
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let html: String = row.try_get("html")?;
    let legacy_scoped: i64 = row.try_get("legacy_scoped")?;
    let legacy_site_id: Option<String> = row.try_get("legacy_site_id")?;
    let scope = if legacy_scoped != 0 {
        match legacy_site_id {
            Some(site_id) => DashboardScope::LegacySite(site_id),
            None => DashboardScope::LegacySiteRemoved,
        }
    } else {
        DashboardScope::Global
    };
    Ok(Some(StoredDashboard { html, scope }))
}

async fn insert_dashboard_groups(
    tx: &mut Transaction<'_, Sqlite>,
    dashboard_id: &str,
    group_ids: &[String],
) -> Result<(), sqlx::Error> {
    for chunk in group_ids.chunks(MAX_GROUPS) {
        let mut qb: QueryBuilder<Sqlite> =
            QueryBuilder::new("INSERT INTO dashboard_group_access (dashboard_id, group_id) ");
        qb.push_values(chunk, |mut b, group_id| {
            b.push_bind(dashboard_id).push_bind(group_id);
        });
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

pub async fn create_dashboard(
    state: &AppState,
    created_by_user_id: &str,
    input: CreateDashboardInput,
    write_auth: Option<&WriteAuth<'_>>,
) -> Result<DashboardView, AppError> {
    let name = validate_name(&input.name)?;
    let html = input.html;
    validate_html(&html)?;
    let provided_slug = match &input.slug {
        Some(raw) => Some(validate_slug(raw)?),
        None => None,
    };
    let is_public = input.is_public;
    let group_ids = input.group_ids.unwrap_or_default();
    validate_raw_group_ids(&group_ids)?;
    if is_public && !group_ids.is_empty() {
        return Err(AppError::Unprocessable(
            "free-for-all dashboards cannot also have group grants".to_string(),
        ));
    }
    if (is_public || !group_ids.is_empty()) && !input.acknowledge_data_disclosure {
        return Err(AppError::Unprocessable(ACK_HINT.to_string()));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let slug = provided_slug.unwrap_or_else(|| format!("dash-{}", &id[..8]));
    let now = crate::auth::now_iso();

    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = authorize_write_in_tx(&mut tx, write_auth).await {
        tx.rollback().await?;
        return Err(err);
    }
    let group_ids = match validate_group_ids_in(&mut tx, &group_ids).await {
        Ok(ids) => ids,
        Err(err) => {
            tx.rollback().await?;
            return Err(err);
        }
    };
    let result = sqlx::query(
        "INSERT INTO dashboards \
         (id, name, slug, html, created_by_user_id, created_at, updated_at, revision, is_public) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&slug)
    .bind(&html)
    .bind(created_by_user_id)
    .bind(&now)
    .bind(&now)
    .bind(is_public)
    .execute(&mut *tx)
    .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await?;
            return Err(AppError::Conflict(
                "dashboard slug already exists".to_string(),
            ));
        }
        Err(err) => return Err(err.into()),
    }
    insert_dashboard_groups(&mut tx, &id, &group_ids).await?;
    tx.commit().await?;

    let admin = admin_view(created_by_user_id);
    get_dashboard(state, &id, &admin)
        .await?
        .ok_or_else(|| AppError::Internal("dashboard disappeared after create".to_string()))
}

/// A synthetic admin view used only for internal read-back of fields that are
/// admin-visible (group ids). Never returned as an authenticated identity.
fn admin_view(user_id: &str) -> UserView {
    UserView {
        id: user_id.to_string(),
        username: String::new(),
        display_name: None,
        is_admin: true,
        is_active: true,
        kind: "adult".to_string(),
        created_at: String::new(),
        updated_at: String::new(),
        last_login_at: None,
    }
}

pub async fn update_dashboard(
    state: &AppState,
    id: &str,
    input: UpdateDashboardInput,
    write_auth: Option<&WriteAuth<'_>>,
) -> Result<DashboardView, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = authorize_write_in_tx(&mut tx, write_auth).await {
        tx.rollback().await?;
        return Err(err);
    }
    let row =
        sqlx::query("SELECT name, slug, html, revision, is_public FROM dashboards WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Err(AppError::NotFound("dashboard not found".to_string()));
    };
    let old_name: String = row.try_get("name")?;
    let old_slug: String = row.try_get("slug")?;
    let old_html: String = row.try_get("html")?;
    let current_revision: i64 = row.try_get("revision")?;
    let old_public = row.try_get::<i64, _>("is_public")? != 0;
    if input.expected_revision != current_revision {
        tx.rollback().await?;
        return Err(AppError::Conflict(format!(
            "dashboard revision conflict: expected revision {}, current revision {}; \
             reload the dashboard and retry",
            input.expected_revision, current_revision
        )));
    }

    let name = match &input.name {
        Some(raw) => match validate_name(raw) {
            Ok(v) => v,
            Err(err) => {
                tx.rollback().await?;
                return Err(err);
            }
        },
        None => old_name,
    };
    let slug = match &input.slug {
        Some(raw) => match validate_slug(raw) {
            Ok(v) => v,
            Err(err) => {
                tx.rollback().await?;
                return Err(err);
            }
        },
        None => old_slug,
    };
    let html = match &input.html {
        Some(raw) => {
            if let Err(err) = validate_html(raw) {
                tx.rollback().await?;
                return Err(err);
            }
            raw.clone()
        }
        None => old_html,
    };
    let validated_groups = match &input.group_ids {
        Some(raw) => match validate_group_ids_in(&mut tx, raw).await {
            Ok(ids) => Some(ids),
            Err(err) => {
                tx.rollback().await?;
                return Err(err);
            }
        },
        None => None,
    };
    let resulting_public = input.is_public.unwrap_or(old_public);
    if validated_groups.as_ref().is_some_and(|ids| !ids.is_empty()) && resulting_public {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(
            "free-for-all dashboards cannot also have group grants".to_string(),
        ));
    }

    // Fail closed on disclosure: changing the HTML of a dashboard that is (or
    // remains) shared with non-admin groups or all users, switching sharing on,
    // or setting non-empty group grants requires an explicit trusted-admin
    // acknowledgement each time.
    let existing_groups: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM dashboard_group_access WHERE dashboard_id = ?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    let resulting_groups = match &validated_groups {
        Some(ids) => ids.len() as i64,
        None if resulting_public => 0,
        None => existing_groups,
    };
    let resulting_shared = resulting_public || resulting_groups > 0;
    let enabling_public = resulting_public && !old_public;
    let setting_groups = validated_groups.as_ref().is_some_and(|ids| !ids.is_empty());
    let changing_html_on_shared = resulting_shared && input.html.is_some();
    if (enabling_public || setting_groups || changing_html_on_shared)
        && !input.acknowledge_data_disclosure
    {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(ACK_HINT.to_string()));
    }

    let result = sqlx::query(
        "UPDATE dashboards SET name = ?, slug = ?, html = ?, is_public = ?, updated_at = ?, \
         revision = revision + 1 WHERE id = ? AND revision = ?",
    )
    .bind(&name)
    .bind(&slug)
    .bind(&html)
    .bind(resulting_public)
    .bind(crate::auth::now_iso())
    .bind(id)
    .bind(input.expected_revision)
    .execute(&mut *tx)
    .await;
    match result {
        Ok(done) if done.rows_affected() == 1 => {}
        Ok(_) => {
            tx.rollback().await?;
            return Err(AppError::Conflict(format!(
                "dashboard revision conflict: expected revision {}; \
                 reload the dashboard and retry",
                input.expected_revision
            )));
        }
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await?;
            return Err(AppError::Conflict(
                "dashboard slug already exists".to_string(),
            ));
        }
        Err(err) => return Err(err.into()),
    }
    if resulting_public || validated_groups.is_some() {
        let groups_to_write = validated_groups.unwrap_or_default();
        sqlx::query("DELETE FROM dashboard_group_access WHERE dashboard_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        insert_dashboard_groups(&mut tx, id, &groups_to_write).await?;
    }
    let created_by: Option<String> =
        sqlx::query_scalar("SELECT created_by_user_id FROM dashboards WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;

    let admin = admin_view(created_by.as_deref().unwrap_or(""));
    get_dashboard(state, id, &admin)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))
}

pub async fn delete_dashboard(
    state: &AppState,
    id: &str,
    write_auth: Option<&WriteAuth<'_>>,
) -> Result<bool, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = authorize_write_in_tx(&mut tx, write_auth).await {
        tx.rollback().await?;
        return Err(err);
    }
    let result = sqlx::query("DELETE FROM dashboards WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

pub async fn set_dashboard_groups(
    state: &AppState,
    id: &str,
    raw_group_ids: &[String],
    acknowledge_data_disclosure: bool,
    write_auth: Option<&WriteAuth<'_>>,
) -> Result<Option<DashboardView>, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Err(err) = authorize_write_in_tx(&mut tx, write_auth).await {
        tx.rollback().await?;
        return Err(err);
    }
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT CASE WHEN is_public = 1 THEN 2 ELSE 1 END FROM dashboards WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(exists) = exists else {
        tx.rollback().await?;
        return Ok(None);
    };
    let is_public = exists == 2;
    let group_ids = match validate_group_ids_in(&mut tx, raw_group_ids).await {
        Ok(ids) => ids,
        Err(err) => {
            tx.rollback().await?;
            return Err(err);
        }
    };
    if is_public && !group_ids.is_empty() {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(
            "free-for-all dashboards cannot also have group grants; switch to selected groups first"
                .to_string(),
        ));
    }
    if !group_ids.is_empty() && !acknowledge_data_disclosure {
        tx.rollback().await?;
        return Err(AppError::Unprocessable(ACK_HINT.to_string()));
    }
    sqlx::query("DELETE FROM dashboard_group_access WHERE dashboard_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    insert_dashboard_groups(&mut tx, id, &group_ids).await?;
    sqlx::query("UPDATE dashboards SET revision = revision + 1, updated_at = ? WHERE id = ?")
        .bind(crate::auth::now_iso())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let created_by: Option<String> =
        sqlx::query_scalar("SELECT created_by_user_id FROM dashboards WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    let admin = admin_view(created_by.as_deref().unwrap_or(""));
    get_dashboard(state, id, &admin).await
}
