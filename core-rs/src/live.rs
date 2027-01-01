//! Live values and restricted actions for sandboxed HTML dashboards.
//!
//! Permission filtering happens in the server: only entities the current user
//! can see are included in the live snapshot, and actions require effective
//! interacter access to the entity's present device bucket (direct user role
//! or a group role for a group the user belongs to, or an admin).
//! Tokens come from the encrypted site token store (or a legacy allowlisted
//! environment variable) and are never logged or exposed. Source-available,
//! All Rights Reserved (see LICENSE).

use std::collections::{HashMap, HashSet};

use futures_util::future::join_all;
use serde_json::{json, Map, Value};
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection};
use zeroize::Zeroizing;

use crate::auth;
use crate::connector;
use crate::dashboards::DashboardScope;
use crate::error::AppError;
use crate::models::UserView;
use crate::state::AppState;
use crate::visibility::AccessLevel;

pub const MAX_LIVE_BINDINGS: usize = 256;
/// The trusted runtime injected into dashboard HTML. It only reads the live
/// config embedded in the same response, updates text via `textContent`, and
/// sends action requests to the parent app. It never fetches the network.
pub const DASHBOARD_RUNTIME_JS: &str = include_str!("../web/dashboard-runtime.js");

#[derive(Debug, Clone)]
struct EntityAccess {
    level: AccessLevel,
    domain: String,
    cached_state: Option<String>,
    friendly_name: Option<String>,
    last_updated: Option<String>,
    has_present_device: bool,
    /// Rule 2 permission for this camera entity (selection + active + kind);
    /// only meaningful when `domain == "camera"`. Unselected admins still get
    /// the entity for management but only its name, never live camera data.
    camera_permitted: bool,
}

impl EntityAccess {
    fn live_data_allowed(&self) -> bool {
        self.domain != "camera" || self.camera_permitted
    }
}

pub fn valid_entity_id(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 255 {
        return false;
    }
    let Some((domain, object)) = raw.split_once('.') else {
        return false;
    };
    let valid_domain = !domain.is_empty()
        && domain.len() <= 64
        && domain
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && domain
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    let valid_object = !object.is_empty()
        && object
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    valid_domain && valid_object
}

pub fn allowed_service(domain: &str, action: &str) -> Option<&'static str> {
    match (domain, action) {
        ("light", "set_brightness") => return Some("turn_on"),
        ("climate", "set_temperature") => return Some("set_temperature"),
        _ => {}
    }
    let supported = matches!(domain, "switch" | "light" | "fan" | "input_boolean");
    if !supported {
        return None;
    }
    match action {
        "toggle" => Some("toggle"),
        "turn_on" => Some("turn_on"),
        "turn_off" => Some("turn_off"),
        _ => None,
    }
}

fn valid_site_prefix(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 80
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Parse a live binding value: either `domain.object` or
/// `site_id:domain.object`. The optional site prefix disambiguates duplicate
/// entity ids across sites and selects that site's connection for live reads
/// and actions.
fn parse_binding(raw: &str) -> Option<(Option<&str>, &str)> {
    if raw.len() > 400 {
        return None;
    }
    match raw.split_once(':') {
        Some((site, entity)) => {
            if valid_site_prefix(site) && valid_entity_id(entity) {
                Some((Some(site), entity))
            } else {
                None
            }
        }
        None if valid_entity_id(raw) => Some((None, raw)),
        None => None,
    }
}

/// Scan dashboard HTML for `data-castellan-entity` attributes. This is
/// deliberately conservative: only plain quoted values matching the entity id
/// grammar (optionally prefixed with `site_id:`) are bound, deduplicated and
/// capped.
pub fn extract_entity_ids(html: &str) -> Vec<String> {
    let mut ids = attribute_values(html, "data-castellan-entity");
    ids.retain(|value| parse_binding(value).is_some());
    ids.truncate(MAX_LIVE_BINDINGS);
    ids
}

/// Everything whose live value the dashboard needs: bound entities plus the
/// entities named only in `data-castellan-show-when` conditions. Actions are
/// still restricted to [`extract_entity_ids`].
pub fn extract_live_ids(html: &str) -> Vec<String> {
    let mut ids = extract_entity_ids(html);
    for condition in attribute_values(html, "data-castellan-show-when") {
        let Some(entity) = condition.split_whitespace().next() else {
            continue;
        };
        if parse_binding(entity).is_some() && !ids.iter().any(|id| id == entity) {
            ids.push(entity.to_string());
        }
    }
    ids.truncate(MAX_LIVE_BINDINGS);
    ids
}

/// Deduplicated quoted values of one attribute in sanitized markup.
fn attribute_values(html: &str, needle: &str) -> Vec<String> {
    let bytes = html.as_bytes();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut pos = 0usize;
    while let Some(found) = html[pos..].find(needle) {
        let at = pos + found;
        pos = at + needle.len();
        let before_ok =
            at == 0 || matches!(bytes[at - 1], b' ' | b'\t' | b'\n' | b'\r' | b'<' | b'/');
        let after = &html[pos..];
        let trimmed = after.trim_start_matches([' ', '\t', '\n', '\r']);
        if !before_ok || !trimmed.starts_with('=') {
            continue;
        }
        let mut rest = trimmed[1..].trim_start_matches([' ', '\t', '\n', '\r']);
        let quote = match rest.as_bytes().first() {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => continue,
        };
        rest = &rest[1..];
        let Some(end) = rest.find(quote) else {
            continue;
        };
        let value = &rest[..end];
        if value.len() <= 600 && seen.insert(value.to_string()) {
            ids.push(value.to_string());
        }
    }
    ids
}

fn is_sensitive_attribute_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("access_token") || key.eq_ignore_ascii_case("entity_picture")
}

