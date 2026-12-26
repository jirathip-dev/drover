use super::claims::entry;
use super::{acted, demo_service, demo_service_with, finish};
use crate::config::{BundleConfig, RepoConfig};
use crate::drive::WorktreeManager;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{BundleLink, IssueStage, QueueEntry};
use crate::service::DroverService;
use crate::shed::{FakeLaneRunner, LaneRunner};
use crate::triage::bundling::BundleAsk;
use crate::worktree::{BranchFacts, UpdateOutcome};
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const TRIAGE_LANE: &str = "drv-demo-job-triage";

type During = Box<dyn FnOnce() -> Result<()> + Send>;

#[derive(Default)]
struct Tree {
    lines: Mutex<usize>,
    branch: Option<&'static str>,
    behind: Mutex<Option<String>>,
    during_update: Mutex<Option<During>>,
}

impl Tree {
    fn changing(lines: usize) -> Arc<Self> {
        Arc::new(Self {
            lines: Mutex::new(lines),
            ..Self::default()
        })
    }
}

impl WorktreeManager for Tree {
    fn prepare(&self, _repo: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-test-issue-{issue}")))
    }

    fn run_checks(&self, _cwd: &Path, _cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-test-job-{job}")))
    }

    fn remote_head(&self, _repo: &str, _cfg: &RepoConfig, branch: &str) -> Result<Option<String>> {
        Ok((self.branch == Some(branch)).then(|| "a".repeat(40)))
    }

    fn changed_lines(&self, _repo: &str, _cfg: &RepoConfig, _head: &str) -> Result<Option<usize>> {
        Ok(self.lines.lock().map_or_default(|l| Some(*l)))
    }

    fn branch_facts(&self, _repo: &str, _cfg: &RepoConfig, heads: &[String]) -> Result<HashMap<String, BranchFacts>> {
        let old = self.behind.lock().map_err(|_| anyhow!("poisoned"))?.clone();
        let facts = |h: &String| BranchFacts {
            behind: old.as_ref() == Some(h),
            files: vec!["src/lib.rs".into()],
        };
        Ok(heads.iter().map(|h| (h.clone(), facts(h))).collect())
    }

    fn update(&self, _repo: &str, _cfg: &RepoConfig, _issue: u64, _branch: &str, _head: &str) -> Result<UpdateOutcome> {
        let during = self.during_update.lock().map_err(|_| anyhow!("poisoned"))?.take();
        during.map_or(Ok(()), |run| run())?;
        Ok(UpdateOutcome::Updated {
            head: "e".repeat(40),
            files: Vec::new(),
            rebuilt: Vec::new(),
        })
    }
}

fn auto(on: bool) -> RepoConfig {
    RepoConfig {
        bundle: BundleConfig {
            auto_bundle: on,
            ..BundleConfig::default()
        },
        ..RepoConfig::default()
    }
}

fn queued(svc: &DroverService, host: &FakeHost, titles: &[&str]) -> Result<Vec<u64>> {
    titles
        .iter()
        .map(|t| {
            let n = host.create_issue(t, &format!("{t} body"), &[])?.number;
            svc.queue_add("demo", n, "test")?;
            Ok(n)
        })
        .collect()
}

fn ask<'a>(issues: &'a [u64], keep_open: bool, lane: Option<&'a str>) -> BundleAsk<'a> {
    BundleAsk {
        repo: "demo",
        issues,
        title: "Tidy the list",
        spec: "Do these together.",
        keep_open,
        lane,
    }
}

fn bundled(svc: &DroverService, issues: &[u64], keep_open: bool) -> Result<u64> {
    svc.triage_bundle(&ask(issues, keep_open, None), "test")?;
    let of = svc.queue_list(Some("demo"), false)?;
    of.iter()
        .find(|e| matches!(e.bundle, Some(BundleLink::Of { .. })))
        .map(|e| e.issue)
        .ok_or_else(|| anyhow!("no bundle in the queue"))
}

fn numbers(svc: &DroverService) -> Result<Vec<u64>> {
    Ok(svc.queue_list(Some("demo"), false)?.iter().map(|e| e.issue).collect())
}

fn state(host: &FakeHost, n: u64) -> Result<String> {
    Ok(host.get_issue(n)?.state)
}

fn refusal<T>(result: Result<T>) -> Result<String> {
    match result {
        Ok(_) => Err(anyhow!("it was not refused")),
        Err(e) => Ok(format!("{e:#}")),
    }
}

fn change(svc: &DroverService, n: u64, f: impl FnOnce(&mut QueueEntry)) -> Result<()> {
    let mut e = entry(svc, n)?;
    f(&mut e);
    svc.with_store(|s| s.queue_upsert(&e))
}

fn build(svc: &DroverService, host: &FakeHost, lanes: &FakeLaneRunner, bundle: u64, body: &str) -> Result<u64> {
    svc.drive_now(Some("demo"), "test")?;
    let pr = host.create_pr("Tidy the list", body, &format!("drover/issue-{bundle}"), "staging")?;
    finish(lanes, &format!("drv-demo-{bundle}-impl"), "done")?;
    Ok(pr.number)
}

fn merge(svc: &DroverService, lanes: &FakeLaneRunner, bundle: u64) -> Result<Vec<crate::drive::DriveReport>> {
    let checked = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&checked, "checks passed"), "{checked:?}");
    let reviewing = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reviewing, "spawned review"), "{reviewing:?}");
    finish(lanes, &format!("drv-demo-{bundle}-review"), "Good.\nVERDICT: PASS")?;
    let merged = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&merged, "merged PR"), "{merged:?}");
    Ok(merged)
}

#[test]
fn a_bundle_takes_the_earliest_place_the_marks_and_the_outside_blockers() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let first = host.create_issue("Blocker", "b", &[])?.number;
    svc.queue_add("demo", first, "test")?;
    let a = host.create_issue("One", "one body", &["ui".into()])?.number;
    let b = host.create_issue("Two", "two body", &["bug".into()])?.number;
    let c = host.create_issue("Three", "three body", &["ui".into()])?.number;
    let last = host.create_issue("Waits", "w", &[])?.number;
    for n in [a, b, c, last] {
        svc.queue_add("demo", n, "test")?;
    }
    svc.with_store(|s| {
        s.queue_set_blockers("demo", b, &[a, first], "test")?;
        s.queue_set_blockers("demo", last, &[c], "test")
    })?;
    let place = entry(&svc, a)?.position;

    let report = svc.triage_bundle(&ask(&[c, b, a], false, None), "test")?;

    let bundle = last + 1;
    let e = entry(&svc, bundle)?;
    assert_eq!((e.position, e.blocked_by), (place, vec![first]));
    assert_eq!(entry(&svc, last)?.blocked_by, vec![bundle]);
    assert_eq!(numbers(&svc)?, vec![first, bundle, last]);
    let filed = host.get_issue(bundle)?;
    assert_eq!(filed.labels, vec!["bug".to_string(), "ui".to_string()]);
    for needle in ["Do these together.", "One", "one body", "three body"] {
        assert!(filed.body.contains(needle), "{needle}: {}", filed.body);
    }
    for n in [a, b, c] {
        assert_eq!(state(&host, n)?, "closed");
    }
    let undo = report.undo.unwrap_or_default();
    assert!(undo == format!("drover triage unbundle demo {bundle}"), "{undo}");
    Ok(())
}

