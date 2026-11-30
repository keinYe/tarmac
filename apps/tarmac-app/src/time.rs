//! Timestamp parsing plus historical local civil-day boundaries.

use jiff::{civil::Date, tz::TimeZone};

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Build half-open UTC boundaries for consecutive local civil days.
#[allow(dead_code)] // Consumed by the dashboard view in Goal A5.
pub fn civil_day_boundaries(
    start: Date,
    days: usize,
    zone: &TimeZone,
) -> Result<Vec<i64>, jiff::Error> {
    let mut boundaries = Vec::with_capacity(days.saturating_add(1));
    for offset in 0..=days {
        let date = start.checked_add(jiff::Span::new().days(offset as i64))?;
        let midnight = date.at(0, 0, 0, 0);
        let timestamp = zone.to_ambiguous_timestamp(midnight).compatible()?;
        boundaries.push(timestamp.as_millisecond());
    }
    Ok(boundaries)
}

/// The dashboard's default year: the previous year's corresponding date plus one day.
#[allow(dead_code)] // Consumed by the dashboard view in Goal A5.
pub fn rolling_year_boundaries(today: Date, zone: &TimeZone) -> Result<Vec<i64>, jiff::Error> {
    let prior_year = today.year() - 1;
    let start = Date::new(prior_year, today.month(), today.day())
        .or_else(|_| Date::new(prior_year, today.month(), today.day().min(28)))?
        .tomorrow()?;
    let days = start.until(today)?.get_days() as usize + 1;
    civil_day_boundaries(start, days, zone)
}

#[allow(dead_code)] // Dashboard initialization needs to display UTC fallback in Goal A5.
pub fn system_time_zone() -> (TimeZone, bool) {
    TimeZone::try_system().map_or((TimeZone::UTC, false), |zone| (zone, true))
}

/// Parses RFC 3339 / ISO-8601 timestamps into Unix epoch milliseconds.
pub fn parse_iso_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_digits(bytes, 0, 4)? as i64;
    let month = parse_digits(bytes, 5, 2)? as i64;
    let day = parse_digits(bytes, 8, 2)? as i64;
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let mut pos = 10;
    let (hour, minute, second, millis, offset_minutes) = if pos < bytes.len() {
        if bytes[pos] != b'T' && bytes[pos] != b't' && bytes[pos] != b' ' {
            return None;
        }
        pos += 1;
        if pos + 5 > bytes.len() || bytes[pos + 2] != b':' {
            return None;
        }
        let hour = parse_digits(bytes, pos, 2)? as i64;
        let minute = parse_digits(bytes, pos + 3, 2)? as i64;
        pos += 5;
        let second = if pos + 3 <= bytes.len() && bytes[pos] == b':' {
            let s = parse_digits(bytes, pos + 1, 2)? as i64;
            pos += 3;
            s
        } else {
            0
        };
        if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
            return None;
        }
        let millis = if pos < bytes.len() && bytes[pos] == b'.' {
            pos += 1;
            let start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == start {
                return None;
            }
            parse_millis(&bytes[start..pos])
        } else {
            0
        };
        let offset = if pos == bytes.len()
            || ((bytes[pos] == b'Z' || bytes[pos] == b'z') && pos + 1 == bytes.len())
        {
            0
        } else if (bytes[pos] == b'+' || bytes[pos] == b'-')
            && pos + 6 == bytes.len()
            && bytes[pos + 3] == b':'
        {
            let sign = if bytes[pos] == b'-' { -1 } else { 1 };
            let oh = parse_digits(bytes, pos + 1, 2)? as i64;
            let om = parse_digits(bytes, pos + 4, 2)? as i64;
            if oh > 23 || om > 59 {
                return None;
            }
            sign * (oh * 60 + om)
        } else {
            return None;
        };
        (hour, minute, second, millis, offset)
    } else {
        (0, 0, 0, 0, 0)
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_minutes * 60;
    Some(secs * 1_000 + millis)
}

fn parse_digits(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
    let slice = bytes.get(start..start + len)?;
    let mut val = 0u32;
    for &b in slice {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val * 10 + u32::from(b - b'0');
    }
    Some(val)
}

