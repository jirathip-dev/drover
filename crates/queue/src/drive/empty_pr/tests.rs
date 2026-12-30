use crate::config::RepoConfig;
use crate::db::{NewBundle, Store};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::merge::{CLOSE_EMPTY_PR_AND_REQUEUE, CLOSE_EMPTY_PR_AS_DONE, EMPTY_PR_ASK_KIND, KEEP_EMPTY_PR};
use crate::model::{AskRecord, CheckState, HostPr, IssueStage, LaneInfo, PendingMerge, QueueEntry};
use crate::scratch::ScratchDir;
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, green_pr, sample_entry};
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use crate::worktree::NothingLeft;
use anyhow::{anyhow, bail, Result};
use drover_checks::test_support::{git, init_git_fixture, push_change};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod stale;

const NO_CHANGES: &str = "squashing `drover/issue-1` into staging: no changes to squash";

#[derive(Default)]
struct Blind {
    adopts: Option<(PathBuf, HostPr)>,
}

impl WorktreeManager for Blind {
    fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
        bail!("no checkout for #{issue}")
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, job: &str) -> Result<PathBuf> {
        bail!("no checkout for {job}")
    }
    fn run_checks(&self, _: &Path, cmd: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        bail!("`{cmd}` has nowhere to run")
    }
    fn nothing_left(&self, _: &str, _: &RepoConfig, _: &str) -> Result<Option<NothingLeft>> {
        let Some((db, new)) = &self.adopts else {
            bail!("the clone is gone")
        };
        Store::open(db)?.queue_add_from_pr("demo", 1, None, None, &[], new, "owner")?;
        Ok(Some(NothingLeft::default()))
    }
}

struct Rig {
    tmp: ScratchDir,
    seed: PathBuf,
    cfg: RepoConfig,
    store: Store,
    host: FakeHost,
    lanes: FakeLaneRunner,
    trees: GitWorktreeManager,
    base: String,
}

impl Rig {
    fn new(tag: &str) -> Result<Self> {
        let (tmp, seed, work_dir, mut cfg) = init_git_fixture(&format!("empty-pr-{tag}"))?;
        cfg.check_cmd = Some("true".into());
        let base = push_change(&seed, "staging", "", "base.txt", "base\n")?;
        let host = FakeHost::new();
        host.with_state(|s| s.closes_prs = true)?;
        Ok(Self {
            tmp,
            seed,
            cfg,
            store: Store::open_memory()?,
            host,
            lanes: FakeLaneRunner::new(),
            trees: GitWorktreeManager { work_dir },
            base,
        })
    }

    fn reset(&mut self) -> Result<()> {
        self.store = Store::open_memory()?;
        self.host = FakeHost::new();
        self.lanes = FakeLaneRunner::new();
        self.host.with_state(|s| s.closes_prs = true)
    }

    fn work(&self, issue: u64) -> Result<String> {
        let (branch, file) = (format!("drover/issue-{issue}"), format!("work-{issue}.txt"));
        push_change(&self.seed, &branch, &self.base, &file, "work\n")
    }

    fn land(&self, issue: u64) -> Result<String> {
        git(&self.seed, &["checkout", "-q", "staging"])?;
        push_change(&self.seed, "staging", "", &format!("work-{issue}.txt"), "work\n")
    }

    fn queue(&self, issue: u64, head: &str, checks: CheckState, verdict: Option<&str>) -> Result<()> {
        self.host.create_issue(&format!("Issue {issue}"), "", &[])?;
        let branch = format!("drover/issue-{issue}");
        let pr = HostPr {
            number: issue * 10,
            issue: Some(issue),
            head_branch: branch.clone(),
            ..green_pr(head)
        };
        self.host.with_state(|s| {
            s.checks.insert(head.into(), checks);
            s.prs.insert(pr.number, pr);
        })?;
        let mut entry = sample_entry(issue, IssueStage::Checking);
        entry.pr_number = Some(issue * 10);
        entry.head_sha = Some(head.into());
        entry.last_verdict = verdict.map(String::from);
        entry.workflow.pr_head_branch = Some(branch);
        self.store.queue_upsert(&entry)
    }