#[test]
fn the_originals_close_only_when_the_bundle_merges() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    assert_eq!(numbers(&svc)?, vec![bundle]);

    let body = format!("Fixes #{bundle}\nFixes #1\nFixes #2\n\nRefs #3");
    build(&svc, &host, &lanes, bundle, &body)?;
    for n in &issues {
        assert_eq!(state(&host, *n)?, "open", "#{n} closed before the merge");
    }
    merge(&svc, &lanes, bundle)?;

    assert_eq!(state(&host, 1)?, "closed");
    assert_eq!(state(&host, 2)?, "closed");
    assert_eq!(state(&host, 3)?, "open", "an issue the PR only refers to stays open");
    assert_eq!(entry(&svc, 3)?.stage, IssueStage::Queued);
    let reviews = lanes.with_state(|s| s.spawned.iter().filter(|l| l.role == "review").count())?;
    assert_eq!(reviews, 1);
    Ok(())
}

#[test]
fn an_original_the_host_would_not_close_is_closed_on_the_next_pass() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &issues, true)?;
    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    host.with_state(|s| s.fail_close_issue.insert(2))?;
    merge(&svc, &lanes, bundle)?;
    assert_eq!((state(&host, 1)?, state(&host, 2)?), ("closed".into(), "open".into()));

    host.with_state(|s| s.fail_close_issue.clear())?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(state(&host, 2)?, "closed");
    let comments = host.with_state(|s| {
        s.comments
            .iter()
            .filter(|(n, t)| *n == 2 && t.contains("Fixed with"))
            .count()
    })?;
    assert_eq!(comments, 1);
    Ok(())
}

#[test]
fn a_refused_bundle_changes_nothing() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let ok = queued(
        &svc,
        &host,
        &[
            "Fine", "Kept", "Closed", "Has a PR", "Live", "Claimed", "Asks", "Design",
        ],
    )?;
    host.with_state(|s| {
        for (n, label) in [(2, "keep"), (8, "architect")] {
            if let Some(i) = s.issues.get_mut(&n) {
                i.labels.push(label.into());
            }
        }
    })?;
    host.close_issue(3)?;
    let pr = host.create_pr("work", "Fixes #4", "someone/work", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.issue = Some(4);
        }
    })?;
    change(&svc, 5, |e| e.lane = Some("drv-demo-5-impl".into()))?;
    svc.queue_claim("demo", 6, "helper", None, false, "cli")?;
    svc.with_store(|s| {
        s.create_ask("demo", Some(7), "question", "Which?", &[], "test")
            .map(drop)
    })?;
    let secure = host.create_issue("Security: check the token", "b", &[])?.number;
    let titles = ["n1", "n2", "n3", "n4", "n5", "n6", "n7"];
    let many = queued(&svc, &host, &titles)?;
    let before = (numbers(&svc)?, host.with_state(|s| s.issues.len())?);

    let one = |n: u64| vec![1, n];
    for (issues, why) in [
        (one(2), "keep"),
        (one(3), "takes open issues"),
        (one(4), "PR"),
        (one(5), "drv-demo-5-impl"),
        (one(6), "claimed by helper"),
        (one(7), "ask"),
        (one(8), "needs architect work first"),
        (one(secure), "`security` in `bundle_never`"),
        (one(1), "got 1"),
        (many, "got 7"),
    ] {
        let said = refusal(svc.triage_bundle(&ask(&issues, true, None), "test"))?;
        assert!(said.contains(why), "{issues:?} wanted `{why}`: {said}");
    }
    assert_eq!((numbers(&svc)?, host.with_state(|s| s.issues.len())?), before);
    assert_eq!(state(&host, ok.first().copied().unwrap_or(1))?, "open");
    assert_eq!(lanes.list_lanes(None)?, []);
    Ok(())
}

#[test]
fn two_runs_never_put_one_issue_in_two_bundles() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let found: Vec<_> = issues.iter().map(|n| host.get_issue(*n)).collect::<Result<_>>()?;
    let form = |bundle: u64, members: &[crate::model::HostIssue]| {
        let filed = crate::model::HostIssue {
            number: bundle,
            ..found.first().cloned().ok_or_else(|| anyhow!("no issue"))?
        };
        svc.with_store(|s| {
            s.bundle_form(&crate::db::NewBundle {
                repo: "demo",
                filed: &filed,
                issues: members,
                keep_open: true,
                undo: "",
                actor: "test",
            })
        })
    };
    form(50, found.get(..2).unwrap_or_default())?;
    let said = refusal(form(51, found.get(1..).unwrap_or_default()))?;
    assert!(said.contains("is in bundle #50"), "{said}");
    assert_eq!(numbers(&svc)?, vec![50, 3], "the second run rolled back whole");

    let said = refusal(svc.triage_bundle(&ask(&[2, 3], true, None), "test"))?;
    assert!(said.contains("is in bundle #50"), "{said}");
    let said = refusal(svc.queue_add("demo", 1, "test"))?;
    assert!(said.contains("is in bundle #50"), "{said}");
    Ok(())
}

#[test]
fn the_triage_job_bundles_only_with_auto_bundle_on() -> Result<()> {
    let (svc, host, _) = demo_service(auto(false))?;
    let issues = queued(&svc, &host, &["One", "Two"])?;
    let said = refusal(svc.triage_bundle(&ask(&issues, false, Some(TRIAGE_LANE)), "test"))?;
    assert!(said.contains("`auto_bundle` off"), "{said}");
    assert_eq!(numbers(&svc)?, issues);

    let (svc, host, _) = demo_service(auto(true))?;
    let issues = queued(&svc, &host, &["1", "2", "3", "4", "5", "6"])?;
    let said = refusal(svc.triage_bundle(&ask(&issues, false, Some("drv-demo-9-impl")), "test"))?;
    assert!(said.contains("may not bundle"), "{said}");
    let said = refusal(svc.triage_bundle(&ask(&issues, false, Some(TRIAGE_LANE)), "test"))?;
    assert!(said.contains("2 to 5"), "{said}");
    svc.triage_bundle(&ask(&[1, 2], false, Some(TRIAGE_LANE)), "test")?;
    assert_eq!(state(&host, 1)?, "open", "automatic mode keeps the originals open");
    Ok(())
}

#[test]
fn the_triage_job_leaves_unqueued_branched_and_once_bundled_issues_alone() -> Result<()> {
    let tree = Arc::new(Tree {
        branch: Some("drover/issue-3"),
        ..Tree::default()
    });
    let (svc, host, _) = demo_service_with(auto(true), tree)?;
    queued(&svc, &host, &["One", "Two", "Branched", "Four"])?;
    let loose = host.create_issue("Not queued", "b", &[])?.number;
    let by_job = |issues: &[u64]| svc.triage_bundle(&ask(issues, true, Some(TRIAGE_LANE)), "test");

    assert!(refusal(by_job(&[1, loose]))?.contains("not queued"));
    assert!(refusal(by_job(&[1, 3]))?.contains("drover/issue-3"));
    let bundle = bundled(&svc, &[1, 2], true)?;
    svc.triage_unbundle("demo", bundle, &[], None, None, "test")?;
    assert!(refusal(by_job(&[1, 4]))?.contains("in a bundle before"));
    Ok(())
}

#[test]
fn no_bundle_is_filed_while_enough_finished_prs_wait() -> Result<()> {
    let mut cfg = RepoConfig::default();
    cfg.bundle.bundle_max_waiting = 1;
    let (svc, host, _) = demo_service(cfg)?;
    queued(&svc, &host, &["One", "Two", "Built"])?;
    change(&svc, 3, |e| {
        e.stage = IssueStage::Review;
        e.pr_number = Some(90);
    })?;
    let said = refusal(svc.triage_bundle(&ask(&[1, 2], true, None), "test"))?;
    assert!(said.contains("bundle_max_waiting"), "{said}");
    change(&svc, 3, |e| e.stage = IssueStage::Merged)?;
    svc.triage_bundle(&ask(&[1, 2], true, None), "test")?;
    Ok(())
}

