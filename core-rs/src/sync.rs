//! Site sync orchestration: the HA token is read from the environment variable
//! named by `token_env` at sync time and zeroized afterwards. It is never
//! stored in the database, logged, or returned by the API.
//! Source-available, All Rights Reserved (see LICENSE).

use zeroize::Zeroizing;

use crate::auth;
use crate::connector;
use crate::error::AppError;
use crate::models::{SiteRecord, SiteView};
use crate::state::AppState;

/// Persist a failed sync. Previous inventory stays visible as last-known data.
pub async fn record_failure(
    state: &AppState,
    site_id: &str,
    message: &str,
) -> Result<(), AppError> {
    let safe: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    sqlx::query("UPDATE site_status SET ok = 0, error = ? WHERE site_id = ?")
        .bind(&safe)
        .bind(site_id)
        .execute(&state.pool)
        .await?;
    Ok(())
}

pub async fn load_site(state: &AppState, site_id: &str) -> Result<Option<SiteView>, AppError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM sites s LEFT JOIN site_status st ON st.site_id = s.id WHERE s.id = ?",
        crate::models::SITE_COLUMNS
    )))
    .bind(site_id)
    .fetch_optional(&state.pool)
    .await?;
    row.as_ref()
        .map(SiteView::from_row)
        .transpose()
        .map_err(Into::into)
}

pub async fn list_sites(state: &AppState) -> Result<Vec<SiteView>, AppError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM sites s LEFT JOIN site_status st ON st.site_id = s.id \
         ORDER BY s.created_at, s.name",
        crate::models::SITE_COLUMNS
    )))
    .fetch_all(&state.pool)
    .await?;
    let sites = rows
        .iter()
        .map(SiteView::from_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(sites)
}

/// Run one sync for a site and return the refreshed view (with status). A
/// connector failure is recorded in `site_status.error`, not returned as an
/// HTTP error, so the caller always sees the observed status via read-back.
pub async fn sync_site(state: &AppState, site_id: &str) -> Result<SiteView, AppError> {
    let site: Option<SiteRecord> = sqlx::query("SELECT id, url, token_env FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_optional(&state.pool)
        .await?
        .map(|row| {
            use sqlx::Row;
            Ok::<SiteRecord, sqlx::Error>(SiteRecord {
                id: row.try_get("id")?,
                url: row.try_get("url")?,
                token_env: row.try_get("token_env")?,
            })
        })
        .transpose()?;
    let Some(site) = site else {
        return Err(AppError::NotFound("site not found".to_string()));
    };

    let token = match std::env::var(&site.token_env) {
        Ok(value) if !value.is_empty() => Zeroizing::new(value),
        _ => {
            record_failure(
                state,
                site_id,
                &format!("environment variable {} is not set", site.token_env),
            )
            .await?;
            return load_site(state, site_id)
                .await?
                .ok_or_else(|| AppError::NotFound("site not found".to_string()));
        }
    };

    let result = connector::fetch_inventory(&state.http, &site.url, token.as_str()).await;
    drop(token);

    match result {
        Err(err) => {
            tracing::warn!(site_id = %site_id, error = %err, "site sync failed");
            record_failure(state, site_id, &err).await?;
        }
        Ok(inventory) => {
            replace_inventory(state, site_id, &inventory).await?;
            tracing::info!(
                site_id = %site_id,
                entities = inventory.entities.len(),
                areas = inventory.areas.len(),
                floors = inventory.floors.len(),
                "site sync succeeded"
            );
        }
    }
    load_site(state, site_id)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))
}

async fn replace_inventory(
    state: &AppState,
    site_id: &str,
    inventory: &connector::Inventory,
) -> Result<(), AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;

    sqlx::query("DELETE FROM entities WHERE site_id = ?")
        .bind(site_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM areas WHERE site_id = ?")
        .bind(site_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM floors WHERE site_id = ?")
        .bind(site_id)
        .execute(&mut *tx)
        .await?;

    for floor in &inventory.floors {
        sqlx::query("INSERT OR REPLACE INTO floors (site_id, floor_id, name) VALUES (?, ?, ?)")
            .bind(site_id)
            .bind(&floor.floor_id)
            .bind(&floor.name)
            .execute(&mut *tx)
            .await?;
    }
    for area in &inventory.areas {
        sqlx::query(
            "INSERT OR REPLACE INTO areas (site_id, area_id, name, floor_id, floor_name) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(site_id)
        .bind(&area.area_id)
        .bind(&area.name)
        .bind(&area.floor_id)
        .bind(&area.floor_name)
        .execute(&mut *tx)
        .await?;
    }
    for entity in &inventory.entities {
        sqlx::query(
            "INSERT OR REPLACE INTO entities \
             (site_id, entity_id, domain, friendly_name, state, area_id, area_name, \
              floor_id, floor_name, last_updated) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(site_id)
        .bind(&entity.entity_id)
        .bind(&entity.domain)
        .bind(&entity.friendly_name)
        .bind(&entity.state)
        .bind(&entity.area_id)
        .bind(&entity.area_name)
        .bind(&entity.floor_id)
        .bind(&entity.floor_name)
        .bind(&entity.last_updated)
        .execute(&mut *tx)
        .await?;
    }

    let unavailable = inventory
        .entities
        .iter()
        .filter(|e| e.state.as_deref() == Some("unavailable"))
        .count() as i64;

    sqlx::query(
        "UPDATE site_status SET ok = 1, error = NULL, ha_version = ?, location_name = ?, \
         entity_count = ?, unavailable_count = ?, area_count = ?, floor_count = ?, \
         last_seen_at = ? WHERE site_id = ?",
    )
    .bind(&inventory.ha_version)
    .bind(&inventory.location_name)
    .bind(inventory.entities.len() as i64)
    .bind(unavailable)
    .bind(inventory.areas.len() as i64)
    .bind(inventory.floors.len() as i64)
    .bind(auth::now_iso())
    .bind(site_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Sync every registered site once (best-effort; errors are recorded per site).
pub async fn sync_all(state: &AppState) {
    let ids: Result<Vec<String>, _> =
        sqlx::query_scalar("SELECT id FROM sites ORDER BY created_at")
            .fetch_all(&state.pool)
            .await;
    match ids {
        Ok(ids) => {
            for id in ids {
                if let Err(err) = sync_site(state, &id).await {
                    tracing::warn!(site_id = %id, error = %err.message(), "sync skipped");
                }
            }
        }
        Err(err) => tracing::error!(error = %err, "could not list sites for sync"),
    }
}
