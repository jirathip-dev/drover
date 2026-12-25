use super::{acted, demo_service_with, entry, finish, green_pr, sample_entry};
use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::dispatch::action_needs_slot;
use crate::drive::WorktreeManager;
use crate::flow::{decide, FlowAction, IssueFacts};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{
    CheckState, IssueStage, QueueEntry, SpikeDecision, SpikeState, SPIKE_DROP_OPTION, SPIKE_PROMOTE_OPTION,
};
use crate::scratch::ScratchDir;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const HEAD: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

#[derive(Default)]
struct SpikeWorktree {
    prepared: Mutex<Vec<String>>,
    deleted: Mutex<Vec<String>>,
    fail_delete: Mutex<bool>,
    root: Option<ScratchDir>,
}

impl WorktreeManager for SpikeWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        self.prepared
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push(branch.to_string());
        Ok(PathBuf::from(format!("/tmp/drv-test-issue-{issue}")))
    }

    fn issue_worktree(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64) -> Option<PathBuf> {
        Some(self.root.as_ref()?.join(format!("issue-{issue}")))
    }

    fn run_checks(&self, _cwd: &Path, _check_cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-test-job-{job}")))
    }

    fn remote_head(&self, _repo_name: &str, _cfg: &RepoConfig, _branch: &str) -> Result<Option<String>> {
        Ok(Some(HEAD.into()))
    }

    fn delete_branch(&self, _repo_name: &str, _cfg: &RepoConfig, branch: &str) -> Result<()> {
        if *self.fail_delete.lock().map_err(|_| anyhow!("poisoned"))? {
            return Err(anyhow!("remote unreachable"));
        }
        self.deleted
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push(branch.to_string());
        Ok(())
    }
}

struct Rig {
    svc: DroverService,
    host: FakeHost,
    lanes: Arc<FakeLaneRunner>,
    wt: Arc<SpikeWorktree>,
}

fn rig(cfg: RepoConfig) -> Result<Rig> {
    rig_with(cfg, SpikeWorktree::default())
}

fn rig_with(cfg: RepoConfig, wt: SpikeWorktree) -> Result<Rig> {
    let wt = Arc::new(wt);
    let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
    Ok(Rig { svc, host, lanes, wt })
}

fn roles_spawned(lanes: &FakeLaneRunner) -> Result<Vec<String>> {
    lanes.with_state(|s| s.spawned.iter().map(|l| l.role.clone()).collect())
}

fn age_spike(svc: &DroverService, issue: u64, secs: i64) -> Result<()> {
    svc.with_store(|s| {
        s.queue_update_workflow("demo", issue, |_, wf| {
            let sp = wf.spike.as_mut().ok_or_else(|| anyhow!("not a spike"))?;
            sp.started_at = sp.started_at.map(|t| t - secs);
            Ok(())
        })
        .map(|_| ())
    })
}

fn note(proposed: &[&str], adr: bool) -> String {
    let items: Vec<String> = proposed.iter().map(|t| format!("- {t} :: spec for {t}")).collect();
    format!(
        "chatter before the note\n## Spike findings\n### Question\nCan gadgets stream?\n### Answer\nYes, with a buffer.\n\
### Recommendation\nBuild it.\n### Prototype\n`wip/spike-1-try-gadget-streaming` shows a buffered stream.\n\
### Proposed issues\n{}\nADR needed: {}\n",
        items.join("\n"),
        if adr { "yes" } else { "no" }
    )
}

fn run_spike_to_ask(r: &Rig, output: &str) -> Result<u64> {
    let issue = r
        .host
        .create_issue("Try gadget streaming", "Question: can gadgets stream?", &[])?;
    let queued = r.svc.queue_add_spike("demo", issue.number, None, "test")?;
    assert_eq!(
        queued
            .workflow
            .spike
            .as_ref()
            .map(|s| (s.branch.as_str(), s.timebox_secs)),
        Some(("wip/spike-1-try-gadget-streaming", 7200))
    );
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spawned spike lane"), "{reports:?}");
    finish(&r.lanes, "drv-demo-1-spike", output)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike findings posted"), "{reports:?}");
    assert!(acted(&reports, "escalated ask"), "{reports:?}");
    Ok(issue.number)
}

fn answer_spike_ask(svc: &DroverService, issue: u64, answer: &str) -> Result<()> {
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .find(|a| a.issue == Some(issue))
        .ok_or_else(|| anyhow!("no open ask for #{issue}"))?;
    assert_eq!(ask.options, [SPIKE_PROMOTE_OPTION, SPIKE_DROP_OPTION]);
    svc.answer_ask(&ask.id, answer, "owner")?;
    Ok(())
}

