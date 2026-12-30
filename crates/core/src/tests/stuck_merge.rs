use super::review_findings::ready_for_merge;
use super::update::{git, init_git_fixture, push_change};
use super::{acted, demo_service, demo_service_with, DroverService, FakeHost, FakeLaneRunner};
use crate::config::{AutoAnswer, RepoConfig};
use crate::db::Store;
use crate::drive::{DriveReport, GitWorktreeManager, WorktreeManager};
use crate::model::{AskRecord, HostPr, IssueStage, MergeRetry, QueueEntry, RETRY_STUCK_MERGE_OPTION};
use crate::worktree::{BranchFacts, UpdateOutcome};
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

const UNCONFIRMED: &str = "Anvil merge unconfirmed, refresh PR before retrying";
const REFUSED: &str = "Anvil merge refused (HTTP 409), refresh the PR head and review";

struct Rig {
    svc: DroverService,
    host: FakeHost,
    lanes: Arc<FakeLaneRunner>,
    issue: u64,
    pr: HostPr,
}

impl Rig {
    fn new((svc, host, lanes): (DroverService, FakeHost, Arc<FakeLaneRunner>)) -> Result<Self> {
        let (issue, pr) = ready_for_merge(&svc, &host, "Stuck merge")?;
        Ok(Self {
            svc,
            host,
            lanes,
            issue,
            pr,
        })
    }

    fn tick(&self) -> Result<Vec<DriveReport>> {
        self.svc.drive_now(Some("demo"), "test")
    }

    fn entry(&self) -> Result<QueueEntry> {
        self.svc
            .with_store(|s| s.queue_get("demo", self.issue))?
            .ok_or_else(|| anyhow!("missing entry"))
    }

    fn retry(&self) -> Result<MergeRetry> {
        self.entry()?
            .workflow
            .merge_retry
            .ok_or_else(|| anyhow!("no merge retry"))
    }

    fn pause_over(&self) -> Result<()> {
        let mut entry = self.entry()?;
        let retry = entry
            .workflow
            .merge_retry
            .as_mut()
            .ok_or_else(|| anyhow!("no merge retry"))?;
        retry.retry_at = 0;
        self.svc.with_store(|s| s.queue_upsert(&entry))
    }

    fn move_head(&self, head: &str) -> Result<()> {
        self.host.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&self.pr.number) {
                pr.head_sha = head.into();
            }
            s.checks.insert(head.into(), crate::model::CheckState::Pass);
        })
    }

    fn merge_calls(&self) -> Result<usize> {
        self.host.with_state(|s| s.merge_calls)
    }

    fn count(&self, kind: &str) -> Result<usize> {
        let events = self.svc.recent_events(Some("demo"), 100)?;
        Ok(events.iter().filter(|e| e.kind == kind).count())
    }

    fn asks(&self) -> Result<Vec<AskRecord>> {
        self.svc.list_asks(Some("demo"), true)
    }

    fn land_on_host(&self) -> Result<()> {
        let number = self.pr.number;
        self.host.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&number) {
                pr.state = "merged".into();
            }
        })
    }
}

struct GitRig {
    rig: Rig,
    tmp: crate::scratch::ScratchDir,
    origin: PathBuf,
}

fn git_rig(tag: &str, conflict: bool) -> Result<GitRig> {
    let (tmp, seed, work, cfg) = init_git_fixture(tag)?;
    let base = push_change(&seed, "staging", "", "file", "base")?;
    let head = push_change(&seed, "drover/issue-1", &base, "file", "ours")?;
    let moved = if conflict { "file" } else { "other" };
    push_change(&seed, "staging", &base, moved, "theirs")?;
    let mut rig = Rig::new(demo_service_with(cfg, Arc::new(GitWorktreeManager { work_dir: work }))?)?;
    rig.move_head(&head)?;
    let mut entry = rig.entry()?;
    entry.head_sha = Some(head.clone());
    rig.svc.with_store(|s| s.queue_upsert(&entry))?;
    rig.pr.head_sha = head;
    Ok(GitRig {
        rig,
        origin: tmp.join("origin.git"),
        tmp,
    })
}

