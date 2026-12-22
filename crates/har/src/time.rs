//! RFC 3339 timestamp parsing shared by HAR `startedDateTime` and drover's host timestamps.

/// Parse an RFC 3339 / ISO 8601 UTC-or-offset timestamp (`2026-12-19T10:00:00Z`) to unix seconds.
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

#[cfg(test)]
mod tests {
    use super::{days_from_civil, parse_rfc3339};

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
