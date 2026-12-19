//! Quota from Antigravity statusLine snapshots (v3 `packages/daemon/src/agy-usage.ts`
//! `agySnapshotLimits` and `agyAccountOf`). The snapshot carries `quota` buckets such as
//! `gemini-5h`, `gemini-weekly`, `3p-5h` and `3p-weekly` with `remaining_fraction` and
//! `reset_time` / `reset_in_seconds`, the active `model` and the account `email`.

use serde_json::{Map, Value};
use tarmac_proto::{ContextUsage, RateLimits, RateWindow};

use crate::{
    Payload, SessionMetadata, context_from_counts, parse_reasoning_effort, split_model_and_effort,
};

/// The largest time a JavaScript `Date` holds, in milliseconds.
const MAX_DATE_MS: f64 = 8.64e15;
const SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
const DAY_MS: i64 = 86_400_000;
const GEMINI: &str = "gemini-";
const THIRD_PARTY: &str = "3p-";

/// The account whose sessions share one quota: the trimmed, lower-cased `email`, else
/// `default`.
pub(super) fn account_of(payload: &Payload) -> String {
    match payload.get("email").and_then(Value::as_str).map(str::trim) {
        Some(email) if !email.is_empty() => email.to_lowercase(),
        _ => "default".into(),
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `Date.prototype.toISOString` for times in years 0000–9999.
pub(super) fn iso_time(ms: u64) -> Option<String> {
    let ms = i64::try_from(ms).ok()?;
    let (year, month, day) = civil_from_days(ms.div_euclid(DAY_MS));
    if year > 9999 {
        return None;
    }
    let in_day = ms.rem_euclid(DAY_MS);
    let (hour, minute) = (in_day / 3_600_000, in_day / 60_000 % 60);
    let (second, milli) = (in_day / 1000 % 60, in_day % 1000);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z"
    ))
}

