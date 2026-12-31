use super::end_posted;
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store, StoreAccess};
use crate::drive::pr_body::status;
use crate::drive::tests::{check_run_pass, StubWt};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckState, FailedInput, HostPr, IssueStage};
use crate::test_support::sample_entry;
use anyhow::{Context, Result};
use serde_json::json;
use std::collections::HashMap;

fn input(pr: &HostPr) -> FailedInput {
    FailedInput {
        pr: pr.number,
        head: pr.head_sha.clone(),
        branch: pr.head_branch.clone(),
        base: pr.base_branch.clone(),
        body_digest: crate::check_runner::digest(&pr.body),
        command_digest: None,
        retried_unchanged: false,
        recheck_due: false,
        refused: Vec::new(),
    }
}

#[test]
fn issue_529_a_kept_pass_counts_only_for_what_was_checked_also_while_shed_lists_no_lanes() -> Result<()> {
    type Change = fn(&mut HostPr);
    let host = FakeHost::new();
    let pr = host.create_pr("Fix #1", "Fixes #1", "drover/issue-1", "staging")?;
    let pass = vec![check_run_pass("drover/checks")];
    host.with_state(|s| s.check_runs.insert(pr.head_sha.clone(), pass))?;
    let mut e = sample_entry(1, IssueStage::Checking);
    (e.pr_number, e.head_sha) = (Some(pr.number), Some(pr.head_sha.clone()));
    e.workflow.checked_input = Some(input(&pr));
    let changes: [(CheckState, Change); 4] = [
        (CheckState::Pass, |_| ()),
        (CheckState::None, |pr| pr.body.push_str(" more")),
        (CheckState::None, |pr| pr.head_branch.push_str("-new")),
        (CheckState::None, |pr| pr.base_branch = "release".into()),
    ];
    let cfg = RepoConfig {
        check_cmd: Some("true".into()),
        ..RepoConfig::default()
    };
    for (expected, change) in changes {
        let mut now = pr.clone();
        change(&mut now);
        let wt = StubWt(HashMap::new());
        for unknown in [false, true] {
            let status = status(&cfg, &host, &wt, &e, &now, unknown)?;
            assert_eq!(status, expected);
        }
    }
    Ok(())
}

#[test]
fn issue_529_a_posted_pass_that_was_not_saved_counts_only_for_what_was_checked() -> Result<()> {
    let host = FakeHost::new();
    let pr = host.create_pr("Fix #1", "Fixes #1", "drover/issue-1", "staging")?;
    host.post_commit_status(&pr.head_sha, "success", "drover/checks", "checks passed")?;
    let store = Store::open_memory()?;
    let mut checked = sample_entry(1, IssueStage::Checking);
    (checked.pr_number, checked.head_sha) = (Some(pr.number), Some(pr.head_sha.clone()));
    let mut handed_back = checked.clone();
    handed_back.stage = IssueStage::Queued;
    store.queue_upsert(&handed_back)?;
    let expected = ExpectedPrState::from_entry(&checked);
    checked.workflow.checked_input = Some(input(&pr));
    let access = StoreAccess::Direct(&store);
    assert!(!end_posted(
        access,
        &checked,
        &expected,
        "test",
        ("checks-pass", json!({}))
    )?);

    let now = store.queue_get(&checked.repo, 1)?.context("not queued")?;
    assert_eq!(now.stage, IssueStage::Queued);
    let cfg = RepoConfig {
        check_cmd: Some("true".into()),
        ..RepoConfig::default()
    };
    let wt = StubWt(HashMap::new());
    assert_eq!(status(&cfg, &host, &wt, &now, &pr, false)?, CheckState::Pass);
    let mut edited = pr;
    edited.body.push_str(" more");
    assert_eq!(status(&cfg, &host, &wt, &now, &edited, false)?, CheckState::None);
    Ok(())
}
