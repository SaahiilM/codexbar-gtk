//! Shared domain primitives and strict payload-number helpers.
//!
//! The Python reference accepts `datetime.fromisoformat` inputs and normalizes
//! naive timestamps as UTC. This parser covers its calendar/week-date, basic
//! and extended date/time, separator, fractional-second and UTC-offset forms.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericError {
    Overflow,
    Invalid,
}

fn python_max(values: impl IntoIterator<Item = f64>, default: f64) -> f64 {
    let mut values = values.into_iter();
    let Some(first) = values.next() else {
        return default;
    };
    values.fold(
        first,
        |largest, value| if value > largest { value } else { largest },
    )
}

/// Parse an ISO timestamp into UTC.
///
/// Supports the ISO forms accepted by Python's `datetime.fromisoformat`,
/// including basic and week dates, arbitrary date/time separators, fractional
/// seconds and offsets with second precision. Naive values are interpreted as
/// UTC, matching the payload adapter. Invalid input returns `None`.
pub fn parse_timestamp(value: Option<&str>) -> Option<DateTime<Utc>> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    let (local, offset_micros) = parse_iso_datetime(text)?;
    local
        .and_utc()
        .checked_sub_signed(Duration::microseconds(offset_micros))
}

fn parse_iso_date(value: &str) -> Option<NaiveDate> {
    let year = value.get(..4)?.parse::<i32>().ok()?;
    if !(1..=9999).contains(&year) {
        return None;
    }
    let bytes = value.as_bytes();
    if bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return NaiveDate::parse_from_str(value, "%Y-%m-%d").ok();
    }
    if bytes.len() == 8 && bytes.iter().all(u8::is_ascii_digit) {
        return NaiveDate::parse_from_str(value, "%Y%m%d").ok();
    }
    parse_iso_week_date(value)
}

fn parse_iso_week_date(value: &str) -> Option<NaiveDate> {
    let bytes = value.as_bytes();
    if bytes.len() < 7 || !bytes[..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let year = value.get(..4)?.parse::<i32>().ok()?;
    if !(1..=9999).contains(&year) {
        return None;
    }
    let (week_start, weekday) = if bytes.get(4) == Some(&b'-') {
        if bytes.get(5) != Some(&b'W') {
            return None;
        }
        match bytes.len() {
            8 => (6, None),
            10 if bytes.get(8) == Some(&b'-') => {
                let day = value.get(9..10)?.parse::<u32>().ok()?;
                (6, Some(day))
            }
            _ => return None,
        }
    } else {
        if bytes.get(4) != Some(&b'W') {
            return None;
        }
        match bytes.len() {
            7 => (5, None),
            8 => {
                let day = value.get(7..8)?.parse::<u32>().ok()?;
                (5, Some(day))
            }
            _ => return None,
        }
    };
    let week = value.get(week_start..week_start + 2)?.parse::<u32>().ok()?;
    let weekday = match weekday.unwrap_or(1) {
        1 => Weekday::Mon,
        2 => Weekday::Tue,
        3 => Weekday::Wed,
        4 => Weekday::Thu,
        5 => Weekday::Fri,
        6 => Weekday::Sat,
        7 => Weekday::Sun,
        _ => return None,
    };
    NaiveDate::from_isoywd_opt(year, week, weekday)
}

fn parse_iso_datetime(value: &str) -> Option<(NaiveDateTime, i64)> {
    if let Some(date) = parse_iso_date(value) {
        return Some((date.and_hms_opt(0, 0, 0)?, 0));
    }

    for date_len in [10, 8] {
        let Some(date_text) = value.get(..date_len) else {
            continue;
        };
        let Some(date) = parse_iso_date(date_text) else {
            continue;
        };
        let Some(rest) = value.get(date_len..) else {
            continue;
        };
        let separator_len = rest.chars().next()?.len_utf8();
        let time_text = rest.get(separator_len..)?;
        if time_text.is_empty() {
            continue;
        }
        let (time_text, offset_micros) = split_iso_offset(time_text)?;
        let time = parse_iso_time(time_text)?;
        return Some((date.and_time(time), offset_micros));
    }
    None
}

fn split_iso_offset(time: &str) -> Option<(&str, i64)> {
    if let Some(local) = time.strip_suffix('Z') {
        return Some((local, 0));
    }
    let Some((index, sign)) = time
        .char_indices()
        .find(|(_, character)| matches!(character, '+' | '-'))
    else {
        return Some((time, 0));
    };
    let offset = parse_iso_offset(time.get(index + 1..)?)?;
    let signed = if sign == '-' { -offset } else { offset };
    Some((time.get(..index)?, signed))
}

fn parse_iso_offset(value: &str) -> Option<i64> {
    let (hours, minutes, seconds, micros) = parse_iso_components(value)?;
    // CPython's fromisoformat fast-path maps a fractional zero offset to UTC.
    let micros = if hours == 0 && minutes == 0 && seconds == 0 {
        0
    } else {
        micros
    };
    Some(((hours * 60 + minutes) * 60 + seconds) * 1_000_000 + micros)
}

fn parse_iso_time(value: &str) -> Option<NaiveTime> {
    let (hours, minutes, seconds, micros) = parse_iso_components(value)?;
    NaiveTime::from_hms_micro_opt(
        u32::try_from(hours).ok()?,
        u32::try_from(minutes).ok()?,
        u32::try_from(seconds).ok()?,
        u32::try_from(micros).ok()?,
    )
}

/// Parse an ISO time or offset component. Fractions are fractional seconds,
/// even when the minute/second fields are omitted, and Python truncates after
/// microsecond precision.
fn parse_iso_components(value: &str) -> Option<(i64, i64, i64, i64)> {
    let (whole, fraction) = value
        .find(['.', ','])
        .map(|index| (&value[..index], Some(&value[index + 1..])))
        .unwrap_or((value, None));
    let micros = if let Some(fraction) = fraction {
        if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let digits = fraction.get(..fraction.len().min(6))?.parse::<i64>().ok()?;
        digits * 10_i64.pow((6 - fraction.len().min(6)) as u32)
    } else {
        0
    };
    let parts: Vec<&str> = if whole.contains(':') {
        whole.split(':').collect()
    } else {
        match whole.len() {
            2 => vec![whole],
            4 => vec![&whole[..2], &whole[2..]],
            6 => vec![&whole[..2], &whole[2..4], &whole[4..]],
            _ => return None,
        }
    };
    if parts.is_empty()
        || parts.len() > 3
        || parts
            .iter()
            .any(|part| part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let parse_part = |index: usize| -> Option<i64> {
        parts.get(index).map_or(Some(0), |part| part.parse().ok())
    };
    let hours = parse_part(0)?;
    let minutes = parse_part(1)?;
    let seconds = parse_part(2)?;
    if hours >= 24 || minutes >= 60 || seconds >= 60 {
        return None;
    }
    Some((hours, minutes, seconds, micros))
}

/// Return a finite JSON number, rejecting booleans and strings.
pub fn optional_float(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let number = value.as_number()?.as_f64()?;
    number.is_finite().then_some(number)
}

/// Return an integral JSON number that fits in `i64`.
///
/// Python's integer type is unbounded; Rust domain durations use `i64`. Values
/// outside that range remain available to the Python compatibility fallback.
pub fn optional_i64(value: Option<&Value>) -> Result<Option<i64>, NumericError> {
    let Some(number) = value.and_then(Value::as_number) else {
        return Ok(None);
    };
    let Some(number) = number.as_f64() else {
        return Ok(None);
    };
    if !number.is_finite() || number.fract() != 0.0 {
        return Ok(None);
    }
    if number < i64::MIN as f64 || number >= -(i64::MIN as f64) {
        return Err(NumericError::Overflow);
    }
    Ok(Some(number as i64))
}

/// Pace forecast for a quota window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pace {
    pub stage: String,
    pub delta_percent: Option<f64>,
    pub expected_used_percent: Option<f64>,
    pub will_last_to_reset: bool,
    pub eta_seconds: Option<f64>,
    pub run_out_probability: Option<f64>,
    pub summary: Option<String>,
}

impl Pace {
    pub fn in_deficit(&self) -> bool {
        Self::stage_is_deficit(&self.stage)
    }

    pub fn stage_is_deficit(stage: &str) -> bool {
        matches!(stage, "slightlyAhead" | "ahead" | "farAhead")
    }

    pub fn in_reserve(&self) -> bool {
        Self::stage_is_reserve(&self.stage)
    }

    pub fn stage_is_reserve(stage: &str) -> bool {
        matches!(stage, "slightlyBehind" | "behind" | "farBehind")
    }

    pub fn stage_label(&self) -> &str {
        Self::label_for_stage(&self.stage)
    }

    pub fn label_for_stage(stage: &str) -> &str {
        match stage {
            "onTrack" => "On pace",
            "slightlyAhead" | "ahead" => "In deficit",
            "farAhead" => "Well in deficit",
            "slightlyBehind" | "behind" => "In reserve",
            "farBehind" => "Well in reserve",
            other => other,
        }
    }
}

/// Normalize a provider pace object when its dynamic fields match the typed
/// Rust contract. Unsupported field shapes are left for the Python fallback.
pub fn pace_from_value(value: &Value) -> Option<Pace> {
    let object = value.as_object()?;
    let stage = object.get("stage")?.as_str()?.to_owned();
    if stage.is_empty() {
        return None;
    }
    for key in [
        "deltaPercent",
        "expectedUsedPercent",
        "etaSeconds",
        "runOutProbability",
    ] {
        if let Some(raw) = object.get(key) {
            if !raw.is_null() && optional_float(Some(raw)).is_none() {
                return None;
            }
        }
    }
    let summary = match object.get("summary") {
        Some(Value::String(summary)) => Some(summary.clone()),
        None | Some(Value::Null) => None,
        _ => return None,
    };
    Some(Pace {
        stage,
        delta_percent: optional_float(object.get("deltaPercent")),
        expected_used_percent: optional_float(object.get("expectedUsedPercent")),
        will_last_to_reset: object
            .get("willLastToReset")
            .map(json_truthy)
            .unwrap_or(true),
        eta_seconds: optional_float(object.get("etaSeconds")),
        run_out_probability: optional_float(object.get("runOutProbability")),
        summary,
    })
}

/// Provider cost/limit data. A zero or negative limit is not a usable cap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CostInfo {
    pub used: f64,
    pub limit: f64,
    pub currency: String,
    pub period: Option<String>,
    pub balance: Option<f64>,
    pub personal_used: Option<f64>,
    pub resets_at: Option<DateTime<Utc>>,
}

impl CostInfo {
    pub fn has_limit(&self) -> bool {
        Self::limit_is_usable(self.limit)
    }

    pub fn limit_is_usable(limit: f64) -> bool {
        limit > 0.0
    }

    pub fn used_percent(&self) -> f64 {
        Self::percent_used(self.used, self.limit)
    }

    pub fn percent_used(used: f64, limit: f64) -> f64 {
        if !Self::limit_is_usable(limit) {
            return 0.0;
        }
        let percent = used / limit * 100.0;
        if percent.is_nan() || percent > 100.0 {
            100.0
        } else if percent < 0.0 {
            0.0
        } else {
            percent
        }
    }
}