fn sanitize_attr_value(value: &Value, depth: usize) -> Option<Value> {
    if depth > 3 {
        return None;
    }
    match value {
        Value::Null => Some(Value::Null),
        Value::Bool(v) => Some(Value::Bool(*v)),
        Value::Number(v) => Some(Value::Number(v.clone())),
        Value::String(v) => Some(Value::String(v.chars().take(1024).collect())),
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .take(50)
                .filter_map(|item| sanitize_attr_value(item, depth + 1))
                .collect(),
        )),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map.iter().take(100) {
                if key.len() > 128 || is_sensitive_attribute_key(key) {
                    continue;
                }
                if let Some(value) = sanitize_attr_value(item, depth + 1) {
                    out.insert(key.clone(), value);
                }
            }
            Some(Value::Object(out))
        }
    }
}

fn sanitized_state(raw: &Value) -> (Value, Value) {
    let state = match raw.get("state") {
        Some(Value::String(s)) => Value::String(s.chars().take(1024).collect()),
        Some(Value::Number(n)) => Value::Number(n.clone()),
        Some(Value::Bool(b)) => Value::String(if *b { "true" } else { "false" }.to_string()),
        Some(Value::Null) | None => Value::Null,
        Some(other) => Value::String(other.to_string().chars().take(1024).collect()),
    };
    let attributes = raw
        .get("attributes")
        .map(|attrs| sanitize_attr_value(attrs, 0))
        .unwrap_or_else(|| Some(Value::Object(Map::new())))
        .unwrap_or_else(|| Value::Object(Map::new()));
    (state, attributes)
}

struct ResolvedAccess {
    site_id: String,
    access: EntityAccess,
}

fn access_from_row(
    row: &sqlx::sqlite::SqliteRow,
    user: &UserView,
) -> Result<Option<EntityAccess>, sqlx::Error> {
    let absent: Option<i64> = row.try_get("absent")?;
    // Presence is enforced identically for admins and non-admins: an entity on
    // an absent device is hidden from live data for everyone.
    if absent == Some(1) {
        return Ok(None);
    }
    let present_device_id: Option<String> = row.try_get("present_device_id")?;
    let has_present_device = present_device_id.is_some() && absent == Some(0);
    let role: Option<String> = row.try_get("role")?;
    let domain: String = row.try_get("domain")?;
    let visible_non_admin: i64 = row.try_get("visible_non_admin")?;
    let camera_permitted: i64 = row.try_get("camera_permitted")?;
    let level = if user.is_admin {
        if domain == "camera" {
            AccessLevel::View
        } else {
            AccessLevel::Control
        }
    } else {
        if visible_non_admin == 0 {
            return Ok(None);
        }
        if domain == "camera" {
            // Permitted cameras are readable in live views but are never
            // controllable; the snapshot endpoint is the only picture path.
            AccessLevel::View
        } else {
            match role.as_deref() {
                Some("interacter") => AccessLevel::Control,
                Some("viewer") => AccessLevel::View,
                _ => AccessLevel::Hidden,
            }
        }
    };
    if level == AccessLevel::Hidden {
        return Ok(None);
    }
    Ok(Some(EntityAccess {
        level,
        domain,
        cached_state: row.try_get("cached_state")?,
        friendly_name: row.try_get("friendly_name")?,
        last_updated: row.try_get("last_updated")?,
        has_present_device,
        camera_permitted: camera_permitted != 0,
    }))
}

async fn entity_accesses(
    conn: &mut SqliteConnection,
    user: &UserView,
    site_id: Option<&str>,
    entity_id: &str,
) -> Result<Vec<ResolvedAccess>, AppError> {
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT e.site_id AS site_id, e.entity_id AS entity_id, e.domain AS domain, \
         e.friendly_name AS friendly_name, e.state AS cached_state, \
         e.last_updated AS last_updated, dev.device_id AS present_device_id, \
         dev.absent AS absent, ",
    );
    crate::visibility::push_device_role_case(&mut qb, "dev", &user.id);
    qb.push(" AS role, (");
    crate::visibility::push_entity_visible_non_admin(&mut qb, &user.id);
    qb.push(") AS visible_non_admin, (");
    crate::visibility::push_camera_entity_access(&mut qb, &user.id);
    qb.push(
        ") AS camera_permitted \
         FROM entities e \
         LEFT JOIN devices dev ON dev.site_id = e.site_id AND dev.device_id = e.device_id \
         WHERE ",
    );
    if let Some(site_id) = site_id {
        qb.push("e.site_id = ").push_bind(site_id).push(" AND ");
    }
    qb.push("e.entity_id = ").push_bind(entity_id);
    if site_id.is_none() {
        qb.push(" ORDER BY e.site_id");
    }
    let rows = qb.build().fetch_all(&mut *conn).await?;
    let mut found = Vec::new();
    for row in rows {
        if let Some(access) = access_from_row(&row, user)? {
            found.push(ResolvedAccess {
                site_id: row.try_get("site_id")?,
                access,
            });
        }
    }
    Ok(found)
}

async fn entity_access(
    conn: &mut SqliteConnection,
    user: &UserView,
    site_id: &str,
    entity_id: &str,
) -> Result<Option<EntityAccess>, AppError> {
    Ok(entity_accesses(conn, user, Some(site_id), entity_id)
        .await?
        .into_iter()
        .next()
        .map(|found| found.access))
}