#[test]
fn undoing_a_bundle_puts_every_issue_back_as_it_was() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three", "Waits"])?;
    svc.with_store(|s| {
        s.queue_set_blockers("demo", 2, &[1], "test")?;
        s.queue_set_blockers("demo", 4, &[2], "test")
    })?;
    let shape = || -> Result<Vec<_>> {
        let all = svc.queue_list(Some("demo"), false)?;
        Ok(all.into_iter().map(|e| (e.issue, e.position, e.blocked_by)).collect())
    };
    let before = shape()?;
    let bundle = bundled(&svc, &[1, 2, 3], true)?;
    assert!(refusal(svc.queue_remove("demo", bundle, "test"))?.contains("unbundle"));

    svc.triage_unbundle("demo", bundle, &[], None, None, "test")?;

    assert_eq!(shape()?, before);
    assert_eq!(state(&host, bundle)?, "closed");
    for n in issues {
        assert_eq!(state(&host, n)?, "open");
    }
    Ok(())
}

#[test]
fn a_bundle_lane_sends_one_large_issue_back_to_the_queue_alone() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Large"])?;
    let bundle = bundled(&svc, &issues, true)?;
    svc.drive_now(Some("demo"), "test")?;
    let lane = format!("drv-demo-{bundle}-impl");
    let leave =
        |issues: &[u64], lane: &str| svc.triage_unbundle("demo", bundle, issues, Some("too large"), Some(lane), lane);

    assert!(refusal(leave(&[3], "drv-demo-9-impl"))?.contains("does not build"));
    assert!(refusal(leave(&[], &lane))?.contains("can't empty"));
    leave(&[3], &lane)?;

    assert_eq!(entry(&svc, 3)?.stage, IssueStage::Queued);
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 2);
    let body = host.get_issue(bundle)?.body;
    assert!(body.starts_with("## Taken out\n- #3: too large\n"), "{body}");
    Ok(())
}

#[test]
fn a_bundle_over_its_size_limit_goes_to_a_fix_round_before_its_check() -> Result<()> {
    let tree = Tree::changing(900);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), tree.clone())?;
    let issues = queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &issues, true)?;
    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;

    let sent_back = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&sent_back, "checks passed"), "{sent_back:?}");
    let fix = lanes.with_state(|s| s.spawned.last().map(|l| (l.role.clone(), l.prompt.clone())))?;
    let (role, prompt) = fix.ok_or_else(|| anyhow!("no lane"))?;
    assert_eq!(role, "fix");
    assert!(
        prompt.contains("900 lines") && prompt.contains("triage unbundle"),
        "{prompt}"
    );

    *tree.lines.lock().map_err(|_| anyhow!("poisoned"))? = 700;
    finish(&lanes, &format!("drv-demo-{bundle}-fix"), "done")?;
    let checked = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&checked, "checks passed"), "{checked:?}");
    Ok(())
}

#[test]
fn lanes_are_told_every_issue_of_the_bundle() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["Alpha", "Beta"])?;
    let bundle = bundled(&svc, &issues, true)?;
    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    merge(&svc, &lanes, bundle)?;
    let prompts = lanes.with_state(|s| s.spawned.iter().map(|l| l.prompt.clone()).collect::<Vec<_>>())?;
    assert_eq!(prompts.len(), 2);
    for (prompt, heading) in prompts.iter().zip(["This issue is a bundle", "This PR is a bundle"]) {
        for needle in [heading, "#1 Alpha", "#2 Beta"] {
            assert!(prompt.contains(needle), "{needle}: {prompt}");
        }
    }
    Ok(())
}

#[test]
fn queue_status_waiting_and_issues_link_a_bundle_and_its_issues() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two"])?;
    svc.status()?;
    let bundle = bundled(&svc, &issues, true)?;
    let of = |link: Option<&BundleLink>| link.map_or_default(ToString::to_string);

    let status = svc.status()?;
    let shown = status.queue_items.iter().find(|e| e.issue == bundle);
    assert_eq!(of(shown.and_then(|e| e.bundle.as_ref())), "bundle of #1 #2");
    let waiting = svc.waiting(Some("demo"))?;
    assert!(waiting.iter().all(|w| of(w.bundle.as_ref()) == "bundle of #1 #2"));
    for hi in svc.list_all_issues(Some("demo"), true)? {
        let want = if hi.number == bundle {
            "bundle of #1 #2".to_string()
        } else {
            format!("in bundle #{bundle}")
        };
        assert_eq!(of(hi.bundle.as_ref()), want);
    }
    Ok(())
}

#[test]
fn a_bundle_issue_closed_without_a_merge_gives_its_issues_back() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &issues, true)?;
    host.close_issue(bundle)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(svc.with_store(|s| s.bundles_open("demo"))?, []);
    for n in issues {
        assert!(!entry(&svc, n)?.stage.is_terminal());
        assert_eq!(state(&host, n)?, "open");
    }
    Ok(())
}

fn spawned(lanes: &FakeLaneRunner, name: &str) -> Result<bool> {
    lanes.with_state(|s| s.spawned.iter().any(|l| l.name == name))
}

#[test]
fn an_issue_left_open_does_not_wait_on_one_the_bundle_closed() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    svc.with_store(|s| s.queue_set_blockers("demo", 3, &[1], "test"))?;
    let bundle = bundled(&svc, &issues, true)?;
    let body = format!("Fixes #{bundle}\nFixes #1\nFixes #2\n\nRefs #3");
    build(&svc, &host, &lanes, bundle, &body)?;
    merge(&svc, &lanes, bundle)?;
    assert_eq!((state(&host, 1)?, state(&host, 3)?), ("closed".into(), "open".into()));

    let waiting = svc.waiting(Some("demo"))?;
    assert!(!waiting.iter().any(|w| w.why.contains("blocked by")), "{waiting:?}");
    svc.drive_now(Some("demo"), "test")?;
    assert!(spawned(&lanes, "drv-demo-3-impl")?, "{:?}", entry(&svc, 3)?);
    Ok(())
}

#[test]
fn a_blocker_set_on_a_bundled_issue_waits_for_its_bundle() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    let said = refusal(svc.queue_set_blockers("demo", bundle, &[1], "test"))?;
    assert!(said.contains("can't wait on it"), "{said}");
    svc.queue_set_blockers("demo", 3, &[1], "test")?;
    assert_eq!(entry(&svc, 3)?.blocked_by, vec![bundle]);

    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    assert!(!spawned(&lanes, "drv-demo-3-impl")?);
    merge(&svc, &lanes, bundle)?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(spawned(&lanes, "drv-demo-3-impl")?, "{:?}", entry(&svc, 3)?);
    Ok(())
}

#[test]
fn a_blocker_follows_its_issue_out_of_the_bundle() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two", "Three", "Four", "Waits"])?;
    let bundle = bundled(&svc, &[1, 2, 3, 4], true)?;
    svc.queue_set_blockers("demo", 5, &[1, 2], "test")?;
    svc.triage_unbundle("demo", bundle, &[1], None, None, "test")?;
    assert_eq!(entry(&svc, 5)?.blocked_by, vec![1, bundle]);
    svc.queue_set_blockers("demo", 5, &[1], "test")?;
    svc.triage_unbundle("demo", bundle, &[2], None, None, "test")?;
    assert_eq!(entry(&svc, 5)?.blocked_by, vec![1], "#5 no longer waits on #2");
    Ok(())
}

