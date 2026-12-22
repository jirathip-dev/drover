pub mod anvil;
pub mod fake;
pub mod forgejo;
pub mod github;

use crate::config::{ProviderKind, RepoConfig};
use crate::model::{CheckState, HostIssue, HostPr, PendingMerge};
use anyhow::Result;
use drover_laws::merge::MayMerge;
use serde_json::Value;

/// A refused or unconfirmed merge needs fresh host state, not a rebase lane.
#[derive(Debug)]
pub(crate) struct MergeDeferred(pub String);

impl std::fmt::Display for MergeDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MergeDeferred {}

/// The host definitely refused a merge without landing anything: the saved merge intent is void.
#[derive(Debug)]
pub(crate) struct MergeRefused(pub String);

impl std::fmt::Display for MergeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MergeRefused {}

pub trait RepoHost: Send + Sync {
    fn provider_name(&self) -> &'static str;
    /// Recent issues, as one bounded host page: what the drive loop, asks and listings need every tick.
    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>>;
    /// Every issue of the repo, open and closed, however many pages that is. Costly on a big repo: only for
    /// infrequent jobs (the daily `rethink`) that must see the whole history, never a per-tick path.
    fn list_all_issues(&self) -> Result<Vec<HostIssue>> {
        self.list_issues(false)
    }
    fn get_issue(&self, number: u64) -> Result<HostIssue>;
    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue>;
    fn comment_issue(&self, number: u64, body: &str) -> Result<()>;
    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()>;
    fn close_issue(&self, number: u64) -> Result<()>;
    /// Add `labels` to the issue, keeping the ones it has.
    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()>;

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>>;
    /// Every open PR of the repo across all host pages. Used by drive adoption and external PR status so older
    /// open PRs are never hidden behind newer closed PRs or a single-page listing cap.
    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        self.list_prs(true)
    }
    fn get_pr(&self, number: u64) -> Result<HostPr>;
    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr>;
    /// Edit PR `pr_number` in one request: its title when `title` is given, its body when `body` is. A field not
    /// given is not sent, so the host keeps it as it is.
    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()>;
    /// Mark a draft PR ready for review on the host.
    fn mark_pr_ready(&self, pr_number: u64) -> Result<()>;
    fn pr_diff(&self, number: u64) -> Result<String>;
    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState>;
    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()>;
    /// Merge the reviewed `target` at the granted head. Success means the host confirmed that exact PR landed.
    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()>;
}

pub fn build_host(cfg: &RepoConfig) -> Result<Box<dyn RepoHost>> {
    match cfg.provider {
        ProviderKind::Anvil => Ok(Box::new(anvil::AnvilHost::from_config(cfg)?)),
        ProviderKind::Forgejo => Ok(Box::new(forgejo::ForgejoHost::from_config(cfg)?)),
        ProviderKind::Github => Ok(Box::new(github::GithubHost::from_config(cfg)?)),
    }
}

/// The JSON a PR edit sends: only the fields given, so an edit never blanks (or races on) the other one.
pub(crate) fn pr_edit_payload(title: Option<&str>, body: Option<&str>) -> Value {
    let mut obj = serde_json::Map::new();
    if let Some(b) = body {
        obj.insert("body".into(), Value::from(b));
    }
    if let Some(t) = title {
        obj.insert("title".into(), Value::from(t));
    }
    Value::Object(obj)
}

/// Every item of a paged host listing: `fetch(page)` (1-based) until a page comes back empty.
///
/// Hosts cap one page (Forgejo at its `MAX_RESPONSE_ITEMS`, often below the asked `limit`), so a short page is not
/// the end: only an empty one is. A page whose items (by `key`) were all seen already also ends it, so a host that
/// ignores `page` can't loop forever.
pub(crate) fn collect_pages<T>(
    key: impl Fn(&T) -> u64,
    mut fetch: impl FnMut(u32) -> Result<Vec<T>>,
) -> Result<Vec<T>> {
    let mut out: Vec<T> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut page = 1u32;
    loop {
        let items = fetch(page)?;
        let fresh: Vec<T> = items.into_iter().filter(|i| seen.insert(key(i))).collect();
        if fresh.is_empty() {
            return Ok(out);
        }
        out.extend(fresh);
        page = page
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("host listing has too many pages"))?;
    }
}

