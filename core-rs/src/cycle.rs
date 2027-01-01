//! Gas billing-period totals for bound dashboard entities: current period,
//! previous period, the same elapsed part of the previous period and a
//! seasonal-shape forecast, read from Home Assistant long-term statistics.
//! Only four numbers leave the server.
//! Source-available, All Rights Reserved (see LICENSE).

use serde_json::{json, Value};
use time::{Date, Month, OffsetDateTime};

use crate::connector;
use crate::dashboards::DashboardScope;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Debug, Clone, Copy)]
pub struct CycleWindow {
    pub previous_start: i64,
    pub current_start: i64,
    pub current_end: i64,
    pub previous_to_date_end: i64,
}

#[derive(Debug, Clone, Copy)]
struct CycleNumbers {
    previous_to_date: f64,
    current: f64,
    previous: f64,
    prediction: f64,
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
    let elapsed = now - current_start;
    let previous_to_date_end = (previous_start + elapsed).min(current_start);
    Ok(CycleWindow {
        previous_start,
        current_start,
        current_end,
        previous_to_date_end,
    })
}

/// Sum statistics changes in `[start, end)`. Rows are classified by their
/// period start. `change` already accounts for total_increasing resets; when
/// no change value is present, cumulative `sum` differences are used and a
/// downward jump is treated as a meter reset.
fn window_total(rows: &[Value], start: i64, end: i64) -> Option<f64> {
    let mut change_total = 0.0;
    let mut change_count = 0usize;
    let mut sums: Vec<(i64, f64)> = Vec::new();
    for row in rows {
        let Some(at) = row
            .get("start")
            .and_then(crate::history::parse_statistics_time)
        else {
            continue;
        };
        if at < start || at >= end {
            continue;
        }
        if let Some(change) = crate::history::finite_number(row.get("change")) {
            change_total += change;
            change_count += 1;
        }
        if let Some(sum) = crate::history::finite_number(row.get("sum")) {
            sums.push((at, sum));
        }
    }
    if change_count > 0 {
        return Some(change_total);
    }
    if sums.len() < 2 {
        return None;
    }
    sums.sort_by_key(|item| item.0);
    let mut total = 0.0;
    let mut previous = sums[0].1;
    for (_, sum) in sums.into_iter().skip(1) {
        let difference = sum - previous;
        if difference >= 0.0 {
            total += difference;
        } else {
            total += sum.max(0.0);
        }
        previous = sum;
    }
    Some(total)
}

