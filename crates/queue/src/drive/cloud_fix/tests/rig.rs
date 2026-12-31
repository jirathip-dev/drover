use super::BOTH;
use crate::cloud::loan::kill;
use crate::cloud::runs::NoLane;
use crate::config::cloud::MayUse;
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::{Store, StoreAccess};
use crate::drive::lookup::tests::tells;
use crate::drive::slot::Slot;
use crate::drive::DriveTurn;
use crate::heavy::commands::share_turns;
use crate::heavy::{HeavyHolder, HeavySlots};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::cloud::run::{run_of, CloudEnd, CloudRun, Step};
use crate::model::notes::record_findings;
use crate::model::{CheckState, EventRecord, IssueStage, LaneInfo, QueueEntry};
use crate::scratch::ScratchDir;
use crate::shed::fake_runs::FakeEnd;
use crate::shed::{FakeLaneRunner, LaneRunner, SpawnSpec, Unfinished};
use crate::test_support::drive_turn;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use anyhow::{anyhow, Context, Result};
use drover_checks::test_support::{commit_in, git, init_pr_fixture, push_change};
use drover_store::test_support::stop_before;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) struct Rig {
    pub tmp: ScratchDir,
    pub wt: PathBuf,
    pub clone: PathBuf,
    pub all: Config,
    pub may: MayUse,
    pub busy: bool,
    pub slots: Option<Arc<Slot>>,
    pub pr: u64,
    pub store: Store,
    pub host: FakeHost,
    pub vms: FakeLaneRunner,
    pub trees: GitWorktreeManager,
}

impl Rig {
    pub(super) fn new(tag: &str, why: &str) -> Result<Self> {
        let (tmp, _, work_dir, cfg) = init_pr_fixture(&format!("cloud-fix-{tag}"))?;
        let host = FakeHost::new();
        host.with_state(|s| s.origin = Some(tmp.join("origin.git")))?;
        let store = Store::open(&tmp.join("drover.db"))?;
        let issue = host.create_issue("Repair", "AC", &[])?.number;
        store.queue_add("demo", issue, None, None, "t")?;
        let pr = host.create_pr("Repair", "Fixes #1", "issue-1", "staging")?.number;
        let mut all = Config {
            max_heavy_in_flight: Some(1),
            state_db: tmp.join("state.db"),
            ..Config::default()
        };
        let demo = RepoConfig {
            provider: ProviderKind::Forgejo,
            check_cmd: Some("true".into()),
            heavy: true,
            update_before_review: false,
            max_rounds: 9,
            private_names: vec!["SecretClient".into()],
            ..cfg
        };
        all.repo.insert("demo".into(), demo);
        share_turns(&mut all, &tmp.join("drover.toml"));
        let rig = Self {
            wt: work_dir.join("demo/issue-1"),
            clone: work_dir.join("demo/repo.git"),
            tmp,
            all,
            may: BOTH,
            busy: false,
            slots: None,
            pr,
            store,
            host,
            vms: FakeLaneRunner::default(),
            trees: GitWorktreeManager { work_dir },
        };
        rig.failed(why, "the parser drops a row")?;
        Ok(rig)
    }

    pub(super) fn started(tag: &str) -> Result<Self> {
        let rig = Self::new(tag, "checks")?;
        rig.tick("spawned fix round 1 (checks failed)")?;
        assert_eq!(rig.ran()?, [true]);
        Ok(rig)
    }

    pub(super) fn each_repo(&mut self, change: impl FnMut(&mut RepoConfig)) {
        self.all.repo.values_mut().for_each(change);
    }

    pub(super) fn pin_account(&mut self) {
        self.each_repo(|demo| demo.account = Some("alice".into()));
    }

    pub(super) fn published(&self) -> Result<String> {
        git(&self.tmp.join("origin.git"), &["rev-parse", "issue-1"])
    }