async fn resolve_binding(
    conn: &mut SqliteConnection,
    user: &UserView,
    binding: &str,
    scope: &DashboardScope,
) -> Result<Option<(String, EntityAccess)>, AppError> {
    let Some((site_prefix, entity_id)) = parse_binding(binding) else {
        return Ok(None);
    };
    // An explicit `site_id:` prefix always targets that site, regardless of
    // whether the dashboard itself is legacy-scoped.
    if let Some(site_prefix) = site_prefix {
        let found = entity_accesses(conn, user, Some(site_prefix), entity_id).await?;
        // An explicit site must match exactly one entity row in that site.
        return Ok(found
            .into_iter()
            .next()
            .map(|item| (item.site_id, item.access)));
    }
    match scope {
        DashboardScope::LegacySite(legacy_site) => {
            // Migrated dashboards pinned to their old site: resolve only there
            // so entity disappearance or changed permissions never retarget a
            // duplicate entity id on another site.
            let found = entity_accesses(conn, user, Some(legacy_site), entity_id).await?;
            Ok(found
                .into_iter()
                .next()
                .map(|item| (item.site_id, item.access)))
        }
        DashboardScope::LegacySiteRemoved => {
            // The original site was deleted; fail closed instead of treating
            // the legacy unqualified binding as global.
            Ok(None)
        }
        DashboardScope::Global => {
            // An unqualified entity id must be unambiguous among the caller's
            // visible entities; duplicate ids on multiple sites are omitted
            // instead of guessing.
            let found = entity_accesses(conn, user, None, entity_id).await?;
            if found.len() == 1 {
                let item = found.into_iter().next().expect("len checked");
                Ok(Some((item.site_id, item.access)))
            } else {
                Ok(None)
            }
        }
    }
}

/// `(site_id, entity_id)` behind a binding if `user` may currently see it.
pub(crate) async fn visible_binding(
    state: &AppState,
    user: &UserView,
    binding: &str,
    scope: &DashboardScope,
) -> Result<Option<(String, String)>, AppError> {
    let mut conn = state.pool.acquire().await?;
    let resolved = resolve_binding(&mut conn, user, binding, scope).await?;
    Ok(resolved.and_then(|(site_id, access)| {
        if access.domain == "camera" && !access.camera_permitted {
            return None;
        }
        parse_binding(binding).map(|(_, entity)| (site_id, entity.to_string()))
    }))
}

pub(crate) async fn load_connection(
    state: &AppState,
    site_id: &str,
) -> Result<Option<(String, Zeroizing<String>)>, AppError> {
    let row = sqlx::query("SELECT url, token_env, token_ciphertext FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_optional(&state.pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let url: String = row.try_get("url")?;
    let token_env: String = row.try_get("token_env")?;
    let token_ciphertext: Option<String> = row.try_get("token_ciphertext")?;
    match crate::secrets::resolve_site_token(
        &state.config,
        site_id,
        Some(&token_env),
        token_ciphertext.as_deref(),
    ) {
        Ok(token) => Ok(Some((url, token))),
        Err(_) => Ok(None),
    }
}

/// Keep only the entity states the caller needs, dropping the rest of the
/// site's `/api/states` array as soon as the batch completes.
fn states_for_entities(
    states: Option<Vec<Value>>,
    needed: &HashSet<String>,
) -> HashMap<String, Value> {
    states
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let id = item.get("entity_id")?.as_str()?.to_string();
            needed.contains(&id).then_some((id, item))
        })
        .collect()
}

fn entry_json(site_id: &str, access: &EntityAccess, live: Option<&Value>) -> Value {
    // An unselected admin (or anyone not permitted for a camera) may see the
    // camera name for management in the live config but no state, attributes,
    // timestamps or live fetch result.
    if access.domain == "camera" && !access.camera_permitted {
        return json!({
            "site_id": site_id,
            "state": Value::Null,
            "attributes": Value::Object(Map::new()),
            "friendly_name": access.friendly_name,
            "last_updated": Value::Null,
            "can_control": false,
            "live": false,
        });
    }
    let (state, attributes, live_ok) = match live {
        Some(raw) => {
            let (state, attrs) = sanitized_state(raw);
            // Camera attributes are an explicit empty allowlist for now: only
            // the camera name (top-level friendly_name) and non-secret state
            // are exposed. This avoids HA camera `access_token`/`entity_picture`
            // values that would grant direct picture access.
            let attrs = if access.domain == "camera" {
                Value::Object(Map::new())
            } else {
                attrs
            };
            (state, attrs, true)
        }
        None => (
            access
                .cached_state
                .as_ref()
                .map(|s| Value::String(s.chars().take(1024).collect()))
                .unwrap_or(Value::Null),
            Value::Object(Map::new()),
            false,
        ),
    };
    json!({
        "site_id": site_id,
        "state": state,
        "attributes": attributes,
        "friendly_name": access.friendly_name,
        "last_updated": access.last_updated,
        "can_control": access.domain != "camera"
            && access.level == AccessLevel::Control
            && access.has_present_device,
        "live": live_ok,
    })
}

/// Build the embedded live config for one dashboard HTML response. Only
/// entities visible to the caller are fetched/included, and visibility is
/// revalidated against the live session/account after all outbound fetches.
/// The input is sanitized first so bindings are discovered only from markup
/// the browser will render, never from stripped comments, scripts or dangerous
/// elements.
pub async fn live_config<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    site_id: &str,
    actor: &A,
    html: &str,
) -> Result<Value, AppError> {
    let sanitized = crate::routes::dashboards::sanitize_dashboard_html(html);
    live_config_sanitized(state, site_id, actor, &sanitized).await
}

