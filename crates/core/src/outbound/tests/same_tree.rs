use super::{checks, config, mirror, repo, route, tip, Script};
use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::drive::GitWorktreeManager;
use crate::git::bare_branch_sha;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{EventRecord, IssueStage};
use crate::outbound::worker::{outbound_pass, Evidence};
use crate::scratch::ScratchDir;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use crate::tests::test_git as git;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::sync::Arc;

struct Bare<'a>(&'a str, RefCell<Vec<String>>);

fn bare(state: &str) -> Bare<'_> {
    Bare(state, RefCell::default())
}

impl Evidence for Bare<'_> {
    fn head(&self, cfg: &RepoConfig) -> Option<String> {
        bare_branch_sha(cfg, &cfg.integration)
    }
    fn checks(&self, _: &RepoConfig, sha: &str) -> Result<Value> {
        self.1.borrow_mut().push(sha.into());
        Ok(checks(sha, self.0))
    }
}

const EVIDENCE: &str = "outbound-same-tree";

struct Merge {
    issue: u64,
    pr: u64,
    head: String,
    commit: String,
}

struct Lab {
    host: FakeHost,
    cfg: Config,
    svc: Option<DroverService>,
    dir: ScratchDir,
}

impl Lab {
    fn new() -> Result<Self> {
        let dir = ScratchDir::new("same-tree")?;
        git(&dir, &["init", "-q", "--bare", "-b", "staging", "forge.git"])?;
        git(&dir, &["init", "-q", "-b", "staging", "src"])?;
        let forge = dir.join("forge.git").to_string_lossy().into_owned();
        git(&dir.join("src"), &["remote", "add", "origin", &forge])?;
        let mut cfg = repo(route())?;
        cfg.clone_url = Some(forge);
        cfg.api_url = Some("http://127.0.0.1:1".into());
        let mut lab = Self {
            host: FakeHost::new(),
            cfg: Config {
                work_dir: dir.join("work"),
                ..config(cfg)
            },
            svc: None,
            dir,
        };
        lab.commit("base", "staging")?;
        lab.restart()?;
        Ok(lab)
    }

    fn restart(&mut self) -> Result<()> {
        self.svc = None;
        let host = self.host.clone();
        let svc = DroverService::with_components(
            self.cfg.clone(),
            Store::open(&self.dir.join("state.db"))?,
            Arc::new(FakeLaneRunner::new()),
            Arc::new(GitWorktreeManager {
                work_dir: self.cfg.work_dir.clone(),
            }),
            Arc::new(move |_| Ok(Box::new(host.clone()))),
        );
        self.svc = Some(svc.with_drive_lock_for_test(self.dir.join("drive.lock")));
        Ok(())
    }

    fn svc(&self) -> Result<&DroverService> {
        self.svc.as_ref().context("stopped")
    }

    fn commit(&self, text: &str, branch: &str) -> Result<String> {
        let src = self.dir.join("src");
        std::fs::write(src.join("file.txt"), text)?;
        git(&src, &["add", "."])?;
        git(&src, &["commit", "-q", "--allow-empty", "-m", text])?;
        git(
            &src,
            &["push", "-q", "-f", "origin", &format!("HEAD:refs/heads/{branch}")],
        )?;
        git(&src, &["rev-parse", "HEAD"])
    }

    fn squash(&self, files: &str) -> Result<String> {
        let forge = self.dir.join("forge.git");
        let tree = format!("{files}^{{tree}}");
        let commit = git(
            &forge,
            &["commit-tree", &tree, "-p", "refs/heads/staging", "-m", "squash"],
        )?;
        git(&forge, &["update-ref", "refs/heads/staging", &commit])?;
        Ok(commit)
    }

    fn check(&self, issue: u64, pr: u64, head: &str, kind: &str) -> Result<()> {
        self.svc()?.append_event(
            "demo",
            Some(issue),
            kind,
            "daemon",
            &json!({"pr":pr,"head_sha":head,"tail":"sensitive data"}),
        )
    }