#[test]
fn an_issue_taken_out_after_the_review_never_ships_with_the_bundle() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    let pr = build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.land_set_paused(Some("demo"), true, "wait", "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, &format!("drv-demo-{bundle}-review"), "Good.\nVERDICT: PASS")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(entry(&svc, bundle)?.last_verdict.as_deref(), Some("PASS"));

    let report = svc.triage_unbundle("demo", bundle, &[3], Some("must not ship"), None, "test")?;
    assert!(report.changed.iter().any(|c| c.contains("fix round")), "{report:?}");
    assert_eq!(entry(&svc, bundle)?.last_verdict, None);
    svc.land_set_paused(Some("demo"), false, "", "test")?;
    let driven = svc.drive_now(Some("demo"), "test")?;

    assert!(!acted(&driven, "merged PR"), "{driven:?}");
    assert_eq!(host.get_pr(pr)?.state, "open");
    let fix = lanes.with_state(|s| s.spawned.iter().find(|l| l.role == "fix").map(|l| l.prompt.clone()))?;
    let prompt = fix.ok_or_else(|| anyhow!("no fix lane: {driven:?}"))?;
    for needle in ["#3 left this bundle (must not ship)", "take it out of this branch"] {
        assert!(prompt.contains(needle), "{needle}: {prompt}");
    }

    finish(&lanes, &format!("drv-demo-{bundle}-fix"), "done")?;
    let unpushed = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&unpushed, "spawned review"), "{unpushed:?}");
    finish(&lanes, &format!("drv-demo-{bundle}-review"), "Good.\nVERDICT: PASS")?;
    let merged = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&merged, "merged PR"), "{merged:?}");
    assert_eq!((state(&host, 1)?, state(&host, 3)?), ("closed".into(), "open".into()));
    Ok(())
}

#[test]
fn a_review_running_while_an_issue_leaves_cannot_pass_the_old_change() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.triage_unbundle("demo", bundle, &[3], Some("must not ship"), None, "test")?;
    finish(&lanes, &format!("drv-demo-{bundle}-review"), "Good.\nVERDICT: PASS")?;
    let driven = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&driven, "merged PR"), "{driven:?}");
    assert!(spawned(&lanes, &format!("drv-demo-{bundle}-fix"))?, "{driven:?}");
    Ok(())
}

#[test]
fn nothing_leaves_a_bundle_whose_pr_is_being_merged() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    let pr = build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    let target = crate::model::PendingMerge::reviewed(&host.get_pr(pr)?);
    change(&svc, bundle, |e| e.workflow.pending_merge = Some(target))?;
    let leave = || svc.triage_unbundle("demo", bundle, &[3], None, None, "test");
    assert!(refusal(leave())?.contains("being merged"));

    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr) {
            p.state = "merged".into();
        }
    })?;
    assert!(refusal(leave())?.contains("has merged"));
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 3);
    Ok(())
}

#[test]
fn an_issue_named_after_the_closing_list_stays_open() -> Result<()> {
    for (text, open) in [
        ("Fixes #4, #1 and #2. #3 is not done here.", vec![3]),
        ("**Fixes #4, #1, and #2.** #3 is not done here.", vec![3]),
        ("Fixes: #4 (#1 comes later), closes #2 and #3", vec![1]),
        ("Fixes #4; #1, #2 and #3 stay open", vec![1, 2, 3]),
        ("Fixes #4, #1 and #2.\n#3's change is not done here.", vec![3]),
        ("Fixes #4, #1 and #2.\nRefs [#3](http://h/issues/3), not done.", vec![3]),
        (
            "Fixes #4, #1 and #2.\nRefs [the icons](http://h/issues/3), not done.",
            vec![3],
        ),
        ("Fixes #4, #1 and #2.\nLeft for later:#3", vec![3]),
        ("Fixes #4, #1 and #2.\nLeft for later: demo#3/#2.", vec![3]),
        ("Fixes #4;#1, #2 and #3 stay open", vec![1, 2, 3]),
        (
            "Fixes:#4, demo#1 and [#2](http://h/issues/2), [#3](http://h/issues/3)",
            vec![],
        ),
        ("Fixes #4. The colour is #3a3 and not &#3;", vec![]),
    ] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
        let bundle = bundled(&svc, &issues, true)?;
        assert_eq!(bundle, 4);
        build(&svc, &host, &lanes, bundle, text)?;
        merge(&svc, &lanes, bundle)?;
        for n in issues {
            let want = if open.contains(&n) { "open" } else { "closed" };
            assert_eq!(state(&host, n)?, want, "#{n} after `{text}`");
        }
    }
    Ok(())
}

#[test]
fn issues_closed_on_the_host_are_not_built_when_their_bundle_is_closed() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two", "Waits"])?;
    svc.with_store(|s| s.queue_set_blockers("demo", 3, &[1], "test"))?;
    let bundle = bundled(&svc, &[1, 2], false)?;
    host.close_issue(bundle)?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;

    assert_eq!(svc.with_store(|s| s.bundles_open("demo"))?, []);
    assert_eq!(numbers(&svc)?, vec![3]);
    for n in [1, 2] {
        assert_eq!(state(&host, n)?, "closed");
        assert!(!spawned(&lanes, &format!("drv-demo-{n}-impl"))?);
        let told = host.with_state(|s| s.comments.iter().any(|(at, t)| *at == n && t.contains("queue add")))?;
        assert!(told, "#{n} says how to build it alone");
    }
    assert!(spawned(&lanes, "drv-demo-3-impl")?, "{:?}", entry(&svc, 3)?);
    Ok(())
}

#[test]
fn only_the_open_issues_of_a_closed_bundle_go_back_to_the_queue() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two"])?;
    svc.with_store(|s| s.queue_set_blockers("demo", 2, &[1], "test"))?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    host.close_issue(1)?;
    let said = refusal(svc.triage_unbundle("demo", bundle, &[], None, None, "test"))?;
    assert!(said.contains("reopen it"), "{said}");
    host.close_issue(bundle)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(numbers(&svc)?, vec![2]);
    svc.drive_now(Some("demo"), "test")?;
    assert!(entry(&svc, 2)?.lane.is_some(), "{:?}", entry(&svc, 2)?);
    Ok(())
}

#[test]
fn the_owner_is_asked_when_no_round_is_left_to_take_an_issue_out() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    change(&svc, bundle, |e| e.round = 99)?;
    svc.triage_unbundle("demo", bundle, &[3], Some("must not ship"), None, "test")?;
    svc.triage_unbundle("demo", bundle, &[2], Some("too large"), None, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let asks = svc.list_asks(Some("demo"), true)?;
    assert!(
        asks.iter()
            .any(|a| a.question.contains("#3, #2") && a.question.contains("must not ship; too large")),
        "{asks:?}"
    );
    Ok(())
}

fn fix_prompt(lanes: &FakeLaneRunner) -> Result<Option<String>> {
    lanes.with_state(|s| s.spawned.iter().find(|l| l.role == "fix").map(|l| l.prompt.clone()))
}

#[test]
fn an_issue_taken_out_before_drover_records_the_pr_is_still_removed() -> Result<()> {
    for branch in ["drover/issue-4", "someone/work"] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
        let bundle = bundled(&svc, &issues, true)?;
        svc.drive_now(Some("demo"), "test")?;
        host.create_pr("Tidy the list (#4)", &format!("Fixes #{bundle}"), branch, "staging")?;
        finish(&lanes, &format!("drv-demo-{bundle}-impl"), "done")?;
        assert_eq!(entry(&svc, bundle)?.pr_number, None);

        let report = svc.triage_unbundle("demo", bundle, &[3], Some("must not ship"), None, "test")?;
        assert!(report.changed.iter().any(|c| c.contains("fix round")), "{report:?}");
        let driven = svc.drive_now(Some("demo"), "test")?;
        assert!(!acted(&driven, "checks passed"), "{driven:?}");
        let prompt = fix_prompt(&lanes)?.ok_or_else(|| anyhow!("{branch}: no fix lane: {driven:?}"))?;
        assert!(prompt.contains("#3 left this bundle (must not ship)"), "{prompt}");
    }
    Ok(())
}