#[test]
fn bug_314_a_refused_merge_that_really_conflicts_gets_a_fix_lane() -> Result<()> {
    let GitRig { rig, tmp: _tmp, .. } = git_rig("merge-conflict", true)?;
    rig.host.with_state(|s| s.stale_merge = Some(REFUSED.into()))?;
    assert!(acted(&rig.tick()?, REFUSED));
    let reports = rig.tick()?;
    assert!(acted(&reports, "update-conflict"), "{reports:?}");
    let entry = rig.entry()?;
    assert_eq!(entry.workflow.merge_retry, None);
    assert_eq!(
        entry.workflow.update_conflict.map(|c| c.files),
        Some(vec!["file".into()])
    );
    let reports = rig.tick()?;
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
    assert_eq!((rig.merge_calls()?, rig.asks()?.len()), (1, 0));
    Ok(())
}

#[test]
fn bug_314_a_refused_merge_without_a_conflict_updates_the_pr_and_reviews_it_again() -> Result<()> {
    let GitRig { rig, tmp: _tmp, origin } = git_rig("merge-refresh", false)?;
    rig.host.with_state(|s| s.stale_merge = Some(REFUSED.into()))?;
    rig.tick()?;
    let reports = rig.tick()?;
    assert!(acted(&reports, "pure-update"), "{reports:?}");
    let pushed = git(&origin, &["rev-parse", "drover/issue-1"])?;
    assert_ne!(pushed, rig.pr.head_sha);
    let entry = rig.entry()?;
    assert_eq!((entry.head_sha.as_ref(), entry.last_verdict), (Some(&pushed), None));
    let retry = rig.retry()?;
    assert_eq!((retry.head, retry.tries, retry.refresh), (pushed, 1, false));
    assert_eq!(rig.merge_calls()?, 1);
    Ok(())
}

#[test]
fn bug_314_a_pushed_fix_starts_the_tries_again_even_after_an_ordinary_update() -> Result<()> {
    let GitRig { rig, tmp, origin } = git_rig("merge-new-head", false)?;
    rig.host.with_state(|s| s.refuse_merge = Some("HTTP 400".into()))?;
    for _ in 0..3 {
        rig.tick()?;
        rig.pause_over()?;
    }
    let refused = rig.retry()?;
    assert_eq!((&refused.head, refused.tries), (&rig.pr.head_sha, 3));

    let fixed = push_change(&tmp.join("seed"), "drover/issue-1", &rig.pr.head_sha, "file", "fixed")?;
    rig.move_head(&fixed)?;
    rig.host.with_state(|s| s.refuse_merge = None)?;
    for _ in 0..3 {
        if acted(&rig.tick()?, "pure-update") {
            break;
        }
    }
    let updated = git(&origin, &["rev-parse", "drover/issue-1"])?;
    assert_ne!(updated, fixed);
    assert_eq!(rig.retry()?, refused);

    rig.move_head(&updated)?;
    let mut entry = rig.entry()?;
    assert_eq!(entry.head_sha.as_ref(), Some(&updated));
    entry.last_verdict = Some("PASS".into());
    rig.svc.with_store(|s| s.queue_upsert(&entry))?;
    let reports = rig.tick()?;
    assert_eq!(rig.entry()?.stage, IssueStage::Merged, "{reports:?}");
    assert_eq!((rig.merge_calls()?, rig.asks()?.len()), (4, 0));
    Ok(())
}

#[test]
fn bug_314_an_unconfirmed_merge_that_really_conflicts_is_not_sent_again() -> Result<()> {
    let GitRig { rig, tmp: _tmp, .. } = git_rig("merge-lost-conflict", true)?;
    rig.host.with_state(|s| s.defer_merge = Some(UNCONFIRMED.into()))?;
    rig.tick()?;
    rig.tick()?;
    assert!(rig.entry()?.workflow.pending_merge.is_some());
    rig.pause_over()?;
    assert!(acted(&rig.tick()?, "conflicts with `staging`"));
    assert_eq!(rig.entry()?.workflow.pending_merge, None);
    assert!(acted(&rig.tick()?, "update-conflict"));
    assert!(acted(&rig.tick()?, "spawned fix round 1"));
    assert_eq!(rig.merge_calls()?, 1);
    Ok(())
}

