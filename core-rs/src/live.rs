//! Live values and restricted actions for sandboxed HTML dashboards.
//!
//! Permission filtering happens in the server: only entities the current user
//! can see are included in the live snapshot, and actions require direct
//! interacter access to the entity's present device bucket (or an admin).
//! Tokens come from the encrypted site token store (or a legacy allowlisted
//! environment variable) and are never logged or exposed. Source-available,
//! All Rights Reserved (see LICENSE).

use std::collections::HashSet;

use futures_util::future::join_all;
use serde_json::{json, Map, Value};
use sqlx::{Row, SqliteConnection};
use zeroize::Zeroizing;

use crate::auth;
use crate::connector;
use crate::error::AppError;
use crate::models::UserView;
use crate::state::AppState;
use crate::visibility::AccessLevel;

pub const MAX_LIVE_BINDINGS: usize = 64;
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

/// Scan dashboard HTML for `data-castellan-entity` attributes. This is
/// deliberately conservative: only plain quoted values matching the HA entity
/// id grammar are bound, deduplicated and capped.
pub fn extract_entity_ids(html: &str) -> Vec<String> {
    const NEEDLE: &str = "data-castellan-entity";
    let bytes = html.as_bytes();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut pos = 0usize;
    while let Some(found) = html[pos..].find(NEEDLE) {
        let at = pos + found;
        pos = at + NEEDLE.len();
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
        let candidate = &rest[..end];
        if valid_entity_id(candidate) && seen.insert(candidate.to_string()) {
            ids.push(candidate.to_string());
            if ids.len() >= MAX_LIVE_BINDINGS {
                break;
            }
        }
    }
    ids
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
                if key.len() > 128 {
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

async fn entity_access(
    conn: &mut SqliteConnection,
    user: &UserView,
    site_id: &str,
    entity_id: &str,
) -> Result<Option<EntityAccess>, AppError> {
    let row = sqlx::query(
        "SELECT e.entity_id AS entity_id, e.domain AS domain, e.friendly_name AS friendly_name, \
                e.state AS cached_state, e.last_updated AS last_updated, \
                d.device_id AS present_device_id, d.absent AS absent, \
                bur.role AS role \
         FROM entities e \
         LEFT JOIN devices d ON d.site_id = e.site_id AND d.device_id = e.device_id \
         LEFT JOIN bucket_user_roles bur ON bur.bucket_id = d.bucket_id AND bur.user_id = ? \
         WHERE e.site_id = ? AND e.entity_id = ?",
    )
    .bind(&user.id)
    .bind(site_id)
    .bind(entity_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let absent: Option<i64> = row.try_get("absent")?;
    if absent == Some(1) {
        return Ok(None);
    }
    let present_device_id: Option<String> = row.try_get("present_device_id")?;
    let has_present_device = present_device_id.is_some() && absent == Some(0);
    let role: Option<String> = row.try_get("role")?;
    let level = if user.is_admin {
        AccessLevel::Control
    } else if has_present_device {
        match role.as_deref() {
            Some("interacter") => AccessLevel::Control,
            Some("viewer") => AccessLevel::View,
            _ => AccessLevel::Hidden,
        }
    } else {
        AccessLevel::Hidden
    };
    if level == AccessLevel::Hidden {
        return Ok(None);
    }
    Ok(Some(EntityAccess {
        level,
        domain: row.try_get("domain")?,
        cached_state: row.try_get("cached_state")?,
        friendly_name: row.try_get("friendly_name")?,
        last_updated: row.try_get("last_updated")?,
        has_present_device,
    }))
}

async fn load_connection(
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

fn entry_json(access: &EntityAccess, live: Option<&Value>) -> Value {
    let (state, attributes, live_ok) = match live {
        Some(raw) => {
            let (state, attrs) = sanitized_state(raw);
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
        "state": state,
        "attributes": attributes,
        "friendly_name": access.friendly_name,
        "last_updated": access.last_updated,
        "can_control": access.level == AccessLevel::Control && access.has_present_device,
        "live": live_ok,
    })
}

/// Build the embedded live config for one dashboard HTML response. Only
/// entities visible to `user` are fetched/included. The input is sanitized
/// first so bindings are discovered only from markup the browser will render,
/// never from stripped comments, scripts or dangerous elements.
pub async fn live_config(
    state: &AppState,
    site_id: &str,
    user: &UserView,
    html: &str,
) -> Result<Value, AppError> {
    let sanitized = crate::routes::dashboards::sanitize_dashboard_html(html);
    live_config_sanitized(state, site_id, user, &sanitized).await
}

/// Same as [`live_config`], for callers that already sanitized the fragment.
pub(crate) async fn live_config_sanitized(
    state: &AppState,
    site_id: &str,
    user: &UserView,
    html: &str,
) -> Result<Value, AppError> {
    let ids = extract_entity_ids(html);
    if ids.is_empty() {
        return Ok(json!({ "entities": {} }));
    }
    // Admission bound: fail fast with 429 when too many snapshot requests are
    // already in flight, before touching the database or Home Assistant. The
    // permit is released on return or if the request future is cancelled.
    let _admission = state.try_live_request_slot()?;
    let mut conn = state.pool.acquire().await?;
    let mut allowed = Vec::new();
    for id in ids {
        if let Some(access) = entity_access(&mut conn, user, site_id, &id).await? {
            allowed.push((id, access));
        }
    }
    drop(conn);
    let connection = load_connection(state, site_id).await?;
    let mut entities = Map::new();
    if let Some((url, token)) = connection {
        // Fetch only entities that passed the per-user visibility query above.
        // Each fetch waits for a global slot so concurrent dashboards (each up
        // to MAX_LIVE_BINDINGS entities) cannot amplify into unbounded outbound
        // Home Assistant requests. Cancelling the request drops any held
        // permits and its pending slot acquisitions.
        let fetches = allowed.iter().map(|(id, _)| {
            let state = state.clone();
            let url = url.clone();
            let token = token.clone();
            let id = id.clone();
            async move {
                let permit = state.acquire_live_fetch_slot().await;
                let value = connector::fetch_state(&state.http, &url, token.as_str(), &id)
                    .await
                    .ok();
                drop(permit);
                value
            }
        });
        let results = join_all(fetches).await;
        for ((id, access), value) in allowed.iter().zip(results) {
            entities.insert(id.clone(), entry_json(access, value.as_ref()));
        }
    } else {
        for (id, access) in &allowed {
            entities.insert(id.clone(), entry_json(access, None));
        }
    }
    Ok(json!({ "entities": entities }))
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

/// Wrap an already-sanitized dashboard fragment in a fresh trusted document
/// envelope that this module fully controls. The user fragment is never
/// searched for insertion points (no `rfind("</body")`): HTML structure comes
/// from our own envelope, and the sanitizer's spec-compliant serializer
/// escapes any literal markup in user text. The live config JSON literal also
/// escapes `<`/`>`/`&` so HA data cannot terminate the script element.
pub fn inject_runtime(fragment: &str, config: &Value, nonce: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n</head>\n<body>\n{fragment}\n<script nonce=\"{nonce}\">window.__CASTELLAN_LIVE__ = {};</script>\n<script nonce=\"{nonce}\">\n{DASHBOARD_RUNTIME_JS}\n</script>\n</body>\n</html>\n",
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

/// Execute one allowlisted action after fresh authorization at the outbound
/// boundary, then read the entity state back from Home Assistant.
///
/// `verified` is deliberately always `false`: a successful service call plus a
/// subsequent state GET only proves what Home Assistant reported at read-back
/// time. It cannot prove the call caused a transition (the state may still be
/// the pre-action value, or another actor may have changed it). `read_back`
/// records only that the observed state/attributes came from a successful GET.
pub async fn perform_action<A: ActionPrincipal + ?Sized>(
    state: &AppState,
    site_id: &str,
    actor: &A,
    entity_id: &str,
    action: &str,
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
            "action must be toggle, turn_on or turn_off for switch, light, fan or input_boolean entities"
                .to_string(),
        ));
    };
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
    connector::call_service(
        &state.http,
        &url,
        token.as_str(),
        parsed_domain,
        service,
        entity_id,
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