#[test]
fn spike_runs_one_lane_on_a_wip_branch_and_never_opens_reviews_or_merges() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let issue = r
        .host
        .create_issue("Try gadget streaming", "Question: can gadgets stream?", &[])?;
    r.svc.queue_add_spike("demo", issue.number, None, "test")?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&reports, "on wip/spike-1-try-gadget-streaming (time box 2h)"),
        "{reports:?}"
    );
    assert_eq!(
        reports.first().map(|r| r.in_flight),
        Some(1),
        "a spike counts toward max_in_flight"
    );
    let e = entry(&r.svc, issue.number)?;
    assert_eq!(e.stage, IssueStage::Spike);
    assert!(e.workflow.spike.as_ref().is_some_and(|s| s.started_at.is_some()));
    assert_eq!(
        r.wt.prepared.lock().map_err(|_| anyhow!("poisoned"))?.as_slice(),
        ["wip/spike-1-try-gadget-streaming"]
    );
    let prompt = r.lanes.with_state(|s| s.spawned.first().map(|l| l.prompt.clone()))?;
    let prompt = prompt.ok_or_else(|| anyhow!("no lane"))?;
    for part in [
        "Question: can gadgets stream?",
        "`git push -u origin wip/spike-1-try-gadget-streaming`",
        "never open a PR",
        "PNG file in `docs/design/spike-1/`",
        "`five problems, dark.png`",
        "## Spike findings",
        "Time box: 2h",
    ] {
        assert!(prompt.contains(part), "prompt lacks {part:?}:\n{prompt}");
    }

    Ok(())
}

#[test]
fn a_finished_spike_posts_its_note_and_never_checks_reviews_or_merges_a_pr() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let issue = r
        .host
        .create_issue("Try gadget streaming", "Question: can gadgets stream?", &[])?;
    r.svc.queue_add_spike("demo", issue.number, None, "test")?;
    r.svc.drive_now(Some("demo"), "test")?;
    r.host.create_pr(
        "Try gadget streaming",
        "Fixes #1",
        "wip/spike-1-try-gadget-streaming",
        "staging",
    )?;
    finish(&r.lanes, "drv-demo-1-spike", &note(&["Add stream buffer"], false))?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&reports, "spike findings posted (written by lane)"),
        "{reports:?}"
    );
    assert!(acted(&reports, "escalated ask"), "{reports:?}");
    for _ in 0..2 {
        let reports = r.svc.drive_now(Some("demo"), "test")?;
        assert!(!acted(&reports, "checks"), "{reports:?}");
        assert!(!acted(&reports, "spawned"), "{reports:?}");
    }
    assert_eq!(roles_spawned(&r.lanes)?, ["spike"]);
    assert!(r.host.with_state(|s| s.merged_prs.is_empty())?);

    let comments = r.host.with_state(|s| s.comments.clone())?;
    let posted = comments
        .iter()
        .find(|(n, c)| *n == issue.number && c.starts_with("## Spike findings"))
        .ok_or_else(|| anyhow!("no findings comment: {comments:?}"))?;
    assert!(posted.1.contains("### Answer\nYes, with a buffer."), "{}", posted.1);
    assert!(!posted.1.contains("chatter before the note"), "{}", posted.1);
    assert!(
        posted
            .1
            .contains(&format!("`wip/spike-1-try-gadget-streaming` at `{HEAD}`")),
        "{}",
        posted.1
    );
    let e = entry(&r.svc, issue.number)?;
    assert_eq!(e.stage, IssueStage::WaitingAsk);
    assert_eq!(e.pr_number, None);
    assert_eq!(e.workflow.spike.and_then(|s| s.head).as_deref(), Some(HEAD));
    Ok(())
}

fn assert_names_the_spike(body: &str) {
    assert!(body.starts_with("spec for One"), "{body}");
    assert!(body.contains("Seeded by spike #1"), "{body}");
    assert!(
        body.contains("for reference only: start fresh from `staging`"),
        "{body}"
    );
    assert!(body.contains(HEAD), "{body}");
}

#[test]
fn promote_files_every_proposed_issue_fresh_and_closes_the_spike() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let titles = ["One", "Two", "Three", "Four", "Five", "Six"];
    let issue = run_spike_to_ask(&r, &note(&titles, true))?;
    r.host.with_state(|s| s.fail_create_issue.insert("Two".into()))?;
    answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
    assert_eq!(
        entry(&r.svc, issue)?.workflow.spike.and_then(|s| s.decision),
        Some(SpikeDecision::Promote)
    );
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promote paused"), "{reports:?}");
    assert_eq!(entry(&r.svc, issue)?.workflow.spike.map(|s| s.filed.len()), Some(2));
    r.host.with_state(|s| s.fail_create_issue.clear())?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promoted, filed 7 issue(s)"), "{reports:?}");

    let (issues, comments) = r.host.with_state(|s| (s.issues.clone(), s.comments.clone()))?;
    let filed: Vec<&str> = issues
        .values()
        .filter(|i| i.number != issue)
        .map(|i| i.title.as_str())
        .collect();
    assert_eq!(
        filed,
        [
            "ADR: Try gadget streaming",
            "One",
            "Two",
            "Three",
            "Four",
            "Five",
            "Six"
        ]
    );
    let adr = issues
        .values()
        .find(|i| i.title.starts_with("ADR:"))
        .ok_or_else(|| anyhow!("no ADR"))?;
    assert_eq!(adr.labels, ["architect"]);
    let one = issues.values().find(|i| i.title == "One");
    assert_names_the_spike(one.map_or("", |i| i.body.as_str()));
    let summary = comments
        .iter()
        .find(|(_, c)| c.starts_with("**Spike promoted.**"))
        .ok_or_else(|| anyhow!("no promote comment"))?;
    assert!(summary.1.contains("#2, #3, #4, #5, #6, #7, #8."), "{}", summary.1);
    assert!(!summary.1.contains("Filed here, because"), "{}", summary.1);

    let queued: Vec<u64> = r.svc.queue_list(Some("demo"), true)?.iter().map(|e| e.issue).collect();
    assert_eq!(queued, [issue]);
    assert_eq!(entry(&r.svc, issue)?.stage, IssueStage::Closed);
    assert_eq!(issues.get(&issue).map(|i| i.state.as_str()), Some("closed"));
    assert!(r.wt.deleted.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
    assert!(!acted(&r.svc.drive_now(Some("demo"), "test")?, "spike"));
    Ok(())
}