    fn landed(tag: &str) -> Result<(Self, String)> {
        let rig = Self::new(tag)?;
        let head = rig.work(1)?;
        rig.land(1)?;
        rig.queue(1, &head, CheckState::Pass, Some("PASS"))?;
        Ok((rig, head))
    }

    fn drive(&self) -> Result<Vec<String>> {
        Ok(drive_demo(&self.cfg, &self.store, &self.host, &self.lanes, &self.trees)?.actions)
    }

    fn entry(&self) -> Result<QueueEntry> {
        self.store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("no entry"))
    }

    fn edit(&self, edit: impl FnOnce(&mut QueueEntry)) -> Result<()> {
        let mut entry = self.entry()?;
        edit(&mut entry);
        self.store.queue_upsert(&entry)
    }

    fn edit_pr(&self, edit: impl FnOnce(&mut HostPr)) -> Result<()> {
        self.host.with_state(|s| s.prs.get_mut(&10).map(edit))?;
        Ok(())
    }

    fn asks(&self) -> Result<Vec<AskRecord>> {
        self.store.list_asks(Some("demo"), true)
    }

    fn answer(&self, choice: &str) -> Result<()> {
        let asks = self.asks()?;
        let ask = asks.first().ok_or_else(|| anyhow!("no ask"))?;
        self.store.answer_ask(&ask.id, choice, "owner")?;
        Ok(())
    }

    fn states(&self) -> Result<(String, String)> {
        Ok((self.host.get_pr(10)?.state, self.host.get_issue(1)?.state))
    }

    fn spent(&self) -> Result<(usize, usize)> {
        let lanes = self.lanes.with_state(|s| s.spawned.len())?;
        Ok((lanes, self.host.with_state(|s| s.merge_calls)?))
    }
}

fn bundle(rig: &Rig, titles: &[&str]) -> Result<Vec<u64>> {
    let issues = titles.iter().map(|title| rig.host.create_issue(title, "", &[]));
    let issues = issues.collect::<Result<Vec<_>>>()?;
    let entry = rig.entry()?;
    rig.store.bundle_form(&NewBundle {
        repo: "demo",
        filed: &rig.host.get_issue(1)?,
        issues: &issues,
        keep_open: true,
        undo: "",
        actor: "test",
    })?;
    rig.store.queue_upsert(&entry)?;
    Ok(issues.into_iter().map(|i| i.number).collect())
}

#[test]
fn bug_361_a_pr_squashed_in_with_another_gets_one_ask_and_no_lane_or_check() -> Result<()> {
    let steps = [
        (CheckState::None, None),
        (CheckState::Pass, None),
        (CheckState::Fail, None),
        (CheckState::Pass, Some("FAIL")),
        (CheckState::Pass, Some("PASS")),
    ];
    for updated in [false, true] {
        let mut rig = Rig::new(&format!("squashed-{updated}"))?;
        let mut head = rig.work(1)?;
        let landing = rig.land(1)?;
        push_change(&rig.seed, "staging", "", "later.txt", "later\n")?;
        if updated {
            git(&rig.seed, &["checkout", "-q", "drover/issue-1"])?;
            git(&rig.seed, &["merge", "-q", "--no-edit", "staging"])?;
            git(&rig.seed, &["push", "-q", "origin", "drover/issue-1"])?;
            head = git(&rig.seed, &["rev-parse", "HEAD"])?;
        }
        for (checks, verdict) in steps {
            rig.reset()?;
            rig.queue(1, &head, checks, verdict)?;
            rig.drive()?;
            rig.drive()?;

            let asks = rig.asks()?;
            let [ask] = asks.as_slice() else { bail!("{asks:?}") };
            assert_eq!(ask.kind, EMPTY_PR_ASK_KIND);
            let short = landing.get(..7).unwrap_or_default();
            let named = format!("already on `staging`, since `{short}` (staging: work-1.txt)");
            assert!(ask.question.contains(&named), "{}", ask.question);
            let options = [CLOSE_EMPTY_PR_AS_DONE, CLOSE_EMPTY_PR_AND_REQUEUE, KEEP_EMPTY_PR];
            assert_eq!(ask.options, options);
            assert_eq!(rig.entry()?.stage, IssueStage::WaitingAsk);
            assert_eq!(rig.spent()?, (0, 0), "{checks:?} {verdict:?}");
            assert_eq!(rig.host.with_state(|s| s.checks.get(&head).copied())?, Some(checks));
            assert_eq!(rig.states()?, ("open".into(), "open".into()));
        }
    }
    Ok(())
}