/// Normalize one CLI ``providerCost`` envelope into a typed cost snapshot.
///
/// Python's float conversion tolerates non-numeric values by falling back to
/// 0.0; Rust's optional_float rejects them, so callers should use the Python
/// fallback when this returns None.
pub fn cost_from_value(value: &Value) -> Option<CostInfo> {
    let object = value.as_object()?;
    let used = optional_float(object.get("used")).unwrap_or(0.0);
    let limit = optional_float(object.get("limit")).unwrap_or(0.0);
    let currency = object
        .get("currencyCode")
        .or_else(|| object.get("currency"))
        .and_then(Value::as_str)
        .unwrap_or("USD")
        .to_owned();
    let period = object
        .get("period")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let balance = optional_float(object.get("balance"));
    let personal_used = optional_float(object.get("personalUsed"));
    let resets_at = object
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(|value| parse_timestamp(Some(value)));

    Some(CostInfo {
        used,
        limit,
        currency,
        period,
        balance,
        personal_used,
        resets_at,
    })
}

/// Normalize one detail row from a CLI ``providerCost`` details section.
///
/// Matches Python's ``DetailRow`` construction: label/value are coerced to
/// strings, used_percent comes from ``progress.usedPercent`` (rejected when
/// non-numeric), and severity defaults to ``"normal"``.
pub fn detail_row_from_value(value: &Value) -> Option<DetailRow> {
    let object = value.as_object()?;
    let label = object
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let value_str = object
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let secondary_value = object
        .get("secondaryValue")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let progress = object.get("progress").and_then(Value::as_object);
    let used_percent = progress
        .and_then(|p| p.get("usedPercent"))
        .and_then(|v| optional_float(Some(v)));
    let severity = object
        .get("severity")
        .and_then(Value::as_str)
        .unwrap_or("normal")
        .to_owned();

    Some(DetailRow {
        label,
        value: value_str,
        secondary_value,
        used_percent,
        severity,
    })
}

/// Normalize one detail section (rows + optional chart) from CLI payload.
///
/// Matches Python's section construction: up to 24 rows per section, chart
/// points truncated to 120.
pub fn detail_section_from_value(value: &Value) -> Option<DetailSection> {
    let object = value.as_object()?;
    let title = object
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut rows: Vec<DetailRow> = Vec::new();
    if let Some(raw_rows) = object.get("rows").and_then(Value::as_array) {
        for raw_row in raw_rows.iter().take(24) {
            if let Some(row) = detail_row_from_value(raw_row) {
                rows.push(row);
            }
        }
    }

    let chart = object.get("chart").and_then(detail_chart_from_value);

    Some(DetailSection { title, rows, chart })
}

/// Normalize a detail chart from CLI payload.
///
/// Chart points are truncated to 120 entries; non-numeric point values fall
/// back to 0.0 (matching Python's ``float(value)`` coercion).
pub fn detail_chart_from_value(value: &Value) -> Option<DetailChart> {
    let object = value.as_object()?;
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("bars")
        .to_owned();
    let title = object
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let unit = object
        .get("unit")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut points: Vec<(String, f64)> = Vec::new();
    if let Some(raw_points) = object.get("points").and_then(Value::as_array) {
        for raw_point in raw_points.iter().take(120) {
            let point_obj = raw_point.as_object()?;
            let label = point_obj
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let point_value = point_obj
                .get("value")
                .and_then(|v| optional_float(Some(v)))
                .unwrap_or(0.0);
            points.push((label, point_value));
        }
    }

    Some(DetailChart {
        kind,
        title,
        unit,
        points,
    })
}

/// Chart attached to a provider detail section.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DetailChart {
    pub kind: String,
    pub title: Option<String>,
    pub unit: Option<String>,
    pub points: Vec<(String, f64)>,
}

impl DetailChart {
    pub fn peak(&self) -> f64 {
        Self::peak_for(&self.points)
    }