#[test]
fn drop_deletes_the_spike_branch_and_closes_the_issue() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let issue = run_spike_to_ask(&r, &note(&["One"], false))?;
    answer_spike_ask(&r.svc, issue, SPIKE_DROP_OPTION)?;
    *r.wt.fail_delete.lock().map_err(|_| anyhow!("poisoned"))? = true;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike drop paused: remote unreachable"), "{reports:?}");
    assert_ne!(entry(&r.svc, issue)?.stage, IssueStage::Closed);
    *r.wt.fail_delete.lock().map_err(|_| anyhow!("poisoned"))? = false;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&reports, "spike dropped, deleted wip/spike-1-try-gadget-streaming"),
        "{reports:?}"
    );
    assert_eq!(
        r.wt.deleted.lock().map_err(|_| anyhow!("poisoned"))?.as_slice(),
        ["wip/spike-1-try-gadget-streaming"]
    );
    assert_eq!(entry(&r.svc, issue)?.stage, IssueStage::Closed);
    assert_eq!(r.host.with_state(|s| s.issues.len())?, 1);
    Ok(())
}

#[test]
fn time_box_sends_one_wrap_up_then_closes_the_lane_and_drover_writes_the_note() -> Result<()> {
    let r = rig(RepoConfig {
        spike_grace_secs: 120,
        ..RepoConfig::default()
    })?;
    let issue = r
        .host
        .create_issue("Try gadget streaming", "Question: can gadgets stream?", &[])?;
    r.svc.queue_add_spike("demo", issue.number, Some(600), "test")?;
    assert!(acted(&r.svc.drive_now(Some("demo"), "test")?, "(time box 10m)"));

    age_spike(&r.svc, issue.number, 300)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&reports, "spike time box"), "{reports:?}");

    age_spike(&r.svc, issue.number, 301)?;
    assert!(acted(&r.svc.drive_now(Some("demo"), "test")?, "spike time box is up"));
    assert!(!acted(&r.svc.drive_now(Some("demo"), "test")?, "spike time box is up"));
    let sent = r.lanes.with_state(|s| s.sent.clone())?;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent.iter()
            .all(|(l, t)| l == "drv-demo-1-spike" && t.contains("Time is up")),
        "{sent:?}"
    );

    r.lanes.with_state(|s| {
        s.tails
            .insert("drv-demo-1-spike".into(), "tried a buffer, half done".into())
    })?;
    age_spike(&r.svc, issue.number, 120)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike time box and grace ran out"), "{reports:?}");
    assert!(
        acted(&reports, "spike findings posted (written by drover)"),
        "{reports:?}"
    );
    assert!(acted(&reports, "escalated ask"), "{reports:?}");
    assert!(!acted(&reports, "spawned"), "{reports:?}");
    assert!(r.lanes.with_state(|s| s.lanes.is_empty())?, "lane closed");
    let comments = r.host.with_state(|s| s.comments.clone())?;
    let posted = comments
        .iter()
        .find(|(_, c)| c.starts_with("## Spike findings"))
        .ok_or_else(|| anyhow!("no findings: {comments:?}"))?;
    for part in [
        "Question: can gadgets stream?",
        "No answer reached in the time box.",
        "tried a buffer, half done",
        HEAD,
    ] {
        assert!(posted.1.contains(part), "note lacks {part:?}:\n{}", posted.1);
    }
    assert_eq!(roles_spawned(&r.lanes)?, ["spike"], "never respawned");
    Ok(())
}

