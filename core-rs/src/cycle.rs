//! Gas billing-period totals for bound dashboard entities: current period,
//! previous period, the same elapsed part of the previous period and a
//! seasonal-shape forecast, read from Home Assistant long-term statistics.
//! Only a few numbers leave the server.
//! Source-available, All Rights Reserved (see LICENSE).

use serde_json::{json, Value};
use time::{Date, Month, OffsetDateTime};

use crate::connector;
use crate::dashboards::DashboardScope;
use crate::error::AppError;
use crate::state::AppState;

/// Lookback before a window for its daily baseline row.
const BASELINE_SECONDS: i64 = 2 * 86400;
const PERIOD_SECONDS: i64 = 3600;
const DAY_SECONDS: i64 = 86400;

#[derive(Debug, Clone, Copy)]
pub struct CycleWindow {
    pub previous_start: i64,
    pub current_start: i64,
    pub current_end: i64,
    pub previous_to_date_end: i64,
}

#[derive(Debug, Clone, Copy)]
struct CycleNumbers {
    previous_to_date: Option<f64>,
    current: f64,
    previous: Option<f64>,
    prediction: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
struct StatRow {
    start: i64,
    end: i64,
    change: Option<f64>,
    sum: Option<f64>,
}

fn forbidden() -> AppError {
    AppError::Forbidden("entity not visible".to_string())
}

fn parse_cycle_start(raw: &str) -> Option<(u8, u8)> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b'-' {
        return None;
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return None;
    }
    let month = (bytes[0] - b'0') * 10 + (bytes[1] - b'0');
    let day = (bytes[3] - b'0') * 10 + (bytes[4] - b'0');
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28,
        _ => return None,
    };
    if month == 0 || day == 0 || day > max_day {
        return None;
    }
    Some((month, day))
}

fn midnight_utc(year: i32, month: Month, day: u8) -> Option<i64> {
    Some(
        Date::from_calendar_date(year, month, day)
            .ok()?
            .midnight()
            .assume_utc()
            .unix_timestamp(),
    )
}

/// Billing cycle boundaries in UTC: the most recent occurrence of MM-DD starts
/// the current period, which ends at the same MM-DD next year.
pub fn cycle_window(cycle_start: &str, now: i64) -> Result<CycleWindow, AppError> {
    let invalid = || AppError::Unprocessable("cycle_start must be MM-DD".to_string());
    let (month, day) = parse_cycle_start(cycle_start).ok_or_else(invalid)?;
    let month = Month::try_from(month).map_err(|_| invalid())?;
    let now_at = OffsetDateTime::from_unix_timestamp(now).map_err(|_| invalid())?;
    let year = now_at.year();
    let today = now_at.date();
    let candidate = Date::from_calendar_date(year, month, day).map_err(|_| invalid())?;
    let current_year = if today >= candidate { year } else { year - 1 };
    let current_start = midnight_utc(current_year, month, day).ok_or_else(invalid)?;
    let current_end = midnight_utc(current_year + 1, month, day).ok_or_else(invalid)?;
    let previous_start = midnight_utc(current_year - 1, month, day).ok_or_else(invalid)?;
    let cutoff = latest_completed_cutoff(current_start, now);
    let previous_to_date_end = cutoff
        .map(|cutoff| (previous_start + (cutoff - current_start)).min(current_start))
        .unwrap_or(previous_start);
    Ok(CycleWindow {
        previous_start,
        current_start,
        current_end,
        previous_to_date_end,
    })
}

/// Latest completed hourly interval boundary for the current period.
fn latest_completed_cutoff(current_start: i64, now: i64) -> Option<i64> {
    if now <= current_start {
        return None;
    }
    let cutoff = current_start + ((now - current_start) / PERIOD_SECONDS) * PERIOD_SECONDS;
    (cutoff > current_start).then_some(cutoff)
}