/// Same as [`live_config`], for callers that already sanitized the fragment.
pub(crate) async fn live_config_sanitized<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    site_id: &str,
    actor: &A,
    html: &str,
) -> Result<Value, AppError> {
    let ids = extract_live_ids(html);
    if ids.is_empty() {
        return Ok(json!({ "entities": {} }));
    }
    // Admission bound: fail fast with 429 when too many snapshot requests are
    // already in flight, before touching the database or Home Assistant. The
    // permit is released on return or if the request future is cancelled.
    let _admission = state.try_live_request_slot()?;
    let initial_user = actor.user();
    let mut conn = state.pool.acquire().await?;
    let mut allowed = Vec::new();
    for id in ids {
        if let Some(access) = entity_access(&mut conn, initial_user, site_id, &id).await? {
            allowed.push((id, access));
        }
    }
    drop(conn);
    let needed_ids: HashSet<String> = allowed
        .iter()
        .filter(|(_, access)| access.live_data_allowed())
        .map(|(id, _)| id.clone())
        .collect();
    let live_states = if !needed_ids.is_empty() {
        if let Some((url, token)) = load_connection(state, site_id).await? {
            // One batched GET /api/states per site and refresh, only when at
            // least one allowed binding needs live data. Waiting for a global
            // slot bounds concurrent dashboards' outbound HA requests. Keep
            // only the dashboard's allowed live entities in memory.
            let permit = state.acquire_live_fetch_slot().await;
            let states = connector::fetch_states(&state.http, &url, token.as_str())
                .await
                .ok();
            drop(permit);
            states_for_entities(states, &needed_ids)
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };
    // All outbound reads are complete. Revalidate the exact session/account
    // (or reload a non-session principal) and filter the whole response
    // against current permissions, selection, kind and roles.
    let fresh_user = revalidate_principal(state, actor).await?;
    let mut check_conn = state.pool.acquire().await?;
    let mut entities = Map::new();
    for (id, access) in &allowed {
        if let Some(fresh) = entity_access(&mut check_conn, &fresh_user, site_id, id).await? {
            let value = if access.live_data_allowed() {
                live_states.get(id)
            } else {
                None
            };
            entities.insert(id.clone(), entry_json(site_id, &fresh, value));
        }
    }
    Ok(json!({ "entities": entities }))
}

/// Build the embedded live config for a global dashboard. Bindings may target
/// `domain.object` (resolved only when unambiguous among the viewer's visible
/// sites, or pinned to the original site for migrated dashboards) or
/// `site_id:domain.object` (explicit site). Bindings and self-filling lists
/// share one `/api/states` fetch per involved site and refresh, and every
/// binding remains permission-filtered per viewer.
pub async fn live_config_global<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    actor: &A,
    html: &str,
    scope: &DashboardScope,
) -> Result<Value, AppError> {
    let sanitized = crate::routes::dashboards::sanitize_dashboard_html(html);
    live_config_global_sanitized(state, actor, &sanitized, scope).await
}

/// Same as [`live_config_global`], for callers that already sanitized the
/// fragment.
pub(crate) async fn live_config_global_sanitized<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    actor: &A,
    html: &str,
    scope: &DashboardScope,
) -> Result<Value, AppError> {
    let bindings = extract_live_ids(html);
    let lists = attribute_values(html, "data-castellan-list");
    if bindings.is_empty() && lists.is_empty() {
        return Ok(json!({ "entities": {} }));
    }
    let _admission = state.try_live_request_slot()?;
    let initial_user = actor.user();
    let mut conn = state.pool.acquire().await?;
    let mut allowed = Vec::new();
    for binding in bindings {
        if let Some((site_id, access)) =
            resolve_binding(&mut conn, initial_user, &binding, scope).await?
        {
            let entity_id = parse_binding(&binding)
                .map(|(_, entity)| entity.to_string())
                .unwrap_or_default();
            allowed.push((binding, site_id, entity_id, access));
        }
    }
    drop(conn);

    let mut binding_needs: HashMap<String, HashSet<String>> = HashMap::new();
    for (_, site_id, entity_id, access) in &allowed {
        if access.live_data_allowed() {
            binding_needs
                .entry(site_id.clone())
                .or_default()
                .insert(entity_id.clone());
        }
    }
    let fresh_sites: HashSet<String> = binding_needs.keys().cloned().collect();
    // Complete outbound list reads first (DB planning + one states fetch per
    // involved site). Sites with permitted live bindings bypass the list cache
    // and are not cached, so binding lookups always share a fresh result
    // (including a failure for this refresh only).
    let list_prefetch =
        crate::lists::prefetch_dashboard_lists(state, initial_user, &lists, scope, &fresh_sites)
            .await?;
    binding_needs.retain(|site_id, _| list_prefetch.prefetched_site(site_id).is_none());
    let mut connections: HashMap<String, Option<(String, Zeroizing<String>)>> = HashMap::new();
    for site_id in binding_needs.keys() {
        let connection = load_connection(state, site_id).await?;
        connections.insert(site_id.clone(), connection);
    }
    let fetches = binding_needs.into_iter().map(|(site_id, needed)| {
        let state = state.clone();
        let connection = connections
            .get(&site_id)
            .and_then(|entry| entry.as_ref())
            .map(|(url, token)| (url.clone(), token.clone()));
        async move {
            let Some((url, token)) = connection else {
                return (site_id, HashMap::new());
            };
            // One batched GET /api/states per involved site and refresh. Only
            // retain the bound live entities, dropping unrelated states now.
            let permit = state.acquire_live_fetch_slot().await;
            let states = connector::fetch_states(&state.http, &url, token.as_str())
                .await
                .ok();
            drop(permit);
            (site_id, states_for_entities(states, &needed))
        }
    });
    let binding_states: HashMap<String, HashMap<String, Value>> =
        join_all(fetches).await.into_iter().collect();

    // All outbound reads are complete. Revalidate the exact session/account
    // and filter both bindings and lists against current permissions.
    let fresh_user = revalidate_principal(state, actor).await?;
    let mut check_conn = state.pool.acquire().await?;
    let mut entities = Map::new();
    for (binding, site_id, entity_id, access) in &allowed {
        if let Some((fresh_site, fresh_access)) =
            resolve_binding(&mut check_conn, &fresh_user, binding, scope).await?
        {
            if fresh_site == *site_id {
                let value = if access.live_data_allowed() {
                    match list_prefetch.prefetched_site(site_id) {
                        Some(prefetched) => {
                            prefetched.as_ref().and_then(|states| states.get(entity_id))
                        }
                        None => binding_states
                            .get(site_id)
                            .and_then(|states| states.get(entity_id)),
                    }
                } else {
                    None
                };
                entities.insert(binding.clone(), entry_json(site_id, &fresh_access, value));
            }
        }
    }
    drop(check_conn);
    let lists =
        crate::lists::finalize_dashboard_lists(state, &list_prefetch, &fresh_user, &lists, scope)
            .await?;
    Ok(json!({ "entities": entities, "lists": lists }))
}

