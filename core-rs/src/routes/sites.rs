//! Site registry and read-only inventory routes (admin-only until RBAC).
//! Source-available, All Rights Reserved (see LICENSE).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth::{self, AdminUser};
use crate::connector;
use crate::error::{is_unique_violation, AppError};
use crate::models::{SiteView, SITE_COLUMNS};
use crate::state::AppState;
use crate::sync;

const RESERVED_ENV_PREFIXES: [&str; 7] = [
    "CASTELLAN_",
    "LD_",
    "DYLD_",
    "RUST",
    "CARGO",
    "AWS_",
    "GITHUB_",
];
const RESERVED_ENV_NAMES: [&str; 13] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "HOSTNAME",
    "TMPDIR",
    "PWD",
    "TERM",
    "LANG",
    "LC_ALL",
    "SSH_AUTH_SOCK",
    "GNUPGHOME",
];

fn validate_site_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
        return Err(AppError::Unprocessable(
            "name must be 1-80 characters and contain no control characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

/// Only an environment variable *name* is stored. Internal/config/system
/// variables are refused so a site can never be pointed at Castellan's own
/// secrets or process plumbing.
pub fn validate_token_env(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    let bytes = name.as_bytes();
    let well_formed = (1..=80).contains(&bytes.len())
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_');
    let reserved = RESERVED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
        || RESERVED_ENV_NAMES.contains(&name);
    if !well_formed || reserved {
        return Err(AppError::Unprocessable(
            "token_env must be an environment variable name (A-Z, 0-9, _) that is not a reserved Castellan or system variable"
                .to_string(),
        ));
    }
    Ok(name.to_string())
}

fn validate_url(raw: &str) -> Result<String, AppError> {
    connector::validate_base_url(raw).map_err(AppError::Unprocessable)
}

pub async fn list_sites(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let sites = sync::list_sites(&state).await?;
    Ok(Json(serde_json::json!({ "sites": sites })))
}

#[derive(Deserialize)]
pub struct CreateSiteRequest {
    pub name: String,
    pub url: String,
    pub token_env: String,
}

pub async fn create_site(
    State(state): State<AppState>,
    _admin: AdminUser,
    Json(req): Json<CreateSiteRequest>,
) -> Result<(StatusCode, Json<SiteView>), AppError> {
    let name = validate_site_name(&req.name)?;
    let url = validate_url(&req.url)?;
    let token_env = validate_token_env(&req.token_env)?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = auth::now_iso();

    let result = sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&url)
    .bind(&token_env)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            return Err(AppError::Conflict("site name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    sqlx::query("INSERT INTO site_status (site_id) VALUES (?)")
        .bind(&id)
        .execute(&state.pool)
        .await?;

    let site = sync::sync_site(&state, &id).await?;
    Ok((StatusCode::CREATED, Json(site)))
}

pub async fn get_site(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<SiteView>, AppError> {
    sync::load_site(&state, &id)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))
}

#[derive(Deserialize)]
pub struct UpdateSiteRequest {
    pub name: Option<String>,
    pub url: Option<String>,
    pub token_env: Option<String>,
}

pub async fn update_site(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateSiteRequest>,
) -> Result<Json<SiteView>, AppError> {
    let existing = sync::load_site(&state, &id)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;
    let name = match &req.name {
        Some(raw) => validate_site_name(raw)?,
        None => existing.name.clone(),
    };
    let url = match &req.url {
        Some(raw) => validate_url(raw)?,
        None => existing.url.clone(),
    };
    let token_env = match &req.token_env {
        Some(raw) => validate_token_env(raw)?,
        None => existing.token_env.clone(),
    };
    let result = sqlx::query(
        "UPDATE sites SET name = ?, url = ?, token_env = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&name)
    .bind(&url)
    .bind(&token_env)
    .bind(auth::now_iso())
    .bind(&id)
    .execute(&state.pool)
    .await;
    match result {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            return Err(AppError::Conflict("site name already exists".to_string()));
        }
        Err(err) => return Err(err.into()),
    }
    sync::load_site(&state, &id)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))
}

pub async fn delete_site(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let result = sqlx::query("DELETE FROM sites WHERE id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("site not found".to_string()));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn trigger_sync(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<SiteView>, AppError> {
    Ok(Json(sync::sync_site(&state, &id).await?))
}

#[derive(Deserialize)]
pub struct EntityParams {
    pub domain: Option<String>,
    pub q: Option<String>,
    pub area_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Serialize)]