fn parse_rows(result: &Value, entity_id: &str) -> Option<Vec<StatRow>> {
    let rows = result.get(entity_id)?.as_array()?;
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        let (Some(start), Some(end)) = (
            row.get("start")
                .and_then(crate::history::parse_statistics_time),
            row.get("end")
                .and_then(crate::history::parse_statistics_time),
        ) else {
            continue;
        };
        if end <= start {
            continue;
        }
        parsed.push(StatRow {
            start,
            end,
            change: crate::history::finite_number(row.get("change")),
            sum: crate::history::finite_number(row.get("sum")),
        });
    }
    parsed.sort_by_key(|row| (row.start, row.end));
    Some(parsed)
}

/// Total one covered window `[start, end)` from hourly statistics rows.
/// A pre-window baseline with a numeric `sum` must exist (so a newly installed
/// meter is not treated as measured zero). Home Assistant statistics have
/// gaps when a counter did not change, so in-window rows need not be
/// contiguous; missing intervals add no change. `change` handles
/// total_increasing resets when every in-window row has it; otherwise `sum`
/// differences from the baseline are used.
fn window_total(rows: &[StatRow], start: i64, end: i64) -> Option<f64> {
    if end <= start {
        return None;
    }
    let baseline = rows
        .iter()
        .filter(|row| row.end <= start && row.sum.is_some())
        .max_by_key(|row| row.end)?;
    let mut baseline_sum = baseline.sum?;
    // Advance the baseline through change-only rows between the last numeric
    // sum and the window start so a later cumulative sum is not double-counted.
    let mut between: Vec<&StatRow> = rows
        .iter()
        .filter(|row| row.start >= baseline.end && row.end <= start)
        .collect();
    between.sort_by_key(|row| (row.start, row.end));
    for row in between {
        if let Some(sum) = row.sum {
            baseline_sum = sum;
        } else if let Some(change) = row.change {
            baseline_sum += change;
        }
    }
    let in_window: Vec<&StatRow> = rows
        .iter()
        .filter(|row| row.start >= start && row.end <= end)
        .collect();
    if in_window.is_empty() {
        return Some(0.0);
    }
    if in_window
        .iter()
        .any(|row| row.change.is_none() && row.sum.is_none())
    {
        return None;
    }
    if in_window.iter().all(|row| row.change.is_some()) {
        let total: f64 = in_window.iter().filter_map(|row| row.change).sum();
        return total.is_finite().then_some(total);
    }
    let mut previous_sum = baseline_sum;
    let mut total = 0.0;
    for row in in_window {
        if let Some(change) = row.change {
            total += change;
            if let Some(sum) = row.sum {
                previous_sum = sum;
            } else {
                previous_sum += change;
            }
        } else if let Some(sum) = row.sum {
            let difference = sum - previous_sum;
            if difference >= 0.0 {
                total += difference;
            } else {
                total += sum.max(0.0);
            }
            previous_sum = sum;
        }
    }
    total.is_finite().then_some(total)
}

#[cfg(test)]
fn compute_cycle(
    window: &CycleWindow,
    result: &Value,
    entity_id: &str,
    now: i64,
) -> Option<CycleNumbers> {
    let rows = parse_rows(result, entity_id)?;
    compute_cycle_rows(window, &rows, now)
}