    pub(super) fn failed(&self, why: &str, findings: &str) -> Result<()> {
        let head = self.published()?;
        let findings = self.all.repo("demo")?.scrub(findings);
        let review = why == "review";
        let state = if review { CheckState::Pass } else { CheckState::Fail };
        self.host.with_state(|s| s.checks.insert(head.clone(), state))?;
        self.change(|e| {
            (e.pr_number, e.head_sha) = (Some(self.pr), Some(head.clone()));
            e.workflow.pr_head_branch = Some("issue-1".into());
            e.stage = [IssueStage::Checking, IssueStage::Review][usize::from(review)];
            e.last_verdict = review.then(|| "FAIL".into());
            record_findings(e, Some(&head), &findings);
        })
    }

    pub(super) fn entry(&self) -> Result<QueueEntry> {
        self.store.queue_get("demo", 1)?.context("no entry")
    }

    pub(super) fn change(&self, change: impl FnOnce(&mut QueueEntry)) -> Result<()> {
        let mut entry = self.entry()?;
        change(&mut entry);
        self.store.queue_upsert(&entry)
    }

    pub(super) fn drive(&self) -> Result<Vec<String>> {
        self.drive_in(&self.trees)
    }

    pub(super) fn drive_in(&self, trees: &dyn WorktreeManager) -> Result<Vec<String>> {
        let mut slots = HeavySlots::from_lanes(&self.all, &self.vms.list_lanes(None).unwrap_or_default());
        if self.busy {
            let [repo, lane, role] = ["big", "drv-big-9-impl", "impl"].map(String::from);
            let issue = Some(9);
            slots.take(HeavyHolder {
                repo,
                issue,
                lane,
                role,
            });
        }
        let mut turn = DriveTurn {
            cloud: self.may,
            slots: self.slots.clone(),
            ..DriveTurn::default()
        };
        for _ in 0..6 {
            let cfg = self.all.repo("demo")?;
            let slots = Some(&mut slots);
            let report = drive_turn(cfg, &self.store, &self.host, &self.vms, trees, &mut turn, slots)?;
            if let Some(report) = report {
                return Ok(report.actions);
            }
        }
        Err(anyhow!("the drive did not end"))
    }

    #[track_caller]
    pub(super) fn tick(&self, wanted: &str) -> Result<()> {
        tells(&self.drive()?, &[wanted]);
        Ok(())
    }

    pub(super) fn ran(&self) -> Result<Vec<bool>> {
        let kinds = ["spawn-fix", "cloud-fix-started"];
        let events = self.store.events_of_kinds("demo", &kinds)?;
        Ok(events.iter().map(|e| e.kind == kinds[1]).collect())
    }

    pub(super) fn run(&self) -> Result<CloudRun> {
        self.store.cloud_run(&self.sent()?.name)?.context("no cloud fix")
    }

    pub(super) fn sent(&self) -> Result<SpawnSpec> {
        let asked = self.vms.with_state(|s| s.runs.asked.last().cloned())?;
        Ok(asked.context("Shed was not asked")?.0)
    }

    pub(super) fn clouds(&self) -> Result<(usize, usize)> {
        self.vms
            .with_state(|s| (s.runs.prompts.len(), s.lanes.values().filter(|l| l.cloud).count()))
    }

    pub(super) fn mergeable(&self, mergeable: bool) -> Result<()> {
        self.host
            .with_state(|s| s.prs.values_mut().for_each(|pr| pr.mergeable = mergeable))
    }

    pub(super) fn works(&self, name: &str, issue: u64) -> Result<()> {
        let lane = LaneInfo {
            name: name.into(),
            repo: Some("demo".into()),
            issue: Some(issue),
            state: "working".into(),
            ..LaneInfo::default()
        };
        self.vms.with_state(|s| s.lanes.insert(name.into(), lane)).map(drop)
    }

    pub(super) fn next_on_the_branch(&self) -> Result<QueueEntry> {
        let next = self.host.create_issue("Next", "AC", &[])?.number;
        self.store.queue_add("demo", next, None, None, "t")?;
        let mut other = self.store.queue_get("demo", next)?.context("no entry")?;
        other.workflow.impl_branch = Some("issue-1".into());
        self.store.queue_upsert(&other)?;
        Ok(other)
    }