fn json_for_script(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Widget, warning and freshness defaults; author styles override them.
const DASHBOARD_WIDGET_CSS: &str = include_str!("../web/dashboard-widgets.css");

/// Defaults for dashboards without own styling; colors match the app theme.
const UNSTYLED_DASHBOARD_CSS: &str = " :root { color-scheme: light dark; background: #ffffff; color: #1c1c1b; } body { box-sizing: border-box; padding: 16px; font-family: system-ui, sans-serif; } @media (prefers-color-scheme: dark) { :root { background: #131313; color: #e8e8e6; } }";

/// Wrap an already-sanitized dashboard fragment in a fresh trusted document
/// envelope that this module fully controls. The user fragment is never
/// searched for insertion points (no `rfind("</body")`): HTML structure comes
/// from our own envelope, and the sanitizer's spec-compliant serializer
/// escapes any literal markup in user text. The live config JSON literal also
/// escapes `<`/`>`/`&` so HA data cannot terminate the script element.
pub fn inject_runtime(fragment: &str, config: &Value, nonce: &str) -> String {
    // Dashboards that bring no styling get readable, theme-following defaults.
    // Styled ones keep full control and stay edge-to-edge. The fragment comes
    // from the sanitizer, which serializes tags and attributes canonically.
    let default_style = if fragment.contains("<style") || fragment.contains(" style=\"") {
        ""
    } else {
        UNSTYLED_DASHBOARD_CSS
    };
    let widget_style = if fragment.contains("data-castellan-") {
        DASHBOARD_WIDGET_CSS
    } else {
        ""
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<style>html, body {{ margin: 0; padding: 0; }} html {{ min-height: 100%; }} body {{ min-height: 100vh; }}{default_style}{widget_style}</style>\n</head>\n<body>\n{fragment}\n<script nonce=\"{nonce}\">window.__CASTELLAN_LIVE__ = {};</script>\n<script nonce=\"{nonce}\">\n{DASHBOARD_RUNTIME_JS}\n</script>\n</body>\n</html>\n",
        json_for_script(config)
    )
}

/// The authenticated principal performing a dashboard action. Dashboard routes
/// should pass `&CurrentUser` so the exact session token and security version
/// can be revalidated immediately before the outbound Home Assistant call. The
/// `UserView` implementation exists for compatibility with older call sites; it
/// re-reads the live account and bucket roles and requires an unexpired session
/// for the user, but cannot bind revocation to one specific session token.
pub trait ActionPrincipal {
    fn user(&self) -> &UserView;
    fn session_binding(&self) -> Option<(&str, i64)>;
}

impl ActionPrincipal for UserView {
    fn user(&self) -> &UserView {
        self
    }

    fn session_binding(&self) -> Option<(&str, i64)> {
        None
    }
}

impl ActionPrincipal for auth::CurrentUser {
    fn user(&self) -> &UserView {
        &self.user
    }

    fn session_binding(&self) -> Option<(&str, i64)> {
        Some((&self.token_hash, self.security_version))
    }
}

/// Revalidate an in-flight read's principal after all outbound Home Assistant
/// reads complete. A session-bound caller must still have that exact session,
/// active account and unchanged security version; a non-session principal is
/// reloaded from the database and must still be active.
pub(crate) async fn revalidate_principal<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    actor: &A,
) -> Result<UserView, AppError> {
    let actor_user = actor.user();
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    let outcome: Result<UserView, AppError> = if let Some((token_hash, expected_version)) =
        actor.session_binding()
    {
        auth::revalidate_session_in_tx(&mut tx, token_hash, &actor_user.id, expected_version, false)
            .await
    } else {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM users WHERE id = ?",
            crate::models::USER_COLUMNS
        )))
        .bind(&actor_user.id)
        .fetch_optional(&mut *tx)
        .await?;
        match row {
            Some(row) => {
                let user = UserView::from_row(&row)?;
                if user.is_active {
                    Ok(user)
                } else {
                    Err(AppError::Unauthorized(
                        "authentication required".to_string(),
                    ))
                }
            }
            None => Err(AppError::Unauthorized(
                "authentication required".to_string(),
            )),
        }
    };
    match outcome {
        Ok(user) => {
            tx.rollback().await?;
            Ok(user)
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

/// Re-read live authorization in a fresh `BEGIN IMMEDIATE` transaction. With a
/// `CurrentUser` this validates the exact session row, active account and
/// security version (catching logout, password reset, deactivation and admin
/// role changes) and then re-evaluates bucket role/device presence. Without a
/// session binding it still refuses inactive/deleted accounts, users with no
/// unexpired session, and any bucket-role or admin-role change. The transaction
/// is released before the external write: revocations that commit after this
/// check but before the HTTP request completes cannot be undone retroactively,
/// so no stronger atomicity is claimed.
async fn authorize_action(
    state: &AppState,
    actor: &(impl ActionPrincipal + ?Sized),
    site_id: &str,
    entity_id: &str,
) -> Result<EntityAccess, AppError> {
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    let live_user = if let Some((token_hash, expected_version)) = actor.session_binding() {
        match auth::revalidate_session_in_tx(
            &mut tx,
            token_hash,
            &actor.user().id,
            expected_version,
            false,
        )
        .await
        {
            Ok(user) => user,
            Err(err) => {
                tx.rollback().await?;
                return Err(err);
            }
        }
    } else {
        let row = match sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM users WHERE id = ?",
            crate::models::USER_COLUMNS
        )))
        .bind(&actor.user().id)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(row) => row,
            Err(err) => {
                tx.rollback().await?;
                return Err(err.into());
            }
        };
        let Some(row) = row else {
            tx.rollback().await?;
            return Err(AppError::Unauthorized(
                "authentication required".to_string(),
            ));
        };
        let live_user = match UserView::from_row(&row) {
            Ok(user) => user,
            Err(err) => {
                tx.rollback().await?;
                return Err(err.into());
            }
        };
        if !live_user.is_active {
            tx.rollback().await?;
            return Err(AppError::Unauthorized(
                "authentication required".to_string(),
            ));
        }
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let active_sessions: i64 = match sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions WHERE user_id = ? AND expires_at > ?",
        )
        .bind(&live_user.id)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        {
            Ok(count) => count,
            Err(err) => {
                tx.rollback().await?;
                return Err(err.into());
            }
        };
        if active_sessions == 0 {
            tx.rollback().await?;
            return Err(AppError::Unauthorized(
                "authentication required".to_string(),
            ));
        }
        live_user
    };
    let access = match entity_access(&mut tx, &live_user, site_id, entity_id).await {
        Ok(access) => access,
        Err(err) => {
            tx.rollback().await?;
            return Err(err);
        }
    };
    tx.rollback().await?;
    let Some(access) = access else {
        return Err(AppError::Forbidden(
            "entity not visible or not controllable".to_string(),
        ));
    };
    Ok(access)
}

