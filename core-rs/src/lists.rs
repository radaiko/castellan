//! Self-filling dashboard lists such as "lights that are on". Membership is
//! computed per viewer from the entities they may see. Lists are read-only:
//! their rows never make an entity controllable or give it history.
//! Source-available, All Rights Reserved (see LICENSE).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sqlx::{QueryBuilder, Row, Sqlite};

use crate::connector;
use crate::dashboards::DashboardScope;
use crate::error::AppError;
use crate::models::UserView;
use crate::state::AppState;

const MAX_LISTS: usize = 8;
const MAX_ITEMS: usize = 50;
/// A site's full state list is large, so it is shared for this long.
const STATES_TTL: Duration = Duration::from_secs(10);

/// Longest a request waits for another request's fetch of the same site.
const SHARED_WAIT: Duration = Duration::from_secs(2);
/// Last result per site; `None` records a failed fetch.
type CachedStates = Option<(Instant, String, Option<Arc<HashMap<String, Value>>>)>;
pub type StatesCache = std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<CachedStates>>>>;

#[derive(Debug, Default, PartialEq)]
struct Spec<'a> {
    domain: &'a str,
    state: Option<&'a str>,
    device_class: Option<&'a str>,
    site: Option<&'a str>,
    above: Option<f64>,
    below: Option<f64>,
}

/// `domain=light state=on`. Unknown or malformed words reject the whole list,
/// so a typo can never widen it.
fn parse_spec(raw: &str) -> Option<Spec<'_>> {
    let mut spec = Spec::default();
    for word in raw.split_whitespace() {
        let (key, value) = word.split_once('=')?;
        if value.is_empty() || value.len() > 80 {
            return None;
        }
        match key {
            "domain" => spec.domain = value,
            "state" => spec.state = Some(value),
            "device_class" => spec.device_class = Some(value),
            "site" => spec.site = Some(value),
            "above" => spec.above = Some(value.parse().ok().filter(|v: &f64| v.is_finite())?),
            "below" => spec.below = Some(value.parse().ok().filter(|v: &f64| v.is_finite())?),
            _ => return None,
        }
    }
    (!spec.domain.is_empty()).then_some(spec)
}

fn matches(spec: &Spec<'_>, live: &Value) -> bool {
    let Some(state) = live.get("state").and_then(Value::as_str) else {
        return false;
    };
    if matches!(state, "unavailable" | "unknown") || spec.state.is_some_and(|s| s != state) {
        return false;
    }
    if spec.device_class.is_some_and(|class| {
        live.pointer("/attributes/device_class")
            .and_then(Value::as_str)
            != Some(class)
    }) {
        return false;
    }
    if spec.above.is_none() && spec.below.is_none() {
        return true;
    }
    state.parse::<f64>().is_ok_and(|value| {
        spec.above.is_none_or(|limit| value > limit) && spec.below.is_none_or(|limit| value < limit)
    })
}

async fn fetch_site_states(
    state: &AppState,
    url: &str,
    token: &str,
) -> Option<Arc<HashMap<String, Value>>> {
    let permit = state.acquire_live_fetch_slot().await;
    let raw = connector::fetch_states(&state.http, url, token).await;
    drop(permit);
    raw.ok().map(|items| {
        let states: HashMap<String, Value> = items
            .into_iter()
            .filter_map(|item| Some((item.get("entity_id")?.as_str()?.to_string(), item)))
            .collect();
        Arc::new(states)
    })
}

async fn site_states(state: &AppState, site_id: &str) -> Option<Arc<HashMap<String, Value>>> {
    let (url, token) = crate::live::load_connection(state, site_id).await.ok()??;
    let slot = state
        .states_cache
        .lock()
        .expect("states cache")
        .entry(site_id.to_string())
        .or_default()
        .clone();
    // A slow site must not line requests up while they hold admission slots.
    let mut cached = tokio::time::timeout(SHARED_WAIT, slot.lock()).await.ok()?;
    if let Some((at, cached_url, states)) = cached.as_ref() {
        if at.elapsed() < STATES_TTL && *cached_url == url {
            return states.clone();
        }
    }
    let states = fetch_site_states(state, &url, token.as_str()).await;
    *cached = Some((Instant::now(), url, states.clone()));
    states
}

/// Fetch a site's states without reading or writing the list cache. Used for
/// sites with permitted live bindings so every live refresh is fresh and a
/// failure is not retained for the next refresh.
async fn site_states_fresh(state: &AppState, site_id: &str) -> Option<Arc<HashMap<String, Value>>> {
    let (url, token) = crate::live::load_connection(state, site_id).await.ok()??;
    fetch_site_states(state, &url, token.as_str()).await
}

/// `(site_id, entity_id, name)` of every entity in `domain` the user may see.
async fn visible_entities(
    state: &AppState,
    user: &UserView,
    domain: &str,
) -> Result<Vec<(String, String, String)>, AppError> {
    // Same shared visibility rule as REST/MCP/live: camera entities follow the
    // camera rule for every account (including admins); other entities need a
    // present visible device for non-admins or admin bypass.
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT e.site_id AS site_id, e.entity_id AS entity_id, \
         COALESCE(e.friendly_name, e.entity_id) AS name \
         FROM entities e WHERE e.domain = ",
    );
    qb.push_bind(domain).push(
        " AND NOT EXISTS (SELECT 1 FROM devices d \
             WHERE d.site_id = e.site_id AND d.device_id = e.device_id AND d.absent = 1) AND ",
    );
    crate::visibility::push_entity_visible_strict_camera(&mut qb, user.is_admin, &user.id);
    let rows = qb.build().fetch_all(&state.pool).await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("site_id")?,
                row.try_get("entity_id")?,
                row.try_get("name")?,
            ))
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(AppError::from)
}

