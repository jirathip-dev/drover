use crate::model::{is_forbidden_head_branch, HostPr, QueueEntry};

fn title_mentions_issue_exact(title: &str, issue: u64) -> bool {
    let needle = format!("#{issue}");
    let bytes = title.as_bytes();
    let mut start = 0;
    while let Some(rel) = title[start..].find(&needle) {
        let idx = start + rel;
        let before_ok = idx == 0 || !bytes.get(idx.saturating_sub(1)).is_some_and(u8::is_ascii_alphanumeric);
        let after = idx + needle.len();
        let after_ok = !bytes.get(after).is_some_and(u8::is_ascii_digit);
        if before_ok && after_ok {
            return true;
        }
        start = after;
    }
    false
}

#[must_use]
pub(crate) fn match_pr_for_issue(issue: u64, integration: &str, prs: &[HostPr]) -> Option<HostPr> {
    find_pr_for_issue(issue, prs, |p| {
        p.state.eq_ignore_ascii_case("open") && p.same_repo && !is_forbidden_head_branch(&p.head_branch, integration)
    })
}

#[must_use]
pub(crate) fn linked_pr(issue: u64, prs: &[HostPr], wanted: impl Fn(&HostPr) -> bool) -> Option<HostPr> {
    find_pr_for_issue(issue, prs, &wanted)
        .or_else(|| prs.iter().find(|p| wanted(p) && pr_links_issue(p, issue)).cloned())
}

pub(crate) fn unrecorded_pr(entry: &QueueEntry, prs: &[HostPr]) -> Option<HostPr> {
    let wanted = |p: &HostPr| {
        p.state.eq_ignore_ascii_case("open")
            && p.same_repo
            && !is_forbidden_head_branch(&p.head_branch, "")
            && !entry.workflow.declined_prs.contains(&p.number)
    };
    let own = default_impl_branch(entry);
    prs.iter()
        .find(|p| wanted(p) && p.head_branch == own)
        .cloned()
        .or_else(|| linked_pr(entry.issue, prs, wanted))
}

fn find_pr_for_issue(issue: u64, prs: &[HostPr], wanted: impl Fn(&HostPr) -> bool) -> Option<HostPr> {
    let found: Vec<&HostPr> = prs.iter().filter(|p| wanted(p)).collect();

    if let Some(pr) = found.iter().find(|p| p.issue == Some(issue)) {
        return Some((*pr).clone());
    }

    let unowned: Vec<&HostPr> = found.into_iter().filter(|p| p.issue.is_none()).collect();

    let branch_markers = [
        format!("issue-{issue}"),
        format!("drover/{issue}"),
        format!("fix/{issue}"),
        format!("feat/{issue}"),
    ];
    if let Some(pr) = unowned.iter().find(|p| {
        let b = p.head_branch.to_ascii_lowercase();
        branch_markers.iter().any(|m| b == *m || b.ends_with(&format!("/{m}")))
    }) {
        return Some((*pr).clone());
    }

    unowned
        .iter()
        .find(|p| title_mentions_issue_exact(&p.title, issue))
        .map(|p| (*p).clone())
}

pub(crate) const CLOSING_KEYWORDS: [&str; 9] = [
    "closes", "closed", "close", "fixes", "fixed", "fix", "resolves", "resolved", "resolve",
];

#[must_use]
pub(crate) fn closing_issues(text: &str) -> Vec<u64> {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while bytes.get(i).is_some() {
        let before_ok = i == 0
            || !bytes
                .get(i.saturating_sub(1))
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if before_ok {
            let rest = lower.get(i..).unwrap_or("");
            if let Some(kw) = CLOSING_KEYWORDS.iter().find(|k| rest.starts_with(**k)) {
                let mut pos = i + kw.len();
                let mut saw_sep = false;
                while let Some(&b) = lower_bytes.get(pos) {
                    if b.is_ascii_whitespace() || b == b':' {
                        saw_sep = true;
                        pos += 1;
                    } else {
                        break;
                    }
                }
                if saw_sep && lower_bytes.get(pos) == Some(&b'#') {
                    pos += 1;
                    let digit_start = pos;
                    while lower_bytes.get(pos).is_some_and(u8::is_ascii_digit) {
                        pos += 1;
                    }
                    let after_ok = !lower_bytes.get(pos).is_some_and(u8::is_ascii_alphanumeric);
                    if after_ok {
                        if let Some(n) = text.get(digit_start..pos).and_then(|s| s.parse::<u64>().ok()) {
                            if n > 0 && !out.contains(&n) {
                                out.push(n);
                            }
                            i = pos;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

#[must_use]
pub(crate) fn pr_linked_issue(pr: &HostPr) -> Option<u64> {
    pr.issue.or_else(|| closing_issues(&pr.body).into_iter().next())
}

#[must_use]
pub(crate) fn pr_links_issue(pr: &HostPr, issue: u64) -> bool {
    if let Some(linked) = pr.issue {
        return linked == issue;
    }
    closing_issues(&pr.body).contains(&issue)
}

pub(crate) fn default_impl_branch(entry: &QueueEntry) -> String {
    entry
        .workflow
        .impl_branch
        .clone()
        .unwrap_or_else(|| format!("drover/issue-{}", entry.issue))
}
