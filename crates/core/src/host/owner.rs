use crate::host::anvil::AnvilHost;
use crate::service::OwnerMerge;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
pub(crate) struct OwnerPr {
    repo: String,
    number: u64,
    issue: u64,
    state: String,
    draft: bool,
    pub(crate) head_branch: String,
    head_sha: String,
    base_branch: String,
    pub(crate) body: String,
    pub(crate) merge_sha: Option<String>,
}

impl OwnerPr {
    fn validate(&self, repo: &str, r: &OwnerMerge, merged: bool) -> Result<()> {
        ensure!(
            self.number == r.pr && self.repo == repo && self.issue == r.issue,
            "wrong repository, PR or issue"
        );
        ensure!(
            self.head_sha == r.head && !self.head_branch.is_empty(),
            "PR head changed"
        );
        ensure!(
            !self.draft && self.base_branch == "staging",
            "only non-draft staging PRs qualify"
        );
        if merged {
            ensure!(
                self.state == "merged" && self.merge_sha.as_deref().is_some_and(valid_oid),
                "merge not confirmed"
            );
        } else {
            ensure!(self.state == "open" && self.merge_sha.is_none(), "PR is not open");
        }
        Ok(())
    }
}

pub(crate) fn valid_oid(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()) && sha.bytes().any(|b| b != b'0')
}

#[derive(Deserialize)]
struct Check {
    repo: String,
    sha: String,
    name: String,
    state: String,
}

fn checked(runs: &[Check], repo: &str, head: &str) -> bool {
    runs.iter().any(|c| c.name == "drover/checks")
        && runs
            .iter()
            .all(|c| c.repo == repo && c.sha == head && !c.name.is_empty() && c.state == "pass")
}

pub(crate) fn owner_pr(host: &AnvilHost, r: &OwnerMerge, merged: bool) -> Result<OwnerPr> {
    let repo = host.repo_name();
    let path = format!("/repos/{repo}/prs/{}", r.pr);
    let pr: OwnerPr = serde_json::from_value(host.request("GET", &path, None)?)?;
    pr.validate(repo, r, merged)?;
    Ok(pr)
}

pub(crate) fn owner_checks(host: &AnvilHost, r: &OwnerMerge) -> Result<()> {
    let repo = host.repo_name();
    let path = format!("/repos/{repo}/checks/{}", r.head);
    let runs: Vec<Check> = serde_json::from_value(host.request("GET", &path, None)?)?;
    ensure!(
        checked(&runs, repo, &r.head),
        "missing or non-passing checks for this head"
    );
    Ok(())
}

pub(crate) fn owner_post(host: &AnvilHost, r: &OwnerMerge) -> Result<OwnerPr> {
    let repo = host.repo_name();
    let path = format!("/repos/{repo}/prs/{}/merge-reviewed", r.pr);
    let body = json!({"expected_head": r.head, "actor": r.operator()});
    let response = host
        .request("POST", &path, Some(&body))
        .context("head-pinned Anvil merge unconfirmed")?;
    let pr: OwnerPr = serde_json::from_value(response)?;
    pr.validate(repo, r, true)?;
    Ok(pr)
}