/// Execute an allowlisted action for a dashboard. The requested entity must
/// actually be bound in the dashboard HTML the viewer sees (explicit
/// `site_id:domain.object` or an unqualified binding). Migrated dashboards
/// resolve unqualified bindings only against their original site and fail
/// closed if that site was deleted; new global dashboards keep global
/// resolution. Exact live authorization and read-back are still enforced by
/// [`perform_action`].
#[allow(clippy::too_many_arguments)]
pub async fn perform_dashboard_action<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    dashboard_html: &str,
    scope: &DashboardScope,
    site_id: Option<&str>,
    actor: &A,
    entity_id: &str,
    action: &str,
    value: Option<f64>,
) -> Result<Value, AppError> {
    if !valid_entity_id(entity_id) {
        return Err(AppError::Unprocessable("invalid entity_id".to_string()));
    }
    let parsed_domain = entity_id
        .split_once('.')
        .map(|(domain, _)| domain)
        .unwrap_or("");
    if allowed_service(parsed_domain, action).is_none() {
        return Err(AppError::Unprocessable(
            "action not allowed for this entity".to_string(),
        ));
    }
    let requested_site = match site_id {
        Some(site) => {
            if !valid_site_prefix(site) {
                return Err(AppError::Unprocessable("invalid site_id".to_string()));
            }
            Some(site)
        }
        None => None,
    };

    let sanitized = crate::routes::dashboards::sanitize_dashboard_html(dashboard_html);
    let bindings = extract_entity_ids(&sanitized);
    let bare_bound = bindings.iter().any(|binding| binding == entity_id);
    let bound_sites: HashSet<&str> = bindings
        .iter()
        .filter_map(|binding| match parse_binding(binding) {
            Some((Some(site), entity)) if entity == entity_id => Some(site),
            _ => None,
        })
        .collect();

    let resolved_site = if let Some(site) = requested_site {
        let bound = bound_sites.contains(site)
            || (bare_bound
                && matches!(
                    scope,
                    DashboardScope::LegacySite(legacy) if legacy.as_str() == site
                ));
        if !bound {
            return Err(AppError::Unprocessable(
                "entity_id is not bound in this dashboard for that site".to_string(),
            ));
        }
        site.to_string()
    } else if bare_bound {
        match scope {
            DashboardScope::LegacySite(legacy) => legacy.clone(),
            DashboardScope::LegacySiteRemoved => {
                return Err(AppError::Forbidden(
                    "entity not visible or not controllable".to_string(),
                ));
            }
            DashboardScope::Global => {
                let mut conn = state.pool.acquire().await?;
                let found = entity_accesses(&mut conn, actor.user(), None, entity_id).await?;
                match found.len() {
                    0 => {
                        return Err(AppError::Forbidden(
                            "entity not visible or not controllable".to_string(),
                        ));
                    }
                    1 => found
                        .into_iter()
                        .next()
                        .expect("len checked")
                        .site_id
                        .to_string(),
                    _ => {
                        return Err(AppError::Unprocessable(
                            "entity_id exists on multiple sites; qualify the HTML binding as site_id:entity_id".to_string(),
                        ));
                    }
                }
            }
        }
    } else if bound_sites.is_empty() {
        return Err(AppError::Unprocessable(
            "entity_id is not bound in this dashboard".to_string(),
        ));
    } else {
        let mut conn = state.pool.acquire().await?;
        let mut visible_sites = Vec::new();
        for site in &bound_sites {
            if !entity_accesses(&mut conn, actor.user(), Some(*site), entity_id)
                .await?
                .is_empty()
            {
                visible_sites.push(site.to_string());
            }
        }
        match visible_sites.len() {
            0 => {
                return Err(AppError::Forbidden(
                    "entity not visible or not controllable".to_string(),
                ));
            }
            1 => visible_sites.into_iter().next().expect("len checked"),
            _ => {
                return Err(AppError::Unprocessable(
                    "entity_id is bound on multiple sites in the dashboard HTML; specify site_id"
                        .to_string(),
                ));
            }
        }
    };
    let mut result =
        perform_value_action(state, &resolved_site, actor, entity_id, action, value).await?;
    if let Some(object) = result.as_object_mut() {
        object.insert("site_id".to_string(), json!(resolved_site));
    }
    Ok(result)
}