#[test]
fn a_vanished_spike_lane_still_gets_a_note_and_an_ask() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let issue = r.host.create_issue("Try gadget streaming", "Q?", &[])?;
    r.svc.queue_add_spike("demo", issue.number, None, "test")?;
    r.svc.drive_now(Some("demo"), "test")?;
    r.lanes.with_state(|s| s.lanes.clear())?;
    let mut all = Vec::new();
    for _ in 0..2 {
        all.extend(r.svc.drive_now(Some("demo"), "test")?);
    }
    let actions: Vec<&String> = all.iter().flat_map(|r| r.actions.iter()).collect();
    assert!(
        actions
            .iter()
            .any(|a| a.contains("spike findings posted (written by drover)")),
        "{actions:?}"
    );
    assert!(actions.iter().any(|a| a.contains("escalated ask")), "{actions:?}");
    assert_eq!(entry(&r.svc, issue.number)?.stage, IssueStage::WaitingAsk);
    Ok(())
}

#[test]
fn a_normally_queued_issue_cannot_become_a_spike_and_spikes_respect_the_cap() -> Result<()> {
    let r = rig(RepoConfig {
        max_in_flight: 1,
        ..RepoConfig::default()
    })?;
    let a = r.host.create_issue("Normal work", "AC", &[])?;
    let b = r.host.create_issue("Try a thing", "Q?", &[])?;
    r.svc.queue_add("demo", a.number, "test")?;
    let err = r.svc.queue_add_spike("demo", a.number, None, "test").err();
    assert!(err.is_some_and(|e| e.to_string().contains("already queued as a normal issue")));
    r.svc.queue_add_spike("demo", b.number, None, "test")?;
    assert!(r
        .svc
        .queue_add_spike("demo", b.number, Some(60), "test")?
        .workflow
        .spike
        .is_some_and(|s| s.timebox_secs == 7200));
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spawned impl lane"), "{reports:?}");
    assert!(!acted(&reports, "spawned spike lane"), "{reports:?}");
    assert_eq!(
        entry(&r.svc, b.number)?.waiting.as_deref(),
        Some("in-flight cap reached")
    );
    Ok(())
}

fn spike_facts(entry: QueueEntry, pr_branch: &str) -> IssueFacts {
    let sha = "7".repeat(40);
    let mut pr = green_pr(&sha);
    pr.head_branch = pr_branch.into();
    IssueFacts {
        entry,
        pr: Some(pr),
        checks: CheckState::Pass,
        lane_live: false,
        open_ask: false,
        integration: "staging".into(),
        max_rounds: 3,
        pre_impl: None,
        verify: false,
        behind: false,
        overlap: None,
        review_first: false,
        now: 0,
    }
}

#[test]
fn flow_never_merges_a_spike_or_a_spike_branch() {
    let sha = "7".repeat(40);
    let reviewed = |mut e: QueueEntry| {
        e.pr_number = Some(70);
        e.head_sha = Some(sha.clone());
        e.last_verdict = Some("PASS".into());
        e
    };
    let states = [
        SpikeState::default(),
        SpikeState {
            started_at: Some(1),
            ..SpikeState::default()
        },
        SpikeState {
            started_at: Some(1),
            findings: Some("## Spike findings".into()),
            ..SpikeState::default()
        },
        SpikeState {
            findings: Some("x".into()),
            decision: Some(SpikeDecision::Promote),
            ..SpikeState::default()
        },
    ];
    for spike in states {
        let mut e = reviewed(sample_entry(7, IssueStage::Review));
        e.workflow.spike = Some(spike.clone());
        let action = decide(&spike_facts(e, "drover/issue-7"), true, &HashSet::new());
        assert!(
            !matches!(
                action,
                FlowAction::Merge { .. } | FlowAction::SpawnReview { .. } | FlowAction::RunChecks { .. }
            ),
            "{spike:?} -> {action:?}"
        );
    }
    let e = reviewed(sample_entry(7, IssueStage::Review));
    let action = decide(&spike_facts(e, "wip/spike-7-x"), true, &HashSet::new());
    assert!(
        matches!(&action, FlowAction::Wait { reason } if reason.contains("never merged")),
        "{action:?}"
    );
    assert!(!action_needs_slot(&FlowAction::SpawnSpike));
}

#[test]
fn a_silent_spike_lane_is_never_nudged_or_respawned() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let issue = r.host.create_issue("Try gadget streaming", "Q?", &[])?;
    r.svc.queue_add_spike("demo", issue.number, None, "test")?;
    r.svc.drive_now(Some("demo"), "test")?;
    for _ in 0..3 {
        r.svc
            .with_store_ro(|s| s.lane_watch_backdate("drv-demo-1-spike", 1300))??;
        let reports = r.svc.drive_now(Some("demo"), "test")?;
        assert!(!acted(&reports, "silent"), "{reports:?}");
    }
    assert!(r.lanes.with_state(|s| s.sent.is_empty())?);
    assert_eq!(roles_spawned(&r.lanes)?, ["spike"]);
    assert_eq!(entry(&r.svc, issue.number)?.stage, IssueStage::Spike);
    Ok(())
}

