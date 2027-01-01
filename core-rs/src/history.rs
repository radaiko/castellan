//! Read-only history for bound dashboard entities: the same per-viewer
//! visibility rules as live values, Home Assistant statistics over WebSocket
//! with a capped GET fallback, and server-side downsampling. Only timestamps
//! and values leave the server.
//! Source-available, All Rights Reserved (see LICENSE).

use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::connector;
use crate::dashboards::DashboardScope;
use crate::error::AppError;
use crate::state::AppState;

const BUCKETS: usize = 160;
const MAX_SEGMENTS: usize = 200;

fn forbidden() -> AppError {
    AppError::Forbidden("entity not visible".to_string())
}

fn range_seconds(range: &str) -> Option<i64> {
    match range {
        "24h" => Some(24 * 3600),
        "7d" => Some(7 * 24 * 3600),
        _ => None,
    }
}

/// History of one entity bound in this dashboard, for a viewer who may see it.
/// All outbound reads complete before the principal is revalidated and the
/// binding is checked again against current permissions.
pub async fn dashboard_history<A: crate::live::ActionPrincipal + ?Sized>(
    state: &AppState,
    dashboard_html: &str,
    scope: &DashboardScope,
    actor: &A,
    binding: &str,
    range: &str,
) -> Result<Value, AppError> {
    let Some(seconds) = range_seconds(range) else {
        return Err(AppError::Unprocessable("range must be 24h or 7d".into()));
    };
    let sanitized = crate::routes::dashboards::sanitize_dashboard_html(dashboard_html);
    if !crate::live::extract_entity_ids(&sanitized)
        .iter()
        .any(|id| id == binding)
    {
        return Err(AppError::Unprocessable(
            "entity_id is not bound in this dashboard".into(),
        ));
    }
    let _slot = state.try_history_slot(&actor.user().id)?;
    let (site_id, entity_id) = crate::live::visible_binding(state, actor.user(), binding, scope)
        .await?
        .ok_or_else(forbidden)?;
    let Some((url, token)) = crate::live::load_connection(state, &site_id).await? else {
        return Err(AppError::Internal(
            "Home Assistant connection for this site is not configured".into(),
        ));
    };
    let end = OffsetDateTime::now_utc().unix_timestamp();
    let start = end - seconds;
    let period = match range {
        "24h" => "5minute",
        _ => "hour",
    };
    let statistics = connector::fetch_statistics(
        &url,
        token.as_str(),
        &entity_id,
        start,
        end,
        period,
        &["mean", "min", "max", "state"],
    )
    .await
    .ok()
    .and_then(|result| statistics_summary(&result, &entity_id, start, end));
    let history = match statistics {
        Some(summary) => summary,
        None => {
            let raw =
                connector::fetch_history(&state.http, &url, token.as_str(), &entity_id, start, end)
                    .await
                    .map_err(|_| {
                        AppError::Internal("Home Assistant history request failed".into())
                    })?;
            summarize(&parse_points(&raw), start, end)
        }
    };
    // Revalidate the exact session/account after Home Assistant answered, then
    // check current visibility (role, selection, kind) before returning data.
    let fresh_user = crate::live::revalidate_principal(state, actor).await?;
    if crate::live::visible_binding(state, &fresh_user, binding, scope).await?
        != Some((site_id, entity_id))
    {
        return Err(forbidden());
    }
    Ok(history)
}

/// `(unix seconds, state)` in time order.
fn parse_points(raw: &Value) -> Vec<(i64, String)> {
    let mut points: Vec<(i64, String)> = raw
        .get(0)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let state = item.get("state")?.as_str()?;
            let at = item
                .get("last_changed")
                .or_else(|| item.get("last_updated"))?
                .as_str()?;
            let at = OffsetDateTime::parse(at, &Rfc3339).ok()?.unix_timestamp();
            Some((at, state.chars().take(64).collect()))
        })
        .collect();
    points.sort_by_key(|point| point.0);
    points
}

fn missing(state: &str) -> bool {
    matches!(state, "unavailable" | "unknown" | "")
}

pub(crate) fn parse_statistics_time(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => match number.as_i64() {
            Some(ms) => Some(ms.div_euclid(1000)),
            None => number.as_f64().map(|ms| (ms / 1000.0).floor() as i64),
        },
        Value::String(text) => OffsetDateTime::parse(text, &Rfc3339)
            .ok()
            .map(|at| at.unix_timestamp()),
        _ => None,
    }
}

