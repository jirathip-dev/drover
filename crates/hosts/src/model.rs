use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Anvil,
    Forgejo,
    Github,
    Azure,
}

impl ProviderKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anvil => "anvil",
            Self::Forgejo => "forgejo",
            Self::Github => "github",
            Self::Azure => "azure",
        }
    }

    #[must_use]
    pub fn is_remote(self) -> bool {
        matches!(self, Self::Github | Self::Azure | Self::Forgejo)
    }

    #[must_use]
    pub fn uses_host_ci(self) -> bool {
        matches!(self, Self::Github | Self::Azure)
    }

    #[must_use]
    pub fn drover_pushes_by_default(self) -> bool {
        matches!(self, Self::Github | Self::Azure)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    None,
    Pending,
    Pass,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRunInfo {
    pub name: String,
    pub state: CheckState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details_url: Option<String>,
}

const SKIPPED: [&str; 3] = ["skipped", "neutral", "notapplicable"];

impl CheckRunInfo {
    fn was_skipped(&self) -> bool {
        let said = self.conclusion.as_deref().map_or("", str::trim);
        self.state == CheckState::Pass && SKIPPED.iter().any(|s| said.eq_ignore_ascii_case(s))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<String>,
    pub url: String,
    #[serde(default)]
    pub created_at: i64,
    /// Zero when the host does not say.
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostComment {
    pub id: u64,
    pub author: String,
    pub body: String,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPr {
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub title: String,
    pub body: String,
    pub state: String,
    pub head_branch: String,
    pub head_sha: String,
    pub base_branch: String,
    #[serde(default)]
    pub same_repo: bool,
    pub mergeable: bool,
    #[serde(default)]
    pub draft: bool,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Opened with the login Drover itself uses. Only looked up for branches under `drover/`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_login: bool,
    /// Zero when the host does not say.
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<i64>,
    /// Filled by `list_all_prs` and `get_pr`; a batched read of open PRs leaves it empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<CheckRunInfo>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMerge {
    pub pr: u64,
    pub head: String,
    pub branch: String,
    pub base: String,
}

/// Whether `branch` is one drover never adopts, pushes to or deletes: main, master, `integration` or `promote/*`.
#[must_use]
pub fn is_forbidden_head_branch(branch: &str, integration: &str) -> bool {
    let trimmed = branch.trim();
    trimmed.is_empty()
        || drover_laws::merge::is_main(trimmed.as_bytes())
        || trimmed == integration
        || trimmed.starts_with("promote/")
}

impl PendingMerge {
    #[must_use]
    pub(crate) fn may_delete_branch(&self) -> bool {
        !is_forbidden_head_branch(&self.branch, &self.base)
    }

    #[must_use]
    pub fn reviewed(pr: &HostPr) -> Self {
        Self {
            pr: pr.number,
            head: pr.head_sha.clone(),
            branch: pr.head_branch.clone(),
            base: pr.base_branch.clone(),
        }
    }

    #[must_use]
    pub fn matches(&self, pr: &HostPr, integration: &str) -> bool {
        pr.same_repo
            && self.base == integration
            && self.pr == pr.number
            && self.head == pr.head_sha
            && self.branch == pr.head_branch
            && self.base == pr.base_branch
    }
}

#[derive(Debug)]
pub struct MergeDeferred(pub String);

impl std::fmt::Display for MergeDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MergeDeferred {}

pub(crate) fn unconfirmed_merge(host: &str, pr: u64, why: &anyhow::Error) -> anyhow::Error {
    MergeDeferred(format!("{host} did not confirm the merge of PR #{pr}: {why:#}")).into()
}

#[derive(Debug)]
pub struct MergeRefused {
    pub reason: String,
    pub refresh: bool,
    /// The host found nothing to merge: the integration branch already has the PR's content.
    pub empty: bool,
}

impl MergeRefused {
    pub(crate) fn new(reason: String, refresh: bool) -> Self {
        let empty = reason.contains("no changes to squash");
        Self { reason, refresh, empty }
    }
}

impl std::fmt::Display for MergeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for MergeRefused {}

/// Standalone host connection settings passed from `drover-core` into `drover-hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    pub provider: ProviderKind,
    pub slug: String,
    pub api_url: Option<String>,
    pub web_base: String,
    pub token: Option<String>,
    pub poll_ttl_secs: u64,
    pub timeout_secs: u64,
}

impl HostConfig {
    #[must_use]
    pub fn cache_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.provider.as_str(),
            self.api_url.as_deref().unwrap_or("default"),
            self.slug.to_ascii_lowercase()
        )
    }
}

/// Serializable issue/PR history bundle used by `drover move` and Anvil's `/import` endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryBundle {
    pub source_provider: String,
    pub source_slug: String,
    pub issues: Vec<HistoryIssue>,
    pub prs: Vec<HistoryPr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub comments: Vec<HistoryComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPr {
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
    pub head_sha: String,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_sha: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub comments: Vec<HistoryComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryComment {
    pub author: String,
    pub body: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSummary {
    pub issues_imported: usize,
    pub issues_skipped: usize,
    pub prs_imported: usize,
    pub prs_skipped: usize,
    pub comments_imported: usize,
}

/// The state of all reported runs together. Only a run that failed or passed says something about the head: a green result does not prove that every check was reported.
#[must_use]
pub fn evaluate_check_runs(runs: &[CheckRunInfo]) -> CheckState {
    if runs.is_empty() {
        return CheckState::None;
    }
    if runs.iter().any(|r| r.state == CheckState::Fail) {
        return CheckState::Fail;
    }
    if runs.iter().any(|r| r.state != CheckState::Pass) {
        return CheckState::Pending;
    }
    CheckState::Pass
}

/// The state of a head on a repo whose CI runs on the host. It passes only when every name in `required` passed, so never without one. A skipped run counts only with `allow_skipped`.
#[must_use]
pub fn evaluate_required_checks(runs: &[CheckRunInfo], required: &[String], allow_skipped: bool) -> CheckState {
    if required.is_empty() {
        return match evaluate_check_runs(runs) {
            CheckState::Fail => CheckState::Fail,
            _ => CheckState::Pending,
        };
    }
    let mut any_pending = false;
    for name in required {
        let matching: Vec<&CheckRunInfo> = runs.iter().filter(|r| r.name.eq_ignore_ascii_case(name)).collect();
        if matching.iter().any(|r| r.state == CheckState::Fail) {
            return CheckState::Fail;
        }
        let ran = matching.iter().any(|r| allow_skipped || !r.was_skipped());
        any_pending |= !ran || matching.iter().any(|r| r.state != CheckState::Pass);
    }
    if any_pending {
        CheckState::Pending
    } else {
        CheckState::Pass
    }
}

/// Evaluate whether `drover/checks` specifically passed (for local `check_cmd` repos, closing #202).
#[must_use]
pub fn evaluate_drover_check_runs(runs: &[CheckRunInfo]) -> CheckState {
    let drover_runs: Vec<&CheckRunInfo> = runs.iter().filter(|r| r.name == "drover/checks").collect();
    if drover_runs.is_empty() {
        return CheckState::None;
    }
    if drover_runs.iter().any(|r| r.state == CheckState::Fail) {
        return CheckState::Fail;
    }
    if drover_runs.iter().any(|r| r.state != CheckState::Pass) {
        return CheckState::Pending;
    }
    CheckState::Pass
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, state: CheckState) -> CheckRunInfo {
        CheckRunInfo {
            name: name.into(),
            state,
            conclusion: None,
            details_url: None,
        }
    }

    #[test]
    fn a_host_ci_head_passes_only_on_required_checks_that_really_passed() {
        use CheckState::{Fail, Pass, Pending};
        let skipped = |name: &str, said: &str| CheckRunInfo {
            conclusion: Some(said.into()),
            ..run(name, Pass)
        };
        let both: &[&str] = &["ci", "lint"];
        let cases: [(&[&str], Vec<CheckRunInfo>, bool, CheckState); 17] = [
            (&[], vec![], false, Pending),
            (&[], vec![run("license/cla", Pass)], false, Pending),
            (&[], vec![run("lint", Pass), run("test", Pending)], true, Pending),
            (&[], vec![run("lint", Pass), run("test", Fail)], false, Fail),
            (both, vec![], false, Pending),
            (both, vec![run("ci", Pass)], false, Pending),
            (both, vec![run("ci", Pass), run("lint", Pending)], false, Pending),
            (both, vec![run("ci", Pass), run("lint", Fail)], false, Fail),
            (both, vec![run("CI", Pass), run("lint", Pass)], false, Pass),
            (
                both,
                vec![run("ci", Pass), run("lint", Pass), run("x", Fail)],
                false,
                Pass,
            ),
            (&["ci"], vec![skipped("ci", "SKIPPED")], false, Pending),
            (&["ci"], vec![skipped("ci", "neutral")], false, Pending),
            (&["ci"], vec![skipped("ci", "notApplicable")], false, Pending),
            (&["ci"], vec![skipped("ci", "SKIPPED")], true, Pass),
            (&["ci"], vec![skipped("ci", "SUCCESS")], false, Pass),
            (&["ci"], vec![skipped("ci", "SKIPPED"), run("ci", Pass)], false, Pass),
            (
                &["ci"],
                vec![skipped("ci", "SKIPPED"), run("ci", Pending)],
                true,
                Pending,
            ),
        ];
        for (required, runs, allow_skipped, want) in cases {
            let names: Vec<String> = required.iter().map(ToString::to_string).collect();
            let got = evaluate_required_checks(&runs, &names, allow_skipped);
            assert_eq!(got, want, "{required:?} {runs:?} allow {allow_skipped}");
        }
        assert_eq!(evaluate_check_runs(&[]), CheckState::None);
        assert_eq!(evaluate_check_runs(&[run("ci", Pass)]), Pass);
    }

    #[test]
    fn evaluate_drover_check_runs_ignores_foreign_green_statuses() {
        let foreign = [run("ci/build", CheckState::Pass)];
        assert_eq!(evaluate_drover_check_runs(&foreign), CheckState::None);
        let both = [
            run("ci/build", CheckState::Pass),
            run("drover/checks", CheckState::Pass),
        ];
        assert_eq!(evaluate_drover_check_runs(&both), CheckState::Pass);
    }
}