#[test]
fn bug_333_a_claimed_spike_restarts_after_a_kill_and_keeps_a_finished_note() -> Result<()> {
    for finished in [false, true] {
        let r = rig(RepoConfig::default())?;
        let issue = r.host.create_issue("Try gadget streaming", "Q", &[])?.number;
        r.svc.queue_add_spike("demo", issue, None, "test")?;
        r.svc.drive_now(Some("demo"), "test")?;
        r.svc.queue_claim("demo", issue, "t3-code", None, true, "test")?;
        let out = if finished { note(&[], false) } else { "killed".into() };
        finish(&r.lanes, "drv-demo-1-spike", &out)?;
        r.svc.drive_now(Some("demo"), "test")?;
        let held = r
            .svc
            .with_store(|s| s.queue_get("demo", issue))?
            .ok_or_else(|| anyhow!("missing"))?;
        let spike = held.workflow.spike.ok_or_else(|| anyhow!("not a spike"))?;
        assert_eq!((held.stage, held.lane), (IssueStage::Queued, None));
        assert_eq!(
            (spike.findings.is_some(), spike.started_at.is_some()),
            (finished, finished)
        );
        r.svc.queue_unclaim("demo", issue, None, false, "test")?;
        let reports = r.svc.drive_now(Some("demo"), "test")?;
        let next = if finished {
            "escalated ask"
        } else {
            "spawned spike lane"
        };
        assert!(acted(&reports, next), "{reports:?}");
    }
    Ok(())
}

fn findings_after(r: &Rig, speak: impl FnOnce(&Rig) -> Result<()>) -> Result<(u64, String)> {
    let issue = r.host.create_issue("Try gadget streaming", "Q?", &[])?.number;
    r.svc.queue_add_spike("demo", issue, None, "test")?;
    r.svc.drive_now(Some("demo"), "test")?;
    speak(r)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "(written by lane)"), "{reports:?}");
    let findings = entry(&r.svc, issue)?.workflow.spike.and_then(|s| s.findings);
    Ok((issue, findings.ok_or_else(|| anyhow!("no findings"))?))
}

#[test]
fn bug_365_a_note_longer_than_the_read_window_is_found_and_parsed_in_full() -> Result<()> {
    let answer: Vec<String> = (0..12_000).map(|n| format!("finding {n}")).collect();
    let long = note(&["One", "Two"], true).replace("Yes, with a buffer.", &answer.join("\n"));
    let long = long.trim_start_matches("chatter before the note\n");
    let r = rig(RepoConfig::default())?;
    let (issue, findings) = findings_after(&r, |r| {
        r.lanes.with_state(|s| {
            let said = vec!["Pushing now.".to_string(), long.to_string(), "Pushed.".to_string()];
            s.messages.insert("drv-demo-1-spike".into(), said)
        })?;
        finish(&r.lanes, "drv-demo-1-spike", &format!("Pushing now.{long}Pushed."))
    })?;
    assert!(findings.starts_with(long.trim()), "{}", findings.len());
    assert!(!findings.contains("Pushed."));
    answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promoted, filed 3 issue(s)"), "{reports:?}");
    Ok(())
}

#[test]
fn bug_365_a_cut_off_note_is_kept_and_never_becomes_no_answer() -> Result<()> {
    let whole = note(&["One"], false);
    let (_, left) = whole.split_once("with a").ok_or_else(|| anyhow!("no answer"))?;
    let r = rig(RepoConfig::default())?;
    let (issue, findings) = findings_after(&r, |r| finish(&r.lanes, "drv-demo-1-spike", left))?;
    assert!(findings.contains("the findings were cut off"), "{findings}");
    assert!(findings.contains(left.trim()), "{findings}");
    assert!(
        !findings.contains("No answer reached") && !findings.contains("Drop it"),
        "{findings}"
    );
    let asks = r.svc.list_asks(Some("demo"), true)?;
    assert!(
        asks.iter().any(|a| a.question.contains("its findings were cut off")),
        "{asks:?}"
    );
    answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promoted, filed 1 issue(s)"), "{reports:?}");
    Ok(())
}

#[test]
fn bug_365_promote_files_grouped_and_cut_off_proposals() -> Result<()> {
    let list = "- One :: spec for One\n- Two :: spec for Two";
    let grouped = note(&["One", "Two"], false).replace(list, &format!("**Backend**\n{list}\n\n**UI**\n- Three :: s"));
    let cut = format!("{list}\n**ADR needed: no**");
    for (said, want) in [(grouped, vec!["One", "Two", "Three"]), (cut, vec!["One", "Two"])] {
        let r = rig(RepoConfig::default())?;
        let issue = run_spike_to_ask(&r, &said)?;
        answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
        r.svc.drive_now(Some("demo"), "test")?;
        let filed: Vec<String> = issue_titles(&r.host)?.into_iter().skip(1).collect();
        assert_eq!(filed, want, "{said}");
    }
    Ok(())
}

fn issue_titles(host: &FakeHost) -> Result<Vec<String>> {
    host.with_state(|s| s.issues.values().map(|i| i.title.clone()).collect())
}