#[test]
fn a_bundle_with_an_unrecorded_pr_is_not_undone() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &issues, false)?;
    let undo = || svc.triage_unbundle("demo", bundle, &[], None, None, "test");
    host.with_state(|s| s.fail_list_prs = true)?;
    assert!(refusal(undo())?.contains("can't tell whether"));
    host.with_state(|s| s.fail_list_prs = false)?;
    host.create_pr(
        "Tidy",
        &format!("Fixes #{bundle}"),
        &format!("drover/issue-{bundle}"),
        "staging",
    )?;
    assert!(refusal(undo())?.contains("has PR #"));
    assert_eq!(numbers(&svc)?, vec![bundle]);
    assert_eq!(state(&host, 1)?, "closed");
    Ok(())
}

#[test]
fn an_issue_taken_out_during_a_branch_update_is_removed_from_the_new_head() -> Result<()> {
    let tree = Tree::changing(1);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), tree.clone())?;
    let svc = Arc::new(svc);
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    let pr = build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    let old = host.get_pr(pr)?.head_sha;
    *tree.behind.lock().map_err(|_| anyhow!("poisoned"))? = Some(old);
    let (inner, fake) = (svc.clone(), host.clone());
    let leave: During = Box::new(move || {
        inner.triage_unbundle("demo", bundle, &[3], Some("must not ship"), None, "test")?;
        fake.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr) {
                p.head_sha = "e".repeat(40);
            }
        })
    });
    *tree.during_update.lock().map_err(|_| anyhow!("poisoned"))? = Some(leave);

    let updated = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&updated, "pure-update"), "{updated:?}");
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 2);
    let driven = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&driven, "checks passed"), "{driven:?}");
    let prompt = fix_prompt(&lanes)?.ok_or_else(|| anyhow!("no fix lane: {driven:?}"))?;
    assert!(prompt.contains("#3 left this bundle (must not ship)"), "{prompt}");
    Ok(())
}

#[test]
fn an_unbundle_that_read_an_older_head_is_refused() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    let seen = entry(&svc, bundle)?;
    change(&svc, bundle, |e| e.head_sha = Some("e".repeat(40)))?;
    let late = svc.with_store(|s| {
        s.bundle_take_out(&crate::db::TakeOut {
            repo: "demo",
            bundle,
            issues: &[3],
            seen: Some(&seen),
            open_prs: &[5],
            by_builder: false,
            why: "late",
            actor: "test",
        })
    });
    assert!(refusal(late)?.contains("run this again"));
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 3);
    Ok(())
}

#[test]
fn a_lane_sends_back_an_issue_that_closed_when_it_was_bundled() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Large"])?;
    let bundle = bundled(&svc, &issues, false)?;
    svc.drive_now(Some("demo"), "test")?;
    let lane = format!("drv-demo-{bundle}-impl");
    let leave = || svc.triage_unbundle("demo", bundle, &[2, 3], Some("too large"), Some(&lane), &lane);

    host.with_state(|s| s.fail_reopen_issue.insert(3))?;
    assert!(refusal(leave())?.contains("can't reopen demo#3"));
    assert_eq!((state(&host, 2)?, state(&host, 3)?), ("closed".into(), "closed".into()));
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 3);

    host.with_state(|s| s.fail_reopen_issue.clear())?;
    leave()?;
    assert_eq!((state(&host, 1)?, state(&host, 3)?), ("closed".into(), "open".into()));
    assert_eq!(entry(&svc, 3)?.stage, IssueStage::Queued);
    Ok(())
}

#[test]
fn a_refused_unbundle_closes_the_issues_it_reopened() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, false)?;
    let pr = build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    let target = crate::model::PendingMerge::reviewed(&host.get_pr(pr)?);
    change(&svc, bundle, |e| e.workflow.pending_merge = Some(target))?;
    let leave = || svc.triage_unbundle("demo", bundle, &[3], None, None, "test");
    assert!(refusal(leave())?.contains("being merged"));
    assert_eq!(state(&host, 3)?, "closed");
    host.with_state(|s| s.fail_close_issue.insert(3))?;
    assert!(refusal(leave())?.contains("close #3 by hand"));
    Ok(())
}

#[test]
fn undoing_a_bundle_reopens_the_issues_it_closed() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &issues, false)?;
    svc.triage_unbundle("demo", bundle, &[], None, None, "test")?;
    assert_eq!(numbers(&svc)?, issues);
    for n in issues {
        assert_eq!(state(&host, n)?, "open");
    }
    Ok(())
}

#[test]
fn the_first_issue_taken_out_never_adopts_the_pr_of_its_bundle() -> Result<()> {
    for (branch, ended) in [
        ("drover/issue-4", true),
        ("drover/issue-4", false),
        ("someone/work", true),
    ] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
        let bundle = bundled(&svc, &issues, true)?;
        svc.drive_now(Some("demo"), "test")?;
        let body = "Fixes #4\nFixes #1\nFixes #2\nFixes #3";
        let pr = host.create_pr("Tidy the list (#4)", body, branch, "staging")?.number;
        let build_lane = format!("drv-demo-{bundle}-impl");
        if ended {
            finish(&lanes, &build_lane, "done")?;
        }
        svc.triage_unbundle("demo", bundle, &[1], Some("must not ship"), None, "test")?;
        let mut driven = svc.drive_now(Some("demo"), "test")?;
        if !ended {
            finish(&lanes, &build_lane, "done")?;
        }
        driven.extend(svc.drive_now(Some("demo"), "test")?);
        driven.extend(svc.drive_now(Some("demo"), "test")?);
        assert!(!acted(&driven, "adopted PR"), "{branch}: {driven:?}");
        assert!(!acted(&driven, "merged PR"), "{branch}: {driven:?}");
        assert_eq!(entry(&svc, 1)?.pr_number, None);
        assert_eq!(entry(&svc, bundle)?.pr_number, Some(pr));
        assert!(spawned(&lanes, "drv-demo-1-impl")?, "#1 is built alone: {driven:?}");
        let prompt = fix_prompt(&lanes)?.ok_or_else(|| anyhow!("{branch}: no fix lane: {driven:?}"))?;
        assert!(prompt.contains("#1 left this bundle (must not ship)"), "{prompt}");
    }
    Ok(())
}