/// Read a host timestamp that is either unix seconds or an RFC 3339 string (0 when neither).
pub(crate) fn parse_timestamp(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str().and_then(parse_rfc3339)).unwrap_or(0)
}

/// Parse an RFC 3339 / ISO 8601 UTC-or-offset timestamp (`2026-12-19T10:00:00Z`) to unix seconds.
pub(crate) fn parse_rfc3339(s: &str) -> Option<i64> {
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
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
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

/// `YYYY-MM-DD` (UTC) of unix time `ts`: the inverse of [`days_from_civil`] (Howard Hinnant's algorithm).
pub(crate) fn civil_date(ts: i64) -> String {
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

#[cfg(test)]
mod tests {
    use super::{civil_date, collect_pages, days_from_civil, parse_rfc3339, parse_timestamp, pr_edit_payload};

    #[test]
    fn a_pr_edit_sends_the_title_only_when_given() {
        assert_eq!(pr_edit_payload(None, Some("b")), json!({ "body": "b" }));
        assert_eq!(
            pr_edit_payload(Some("t"), Some("")),
            json!({ "body": "", "title": "t" })
        );
        assert_eq!(
            pr_edit_payload(Some("t"), None),
            json!({ "title": "t" }),
            "a title edit sends no body"
        );
    }

    #[test]
    fn civil_date_inverts_days_from_civil() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(1_797_674_400), "2026-12-19");
        assert_eq!(civil_date(951_782_400), "2000-02-29");
        for (y, m, d) in [(1999, 12, 31), (2024, 2, 29), (2026, 3, 1), (2100, 1, 1)] {
            let ts = days_from_civil(y, m, d).map(|days| days * 86_400 + 3_599);
            assert_eq!(ts.map(civil_date), Some(format!("{y:04}-{m:02}-{d:02}")));
        }
    }
    use anyhow::Result;
    use serde_json::json;

    #[test]
    fn collects_every_page_past_the_first_hundred() -> Result<()> {
        // 50 per page, as a Forgejo capped below the asked limit serves them.
        let all: Vec<u32> = (1..=230).collect();
        let pages = |page: u32| -> Result<Vec<u32>> {
            let start = usize::try_from(page.saturating_sub(1))?.saturating_mul(50);
            Ok(all.iter().skip(start).take(50).copied().collect())
        };
        let key = |n: &u32| u64::from(*n);
        assert_eq!(collect_pages(key, pages)?, all);
        // A host that ignores `page` ends after its one page instead of looping.
        assert_eq!(collect_pages(key, |_| Ok(vec![1, 2, 3]))?, vec![1, 2, 3]);
        assert!(collect_pages(key, |_| -> Result<Vec<u32>> { Err(anyhow::anyhow!("down")) }).is_err());
        Ok(())
    }

    #[test]
    fn parses_host_timestamps() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-12-19T10:00:00Z"), Some(1_797_674_400));
        assert_eq!(parse_rfc3339("2026-12-19T12:00:00+02:00"), Some(1_797_674_400));
        assert_eq!(parse_rfc3339("2026-12-19T10:00:00.123Z"), Some(1_797_674_400));
        assert_eq!(parse_rfc3339("2026-12-19"), Some(1_797_638_400));
        assert_eq!(parse_rfc3339("nope"), None);
        assert_eq!(parse_timestamp(&json!(1_797_673_628)), 1_797_673_628);
        assert_eq!(parse_timestamp(&json!("1970-01-02T00:00:00Z")), 86_400);
        assert_eq!(parse_timestamp(&json!(null)), 0);
    }
}