fn rig_with_other(name: &str) -> Result<(Rig, FakeHost)> {
    let (home, other) = (FakeHost::new(), FakeHost::new());
    let lanes = Arc::new(FakeLaneRunner::new());
    let repo = |slug: &str, integration: &str| RepoConfig {
        slug: slug.into(),
        integration: integration.into(),
        ..RepoConfig::default()
    };
    let cfg = Config {
        repo: BTreeMap::from([
            ("demo".to_string(), repo("example/demo", "staging")),
            (
                name.to_string(),
                RepoConfig {
                    private_names: vec!["Initech".into()],
                    ..repo("example/widgets", "develop")
                },
            ),
        ]),
        ..Config::default()
    };
    let hosts = (home.clone(), other.clone());
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(SpikeWorktree::default()),
        Arc::new(move |cfg| {
            let host = if cfg.slug == "example/widgets" {
                &hosts.1
            } else {
                &hosts.0
            };
            Ok(Box::new(host.clone()))
        }),
    );
    let rig = Rig {
        svc,
        host: home,
        lanes,
        wt: Arc::new(SpikeWorktree::default()),
    };
    Ok((rig, other))
}

#[test]
fn bug_365_a_proposed_issue_is_filed_in_the_attached_repo_it_names() -> Result<()> {
    let (r, other) = rig_with_other("widgets")?;
    let titles = [
        "widgets: api: add health for Initech",
        "demo: show health",
        "docs: explain health",
        "example/widgets: push health",
    ];
    let issue = run_spike_to_ask(&r, &note(&titles, false))?;
    other.with_state(|s| s.fail_create_issue.insert("push health".into()))?;
    answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promote paused"), "{reports:?}");
    other.with_state(|s| s.fail_create_issue.clear())?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promoted, filed 4 issue(s)"), "{reports:?}");

    assert_eq!(
        issue_titles(&r.host)?,
        ["Try gadget streaming", "show health", "docs: explain health"]
    );
    assert_eq!(issue_titles(&other)?, ["api: add health for ***", "push health"]);
    let body = other.with_state(|s| s.issues.values().next().map(|i| i.body.clone()))?;
    let body = body.ok_or_else(|| anyhow!("no issue"))?;
    assert!(body.contains("Seeded by spike demo#1."), "{body}");
    assert!(
        body.contains("in demo is for reference only: start fresh from `develop`"),
        "{body}"
    );
    assert!(!body.contains("Initech"), "{body}");

    let comments = r.host.with_state(|s| s.comments.clone())?;
    let (_, summary) = comments
        .iter()
        .find(|(_, c)| c.starts_with("**Spike promoted.**"))
        .ok_or_else(|| anyhow!("no promote comment"))?;
    assert!(summary.contains("widgets#1, #2, #3, widgets#2."), "{summary}");
    assert!(
        summary.contains("not a repo attached to drover:\n- #3 (`docs`)\n"),
        "{summary}"
    );
    Ok(())
}

#[test]
fn bug_365_the_adr_is_filed_in_the_spikes_repo_even_when_a_repo_is_named_adr() -> Result<()> {
    let (r, other) = rig_with_other("adr")?;
    let issue = run_spike_to_ask(&r, &note(&["One"], true))?;
    answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promoted, filed 2 issue(s)"), "{reports:?}");
    assert_eq!(
        issue_titles(&r.host)?,
        ["Try gadget streaming", "ADR: Try gadget streaming", "One"]
    );
    assert_eq!(issue_titles(&other)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn bug_365_a_note_split_by_a_tool_call_is_posted_and_promoted_whole() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let (issue, findings) = findings_after(&r, |r| {
        let whole = note(&["One"], true);
        let (start, end) = whole
            .split_once("### Recommendation")
            .ok_or_else(|| anyhow!("no recommendation"))?;
        let said = vec![start.to_string(), format!("### Recommendation{end}"), "Pushed.".into()];
        r.lanes
            .with_state(|s| s.messages.insert("drv-demo-1-spike".into(), said))?;
        finish(&r.lanes, "drv-demo-1-spike", &whole)
    })?;
    assert!(findings.contains("### Recommendation\nBuild it."), "{findings}");
    answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promoted, filed 2 issue(s)"), "{reports:?}");
    Ok(())
}

#[test]
fn bug_365_a_note_that_quotes_its_own_heading_is_posted_and_promoted_whole() -> Result<()> {
    let whole = note(&["One", "Two", "Three"], true);
    let whole = whole.trim_start_matches("chatter before the note\n");
    let answer = "Yes, with a buffer.";
    let quoted = [
        "The lane must end with ## Spike findings",
        "> ## Spike findings",
        "  ## Spike findings",
    ]
    .map(|quote| whole.replace(answer, &format!("{answer}\n{quote}")));
    let in_a_proposal = whole.replace("spec for Two", "must end with ## Spike findings");
    for said in quoted.into_iter().chain([in_a_proposal]) {
        let r = rig(RepoConfig::default())?;
        let (issue, findings) = findings_after(&r, |r| {
            r.lanes
                .with_state(|s| s.messages.insert("drv-demo-1-spike".into(), vec![said.clone()]))?;
            finish(&r.lanes, "drv-demo-1-spike", &said)
        })?;
        assert!(findings.starts_with(said.trim()), "{findings}");
        let comments = r.host.with_state(|s| s.comments.clone())?;
        assert!(comments.iter().any(|(_, c)| c.contains(said.trim())), "{comments:?}");
        let ask = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
        assert!(ask.question.contains(answer), "{}", ask.question);
        answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
        r.svc.drive_now(Some("demo"), "test")?;
        let filed: Vec<String> = issue_titles(&r.host)?.into_iter().skip(1).collect();
        assert_eq!(filed, ["ADR: Try gadget streaming", "One", "Two", "Three"], "{said}");
    }
    Ok(())
}

#[test]
fn bug_365_a_reversed_conclusion_is_what_the_owner_sees_and_promotes() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    let (issue, findings) = findings_after(&r, |r| {
        let first = note(&["One", "Two"], true);
        let reversed = "## Spike findings\n### Answer\nNo, the buffer overflows.\n### Recommendation\nStop here.\n\
ADR needed: no\nNothing is left to propose.";
        let said = vec![first.clone(), reversed.to_string()];
        r.lanes
            .with_state(|s| s.messages.insert("drv-demo-1-spike".into(), said))?;
        finish(&r.lanes, "drv-demo-1-spike", &first)
    })?;
    assert!(!findings.contains("Build it."), "{findings}");
    let asks = asks(&r.svc, true)?;
    assert!(
        asks.iter()
            .any(|a| a.question.contains("No, the buffer overflows.") && a.question.contains("Stop here.")),
        "{asks:?}"
    );
    answer_spike_ask(&r.svc, issue, SPIKE_PROMOTE_OPTION)?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spike promoted, filed 0 issue(s)"), "{reports:?}");
    Ok(())
}