pub(crate) fn finite_number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|v| v.is_finite())
}

/// Time-weighted averages of `(from, to, value)` intervals per bucket, with
/// `null` where no interval overlaps.
fn bucket_average(
    intervals: impl Iterator<Item = (i64, i64, f64)>,
    start: i64,
    end: i64,
) -> Vec<Value> {
    let width = (end - start) as f64 / BUCKETS as f64;
    let mut sums = [0f64; BUCKETS];
    let mut weights = [0f64; BUCKETS];
    for (from, to, value) in intervals {
        let first = (((from - start) as f64 / width) as usize).min(BUCKETS - 1);
        for index in first..BUCKETS {
            let low = start as f64 + index as f64 * width;
            let overlap = (to as f64).min(low + width) - (from as f64).max(low);
            if overlap <= 0.0 {
                if low >= to as f64 {
                    break;
                }
                continue;
            }
            sums[index] += value * overlap;
            weights[index] += overlap;
        }
    }
    (0..BUCKETS)
        .map(|i| match weights[i] > 0.0 {
            true => json!(sums[i] / weights[i]),
            false => Value::Null,
        })
        .collect()
}

/// Pre-computed statistics rows for one entity as the numeric chart shape.
/// Only the requested entity key is read. Numeric means win; without any
/// mean, numeric `state` values (totals) are charted per period. Rows with
/// neither return `None` for the raw-history fallback.
fn statistics_summary(result: &Value, entity_id: &str, start: i64, end: i64) -> Option<Value> {
    let rows = result.get(entity_id)?.as_array()?;
    let use_mean = rows
        .iter()
        .any(|row| finite_number(row.get("mean")).is_some());
    let key = if use_mean { "mean" } else { "state" };
    let mut has_rows = false;
    let mut intervals = Vec::new();
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for row in rows {
        let Some(value) = finite_number(row.get(key)) else {
            continue;
        };
        let (Some(from), Some(to)) = (
            row.get("start").and_then(parse_statistics_time),
            row.get("end").and_then(parse_statistics_time),
        ) else {
            continue;
        };
        has_rows = true;
        if use_mean {
            min = min.min(finite_number(row.get("min")).unwrap_or(value));
            max = max.max(finite_number(row.get("max")).unwrap_or(value));
        } else {
            min = min.min(value);
            max = max.max(value);
        }
        let from = from.max(start);
        let to = to.min(end);
        if to > from {
            intervals.push((from, to, value));
        }
    }
    if !has_rows {
        return None;
    }
    Some(json!({
        "kind": "number",
        "start": start,
        "end": end,
        "min": min,
        "max": max,
        "values": bucket_average(intervals.into_iter(), start, end),
    }))
}