#[test]
fn bug_361_a_merge_with_no_changes_to_squash_asks_after_one_try() -> Result<()> {
    let rig = Rig::new("refused")?;
    rig.queue(1, &rig.work(1)?, CheckState::Pass, Some("PASS"))?;
    rig.host.with_state(|s| s.refuse_merge = Some(NO_CHANGES.into()))?;
    let actions = drive_demo(&rig.cfg, &rig.store, &rig.host, &rig.lanes, &Blind::default())?.actions;
    assert!(actions.iter().any(|a| a.contains("the clone is gone")), "{actions:?}");
    let asks = rig.asks()?;
    let [ask] = asks.as_slice() else { bail!("{asks:?}") };
    assert_eq!(ask.kind, EMPTY_PR_ASK_KIND);
    assert!(ask.question.contains("did not find the commit"), "{}", ask.question);
    let workflow = rig.entry()?.workflow;
    assert_eq!((workflow.merge_retry, workflow.pending_merge), (None, None));
    assert_eq!(rig.spent()?, (0, 1));
    Ok(())
}

#[test]
fn bug_361_a_real_pr_and_a_failed_comparison_go_on_as_before() -> Result<()> {
    let rig = Rig::new("real")?;
    rig.queue(1, &rig.work(1)?, CheckState::Pass, None)?;
    rig.drive()?;
    assert_eq!((rig.entry()?.stage, rig.asks()?.len()), (IssueStage::Review, 0));

    let (rig, _) = Rig::landed("blind")?;
    drive_demo(&rig.cfg, &rig.store, &rig.host, &rig.lanes, &Blind::default())?;
    assert_eq!((rig.entry()?.stage, rig.asks()?.len()), (IssueStage::Merged, 0));
    Ok(())
}

#[test]
fn bug_361_an_empty_pr_still_in_work_is_left_alone() -> Result<()> {
    for stage in [IssueStage::Impl, IssueStage::Fix] {
        let (rig, _) = Rig::landed(&format!("live-{}", stage.as_str()))?;
        let name = format!("drv-demo-1-{}", stage.as_str());
        let lane = LaneInfo {
            name: name.clone(),
            repo: Some("demo".into()),
            issue: Some(1),
            state: "working".into(),
            ..LaneInfo::default()
        };
        rig.lanes.with_state(|s| s.lanes.insert(name.clone(), lane))?;
        rig.edit(|e| (e.stage, e.lane) = (stage, Some(name)))?;
        rig.drive()?;
        assert_eq!((rig.entry()?.stage, rig.asks()?.len()), (stage, 0));
    }
    let (rig, head) = Rig::landed("draft")?;
    rig.edit_pr(|p| p.draft = true)?;
    rig.drive()?;
    assert_eq!((rig.asks()?.len(), rig.spent()?), (0, (0, 0)));

    rig.edit_pr(|p| p.draft = false)?;
    let sent = PendingMerge {
        pr: 10,
        head,
        branch: "drover/issue-1".into(),
        base: "staging".into(),
    };
    rig.edit(|e| e.workflow.pending_merge = Some(sent))?;
    rig.drive()?;
    assert_eq!((rig.entry()?.stage, rig.asks()?.len()), (IssueStage::Merged, 0));
    Ok(())
}

