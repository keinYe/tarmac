//! Kimi plan quota from its account endpoint (v3 `kimi-quota.ts`), the one credential exception
//! the App makes (docs/app-hooks-usage.md, "凭据"). Only Kimi's own unexpired `access_token` is
//! read, for one `GET <official base>/usages`; it is never refreshed, stored, written back or
//! logged. Every failure means no quota.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use tarmac_proto::{RateLimitSource, RateLimits, RateWindow};

use crate::http::HttpClient;

/// The two official hosts; the token is never sent anywhere else.
pub const QUOTA_BASES: [&str; 2] = [
    "https://api.kimi.com/coding/v1",
    "https://api.kimi.ai/coding/v1",
];
/// At most one request per data directory in this interval.
pub const QUOTA_REFRESH_MS: u64 = 120_000;
/// A result older than this is no longer shown.
pub const QUOTA_MAX_AGE_MS: u64 = 15 * 60_000;
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const PROVIDER_TABLE: &str = "providers.\"managed:kimi-code\"";

/// The access token, only while it is unexpired. Kimi refreshes and rewrites it itself;
/// refreshing here could race Kimi's own rotation, so an expired or missing token means no
/// request. No other field (the refresh token included) is read.
pub(super) fn access_token(home: &Path, now_ms: u64) -> Option<String> {
    let text = fs::read(home.join("credentials").join("kimi-code.json")).ok()?;
    let Value::Object(saved) = serde_json::from_slice::<Value>(&text).ok()? else {
        return None;
    };
    let token = saved.get("access_token")?.as_str()?;
    let expires = saved.get("expires_at")?.as_f64()?;
    (!token.is_empty() && expires * 1000.0 > now_ms as f64).then(|| token.to_owned())
}

/// The rest of `line` when it is nothing but optional whitespace and a comment.
fn only_comment(rest: &str) -> bool {
    let rest = rest.trim_start();
    rest.is_empty() || rest.starts_with('#')
}

/// `[name]` on its own line (a `[[array]]` header is not one, as in v3).
fn table_name(line: &str) -> Option<&str> {
    let inner = line.trim_start().strip_prefix('[')?;
    let end = inner.find(']')?;
    only_comment(&inner[end + 1..]).then(|| &inner[..end])
}

fn base_url(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("base_url")?;
    let rest = rest.trim_start().strip_prefix('=')?;
    let inner = rest.trim_start().strip_prefix('"')?;
    let end = inner.find('"')?;
    only_comment(&inner[end + 1..]).then(|| &inner[..end])
}

/// The managed provider's `base_url` picks between the two official hosts; any other value falls
/// back to the first.
pub(super) fn quota_base(home: &Path) -> &'static str {
    let Ok(text) = fs::read_to_string(home.join("config.toml")) else {
        return QUOTA_BASES[0];
    };
    let mut in_provider = false;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(name) = table_name(line) {
            let name: String = name.chars().filter(|c| !c.is_whitespace()).collect();
            in_provider = name == PROVIDER_TABLE;
            continue;
        }
        if !in_provider {
            continue;
        }
        if let Some(value) = base_url(line) {
            let value = value.trim().trim_end_matches('/');
            return QUOTA_BASES
                .into_iter()
                .find(|base| *base == value)
                .unwrap_or(QUOTA_BASES[0]);
        }
    }
    QUOTA_BASES[0]
}

/// Fields as Kimi 2.6 parses them (`parseQuotaUsages`): `usages.limit_5h`, `limit_7d` and
/// `limit_month_total`. A window lacking a ratio or reset time is left out rather than estimated.
pub fn parse_quota(payload: &Value, observed_at: &str) -> Option<RateLimits> {
    let usages = payload.get("usages")?.as_object()?;
    let mut windows = Vec::new();
    for (key, window_minutes, period) in [
        ("limit_5h", 300, None),
        ("limit_7d", 10_080, None),
        ("limit_month_total", 0, Some("月")),
    ] {
        let Some(Value::Object(entry)) = usages.get(key) else {
            continue;
        };
        let ratio = match entry.get("used_ratio") {
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) if !text.trim().is_empty() => text.trim().parse().ok(),
            _ => None,
        };
        let resets_at = entry
            .get("reset_time")
            .and_then(Value::as_str)
            .and_then(parse_iso_seconds);
        let (Some(ratio), Some(resets_at)) = (ratio.filter(|r: &f64| r.is_finite()), resets_at)
        else {
            continue;
        };
        if resets_at <= 0 {
            continue;
        }
        windows.push(RateWindow {
            window_minutes,
            period: period.map(str::to_owned),
            used_percent: (ratio.clamp(0.0, 1.0) * 100.0).round(),
            resets_at,
        });
    }
    (!windows.is_empty()).then(|| RateLimits {
        observed_at: observed_at.to_owned(),
        source: Some(RateLimitSource::Account),
        windows,
    })
}