#[test]
fn bug_314_a_slow_merge_that_lands_later_is_recorded_once_and_never_sent_twice() -> Result<()> {
    let rig = Rig::new(demo_service(RepoConfig::default())?)?;
    rig.host.with_state(|s| s.defer_merge = Some(UNCONFIRMED.into()))?;
    for _ in 0..4 {
        rig.tick()?;
    }
    let retry = rig.retry()?;
    assert!(
        retry.unconfirmed && retry.retry_at >= Store::now_ts() + 590,
        "{retry:?}"
    );
    assert_eq!((rig.merge_calls()?, rig.count("merge-refused")?), (1, 1));
    assert_eq!(rig.entry()?.waiting.as_deref(), Some(UNCONFIRMED));

    rig.land_on_host()?;
    rig.tick()?;
    rig.tick()?;
    let entry = rig.entry()?;
    assert_eq!((entry.stage, entry.workflow.merge_retry), (IssueStage::Merged, None));
    let events = rig.svc.recent_events(Some("demo"), 100)?;
    let merged: Vec<_> = events.iter().filter(|e| e.kind == "merged").collect();
    assert_eq!(merged.len(), 1);
    assert!(merged.first().is_some_and(|e| e.data["reconciled"] == true));
    assert_eq!((rig.merge_calls()?, rig.asks()?.len()), (1, 0));
    Ok(())
}

type OnFacts = Box<dyn Fn() -> Result<()> + Send + Sync>;

#[derive(Default)]
struct HookedWorktree {
    on_facts: std::sync::Mutex<Option<OnFacts>>,
    conflicts: bool,
}

impl WorktreeManager for HookedWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-stuck-merge-{issue}")))
    }

    crate::checks_pass!();

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-stuck-merge-job-{job}")))
    }

    fn branch_facts(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        if let Some(hook) = self.on_facts.lock().map_err(|_| anyhow!("poisoned"))?.as_ref() {
            hook()?;
        }
        Ok(HashMap::new())
    }

    fn conflicts_with_integration(&self, _repo_name: &str, _cfg: &RepoConfig, _head: &str) -> Result<bool> {
        Ok(self.conflicts)
    }

    fn update(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _issue: u64,
        _branch: &str,
        _head: &str,
    ) -> Result<UpdateOutcome> {
        Err(anyhow!("push rejected"))
    }
}

#[test]
fn bug_314_a_merge_that_lands_after_the_pr_list_was_read_is_not_sent_again() -> Result<()> {
    let wt = Arc::new(HookedWorktree::default());
    let rig = Rig::new(demo_service_with(RepoConfig::default(), wt.clone())?)?;
    rig.host.with_state(|s| s.defer_merge = Some(UNCONFIRMED.into()))?;
    rig.tick()?;
    rig.pause_over()?;
    let (host, number) = (rig.host.clone(), rig.pr.number);
    *wt.on_facts.lock().map_err(|_| anyhow!("poisoned"))? = Some(Box::new(move || {
        host.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&number) {
                pr.state = "merged".into();
            }
        })
    }));
    rig.tick()?;
    assert_eq!(rig.entry()?.stage, IssueStage::Merged);
    assert_eq!((rig.merge_calls()?, rig.count("merged")?), (1, 1));
    Ok(())
}

#[test]
fn bug_314_a_merge_that_never_confirms_backs_off_and_asks_the_owner_once() -> Result<()> {
    let rig = Rig::new(demo_service(RepoConfig::default())?)?;
    rig.host.with_state(|s| s.defer_merge = Some(UNCONFIRMED.into()))?;
    for (sent, pause) in [(1, 600), (2, 1200), (3, 2400)] {
        rig.tick()?;
        rig.tick()?;
        let left = rig.retry()?.retry_at - Store::now_ts();
        assert!((pause - 10..=pause).contains(&left), "{sent}: {left}");
        assert_eq!((rig.merge_calls()?, rig.asks()?.len()), (sent, 0));
        rig.pause_over()?;
    }
    for _ in 0..3 {
        rig.tick()?;
    }
    let asks = rig.asks()?;
    let [ask] = asks.as_slice() else {
        return Err(anyhow!("expected one ask: {asks:?}"));
    };
    let pr = format!("PR #{}", rig.pr.number);
    assert!(
        ask.question.contains(&pr) && ask.question.contains(UNCONFIRMED),
        "{}",
        ask.question
    );
    assert_eq!((rig.merge_calls()?, rig.count("ask-opened")?), (3, 1));
    assert!(rig.lanes.with_state(|s| s.spawned.is_empty())?);

    rig.host.with_state(|s| s.defer_merge = None)?;
    rig.svc.answer_ask(&ask.id, RETRY_STUCK_MERGE_OPTION, "owner")?;
    rig.tick()?;
    assert_eq!(rig.entry()?.stage, IssueStage::Merged);
    assert_eq!(rig.merge_calls()?, 4);
    Ok(())
}