#[test]
fn an_unfinished_issue_that_closed_with_its_bundle_is_reopened_and_queued() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two", "Three", "Waits"])?;
    svc.with_store(|s| s.queue_set_blockers("demo", 4, &[3], "test"))?;
    let bundle = bundled(&svc, &[1, 2, 3], false)?;
    assert_eq!(state(&host, 3)?, "closed");
    let body = format!("Fixes #{bundle}, #1 and #2.\nRefs #3, not done.");
    build(&svc, &host, &lanes, bundle, &body)?;
    host.with_state(|s| s.fail_reopen_issue.insert(3))?;
    let merged = merge(&svc, &lanes, bundle)?;
    assert!(acted(&merged, "can't reopen it"), "{merged:?}");
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 1);
    svc.drive_now(Some("demo"), "test")?;
    assert!(!spawned(&lanes, "drv-demo-4-impl")?, "#4 waits until #3 is settled");
    let waiting = svc.waiting(Some("demo"))?;
    let blocked = format!("blocked by #{bundle}");
    assert!(
        waiting.iter().any(|w| w.issue == 4 && w.why.contains(&blocked)),
        "{waiting:?}"
    );

    host.with_state(|s| s.fail_reopen_issue.clear())?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(!spawned(&lanes, "drv-demo-4-impl")?, "#4 waits on #3");
    for (n, want) in [(1, "closed"), (2, "closed"), (3, "open")] {
        assert_eq!(state(&host, n)?, want, "#{n}");
    }
    assert!(!entry(&svc, 3)?.stage.is_terminal());
    assert_eq!(entry(&svc, 4)?.blocked_by, vec![3], "#4 still waits on #3");
    let (done, closed, returned) = svc.with_store(|s| {
        Ok((
            s.bundle_done("demo")?,
            s.has_event("demo", 3, crate::model::events::BUNDLE_CLOSED_EVENT)?,
            s.has_event("demo", 3, crate::model::events::BUNDLE_RETURNED_EVENT)?,
        ))
    })?;
    assert!(done.contains(&1) && !done.contains(&3), "{done:?}");
    assert_eq!((closed, returned), (false, true));
    Ok(())
}

fn push_head(host: &FakeHost, pr: u64, head: &str) -> Result<()> {
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr) {
            p.head_sha = head.repeat(40);
        }
    })
}

#[test]
fn an_issue_taken_out_while_a_fix_lane_runs_gets_its_own_fix_round() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    let pr = build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, &format!("drv-demo-{bundle}-review"), "Bad.\nVERDICT: FAIL")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(entry(&svc, bundle)?.stage, IssueStage::Fix);

    let report = svc.triage_unbundle("demo", bundle, &[3], Some("must not ship"), None, "test")?;
    assert!(report.changed.iter().any(|c| c.contains("fix round")), "{report:?}");
    push_head(&host, pr, "d")?;
    finish(&lanes, &format!("drv-demo-{bundle}-fix"), "done")?;
    let driven = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&driven, "#3 left this bundle (must not ship)"), "{driven:?}");
    assert!(!acted(&driven, "checks passed"), "{driven:?}");

    push_head(&host, pr, "c")?;
    finish(&lanes, &format!("drv-demo-{bundle}-fix"), "done")?;
    merge(&svc, &lanes, bundle)?;
    assert_eq!((state(&host, 1)?, state(&host, 3)?), ("closed".into(), "open".into()));
    Ok(())
}

#[test]
fn an_issue_taken_out_before_the_build_lane_opens_a_pr_gets_a_fix_round() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    svc.drive_now(Some("demo"), "test")?;
    let report = svc.triage_unbundle("demo", bundle, &[3], Some("must not ship"), None, "test")?;
    assert!(
        report.changed.iter().any(|c| c.contains("its PR can't merge")),
        "{report:?}"
    );
    build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    let driven = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&driven, "#3 left this bundle (must not ship)"), "{driven:?}");
    Ok(())
}

#[test]
fn the_pr_of_a_bundle_is_not_handed_to_another_issue() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
    let bundle = bundled(&svc, &issues, true)?;
    let body = format!("Fixes #{bundle}\nFixes #1");
    let pr = host
        .create_pr("Tidy the list", &body, "someone/work", "staging")?
        .number;
    svc.triage_unbundle("demo", bundle, &[1], Some("must not ship"), None, "test")?;
    let by_hand = refusal(svc.queue_add_from_pr("demo", 1, pr, "test"))?;
    assert!(
        by_hand.contains(&format!("belongs to the bundle demo#{bundle}")),
        "{by_hand}"
    );
    svc.queue_add_from_pr("demo", bundle, pr, "test")?;
    assert_eq!(entry(&svc, bundle)?.pr_number, Some(pr));
    Ok(())
}

fn set_pr_state(host: &FakeHost, pr: u64, state: &str) -> Result<()> {
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr) {
            p.state = state.into();
        }
    })
}

fn told(host: &FakeHost, issue: u64, needle: &str) -> Result<bool> {
    host.with_state(|s| s.comments.iter().any(|(n, t)| *n == issue && t.contains(needle)))
}

#[test]
fn a_claimed_bundle_that_merged_outside_drover_is_never_built_again() -> Result<()> {
    for (keep_open, expires) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("keep_open {keep_open}, expires {expires}");
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        queued(&svc, &host, &["One", "Two", "Three"])?;
        let bundle = bundled(&svc, &[1, 2, 3], keep_open)?;
        svc.queue_claim("demo", bundle, "helper", None, false, "cli")?;
        let body = format!("Fixes #1, #2.\nFixes #{bundle}\nRefs #3, not done.");
        let pr = host.create_pr("Tidy", &body, "helper/tidy", "staging")?.number;
        set_pr_state(&host, pr, "merged")?;
        host.close_issue(bundle)?;
        if expires {
            super::claims::expire(&svc, bundle)?;
            svc.drive_now(Some("demo"), "test")?;
        } else {
            svc.queue_unclaim("demo", bundle, Some("helper"), false, "cli")?;
        }
        assert_eq!(entry(&svc, bundle)?.stage, IssueStage::Closed, "{case}");

        host.with_state(|s| s.fail_list_prs = true)?;
        drop(svc.drive_now(Some("demo"), "test"));
        assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 3, "{case}");
        host.with_state(|s| s.fail_list_prs = false)?;
        svc.drive_now(Some("demo"), "test")?;
        svc.drive_now(Some("demo"), "test")?;

        assert_eq!(svc.with_store(|s| s.bundles_open("demo"))?, [], "{case}");
        for n in [1, 2] {
            assert_eq!(state(&host, n)?, "closed", "{case}: #{n}");
            assert!(!spawned(&lanes, &format!("drv-demo-{n}-impl"))?, "{case}: #{n}");
            assert!(!told(&host, n, "without a merge")?, "{case}: #{n}");
        }
        assert_eq!(state(&host, 3)?, "open", "{case}");
        assert!(
            spawned(&lanes, "drv-demo-3-impl")?,
            "{case}: the unfinished #3 is built"
        );
    }
    Ok(())
}

fn parked(svc: &DroverService, host: &FakeHost, lanes: &FakeLaneRunner, keep_open: bool) -> Result<(u64, u64)> {
    queued(svc, host, &["One", "Two"])?;
    let bundle = bundled(svc, &[1, 2], keep_open)?;
    let pr = build(svc, host, lanes, bundle, &format!("Fixes #{bundle}\nFixes #1"))?;
    svc.drive_now(Some("demo"), "test")?;
    change(svc, bundle, |e| {
        e.stage = IssueStage::Parked;
        e.round = 3;
        e.lane = None;
    })?;
    Ok((bundle, pr))
}

#[test]
fn a_parked_bundle_whose_pr_was_closed_can_be_undone() -> Result<()> {
    for one_by_one in [false, true] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let (bundle, pr) = parked(&svc, &host, &lanes, false)?;
        set_pr_state(&host, pr, "closed")?;
        let next = svc.waiting(Some("demo"))?.into_iter().find_map(|w| w.next);
        assert_eq!(next, Some(format!("drover triage unbundle demo {bundle}")));
        assert!(refusal(svc.queue_remove("demo", bundle, "test"))?.contains("triage unbundle"));

        let leave = |issues: &[u64]| svc.triage_unbundle("demo", bundle, issues, None, None, "test");
        if one_by_one {
            leave(&[1])?;
            leave(&[2])?;
        } else {
            leave(&[])?;
        }
        assert_eq!(numbers(&svc)?, vec![1, 2]);
        for (n, want) in [(1, "open"), (2, "open"), (bundle, "closed")] {
            assert_eq!(state(&host, n)?, want, "#{n}");
        }
    }
    Ok(())
}