fn compute_cycle_rows(window: &CycleWindow, rows: &[StatRow], now: i64) -> Option<CycleNumbers> {
    let cutoff = rows
        .iter()
        .filter(|row| {
            row.start >= window.current_start
                && row.end <= now
                && (row.change.is_some() || row.sum.is_some())
        })
        .map(|row| row.end)
        .max()?;
    let elapsed = cutoff - window.current_start;
    if elapsed <= 0 {
        return None;
    }
    let cycle_seconds = window.current_end - window.current_start;
    let previous_cycle_seconds = window.current_start - window.previous_start;
    // During a leap year's final day the current elapsed span is longer than
    // the whole previous cycle, so there is no equal-duration seasonal shape.
    let seasonal_elapsed = elapsed < previous_cycle_seconds
        || (elapsed == previous_cycle_seconds && previous_cycle_seconds == cycle_seconds);
    let current = window_total(rows, window.current_start, cutoff)?;
    let previous = window_total(rows, window.previous_start, window.current_start);
    let previous_to_date = if seasonal_elapsed {
        let previous_to_date_end = (window.previous_start + elapsed).min(window.current_start);
        window_total(rows, window.previous_start, previous_to_date_end)
    } else {
        None
    };
    let linear = || {
        let prediction = current * cycle_seconds as f64 / elapsed as f64;
        prediction.is_finite().then_some(prediction)
    };
    let prediction = match previous {
        None => None,
        Some(_) if !seasonal_elapsed => linear(),
        Some(previous) => match previous_to_date {
            Some(previous_to_date) if previous_to_date > 0.0 && previous > 0.0 => {
                let prediction = current * previous / previous_to_date;
                prediction.is_finite().then_some(prediction)
            }
            Some(_) => linear(),
            None => None,
        },
    };
    Some(CycleNumbers {
        previous_to_date,
        current,
        previous,
        prediction,
    })
}

async fn fetch_stat_rows(
    url: &str,
    token: &str,
    entity_id: &str,
    start: i64,
    end: i64,
    period: &str,
) -> Result<Vec<StatRow>, AppError> {
    let result = connector::fetch_statistics(
        url,
        token,
        entity_id,
        start,
        end,
        period,
        &["change", "sum"],
    )
    .await
    .map_err(|_| AppError::Internal("Home Assistant statistics request failed".into()))?;
    Ok(parse_rows(&result, entity_id).unwrap_or_default())
}

fn expand_over_daily(daily: &[StatRow], mut start: i64, mut end: i64) -> (i64, i64) {
    loop {
        let mut changed = false;
        for row in daily {
            if row.start < end && row.end > start {
                if row.start < start {
                    start = row.start;
                    changed = true;
                }
                if row.end > end {
                    end = row.end;
                    changed = true;
                }
            }
        }
        if !changed {
            return (start, end);
        }
    }
}

fn boundary_region(daily: &[StatRow], at: i64) -> (i64, i64) {
    let (start, end) = daily
        .iter()
        .find(|row| row.start <= at && at < row.end)
        .map(|row| (row.start, row.end))
        .unwrap_or((at - DAY_SECONDS, at + DAY_SECONDS));
    expand_over_daily(daily, start, end)
}