#[derive(Debug, Default)]
struct Entry {
    limits: Option<RateLimits>,
    fetched_at: u64,
    attempt_at: Option<u64>,
    in_flight: bool,
}

/// One cache per Kimi data directory, shared by its sessions: at most one request per refresh
/// interval, and a result older than [`QUOTA_MAX_AGE_MS`] is no longer shown. Callers poll only
/// while a Kimi foreground session is alive.
#[derive(Debug, Default)]
pub struct KimiQuota {
    entries: Mutex<HashMap<PathBuf, Entry>>,
}

impl KimiQuota {
    pub fn new() -> Self {
        Self::default()
    }

    /// The last result for `home` (the Kimi data directory), while it is fresh enough to show.
    pub fn limits(&self, home: &Path, now_ms: u64) -> Option<RateLimits> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.get(home)?;
        let limits = entry.limits.as_ref()?;
        (now_ms.saturating_sub(entry.fetched_at) <= QUOTA_MAX_AGE_MS).then(|| limits.clone())
    }

    /// Refreshes `home` when due, blocking for the request (at most 8 seconds); run it off any
    /// latency-sensitive thread. A concurrent call while one is in flight returns at once. A
    /// failed refresh keeps the last result until it is too old to show.
    pub fn poll(&self, home: &Path, http: &dyn HttpClient, now_ms: u64) {
        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let entry = entries.entry(home.to_owned()).or_default();
            let due = entry
                .attempt_at
                .is_none_or(|at| now_ms.saturating_sub(at) >= QUOTA_REFRESH_MS);
            if entry.in_flight || !due {
                return;
            }
            entry.attempt_at = Some(now_ms);
            entry.in_flight = true;
        }
        let limits = fetch(home, http, now_ms);
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(home) {
            if let Some(limits) = limits {
                entry.limits = Some(limits);
                entry.fetched_at = now_ms;
            }
            entry.in_flight = false;
        }
    }
}

fn fetch(home: &Path, http: &dyn HttpClient, now_ms: u64) -> Option<RateLimits> {
    let token = access_token(home, now_ms)?;
    let url = format!("{}/usages", quota_base(home));
    let authorization = format!("Bearer {token}");
    let response = http
        .get(
            &url,
            &[
                ("Authorization", authorization.as_str()),
                ("Accept", "application/json"),
            ],
            FETCH_TIMEOUT,
        )
        .ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let payload: Value = serde_json::from_slice(&response.body).ok()?;
    parse_quota(&payload, &iso_from_ms(now_ms))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `2026-11-19T12:00:00.000Z`, as JavaScript `toISOString` writes it.
pub(super) fn iso_from_ms(ms: u64) -> String {
    let ms = i64::try_from(ms).unwrap_or(i64::MAX);
    let (days, rest) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000
    )
}

/// Seconds since the epoch of an ISO 8601 date (`YYYY-MM-DD`, UTC) or date-time with an explicit
/// offset (`YYYY-MM-DDTHH:MM[:SS[.fff]](Z|±HH:MM)`); fractions are dropped. A date-time without an
/// offset means local time to JavaScript and is refused rather than guessed.
pub(super) fn parse_iso_seconds(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let digits = bytes.get(range)?;
        digits
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| digits.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
    };
    let year = number(0..4)?;
    let month = number(5..7)?;
    let day = number(8..10)?;
    if bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }
    let date = days_from_civil(year, month, day) * 86_400;
    if bytes.len() == 10 {
        return Some(date);
    }
    if !matches!(bytes.get(10), Some(b'T' | b't')) || bytes.get(13) != Some(&b':') {
        return None;
    }
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let mut index = 16;
    let mut second = 0;
    if bytes.get(index) == Some(&b':') {
        second = number(17..19)?;
        index = 19;
        if bytes.get(index) == Some(&b'.') {
            index += 1;
            let start = index;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            if index == start {
                return None;
            }
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let offset = match bytes.get(index)? {
        b'Z' | b'z' if index + 1 == bytes.len() => 0,
        sign @ (b'+' | b'-') if index + 6 == bytes.len() && bytes[index + 3] == b':' => {
            let hours = number(index + 1..index + 3)?;
            let minutes = number(index + 4..index + 6)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = hours * 3600 + minutes * 60;
            if *sign == b'+' { offset } else { -offset }
        }
        _ => return None,
    };
    Some(date + hour * 3600 + minute * 60 + second - offset)
}

#[cfg(test)]
mod tests;