#[test]
fn no_issue_adopts_the_open_pr_of_a_parked_bundle_that_was_undone() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let (bundle, pr) = parked(&svc, &host, &lanes, true)?;
    let report = svc.triage_unbundle("demo", bundle, &[], None, None, "test")?;
    assert!(
        report
            .left
            .iter()
            .any(|l| l.contains(&format!("PR #{pr} is still open"))),
        "{report:?}"
    );
    let driven = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&driven, "adopted PR"), "{driven:?}");
    assert!(spawned(&lanes, "drv-demo-1-impl")?, "{driven:?}");
    assert_eq!(entry(&svc, 1)?.pr_number, None);
    Ok(())
}

#[test]
fn a_bundle_in_use_is_not_undone_and_the_refusal_names_the_way_out() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    let undo = || svc.triage_unbundle("demo", bundle, &[], None, None, "test");
    svc.queue_claim("demo", bundle, "helper", None, false, "cli")?;
    assert!(refusal(undo())?.contains(&format!("drover queue unclaim demo {bundle}")));
    svc.queue_unclaim("demo", bundle, None, false, "cli")?;

    svc.drive_now(Some("demo"), "test")?;
    assert!(refusal(undo())?.contains("stop that lane first"));
    let pr = build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(refusal(undo())?.contains(&format!("has PR #{pr}, which is still open")));

    set_pr_state(&host, pr, "merged")?;
    change(&svc, bundle, |e| e.stage = IssueStage::Parked)?;
    assert!(refusal(undo())?.contains(&format!("PR #{pr} of demo#{bundle} has merged")));
    host.close_issue(bundle)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!((state(&host, 1)?, state(&host, 2)?), ("closed".into(), "closed".into()));
    assert_eq!(svc.with_store(|s| s.bundles_open("demo"))?, []);
    Ok(())
}

#[test]
fn closing_a_started_bundle_on_the_host_gives_its_issues_back() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let (bundle, pr) = parked(&svc, &host, &lanes, true)?;
    change(&svc, bundle, |e| e.stage = IssueStage::WaitingAsk)?;
    svc.with_store(|s| {
        s.create_ask("demo", Some(bundle), "owner", "No round left?", &[], "test")
            .map(drop)
    })?;
    host.close_issue(bundle)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(numbers(&svc)?, vec![bundle], "nothing moves while the PR is open");

    set_pr_state(&host, pr, "closed")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(numbers(&svc)?, vec![1, 2]);
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0, "the question is moot");
    Ok(())
}

#[test]
fn no_lane_starts_for_a_bundle_issue_closed_on_the_host() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    let build_lane = format!("drv-demo-{bundle}-impl");
    host.close_issue(bundle)?;
    host.with_state(|s| s.fail_get_issue.insert(1))?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 2);
    host.with_state(|s| s.fail_get_issue.clear())?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(!spawned(&lanes, &build_lane)?);
    assert_eq!(numbers(&svc)?, vec![1, 2]);

    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    let pr = build(&svc, &host, &lanes, bundle, &format!("Fixes #{bundle}"))?;
    svc.drive_now(Some("demo"), "test")?;
    set_pr_state(&host, pr, "closed")?;
    host.close_issue(bundle)?;
    let builds = || lanes.with_state(|s| s.spawned.iter().filter(|l| l.name == build_lane).count());
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(builds()?, 1, "the pass that sees the closed PR starts no new lane");
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(numbers(&svc)?, vec![1, 2]);
    Ok(())
}

#[test]
fn a_released_bundle_waits_while_its_pr_is_open() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two"])?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    svc.queue_claim("demo", bundle, "helper", None, false, "cli")?;
    let body = format!("Fixes #{bundle}");
    let pr = host.create_pr("Tidy", &body, "helper/tidy", "staging")?.number;
    host.close_issue(bundle)?;
    svc.queue_unclaim("demo", bundle, Some("helper"), false, "cli")?;
    let held = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&held, &format!("its PR #{pr} is still open")), "{held:?}");
    let again = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&again, "is still open"), "said once: {again:?}");
    assert_eq!(svc.with_store(|s| s.bundle_members("demo", bundle))?.len(), 2);

    set_pr_state(&host, pr, "merged")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!((state(&host, 1)?, state(&host, 2)?), ("closed".into(), "closed".into()));
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0);
    Ok(())
}

fn blocked_by(svc: &DroverService, n: u64) -> Result<Vec<u64>> {
    Ok(entry(svc, n)?.blocked_by)
}

fn undo(svc: &DroverService, bundle: u64, issues: &[u64]) -> Result<()> {
    svc.triage_unbundle("demo", bundle, issues, None, None, "test")
        .map(drop)
}

fn waiting_bundle(svc: &DroverService, host: &FakeHost, first: &[u64]) -> Result<(u64, u64)> {
    let titles = ["One", "Two", "Three", "Four", "Five"];
    let issues = queued(svc, host, titles.get(..first.len() + 2).unwrap_or(&titles))?;
    let waiting = issues.get(first.len()..).unwrap_or(&[]);
    for n in waiting.iter().take(1) {
        svc.queue_set_blockers("demo", *n, &[1], "test")?;
    }
    let held = bundled(svc, first, true)?;
    svc.triage_bundle(&ask(waiting, true, None), "test")?;
    assert_eq!(blocked_by(svc, held + 1)?, vec![held]);
    Ok((held, held + 1))
}

fn drive_and_check_not_built(svc: &DroverService, lanes: &FakeLaneRunner, issues: &[u64]) -> Result<()> {
    for _ in 0..3 {
        svc.drive_now(Some("demo"), "test")?;
    }
    for n in issues {
        assert!(!spawned(lanes, &format!("drv-demo-{n}-impl"))?, "#{n} waits on #1");
    }
    Ok(())
}

#[test]
fn a_bundle_waits_on_the_issue_that_left_the_bundle_it_waited_on() -> Result<()> {
    for (first, leaving) in [(&[1, 2][..], &[][..]), (&[1, 2, 3], &[1])] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let (held, waits) = waiting_bundle(&svc, &host, first)?;
        undo(&svc, held, leaving)?;
        assert_eq!(blocked_by(&svc, waits)?, vec![1], "after {leaving:?} left {first:?}");
        drive_and_check_not_built(&svc, &lanes, &[waits])?;
        assert!(spawned(&lanes, "drv-demo-1-impl")?);
    }
    Ok(())
}

#[test]
fn a_bundle_waits_on_the_unfinished_issue_of_a_bundle_closed_on_the_host() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let (held, waits) = waiting_bundle(&svc, &host, &[1, 2])?;
    host.close_issue(held)?;
    drive_and_check_not_built(&svc, &lanes, &[waits])?;
    assert_eq!(blocked_by(&svc, waits)?, vec![1]);
    assert!(spawned(&lanes, "drv-demo-1-impl")?);
    Ok(())
}