    fn merge_after(&self, files: Option<&str>, check: impl FnOnce(&Self, &Merge) -> Result<()>) -> Result<Merge> {
        let issue = self.host.create_issue("Private title", "AC", &[])?.number;
        let branch = format!("drover/issue-{issue}");
        let head = self.commit(&format!("change {issue}"), &branch)?;
        let pr = self
            .host
            .create_pr("Private title", &format!("Fixes #{issue}"), &branch, "staging")?
            .number;
        let commit = self.squash(files.unwrap_or(&head))?;
        self.host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr) {
                p.head_sha.clone_from(&head);
            }
            s.merge_commits.insert(pr, commit.clone());
        })?;
        let merge = Merge {
            issue,
            pr,
            head,
            commit,
        };
        let mut e = self.svc()?.queue_add("demo", issue, "test")?;
        e.stage = IssueStage::Checking;
        e.pr_number = Some(pr);
        e.head_sha = Some(merge.head.clone());
        e.last_verdict = Some("PASS".into());
        self.svc()?.with_store(|s| s.queue_upsert(&e))?;
        self.host
            .post_commit_status(&merge.head, "success", "drover/checks", "ok")?;
        check(self, &merge)?;
        Ok(merge)
    }

    fn land(&self, issue: u64) -> Result<()> {
        self.svc()?.drive_now(Some("demo"), "test")?;
        let stage = self.svc()?.with_store(|s| s.queue_get("demo", issue))?.map(|e| e.stage);
        ensure!(stage == Some(IssueStage::Merged), "not merged: {stage:?}");
        Ok(())
    }

    fn merged(&self) -> Result<Merge> {
        let m = self.merge_after(None, |lab, m| lab.check(m.issue, m.pr, &m.head, "checks-pass"))?;
        self.land(m.issue)?;
        Ok(m)
    }

    fn events(&self, kind: &str) -> Result<Vec<EventRecord>> {
        self.svc()?.with_store(|s| s.events_of_kinds("demo", &[kind]))
    }

    fn assert_silent(&self, m: &Merge) -> Result<()> {
        assert_eq!(self.events(EVIDENCE)?, Vec::<EventRecord>::new());
        mirror(self.svc()?, &m.commit, true)?;
        let script = Script::new([tip(&m.commit)]);
        outbound_pass(self.svc()?, &bare("pass"), &script)?;
        assert_eq!((script.replies.borrow().len(), script.posts.borrow().len()), (1, 0));
        Ok(())
    }
}

fn accepted(id: u64, state: &str) -> Value {
    json!({"id":id,"state":state,"context":"drover/checks"})
}

fn status(state: &str, text: &str, m: &Merge) -> Result<Value> {
    let short = m.head.get(..7).context("short commit")?;
    Ok(json!({"context":"drover/checks","state":state,"description":format!("{text}, at commit {short}")}))
}

const PASSED: &str = "Same files passed checks before the merge";
const FAILED: &str = "Same files failed a later check";

#[test]
fn identical_files_publish_one_fixed_status_on_the_merge_commit() -> Result<()> {
    let lab = Lab::new()?;
    let m = lab.merged()?;
    let events = lab.events(EVIDENCE)?;
    let [event] = events.as_slice() else {
        anyhow::bail!("expected one evidence event")
    };
    let tree = git(
        &lab.dir.join("forge.git"),
        &["rev-parse", &format!("{}^{{tree}}", m.commit)],
    )?;
    let source = lab.events("checks-pass")?;
    let source = source.first().context("source check")?;
    assert_eq!(
        event.data,
        json!({"pr":m.pr,"checked_sha":m.head,"merge_sha":m.commit,"tree":tree,"passed":true,"source_seq":source.seq})
    );
    assert_eq!(source.data.get("head_sha"), Some(&json!(m.head)));

    mirror(lab.svc()?, &m.commit, true)?;
    let script = Script::new([tip(&m.commit), accepted(2, "success")]);
    let local = bare("pass");
    outbound_pass(lab.svc()?, &local, &script)?;
    outbound_pass(lab.svc()?, &local, &script)?;
    lab.check(m.issue, m.pr, &m.head, "checks-pass")?;
    outbound_pass(lab.svc()?, &local, &script)?;
    let posts = script.posts.borrow();
    let [(_, path, body)] = posts.as_slice() else {
        anyhow::bail!("expected one status")
    };
    assert_eq!(path, &format!("repos/example/demo/statuses/{}", m.commit));
    assert_eq!(body, &status("success", PASSED, &m)?);
    assert_eq!(*local.1.borrow(), vec![m.head.clone()]);
    assert!(lab.host.with_state(|s| !s.checks.contains_key(&m.commit))?);
    Ok(())
}

#[test]
fn different_files_publish_nothing() -> Result<()> {
    let lab = Lab::new()?;
    let other = lab.commit("someone else's change", "other")?;
    let m = lab.merge_after(Some(&other), |lab, m| lab.check(m.issue, m.pr, &m.head, "checks-pass"))?;
    lab.land(m.issue)?;
    lab.assert_silent(&m)
}

#[test]
fn a_head_without_a_current_pass_publishes_nothing() -> Result<()> {
    type Check = fn(&Lab, &Merge) -> Result<()>;
    let cases: [(&str, Check); 5] = [
        ("missing", |_, _| Ok(())),
        ("failed", |lab, m| lab.check(m.issue, m.pr, &m.head, "checks-fail")),
        ("superseded", |lab, m| {
            lab.check(m.issue, m.pr, &m.head, "checks-pass")?;
            lab.check(m.issue, m.pr, &m.head, "checks-fail")
        }),
        ("head changed after the check", |lab, m| {
            lab.check(m.issue, m.pr, &"c".repeat(40), "checks-pass")
        }),
        ("other PR", |lab, m| {
            lab.check(m.issue, m.pr + 1, &m.head, "checks-pass")
        }),
    ];
    for (name, check) in cases {
        let lab = Lab::new()?;
        let m = lab.merge_after(None, check)?;
        lab.land(m.issue)?;
        lab.assert_silent(&m).context(name)?;
    }
    Ok(())
}