pub struct EntityView {
    pub entity_id: String,
    pub domain: String,
    pub friendly_name: Option<String>,
    pub state: Option<String>,
    pub area_id: Option<String>,
    pub area_name: Option<String>,
    pub floor_id: Option<String>,
    pub floor_name: Option<String>,
    pub last_updated: Option<String>,
}

pub async fn list_entities(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
    Query(params): Query<EntityParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    sync::load_site(&state, &id)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;

    let limit = params.limit.unwrap_or(100).clamp(1, 500);
    let offset = params.offset.unwrap_or(0).max(0);
    let domain = params
        .domain
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    if domain.as_deref().is_some_and(|d| d.len() > 64) {
        return Err(AppError::Unprocessable(
            "domain must be at most 64 characters".to_string(),
        ));
    }
    let area_id = params
        .area_id
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty());
    if area_id.as_deref().is_some_and(|a| a.len() > 128) {
        return Err(AppError::Unprocessable(
            "area_id must be at most 128 characters".to_string(),
        ));
    }
    let q = params
        .q
        .map(|q| q.trim().to_lowercase())
        .filter(|q| !q.is_empty());
    if q.as_deref().is_some_and(|q| q.chars().count() > 128) {
        return Err(AppError::Unprocessable(
            "q must be at most 128 characters".to_string(),
        ));
    }

    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM entities WHERE site_id = ? \
         AND (? IS NULL OR domain = ?) \
         AND (? IS NULL OR area_id = ?) \
         AND (? IS NULL OR instr(lower(entity_id), ?) > 0 \
              OR instr(lower(coalesce(friendly_name, '')), ?) > 0)",
    )
    .bind(&id)
    .bind(domain.as_deref())
    .bind(domain.as_deref())
    .bind(area_id.as_deref())
    .bind(area_id.as_deref())
    .bind(q.as_deref())
    .bind(q.as_deref())
    .bind(q.as_deref())
    .fetch_one(&state.pool)
    .await?;

    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT entity_id, domain, friendly_name, state, area_id, area_name, \
         floor_id, floor_name, last_updated FROM entities WHERE site_id = ? \
         AND (? IS NULL OR domain = ?) \
         AND (? IS NULL OR area_id = ?) \
         AND (? IS NULL OR instr(lower(entity_id), ?) > 0 \
              OR instr(lower(coalesce(friendly_name, '')), ?) > 0) \
         ORDER BY entity_id LIMIT ? OFFSET ?",
    )
    .bind(&id)
    .bind(domain.as_deref())
    .bind(domain.as_deref())
    .bind(area_id.as_deref())
    .bind(area_id.as_deref())
    .bind(q.as_deref())
    .bind(q.as_deref())
    .bind(q.as_deref())
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.pool)
    .await?;

    let entities = rows
        .iter()
        .map(|row| {
            Ok(EntityView {
                entity_id: row.try_get("entity_id")?,
                domain: row.try_get("domain")?,
                friendly_name: row.try_get("friendly_name")?,
                state: row.try_get("state")?,
                area_id: row.try_get("area_id")?,
                area_name: row.try_get("area_name")?,
                floor_id: row.try_get("floor_id")?,
                floor_name: row.try_get("floor_name")?,
                last_updated: row.try_get("last_updated")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;

    Ok(Json(serde_json::json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "entities": entities,
    })))
}

pub async fn list_areas(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    sync::load_site(&state, &id)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))?;
    use sqlx::Row;
    let areas = sqlx::query(
        "SELECT area_id, name, floor_id, floor_name FROM areas WHERE site_id = ? ORDER BY area_id",
    )
    .bind(&id)
    .fetch_all(&state.pool)
    .await?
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
    let floors =
        sqlx::query("SELECT floor_id, name FROM floors WHERE site_id = ? ORDER BY floor_id")
            .bind(&id)
            .fetch_all(&state.pool)
            .await?
            .iter()
            .map(|row| {
                Ok(serde_json::json!({
                    "floor_id": row.try_get::<String, _>("floor_id")?,
                    "name": row.try_get::<Option<String>, _>("name")?,
                }))
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(Json(
        serde_json::json!({ "areas": areas, "floors": floors }),
    ))
}

// Referenced so the shared column list stays single-sourced.
#[allow(dead_code)]
const _SITE_COLUMNS: &str = SITE_COLUMNS;