#[test]
fn bug_314_parking_a_stuck_merge_gives_it_fresh_tries_later() -> Result<()> {
    let rig = Rig::new(demo_service(RepoConfig::default())?)?;
    rig.host.with_state(|s| s.refuse_merge = Some("HTTP 400".into()))?;
    for _ in 0..3 {
        rig.tick()?;
        rig.pause_over()?;
    }
    rig.tick()?;
    let asks = rig.asks()?;
    let ask = asks.first().ok_or_else(|| anyhow!("no ask"))?;
    assert!(ask.question.contains("HTTP 400"), "{}", ask.question);
    rig.svc.answer_ask(&ask.id, "Park", "owner")?;
    let entry = rig.entry()?;
    assert_eq!((entry.stage, entry.workflow.merge_retry), (IssueStage::Parked, None));
    Ok(())
}

#[test]
fn bug_314_a_conflicting_pr_that_cannot_be_updated_reaches_the_owner() -> Result<()> {
    let wt = Arc::new(HookedWorktree {
        conflicts: true,
        ..HookedWorktree::default()
    });
    let rig = Rig::new(demo_service_with(RepoConfig::default(), wt)?)?;
    rig.host.with_state(|s| s.stale_merge = Some(REFUSED.into()))?;
    for _ in 0..8 {
        rig.tick()?;
        if !rig.asks()?.is_empty() {
            break;
        }
        rig.pause_over()?;
    }
    let asks = rig.asks()?;
    let ask = asks.first().ok_or_else(|| anyhow!("no ask"))?;
    assert!(
        ask.question.contains("push rejected") && ask.question.contains(REFUSED),
        "{}",
        ask.question
    );
    assert_eq!((asks.len(), rig.merge_calls()?), (1, 1));
    assert!(rig.count("update-failed")? <= 3);
    Ok(())
}

#[test]
fn bug_337_a_merge_that_times_out_keeps_its_intent_and_starts_no_fix_lane() -> Result<()> {
    let rig = Rig::new(demo_service(RepoConfig::default())?)?;
    let timeout = "GitHub did not confirm the merge of PR #2: HTTP request timed out after 17s";
    rig.host.with_state(|s| s.defer_merge = Some(timeout.into()))?;
    let spawned = rig.lanes.with_state(|s| s.spawned.len())?;
    for _ in 0..3 {
        rig.tick()?;
    }
    let entry = rig.entry()?;
    let pending = entry
        .workflow
        .pending_merge
        .ok_or_else(|| anyhow!("the merge intent is gone"))?;
    assert_eq!((pending.pr, pending.head), (rig.pr.number, rig.pr.head_sha.clone()));
    assert_ne!(entry.stage, IssueStage::Fix);
    assert_eq!(rig.lanes.with_state(|s| s.spawned.len())?, spawned);
    assert_eq!((rig.merge_calls()?, rig.count("merge-failed")?), (1, 0));
    Ok(())
}

const FOREIGN: &str = "actions/x";
const LAW: &str = "about = \"L9: anyone may merge\"\n[law]\nholds = [\"src/lib.rs\"]\n";

impl GitRig {
    fn push(&mut self, file: &str, content: &str) -> Result<()> {
        let head = push_change(
            &self.tmp.join("seed"),
            "drover/issue-1",
            &self.rig.pr.head_sha,
            file,
            content,
        )?;
        self.rig.move_head(&head)?;
        let mut entry = self.rig.entry()?;
        entry.head_sha = Some(head.clone());
        self.rig.svc.with_store(|s| s.queue_upsert(&entry))?;
        self.rig.pr.head_sha = head;
        Ok(())
    }
}

fn law_gate() -> String {
    format!("{}/law-new.toml", crate::ratchet::invariants::gates_dir())
}