fn compute_cycle(
    window: &CycleWindow,
    result: &Value,
    entity_id: &str,
    now: i64,
) -> Option<CycleNumbers> {
    let rows = result.get(entity_id)?.as_array()?;
    let current = window_total(rows, window.current_start, now)?;
    let previous = window_total(rows, window.previous_start, window.current_start).unwrap_or(0.0);
    let previous_to_date =
        window_total(rows, window.previous_start, window.previous_to_date_end).unwrap_or(0.0);
    let elapsed = now - window.current_start;
    let cycle_seconds = window.current_end - window.current_start;
    let prediction = if previous_to_date > 0.0 && previous > 0.0 {
        current * previous / previous_to_date
    } else if elapsed > 0 {
        current * cycle_seconds as f64 / elapsed as f64
    } else {
        return None;
    };
    if !current.is_finite()
        || !previous.is_finite()
        || !previous_to_date.is_finite()
        || !prediction.is_finite()
    {
        return None;
    }
    Some(CycleNumbers {
        previous_to_date,
        current,
        previous,
        prediction,
    })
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
    let Some((url, token)) = crate::live::load_connection(state, &site_id).await? else {
        return Err(AppError::Internal(
            "Home Assistant connection for this site is not configured".into(),
        ));
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let window = cycle_window(cycle_start, now)?;
    let statistics = connector::fetch_statistics(
        &url,
        token.as_str(),
        &entity_id,
        window.previous_start,
        now,
        "hour",
        &["change", "sum"],
    )
    .await
    .map_err(|_| AppError::Internal("Home Assistant statistics request failed".into()))?;
    // Revalidate the exact session/account after Home Assistant answered, then
    // check current visibility (role, selection, kind) before returning data.
    let fresh_user = crate::live::revalidate_principal(state, actor).await?;
    if crate::live::visible_binding(state, &fresh_user, binding, scope).await?
        != Some((site_id.clone(), entity_id.clone()))
    {
        return Err(forbidden());
    }
    let numbers = compute_cycle(&window, &statistics, &entity_id, now)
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
        let elapsed = at(2026, 12, 1, 12) - after.current_start;
        assert_eq!(after.previous_to_date_end, after.previous_start + elapsed);

        let before = cycle_window("06-13", at(2026, 2, 1, 0)).unwrap();
        assert_eq!(before.current_start, at(2025, 6, 13, 0));
        assert_eq!(before.current_end, at(2026, 6, 13, 0));
        assert_eq!(before.previous_start, at(2024, 6, 13, 0));
    }

    #[test]
    fn totals_forecast_and_reset_handling() {
        let now = at(2026, 12, 1, 0);
        let window = cycle_window("06-13", now).unwrap();
        let stats = json!({
            "sensor.gas": [
                {"start": window.previous_start * 1000, "end": (window.previous_start + 3600) * 1000,
                 "change": 300.0, "sum": 300.0},
                {"start": (window.previous_start + 3600) * 1000, "end": (window.previous_start + 7200) * 1000,
                 "change": 100.0, "sum": 400.0},
                {"start": (window.current_start - 7200) * 1000, "end": (window.current_start - 3600) * 1000,
                 "change": 25.0, "sum": 5.0},
                {"start": window.previous_to_date_end * 1000,
                 "end": (window.previous_to_date_end + 3600) * 1000,
                 "change": 725.0, "sum": 730.0},
                {"start": window.current_start * 1000, "end": (window.current_start + 3600) * 1000,
                 "change": 200.0, "sum": 200.0},
                {"start": (window.current_start + 3600) * 1000, "end": (window.current_start + 7200) * 1000,
                 "change": 50.0, "sum": 250.0}
            ]
        });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        assert_eq!(numbers.previous_to_date, 400.0);
        assert_eq!(numbers.current, 250.0);
        assert_eq!(numbers.previous, 1150.0);
        let expected = 250.0 * 1150.0 / 400.0;
        assert!((numbers.prediction - expected).abs() < 1e-9);

        let missing_current = json!({"sensor.gas": []});
        assert!(compute_cycle(&window, &missing_current, "sensor.gas", now).is_none());
    }

    #[test]
    fn sum_differences_fallback_handles_a_reset_and_linear_forecast() {
        let now = at(2026, 12, 1, 0);
        let window = cycle_window("06-13", now).unwrap();
        let stats = json!({
            "sensor.gas": [
                {"start": (window.current_start - 5000) * 1000, "end": (window.current_start - 4000) * 1000, "sum": 100.0},
                {"start": (window.current_start - 4000) * 1000, "end": (window.current_start - 3000) * 1000, "sum": 150.0},
                {"start": (window.current_start - 3000) * 1000, "end": (window.current_start - 2000) * 1000, "sum": 20.0},
                {"start": (window.current_start - 2000) * 1000, "end": (window.current_start - 1000) * 1000, "sum": 70.0},
                {"start": window.current_start * 1000, "end": (window.current_start + 1000) * 1000, "sum": 200.0},
                {"start": (window.current_start + 1000) * 1000, "end": (window.current_start + 2000) * 1000, "sum": 240.0}
            ]
        });
        let numbers = compute_cycle(&window, &stats, "sensor.gas", now).unwrap();
        assert_eq!(numbers.previous_to_date, 0.0);
        assert_eq!(numbers.previous, 120.0);
        assert_eq!(numbers.current, 40.0);
        let elapsed = now - window.current_start;
        let cycle_seconds = window.current_end - window.current_start;
        let expected = 40.0 * cycle_seconds as f64 / elapsed as f64;
        assert!((numbers.prediction - expected).abs() < 1e-9);
    }
}