#[test]
fn two_bundles_are_undone_in_either_order_with_every_blocker_kept() -> Result<()> {
    for held_first in [true, false] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let (held, waits) = waiting_bundle(&svc, &host, &[1, 2])?;
        if held_first {
            undo(&svc, held, &[])?;
            undo(&svc, waits, &[])?;
        } else {
            undo(&svc, waits, &[])?;
            assert_eq!(blocked_by(&svc, 3)?, vec![held]);
            undo(&svc, held, &[])?;
        }
        assert_eq!(blocked_by(&svc, 3)?, vec![1], "held first: {held_first}");
        assert_eq!(numbers(&svc)?, vec![1, 2, 3, 4]);
        drive_and_check_not_built(&svc, &lanes, &[3])?;
        assert!(spawned(&lanes, "drv-demo-1-impl")?);
    }
    Ok(())
}

#[test]
fn a_waiting_issue_takes_its_blocker_along_when_it_leaves_its_bundle() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let issues = queued(&svc, &host, &["One", "Two", "Three", "Four", "Five"])?;
    svc.queue_set_blockers("demo", 3, &[1], "test")?;
    svc.queue_set_blockers("demo", 4, &[2], "test")?;
    let held = bundled(&svc, &[1, 2], true)?;
    svc.triage_bundle(&ask(issues.get(2..).unwrap_or(&[]), true, None), "test")?;
    let waits = held + 1;

    undo(&svc, waits, &[3])?;
    assert_eq!(
        (blocked_by(&svc, 3)?, blocked_by(&svc, waits)?),
        (vec![held], vec![held])
    );
    undo(&svc, held, &[1])?;
    assert_eq!((blocked_by(&svc, 3)?, blocked_by(&svc, waits)?), (vec![1], vec![held]));
    undo(&svc, held, &[])?;
    assert_eq!((blocked_by(&svc, 3)?, blocked_by(&svc, waits)?), (vec![1], vec![2]));
    Ok(())
}

#[test]
fn an_issue_told_to_wait_on_a_bundle_waits_on_all_its_issues_after_an_undo() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two", "Waits"])?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    svc.queue_set_blockers("demo", 3, &[bundle], "test")?;
    assert_eq!(blocked_by(&svc, 3)?, vec![bundle]);
    undo(&svc, bundle, &[])?;
    assert_eq!(blocked_by(&svc, 3)?, vec![1, 2]);
    Ok(())
}

#[test]
fn a_blocker_that_would_loop_through_a_bundle_is_refused() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    queued(&svc, &host, &["One", "Two", "Three", "Four"])?;
    svc.queue_set_blockers("demo", 2, &[3], "test")?;
    let bundle = bundled(&svc, &[1, 2], true)?;
    svc.queue_set_blockers("demo", 3, &[4], "test")?;
    for (issue, on) in [(3, 1), (4, 1)] {
        let before = blocked_by(&svc, issue)?;
        let said = refusal(svc.queue_set_blockers("demo", issue, &[on], "test"))?;
        assert!(
            said.contains(&format!("drover triage unbundle demo {bundle}")),
            "{said}"
        );
        assert_eq!(blocked_by(&svc, issue)?, before, "a refusal changes nothing");
    }
    svc.queue_set_blockers("demo", 3, &[], "test")?;
    let said = refusal(svc.queue_set_blockers("demo", 3, &[1], "test"))?;
    assert!(said.contains("wait on itself"), "{said}");
    svc.drive_now(Some("demo"), "test")?;
    assert!(spawned(&lanes, "drv-demo-3-impl")?);

    undo(&svc, bundle, &[])?;
    svc.queue_set_blockers("demo", 3, &[1], "test")?;
    assert_eq!((blocked_by(&svc, 3)?, blocked_by(&svc, 2)?), (vec![1], vec![3]));
    Ok(())
}

struct Model {
    waits: BTreeMap<u64, BTreeSet<u64>>,
    bundles: BTreeMap<u64, BTreeSet<u64>>,
    refused: usize,
}

impl Model {
    fn set_blockers(&mut self, svc: &DroverService, n: u64, on: &BTreeSet<u64>) {
        if on.contains(&n) || self.bundles.values().any(|issues| issues.contains(&n)) {
            return;
        }
        let named: Vec<u64> = on.iter().copied().collect();
        let before = self.waits.insert(n, on.clone()).unwrap_or_default();
        let done = svc.queue_set_blockers("demo", n, &named, "test");
        assert_eq!(done.is_err(), self.loops_through_a_bundle(), "#{n} on {on:?}: {done:?}");
        if done.is_err() {
            self.refused += 1;
            self.waits.insert(n, before);
        }
    }

    fn bundle(&mut self, svc: &DroverService, issues: BTreeSet<u64>) -> Result<()> {
        let named: Vec<u64> = issues.iter().copied().collect();
        if svc.triage_bundle(&ask(&named, true, None), "test").is_ok() {
            let filed = numbers(svc)?.into_iter().max().unwrap_or_default();
            self.bundles.insert(filed, issues);
        }
        Ok(())
    }

    fn unbundle(&mut self, svc: &DroverService, bundle: u64, some: &BTreeSet<u64>) {
        let all = self.bundles.remove(&bundle).unwrap_or_default();
        let leaving: Vec<u64> = all.intersection(some).copied().collect();
        let rest: BTreeSet<u64> = all.difference(some).copied().collect();
        if undo(svc, bundle, &leaving).is_err() {
            self.bundles.insert(bundle, all);
        } else if !leaving.is_empty() && !rest.is_empty() {
            self.bundles.insert(bundle, rest);
        }
    }

    fn shown(&self) -> BTreeMap<u64, BTreeSet<u64>> {
        let place = |n: u64| {
            let held = self.bundles.iter().find(|(_, issues)| issues.contains(&n));
            held.map_or(n, |(bundle, _)| *bundle)
        };
        let mut out: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for (n, on) in &self.waits {
            let at = place(*n);
            let on = on.iter().map(|b| place(*b)).filter(|b| *b != at);
            out.entry(at).or_default().extend(on);
        }
        out
    }

    fn loops_through_a_bundle(&self) -> bool {
        let shown = self.shown();
        self.bundles.keys().any(|bundle| {
            let mut seen = BTreeSet::new();
            let mut todo = vec![*bundle];
            while let Some(n) = todo.pop() {
                todo.extend(shown.get(&n).into_iter().flatten().filter(|b| seen.insert(**b)));
            }
            seen.contains(bundle)
        })
    }
}

#[test]
fn any_order_of_blockers_bundles_and_undos_keeps_what_waits_on_what() -> Result<()> {
    let mut seed: u64 = 355;
    let mut pick = |of: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % of
    };
    let mut refused = 0;
    for run in 0..15 {
        let (svc, host, _) = demo_service(RepoConfig::default())?;
        let issues = queued(&svc, &host, &["One", "Two", "Three", "Four", "Five", "Six"])?;
        let mut model = Model {
            waits: issues.iter().map(|n| (*n, BTreeSet::new())).collect(),
            bundles: BTreeMap::new(),
            refused: 0,
        };
        for step in 0..25 {
            let some: BTreeSet<u64> = issues.iter().copied().filter(|_| pick(3) == 0).collect();
            let at = usize::try_from(pick(3))?;
            let bundle = model.bundles.keys().nth(at).copied();
            match (pick(3), bundle) {
                (0, _) => model.set_blockers(&svc, pick(6) + 1, &some),
                (1, _) => model.bundle(&svc, some)?,
                (_, Some(bundle)) => model.unbundle(&svc, bundle, &some),
                _ => {}
            }
            let queue = svc.queue_list(Some("demo"), false)?.into_iter();
            let shown: BTreeMap<u64, BTreeSet<u64>> =
                queue.map(|e| (e.issue, e.blocked_by.into_iter().collect())).collect();
            assert_eq!(shown, model.shown(), "{run}/{step}");
        }
        refused += model.refused;
    }
    assert!(refused > 0, "no loop was tried");
    Ok(())
}
