//! Site sync orchestration. The HA token comes from the encrypted store (or,
//! for legacy sites, the allowlisted environment variable named by `token_env`),
//! is zeroized after use and is never stored in plaintext, logged or returned.
//! Source-available, All Rights Reserved (see LICENSE).

use sqlx::{QueryBuilder, Sqlite};

use crate::auth::{self, CurrentUser};
use crate::connector;
use crate::error::AppError;
use crate::models::{SiteRecord, SiteView};
use crate::secrets;
use crate::state::AppState;

/// Rows per multi-row INSERT in the inventory transaction.
const INSERT_CHUNK: usize = 200;

/// Persist a failed sync, but only if the site is still at the revision the
/// failed sync started with; a stale failure must never overwrite the status
/// of a newer configuration.
async fn record_failure(
    state: &AppState,
    site_id: &str,
    expected_revision: i64,
    message: &str,
    auth: Option<&CurrentUser>,
) -> Result<(), AppError> {
    let safe: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(current) = auth {
        auth::authorize_admin_in_tx(&mut tx, current).await?;
    }
    sqlx::query(
        "UPDATE site_status SET ok = 0, error = ? WHERE site_id = ? \
         AND EXISTS (SELECT 1 FROM sites WHERE id = ? AND revision = ?)",
    )
    .bind(&safe)
    .bind(site_id)
    .bind(site_id)
    .bind(expected_revision)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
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

fn load_sync_record(row: &sqlx::sqlite::SqliteRow) -> Result<SiteRecord, sqlx::Error> {
    use sqlx::Row;
    Ok(SiteRecord {
        id: row.try_get("id")?,
        url: row.try_get("url")?,
        token_env: row.try_get("token_env")?,
        token_ciphertext: row.try_get("token_ciphertext")?,
        revision: row.try_get("revision")?,
    })
}

/// Run one sync for a site and return the refreshed view (with status). A
/// connector failure is recorded in `site_status.error`, not returned as an
/// HTTP error, so the caller always sees the observed status via read-back.
///
/// Concurrency: the global sync slot bounds how many syncs run at once, and
/// the per-site lock serializes syncs of the same site. Results from a sync
/// whose site configuration changed while it was in flight are discarded.
pub async fn sync_site(
    state: &AppState,
    site_id: &str,
    auth: Option<&CurrentUser>,
) -> Result<SiteView, AppError> {
    // Take the per-site lock before a global slot so queued same-site syncs do
    // not consume global permits while they wait.
    let site_lock = state.site_sync_lock(site_id);
    let _guard = site_lock.lock().await;
    let slot = state.try_sync_slot()?;
    sync_site_locked(state, site_id, slot, auth).await
}

/// Run a sync with a slot the caller already reserved (used by `create_site`
/// so a saturated sync queue rejects creation before anything is persisted).
pub async fn sync_site_with_slot(
    state: &AppState,
    site_id: &str,
    slot: tokio::sync::OwnedSemaphorePermit,
    auth: Option<&CurrentUser>,
) -> Result<SiteView, AppError> {
    let site_lock = state.site_sync_lock(site_id);
    let _guard = site_lock.lock().await;
    sync_site_locked(state, site_id, slot, auth).await
}

async fn sync_site_locked(
    state: &AppState,
    site_id: &str,
    _slot: tokio::sync::OwnedSemaphorePermit,
    auth: Option<&CurrentUser>,
) -> Result<SiteView, AppError> {
    let site: Option<SiteRecord> = sqlx::query(
        "SELECT id, url, token_env, token_ciphertext, revision FROM sites WHERE id = ?",
    )
    .bind(site_id)
    .fetch_optional(&state.pool)
    .await?
    .as_ref()
    .map(load_sync_record)
    .transpose()?;
    let Some(site) = site else {
        return Err(AppError::NotFound("site not found".to_string()));
    };

    let token = match secrets::resolve_site_token(
        &state.config,
        site_id,
        Some(&site.token_env),
        site.token_ciphertext.as_deref(),
    ) {
        Ok(token) => token,
        Err(message) => {
            record_failure(state, site_id, site.revision, &message, auth).await?;
            return load_site(state, site_id)
                .await?
                .ok_or_else(|| AppError::NotFound("site not found".to_string()));
        }
    };

    let expected_revision = site.revision;
    let result = connector::fetch_inventory(&state.http, &site.url, token.as_str()).await;
    drop(token);

    match result {
        Err(err) => {
            tracing::warn!(site_id = %site_id, error = %err, "site sync failed");
            record_failure(state, site_id, expected_revision, &err, auth).await?;
        }
        Ok(inventory) => {
            match replace_inventory(state, site_id, expected_revision, &inventory, auth).await {
                Ok(true) => {
                    tracing::info!(
                        site_id = %site_id,
                        entities = inventory.entities.len(),
                        devices = inventory.devices.len(),
                        areas = inventory.areas.len(),
                        floors = inventory.floors.len(),
                        "site sync succeeded"
                    );
                }
                Ok(false) => {
                    tracing::info!(
                        site_id = %site_id,
                        "site configuration changed during sync; result discarded"
                    );
                }
                Err(err) => {
                    if matches!(err, AppError::Unauthorized(_) | AppError::Forbidden(_)) {
                        return Err(err);
                    }
                    tracing::warn!(
                        site_id = %site_id,
                        error = %err.message(),
                        "could not store site inventory"
                    );
                    record_failure(
                        state,
                        site_id,
                        expected_revision,
                        "failed to store inventory",
                        auth,
                    )
                    .await?;
                }
            }
        }
    }
    load_site(state, site_id)
        .await?
        .ok_or_else(|| AppError::NotFound("site not found".to_string()))
}

async fn insert_floors(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    floors: &[connector::Floor],
) -> Result<(), sqlx::Error> {
    for chunk in floors.chunks(INSERT_CHUNK) {
        let mut qb: QueryBuilder<Sqlite> =
            QueryBuilder::new("INSERT OR REPLACE INTO floors (site_id, floor_id, name) ");
        qb.push_values(chunk, |mut b, floor| {
            b.push_bind(site_id)
                .push_bind(&floor.floor_id)
                .push_bind(&floor.name);
        });
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

async fn insert_areas(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    areas: &[connector::Area],
) -> Result<(), sqlx::Error> {
    for chunk in areas.chunks(INSERT_CHUNK) {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
            "INSERT OR REPLACE INTO areas (site_id, area_id, name, floor_id, floor_name) ",
        );
        qb.push_values(chunk, |mut b, area| {
            b.push_bind(site_id)
                .push_bind(&area.area_id)
                .push_bind(&area.name)
                .push_bind(&area.floor_id)
                .push_bind(&area.floor_name);
        });
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

/// Clear camera settings when a device was absent or missing before this sync
/// and is returning in the incoming registry. This runs before `insert_devices`
/// flips `absent` back to 0, so stale selections/outdoor flags cannot survive
/// the absent-to-present transition.
async fn clear_camera_settings_for_returning_devices(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    devices: &[connector::Device],
) -> Result<(), sqlx::Error> {
    if devices.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = devices.iter().map(|d| d.device_id.as_str()).collect();
    let ids_json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string());
    sqlx::query(
        "DELETE FROM camera_selected_users \
         WHERE site_id = ? AND EXISTS ( \
           SELECT 1 FROM cameras c \
           WHERE c.site_id = camera_selected_users.site_id \
             AND c.entity_id = camera_selected_users.entity_id \
             AND c.device_id IS NOT NULL \
             AND c.device_id IN (SELECT value FROM json_each(?)) \
             AND NOT EXISTS (SELECT 1 FROM devices d \
                 WHERE d.site_id = c.site_id AND d.device_id = c.device_id \
                   AND d.absent = 0))",
    )
    .bind(site_id)
    .bind(&ids_json)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE cameras SET outdoor = 0 \
         WHERE site_id = ? AND device_id IS NOT NULL \
           AND device_id IN (SELECT value FROM json_each(?)) \
           AND NOT EXISTS (SELECT 1 FROM devices d \
               WHERE d.site_id = cameras.site_id AND d.device_id = cameras.device_id \
                 AND d.absent = 0)",
    )
    .bind(site_id)
    .bind(&ids_json)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn reset_returning_devices_to_unassigned(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    devices: &[connector::Device],
) -> Result<(), sqlx::Error> {
    if devices.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = devices.iter().map(|d| d.device_id.as_str()).collect();
    let ids_json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string());
    // A device that was absent and is now back could be a different physical
    // device reassigned the old HA device_id. Reset its bucket to Unassigned
    // before marking it present again: an admin must explicitly re-assign it.
    sqlx::query(
        "UPDATE devices SET bucket_id = ? WHERE site_id = ? AND absent = 1 \
           AND device_id IN (SELECT value FROM json_each(?))",
    )
    .bind(crate::visibility::UNASSIGNED_BUCKET_ID)
    .bind(site_id)
    .bind(ids_json)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_devices(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    devices: &[connector::Device],
) -> Result<(), sqlx::Error> {
    // Upsert (not INSERT OR REPLACE) so a device's bucket survives a resync
    // while it stays present. New devices start in the system Unassigned bucket.
    // A returning absent device was reset to Unassigned before this call.
    for chunk in devices.chunks(INSERT_CHUNK) {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
            "INSERT INTO devices (site_id, device_id, name, manufacturer, model, area_id, bucket_id, carries_camera) ",
        );
        qb.push_values(chunk, |mut b, device| {
            b.push_bind(site_id)
                .push_bind(&device.device_id)
                .push_bind(&device.name)
                .push_bind(&device.manufacturer)
                .push_bind(&device.model)
                .push_bind(&device.area_id)
                .push_bind(crate::visibility::UNASSIGNED_BUCKET_ID)
                .push_bind(device.carries_camera as i64);
        });
        qb.push(
            " ON CONFLICT(site_id, device_id) DO UPDATE SET \
             name = excluded.name, manufacturer = excluded.manufacturer, \
             model = excluded.model, area_id = excluded.area_id, \
             carries_camera = excluded.carries_camera, \
             absent = 0, absent_at = NULL",
        );
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

async fn mark_missing_devices_absent(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    devices: &[connector::Device],
) -> Result<(), sqlx::Error> {
    let ids: Vec<&str> = devices.iter().map(|d| d.device_id.as_str()).collect();
    let ids_json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string());
    // Retain the row (and its bucket assignment for admin inspection)
    // fail-closed instead of deleting. Even an empty/transient registry marks
    // every device absent; assignments are never used while absent and are
    // reset to Unassigned when the device returns.
    sqlx::query(
        "UPDATE devices SET absent = 1, absent_at = coalesce(absent_at, ?) \
         WHERE site_id = ? AND device_id NOT IN (SELECT value FROM json_each(?))",
    )
    .bind(auth::now_iso())
    .bind(site_id)
    .bind(ids_json)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_entities(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    entities: &[connector::Entity],
) -> Result<(), sqlx::Error> {
    for chunk in entities.chunks(INSERT_CHUNK) {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
            "INSERT OR REPLACE INTO entities \
             (site_id, entity_id, domain, friendly_name, state, device_id, area_id, area_name, \
              floor_id, floor_name, last_updated) ",
        );
        qb.push_values(chunk, |mut b, entity| {
            b.push_bind(site_id)
                .push_bind(&entity.entity_id)
                .push_bind(&entity.domain)
                .push_bind(&entity.friendly_name)
                .push_bind(&entity.state)
                .push_bind(&entity.device_id)
                .push_bind(&entity.area_id)
                .push_bind(&entity.area_name)
                .push_bind(&entity.floor_id)
                .push_bind(&entity.floor_name)
                .push_bind(&entity.last_updated);
        });
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

/// Keep per-camera settings fail closed across syncs: a camera that disappears
/// from the inventory loses its row, selections and outdoor flag (so a returning
/// camera starts with nobody selected); a camera whose device_id changes also
/// loses selections and its outdoor flag before the new association is stored.
async fn sync_camera_settings(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    site_id: &str,
    entities: &[connector::Entity],
) -> Result<(), sqlx::Error> {
    let camera_ids: Vec<&str> = entities
        .iter()
        .filter(|entity| entity.domain == "camera")
        .map(|entity| entity.entity_id.as_str())
        .collect();
    let ids_json = serde_json::to_string(&camera_ids).unwrap_or_else(|_| "[]".to_string());

    // Cameras no longer present: drop the row (selections cascade) and its
    // outdoor flag. A future camera with the same entity_id starts fresh.
    sqlx::query(
        "DELETE FROM cameras WHERE site_id = ? \
           AND entity_id NOT IN (SELECT value FROM json_each(?))",
    )
    .bind(site_id)
    .bind(&ids_json)
    .execute(&mut **tx)
    .await?;

    // Cameras whose device disappeared (marked absent or missing): clear
    // selections and the outdoor flag.
    sqlx::query(
        "DELETE FROM camera_selected_users \
         WHERE site_id = ? AND EXISTS ( \
           SELECT 1 FROM cameras c \
           WHERE c.site_id = camera_selected_users.site_id \
             AND c.entity_id = camera_selected_users.entity_id \
             AND c.device_id IS NOT NULL AND NOT EXISTS ( \
                   SELECT 1 FROM devices d \
                   WHERE d.site_id = c.site_id AND d.device_id = c.device_id \
                     AND d.absent = 0))",
    )
    .bind(site_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE cameras SET outdoor = 0 \
         WHERE site_id = ? AND device_id IS NOT NULL AND NOT EXISTS ( \
               SELECT 1 FROM devices d \
               WHERE d.site_id = cameras.site_id \
                 AND d.device_id = cameras.device_id AND d.absent = 0)",
    )
    .bind(site_id)
    .execute(&mut **tx)
    .await?;

    // A camera that moved to another device, or whose registry identity changed
    // (replaced under the same entity_id), starts again with nobody selected.
    for entity in entities.iter().filter(|entity| entity.domain == "camera") {
        sqlx::query(
            "DELETE FROM camera_selected_users \
             WHERE site_id = ? AND entity_id = ? AND EXISTS ( \
               SELECT 1 FROM cameras c \
               WHERE c.site_id = camera_selected_users.site_id \
                 AND c.entity_id = camera_selected_users.entity_id \
                 AND (c.device_id IS NOT ? OR c.registry_identity IS NOT ?))",
        )
        .bind(site_id)
        .bind(&entity.entity_id)
        .bind(&entity.device_id)
        .bind(&entity.registry_identity)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO cameras (site_id, entity_id, device_id, registry_identity, outdoor) \
             VALUES (?, ?, ?, ?, 0) \
             ON CONFLICT(site_id, entity_id) DO UPDATE SET \
               outdoor = CASE WHEN cameras.device_id IS excluded.device_id \
                               AND cameras.registry_identity IS excluded.registry_identity \
                              THEN cameras.outdoor ELSE 0 END, \
               device_id = excluded.device_id, \
               registry_identity = excluded.registry_identity",
        )
        .bind(site_id)
        .bind(&entity.entity_id)
        .bind(&entity.device_id)
        .bind(&entity.registry_identity)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Atomically replace a site's inventory. Returns `false` (and writes nothing)
/// when the site's revision changed since the sync started, so an older sync
/// cannot overwrite newer configuration or status.
async fn replace_inventory(
    state: &AppState,
    site_id: &str,
    expected_revision: i64,
    inventory: &connector::Inventory,
    auth: Option<&CurrentUser>,
) -> Result<bool, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(current) = auth {
        auth::authorize_admin_in_tx(&mut tx, current).await?;
    }

    let revision: Option<i64> = sqlx::query_scalar("SELECT revision FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_optional(&mut *tx)
        .await?;
    if revision != Some(expected_revision) {
        tx.rollback().await?;
        return Ok(false);
    }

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

    insert_floors(&mut tx, site_id, &inventory.floors).await?;
    insert_areas(&mut tx, site_id, &inventory.areas).await?;
    reset_returning_devices_to_unassigned(&mut tx, site_id, &inventory.devices).await?;
    clear_camera_settings_for_returning_devices(&mut tx, site_id, &inventory.devices).await?;
    insert_devices(&mut tx, site_id, &inventory.devices).await?;
    mark_missing_devices_absent(&mut tx, site_id, &inventory.devices).await?;
    insert_entities(&mut tx, site_id, &inventory.entities).await?;
    sync_camera_settings(&mut tx, site_id, &inventory.entities).await?;

    let unavailable = inventory
        .entities
        .iter()
        .filter(|e| e.state.as_deref() == Some("unavailable"))
        .count() as i64;

    let updated = sqlx::query(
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
    if updated.rows_affected() != 1 {
        tx.rollback().await?;
        return Err(sqlx::Error::RowNotFound.into());
    }

    tx.commit().await?;
    Ok(true)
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
                if let Err(err) = sync_site(state, &id, None).await {
                    tracing::warn!(site_id = %id, error = %err.message(), "sync skipped");
                }
            }
        }
        Err(err) => tracing::error!(error = %err, "could not list sites for sync"),
    }
}