#[test]
fn bug_361_each_answer_does_only_what_it_says() -> Result<()> {
    let state = |pr: &str, issue: &str| (pr.to_string(), issue.to_string());
    let (mut rig, head) = Rig::landed("answers")?;
    for (answer, states, stage) in [
        (CLOSE_EMPTY_PR_AS_DONE, state("closed", "closed"), IssueStage::Closed),
        (CLOSE_EMPTY_PR_AND_REQUEUE, state("closed", "open"), IssueStage::Queued),
        (KEEP_EMPTY_PR, state("open", "open"), IssueStage::Parked),
        ("let me look first", state("open", "open"), IssueStage::WaitingAsk),
    ] {
        rig.reset()?;
        rig.queue(1, &head, CheckState::Pass, Some("PASS"))?;
        rig.drive()?;
        rig.answer(answer)?;
        rig.drive()?;
        assert_eq!((rig.states()?, rig.entry()?.stage), (states, stage), "{answer}");
        assert_eq!(rig.spent()?, (0, 0), "{answer}");
    }
    rig.reset()?;
    rig.queue(1, &head, CheckState::Pass, Some("PASS"))?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AND_REQUEUE)?;
    rig.drive()?;
    rig.drive()?;
    let entry = rig.entry()?;
    assert_eq!((entry.stage, entry.pr_number), (IssueStage::Impl, None));
    assert_eq!(entry.workflow.impl_branch.as_deref(), Some("drover/issue-1-fresh-2"));
    Ok(())
}

#[test]
fn bug_361_a_close_that_fails_is_tried_again_and_a_changed_pr_stays_open() -> Result<()> {
    let (rig, _) = Rig::landed("retry")?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
    rig.host.with_state(|s| s.closes_prs = false)?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("close it by hand"), "{waiting}");
    rig.host.with_state(|s| {
        s.closes_prs = true;
        s.fail_close_issue.insert(1);
    })?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "open".into()));
    assert_eq!(rig.entry()?.stage, IssueStage::Queued);
    rig.host.with_state(|s| s.fail_close_issue.clear())?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "closed".into()));
    assert_eq!((rig.entry()?.stage, rig.spent()?), (IssueStage::Closed, (0, 0)));

    let (rig, old) = Rig::landed("pushed")?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
    let new = push_change(&rig.seed, "drover/issue-1", &old, "more.txt", "more\n")?;
    rig.edit_pr(|p| p.head_sha = new)?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("open".into(), "open".into()));
    assert_eq!((rig.entry()?.workflow.empty_pr, rig.asks()?.len()), (None, 0));
    Ok(())
}

#[test]
fn bug_361_an_empty_pr_never_joins_a_batch() -> Result<()> {
    let mut rig = Rig::new("batch")?;
    rig.cfg.batch_max = Some(4);
    rig.cfg.update_before_review = false;
    for issue in 1..=3 {
        let head = rig.work(issue)?;
        rig.queue(issue, &head, CheckState::None, Some("PASS"))?;
    }
    rig.land(2)?;
    rig.drive()?;
    let events = rig.store.recent_events(Some("demo"), 50)?;
    let planned = events.iter().find(|e| e.kind == "batch-planned");
    let data = planned
        .map(|e| e.data.to_string())
        .ok_or_else(|| anyhow!("{events:?}"))?;
    let holds = |issue: u64| data.contains(&format!("\"issue\":{issue}"));
    assert_eq!([holds(1), holds(2), holds(3)], [true, false, true], "{data}");
    let asks = rig.asks()?;
    assert_eq!(asks.iter().map(|a| a.issue).collect::<Vec<_>>(), [Some(2)]);
    Ok(())
}

#[test]
fn bug_361_closing_a_bundle_as_done_closes_its_issues_and_a_failure_is_tried_again() -> Result<()> {
    let (rig, _) = Rig::landed("bundle")?;
    let issues = bundle(&rig, &["Small a", "Small b"])?;
    let second = issues.last().copied().unwrap_or_default();
    rig.host.with_state(|s| s.fail_close_issue.insert(second))?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("settling the bundled issues failed"), "{waiting}");
    assert_eq!(rig.host.get_issue(1)?.state, "open");

    rig.host.with_state(|s| s.fail_close_issue.clear())?;
    rig.drive()?;
    assert_eq!(rig.entry()?.stage, IssueStage::Closed);
    for n in issues.into_iter().chain([1]) {
        assert_eq!(rig.host.get_issue(n)?.state, "closed", "#{n}");
    }
    Ok(())
}