/// Numbers become time-weighted averages per bucket (`null` for gaps), other
/// states become a timeline of `[from, to, state]` segments.
fn summarize(points: &[(i64, String)], start: i64, end: i64) -> Value {
    // Each state holds until the next change.
    let spans: Vec<(i64, i64, &str)> = points
        .iter()
        .enumerate()
        .filter_map(|(index, (at, state))| {
            let from = (*at).max(start);
            let to = points.get(index + 1).map_or(end, |next| next.0).min(end);
            (to > from).then_some((from, to, state.as_str()))
        })
        .collect();
    let number = |state: &str| state.parse::<f64>().ok().filter(|v| v.is_finite());
    let numeric = spans.iter().any(|span| !missing(span.2))
        && spans
            .iter()
            .all(|span| missing(span.2) || number(span.2).is_some());
    if !numeric {
        let mut segments: Vec<(i64, i64, &str)> = Vec::new();
        for span in spans {
            match segments.last_mut() {
                Some(last) if last.2 == span.2 => last.1 = span.1,
                _ => segments.push(span),
            }
        }
        let truncated = segments.len() > MAX_SEGMENTS;
        let skip = segments.len().saturating_sub(MAX_SEGMENTS);
        let segments: Vec<Value> = segments
            .into_iter()
            .skip(skip)
            .map(|(from, to, state)| json!([from, to, state]))
            .collect();
        return json!({ "kind": "state", "start": start, "end": end,
                       "segments": segments, "truncated": truncated });
    }

    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for (_, _, state) in &spans {
        if let Some(value) = number(state) {
            min = min.min(value);
            max = max.max(value);
        }
    }
    let values = bucket_average(
        spans
            .iter()
            .filter_map(|(from, to, state)| number(state).map(|value| (*from, *to, value))),
        start,
        end,
    );
    json!({ "kind": "number", "start": start, "end": end,
            "min": min, "max": max, "values": values })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(items: &[(i64, &str)]) -> Vec<(i64, String)> {
        items.iter().map(|(t, s)| (*t, s.to_string())).collect()
    }

    #[test]
    fn numbers_are_time_weighted_with_gaps() {
        let out = summarize(
            &points(&[(0, "10"), (400, "20"), (800, "unavailable")]),
            0,
            1600,
        );
        assert_eq!(out["kind"], "number");
        assert_eq!(out["min"], 10.0);
        assert_eq!(out["max"], 20.0);
        assert_eq!(out["values"].as_array().unwrap().len(), BUCKETS);
        assert_eq!(out["values"][0], 10.0);
        assert_eq!(out["values"][45], 20.0);
        assert!(out["values"][120].is_null());
    }

    #[test]
    fn states_become_merged_bounded_segments() {
        let out = summarize(&points(&[(-50, "off"), (10, "off"), (20, "on")]), 0, 100);
        assert_eq!(out["segments"], json!([[0, 20, "off"], [20, 100, "on"]]));
        let many: Vec<(i64, String)> = (0..500)
            .map(|i| (i, if i % 2 == 0 { "on" } else { "off" }.to_string()))
            .collect();
        let out = summarize(&many, 0, 500);
        assert_eq!(out["segments"].as_array().unwrap().len(), MAX_SEGMENTS);
        assert_eq!(out["truncated"], true);
    }

    #[test]
    fn only_timestamps_and_states_are_read() {
        let raw = json!([[{"state": "1", "last_changed": "1970-01-01T00:01:00+00:00",
                           "attributes": {"secret": "x"}}, {"state": 5}]]);
        assert_eq!(parse_points(&raw), points(&[(60, "1")]));
    }

    #[test]
    fn statistics_use_numeric_means_and_row_extremes() {
        let result = json!({
            "other.entity": [{"start": 0, "end": 1_600_000, "mean": 999}],
            "sensor.temp": [
                {"start": 0, "end": 400_000, "mean": 10.0, "min": 8.0, "max": 12.0},
                {"start": "1970-01-01T00:13:20+00:00", "end": "1970-01-01T00:20:00+00:00",
                 "mean": 20.0, "min": 15.0, "max": 25.0}
            ]
        });
        let out = statistics_summary(&result, "sensor.temp", 0, 1600).unwrap();
        assert_eq!(out["kind"], "number");
        assert_eq!(out["min"], 8.0);
        assert_eq!(out["max"], 25.0);
        assert_eq!(out["values"].as_array().unwrap().len(), BUCKETS);
        assert_eq!(out["values"][0], 10.0);
        assert!(out["values"][45].is_null());
        assert_eq!(out["values"][100], 20.0);
        assert!(statistics_summary(&json!({}), "sensor.temp", 0, 1600).is_none());
    }

    #[test]
    fn statistics_use_state_without_mean_and_mean_wins_over_state() {
        let state_rows = json!({
            "sensor.total": [
                {"start": 0, "end": 400_000, "state": 100.0, "sum": 5.0},
                {"start": 400_000, "end": 1_600_000, "state": 150.0, "sum": 9.0}
            ]
        });
        let out = statistics_summary(&state_rows, "sensor.total", 0, 1600).unwrap();
        assert_eq!(out["min"], 100.0);
        assert_eq!(out["max"], 150.0);
        assert_eq!(out["values"][0], 100.0);
        assert_eq!(out["values"][100], 150.0);

        let both = json!({
            "sensor.temp": [{"start": 0, "end": 1_600_000, "mean": 10.0, "state": 99.0}]
        });
        let out = statistics_summary(&both, "sensor.temp", 0, 1600).unwrap();
        assert_eq!(out["min"], 10.0);
        assert_eq!(out["max"], 10.0);
        assert_eq!(out["values"][0], 10.0);
    }
}
