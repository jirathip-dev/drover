use super::part_howto;
use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::lookup::tests::{NoCheckout, IDLE};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry};
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, sample_entry};
use anyhow::{Context, Result};

struct Rig {
    cfg: RepoConfig,
    store: Store,
    host: FakeHost,
    lanes: FakeLaneRunner,
    pr: u64,
}

impl Rig {
    fn ready(body: &str) -> Result<Self> {
        let host = FakeHost::new();
        host.create_issue("Add a gadget", "", &[])?;
        let pr = host.create_pr("Add a gadget", body, "drover/issue-1", "staging")?;
        host.post_commit_status(&pr.head_sha, "success", "drover/checks", "ok")?;
        let store = Store::open_memory()?;
        let mut entry = sample_entry(1, IssueStage::Checking);
        entry.pr_number = Some(pr.number);
        entry.head_sha = Some(pr.head_sha);
        entry.last_verdict = Some("PASS".into());
        store.queue_upsert(&entry)?;
        Ok(Self {
            cfg: RepoConfig::default(),
            store,
            host,
            lanes: FakeLaneRunner::new(),
            pr: pr.number,
        })
    }

    fn landed(body: &str) -> Result<Self> {
        let rig = Self::ready(body)?;
        let done = rig.drive()?;
        assert!(done.contains("merged PR"), "{done}");
        assert_eq!(rig.entry()?.stage, IssueStage::Merged);
        Ok(rig)
    }

    fn drive(&self) -> Result<String> {
        let report = drive_demo(&self.cfg, &self.store, &self.host, &self.lanes, &NoCheckout(IDLE))?;
        Ok(report.actions.join("\n"))
    }

    fn entry(&self) -> Result<QueueEntry> {
        self.store.queue_get("demo", 1)?.context("not queued")
    }

    fn queue(&self) -> Result<QueueEntry> {
        self.store.queue_add("demo", 1, None, None, "test")
    }

    fn state(&self) -> Result<String> {
        Ok(self.host.get_issue(1)?.state)
    }

    fn told(&self, text: &str) -> Result<usize> {
        self.host
            .with_state(|s| s.comments.iter().filter(|(_, c)| c.contains(text)).count())
    }

    fn marked_part(&self) -> Result<Vec<bool>> {
        let merged = self.store.events_of_kinds("demo", &["merged"])?;
        Ok(merged.iter().map(|e| e.data.get("part").is_some()).collect())
    }
}

#[test]
fn a_pr_that_does_part_of_its_issue_leaves_it_open_and_out_of_the_queue() -> Result<()> {
    for body in ["Refs #1", "Part of #1. This does **not** finish it"] {
        let rig = Rig::landed(body)?;
        rig.drive()?;
        assert_eq!(rig.queue()?.stage, IssueStage::Merged);
        assert!(!rig.drive()?.contains("spawned impl"));
        assert_eq!(rig.state()?, "open", "{body}");
        let says = format!("PR #{} says that it does only part of this issue", rig.pr);
        for text in [
            &says,
            "The rest is still to do",
            "`drover queue rm <repo> 1` and then `drover queue add <repo> 1`",
        ] {
            assert_eq!(rig.told(text)?, 1, "{text}");
        }
        assert_eq!(rig.told("demo")?, 0, "the local repo key can be a private alias");
        assert_eq!(rig.marked_part()?, [true]);

        rig.store.queue_remove("demo", 1, "test")?;
        rig.queue()?;
        assert!(
            rig.drive()?.contains("spawned impl"),
            "the commands in the comment work"
        );
    }
    Ok(())
}

#[test]
fn a_pr_that_fixes_its_issue_or_names_none_closes_it() -> Result<()> {
    for body in ["Fixes #1", "Closes #1\n\nRefs #1", "Adds the widget", "Refs #2"] {
        let rig = Rig::landed(body)?;
        assert_eq!(rig.state()?, "closed", "{body}");
        assert_eq!(rig.told("The rest is still to do")?, 0, "{body}");
        assert_eq!(rig.marked_part()?, [false]);
    }
    Ok(())
}

#[test]
fn a_refused_comment_is_reported_and_the_issue_still_stays_open() -> Result<()> {
    let rig = Rig::ready("Refs #1")?;
    rig.host.with_state(|s| s.fail_comment_issue.insert(1))?;
    let done = rig.drive()?;
    assert!(done.contains("does only part of it (no comment"), "{done}");
    assert_eq!(rig.state()?, "open");
    Ok(())
}

#[test]
fn a_rethink_that_is_partly_done_closes_only_the_issues_it_fixes() -> Result<()> {
    let (store, host) = (Store::open_memory()?, FakeHost::new());
    let line = "- [ ] drive retries forever at crates/core/src/drive.rs:300";
    for (title, body) in [
        ("One", ""),
        ("Two", ""),
        ("follow-ups: demo", line),
        (
            "rethink: demo core::drive",
            "## Items\n- drive retries forever at crates/core/src/drive.rs:300 ([follow-ups](https://x/3))",
        ),
    ] {
        host.create_issue(title, body, &[])?;
    }
    for child in [1, 2] {
        let mut entry = sample_entry(child, IssueStage::Queued);
        entry.blocked_by = vec![4];
        store.queue_upsert(&entry)?;
    }
    let state = |n: u64| host.get_issue(n).map(|i| i.state);
    let pr = host.create_pr("rethink", "Part of #4\nFixes #1", "drover/issue-4", "staging")?;
    let done = crate::rethink::on_merged("demo", &store, &host, 4, pr.number, &[], "test")?;
    assert_eq!(done.failures, Vec::<String>::new());
    assert_eq!((state(1)?.as_str(), state(2)?.as_str()), ("closed", "open"));
    let two = store.queue_get("demo", 2)?.context("#2 left the queue")?;
    assert_eq!((two.stage, two.blocked_by), (IssueStage::Queued, vec![]));
    assert_eq!(host.get_issue(3)?.body, line, "the follow-ups stay to do");
    Ok(())
}

#[test]
fn only_a_lane_without_a_bundle_is_told_the_line_that_keeps_its_issue_open() {
    assert!(part_howto(7, "").contains("write `Refs #7` in the PR body in place of `Fixes #7`"));
    assert_eq!(part_howto(7, "## This issue is a bundle"), "");
}
