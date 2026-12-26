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
pub fn match_pr_for_issue(issue: u64, integration: &str, prs: &[HostPr]) -> Option<HostPr> {
    find_pr_for_issue(issue, prs, |p| {
        p.state.eq_ignore_ascii_case("open") && p.same_repo && !is_forbidden_head_branch(&p.head_branch, integration)
    })
}

#[must_use]
pub fn linked_pr(issue: u64, prs: &[HostPr], wanted: impl Fn(&HostPr) -> bool) -> Option<HostPr> {
    find_pr_for_issue(issue, prs, &wanted)
        .or_else(|| prs.iter().find(|p| wanted(p) && pr_links_issue(p, issue)).cloned())
}

pub fn unrecorded_pr(entry: &QueueEntry, prs: &[HostPr]) -> Option<HostPr> {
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

pub const CLOSING_KEYWORDS: [&str; 9] = [
    "closes", "closed", "close", "fixes", "fixed", "fix", "resolves", "resolved", "resolve",
];

#[must_use]
pub fn closing_issues(text: &str) -> Vec<u64> {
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
pub fn pr_linked_issue(pr: &HostPr) -> Option<u64> {
    pr.issue.or_else(|| closing_issues(&pr.body).into_iter().next())
}

#[must_use]
pub fn pr_links_issue(pr: &HostPr, issue: u64) -> bool {
    if let Some(linked) = pr.issue {
        return linked == issue;
    }
    closing_issues(&pr.body).contains(&issue)
}

pub fn default_impl_branch(entry: &QueueEntry) -> String {
    entry
        .workflow
        .impl_branch
        .clone()
        .unwrap_or_else(|| format!("drover/issue-{}", entry.issue))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::IssueStage;
    use crate::test_support::queue_entry;
    use std::slice::from_ref;

    fn unowned_pr(title: &str) -> HostPr {
        HostPr {
            number: 90,
            title: title.into(),
            state: "open".into(),
            head_branch: "misc".into(),
            same_repo: true,
            ..HostPr::default()
        }
    }

    fn title_matches(title: &str) -> bool {
        match_pr_for_issue(12, "staging", &[unowned_pr(title)]).is_some()
    }

    #[test]
    fn a_title_matches_only_a_word_bounded_issue_token() {
        for title in ["#12 first", "Fix #12", "Fix #12: gadget", "(#12)", "Fix #123 and #12"] {
            assert!(title_matches(title), "{title}");
        }
        for title in ["Fix #123", "Fix a#12", "Fix 9#12", "Fix #1", "no issue"] {
            assert!(!title_matches(title), "{title}");
        }
    }

    #[test]
    fn a_branch_named_for_the_issue_matches_whole_or_after_a_slash() {
        let matches = |branch: &str| {
            let pr = HostPr {
                head_branch: branch.into(),
                ..unowned_pr("Other work")
            };
            match_pr_for_issue(12, "staging", &[pr]).is_some()
        };
        for branch in ["issue-12", "drover/12", "fix/12", "Feat/12", "guy/issue-12"] {
            assert!(matches(branch), "{branch}");
        }
        for branch in ["issue-123", "my-issue-12", "fix/12-more", "12"] {
            assert!(!matches(branch), "{branch}");
        }
    }

    #[test]
    fn match_pr_for_issue_and_closing_issues_edges() {
        let mut closed = unowned_pr("Fix #12");
        closed.state = "closed".into();
        assert!(match_pr_for_issue(12, "staging", &[closed]).is_none());

        let mut fork = unowned_pr("Fix #12");
        fork.same_repo = false;
        assert!(match_pr_for_issue(12, "staging", &[fork]).is_none());

        assert!(match_pr_for_issue(12, "staging", &[unowned_pr("Fix #12")]).is_some());

        assert_eq!(closing_issues("fixes#12"), Vec::<u64>::new());
        assert_eq!(closing_issues("fixes 12"), Vec::<u64>::new());
        assert_eq!(closing_issues("fixes # "), Vec::<u64>::new());
        assert_eq!(closing_issues("Fixes #12 and closes: #13"), vec![12, 13]);
    }

    #[test]
    fn closing_issues_parses_keywords_case_insensitively_and_enforces_word_boundaries() {
        assert_eq!(closing_issues("Closes #42"), vec![42]);
        assert_eq!(closing_issues("closes: #42"), vec![42]);
        assert_eq!(
            closing_issues("Work in progress.\nFixes #7, resolves #8 and FIXED #9.\nClose #10, resolved: #11"),
            vec![7, 8, 9, 10, 11]
        );
        assert_eq!(closing_issues("Fixes #42\nCloses #42"), vec![42]);
        assert_eq!(closing_issues("Related #42 and See #7"), Vec::<u64>::new());
        assert_eq!(closing_issues("unfixes #42"), Vec::<u64>::new());
        assert_eq!(closing_issues("Fixes a#42"), Vec::<u64>::new());
        assert_eq!(closing_issues("Fixes #0"), Vec::<u64>::new());
        assert_eq!(closing_issues("Fixes #420"), vec![420]);
        assert!(!closing_issues("Fixes #420").contains(&42));
    }

    #[test]
    fn pr_matcher_prefers_pr_issue_ignores_closed_merged_and_foreign_mentions() {
        let mk = |number: u64, issue: Option<u64>, state: &str, branch: &str, title: &str, body: &str| HostPr {
            number,
            issue,
            title: title.into(),
            body: body.into(),
            state: state.into(),
            head_branch: branch.into(),
            head_sha: "b".repeat(40),
            base_branch: "staging".into(),
            same_repo: true,
            mergeable: true,
            draft: false,
            author: None,
            url: format!("https://anvil.local/prs/{number}"),
            ..HostPr::default()
        };

        let prs = vec![
            mk(
                4922,
                Some(4919),
                "merged",
                "issue-4919",
                "Other (#4919)",
                "Related #4920",
            ),
            mk(
                5000,
                Some(3791),
                "closed",
                "issue-3791",
                "Closed PR",
                "Touches #4901 and #4887",
            ),
            mk(5010, Some(5007), "open", "issue-5007", "Work for #5007 (see #5009)", ""),
            mk(6000, None, "open", "misc-branch", "Fix #49010", ""),
            mk(5099, Some(4901), "open", "custom-branch", "Unrelated title", ""),
        ];

        assert_eq!(match_pr_for_issue(4920, "staging", &prs), None);
        assert_eq!(match_pr_for_issue(4887, "staging", &prs), None);
        assert_eq!(match_pr_for_issue(5009, "staging", &prs), None);
        assert_eq!(match_pr_for_issue(4901, "staging", &prs).map(|p| p.number), Some(5099));
    }

    #[test]
    fn a_linked_pr_is_found_by_its_closing_line_only_after_every_other_match() {
        let closes = HostPr {
            body: "Closes #12".into(),
            ..unowned_pr("Other work")
        };
        let titled = HostPr {
            number: 91,
            ..unowned_pr("Fix #12")
        };
        let owned = HostPr {
            issue: Some(7),
            ..closes.clone()
        };
        let open = |p: &HostPr| p.state == "open";
        let found = |prs: &[HostPr]| linked_pr(12, prs, open).map(|p| p.number);
        assert_eq!(found(from_ref(&closes)), Some(90));
        assert_eq!(found(&[closes.clone(), titled]), Some(91));
        assert_eq!(found(from_ref(&owned)), None);
        assert_eq!(linked_pr(12, from_ref(&closes), |_| false), None);

        assert!(pr_links_issue(&closes, 12) && !pr_links_issue(&closes, 13));
        assert!(pr_links_issue(&owned, 7) && !pr_links_issue(&owned, 12));
        assert_eq!(pr_linked_issue(&closes), Some(12));
        assert_eq!(pr_linked_issue(&owned), Some(7));
        assert_eq!(pr_linked_issue(&unowned_pr("Fix #12")), None);
    }

    #[test]
    fn an_unrecorded_pr_is_the_entrys_own_branch_first_and_never_a_declined_one() {
        let mut entry = queue_entry("demo", 12, 1, IssueStage::Queued);
        assert_eq!(default_impl_branch(&entry), "drover/issue-12");
        entry.workflow.impl_branch = Some("drover/second-try".into());
        assert_eq!(default_impl_branch(&entry), "drover/second-try");

        let linked = unowned_pr("Fix #12");
        let own = HostPr {
            number: 91,
            head_branch: "drover/second-try".into(),
            ..unowned_pr("Unrelated")
        };
        let prs = [linked.clone(), own];
        let found = |entry: &QueueEntry, prs: &[HostPr]| unrecorded_pr(entry, prs).map(|p| p.number);
        assert_eq!(found(&entry, &prs), Some(91));
        entry.workflow.declined_prs = vec![91];
        assert_eq!(found(&entry, &prs), Some(90));

        let closed = HostPr {
            state: "closed".into(),
            ..linked.clone()
        };
        let fork = HostPr {
            same_repo: false,
            ..linked.clone()
        };
        let from_main = HostPr {
            head_branch: "main".into(),
            ..linked
        };
        for pr in [closed, fork, from_main] {
            assert_eq!(found(&entry, &[pr]), None);
        }
    }
}