    pub(super) fn second_pr(&self) -> Result<QueueEntry> {
        let mut next = self.next_on_the_branch()?;
        let branch = format!("issue-{}", next.issue);
        let head = push_change(&self.tmp.join("seed"), &branch, "staging", "third", "third")?;
        let text = format!("Fixes #{}", next.issue);
        let pr = self.host.create_pr("Next", &text, &branch, "staging")?.number;
        self.host
            .with_state(|s| s.checks.insert(head.clone(), CheckState::Fail))?;
        (next.pr_number, next.head_sha, next.stage) = (Some(pr), Some(head), IssueStage::Checking);
        (next.workflow.impl_branch, next.workflow.pr_head_branch) = (None, Some(branch));
        self.store.queue_upsert(&next)?;
        Ok(next)
    }

    pub(super) fn checkout_runs(&self, script: &str) -> Result<()> {
        let seed = self.tmp.join("seed");
        push_change(&seed, "issue-1", &self.published()?, ".gitattributes", "zz filter=late")?;
        push_change(&seed, "issue-1", "issue-1", "zz", "text")?;
        self.failed("checks", "one more")?;
        git(&self.clone, &["config", "filter.late.smudge", script]).map(drop)
    }

    pub(super) fn landed(&self) -> Result<Option<bool>> {
        Ok(self.event("cloud-fix-ended")?.data["published"].as_bool())
    }

    pub(super) fn shown(&self) -> Result<(String, String)> {
        Ok((self.published()?, self.body()?))
    }

    pub(super) fn is_out(&self) -> Result<bool> {
        Ok(self.store.cloud_run_out("demo", 1)?.is_some())
    }

    pub(super) fn lane(&self) -> Result<String> {
        self.entry()?.lane.map_or_else(|| Ok(self.run()?.lane), Ok)
    }

    pub(super) fn time_is_over(&self) -> Result<()> {
        let mut run = self.run()?;
        if let Some(ask) = run.ask.as_mut() {
            ask.asked_at = 1;
        }
        self.store.save_cloud_run(&run)
    }

    pub(super) fn shed_says(&self, end: CloudEnd) -> Result<()> {
        self.vms.with_state(|s| s.runs.end = FakeEnd::Is(end))
    }

    pub(super) fn no_lane(&self, why: Option<NoLane>) -> Result<()> {
        self.vms.with_state(|s| s.runs.no_lane = why)
    }

    pub(super) fn asked(&self) -> Result<usize> {
        self.vms.with_state(|s| s.runs.asked.len())
    }

    pub(super) fn git_answers(&self, answers: bool) -> Result<()> {
        let (here, away) = (self.tmp.join("origin.git"), self.tmp.join("away.git"));
        if here.exists() == answers {
            return Ok(());
        }
        let (from, to) = if answers { (away, here) } else { (here, away) };
        Ok(std::fs::rename(from, to)?)
    }

    #[track_caller]
    pub(super) fn is_quiet(&self) -> Result<()> {
        let news = || Ok::<_, anyhow::Error>((self.store.recent_events(None, 500)?.len(), self.entry()?.waiting));
        let before = news()?;
        for _ in 0..2 {
            assert_eq!((self.drive()?, news()?), (vec![], before.clone()));
        }
        Ok(())
    }

    pub(super) fn event(&self, kind: &str) -> Result<EventRecord> {
        let mut events = self.store.events_of_kinds("demo", &[kind])?;
        assert_eq!(events.len(), 1, "{kind}: {events:?}");
        events.pop().context("no event")
    }

    pub(super) fn last(&self) -> Result<SpawnSpec> {
        self.vms.with_state(|s| s.spawned.last().cloned())?.context("no lane")
    }

    pub(super) fn commit(&self, file: &str, text: &str) -> Result<String> {
        commit_in(&self.run()?.folder, file, text)
    }