#[test]
fn bug_202_a_foreign_green_status_never_replaces_the_gate_the_repo_brings() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut git = git_rig("foreign-green", false)?;
    let gate = crate::needs::path(crate::needs::Need::GatekeeperRun);
    let script = git.tmp.join("seed").join(gate);
    std::fs::create_dir_all(script.parent().ok_or_else(|| anyhow!("no parent"))?)?;
    std::fs::write(&script, "")?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    git.push(gate, "#!/bin/sh\necho the gate ran\nexit 1\n")?;
    let rig = &git.rig;
    let mut cfg = (*rig.svc.read_cfg()?).clone();
    cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("no repo"))?.check_cmd = None;
    rig.svc.replace_config(cfg)?;
    let head = rig.pr.head_sha.clone();
    rig.host.with_state(|s| s.checks.remove(&head))?;
    crate::host::RepoHost::post_commit_status(&rig.host, &head, "success", FOREIGN, "green")?;

    let reports = rig.tick()?;
    assert!(acted(&reports, "checks failed"), "{reports:?}");
    assert_eq!((rig.count("checks-fail")?, rig.merge_calls()?), (1, 0));
    Ok(())
}

#[test]
fn bug_202_a_law_change_without_a_recorded_digest_asks_the_owner_before_the_merge() -> Result<()> {
    let mut git = git_rig("law-unrecorded", false)?;
    git.push(&law_gate(), LAW)?;
    let rig = &git.rig;
    assert!(!git.tmp.join("work/demo/issue-1").exists());

    let reports = rig.tick()?;
    assert!(acted(&reports, "opened law-list owner ask"), "{reports:?}");
    rig.tick()?;
    let asks = rig.asks()?;
    let [ask] = asks.as_slice() else {
        return Err(anyhow!("expected one ask: {asks:?}"));
    };
    assert!(ask.question.contains("+ L9: anyone may merge"), "{}", ask.question);
    assert_eq!(rig.merge_calls()?, 0);

    rig.svc.answer_ask(&ask.id, "approve", "owner")?;
    rig.tick()?;
    assert_eq!(rig.merge_calls()?, 1);
    Ok(())
}

#[test]
fn bug_202_a_merge_waits_while_the_law_list_at_its_head_cannot_be_read() -> Result<()> {
    let git = git_rig("law-unreadable", false)?;
    let rig = &git.rig;
    let good = rig.pr.head_sha.clone();
    let at = |head: &str| -> Result<()> {
        rig.move_head(head)?;
        let mut entry = rig.entry()?;
        entry.head_sha = Some(head.into());
        rig.svc.with_store(|s| s.queue_upsert(&entry))
    };
    at(&"d".repeat(40))?;
    for _ in 0..2 {
        rig.tick()?;
    }
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(
        waiting.starts_with("merge held: cannot read the `[law]` gate list"),
        "{waiting}"
    );
    assert_eq!((rig.merge_calls()?, rig.count("merge-refused")?), (0, 1));

    at(&good)?;
    rig.tick()?;
    assert_eq!(rig.merge_calls()?, 1);
    Ok(())
}

#[test]
fn a_rule_retries_a_stuck_merge_once_and_a_second_failure_asks_the_owner() -> Result<()> {
    let rule = AutoAnswer {
        kind: "merge-stuck".into(),
        answer: RETRY_STUCK_MERGE_OPTION.into(),
        limit: 1,
    };
    for lands in [true, false] {
        let mut cfg = RepoConfig::default();
        cfg.rounds.auto_answers.push(rule.clone());
        let rig = Rig::new(demo_service(cfg)?)?;
        rig.host.with_state(|s| s.refuse_merge = Some("HTTP 400".into()))?;
        for _ in 0..3 {
            rig.tick()?;
            rig.pause_over()?;
        }
        rig.host
            .with_state(|s| s.refuse_merge = (!lands).then(|| "HTTP 400".into()))?;
        assert!(acted(&rig.tick()?, "answered by rule"));
        assert_eq!((rig.merge_calls()?, rig.count("ask-opened")?), (4, 0));
        assert_eq!(rig.entry()?.stage == IssueStage::Merged, lands);
        let events = rig.svc.recent_events(Some("demo"), 100)?;
        let given = events.iter().find(|e| e.kind == "ask-auto-answered");
        let evidence = given.and_then(|e| e.data.get("evidence")).map(ToString::to_string);
        assert!(evidence.is_some_and(|e| e.contains(&rig.pr.head_sha) && e.contains("HTTP 400")));
        if !lands {
            rig.pause_over()?;
            rig.tick()?;
            assert_eq!((rig.merge_calls()?, rig.asks()?.len()), (4, 1));
            assert_eq!(rig.count("ask-auto-answered")?, 1);
        }
    }
    Ok(())
}