fn parse_millis(digits: &[u8]) -> i64 {
    let mut val = 0i64;
    for idx in 0..3 {
        let d = digits.get(idx).map_or(0, |&b| i64::from(b - b'0'));
        val = val * 10 + d;
    }
    val
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm.
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm: returns `(year, month, day, hour, minute)`.
pub fn civil_from_ms(at_ms: i64, utc_offset_minutes: i32) -> (i64, u32, u32, u32, u32) {
    let shifted_secs = at_ms.div_euclid(1_000) + i64::from(utc_offset_minutes) * 60;
    let days = shifted_secs.div_euclid(86_400);
    let secs_of_day = shifted_secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3_600) as u32;
    let minute = ((secs_of_day % 3_600) / 60) as u32;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32, hour, minute)
}

pub fn format_clock(at_ms: i64, utc_offset_minutes: i32) -> String {
    let (_, _, _, hour, minute) = civil_from_ms(at_ms, utc_offset_minutes);
    format!("{hour:02}:{minute:02}")
}

pub fn format_datetime(at_ms: i64, utc_offset_minutes: i32) -> String {
    let (year, month, day, hour, minute) = civil_from_ms(at_ms, utc_offset_minutes);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

pub fn format_time_hhmm(iso: &str, utc_offset_minutes: i32) -> String {
    match parse_iso_ms(iso) {
        Some(ms) => format_clock(ms, utc_offset_minutes),
        None => "????".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_utc_and_offsets() {
        let ms = parse_iso_ms("2026-11-21T15:04:00Z").unwrap();
        assert_eq!(format_clock(ms, 480), "23:04");
        assert_eq!(format_clock(ms, -300), "10:04");
        assert_eq!(format_clock(ms, 330), "20:34");
        assert_eq!(format_clock(ms, 600), "01:04");
        assert_eq!(format_clock(ms, -210), "11:34");
        assert_eq!(format_time_hhmm("bad-iso", 0), "????");
    }

    #[test]
    fn civil_boundaries_follow_historical_timezone_and_leap_days() {
        let zone = TimeZone::get("America/New_York").unwrap();
        let spring = civil_day_boundaries(Date::new(2024, 3, 9).unwrap(), 3, &zone).unwrap();
        assert_eq!(spring[1] - spring[0], 24 * 60 * 60 * 1000);
        assert_eq!(spring[2] - spring[1], 23 * 60 * 60 * 1000);
        assert_eq!(spring[3] - spring[2], 24 * 60 * 60 * 1000);

        let fall = civil_day_boundaries(Date::new(2024, 11, 2).unwrap(), 3, &zone).unwrap();
        assert_eq!(fall[2] - fall[1], 25 * 60 * 60 * 1000);

        let leap =
            civil_day_boundaries(Date::new(2024, 2, 28).unwrap(), 3, &TimeZone::UTC).unwrap();
        assert_eq!(leap[3] - leap[0], 3 * 24 * 60 * 60 * 1000);
    }

    #[test]
    fn rolling_year_has_today_as_last_boundary_and_monday_week_anchor() {
        let today = Date::new(2026, 11, 29).unwrap();
        let boundaries = rolling_year_boundaries(today, &TimeZone::UTC).unwrap();
        assert_eq!(boundaries.len(), 366);
        let leap_cutoff =
            rolling_year_boundaries(Date::new(2025, 2, 28).unwrap(), &TimeZone::UTC).unwrap();
        let leap_start =
            civil_day_boundaries(Date::new(2024, 2, 29).unwrap(), 1, &TimeZone::UTC).unwrap()[0];
        assert_eq!(leap_cutoff[0], leap_start);
        assert_eq!(leap_cutoff.len(), 367);
        assert_eq!(
            Date::new(2025, 11, 30).unwrap().weekday(),
            jiff::civil::Weekday::Sunday
        );
        assert_eq!(
            Date::new(2026, 11, 23).unwrap().weekday(),
            jiff::civil::Weekday::Monday
        );
    }
}
