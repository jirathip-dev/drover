use serde_json::Value;

pub use drover_har::time::{days_from_civil, parse_rfc3339};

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
}