/// Extra service fields for slider actions; other actions take no value.
fn service_data(
    action: &str,
    value: Option<f64>,
) -> Result<Option<(&'static str, Value)>, AppError> {
    let invalid = |message: &str| Err(AppError::Unprocessable(message.to_string()));
    match (action, value) {
        ("set_brightness", Some(v)) if v.fract() == 0.0 && (1.0..=100.0).contains(&v) => {
            Ok(Some(("brightness_pct", json!(v as u8))))
        }
        ("set_brightness", _) => invalid("brightness must be a whole number from 1 to 100"),
        ("set_temperature", Some(v)) if v.is_finite() && (v * 2.0).fract() == 0.0 => {
            Ok(Some(("temperature", json!(v))))
        }
        ("set_temperature", _) => invalid("temperature must be a multiple of 0.5"),
        (_, None) => Ok(None),
        _ => invalid("this action takes no value"),
    }
}

/// Fixed comfort limits (5 to 30 °C, 41 to 86 °F), narrowed by the device's
/// own range. Unknown units or thermostats without a single target fail closed.
async fn check_temperature(
    state: &AppState,
    url: &str,
    token: &str,
    entity_id: &str,
    requested: f64,
) -> Result<(), AppError> {
    let unavailable = |_| AppError::Internal("could not read thermostat limits".to_string());
    let unit = connector::fetch_temperature_unit(&state.http, url, token)
        .await
        .map_err(unavailable)?;
    let (mut low, mut high) = match unit.as_str() {
        "°C" => (5.0, 30.0),
        "°F" => (41.0, 86.0),
        _ => {
            return Err(AppError::Unprocessable(
                "unsupported temperature unit".to_string(),
            ))
        }
    };
    let current = connector::fetch_state(&state.http, url, token, entity_id)
        .await
        .map_err(unavailable)?;
    let number = |key: &str| {
        current
            .pointer(&format!("/attributes/{key}"))
            .and_then(Value::as_f64)
    };
    if number("temperature").is_none() {
        return Err(AppError::Unprocessable(
            "this thermostat has no single target temperature".to_string(),
        ));
    }
    low = f64::max(low, number("min_temp").unwrap_or(low));
    high = f64::min(high, number("max_temp").unwrap_or(high));
    if requested < low || requested > high {
        return Err(AppError::Unprocessable(format!(
            "temperature must be between {low} and {high}"
        )));
    }
    Ok(())
}

/// [`perform_value_action`] for the on/off actions, which carry no value.
pub async fn perform_action<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    site_id: &str,
    actor: &A,
    entity_id: &str,
    action: &str,
) -> Result<Value, AppError> {
    perform_value_action(state, site_id, actor, entity_id, action, None).await
}