/// Fetched states for every site needed by the requested list specs. Building
/// this performs all outbound Home Assistant reads before permissions are
/// revalidated and results are finalized. Live bindings can reuse these
/// per-refresh results (including recorded failures) instead of fetching a
/// list-managed site again; sites with permitted live bindings bypass the list
/// cache so every live refresh is fresh.
pub(crate) struct ListPrefetch {
    sites: HashMap<String, Option<Arc<HashMap<String, Value>>>>,
}

impl ListPrefetch {
    /// `None` if the site was not needed by any list, otherwise the shared
    /// result: `Some(states)` or `None` when that site's fetch failed.
    pub(crate) fn prefetched_site(
        &self,
        site_id: &str,
    ) -> Option<&Option<Arc<HashMap<String, Value>>>> {
        self.sites.get(site_id)
    }
}

/// Complete all outbound HA state fetches needed by `specs` for the initial
/// viewer. `fresh_sites` are sites with permitted live bindings: they bypass
/// the list cache and their result is not cached. No response items are
/// produced here.
pub(crate) async fn prefetch_dashboard_lists(
    state: &AppState,
    user: &UserView,
    specs: &[String],
    scope: &DashboardScope,
    fresh_sites: &HashSet<String>,
) -> Result<ListPrefetch, AppError> {
    let mut sites: HashMap<String, Option<Arc<HashMap<String, Value>>>> = HashMap::new();
    for raw in specs.iter().take(MAX_LISTS) {
        let Some(spec) = parse_spec(raw) else {
            continue;
        };
        let pinned = match scope {
            DashboardScope::LegacySite(site) => Some(site.as_str()),
            DashboardScope::LegacySiteRemoved => continue,
            DashboardScope::Global => None,
        };
        let candidates = visible_entities(state, user, spec.domain).await?;
        for (site_id, _, _) in &candidates {
            if pinned.is_some_and(|site| site != site_id)
                || spec.site.is_some_and(|site| site != site_id)
            {
                continue;
            }
            if !sites.contains_key(site_id) {
                let states = if fresh_sites.contains(site_id) {
                    site_states_fresh(state, site_id).await
                } else {
                    site_states(state, site_id).await
                };
                sites.insert(site_id.clone(), states);
            }
        }
    }
    Ok(ListPrefetch { sites })
}

/// Filter the prefetched list states against the freshly revalidated viewer
/// and current database permissions. Performs no outbound Home Assistant reads.
pub(crate) async fn finalize_dashboard_lists(
    state: &AppState,
    prefetch: &ListPrefetch,
    user: &UserView,
    specs: &[String],
    scope: &DashboardScope,
) -> Result<Map<String, Value>, AppError> {
    let mut out = Map::new();
    for raw in specs.iter().take(MAX_LISTS) {
        let Some(spec) = parse_spec(raw) else {
            continue;
        };
        let pinned = match scope {
            DashboardScope::LegacySite(site) => Some(site.as_str()),
            DashboardScope::LegacySiteRemoved => continue,
            DashboardScope::Global => None,
        };
        let fresh = visible_entities(state, user, spec.domain).await?;
        let mut items = Vec::new();
        let mut offline = false;
        for (site_id, entity_id, name) in fresh {
            if pinned.is_some_and(|site| site != site_id)
                || spec.site.is_some_and(|site| site != site_id)
            {
                continue;
            }
            let Some(states_opt) = prefetch.sites.get(&site_id) else {
                // A site became visible during the fetch; its states were not
                // loaded, so fail closed until the next poll.
                offline = true;
                continue;
            };
            let Some(states) = states_opt else {
                offline = true;
                continue;
            };
            let Some(live) = states.get(&entity_id).filter(|live| matches(&spec, live)) else {
                continue;
            };
            let text = |value: Option<&Value>| {
                value
                    .and_then(Value::as_str)
                    .map(|v| v.chars().take(128).collect::<String>())
            };
            items.push((
                name,
                text(live.get("state")),
                text(live.pointer("/attributes/unit_of_measurement")),
            ));
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));
        let total = items.len();
        let items: Vec<Value> = items
            .into_iter()
            .take(MAX_ITEMS)
            .map(|(name, state, unit)| json!({ "name": name, "state": state, "unit": unit }))
            .collect();
        out.insert(
            raw.clone(),
            json!({ "items": items, "total": total, "offline": offline }),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typo_rejects_the_list() {
        assert!(parse_spec("domain=light state=on").is_some());
        for bad in [
            "",
            "state=on",
            "domain=light stat=on",
            "domain=sensor below=x",
            "domain",
        ] {
            assert!(parse_spec(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn filters_apply_together() {
        let spec = parse_spec("domain=sensor device_class=battery below=20").unwrap();
        let live = |state: &str, class: &str| json!({"state": state, "attributes": {"device_class": class}});
        assert!(matches(&spec, &live("5", "battery")));
        assert!(!matches(&spec, &live("50", "battery")));
        assert!(!matches(&spec, &live("5", "power")));
        assert!(!matches(&spec, &live("unavailable", "battery")));
    }
}
