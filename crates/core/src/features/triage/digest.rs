use crate::model::HostIssue;
use crate::rethink::digest_title;
use anyhow::{bail, Result};

const STRAY_PREFIX: &str = "follow-up:";
const ANY_DIGEST_PREFIX: &str = "follow-ups:";
const LINE_BODY_MAX: usize = 2048;

fn is_open(issue: &HostIssue) -> bool {
    issue.state.eq_ignore_ascii_case("open")
}

pub(super) fn stray_text(title: &str) -> Option<&str> {
    let (head, rest) = title.split_at_checked(STRAY_PREFIX.len())?;
    head.eq_ignore_ascii_case(STRAY_PREFIX)
        .then(|| rest.trim_start_matches([':', ' ', '-']).trim())
}

pub(super) fn too_long_for_a_line(stray: &HostIssue) -> Option<String> {
    let len = stray.body.len();
    (len > LINE_BODY_MAX).then(|| format!("has a body of {len} bytes, too much for one digest line"))
}

pub(super) fn other_digests<'i>(issues: &'i [HostIssue], repo: &str) -> Vec<&'i HostIssue> {
    let title = digest_title(repo);
    issues
        .iter()
        .filter(|i| is_open(i) && i.title != title)
        .filter(|i| i.title.to_ascii_lowercase().starts_with(ANY_DIGEST_PREFIX))
        .collect()
}

pub(super) fn find_digest(issues: &[HostIssue], repo: &str) -> Result<Option<HostIssue>> {
    let title = digest_title(repo);
    if let Some(digest) = issues.iter().find(|i| is_open(i) && i.title == title) {
        return Ok(Some(digest.clone()));
    }
    let others: Vec<String> = other_digests(issues, repo)
        .iter()
        .map(|i| format!("#{} `{}`", i.number, i.title))
        .collect();
    if others.is_empty() {
        return Ok(None);
    }
    bail!(
        "`{repo}` has no open `{title}` issue, but it has {}: if the repo was renamed, retitle its digest to `{title}`; if not, close it. Then run this again",
        others.join(", ")
    )
}
