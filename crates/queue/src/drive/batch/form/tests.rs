use crate::config::RepoConfig;
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, green_pr, sample_entry};
use crate::worktree::ensure_bare;
use crate::worktree::manager::GitWorktreeManager;
use anyhow::{Context, Result};
use drover_checks::test_support::{git, init_git_fixture, push_change};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

pub(in crate::drive::batch) fn reviewed_at(host: &FakeHost, store: &Store, issue: u64, head: &str) -> Result<()> {
    host.create_issue(&format!("Change {issue}"), "", &[])?;
    let mut entry = sample_entry(issue, IssueStage::Review);
    let branch = format!("drover/issue-{issue}");
    let number = issue * 10;
    let mut pr = green_pr(head);
    pr.number = number;
    pr.issue = Some(issue);
    pr.body = format!("Fixes #{issue}");
    pr.head_branch.clone_from(&branch);
    host.with_state(|s| s.prs.insert(number, pr))?;
    entry.pr_number = Some(number);
    entry.head_sha = Some(head.into());
    entry.last_verdict = Some("PASS".into());
    entry.workflow.pr_head_branch = Some(branch);
    store.queue_upsert(&entry)?;
    let data = serde_json::json!({"verdict": "PASS", "head_sha": head});
    store.append_event("demo", Some(issue), "review-verdict", "test", &data)?;
    Ok(())
}

fn admits_after_a_lost_base(comes_back: bool) -> Result<()> {
    let (tmp, seed, work_dir, cfg) = init_git_fixture("batch-form")?;
    let _fixture = Fixture(tmp.clone());
    let cfg = RepoConfig {
        check_cmd: Some("true".into()),
        batch_max: Some(2),
        max_in_flight: 9,
        ..cfg
    };
    push_change(&seed, "staging", "", "a.txt", "one")?;
    let (host, store) = (FakeHost::new(), Store::open(&tmp.join("state.db"))?);
    for issue in 1..=2 {
        let file = format!("{issue}.txt");
        let head = push_change(&seed, &format!("drover/issue-{issue}"), "staging", &file, "pr")?;
        reviewed_at(&host, &store, issue, &head)?;
    }
    let bare = ensure_bare(&work_dir, "demo", &cfg)?;
    let hooks = tmp.join("hooks");
    std::fs::create_dir(&hooks)?;
    let hook = hooks.join("post-checkout");
    let lose = "[ \"${PWD##*/}\" != batch ] || git update-ref -d refs/remotes/origin/staging";
    std::fs::write(&hook, format!("#!/bin/sh\n{lose}\n"))?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    git(&bare, &["config", "core.hooksPath", &hooks.to_string_lossy()])?;
    if !comes_back {
        let refuse = "[ \"${PWD##*/}\" != batch ] && git-upload-pack";
        git(&bare, &["config", "remote.origin.uploadpack", refuse])?;
    }

    let trees = GitWorktreeManager { work_dir };
    let actions = drive_demo(&cfg, &store, &host, &FakeLaneRunner::new(), &trees)?.actions;
    let batches = store.batches("demo")?;
    let members: Vec<_> = batches.iter().flat_map(|b| b.members.iter().map(|m| m.issue)).collect();
    let told = |a: &String| a.contains("no batch this tick") && a.contains("`origin/staging` is missing");
    assert_eq!(actions.iter().any(told), !comes_back, "{actions:?}");
    assert_eq!(members, if comes_back { vec![1, 2] } else { Vec::new() });
    let events = store.recent_events(Some("demo"), 500)?;
    assert!(events.iter().all(|e| e.kind != "batch-left-out"), "{events:?}");
    for issue in 1..=2 {
        let entry = store.queue_get("demo", issue)?.context("no entry")?;
        assert!(entry.workflow.batch_mark.is_none(), "#{issue} was left out");
    }
    Ok(())
}

#[test]
fn issue_439_a_base_lost_at_admission_comes_back_and_every_pr_joins() -> Result<()> {
    admits_after_a_lost_base(true)
}

#[test]
fn issue_439_a_base_that_stays_lost_at_admission_leaves_no_pr_out() -> Result<()> {
    admits_after_a_lost_base(false)
}
