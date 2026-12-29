use serde_json::Value;

/// Parse an RFC 3339 / ISO 8601 UTC-or-offset timestamp (`2026-12-19T10:00:00Z`) to unix seconds.
#[must_use]
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' ']).unwrap_or((s, "00:00:00Z"));
    let mut d = date.splitn(3, '-').map(str::parse::<i64>);
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (time, offset_secs) = split_offset(rest)?;
    let mut t = time.splitn(3, ':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next().unwrap_or("0").parse().ok()?;
    let sec: i64 = t.next().unwrap_or("0").split('.').next()?.parse().ok()?;
    Some(days_from_civil(y, m, day)? * 86_400 + h * 3600 + mi * 60 + sec - offset_secs)
}

fn split_offset(rest: &str) -> Option<(&str, i64)> {
    if let Some(t) = rest.strip_suffix(['Z', 'z']) {
        return Some((t, 0));
    }
    let Some(pos) = rest.rfind(['+', '-']) else {
        return Some((rest, 0));
    };
    let (t, off) = rest.split_at(pos);
    let sign = if off.starts_with('-') { -1 } else { 1 };
    let mut parts = off.get(1..)?.splitn(2, ':');
    let oh: i64 = parts.next()?.parse().ok()?;
    let om: i64 = parts.next().unwrap_or("0").parse().ok()?;
    Some((t, sign * (oh * 3600 + om * 60)))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
#[must_use]
pub fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[must_use]
pub fn parse_timestamp(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str().and_then(parse_rfc3339)).unwrap_or(0)
}

#[must_use]
pub fn civil_date(ts: i64) -> String {
    let z = ts.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Format unix timestamp (seconds) as UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn format_utc_timestamp(ts: i64) -> String {
    let date = civil_date(ts);
    let secs = ts.rem_euclid(86_400);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{date}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_and_parse_timestamp_work() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(1_797_674_400), "2026-12-19");
        assert_eq!(parse_timestamp(&serde_json::json!(42)), 42);
        assert_eq!(parse_timestamp(&serde_json::json!("1970-01-01T00:00:10Z")), 10);
    }

    #[test]
    fn parses_utc_offset_fractional_and_date_only_timestamps() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-12-19T10:00:00Z"), Some(1_797_674_400));
        assert_eq!(parse_rfc3339("2026-12-19T12:00:00+02:00"), Some(1_797_674_400));
        assert_eq!(parse_rfc3339("2026-12-19T10:00:00.123Z"), Some(1_797_674_400));
        assert_eq!(parse_rfc3339("2026-12-19"), Some(1_797_638_400));
        assert_eq!(parse_rfc3339("nope"), None);
        assert_eq!(days_from_civil(2026, 13, 1), None);
    }
}