    pub(super) fn ends(&self, output: &str) -> Result<()> {
        self.vms.finish_lane(&self.lane()?, 0, output)
    }

    pub(super) fn body(&self) -> Result<String> {
        Ok(self.host.get_pr(self.pr)?.body)
    }

    pub(super) fn killed(&self) -> Result<()> {
        let lane = self.lane()?;
        kill(&self.vms, StoreAccess::Direct(&self.store), &lane)?;
        self.store.lane_watch_forget(&lane)?;
        self.store.queue_clear_lane(&lane)?;
        let data = json!({"lane": lane, "action": "kill"});
        self.store
            .append_event("demo", Some(1), "lane-killed", "owner", &data)
            .map(drop)
    }

    pub(super) fn is_cut_off(&self) -> Result<()> {
        let (lane, why, messages, is_last) = (self.lane()?, "cancelled".into(), 0, true);
        let turn = Unfinished { why, messages, is_last };
        self.vms.with_state(|s| s.unfinished.insert(lane, turn)).map(drop)
    }

    #[track_caller]
    pub(super) fn stops_before(&self, when: &str) -> Result<()> {
        stop_before(&self.store, Some(("cloud_runs", when)))?;
        let stopped = self.drive();
        assert!(stopped.is_err(), "{when}: {stopped:?}");
        stop_before(&self.store, None)
    }

    pub(super) fn checkout(&self) -> Result<()> {
        self.trees
            .prepare("demo", self.all.repo("demo")?, 1, "issue-1")
            .map(drop)
    }

    pub(super) fn checkout_now(&self) -> Result<[String; 4]> {
        let edited = std::fs::read_to_string(self.wt.join("file"))?;
        let (head, status) = (["rev-parse", "HEAD"], ["status", "--porcelain", "-b"]);
        let branch = git(&self.clone, &["rev-parse", "refs/heads/issue-1"])?;
        Ok([git(&self.wt, &head)?, git(&self.wt, &status)?, branch, edited])
    }

    pub(super) fn paused(&mut self, paused: bool) {
        self.each_repo(|demo| demo.paused = paused);
    }

    #[track_caller]
    pub(super) fn has_ref(&self, made: &str) -> Result<String> {
        let kept = format!("refs/drover/cloud/{}/pin/{made}", self.run()?.id);
        assert_eq!(git(&self.clone, &["rev-parse", &kept])?, made);
        Ok(kept)
    }

    #[track_caller]
    pub(super) fn kept(&self, made: &str) -> Result<()> {
        let kept = self.has_ref(made)?;
        let last = self.last()?;
        assert!(run_of(&last.name).is_none(), "the next fix runs here");
        assert!(last.prompt.contains(&kept), "the next lane is told: {}", last.prompt);
        Ok(())
    }

    pub(super) fn asks(&self) -> Result<usize> {
        Ok(self.store.list_asks(Some("demo"), true)?.len())
    }

    pub(super) fn goes_on(&self, in_cloud: bool) -> Result<()> {
        let now = self.entry()?;
        assert_eq!((now.round, now.workflow.cloud_lane), (1, false), "{:?}", now.waiting);
        let fixed = commit_in(&self.wt, "again", "text")?;
        git(&self.wt, &["push", "-q", "origin", "HEAD:refs/heads/issue-1"])?;
        self.host.with_state(|s| s.checks.insert(fixed, CheckState::Fail))?;
        self.ends("done")?;
        self.tick("spawned fix round 2 (checks failed)")?;
        assert_eq!(self.ran()?.last(), Some(&in_cloud));
        assert_eq!(self.entry()?.workflow.fixes_here, None);
        Ok(())
    }
}

pub(super) fn whole(head: &str) -> CloudEnd {
    CloudEnd {
        head: Some(head.into()),
        landed: true,
        gone: true,
        ..CloudEnd::default()
    }
}

pub(super) fn at(step: Step) -> String {
    let step = serde_json::to_value(step).unwrap_or_default();
    format!("NEW.data LIKE '%\"step\":{step}%'")
}