fn merge_regions(mut regions: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    regions.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (start, end) in regions {
        if end <= start {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn combine_cycle_rows(
    daily: Vec<StatRow>,
    regions: &[(i64, i64)],
    hourly: Vec<StatRow>,
) -> Vec<StatRow> {
    let mut rows: Vec<StatRow> = daily
        .into_iter()
        .filter(|row| !regions.iter().any(|(s, e)| row.start < *e && row.end > *s))
        .collect();
    rows.extend(hourly);
    rows.sort_by_key(|row| (row.start, row.end));
    rows.dedup_by(|a, b| a.start == b.start && a.end == b.end);
    rows
}

/// Fetch daily statistics for the full cycle, plus hourly statistics around
/// UTC boundaries and the current period. Daily rows follow Home Assistant's
/// local timezone, so UTC boundaries inside those rows are replaced with
/// hourly rows; faster than hourly rows for the whole year.
async fn cycle_statistics(
    url: &str,
    token: &str,
    entity_id: &str,
    window: &CycleWindow,
    now: i64,
) -> Result<Vec<StatRow>, AppError> {
    let daily = fetch_stat_rows(
        url,
        token,
        entity_id,
        window.previous_start - BASELINE_SECONDS,
        now,
        "day",
    )
    .await?;
    let usable_cutoff = |rows: &[StatRow]| {
        rows.iter()
            .filter(|row| {
                row.start >= window.current_start
                    && row.end <= now
                    && (row.change.is_some() || row.sum.is_some())
            })
            .map(|row| row.end)
            .max()
    };
    let recent = expand_over_daily(&daily, now - 2 * DAY_SECONDS, now);
    let mut recent_rows =
        fetch_stat_rows(url, token, entity_id, recent.0, recent.1.min(now), "hour").await?;
    let mut regions = vec![recent];
    let mut cutoff = usable_cutoff(&recent_rows);
    if cutoff.is_none() {
        // Sparse counters may have no hourly row in the last two days; fetch
        // hourly rows for the latest populated day before choosing a cutoff.
        if let Some(day) = daily
            .iter()
            .filter(|row| row.end <= now && (row.change.is_some() || row.sum.is_some()))
            .max_by_key(|row| row.end)
        {
            let (s, e) = expand_over_daily(&daily, day.start, day.end);
            let region = (s, e.min(now));
            if region.1 > region.0
                && !regions
                    .iter()
                    .any(|(rs, re)| region.0 >= *rs && region.1 <= *re)
            {
                let extra =
                    fetch_stat_rows(url, token, entity_id, region.0, region.1, "hour").await?;
                recent_rows.extend(extra);
                cutoff = usable_cutoff(&recent_rows);
                regions.push(region);
            }
        }
    }
    let mut boundaries = vec![window.previous_start, window.current_start];
    if let Some(cutoff) = cutoff {
        let elapsed = cutoff - window.current_start;
        let current_cycle_seconds = window.current_end - window.current_start;
        let previous_cycle_seconds = window.current_start - window.previous_start;
        let seasonal_elapsed = elapsed < previous_cycle_seconds
            || (elapsed == previous_cycle_seconds
                && previous_cycle_seconds == current_cycle_seconds);
        if seasonal_elapsed && elapsed > 0 {
            boundaries.push((window.previous_start + elapsed).min(window.current_start));
        }
    }
    regions.push(boundary_region(&daily, window.previous_start));
    regions.push(boundary_region(&daily, window.current_start));
    for &t in boundaries.iter().skip(2) {
        regions.push(boundary_region(&daily, t));
    }
    let regions = merge_regions(regions);
    let mut hourly_rows = recent_rows;
    let mut replace_regions = Vec::new();
    for &(start, end) in &regions {
        let end = end.min(now);
        if end > start && !(start >= recent.0 && end <= recent.1) {
            hourly_rows.extend(fetch_stat_rows(url, token, entity_id, start, end, "hour").await?);
        }
        let has_rows = hourly_rows.iter().any(|row| {
            row.start >= start && row.end <= end && (row.change.is_some() || row.sum.is_some())
        });
        let overlapping_daily = daily.iter().any(|row| row.start < end && row.end > start);
        if has_rows {
            replace_regions.push((start, end));
        } else if overlapping_daily && boundaries.iter().any(|&t| t >= start && t < end) {
            return Err(AppError::Internal("period total is not available".into()));
        }
        // Otherwise keep the daily rows if an interior replacement is missing.
    }
    Ok(combine_cycle_rows(daily, &replace_regions, hourly_rows))
}

/// Billing-period totals for one entity bound in this dashboard, for a viewer
/// who may see it. All outbound reads complete before the principal is
/// revalidated and the binding is checked again against current permissions.
pub async fn dashboard_cycle<A: crate::live::ActionPrincipal + ?Sized>(
    state: &AppState,
    dashboard_html: &str,
    scope: &DashboardScope,
    actor: &A,
    binding: &str,
    cycle_start: &str,
    expected_site: &str,
) -> Result<Value, AppError> {
    if parse_cycle_start(cycle_start).is_none() {
        return Err(AppError::Unprocessable(
            "cycle_start must be MM-DD".to_string(),
        ));
    }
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
    if site_id != expected_site {
        return Err(forbidden());
    }
    let Some((url, token)) = crate::live::load_connection(state, &site_id).await? else {
        return Err(AppError::Internal(
            "Home Assistant connection for this site is not configured".into(),
        ));
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let window = cycle_window(cycle_start, now)?;
    let rows = cycle_statistics(&url, token.as_str(), &entity_id, &window, now).await?;
    // Revalidate the exact session/account after Home Assistant answered, then
    // check current visibility (role, selection, kind) before returning data.
    let fresh_user = crate::live::revalidate_principal(state, actor).await?;
    if crate::live::visible_binding(state, &fresh_user, binding, scope).await?
        != Some((site_id.clone(), entity_id.clone()))
        || site_id != expected_site
    {
        return Err(forbidden());
    }
    let numbers = compute_cycle_rows(&window, &rows, now)
        .ok_or_else(|| AppError::Internal("period total is not available".into()))?;
    Ok(json!({
        "previous_to_date": numbers.previous_to_date,
        "current": numbers.current,
        "previous": numbers.previous,
        "prediction": numbers.prediction,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, m: u8, d: u8, h: u8) -> i64 {
        Date::from_calendar_date(y, Month::try_from(m).unwrap(), d)
            .unwrap()
            .with_hms(h, 0, 0)
            .unwrap()
            .assume_utc()
            .unix_timestamp()
    }

    fn row(start: i64, end: i64, change: Option<f64>, sum: Option<f64>) -> Value {
        json!({
            "start": start * 1000,
            "end": end * 1000,
            "change": change,
            "sum": sum
        })
    }

    fn srow(start: i64, end: i64, change: Option<f64>, sum: Option<f64>) -> StatRow {
        StatRow {
            start,
            end,
            change,
            sum,
        }
    }

    fn full_year_rows(
        window: &CycleWindow,
        change_for_previous: impl Fn(i64) -> f64,
        change_for_current: impl Fn(i64) -> f64,
        now: i64,
    ) -> Vec<Value> {
        let mut rows = vec![row(
            window.previous_start - 3600,
            window.previous_start,
            Some(0.0),
            Some(0.0),
        )];
        let mut t = window.previous_start;
        while t < window.current_start {
            let change = change_for_previous(t);
            rows.push(row(t, t + 3600, Some(change), Some(change.max(0.0))));
            t += 3600;
        }
        let cutoff = latest_completed_cutoff(window.current_start, now).unwrap();
        let mut t = window.current_start;
        while t < cutoff {
            let change = change_for_current(t);
            rows.push(row(t, t + 3600, Some(change), Some(change.max(0.0))));
            t += 3600;
        }
        rows
    }

    #[test]
    fn cycle_start_is_validated_strictly() {
        for good in ["06-13", "01-01", "12-31", "02-28"] {
            assert!(parse_cycle_start(good).is_some(), "{good}");
        }
        for bad in [
            "", "6-13", "06-1", "06-32", "13-01", "00-10", "06-00", "02-29", "06/13", "06-13x",
        ] {
            assert!(parse_cycle_start(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn cycle_boundaries_use_the_most_recent_occurrence_in_utc() {
        let after = cycle_window("06-13", at(2026, 12, 1, 12)).unwrap();
        assert_eq!(after.current_start, at(2026, 6, 13, 0));
        assert_eq!(after.current_end, at(2027, 6, 13, 0));
        assert_eq!(after.previous_start, at(2025, 6, 13, 0));
        let elapsed = afters_cutoff_elapsed(at(2026, 12, 1, 12), after.current_start);
        assert_eq!(after.previous_to_date_end, after.previous_start + elapsed);

        let before = cycle_window("06-13", at(2026, 2, 1, 0)).unwrap();
        assert_eq!(before.current_start, at(2025, 6, 13, 0));
        assert_eq!(before.current_end, at(2026, 6, 13, 0));
        assert_eq!(before.previous_start, at(2024, 6, 13, 0));
    }

    fn afters_cutoff_elapsed(now: i64, current_start: i64) -> i64 {
        latest_completed_cutoff(current_start, now).unwrap() - current_start
    }

    #[test]
    fn totals_forecast_and_reset_handling() {
        let now = at(2026, 6, 13, 12);
        let window = cycle_window("06-13", now).unwrap();
        let rows = full_year_rows(
            &window,
            |t| {
                if t == window.previous_start {
                    200.0
                } else if t == window.previous_start + 3600 {
                    100.0
                } else if t == window.current_start - 7200 {
                    25.0
                } else if t == window.current_start - 3600 {
                    725.0
                } else {
                    0.0
                }
            },
            |t| {
                if t == window.current_start {
                    200.0
                } else if t == window.current_start + 3600 {
                    50.0
                } else {
                    0.0
                }
            },
            now,
        );
        // Simulate a sum reset on the late previous row; change values still win.
        let mut rows = rows;
        for value in &mut rows {
            let start = value["start"].as_i64().unwrap() / 1000;
            if start == window.current_start - 7200 {
                value["sum"] = json!(5.0);
            } else if start == window.current_start - 3600 {
                value["sum"] = json!(730.0);
            }
        }
        let stats = json!({ "sensor.gas": rows });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        assert_eq!(numbers.previous_to_date, Some(300.0));
        assert_eq!(numbers.current, 250.0);
        assert_eq!(numbers.previous, Some(1050.0));
        let expected = Some(250.0 * 1050.0 / 300.0);
        assert_eq!(numbers.prediction, expected);

        let missing_current = json!({"sensor.gas": []});
        assert!(compute_cycle(&window, &missing_current, "sensor.gas", now).is_none());
    }

    #[test]
    fn mid_hour_cutoff_aligns_current_and_previous_to_date() {
        let now = at(2026, 6, 13, 1) + 1800;
        let window = cycle_window("06-13", now).unwrap();
        let previous_hours = (window.current_start - window.previous_start) / 3600;
        let mut rows = full_year_rows(&window, |_| 1.0, |_| 2.0, now);
        // The 01:00-02:00 row is not completed at 01:30 and must be ignored.
        rows.push(row(
            window.current_start + 3600,
            window.current_start + 7200,
            Some(99.0),
            Some(101.0),
        ));
        let stats = json!({ "sensor.gas": rows });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        assert_eq!(numbers.current, 2.0);
        assert_eq!(numbers.previous_to_date, Some(1.0));
        assert_eq!(numbers.previous, Some(previous_hours as f64));
        assert_eq!(numbers.prediction, Some(2.0 * previous_hours as f64));
    }

    #[test]
    fn sum_differences_use_the_pre_window_baseline() {
        let rows = vec![
            StatRow {
                start: 0,
                end: 3600,
                change: None,
                sum: Some(100.0),
            },
            StatRow {
                start: 3600,
                end: 7200,
                change: None,
                sum: Some(110.0),
            },
            StatRow {
                start: 7200,
                end: 10800,
                change: None,
                sum: Some(125.0),
            },
        ];
        assert_eq!(window_total(&rows, 3600, 10800), Some(25.0));

        let without_baseline = rows[1..].to_vec();
        assert_eq!(window_total(&without_baseline, 3600, 10800), None);

        let reset = vec![
            StatRow {
                start: 0,
                end: 3600,
                change: None,
                sum: Some(100.0),
            },
            StatRow {
                start: 3600,
                end: 7200,
                change: None,
                sum: Some(110.0),
            },
            StatRow {
                start: 7200,
                end: 10800,
                change: None,
                sum: Some(20.0),
            },
            StatRow {
                start: 10800,
                end: 14400,
                change: None,
                sum: Some(70.0),
            },
        ];
        assert_eq!(window_total(&reset, 3600, 14400), Some(80.0));
    }

    #[test]
    fn change_totals_require_a_numeric_baseline_sum() {
        let rows = vec![
            StatRow {
                start: 0,
                end: 3600,
                change: Some(0.0),
                sum: None,
            },
            StatRow {
                start: 3600,
                end: 7200,
                change: Some(10.0),
                sum: Some(110.0),
            },
        ];
        assert_eq!(window_total(&rows, 3600, 7200), None);
    }

    #[test]
    fn leap_year_final_day_uses_linear_projection_not_current_total() {
        let now = at(2024, 12, 31, 12);
        let window = cycle_window("01-01", now).unwrap();
        assert_eq!(window.current_start, at(2024, 1, 1, 0));
        assert_eq!(window.current_end, at(2025, 1, 1, 0));
        assert_eq!(window.previous_start, at(2023, 1, 1, 0));
        let rows = full_year_rows(&window, |_| 1.0, |_| 1.0, now);
        let stats = json!({ "sensor.gas": rows });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        let elapsed_hours = (latest_completed_cutoff(window.current_start, now).unwrap()
            - window.current_start)
            / 3600;
        assert_eq!(numbers.current, elapsed_hours as f64);
        assert_eq!(numbers.previous, Some((365 * 24) as f64));
        assert_eq!(numbers.previous_to_date, None);
        let expected = Some(numbers.current * (366 * 24) as f64 / elapsed_hours as f64);
        assert_eq!(numbers.prediction, expected);
        assert!(numbers.prediction != Some(numbers.current));
    }

    #[test]
    fn missing_or_partial_history_is_null_not_zero() {
        let now = at(2026, 6, 13, 2);
        let window = cycle_window("06-13", now).unwrap();
        let current_rows = || {
            vec![
                row(
                    window.current_start - 3600,
                    window.current_start,
                    Some(0.0),
                    Some(0.0),
                ),
                row(
                    window.current_start,
                    window.current_start + 3600,
                    Some(5.0),
                    Some(5.0),
                ),
                row(
                    window.current_start + 3600,
                    window.current_start + 7200,
                    Some(7.0),
                    Some(12.0),
                ),
            ]
        };
        // Absent previous history must not become a zero previous total.
        let stats = json!({ "sensor.gas": current_rows() });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        assert_eq!(numbers.current, 12.0);
        assert_eq!(numbers.previous, None);
        assert_eq!(numbers.previous_to_date, None);
        assert_eq!(numbers.prediction, None);

        // Partial previous history (rows start after previous_start) is also null.
        let mut partial = current_rows();
        partial.insert(
            0,
            row(
                window.previous_start + 7200,
                window.previous_start + 10800,
                Some(1.0),
                Some(1.0),
            ),
        );
        let stats = json!({ "sensor.gas": partial });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        assert_eq!(numbers.current, 12.0);
        assert_eq!(numbers.previous, None);
        assert_eq!(numbers.prediction, None);

        // Partial current coverage (statistics start after the period start,
        // with no pre-window baseline) is unavailable.
        let partial_current = json!({ "sensor.gas": [
            row(window.current_start + 3600, window.current_start + 7200, Some(7.0), Some(7.0))
        ]});
        assert!(compute_cycle(&window, &partial_current, "sensor.gas", now).is_none());
    }

    #[test]
    fn sparse_statistics_rows_keep_their_changes() {
        let now = at(2026, 6, 14, 6);
        let window = cycle_window("06-13", now).unwrap();
        let rows = vec![
            row(
                window.current_start - 3600,
                window.current_start,
                Some(0.0),
                Some(0.0),
            ),
            row(
                window.current_start,
                window.current_start + 3600,
                Some(5.0),
                Some(5.0),
            ),
            // gap of three hours (counter unchanged)
            row(
                window.current_start + 5 * 3600,
                window.current_start + 6 * 3600,
                Some(2.0),
                Some(7.0),
            ),
        ];
        let numbers =
            compute_cycle(&window, &json!({ "sensor.gas": rows }), "sensor.gas", now).unwrap();
        assert_eq!(numbers.current, 7.0);
    }

    #[test]
    fn genuine_measured_zero_is_not_missing_history() {
        let now = at(2026, 6, 13, 12);
        let window = cycle_window("06-13", now).unwrap();
        let rows = full_year_rows(
            &window,
            |_| 0.0,
            |t| if t == window.current_start { 5.0 } else { 0.0 },
            now,
        );
        let stats = json!({ "sensor.gas": rows });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        assert_eq!(numbers.previous, Some(0.0));
        assert_eq!(numbers.previous_to_date, Some(0.0));
        assert_eq!(numbers.current, 5.0);
        let cycle_seconds = window.current_end - window.current_start;
        let expected = Some(5.0 * cycle_seconds as f64 / (12 * 3600) as f64);
        assert_eq!(numbers.prediction, expected);
    }
    #[test]
    fn mixed_change_and_sum_rows_do_not_double_count_or_break_on_reset() {
        let rows = vec![
            srow(0, 10, Some(0.0), Some(100.0)),
            srow(10, 20, Some(10.0), None),
            srow(20, 30, None, Some(125.0)),
        ];
        assert_eq!(window_total(&rows, 10, 30), Some(25.0));
        let reset = vec![
            srow(0, 10, Some(0.0), Some(100.0)),
            srow(10, 20, Some(10.0), None),
            srow(20, 30, None, Some(5.0)),
        ];
        assert_eq!(window_total(&reset, 10, 30), Some(15.0));
    }

    #[test]
    fn null_only_measurements_are_unavailable_not_zero() {
        let rows = vec![
            srow(0, 10, Some(0.0), Some(100.0)),
            srow(10, 20, None, None),
        ];
        assert_eq!(window_total(&rows, 10, 20), None);
        let no_rows = vec![srow(0, 10, Some(0.0), Some(100.0))];
        assert_eq!(window_total(&no_rows, 10, 20), Some(0.0));
    }

    #[test]
    fn earlier_numeric_baseline_is_used_when_latest_baseline_is_null() {
        let rows = vec![
            srow(0, 10, Some(50.0), Some(50.0)),
            srow(10, 20, Some(0.0), None),
            srow(20, 30, Some(5.0), Some(5.0)),
        ];
        assert_eq!(window_total(&rows, 20, 30), Some(5.0));
    }

    #[test]
    fn pre_window_change_only_row_advances_baseline() {
        let rows = vec![
            srow(0, 10, Some(0.0), Some(100.0)),
            srow(10, 20, Some(10.0), None),
            srow(20, 30, None, Some(125.0)),
        ];
        assert_eq!(window_total(&rows, 20, 30), Some(15.0));
    }

    #[test]
    fn utc_boundary_replaces_local_daily_row_with_hourly_rows() {
        // Local midnight at UTC+2 for a boundary at t=100000: daily row spans
        // two hours before the UTC boundary and 22 hours after it.
        let t = 100_000i64;
        let daily = vec![
            srow(t - 2 * 3600 - 86400, t - 2 * 3600, Some(1.0), Some(1.0)),
            srow(t - 2 * 3600, t + 22 * 3600, Some(22.0), Some(23.0)),
            srow(t + 22 * 3600, t + 46 * 3600, Some(1.0), Some(24.0)),
        ];
        let hourly = vec![
            srow(t - 3600, t, Some(0.5), Some(2.5)),
            srow(t, t + 3600, Some(3.0), Some(5.5)),
            srow(t + 3600, t + 2 * 3600, Some(4.0), Some(9.5)),
        ];
        let combined = combine_cycle_rows(daily, &[(t - 2 * 3600, t + 22 * 3600)], hourly);
        // Consumption from UTC boundary to two hours later includes both hourly
        // changes after t and excludes the daily row's pre-boundary 2 hours.
        assert_eq!(window_total(&combined, t, t + 2 * 3600), Some(7.0));
    }
}