#[test]
fn a_later_red_result_replaces_the_pass_and_never_turns_green() -> Result<()> {
    for published in [true, false] {
        let lab = Lab::new()?;
        let m = lab.merged()?;
        mirror(lab.svc()?, &m.commit, true)?;
        if published {
            let script = Script::new([tip(&m.commit), accepted(2, "success")]);
            outbound_pass(lab.svc()?, &bare("pass"), &script)?;
            assert_eq!(script.posts.borrow().len(), 1);
        }
        lab.check(m.issue, m.pr, &m.head, "checks-fail")?;
        let script = Script::new([tip(&m.commit), accepted(3, "failure")]);
        outbound_pass(lab.svc()?, &bare("fail"), &script)?;
        outbound_pass(lab.svc()?, &bare("fail"), &script)?;
        let posts = script.posts.borrow();
        let bodies = posts.iter().map(|(_, _, body)| body.clone()).collect::<Vec<_>>();
        assert_eq!(bodies, vec![status("failure", FAILED, &m)?]);
    }
    Ok(())
}

#[test]
fn a_check_of_the_merge_commit_itself_wins() -> Result<()> {
    let lab = Lab::new()?;
    let m = lab.merged()?;
    mirror(lab.svc()?, &m.commit, true)?;
    lab.svc()?.append_event(
        "demo",
        None,
        "outbound-snapshot",
        "cli",
        &json!({"head_sha":m.commit,"base_sha":"d".repeat(40),"passed":false}),
    )?;
    let script = Script::new([tip(&m.commit), accepted(2, "failure")]);
    let local = bare("fail");
    outbound_pass(lab.svc()?, &local, &script)?;
    let posts = script.posts.borrow();
    let (_, _, body) = posts.first().context("status")?;
    assert_eq!(body.get("description"), Some(&json!("Verified checks failed")));
    assert_eq!(*local.1.borrow(), vec![m.commit.clone()]);
    Ok(())
}

#[test]
fn the_forge_must_still_hold_the_pass_for_the_checked_head() -> Result<()> {
    let lab = Lab::new()?;
    let m = lab.merged()?;
    mirror(lab.svc()?, &m.commit, true)?;
    let script = Script::new([tip(&m.commit)]);
    assert!(outbound_pass(lab.svc()?, &bare("fail"), &script).is_err());
    assert!(script.posts.borrow().is_empty());
    Ok(())
}

#[test]
fn a_batched_push_publishes_only_the_tip() -> Result<()> {
    let lab = Lab::new()?;
    let first = lab.merged()?;
    let second = lab.merged()?;
    assert_eq!(lab.events(EVIDENCE)?.len(), 2);
    let script = Script::new([tip(&second.commit), accepted(2, "success")]);
    mirror(lab.svc()?, &first.commit, true)?;
    outbound_pass(lab.svc()?, &bare("pass"), &script)?;
    assert!(script.posts.borrow().is_empty());
    mirror(lab.svc()?, &second.commit, true)?;
    outbound_pass(lab.svc()?, &bare("pass"), &script)?;
    let posts = script.posts.borrow();
    let paths = posts.iter().map(|(_, path, _)| path.clone()).collect::<Vec<_>>();
    assert_eq!(paths, vec![format!("repos/example/demo/statuses/{}", second.commit)]);
    Ok(())
}

#[test]
fn a_restart_between_merge_and_delivery_loses_nothing() -> Result<()> {
    let mut lab = Lab::new()?;
    let m = lab.merge_after(None, |lab, m| lab.check(m.issue, m.pr, &m.head, "checks-pass"))?;
    lab.host.with_state(|s| s.lose_merge_response = true)?;
    lab.svc()?.drive_now(Some("demo"), "test")?;
    assert_eq!(lab.events(EVIDENCE)?.len(), 0);
    lab.restart()?;
    lab.land(m.issue)?;
    lab.restart()?;
    mirror(lab.svc()?, &m.commit, true)?;
    let script = Script::new([tip(&m.commit), accepted(2, "success")]);
    outbound_pass(lab.svc()?, &bare("pass"), &script)?;
    lab.restart()?;
    outbound_pass(lab.svc()?, &bare("pass"), &script)?;
    assert_eq!((lab.events(EVIDENCE)?.len(), script.posts.borrow().len()), (1, 1));
    Ok(())
}

#[test]
fn enabling_the_route_later_does_not_backfill_old_merges() -> Result<()> {
    let mut lab = Lab::new()?;
    let enabled = lab.cfg.clone();
    lab.cfg.repo.get_mut("demo").context("repo")?.outbound_ci = None;
    lab.restart()?;
    let m = lab.merged()?;
    lab.cfg = enabled;
    lab.restart()?;
    lab.svc()?.drive_now(Some("demo"), "test")?;
    lab.assert_silent(&m)
}