/// Milliseconds since the epoch of an RFC 3339 time with an explicit offset
/// (`2026-11-24T16:59:44Z`, `2026-11-24T16:59:44.5+08:00`); `None` for anything else.
pub(super) fn parse_time(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let digits = bytes.get(range)?;
        digits.iter().try_fold(0i64, |value, &byte| {
            byte.is_ascii_digit()
                .then(|| value * 10 + i64::from(byte - b'0'))
        })
    };
    let separator = |at: usize, expected: u8| bytes.get(at) == Some(&expected);
    if !(separator(4, b'-')
        && separator(7, b'-')
        && separator(10, b'T')
        && separator(13, b':')
        && separator(16, b':'))
    {
        return None;
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut at = 19;
    let mut milli = 0;
    if separator(at, b'.') {
        let digits = bytes[at + 1..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        milli = number(at + 1..at + 1 + digits.min(3))? * [100, 10, 1][digits.min(3) - 1];
        at += 1 + digits;
    }
    let offset = match bytes.get(at..)? {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (hours, minutes) = (number(at + 1..at + 3)?, number(at + 4..at + 6)?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = (hours * 60 + minutes) * 60_000;
            if *sign == b'+' { offset } else { -offset }
        }
        _ => return None,
    };
    let seconds = ((days_from_civil(year, month, day) * 24 + hour) * 60 + minute) * 60 + second;
    Some(seconds * 1000 + milli - offset)
}

/// A reset time the v3 `Date` checks accept: a positive safe integer of seconds whose `Date` is
/// valid.
fn valid_reset(seconds: f64) -> bool {
    seconds > 0.0 && seconds <= SAFE_INTEGER && seconds * 1000.0 <= MAX_DATE_MS
}

/// One usable bucket: `(used percent, resets at in seconds)` (v3 `parseBucket`).
fn parse_bucket(raw: &Value, observed_at_ms: u64) -> Option<(f64, i64)> {
    let bucket = raw.as_object()?;
    if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let remaining = bucket.get("remaining_fraction").and_then(Value::as_f64)?;
    if !(0.0..=1.0).contains(&remaining) {
        return None;
    }
    let mut resets_at = bucket
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(parse_time)
        .map(|ms| ms.div_euclid(1000) as f64);
    if !resets_at.is_some_and(valid_reset) {
        let seconds = bucket.get("reset_in_seconds").and_then(Value::as_f64);
        if let Some(seconds) = seconds.filter(|seconds| seconds.is_finite() && *seconds > 0.0) {
            resets_at = Some(((observed_at_ms as f64 + seconds * 1000.0) / 1000.0).floor());
        }
    }
    let resets_at = resets_at.filter(|seconds| valid_reset(*seconds))?;
    Some((((1.0 - remaining) * 100.0).round(), resets_at as i64))
}

/// `5h`, `five_hour`, a `-5h` / `_five-hour` suffix and so on.
fn ends_with_window(id: &str, names: &[&str]) -> bool {
    names.iter().any(|name| {
        id == *name
            || id
                .strip_suffix(name)
                .is_some_and(|rest| rest.ends_with(['-', '_']))
    })
}

/// v3 `windowFor`: the window length and, where the length alone does not name it, a period.
fn window_for(id: &str, (used, resets_at): (f64, i64), prefix: Option<&str>) -> RateWindow {
    let low = id.to_lowercase();
    let is_5h = ends_with_window(&low, &["5h", "five_hour", "five-hour"]);
    let is_7d = ends_with_window(&low, &["weekly", "7d", "seven_day", "seven-day"]);
    let window_minutes = if is_5h {
        300
    } else if is_7d {
        10080
    } else {
        0
    };
    let period = match prefix {
        Some(THIRD_PARTY) if is_5h => Some("3P 5h".to_owned()),
        Some(THIRD_PARTY) if is_7d => Some("3P 7d".to_owned()),
        Some(THIRD_PARTY) => Some(id.to_owned()),
        Some(_) => (window_minutes == 0).then(|| id.to_owned()),
        None if window_minutes == 0 => Some(id.to_owned()),
        None => (!["5h", "7d", "weekly", "five_hour", "seven_day"].contains(&low.as_str()))
            .then(|| id.to_owned()),
    };
    RateWindow {
        window_minutes,
        period,
        used_percent: used,
        resets_at,
    }
}

/// The buckets of one pool: the well-known windows first, then the pool's other buckets in
/// snapshot order.
fn pick_group(valid: &[(&str, (f64, i64))], prefix: &str) -> Vec<RateWindow> {
    let mut picked = Vec::new();
    let mut seen = Vec::new();
    for suffix in ["5h", "five-hour", "weekly", "7d", "seven-day"] {
        let key = format!("{prefix}{suffix}");
        if let Some((id, parsed)) = valid.iter().find(|(id, _)| *id == key) {
            picked.push(window_for(id, *parsed, Some(prefix)));
            seen.push(key);
        }
    }
    for (id, parsed) in valid {
        if !seen.iter().any(|key| key == id) && id.to_lowercase().starts_with(prefix) {
            picked.push(window_for(id, *parsed, Some(prefix)));
        }
    }
    picked
}

fn model_name(root: &Map<String, Value>) -> String {
    let model = root.get("model").and_then(Value::as_object);
    let field = |key: &str| {
        model
            .and_then(|model| model.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    format!("{} {}", field("id"), field("display_name"))
        .trim()
        .to_lowercase()
}

/// The quota windows of the pool that matches the active model: `gemini-*` for Gemini models (or
/// no model), `3p-*` for third-party ones, the other pool when that one is empty, and every
/// bucket when neither pool has one.
pub(super) fn snapshot_limits(payload: &Payload, observed_at_ms: u64) -> Option<RateLimits> {
    let quota = payload.get("quota")?.as_object()?;
    let observed_at = iso_time(observed_at_ms)?;
    let valid: Vec<(&str, (f64, i64))> = quota
        .iter()
        .filter(|(id, _)| !id.is_empty())
        .filter_map(|(id, raw)| Some((id.as_str(), parse_bucket(raw, observed_at_ms)?)))
        .collect();
    if valid.is_empty() {
        return None;
    }
    let model = model_name(payload);
    let (prefer, fallback) = if model.is_empty() || model.contains("gemini") {
        (GEMINI, THIRD_PARTY)
    } else {
        (THIRD_PARTY, GEMINI)
    };
    let mut windows = pick_group(&valid, prefer);
    if windows.is_empty() {
        windows = pick_group(&valid, fallback);
    }
    if windows.is_empty() {
        windows = valid
            .iter()
            .map(|(id, parsed)| window_for(id, *parsed, None))
            .collect();
    }
    Some(RateLimits {
        observed_at,
        source: None,
        windows,
    })
}

fn non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn safe_u64(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return (n as f64 <= SAFE_INTEGER).then_some(n);
    }
    let f = value.as_f64()?;
    (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= SAFE_INTEGER).then_some(f as u64)
}

fn parse_context_window(payload: &Payload) -> Option<ContextUsage> {
    let window = payload.get("context_window").and_then(Value::as_object)?;
    let limit = safe_u64(window.get("context_window_size"))
        .or_else(|| safe_u64(window.get("limit_tokens")))
        .filter(|&limit| limit > 0);
    let pct = window
        .get("used_percentage")
        .or_else(|| window.get("used_percent"))
        .and_then(Value::as_f64)
        .filter(|pct| pct.is_finite() && (0.0..=100.0).contains(pct));
    let used = safe_u64(window.get("used_tokens")).or_else(|| match (limit, pct) {
        (Some(limit), Some(pct)) => Some(((pct / 100.0) * limit as f64).round() as u64),
        _ => None,
    })?;
    Some(context_from_counts(used, limit, pct))
}

/// Extracts model name, reasoning effort and optional context window from an Antigravity
/// statusLine snapshot (for example `{"model": {"id": "Gemini 4 Neon (High)"}}`).
pub(super) fn snapshot_meta(payload: &Payload) -> Option<SessionMetadata> {
    let raw_model = payload
        .get("model")
        .and_then(Value::as_object)
        .and_then(|model| {
            non_empty_str(model, "id").or_else(|| non_empty_str(model, "display_name"))
        })
        .or_else(|| non_empty_str(payload, "model"));
    let (model, mut effort) = raw_model
        .map(split_model_and_effort)
        .unwrap_or((None, None));
    if effort.is_none() {
        for key in ["reasoning_effort", "reasoningEffort", "effort"] {
            if let Some(parsed) = non_empty_str(payload, key).and_then(parse_reasoning_effort) {
                effort = Some(parsed);
                break;
            }
        }
    }
    let context = parse_context_window(payload);
    (model.is_some() || effort.is_some() || context.is_some()).then_some(SessionMetadata {
        model,
        reasoning_effort: effort,
        context,
    })
}