/// Execute one allowlisted action after fresh authorization at the outbound
/// boundary, then read the entity state back from Home Assistant.
///
/// `verified` is deliberately always `false`: a successful service call plus a
/// subsequent state GET only proves what Home Assistant reported at read-back
/// time. It cannot prove the call caused a transition (the state may still be
/// the pre-action value, or another actor may have changed it). `read_back`
/// records only that the observed state/attributes came from a successful GET.
pub async fn perform_value_action<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    site_id: &str,
    actor: &A,
    entity_id: &str,
    action: &str,
    value: Option<f64>,
) -> Result<Value, AppError> {
    if !valid_entity_id(entity_id) {
        return Err(AppError::Unprocessable("invalid entity_id".to_string()));
    }
    let parsed_domain = entity_id
        .split_once('.')
        .map(|(domain, _)| domain)
        .unwrap_or("");
    let Some(service) = allowed_service(parsed_domain, action) else {
        return Err(AppError::Unprocessable(
            "action not allowed for this entity".to_string(),
        ));
    };
    let data = service_data(action, value)?;
    // Load connection details first so the authorization re-read below is the
    // last database step before the external write. Any failure is still
    // gated by authorization before being returned, so its availability does
    // not leak site configuration to unauthorized callers.
    let connection = load_connection(state, site_id).await?;
    let access = authorize_action(state, actor, site_id, entity_id).await?;
    if access.level != AccessLevel::Control || !access.has_present_device {
        return Err(AppError::Forbidden(
            "interacter role on this device's bucket is required to control it".to_string(),
        ));
    }
    if access.domain != parsed_domain {
        return Err(AppError::Unprocessable("invalid entity_id".to_string()));
    }
    let Some((url, token)) = connection else {
        return Err(AppError::Internal(
            "Home Assistant connection for this site is not configured".to_string(),
        ));
    };
    let _action_slot = state.try_action_slot()?;
    if action == "set_temperature" {
        let requested = value.unwrap_or(f64::NAN);
        check_temperature(state, &url, token.as_str(), entity_id, requested).await?;
        // Those reads took time: authorize again right before the write.
        let access = authorize_action(state, actor, site_id, entity_id).await?;
        if access.level != AccessLevel::Control || !access.has_present_device {
            return Err(AppError::Forbidden(
                "interacter role on this device's bucket is required to control it".to_string(),
            ));
        }
    }
    connector::call_service(
        &state.http,
        &url,
        token.as_str(),
        parsed_domain,
        service,
        entity_id,
        data,
    )
    .await
    .map_err(|_| AppError::Internal("Home Assistant service call failed".to_string()))?;
    let read_back = connector::fetch_state(&state.http, &url, token.as_str(), entity_id)
        .await
        .map_err(|_| {
            AppError::Internal(
                "action was sent but state read-back from Home Assistant failed".to_string(),
            )
        })?;
    // The call and the read-back took time: the caller may have lost access
    // meanwhile, so authorize again before returning anything about the device.
    let access = authorize_action(state, actor, site_id, entity_id).await?;
    if access.level != AccessLevel::Control || !access.has_present_device {
        return Err(AppError::Forbidden(
            "action was sent, but access to this device has since been removed".to_string(),
        ));
    }
    let (observed_state, attributes) = sanitized_state(&read_back);
    Ok(json!({
        "entity_id": entity_id,
        "action": action,
        "state": observed_state,
        "attributes": attributes,
        "verified": false,
        "read_back": true,
        "can_control": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_unique_valid_bindings_and_limits() {
        let html = r#"<span data-castellan-entity="sensor.temp"></span>
            <button data-castellan-entity='switch.kitchen' data-castellan-action="toggle">K</button>
            <span data-castellan-entity="sensor.temp"></span>
            <span data-castellan-entity="not valid"></span>
            <span title="data-castellan-entity=&quot;light.evil&quot;"></span>"#;
        assert_eq!(
            extract_entity_ids(html),
            vec!["sensor.temp".to_string(), "switch.kitchen".to_string()]
        );
        let many = "<i data-castellan-entity=\"sensor.s\"></i>".repeat(200);
        assert_eq!(extract_entity_ids(&many), vec!["sensor.s".to_string()]);
        assert!(extract_entity_ids("").is_empty());
    }

    #[test]
    fn batch_states_keep_only_needed_entities() {
        let states = Some(vec![
            json!({ "entity_id": "sensor.needed", "state": "on" }),
            json!({ "entity_id": "camera.unrelated", "state": "idle",
                "attributes": { "access_token": "secret" } }),
            json!({ "entity_id": "sensor.other", "state": "1" }),
        ]);
        let needed: HashSet<String> = ["sensor.needed".to_string()].into_iter().collect();
        let kept = states_for_entities(states, &needed);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept["sensor.needed"]["state"], "on");
        assert!(!kept.contains_key("camera.unrelated"));
        assert!(!kept.contains_key("sensor.other"));
        let serialized = serde_json::to_string(&kept).unwrap();
        assert!(!serialized.contains("camera.unrelated"));
        assert!(!serialized.contains("secret"));
        assert!(states_for_entities(None, &needed).is_empty());
    }

    #[test]
    fn keeps_256_bindings_and_truncates_257() {
        let bindings: Vec<String> = (0..MAX_LIVE_BINDINGS + 1)
            .map(|n| format!("sensor.s{n}"))
            .collect();
        let html: String = bindings
            .iter()
            .map(|id| format!("<span data-castellan-entity=\"{id}\"></span>"))
            .collect();
        assert_eq!(extract_entity_ids(&html), bindings[..MAX_LIVE_BINDINGS]);
        assert_eq!(extract_live_ids(&html), bindings[..MAX_LIVE_BINDINGS]);

        let conditions: String = bindings
            .iter()
            .map(|id| format!("<span data-castellan-show-when=\"{id} = on\"></span>"))
            .collect();
        assert_eq!(extract_live_ids(&conditions), bindings[..MAX_LIVE_BINDINGS]);
    }

    #[test]
    fn action_allowlist_is_domain_scoped() {
        assert_eq!(allowed_service("light", "turn_on"), Some("turn_on"));
        assert_eq!(allowed_service("input_boolean", "toggle"), Some("toggle"));
        assert_eq!(allowed_service("lock", "toggle"), None);
        assert_eq!(allowed_service("switch", "lock"), None);
        assert_eq!(allowed_service("switch", "open_cover"), None);
    }

    #[test]
    fn runtime_injection_escapes_data_and_keeps_nonce() {
        let config = json!({"entities": {"sensor.temp": {"state": "</script><img src=x>", "attributes": {}}}});
        let out = inject_runtime(
            "<p data-castellan-entity=\"sensor.temp\"></p>",
            &config,
            "abc123",
        );
        assert!(out.contains("nonce=\"abc123\""));
        assert!(out.contains("\\u003c/script\\u003e"));
        assert!(!out.contains("</script><img"));
        assert_eq!(out.matches("<script nonce=\"abc123\">").count(), 2);
        assert_eq!(out.matches("</script>").count(), 2);
        // Envelope structure is ours; the fragment cannot close the body early.
        assert!(out.find("window.__CASTELLAN_LIVE__").unwrap() < out.rfind("</body>").unwrap());
        assert!(out.starts_with("<!doctype html>"));
        // Browser-default body margins must not show as a white gutter around
        // full-bleed dashboards inside the sandboxed frame.
        assert!(out.contains("html, body { margin: 0; padding: 0; }"));
    }

    #[test]
    fn only_unstyled_dashboards_get_default_styling() {
        let config = json!({"entities": {}});
        let plain = inject_runtime("<h1>Hi</h1>", &config, "n");
        assert!(plain.contains(UNSTYLED_DASHBOARD_CSS));
        for styled in [
            "<style>h1{color:red}</style><h1>Hi</h1>",
            "<div style=\"color:red\">Hi</div>",
        ] {
            let out = inject_runtime(styled, &config, "n");
            assert!(!out.contains(UNSTYLED_DASHBOARD_CSS), "{styled}");
        }
    }

    #[test]
    fn inject_runtime_never_splits_user_text_into_markup() {
        // A literal body close in escaped text is serialized back as text; it
        // must not be used as an insertion point or close our envelope.
        let out = inject_runtime(
            "&lt;/body&gt;&lt;script&gt;alert(1)&lt;/script&gt;",
            &json!({"entities": {}}),
            "abc123",
        );
        assert_eq!(out.matches("</body>").count(), 1);
        assert!(!out.contains("<script>alert"));
        assert!(out.contains("&lt;/body&gt;"));
    }
}