#[test]
fn bug_365_a_note_over_the_hosts_comment_limit_is_posted_in_parts() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    r.host.with_state(|s| s.comment_max_bytes = Some(400))?;
    let answer: Vec<String> = (0..100).map(|n| format!("finding {n}.")).collect();
    let long = note(&["One"], false).replace("Yes, with a buffer.", &answer.join("\n"));
    let issue = run_spike_to_ask(&r, &long)?;
    let comments = r.host.with_state(|s| s.comments.clone())?;
    let posted: Vec<&str> = comments
        .iter()
        .filter(|(n, _)| *n == issue)
        .map(|(_, c)| c.as_str())
        .collect();
    assert!(posted.len() > 2, "{posted:?}");
    assert!(posted.first().is_some_and(|c| c.starts_with("## Spike findings\n")));
    let text = posted.join("\n");
    assert!(
        answer.iter().all(|line| text.contains(line)) && text.contains(HEAD),
        "{text}"
    );
    let ask = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    assert!(ask.question.contains("The full findings note is on the issue"));
    Ok(())
}

#[test]
fn bug_365_an_ask_says_when_the_note_could_not_be_posted() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    r.host.with_state(|s| s.fail_comment_issue.insert(1))?;
    let issue = r.host.create_issue("Try gadget streaming", "Q?", &[])?.number;
    r.svc.queue_add_spike("demo", issue, None, "test")?;
    r.svc.drive_now(Some("demo"), "test")?;
    finish(&r.lanes, "drv-demo-1-spike", &note(&["One"], false))?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "posting them on the issue failed"), "{reports:?}");
    let findings = entry(&r.svc, issue)?.workflow.spike.and_then(|s| s.findings);
    assert!(findings.is_some_and(|f| f.contains("Yes, with a buffer.")));
    let ask = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    assert!(
        ask.question.contains("could not post the full findings note")
            && !ask.question.contains("note is on the issue"),
        "{}",
        ask.question
    );
    Ok(())
}

#[test]
fn bug_365_the_prompts_own_template_is_never_taken_for_a_note() -> Result<()> {
    for (said, by) in [
        ("still looking".to_string(), "written by drover"),
        (note(&["One"], false), "written by lane"),
    ] {
        let r = rig(RepoConfig::default())?;
        let issue = r.host.create_issue("Try gadget streaming", "Q?", &[])?.number;
        r.svc.queue_add_spike("demo", issue, None, "test")?;
        r.svc.drive_now(Some("demo"), "test")?;
        let prompt = r.lanes.with_state(|s| s.spawned.first().map(|l| l.prompt.clone()))?;
        let prompt = prompt.ok_or_else(|| anyhow!("no lane"))?;
        assert!(prompt.contains("- other-repo: <issue title>"), "{prompt}");
        let text = format!("> {prompt}\n[tool] ls (completed)\n{said}");
        finish(&r.lanes, "drv-demo-1-spike", &text)?;
        let reports = r.svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, by), "{reports:?}");
        let findings = entry(&r.svc, issue)?.workflow.spike.and_then(|s| s.findings);
        let findings = findings.ok_or_else(|| anyhow!("no findings"))?;
        assert!(!findings.contains("<the short answer first"), "{findings}");
    }
    Ok(())
}