    pub fn peak_for(points: &[(String, f64)]) -> f64 {
        python_max(points.iter().map(|(_, value)| *value), 0.0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreditEvent {
    pub id: String,
    pub date: String,
    pub service: String,
    pub used: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DetailRow {
    pub label: String,
    pub value: String,
    pub secondary_value: Option<String>,
    pub used_percent: Option<f64>,
    pub severity: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DetailSection {
    pub title: Option<String>,
    pub rows: Vec<DetailRow>,
    pub chart: Option<DetailChart>,
}

/// Aggregate context fields from a provider payload: credits, status, errors,
/// plan, and reset credits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderContext {
    pub credits_remaining: Option<f64>,
    pub credits_available: bool,
    pub credit_events: Vec<CreditEvent>,
    pub reset_credits_available: i64,
    pub status_level: Option<String>,
    pub status_description: Option<String>,
    pub error: Option<String>,
    pub plan: Option<String>,
}

/// Normalize provider context fields (credits, status, error, plan) from a CLI
/// payload.
///
/// Matches Python's ``provider_usage_from_payload`` context assembly: credits
/// remaining/available/events from ``credits``, reset credits available from
/// ``codexResetCredits``, status indicator/description from ``status``, error
/// message from ``error``, and plan from payload/identity/login method.
pub fn provider_context_from_value(payload: &Value) -> Option<ProviderContext> {
    let object = payload.as_object()?;

    let credits = object
        .get("credits")
        .or_else(|| {
            object
                .get("usage")
                .and_then(Value::as_object)
                .and_then(|u| u.get("credits"))
        })
        .and_then(Value::as_object);
    let credits_remaining = credits
        .and_then(|c| c.get("remaining"))
        .and_then(|v| optional_float(Some(v)));
    let credits_available = credits
        .and_then(|c| c.get("creditsAvailable"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut credit_events: Vec<CreditEvent> = Vec::new();
    if let Some(raw_events) = credits
        .and_then(|c| c.get("events"))
        .and_then(Value::as_array)
    {
        for raw_event in raw_events.iter() {
            let event_obj = raw_event.as_object()?;
            let used = event_obj
                .get("creditsUsed")
                .and_then(|v| optional_float(Some(v)))
                .unwrap_or(0.0);
            credit_events.push(CreditEvent {
                id: event_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                date: event_obj
                    .get("date")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                service: event_obj
                    .get("service")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                used,
            });
        }
    }

    let reset_credits = object
        .get("usage")
        .and_then(Value::as_object)
        .and_then(|u| u.get("codexResetCredits").and_then(Value::as_object));
    let reset_credits_available = reset_credits
        .and_then(|c| c.get("availableCount"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let status = object
        .get("status")
        .or_else(|| {
            object
                .get("usage")
                .and_then(Value::as_object)
                .and_then(|u| u.get("status"))
        })
        .and_then(Value::as_object);
    let status_level = status.and_then(|s| {
        s.get("indicator")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let status_description = status.and_then(|s| {
        s.get("description")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });

    let error = object
        .get("error")
        .or_else(|| {
            object
                .get("usage")
                .and_then(Value::as_object)
                .and_then(|u| u.get("error"))
        })
        .and_then(Value::as_object)
        .and_then(|e| e.get("message").and_then(Value::as_str).map(str::to_owned));

    let plan = provider_plan_from_value(object);

    Some(ProviderContext {
        credits_remaining,
        credits_available,
        credit_events,
        reset_credits_available,
        status_level,
        status_description,
        error,
        plan,
    })
}

/// Extract the plan from a provider payload, matching Python's ``_plan_from``:
/// checks ``plan``/``subscriptionPlan`` at top level, then ``identity.plan``,
/// then derives from ``loginMethod``.
pub fn provider_plan_from_value(object: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["plan", "subscriptionPlan"] {
        if let Some(Value::String(value)) = object.get(key) {
            if !value.is_empty() {
                return Some(value.clone());
            }
        }
    }
    if let Some(identity) = object
        .get("usage")
        .and_then(Value::as_object)
        .and_then(|u| u.get("identity").and_then(Value::as_object))
    {
        if let Some(Value::String(value)) = identity.get("plan") {
            if !value.is_empty() {
                return Some(value.clone());
            }
        }
        if let Some(Value::String(login)) = identity.get("loginMethod") {
            if !login.is_empty() && login != "oauth" && login != "apiKey" && login != "cookie" {
                return Some(
                    login
                        .chars()
                        .next()
                        .map(|c| c.to_uppercase().collect::<String>() + &login[1..])
                        .unwrap_or_default(),
                );
            }
        }
    }
    None
}

/// Normalize one agent session from CLI payload.
///
/// Matches Python's AgentSession construction with field coercions:
/// id/provider/state/project_name/cwd/host coerced to strings, pid coerced to
/// int, started_at/last_activity_at parsed as timestamps.
pub fn agent_session_from_value(value: &Value) -> Option<AgentSession> {
    let object = value.as_object()?;
    Some(AgentSession {
        id: object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        provider: object
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        state: object
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        project_name: object
            .get("projectName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        cwd: object
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        pid: object.get("pid").and_then(Value::as_i64).unwrap_or(0),
        started_at: object
            .get("startedAt")
            .and_then(Value::as_str)
            .and_then(|v| parse_timestamp(Some(v))),
        last_activity_at: object
            .get("lastActivityAt")
            .and_then(Value::as_str)
            .and_then(|v| parse_timestamp(Some(v))),
        host: object
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

/// Normalize and sort multiple agent session payloads.
///
/// Matches Python's agent_sessions_from_payloads: sessions are sorted with
/// running sessions first, then by last_activity_at.
pub fn agent_sessions_from_value(values: &Value) -> Option<Vec<AgentSession>> {
    let array = values.as_array()?;
    let mut sessions: Vec<AgentSession> = Vec::new();
    for raw in array.iter() {
        if let Some(session) = agent_session_from_value(raw) {
            sessions.push(session);
        }
    }
    sessions.sort_by(|a, b| {
        let a_running = a.is_running();
        let b_running = b.is_running();
        match (a_running, b_running) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => {
                let a_time = a
                    .last_activity_at
                    .unwrap_or_else(|| Utc.timestamp_opt(0, 0).single().unwrap());
                let b_time = b
                    .last_activity_at
                    .unwrap_or_else(|| Utc.timestamp_opt(0, 0).single().unwrap());
                b_time.cmp(&a_time)
            }
        }
    });
    Some(sessions)
}

/// A running or recent coding-agent session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSession {
    pub id: String,
    pub provider: String,
    pub state: String,
    pub project_name: String,
    pub cwd: String,
    pub pid: i64,
    pub started_at: Option<DateTime<Utc>>,
    pub last_activity_at: Option<DateTime<Utc>>,
    pub host: String,
}

impl AgentSession {
    pub fn is_running(&self) -> bool {
        Self::state_is_running(&self.state)
    }

    pub fn state_is_running(state: &str) -> bool {
        matches!(state.to_lowercase().as_str(), "running" | "active" | "live")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpendProvider {
    pub provider: String,
    #[serde(default = "default_spend_currency")]
    pub currency: String,
    pub cost: f64,
    pub tokens: i64,
    pub tokens_known: bool,
    pub tokens_partial: bool,
    pub session_tokens: i64,
    pub session_tokens_known: bool,
    pub session_tokens_partial: bool,
    pub daily: Vec<Value>,
    pub projects: Vec<Value>,
    pub priced: bool,
    pub provenance: String,
    pub cost_known: bool,
}

fn default_spend_currency() -> String {
    "USD".to_owned()
}

/// Monetary totals for one CLI report currency. Cost fields are never added
/// across these records; callers can convert each currency explicitly.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendCurrencyTotal {
    pub currency: String,
    pub total_cost: f64,
    pub cost_known: bool,
    pub cost_partial: bool,
    pub session_cost: f64,
    pub session_cost_known: bool,
    pub session_cost_partial: bool,
    pub last30_cost: f64,
    pub last30_cost_known: bool,
    pub last30_cost_partial: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpendSummary {
    /// Scalar monetary fields are populated only when all usable reports share
    /// one currency. Their known flags are false and this is `MULTI` otherwise.
    pub total_cost: f64,
    pub cost_known: bool,
    pub cost_partial: bool,
    pub currency: String,
    #[serde(default)]
    pub currency_totals: Vec<SpendCurrencyTotal>,
    pub total_tokens: i64,
    pub total_tokens_known: bool,
    pub total_tokens_partial: bool,
    pub coverage: HashMap<String, i64>,
    pub provenance: String,
    pub reporting_period: Option<String>,
    pub history_label: Option<String>,
    pub history_coverage_established: bool,
    pub daily: Vec<Value>,
    pub projects: Vec<Value>,
    pub models: Vec<Value>,
    pub session_cost: f64,
    pub session_cost_known: bool,
    pub session_cost_partial: bool,
    pub session_tokens: i64,
    pub session_tokens_known: bool,
    pub session_tokens_partial: bool,
    pub last30_cost: f64,
    pub last30_cost_known: bool,
    pub last30_cost_partial: bool,
    pub last30_tokens: i64,
    pub last30_tokens_known: bool,
    pub last30_tokens_partial: bool,
    pub incomplete_requests: i64,
    pub error: Option<String>,
    pub providers: Vec<SpendProvider>,
}

fn spend_json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// Match the Python spend parser's `int(value or 0)` fields within the Rust
/// summary's i64 range. CLI counters are normally integer JSON values.
fn spend_int_or_zero(value: Option<&Value>) -> Result<i64, NumericError> {
    match value {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Bool(value)) => Ok(i64::from(*value)),
        Some(Value::Number(value)) => {
            if let Some(integer) = value.as_i64() {
                Ok(integer)
            } else if let Some(unsigned) = value.as_u64().filter(|n| *n <= i64::MAX as u64) {
                Ok(unsigned as i64)
            } else if value.as_u64().is_some() {
                Err(NumericError::Overflow)
            } else {
                let Some(number) = value.as_f64() else {
                    return Ok(0);
                };
                if !number.is_finite() {
                    return Ok(0);
                }
                if number < i64::MIN as f64 || number >= -(i64::MIN as f64) {
                    return Err(NumericError::Overflow);
                }
                Ok(number.trunc() as i64)
            }
        }
        Some(Value::String(value)) if value.is_empty() => Ok(0),
        Some(Value::String(value)) => value.trim().parse::<i64>().map_err(|error| {
            let overflow = matches!(
                error.kind(),
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow
            );
            if overflow {
                NumericError::Overflow
            } else {
                NumericError::Invalid
            }
        }),
        Some(_) => Err(NumericError::Invalid),
    }
}

fn spend_sort_float(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(value)) => value.as_f64().unwrap_or(0.0),
        Some(Value::String(value)) if !value.is_empty() => value.parse().unwrap_or(0.0),
        Some(Value::Bool(value)) => f64::from(u8::from(*value)),
        _ => 0.0,
    }
}

/// Aggregate spend payloads from ``codexbar cost`` into a single summary.
///
/// Matches Python's ``spend_from_payloads``: top-level totals take precedence
/// over nested ``totals`` (never double-counted), unknown costs stay
/// distinguishable from known zero, and providers without tokens or known
/// cost are dropped after aggregation. Each CLI report carries its own
/// `currencyCode`; absent codes default to USD, and money is not added across
/// currencies.
pub fn spend_from_payloads(payloads: &Value) -> Result<SpendSummary, NumericError> {
    let mut currency_totals = BTreeMap::<String, SpendCurrencyTotal>::new();
    let mut summary = SpendSummary {
        total_cost: 0.0,
        cost_known: false,
        cost_partial: false,
        currency: "USD".to_owned(),
        currency_totals: Vec::new(),
        total_tokens: 0,
        total_tokens_known: false,
        total_tokens_partial: false,
        coverage: HashMap::new(),
        provenance: "unknown".to_owned(),
        reporting_period: None,
        history_label: None,
        history_coverage_established: true,
        daily: Vec::new(),
        projects: Vec::new(),
        models: Vec::new(),
        session_cost: 0.0,
        session_cost_known: false,
        session_cost_partial: false,
        session_tokens: 0,
        session_tokens_known: false,
        session_tokens_partial: false,
        last30_cost: 0.0,
        last30_cost_known: false,
        last30_cost_partial: false,
        last30_tokens: 0,
        last30_tokens_known: false,
        last30_tokens_partial: false,
        incomplete_requests: 0,
        error: None,
        providers: Vec::new(),
    };

    let array = match payloads.as_array() {
        Some(array) => array,
        None => return Ok(summary),
    };

    for payload in array {
        let object = match payload.as_object() {
            Some(object) => object,
            None => continue,
        };

        let mut entry = SpendProvider {
            provider: object
                .get("provider")
                .and_then(Value::as_str)
                .filter(|provider| !provider.is_empty())
                .unwrap_or("unknown")
                .to_owned(),
            currency: "USD".to_owned(),
            cost: 0.0,
            tokens: 0,
            tokens_known: false,
            tokens_partial: false,
            session_tokens: 0,
            session_tokens_known: false,
            session_tokens_partial: false,
            daily: Vec::new(),
            projects: Vec::new(),
            priced: true,
            provenance: String::new(),
            cost_known: false,
        };

        // A failing cost scan sets the error and skips the rest of this payload.
        if object.get("error").is_some_and(spend_json_truthy) {
            let error = object.get("error").map(|e| {
                if e.is_object() {
                    e.get("message")
                        .map(|message| match message {
                            Value::Null => "None".to_owned(),
                            Value::Bool(true) => "True".to_owned(),
                            Value::Bool(false) => "False".to_owned(),
                            Value::String(message) => message.clone(),
                            message => message.to_string(),
                        })
                        .unwrap_or_else(|| "None".to_owned())
                } else {
                    match e {
                        Value::Bool(true) => "True".to_owned(),
                        Value::Bool(false) => "False".to_owned(),
                        Value::String(message) => message.clone(),
                        message => message.to_string(),
                    }
                }
            });
            summary.error = error;
            continue;
        }

        let currency = object
            .get("currencyCode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|currency| !currency.is_empty())
            .map(str::to_ascii_uppercase)
            .unwrap_or_else(default_spend_currency);
        entry.currency = currency.clone();
        let currency_total =
            currency_totals
                .entry(currency.clone())
                .or_insert_with(|| SpendCurrencyTotal {
                    currency: currency.clone(),
                    ..SpendCurrencyTotal::default()
                });

        entry.provenance = object
            .get("provenance")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if let Some(prov) = object
            .get("provenance")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            summary.provenance = prov.to_owned();
        }

        let totals_obj = object.get("totals").and_then(Value::as_object);

        let coverage_obj = object
            .get("coverage")
            .and_then(Value::as_object)
            .or_else(|| {
                totals_obj
                    .as_ref()
                    .and_then(|m| m.get("coverage"))
                    .and_then(Value::as_object)
            });
        if let Some(coverage) = coverage_obj {
            for (key, value) in coverage {
                let count = spend_int_or_zero(Some(value))?;
                let total = summary.coverage.entry(key.clone()).or_insert(0);
                *total = total.checked_add(count).ok_or(NumericError::Overflow)?;
            }
        }

        if let Some(period) = object
            .get("reportingPeriod")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if summary.reporting_period.is_none() {
                summary.reporting_period = Some(period.to_owned());
            }
        }
        if let Some(label) = object
            .get("historyLabel")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if summary.history_label.is_none() {
                summary.history_label = Some(label.to_owned());
            }
        }
        let payload_history_coverage_established = object
            .get("historyCoverageIsEstablished")
            .and_then(Value::as_bool)
            != Some(false);
        if !payload_history_coverage_established {
            summary.history_coverage_established = false;
        }

        // Choose one representation of totals per provider; never sum two views.
        let raw_cost = object
            .get("totalCost")
            .or_else(|| totals_obj.as_ref().and_then(|m| m.get("totalCost")));
        if let Some(cost) = optional_float(raw_cost) {
            summary.total_cost += cost;
            summary.cost_known = true;
            currency_total.total_cost += cost;
            currency_total.cost_known = true;
            entry.cost = cost;
            entry.cost_known = true;
        } else {
            currency_total.cost_partial = true;
        }

        let raw_tokens = object
            .get("totalTokens")
            .or_else(|| totals_obj.as_ref().and_then(|m| m.get("totalTokens")));
        if let Some(tokens) = optional_i64(raw_tokens)? {
            summary.total_tokens = summary
                .total_tokens
                .checked_add(tokens)
                .ok_or(NumericError::Overflow)?;
            summary.total_tokens_known = true;
            entry.tokens = tokens;
            entry.tokens_known = true;
        } else {
            summary.total_tokens_partial = true;
            entry.tokens_partial = true;
        }

        if let Some(session_cost) = optional_float(object.get("sessionCostUSD")) {
            summary.session_cost += session_cost;
            summary.session_cost_known = true;
            currency_total.session_cost += session_cost;
            currency_total.session_cost_known = true;
        } else {
            summary.session_cost_partial = true;
            currency_total.session_cost_partial = true;
        }
        let session_tokens = optional_i64(object.get("sessionTokens"))?;
        if let Some(session_tokens) = session_tokens {
            summary.session_tokens_known = true;
            entry.session_tokens_known = true;
            summary.session_tokens = summary
                .session_tokens
                .checked_add(session_tokens)
                .ok_or(NumericError::Overflow)?;
            entry.session_tokens = entry
                .session_tokens
                .checked_add(session_tokens)
                .ok_or(NumericError::Overflow)?;
        } else {
            summary.session_tokens_partial = true;
            entry.session_tokens_partial = true;
        }

        if let Some(last30_cost) = optional_float(object.get("last30DaysCostUSD")) {
            summary.last30_cost += last30_cost;
            summary.last30_cost_known = true;
            currency_total.last30_cost += last30_cost;
            currency_total.last30_cost_known = true;
        } else {
            summary.last30_cost_partial = true;
            currency_total.last30_cost_partial = true;
        }
        if let Some(last30_tokens) = optional_i64(object.get("last30DaysTokens"))? {
            summary.last30_tokens_known = true;
            summary.last30_tokens = summary
                .last30_tokens
                .checked_add(last30_tokens)
                .ok_or(NumericError::Overflow)?;
        } else {
            summary.last30_tokens_partial = true;
        }

        let payload_incomplete = object.get("incompleteRequestCount");
        let payload_incomplete_count = spend_int_or_zero(payload_incomplete)?;
        summary.incomplete_requests = summary
            .incomplete_requests
            .checked_add(payload_incomplete_count)
            .ok_or(NumericError::Overflow)?;

        if let Some(prov) = totals_obj
            .as_ref()
            .and_then(|m| m.get("provenance"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            summary.provenance = prov.to_owned();
        }
        entry.priced = entry.cost_known;

        let unpriced =
            coverage_obj.is_some_and(|m| m.get("unpriced").is_some_and(spend_json_truthy));
        let unmetered =
            coverage_obj.is_some_and(|m| m.get("unmetered").is_some_and(spend_json_truthy));
        let incomplete_truthy = payload_incomplete.is_some_and(spend_json_truthy)
            || totals_obj
                .as_ref()
                .and_then(|m| m.get("incompleteRequestCount"))
                .is_some_and(spend_json_truthy);

        summary.cost_partial |= !entry.cost_known
            || !summary.history_coverage_established
            || unpriced
            || unmetered
            || incomplete_truthy;
        currency_total.cost_partial |= !entry.cost_known
            || !payload_history_coverage_established
            || unpriced
            || unmetered
            || incomplete_truthy;

        if payload_incomplete.is_none() {
            let totals_incomplete = spend_int_or_zero(
                totals_obj
                    .as_ref()
                    .and_then(|m| m.get("incompleteRequestCount")),
            )?;
            summary.incomplete_requests = summary
                .incomplete_requests
                .checked_add(totals_incomplete)
                .ok_or(NumericError::Overflow)?;
        }

        if let Some(days) = object.get("daily").and_then(Value::as_array) {
            for day in days {
                if let Some(day_obj) = day.as_object() {
                    let day = spend_row_with_currency(&Value::Object(day_obj.clone()), &currency);
                    summary.daily.push(day.clone());
                    entry.daily.push(day);
                    if let Some(models) = day_obj.get("modelBreakdowns").and_then(Value::as_array) {
                        for model in models {
                            if model.is_object() {
                                summary
                                    .models
                                    .push(spend_row_with_currency(model, &currency));
                            }
                        }
                    }
                }
            }
        }
        if let Some(projects) = object.get("projects").and_then(Value::as_array) {
            for project in projects {
                if let Some(project_obj) = project.as_object() {
                    let project =
                        spend_row_with_currency(&Value::Object(project_obj.clone()), &currency);
                    summary.projects.push(project.clone());
                    entry.projects.push(project);
                }
            }
        }
        if let Some(models) = object.get("models").and_then(Value::as_array) {
            for model in models {
                if model.is_object() {
                    summary
                        .models
                        .push(spend_row_with_currency(model, &currency));
                }
            }
        }

        summary.providers.push(entry);
    }

    summary.cost_partial |= summary.error.is_some();
    summary.currency_totals = currency_totals.into_values().collect();
    if let Some(currency_total) = summary.currency_totals.first() {
        if summary.currency_totals.len() == 1 {
            summary.currency.clone_from(&currency_total.currency);
            summary.total_cost = currency_total.total_cost;
            summary.cost_known = currency_total.cost_known;
            summary.cost_partial = currency_total.cost_partial || summary.error.is_some();
            summary.session_cost = currency_total.session_cost;
            summary.session_cost_known = currency_total.session_cost_known;
            summary.session_cost_partial = currency_total.session_cost_partial;
            summary.last30_cost = currency_total.last30_cost;
            summary.last30_cost_known = currency_total.last30_cost_known;
            summary.last30_cost_partial = currency_total.last30_cost_partial;
        } else {
            summary.currency = "MULTI".to_owned();
            summary.total_cost = 0.0;
            summary.cost_known = false;
            summary.session_cost = 0.0;
            summary.session_cost_known = false;
            summary.last30_cost = 0.0;
            summary.last30_cost_known = false;
        }
    }
    summary.providers.retain(|p| p.tokens != 0 || p.cost_known);
    let mixed_currency = summary.currency_totals.len() > 1;
    summary.providers.sort_by(|a, b| {
        let currency_order = if mixed_currency {
            a.currency.cmp(&b.currency)
        } else {
            std::cmp::Ordering::Equal
        };
        currency_order
            .then_with(|| {
                b.cost
                    .partial_cmp(&a.cost)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.tokens.cmp(&a.tokens))
    });
    summary.daily.sort_by(|a, b| {
        let a_date = a.get("date").and_then(Value::as_str).unwrap_or("");
        let b_date = b.get("date").and_then(Value::as_str).unwrap_or("");
        a_date.cmp(b_date)
    });
    summary.projects.sort_by(|a, b| {
        let currency_order = if mixed_currency {
            a.get("currencyCode")
                .and_then(Value::as_str)
                .cmp(&b.get("currencyCode").and_then(Value::as_str))
        } else {
            std::cmp::Ordering::Equal
        };
        let a_cost = spend_sort_float(a.get("totalCost").filter(|v| spend_json_truthy(v)));
        let b_cost = spend_sort_float(b.get("totalCost").filter(|v| spend_json_truthy(v)));
        currency_order.then_with(|| {
            b_cost
                .partial_cmp(&a_cost)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    summary.models.sort_by(|a, b| {
        let currency_order = if mixed_currency {
            a.get("currencyCode")
                .and_then(Value::as_str)
                .cmp(&b.get("currencyCode").and_then(Value::as_str))
        } else {
            std::cmp::Ordering::Equal
        };
        let a_cost = spend_sort_float(
            a.get("cost")
                .filter(|v| spend_json_truthy(v))
                .or_else(|| a.get("totalCost").filter(|v| spend_json_truthy(v))),
        );
        let b_cost = spend_sort_float(
            b.get("cost")
                .filter(|v| spend_json_truthy(v))
                .or_else(|| b.get("totalCost").filter(|v| spend_json_truthy(v))),
        );
        currency_order.then_with(|| {
            b_cost
                .partial_cmp(&a_cost)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });

    Ok(summary)
}

fn spend_row_with_currency(value: &Value, currency: &str) -> Value {
    let mut row = value.clone();
    let Some(object) = row.as_object_mut() else {
        return row;
    };
    if object
        .get("currencyCode")
        .is_none_or(|value| value.is_null())
    {
        object.insert(
            "currencyCode".to_owned(),
            Value::String(currency.to_owned()),
        );
    }
    if let Some(models) = object
        .get_mut("modelBreakdowns")
        .and_then(Value::as_array_mut)
    {
        for model in models {
            if let Some(model) = model.as_object_mut() {
                if model
                    .get("currencyCode")
                    .is_none_or(|value| value.is_null())
                {
                    model.insert(
                        "currencyCode".to_owned(),
                        Value::String(currency.to_owned()),
                    );
                }
            }
        }
    }
    row
}

/// Aggregate provider data consumed by dashboard and tray presentation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub provider_id: String,
    pub display_name: String,
    pub source: Option<String>,
    pub version: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub account_email: Option<String>,
    pub plan: Option<String>,
    pub login_method: Option<String>,
    pub windows: Vec<RateWindow>,
    pub pace: HashMap<String, Pace>,
    pub credits_remaining: Option<f64>,
    pub credits_unit: String,
    pub credits_available: bool,
    pub cost: Option<CostInfo>,
    pub status_level: Option<String>,
    pub status_description: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ProviderWarning>,
    pub details: Vec<DetailSection>,
    pub reset_credits_available: i64,
    pub reset_credits: Vec<Value>,
    pub credit_events: Vec<CreditEvent>,
    pub accounts: Vec<String>,
    pub selected_account: Option<String>,
    pub accent_color: String,
    pub raw: Value,
}

/// Stable, allowlisted provider warning code. The code is data only; renderers
/// must map it to fixed text and must never display provider-supplied strings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderWarning(pub String);

impl ProviderWarning {
    pub const CLAUDE_MODEL_BREAKDOWN_UNAVAILABLE: &'static str = "model-breakdown-unavailable";

    pub fn safe_text(&self) -> Option<&'static str> {
        match self.0.as_str() {
            Self::CLAUDE_MODEL_BREAKDOWN_UNAVAILABLE => {
                Some("Some Claude models could not be identified.")
            }
            _ => None,
        }
    }
}

const CLAUDE_MODEL_BREAKDOWN_ROW_ID: &str = "claude-model-breakdown";

/// Remove the exact Claude diagnostic row before retaining or rendering a
/// normalized payload. Other provider details remain untouched.
fn sanitize_claude_model_breakdown(payload: &mut Value) -> bool {
    let Some(object) = payload.as_object_mut() else {
        return false;
    };
    if object.get("provider").and_then(Value::as_str) != Some("claude") {
        return false;
    }
    let Some(details) = object
        .get_mut("usage")
        .and_then(Value::as_object_mut)
        .and_then(|usage| usage.get_mut("details"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut found = false;
    for section in details.iter_mut() {
        if let Some(rows) = section
            .as_object_mut()
            .and_then(|section| section.get_mut("rows"))
            .and_then(Value::as_array_mut)
        {
            rows.retain(|row| {
                let targeted =
                    row.get("id").and_then(Value::as_str) == Some(CLAUDE_MODEL_BREAKDOWN_ROW_ID);
                found |= targeted;
                !targeted
            });
        }
    }
    found
}

impl ProviderUsage {
    pub fn has_error(&self) -> bool {
        Self::error_is_present(self.error.as_deref())
    }

    pub fn error_is_present(error: Option<&str>) -> bool {
        error.is_some_and(|error| !error.is_empty())
    }

    pub fn primary_window(&self) -> Option<&RateWindow> {
        self.windows.first()
    }

    pub fn max_used_percent(&self) -> f64 {
        Self::max_used_from(self.windows.iter().map(|window| window.used_percent))
    }

    pub fn max_used_from(values: impl IntoIterator<Item = f64>) -> f64 {
        python_max(values, 0.0)
    }

    pub fn window(&self, key: &str) -> Option<&RateWindow> {
        self.windows.iter().find(|window| window.key == key)
    }

    pub fn pace_for(&self, window: &RateWindow) -> Option<&Pace> {
        self.pace.get(&window.key)
    }

    pub fn subtitle(&self) -> String {
        Self::subtitle_for(self.plan.as_deref(), self.account_email.as_deref())
    }

    pub fn subtitle_for(plan: Option<&str>, account_email: Option<&str>) -> String {
        [plan, account_email]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Normalize one complete CLI provider envelope into the owned domain DTO
/// consumed by the refresh controller. This composes the B02 field parsers so
/// the backend does not need Python to assemble provider state.
pub fn provider_usage_from_value(payload: &Value) -> Result<Option<ProviderUsage>, NumericError> {
    if !payload.is_object() {
        return Ok(None);
    }
    let mut sanitized_payload = payload.clone();
    let has_model_warning = sanitize_claude_model_breakdown(&mut sanitized_payload);
    let object = sanitized_payload.as_object().expect("object preserved");
    let provider_id = object
        .get("provider")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned();
    let usage = object.get("usage").and_then(Value::as_object);
    let labels = object.get("rateWindowLabels").and_then(Value::as_object);

    let mut windows = Vec::new();
    for key in ["primary", "secondary", "tertiary"] {
        let Some(raw_window) = usage.and_then(|usage| usage.get(key)) else {
            continue;
        };
        let title = labels
            .and_then(|labels| labels.get(key))
            .and_then(Value::as_str);
        if let Some(window) = rate_window_from_value(raw_window, key, title)? {
            windows.push(window);
        }
    }
    if let Some(extra) = usage
        .and_then(|usage| usage.get("extraRateWindows"))
        .and_then(Value::as_array)
    {
        for item in extra.iter().take(6) {
            if let Some(window) = extra_rate_window_from_value(item)? {
                windows.push(window);
            }
        }
    }

    let mut pace = HashMap::new();
    if let Some(raw_pace) = object.get("pace").and_then(Value::as_object) {
        for key in ["primary", "secondary", "tertiary"] {
            if let Some(parsed) = raw_pace.get(key).and_then(pace_from_value) {
                pace.insert(key.to_owned(), parsed);
            }
        }
    }

    let cost = usage
        .and_then(|usage| usage.get("providerCost"))
        .and_then(Value::as_object)
        .and_then(|cost| cost_from_value(&Value::Object(cost.clone())));
    let context = provider_context_from_value(payload);
    let identity = usage
        .and_then(|usage| usage.get("identity"))
        .and_then(Value::as_object);
    let account_email = identity
        .and_then(|identity| identity.get("accountEmail"))
        .or_else(|| usage.and_then(|usage| usage.get("accountEmail")))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let login_method = identity
        .and_then(|identity| identity.get("loginMethod"))
        .or_else(|| usage.and_then(|usage| usage.get("loginMethod")))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reset_credits_value = usage
        .and_then(|usage| usage.get("codexResetCredits"))
        .and_then(Value::as_object);
    let reset_credits: Vec<Value> = reset_credits_value
        .and_then(|value| value.get("credits"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|credit| {
            credit
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("available")
                == "available"
        })
        .map(|credit| {
            let granted = credit
                .get("grantedAt")
                .or_else(|| credit.get("granted_at"))
                .and_then(Value::as_str)
                .and_then(|value| parse_timestamp(Some(value)));
            let expires = credit
                .get("expiresAt")
                .or_else(|| credit.get("expires_at"))
                .and_then(Value::as_str)
                .and_then(|value| parse_timestamp(Some(value)));
            serde_json::json!({
                "title": credit.get("title").cloned().unwrap_or(Value::Null),
                "granted_at": granted,
                "expires_at": expires,
                "description": credit.get("description").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let details = usage
        .and_then(|usage| usage.get("details"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(detail_section_from_value)
        .collect();

    let context = context.unwrap_or(ProviderContext {
        credits_remaining: None,
        credits_available: false,
        credit_events: Vec::new(),
        reset_credits_available: 0,
        status_level: None,
        status_description: None,
        error: None,
        plan: None,
    });
    Ok(Some(ProviderUsage {
        provider_id: provider_id.clone(),
        display_name: crate::providers::display_name(&provider_id),
        source: object
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_owned),
        version: object
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_owned),
        updated_at: usage
            .and_then(|usage| usage.get("updatedAt"))
            .and_then(Value::as_str)
            .and_then(|value| parse_timestamp(Some(value))),
        account_email,
        plan: context.plan,
        login_method,
        windows,
        pace,
        credits_remaining: context.credits_remaining,
        credits_unit: usage
            .and_then(|usage| usage.get("credits"))
            .and_then(Value::as_object)
            .and_then(|credits| credits.get("unit"))
            .and_then(Value::as_str)
            .unwrap_or("credits")
            .to_owned(),
        credits_available: context.credits_available,
        cost,
        status_level: context.status_level,
        status_description: context.status_description,
        error: context.error,
        details,
        reset_credits_available: context.reset_credits_available,
        reset_credits,
        credit_events: context.credit_events,
        accounts: Vec::new(),
        selected_account: None,
        accent_color: crate::providers::accent_color(&provider_id).to_owned(),
        warnings: has_model_warning
            .then(|| {
                ProviderWarning(ProviderWarning::CLAUDE_MODEL_BREAKDOWN_UNAVAILABLE.to_owned())
            })
            .into_iter()
            .collect(),
        raw: sanitized_payload,
    }))
}

/// Normalize one standard CLI window envelope into a typed quota window.
/// Additional-window semantics are handled by the provider normalizer.
pub fn rate_window_from_value(
    payload: &Value,
    key: &str,
    title: Option<&str>,
) -> Result<Option<RateWindow>, NumericError> {
    let Some(object) = payload.as_object() else {
        return Ok(None);
    };
    let used_percent = optional_float(object.get("usedPercent"));
    let raw_title = title.filter(|value| !value.is_empty());
    let normalized_title = raw_title.map(str::to_owned).unwrap_or_else(|| {
        let lower = key.to_lowercase();
        let mut chars = lower.chars();
        chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect())
            .unwrap_or_default()
    });
    Ok(Some(RateWindow {
        key: key.to_owned(),
        title: normalized_title,
        used_percent: used_percent.unwrap_or(0.0),
        resets_at: object
            .get("resetsAt")
            .and_then(Value::as_str)
            .and_then(|value| parse_timestamp(Some(value))),
        reset_description: object
            .get("resetDescription")
            .and_then(Value::as_str)
            .map(str::to_owned),
        window_minutes: optional_i64(object.get("windowMinutes"))?,
        next_regen_percent: optional_float(object.get("nextRegenPercent")),
        is_placeholder: object
            .get("isSyntheticPlaceholder")
            .is_some_and(json_truthy),
        quota_limit: optional_float(object.get("quotaLimit")),
        quota_unit: object
            .get("quotaUnit")
            .and_then(Value::as_str)
            .map(str::to_owned),
        usage_known: used_percent.is_some(),
    }))
}

/// Normalize one entry from the CLI's ``extraRateWindows`` array.
///
/// The outer object carries ``id``/``title``/``usageKnown``/``isSyntheticPlaceholder``
/// while the nested ``window`` object carries the rate-window fields.
pub fn extra_rate_window_from_value(item: &Value) -> Result<Option<RateWindow>, NumericError> {
    let Some(object) = item.as_object() else {
        return Ok(None);
    };
    let Some(inner) = object.get("window").and_then(Value::as_object) else {
        return Ok(None);
    };
    let key = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("extra")
        .to_owned();
    let title = object
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| object.get("id").and_then(Value::as_str))
        .unwrap_or("Extra")
        .to_owned();
    let Some(mut rate_window) =
        rate_window_from_value(&Value::Object(inner.clone()), &key, Some(&title))?
    else {
        return Ok(None);
    };
    let usage_known_inner = rate_window.usage_known;
    rate_window.usage_known = match object.get("usageKnown") {
        Some(Value::Bool(false)) => false,
        _ => usage_known_inner,
    };
    Ok(Some(rate_window))
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// Typed quota window. Missing usage is represented by `usage_known = false`
/// rather than conflated with a known zero.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RateWindow {
    pub key: String,
    pub title: String,
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub reset_description: Option<String>,
    pub window_minutes: Option<i64>,
    pub next_regen_percent: Option<f64>,
    pub is_placeholder: bool,
    pub quota_limit: Option<f64>,
    pub quota_unit: Option<String>,
    pub usage_known: bool,
}

impl RateWindow {
    pub fn remaining_percent(&self) -> f64 {
        (100.0 - self.used_percent).max(0.0)
    }

    pub fn duration_label(&self) -> Option<String> {
        let minutes = self.window_minutes?;
        if minutes == 0 {
            return None;
        }
        if minutes % 1_440 == 0 {
            let days = minutes / 1_440;
            return Some(if days > 1 {
                format!("{days}d window")
            } else {
                "24h window".to_owned()
            });
        }
        if minutes % 60 == 0 {
            return Some(format!("{}h window", minutes / 60));
        }
        Some(format!("{minutes}m window"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    #[test]
    fn timestamps_normalize_offsets_naive_values_and_dates_to_utc() {
        assert_eq!(
            parse_timestamp(Some("2026-10-21T14:56:53Z")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 53).single()
        );
        assert_eq!(
            parse_timestamp(Some(" 2026-10-21T16:56:53+02:00 ")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 53).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21 14:56:53.125")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 53)
                .single()
                .map(|time| time + chrono::Duration::milliseconds(125))
        );
        assert_eq!(
            parse_timestamp(Some("20261021T145653")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 53).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21T16:56:53+0200")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 53).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21T16:56:53+02")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 53).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21T16:56:53+02:00:30")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 23).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21T16:56:53,125+02:00:30.5")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 22)
                .single()
                .map(|time| time + chrono::Duration::milliseconds(625))
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21x14:56")),
            Utc.with_ymd_and_hms(2026, 10, 21, 14, 56, 0).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-W43-3")),
            Utc.with_ymd_and_hms(2026, 10, 21, 0, 0, 0).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026W433")),
            Utc.with_ymd_and_hms(2026, 10, 21, 0, 0, 0).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-W43")),
            Utc.with_ymd_and_hms(2026, 10, 19, 0, 0, 0).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026W43")),
            Utc.with_ymd_and_hms(2026, 10, 19, 0, 0, 0).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-W43T12")),
            Utc.with_ymd_and_hms(2026, 10, 19, 12, 0, 0).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21T12:30.123456789")),
            Utc.with_ymd_and_hms(2026, 10, 21, 12, 30, 0)
                .single()
                .map(|time| time + chrono::Duration::microseconds(123_456))
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21T12:30:45+01:30.5")),
            Utc.with_ymd_and_hms(2026, 10, 21, 11, 0, 44)
                .single()
                .map(|time| time + chrono::Duration::milliseconds(500))
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21T12:30:45+00:00:00.5")),
            Utc.with_ymd_and_hms(2026, 10, 21, 12, 30, 45).single()
        );
        assert_eq!(
            parse_timestamp(Some("2026-10-21")),
            Utc.with_ymd_and_hms(2026, 10, 21, 0, 0, 0).single()
        );
        assert_eq!(parse_timestamp(Some("0000-10-21")), None);
        assert_eq!(parse_timestamp(Some("2026-1-21")), None);
        assert_eq!(parse_timestamp(Some("2026-10-21T16:56:53+24:00")), None);
        assert_eq!(parse_timestamp(Some("2026-10-21t16:56:53z")), None);
        assert_eq!(parse_timestamp(None), None);
        assert_eq!(parse_timestamp(Some("  ")), None);
        assert_eq!(parse_timestamp(Some("yesterday")), None);
    }

    #[test]
    fn optional_numbers_reject_booleans_strings_and_non_finite_values() {
        assert_eq!(optional_float(Some(&json!(12))), Some(12.0));
        assert_eq!(optional_float(Some(&json!(12.5))), Some(12.5));
        assert_eq!(optional_float(Some(&json!(true))), None);
        assert_eq!(optional_float(Some(&json!("12.5"))), None);
        assert_eq!(optional_i64(Some(&json!(12.0))), Ok(Some(12)));
        assert_eq!(optional_i64(Some(&json!(12.5))), Ok(None));
        assert_eq!(optional_i64(Some(&json!(true))), Ok(None));
        assert_eq!(
            optional_i64(Some(&json!(i64::MAX))),
            Err(NumericError::Overflow)
        );
        assert_eq!(
            optional_i64(Some(&json!(u64::MAX))),
            Err(NumericError::Overflow)
        );
    }

    fn window(minutes: Option<i64>, used: f64) -> RateWindow {
        RateWindow {
            key: "primary".to_owned(),
            title: "Session".to_owned(),
            used_percent: used,
            resets_at: None,
            reset_description: None,
            window_minutes: minutes,
            next_regen_percent: None,
            is_placeholder: false,
            quota_limit: None,
            quota_unit: None,
            usage_known: true,
        }
    }

    #[test]
    fn pace_properties_and_labels_match_python_contract() {
        let cases = [
            ("onTrack", false, false, "On pace"),
            ("slightlyAhead", true, false, "In deficit"),
            ("ahead", true, false, "In deficit"),
            ("farAhead", true, false, "Well in deficit"),
            ("slightlyBehind", false, true, "In reserve"),
            ("behind", false, true, "In reserve"),
            ("farBehind", false, true, "Well in reserve"),
            ("futureStage", false, false, "futureStage"),
        ];
        for (stage, deficit, reserve, label) in cases {
            let pace = Pace {
                stage: stage.to_owned(),
                delta_percent: None,
                expected_used_percent: None,
                will_last_to_reset: true,
                eta_seconds: None,
                run_out_probability: None,
                summary: None,
            };
            assert_eq!(pace.in_deficit(), deficit);
            assert_eq!(pace.in_reserve(), reserve);
            assert_eq!(pace.stage_label(), label);
        }
    }

    #[test]
    fn pace_payload_normalization_preserves_typed_fields_and_fallback_shapes() {
        let pace = pace_from_value(&json!({
            "stage": "behind",
            "deltaPercent": -12.5,
            "expectedUsedPercent": 45,
            "willLastToReset": 1,
            "etaSeconds": 600,
            "runOutProbability": 0.2,
            "summary": "in reserve"
        }))
        .unwrap();
        assert_eq!(pace.stage, "behind");
        assert_eq!(pace.delta_percent, Some(-12.5));
        assert_eq!(pace.expected_used_percent, Some(45.0));
        assert!(pace.will_last_to_reset);
        assert_eq!(pace.eta_seconds, Some(600.0));
        assert_eq!(pace.run_out_probability, Some(0.2));
        assert_eq!(pace.summary.as_deref(), Some("in reserve"));
        assert!(pace_from_value(&json!({"stage": ""})).is_none());
        assert!(pace_from_value(&json!({"stage": "ahead", "etaSeconds": "unknown"})).is_none());
        assert!(pace_from_value(&json!({"stage": 1})).is_none());
    }

    #[test]
    fn cost_info_limit_and_percent_match_python_contract() {
        let cost = |used, limit| CostInfo {
            used,
            limit,
            currency: "USD".to_owned(),
            period: None,
            balance: None,
            personal_used: None,
            resets_at: None,
        };
        assert!(!cost(10.0, 0.0).has_limit());
        assert!(!cost(10.0, -1.0).has_limit());
        assert!(cost(10.0, f64::INFINITY).has_limit());
        assert_eq!(cost(50.0, 100.0).used_percent(), 50.0);
        assert_eq!(cost(150.0, 100.0).used_percent(), 100.0);
        assert_eq!(cost(-5.0, 100.0).used_percent(), 0.0);
        assert_eq!(cost(f64::NAN, 100.0).used_percent(), 100.0);
        assert_eq!(cost(10.0, f64::NAN).used_percent(), 0.0);
    }

    #[test]
    fn cost_payload_normalization_preserves_fields_and_fallbacks() {
        let cost = cost_from_value(&json!({
            "used": 12.5,
            "limit": 100.0,
            "currencyCode": "USD",
            "period": "Extra usage",
            "balance": 87.5,
            "personalUsed": 2.0,
            "resetsAt": "2026-10-30T20:00:00Z"
        }))
        .unwrap();
        assert_eq!(cost.used, 12.5);
        assert_eq!(cost.limit, 100.0);
        assert_eq!(cost.currency, "USD");
        assert_eq!(cost.period.as_deref(), Some("Extra usage"));
        assert_eq!(cost.balance, Some(87.5));
        assert_eq!(cost.personal_used, Some(2.0));
        assert_eq!(
            cost.resets_at,
            Utc.with_ymd_and_hms(2026, 10, 30, 20, 0, 0).single()
        );

        let missing_fields = cost_from_value(&json!({})).unwrap();
        assert_eq!(missing_fields.used, 0.0);
        assert_eq!(missing_fields.limit, 0.0);
        assert_eq!(missing_fields.currency, "USD");
        assert!(!missing_fields.has_limit());
        assert_eq!(missing_fields.balance, None);

        let non_numeric_used = cost_from_value(&json!({"used": "not a number"}));
        assert_eq!(non_numeric_used.unwrap().used, 0.0);

        let missing_used = cost_from_value(&json!({"totalCost": 42}));
        // totalCost is not a recognized key; Python only reads "used"
        assert_eq!(missing_used.unwrap().used, 0.0);
    }

    #[test]
    fn detail_section_normalization_preserves_rows_and_chart() {
        let section = detail_section_from_value(&json!({
            "title": "Usage breakdown",
            "rows": [
                {
                    "label": "Code",
                    "value": "3 requests",
                    "secondaryValue": "Python",
                    "progress": {"usedPercent": 45},
                    "severity": "normal",
                },
                {
                    "label": "Tests",
                    "value": "12 passed",
                    "progress": {},
                    "severity": "warning",
                },
            ],
            "chart": {
                "kind": "bars",
                "title": "Daily",
                "unit": "requests",
                "points": [
                    {"label": "10-20", "value": 3},
                    {"label": "10-21", "value": 8},
                    {"label": "bad", "value": "not a number"},
                ],
            },
        }))
        .unwrap();
        assert_eq!(section.title.as_deref(), Some("Usage breakdown"));
        assert_eq!(section.rows.len(), 2);
        assert_eq!(section.rows[0].label, "Code");
        assert_eq!(section.rows[0].value, "3 requests");
        assert_eq!(section.rows[0].secondary_value.as_deref(), Some("Python"));
        assert_eq!(section.rows[0].used_percent, Some(45.0));
        assert_eq!(section.rows[0].severity, "normal");
        assert_eq!(section.rows[1].label, "Tests");
        assert_eq!(section.rows[1].used_percent, None);
        assert_eq!(section.rows[1].severity, "warning");
        let chart = section.chart.unwrap();
        assert_eq!(chart.kind, "bars");
        assert_eq!(chart.title.as_deref(), Some("Daily"));
        assert_eq!(chart.unit.as_deref(), Some("requests"));
        assert_eq!(chart.points.len(), 3);
        assert_eq!(chart.points[0], ("10-20".to_owned(), 3.0));
        assert_eq!(chart.points[1], ("10-21".to_owned(), 8.0));
        assert_eq!(chart.points[2], ("bad".to_owned(), 0.0));
        assert_eq!(chart.peak(), 8.0);

        let empty = detail_section_from_value(&json!({})).unwrap();
        assert_eq!(empty.title, None);
        assert_eq!(empty.rows.len(), 0);
        assert_eq!(empty.chart, None);
    }

    #[test]
    fn detail_section_row_limit_is_respected() {
        let rows: Vec<Value> = (0..30)
            .map(|i| json!({"label": format!("row {}", i), "value": format!("val {}", i)}))
            .collect();
        let section = detail_section_from_value(&json!({"rows": rows})).unwrap();
        assert_eq!(section.rows.len(), 24);
        assert_eq!(section.rows[0].label, "row 0");
        assert_eq!(section.rows[23].label, "row 23");
    }

    #[test]
    fn provider_context_normalization_preserves_credits_status_error_plan() {
        let context = provider_context_from_value(&json!({
            "usage": {
                "credits": {
                    "remaining": 437.55,
                    "creditsAvailable": true,
                    "events": [
                        {"id": "e1", "date": "2026-10-20", "service": "codex", "creditsUsed": 12.5},
                        {"id": "e2", "date": "2026-10-21", "service": "codex", "creditsUsed": 5.0},
                    ],
                },
                "codexResetCredits": {
                    "availableCount": 3,
                },
                "status": {
                    "indicator": "warning",
                    "description": "Degraded performance",
                },
                "error": {
                    "message": "API rate limit exceeded",
                },
            },
            "plan": "Pro Plus",
        }))
        .unwrap();
        assert_eq!(context.credits_remaining, Some(437.55));
        assert!(context.credits_available);
        assert_eq!(context.credit_events.len(), 2);
        assert_eq!(context.credit_events[0].id, "e1");
        assert_eq!(context.credit_events[0].date, "2026-10-20");
        assert_eq!(context.credit_events[0].service, "codex");
        assert_eq!(context.credit_events[0].used, 12.5);
        assert_eq!(context.credit_events[1].used, 5.0);
        assert_eq!(context.reset_credits_available, 3);
        assert_eq!(context.status_level.as_deref(), Some("warning"));
        assert_eq!(
            context.status_description.as_deref(),
            Some("Degraded performance")
        );
        assert_eq!(context.error.as_deref(), Some("API rate limit exceeded"));
        assert_eq!(context.plan.as_deref(), Some("Pro Plus"));

        // Missing fields fall back to defaults
        let empty = provider_context_from_value(&json!({
            "usage": {}
        }))
        .unwrap();
        assert_eq!(empty.credits_remaining, None);
        assert!(!empty.credits_available);
        assert_eq!(empty.credit_events.len(), 0);
        assert_eq!(empty.reset_credits_available, 0);
        assert_eq!(empty.status_level, None);
        assert_eq!(empty.status_description, None);
        assert_eq!(empty.error, None);
        assert_eq!(empty.plan, None);

        // Plan from identity when inside usage
        let context = provider_context_from_value(&json!({
            "usage": {
                "identity": {
                    "plan": "Team Plan",
                    "loginMethod": "apiKey",
                }
            }
        }))
        .unwrap();
        assert_eq!(context.plan.as_deref(), Some("Team Plan"));

        // Plan derived from loginMethod when not oauth/apiKey/cookie
        let context = provider_context_from_value(&json!({
            "usage": {
                "identity": {
                    "loginMethod": "sso",
                }
            }
        }))
        .unwrap();
        assert_eq!(context.plan.as_deref(), Some("Sso"));

        // No plan from oauth/login methods
        let context = provider_context_from_value(&json!({
            "usage": {
                "identity": {
                    "loginMethod": "oauth",
                }
            }
        }))
        .unwrap();
        assert_eq!(context.plan, None);

        let context = provider_context_from_value(&json!({
            "usage": {
                "identity": {
                    "loginMethod": "cookie",
                }
            }
        }))
        .unwrap();
        assert_eq!(context.plan, None);
    }

    #[test]
    fn data_model_derived_helpers_match_python_contract() {
        let chart = DetailChart {
            kind: "bars".to_owned(),
            title: None,
            unit: None,
            points: vec![("a".to_owned(), -2.0), ("b".to_owned(), 8.0)],
        };
        assert_eq!(chart.peak(), 8.0);
        assert_eq!(DetailChart::peak_for(&[]), 0.0);
        assert_eq!(
            DetailChart::peak_for(&[("negative".to_owned(), -2.0)]),
            -2.0
        );
        assert!(DetailChart::peak_for(&[("nan".to_owned(), f64::NAN)]).is_nan());

        for (state, running) in [
            ("running", true),
            ("ACTIVE", true),
            ("Live", true),
            ("stopped", false),
            ("", false),
        ] {
            assert_eq!(AgentSession::state_is_running(state), running);
        }
        assert!(ProviderUsage::error_is_present(Some("error")));
        assert!(!ProviderUsage::error_is_present(Some("")));
        assert!(!ProviderUsage::error_is_present(None));
        assert_eq!(ProviderUsage::max_used_from([12.0, 80.0, 35.0]), 80.0);
        assert_eq!(ProviderUsage::max_used_from([-2.0]), -2.0);
        assert!(ProviderUsage::max_used_from([f64::NAN, 8.0]).is_nan());
        assert_eq!(ProviderUsage::max_used_from([]), 0.0);
        assert_eq!(
            ProviderUsage::subtitle_for(Some("Plus"), Some("fixture@example.invalid")),
            "Plus · fixture@example.invalid"
        );
        assert_eq!(ProviderUsage::subtitle_for(Some(""), None), "");
    }

    #[test]
    fn standard_window_payload_normalization_preserves_unknown_and_zero() {
        let known_zero = rate_window_from_value(
            &json!({
                "usedPercent": 0,
                "resetsAt": "2026-10-21T14:56:53Z",
                "windowMinutes": 300,
                "isSyntheticPlaceholder": false,
                "quotaLimit": 120,
                "quotaUnit": "requests"
            }),
            "primary",
            Some("Session"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(known_zero.title, "Session");
        assert_eq!(known_zero.used_percent, 0.0);
        assert!(known_zero.usage_known);
        assert_eq!(known_zero.window_minutes, Some(300));
        assert_eq!(known_zero.quota_limit, Some(120.0));
        assert_eq!(known_zero.quota_unit.as_deref(), Some("requests"));
        assert!(!known_zero.is_placeholder);

        let unknown = rate_window_from_value(&json!({}), "secondary", None)
            .unwrap()
            .unwrap();
        assert_eq!(unknown.title, "Secondary");
        assert_eq!(unknown.used_percent, 0.0);
        assert!(!unknown.usage_known);
        assert_eq!(unknown.resets_at, None);

        for truthy in [
            json!(true),
            json!(1),
            json!("yes"),
            json!([1]),
            json!({"x": 1}),
        ] {
            assert!(rate_window_from_value(
                &json!({"isSyntheticPlaceholder": truthy}),
                "primary",
                None,
            )
            .unwrap()
            .unwrap()
            .is_placeholder);
        }
        assert!(rate_window_from_value(
            &json!({"windowMinutes": 18446744073709551615_u64}),
            "primary",
            None,
        )
        .is_err());
    }

    #[test]
    fn rate_window_derived_values_match_python_contract() {
        assert_eq!(window(Some(300), 48.0).remaining_percent(), 52.0);
        assert_eq!(window(Some(300), 101.0).remaining_percent(), 0.0);
        assert_eq!(window(Some(300), f64::NAN).remaining_percent(), 0.0);
        assert_eq!(
            window(Some(300), 0.0).duration_label().as_deref(),
            Some("5h window")
        );
        assert_eq!(
            window(Some(1_440), 0.0).duration_label().as_deref(),
            Some("24h window")
        );
        assert_eq!(
            window(Some(2_880), 0.0).duration_label().as_deref(),
            Some("2d window")
        );
        assert_eq!(
            window(Some(90), 0.0).duration_label().as_deref(),
            Some("90m window")
        );
        assert_eq!(window(Some(0), 0.0).duration_label(), None);
        assert_eq!(window(None, 0.0).duration_label(), None);
    }

    #[test]
    fn spend_aggregation_preserves_totals_tokens_and_coverage() {
        let summary = spend_from_payloads(&json!([
            {
                "provider": "claude",
                "currencyCode": "USD",
                "totalCost": 12.50,
                "totalTokens": 1000,
                "sessionCostUSD": 2.50,
                "sessionTokens": 100,
                "last30DaysCostUSD": 50.00,
                "last30DaysTokens": 5000,
                "incompleteRequestCount": 0,
                "coverage": {"unpriced": 0, "unmetered": 0},
                "provenance": "scan",
                "daily": [{"date": "2026-10-20", "totalCost": 5.0}],
                "projects": [{"name": "proj-a", "totalCost": 7.5}],
                "models": [{"cost": 3.0}],
            },
            {
                "provider": "codex",
                "totalCost": 7.25,
                "totalTokens": 500,
                "sessionCostUSD": 1.0,
                "sessionTokens": 50,
                "last30DaysCostUSD": 30.00,
                "last30DaysTokens": 2500,
                "incompleteRequestCount": 2,
                "coverage": {"unpriced": 1},
                "provenance": "scan",
            },
        ]))
        .unwrap();

        assert_eq!(summary.total_cost, 19.75);
        assert!(summary.cost_known);
        assert_eq!(summary.currency, "USD");
        assert_eq!(summary.currency_totals.len(), 1);
        assert_eq!(summary.currency_totals[0].total_cost, 19.75);
        assert_eq!(summary.total_tokens, 1500);
        assert!(summary.total_tokens_known);
        assert!(!summary.total_tokens_partial);
        assert_eq!(summary.session_cost, 3.50);
        assert!(summary.session_cost_known);
        assert!(!summary.session_cost_partial);
        assert_eq!(summary.session_tokens, 150);
        assert!(summary.session_tokens_known);
        assert!(!summary.session_tokens_partial);
        assert_eq!(summary.last30_cost, 80.00);
        assert!(summary.last30_cost_known);
        assert!(!summary.last30_cost_partial);
        assert_eq!(summary.last30_tokens, 7500);
        assert!(summary.last30_tokens_known);
        assert!(!summary.last30_tokens_partial);
        assert_eq!(summary.incomplete_requests, 2);
        assert!(summary.cost_partial); // coverage unpriced + incomplete requests
        assert_eq!(summary.providers.len(), 2);
        // Providers sorted by cost desc: claude (12.50) first, codex (7.25) second
        assert_eq!(summary.providers[0].provider, "claude");
        assert_eq!(summary.providers[0].cost, 12.50);
        assert_eq!(summary.providers[1].provider, "codex");
        assert_eq!(summary.providers[1].cost, 7.25);
        assert_eq!(summary.coverage.get("unpriced"), Some(&1));
        assert_eq!(summary.provenance, "scan");
    }

    #[test]
    fn spend_aggregation_keeps_currency_totals_and_model_identity_separate() {
        let summary = spend_from_payloads(&json!([
            {
                "provider": "usd",
                "currencyCode": " usd ",
                "totalCost": 10.0,
                "totalTokens": 100,
                "sessionCostUSD": 2.0,
                "last30DaysCostUSD": 20.0,
                "daily": [{
                    "date": "2026-10-20",
                    "totalCost": 4.0,
                    "modelBreakdowns": [{"modelName": "shared", "cost": 4.0}]
                }],
                "models": [{"modelName": "shared", "cost": 10.0}]
            },
            {
                "provider": "eur",
                "currencyCode": "EUR",
                "totalCost": 5.0,
                "totalTokens": 50,
                "sessionCostUSD": 1.0,
                "last30DaysCostUSD": 9.0,
                "daily": [{"date": "2026-10-20", "totalCost": 3.0}],
                "models": [{"modelName": "shared", "cost": 5.0}]
            },
            {
                "provider": "default-currency-zero",
                "totalCost": 0.0,
                "sessionCostUSD": 0.0,
                "last30DaysCostUSD": 0.0
            },
            {"provider": "eur-partial", "currencyCode": "EUR", "totalTokens": 7}
        ]))
        .unwrap();

        assert_eq!(summary.currency, "MULTI");
        assert_eq!(summary.total_cost, 0.0);
        assert!(!summary.cost_known);
        assert_eq!(summary.total_tokens, 157);
        assert_eq!(summary.currency_totals.len(), 2);

        let eur = &summary.currency_totals[0];
        assert_eq!(eur.currency, "EUR");
        assert_eq!(eur.total_cost, 5.0);
        assert!(eur.cost_known);
        assert!(eur.cost_partial);
        assert_eq!(eur.session_cost, 1.0);
        assert_eq!(eur.last30_cost, 9.0);

        let usd = &summary.currency_totals[1];
        assert_eq!(usd.currency, "USD");
        assert_eq!(usd.total_cost, 10.0);
        assert!(usd.cost_known);
        assert!(!usd.cost_partial);
        assert_eq!(usd.session_cost, 2.0);
        assert_eq!(usd.last30_cost, 20.0);
        assert!(summary
            .providers
            .iter()
            .any(|provider| provider.currency == "USD"));
        assert!(summary.providers.iter().any(|provider| {
            provider.provider == "default-currency-zero"
                && provider.currency == "USD"
                && provider.cost_known
                && provider.cost == 0.0
        }));

        let model_rows = summary
            .models
            .iter()
            .filter(|model| model.get("modelName").and_then(Value::as_str) == Some("shared"))
            .collect::<Vec<_>>();
        assert_eq!(model_rows.len(), 3);
        assert_eq!(
            model_rows
                .iter()
                .filter_map(|model| model.get("currencyCode").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            ["EUR", "USD", "USD"]
        );
        assert_eq!(
            summary.daily[0]
                .get("modelBreakdowns")
                .and_then(Value::as_array)
                .and_then(|models| models.first())
                .and_then(|model| model.get("currencyCode"))
                .and_then(Value::as_str),
            Some("USD")
        );
    }

    #[test]
    fn spend_aggregation_skips_error_payload_and_sets_error() {
        let summary = spend_from_payloads(&json!([
            {
                "provider": "claude",
                "error": {"message": "rate limited"},
            },
            {
                "provider": "codex",
                "totalCost": 5.0,
                "totalTokens": 100,
            },
        ]))
        .unwrap();

        assert_eq!(summary.error.as_deref(), Some("rate limited"));
        assert!(summary.cost_partial); // error sets cost_partial
        assert_eq!(summary.providers.len(), 1);
        assert_eq!(summary.providers[0].provider, "codex");
        assert_eq!(summary.providers[0].cost, 5.0);
    }

    #[test]
    fn spend_aggregation_unknown_vs_known_zero_and_provider_filtering() {
        let summary = spend_from_payloads(&json!([
            {
                "provider": "known-zero",
                "totalCost": 0.0,
                "totalTokens": 0,
            },
            {
                "provider": "unknown-cost",
                "totalTokens": 42,
            },
            {
                "provider": "empty-provider",
            },
        ]))
        .unwrap();

        // known-zero: cost_known=true -> kept despite zero tokens
        // unknown-cost: cost_known=false but tokens=42 -> kept
        // empty-provider: neither cost_known nor tokens -> filtered out
        assert_eq!(summary.providers.len(), 2);
        // Sorted by (cost, tokens) desc: unknown-cost (42 tokens) before known-zero (0 tokens)
        assert_eq!(summary.providers[0].provider, "unknown-cost");
        assert!(!summary.providers[0].cost_known);
        assert_eq!(summary.providers[0].tokens, 42);
        assert_eq!(summary.providers[1].provider, "known-zero");
        assert!(summary.providers[1].cost_known);
        assert_eq!(summary.providers[1].tokens, 0);
        // total_cost stays 0.0 (known zero from known-zero)
        assert_eq!(summary.total_cost, 0.0);
        assert!(summary.cost_known);
        assert_eq!(summary.currency, "USD");
        assert_eq!(summary.currency_totals.len(), 1);
        assert_eq!(summary.currency_totals[0].currency, "USD");
        assert_eq!(summary.currency_totals[0].total_cost, 0.0);
        assert!(summary.currency_totals[0].cost_known);
        assert!(summary.currency_totals[0].cost_partial);
    }

    #[test]
    fn spend_aggregation_totals_not_double_counted() {
        // Top-level totalCost takes precedence over nested totals.totalCost.
        let summary = spend_from_payloads(&json!([
            {
                "provider": "cli",
                "totalCost": 10.0,
                "totalTokens": 100,
                "totals": {
                    "totalCost": 999.0,
                    "totalTokens": 999,
                },
            },
        ]))
        .unwrap();

        assert_eq!(summary.total_cost, 10.0);
        assert_eq!(summary.total_tokens, 100);
        assert!(summary.cost_known);
    }

    #[test]
    fn spend_aggregation_empty_and_non_dict_payloads() {
        let summary = spend_from_payloads(&json!([])).unwrap();
        assert_eq!(summary.total_cost, 0.0);
        assert!(!summary.cost_known);
        assert!(summary.providers.is_empty());
        assert!(summary.error.is_none());

        let summary = spend_from_payloads(&json!(["not a dict", 42, null])).unwrap();
        assert_eq!(summary.providers.len(), 0);
        assert!(summary.error.is_none());
    }

    #[test]
    fn spend_aggregation_daily_projects_models_sorted() {
        let summary = spend_from_payloads(&json!([
            {
                "provider": "cli",
                "daily": [
                    {"date": "2026-10-22", "totalCost": 2.0},
                    {"date": "2026-10-20", "totalCost": 1.0},
                    {"date": "2026-10-21", "totalCost": 3.0},
                ],
                "projects": [
                    {"name": "b", "totalCost": 1.0},
                    {"name": "a", "totalCost": "5.0"},
                ],
                "models": [
                    {"cost": 2.0},
                    {"totalCost": 10.0},
                    {"cost": 0.0, "totalCost": "8.0"},
                ],
            },
        ]))
        .unwrap();

        assert_eq!(summary.daily.len(), 3);
        assert_eq!(
            summary.daily[0].get("date").and_then(Value::as_str),
            Some("2026-10-20")
        );
        assert_eq!(
            summary.daily[2].get("date").and_then(Value::as_str),
            Some("2026-10-22")
        );

        assert_eq!(summary.projects.len(), 2);
        assert_eq!(
            summary.projects[0].get("name").and_then(Value::as_str),
            Some("a")
        );
        assert_eq!(
            summary.projects[1].get("name").and_then(Value::as_str),
            Some("b")
        );

        assert_eq!(summary.models.len(), 3);
        assert_eq!(
            summary.models[0].get("totalCost").and_then(Value::as_f64),
            Some(10.0)
        );
        assert_eq!(
            summary.models[1].get("totalCost").and_then(Value::as_str),
            Some("8.0")
        );
        assert_eq!(
            summary.models[2].get("cost").and_then(Value::as_f64),
            Some(2.0)
        );
    }

    #[test]
    fn spend_aggregation_history_coverage_and_provenance_fallback() {
        let summary = spend_from_payloads(&json!([
            {
                "provider": "cli",
                "historyCoverageIsEstablished": false,
                "provenance": "",
                "totals": {"provenance": "from-totals"},
            },
        ]))
        .unwrap();

        assert!(!summary.history_coverage_established);
        assert_eq!(summary.provenance, "from-totals");
        assert!(summary.cost_partial); // history coverage not established
    }

    #[test]
    fn spend_aggregation_rejects_unrepresentable_counts_and_overflow() {
        assert!(spend_from_payloads(&json!([
            {"provider": "first", "totalTokens": 4_611_686_018_427_387_904_i64},
            {"provider": "second", "totalTokens": 4_611_686_018_427_387_904_i64},
        ]))
        .is_err());
        assert!(spend_from_payloads(&json!([
            {"provider": "wide", "totalTokens": u64::MAX},
        ]))
        .is_err());
        assert!(spend_from_payloads(&json!([
            {"provider": "first", "coverage": {"priced": i64::MAX}},
            {"provider": "second", "coverage": {"priced": 1}},
        ]))
        .is_err());
    }

    #[test]
    fn complete_provider_envelope_keeps_known_zero_distinct_from_unknown() {
        let payload = json!({
            "provider": "codex",
            "source": "fixture",
            "version": "1.2.3",
            "rateWindowLabels": {"primary": "Session", "secondary": "Weekly"},
            "usage": {
                "updatedAt": "2026-10-30T12:00:00Z",
                "primary": {"usedPercent": 0, "windowMinutes": 300},
                "secondary": {"windowMinutes": 10080},
                "identity": {"accountEmail": "synthetic@example.invalid", "loginMethod": "oauth", "plan": "Pro"},
                "credits": {"remaining": 0, "creditsAvailable": true},
                "providerCost": {"used": 0, "limit": 10, "currencyCode": "USD"}
            },
            "pace": {"primary": {"stage": "onTrack", "willLastToReset": true}},
            "status": {"indicator": "ok", "description": "fixture status"}
        });
        let provider = provider_usage_from_value(&payload).unwrap().unwrap();

        assert_eq!(provider.provider_id, "codex");
        assert_eq!(provider.display_name, "Codex");
        assert_eq!(
            provider.account_email.as_deref(),
            Some("synthetic@example.invalid")
        );
        assert_eq!(provider.plan.as_deref(), Some("Pro"));
        assert_eq!(provider.windows.len(), 2);
        assert_eq!(provider.windows[0].used_percent, 0.0);
        assert!(provider.windows[0].usage_known);
        assert_eq!(provider.windows[1].used_percent, 0.0);
        assert!(!provider.windows[1].usage_known);
        assert_eq!(provider.credits_remaining, Some(0.0));
        assert!(provider.credits_available);
        assert_eq!(provider.cost.as_ref().map(|cost| cost.used), Some(0.0));
        assert_eq!(provider.raw, payload);
    }

    #[test]
    fn claude_model_breakdown_warning_is_allowlisted_and_redacted() {
        let hostile = "SYNTHETIC-HOSTILE-NOTICE-DO-NOT-RENDER";
        let payload = json!({
            "provider": "claude",
            "status": {"indicator":"ok","description":"synthetic status"},
            "error": {"message":"synthetic error"},
            "usage": {
                "primary": {"usedPercent": 12, "windowMinutes": 300},
                "secondary": {"usedPercent": 34, "windowMinutes": 10080},
                "details": [{"title":"Models","rows":[
                    {"id":"claude-model-breakdown","label":"Status","value":hostile},
                    {"id":"unrelated","label":"Other","value":"Keep me"}
                ]}]
            }
        });
        let provider = provider_usage_from_value(&payload).unwrap().unwrap();
        assert_eq!(provider.warnings.len(), 1);
        assert_eq!(
            provider.warnings[0].safe_text(),
            Some("Some Claude models could not be identified.")
        );
        assert_eq!(provider.windows.len(), 2);
        assert_eq!(provider.windows[0].used_percent, 12.0);
        assert_eq!(provider.windows[1].used_percent, 34.0);
        assert_eq!(
            provider.status_description.as_deref(),
            Some("synthetic status")
        );
        assert_eq!(provider.error.as_deref(), Some("synthetic error"));
        assert_eq!(provider.details[0].rows.len(), 1);
        assert_eq!(provider.details[0].rows[0].value, "Keep me");
        let serialized = serde_json::to_string(&provider).unwrap();
        assert!(!serialized.contains(hostile));
        assert!(serialized.contains("Keep me"));
        assert!(serialized.contains(ProviderWarning::CLAUDE_MODEL_BREAKDOWN_UNAVAILABLE));

        let unknown_code: ProviderWarning =
            serde_json::from_value(json!("future-warning")).unwrap();
        assert_eq!(unknown_code.safe_text(), None);
        let unrelated = provider_usage_from_value(&json!({
            "provider":"codex", "usage":{"details":[{"rows":[
                {"id":"claude-model-breakdown","label":"Status","value":hostile}
            ]}]}
        }))
        .unwrap()
        .unwrap();
        assert!(unrelated.warnings.is_empty());
        assert!(serde_json::to_string(&unrelated).unwrap().contains(hostile));
        let unknown_row = provider_usage_from_value(&json!({
            "provider":"claude", "usage":{"details":[{"rows":[
                {"id":"other-warning","label":"Status","value":hostile}
            ]}]}
        }))
        .unwrap()
        .unwrap();
        assert!(unknown_row.warnings.is_empty());
        assert!(serde_json::to_string(&unknown_row)
            .unwrap()
            .contains(hostile));

        let mut old_dto = serde_json::to_value(&provider).unwrap();
        old_dto.as_object_mut().unwrap().remove("warnings");
        let old_roundtrip: ProviderUsage = serde_json::from_value(old_dto).unwrap();
        assert!(old_roundtrip.warnings.is_empty());
        assert!(serde_json::to_value(&old_roundtrip)
            .unwrap()
            .get("warnings")
            .is_none());

        let malformed = provider_usage_from_value(&json!({
            "provider":"claude",
            "usage":{"details":{"rows":[{"id":"claude-model-breakdown","value":hostile}]}}
        }))
        .unwrap()
        .unwrap();
        assert!(malformed.warnings.is_empty());
        assert!(malformed.details.is_empty());
    }

    #[test]
    fn v084_provider_ids_normalize_to_catalog_names_and_accents() {
        for (id, name, color) in [
            ("opendesign", "OpenDesign", "#202020"),
            ("siliconflow", "SiliconFlow", "#6E29F5"),
            ("tripo", "Tripo", "#F8CF00"),
            ("open-design", "OpenDesign", "#202020"),
        ] {
            let provider = provider_usage_from_value(&json!({
                "provider": id,
                "usage": {
                    "primary": {"usedPercent": 25, "windowMinutes": 300}
                }
            }))
            .unwrap()
            .unwrap();
            assert_eq!(provider.display_name, name, "{id}");
            assert_eq!(provider.accent_color, color, "{id}");
            assert_eq!(provider.windows[0].used_percent, 25.0, "{id}");
            assert!(provider.windows[0].usage_known, "{id}");
        }
    }

    #[test]
    fn v0883_provider_ids_normalize_synthetic_usage_to_catalog_metadata() {
        for (id, name, color) in [
            ("googledeveloper", "Google Developer Program", "#5B8DEF"),
            ("google-developer", "Google Developer Program", "#5B8DEF"),
            ("trustedrouter", "TrustedRouter", "#A9CDB9"),
            ("morse", "Morse", "#44566B"),
            ("meshy", "Meshy", "#B3F12A"),
            ("higgsfield", "Higgsfield", "#C4FF38"),
            ("googleaiultra", "Google AI Ultra", "#4285F4"),
            ("lumo", "Proton Lumo", "#6D4AFF"),
            ("proton-lumo", "Proton Lumo", "#6D4AFF"),
            ("lumo-code", "Proton Lumo", "#6D4AFF"),
        ] {
            let provider = provider_usage_from_value(&json!({
                "provider": id,
                "usage": {
                    "primary": {"usedPercent": 25, "windowMinutes": 300}
                }
            }))
            .unwrap()
            .unwrap();
            assert_eq!(provider.provider_id, id, "{id}");
            assert_eq!(provider.display_name, name, "{id}");
            assert_eq!(provider.accent_color, color, "{id}");
            assert_eq!(provider.windows[0].used_percent, 25.0, "{id}");
            assert!(provider.windows[0].usage_known, "{id}");
        }
    }

    #[test]
    fn shared_b10_provider_fixture_normalizes_full_envelope() {
        let payload: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/b10/provider_usage.json"))
                .unwrap();
        let provider = provider_usage_from_value(&payload).unwrap().unwrap();

        assert_eq!(provider.provider_id, "codex");
        assert_eq!(
            provider.account_email.as_deref(),
            Some("synthetic@example.invalid")
        );
        assert_eq!(provider.plan.as_deref(), Some("Pro"));
        assert_eq!(provider.windows.len(), 3);
        assert!(provider.windows[0].usage_known);
        assert!(!provider.windows[1].usage_known);
        assert_eq!(provider.windows[0].used_percent, 0.0);
        assert_eq!(provider.windows[2].key, "credits");
        assert_eq!(provider.credits_remaining, Some(0.0));
        assert_eq!(provider.credit_events.len(), 1);
        assert_eq!(provider.reset_credits.len(), 1);
        assert_eq!(provider.details.len(), 1);
        assert_eq!(provider.details[0].rows.len(), 1);
        assert_eq!(provider.details[0].chart.as_ref().unwrap().points.len(), 1);
        assert_eq!(provider.pace["primary"].expected_used_percent, Some(30.0));
    }

    #[test]
    fn reset_credit_payload_keeps_available_entries_and_drops_used_entries() {
        let payload = json!({
            "provider": "codex",
            "usage": {
                "primary": {"usedPercent": 10},
                "codexResetCredits": {
                    "availableCount": 2,
                    "credits": [
                        {"status": "available", "title": "Fixture one", "expires_at": "2026-10-26T12:00:00Z"},
                        {"status": "used", "title": "Fixture used", "expires_at": "2026-10-24T12:00:00Z"},
                        {"status": "available", "title": "Fixture two", "expires_at": null}
                    ]
                }
            }
        });
        let provider = provider_usage_from_value(&payload).unwrap().unwrap();

        assert_eq!(provider.reset_credits_available, 2);
        assert_eq!(provider.reset_credits.len(), 2);
        assert_eq!(provider.reset_credits[0]["title"], "Fixture one");
        assert!(provider.reset_credits[0]["expires_at"].is_string());
        assert_eq!(provider.reset_credits[1]["title"], "Fixture two");
        assert!(provider.reset_credits[1]["expires_at"].is_null());
    }
}