fn mockup_rig() -> Result<(Rig, PathBuf)> {
    let root = ScratchDir::new("spike-mockups")?;
    let worktree = root.join("issue-1");
    let mockups = worktree.join("docs/design/spike-1");
    std::fs::create_dir_all(&mockups)?;
    std::fs::write(worktree.join("docs/design/old.png"), b"an earlier design")?;
    std::fs::write(mockups.join("five problems, dark.png"), b"\x89PNG dark")?;
    std::fs::write(mockups.join("OK, light.png"), b"\x89PNG light")?;
    std::fs::write(mockups.join("page.html"), b"<script>")?;
    let wt = SpikeWorktree {
        root: Some(root),
        ..SpikeWorktree::default()
    };
    Ok((rig_with(RepoConfig::default(), wt)?, worktree))
}

fn asks(svc: &DroverService, open_only: bool) -> Result<Vec<crate::model::AskRecord>> {
    svc.list_asks(Some("demo"), open_only)
}

const MOCKUPS: [&str; 2] = ["OK, light.png", "five problems, dark.png"];

#[test]
fn bug_366_a_spike_ask_lists_and_serves_its_mockups_after_the_worktree_is_gone() -> Result<()> {
    for answer in [SPIKE_PROMOTE_OPTION, SPIKE_DROP_OPTION] {
        let (r, worktree) = mockup_rig()?;
        let issue = run_spike_to_ask(&r, &note(&["One"], false))?;
        std::fs::remove_dir_all(&worktree)?;

        let ask = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
        assert_eq!(ask.images, MOCKUPS);
        let served = |name: &str| r.svc.ask_image(&ask.id, name);
        assert_eq!(
            served("five problems, dark.png")?.as_deref(),
            Some(&b"\x89PNG dark"[..])
        );
        assert_eq!(served("OK, light.png")?.as_deref(), Some(&b"\x89PNG light"[..]));
        for other in ["old.png", "page.html", "../old.png"] {
            assert_eq!(served(other)?, None, "{other}");
        }

        answer_spike_ask(&r.svc, issue, answer)?;
        r.svc.drive_now(Some("demo"), "test")?;
        assert_eq!(entry(&r.svc, issue)?.stage, IssueStage::Closed);
        assert_eq!(served("OK, light.png")?, None, "gone once the ask is settled");
        assert_eq!(asks(&r.svc, false)?.pop().map(|a| a.images), Some(Vec::new()));
    }
    Ok(())
}

#[test]
fn a_spike_ask_shows_the_answer_the_recommendation_and_a_link_to_the_note() -> Result<()> {
    let (r, _) = mockup_rig()?;
    let issue = run_spike_to_ask(&r, &note(&["One"], false))?;
    let url = entry(&r.svc, issue)?.issue_url.ok_or_else(|| anyhow!("no url"))?;
    let ask = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    assert_eq!(
        ask.question,
        format!(
            "demo#1 spike finished (2 images attached).\n\n**Answer:** Yes, with a buffer.\n\n\
**Recommendation:** Build it.\n\nThe full findings note is on the issue: {url}\n\n\
Promote it (file the proposed issues fresh) or drop it (delete `wip/spike-1-try-gadget-streaming`)?"
        )
    );
    Ok(())
}

#[test]
fn a_spike_without_mockups_opens_its_ask_with_none() -> Result<()> {
    let r = rig(RepoConfig::default())?;
    run_spike_to_ask(&r, &note(&["One"], false))?;
    let ask = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    assert_eq!(ask.images, Vec::<String>::new());
    assert!(ask.question.starts_with("demo#1 spike finished.\n"), "{}", ask.question);
    assert_eq!(r.svc.ask_image(&ask.id, "OK, light.png")?, None);
    Ok(())
}

#[test]
fn an_undecided_answer_asks_again_with_the_same_mockups() -> Result<()> {
    let (r, _) = mockup_rig()?;
    let issue = run_spike_to_ask(&r, &note(&["One"], false))?;
    answer_spike_ask(&r.svc, issue, "let me think")?;
    let reports = r.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "escalated ask"), "{reports:?}");
    let again = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    assert_eq!(again.images, MOCKUPS);
    assert!(r.svc.ask_image(&again.id, "OK, light.png")?.is_some());
    Ok(())
}

#[test]
fn a_dequeued_spike_keeps_its_mockups_until_its_ask_is_answered() -> Result<()> {
    let (r, _) = mockup_rig()?;
    let issue = run_spike_to_ask(&r, &note(&["One"], false))?;
    let ask = asks(&r.svc, true)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    assert!(r.svc.queue_remove("demo", issue, "test")?);
    assert!(r.svc.ask_image(&ask.id, "OK, light.png")?.is_some());
    let answered = r.svc.answer_ask(&ask.id, SPIKE_DROP_OPTION, "owner")?;
    assert_eq!(answered.images, Vec::<String>::new());
    assert_eq!(r.svc.ask_image(&ask.id, "OK, light.png")?, None);
    Ok(())
}
