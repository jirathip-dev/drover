//! Ratchet jobs S1 end to end: the weekly run's quiet skip and filing, `drover ratchet file`'s queue place, and the
//! `ratchet` check part in a drive tick (ADR `docs/architecture/ratchet-jobs`).

use super::{acted, demo_service_with, finish, DummyWorktree};
use crate::config::{Playbook, RepoConfig, ScheduledJobConfig};
use crate::drive::WorktreeManager;
use crate::host::RepoHost;
use crate::ratchet::check::tests::FakeLab;
use crate::ratchet::check::Lab;
use crate::ratchet::{file, store};
use crate::service::DroverService;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Job worktrees in a fresh directory per test; PR checks pass and the ratchet part measures `lab`'s values.
struct RatchetWorktree {
    root: PathBuf,
    values: BTreeMap<String, (f64, f64)>,
}

impl RatchetWorktree {
    fn new(name: &str, values: &[(&str, f64, f64)]) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("drv-ratchet-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            values: values.iter().map(|(m, b, h)| ((*m).to_string(), (*b, *h))).collect(),
        })
    }
}

const SPEED: &str = "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"echo 42\"\n";

impl WorktreeManager for RatchetWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(self.root.join(format!("issue-{issue}")))
    }

    fn run_checks(&self, _cwd: &Path, _cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        let dir = self.root.join(format!("job-{job}"));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn ratchet_lab(&self, _cfg: &RepoConfig, _cwd: &Path) -> Option<Box<dyn Lab>> {
        Some(Box::new(FakeLab {
            recipes: [("speed-app".to_string(), SPEED.to_string())].into_iter().collect(),
            values: self.values.clone(),
            changed: vec![],
            measured: vec![],
            broken: vec![],
        }))
    }
}

fn speed_job() -> RepoConfig {
    let job = ScheduledJobConfig {
        kind: "ratchet".into(),
        interval_secs: Some(7 * 86_400),
        cmd: None,
        prompt: Some("Make drive, status and serve 100x faster.".into()),
        enabled: true,
        ratchet: true,
        playbook: Some(Playbook::Perf),
    };
    RepoConfig {
        job: [("speed-app".to_string(), job)].into_iter().collect(),
        ..RepoConfig::default()
    }
}

fn events(svc: &DroverService, kind: &str) -> Result<Vec<serde_json::Value>> {
    Ok(svc
        .recent_events(Some("demo"), 200)?
        .into_iter()
        .filter(|e| e.kind == kind)
        .map(|e| e.data)
        .collect())
}

#[test]
fn a_ratchet_job_with_no_recipe_logs_job_skipped_and_files_nothing() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("skip", &[])?);
    let (svc, host, lanes) = demo_service_with(speed_job(), wt.clone())?;
    let job_dir = wt.root.join("job-speed-app");
    std::fs::create_dir_all(&job_dir)?;
    std::fs::write(job_dir.join("Cargo.toml"), "")?;

    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    let rep = reports
        .iter()
        .find(|r| r.job == "speed-app")
        .ok_or_else(|| anyhow!("{reports:?}"))?;
    assert_eq!(rep.status, "skipped");
    assert_eq!(
        rep.detail,
        "skip: no recipe for rust (add .drover/ratchet/speed-app.toml)"
    );
    assert_eq!(host.list_issues(false)?.len(), 0, "a skip files nothing");
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0, "a skip spawns no lane");
    // Once per reason: a second run logs no second `job-skipped`.
    svc.run_due_jobs(true, Some("demo"), "test")?;
    assert_eq!(events(&svc, "job-skipped")?.len(), 1);
    let ls = crate::ratchet::job::ls(&svc, "demo")?;
    assert_eq!(
        ls.first().and_then(|l| l.skip.clone()).as_deref(),
        Some(rep.detail.as_str())
    );
    Ok(())
}

#[test]
fn a_ratchet_job_with_a_recipe_seeds_and_files_one_issue_a_week() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("file", &[])?);
    let (svc, host, lanes) = demo_service_with(speed_job(), wt.clone())?;
    let dir = wt.root.join("job-speed-app").join(".drover/ratchet");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("speed-app.toml"), SPEED)?;

    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert!(
        reports.iter().any(|r| r.job == "speed-app" && r.status == "filed"),
        "{reports:?}"
    );
    let issues = host.list_issues(false)?;
    let issue = issues.first().ok_or_else(|| anyhow!("no issue filed"))?;
    assert!(issue.title.starts_with("speed-app: demo week of "), "{}", issue.title);
    assert_eq!(issue.labels, ["ratchet", "playbook:perf"]);
    assert!(issue.body.contains("# Ratchet job: aim for the moon"), "{}", issue.body);
    assert!(
        issue.body.contains("| status-ms | none | 42 ms | seeded (first) |"),
        "{}",
        issue.body
    );
    assert!(svc
        .queue_list(Some("demo"), false)?
        .iter()
        .any(|e| e.issue == issue.number));
    assert_eq!(
        lanes.with_state(|s| s.spawned.iter().filter(|l| l.issue == 0).count())?,
        0
    );
    let held = svc.with_store_ro(|s| store::held(s, "demo", "speed-app", "status-ms"))??;
    assert_eq!(held.map(|h| h.value), Some(42.0));

    // While its issue is open the job files nothing more.
    let again = svc.run_due_jobs(true, Some("demo"), "test")?;
    let detail = again
        .iter()
        .find(|r| r.job == "speed-app")
        .map_or_default(|r| r.detail.clone());
    assert_eq!(detail, format!("its issue #{} is open", issue.number));
    assert_eq!(host.list_issues(false)?.len(), 1);
    Ok(())
}

#[test]
fn filed_ideas_queue_whole_goal_and_10x_ideas_ahead_of_the_rest() -> Result<()> {
    let (svc, host, _lanes) = demo_service_with(speed_job(), Arc::new(DummyWorktree { checks_ok: true }))?;
    let job_issue = host.create_issue("speed-app: demo week of 2026-12-14", "", &[])?;
    svc.queue_add("demo", job_issue.number, "test")?;
    svc.with_store(|s| store::record_job_issue(s, "demo", "speed-app", job_issue.number, Some("perf"), "test"))?;

    let small = file::file_idea(
        &svc,
        "demo",
        job_issue.number,
        "3x",
        "status: one query",
        "plan",
        "test",
    )?;
    let big = file::file_idea(
        &svc,
        "demo",
        job_issue.number,
        "40x",
        "drive: projections",
        "plan",
        "test",
    )?;
    let whole = file::file_idea(
        &svc,
        "demo",
        job_issue.number,
        "100x",
        "drive: event-sourced core",
        "plan",
        "test",
    )?;
    assert!(!small.ahead && big.ahead && whole.ahead);
    assert_eq!(whole.queue, vec![job_issue.number, whole.issue, big.issue, small.issue]);
    let idea = host.get_issue(big.issue)?;
    assert_eq!(idea.labels, ["architect"]);
    assert!(
        idea.body.contains("estimated share 40x of the whole goal (100x)"),
        "{}",
        idea.body
    );

    // A share in another unit, or filing from an issue no ratchet job filed, is refused.
    assert!(file::file_idea(&svc, "demo", job_issue.number, "50%", "x", "", "test").is_err());
    assert!(file::file_idea(&svc, "demo", 999, "40x", "x", "", "test").is_err());
    Ok(())
}

/// Queue a ratchet job issue, spawn its impl lane and open its PR with `body`.
fn open_job_pr(svc: &DroverService, host: &dyn RepoHost, body: &str) -> Result<()> {
    let issue = host.create_issue("speed-app: demo week of 2026-12-14", "", &[])?;
    svc.with_store(|s| store::record_job_issue(s, "demo", "speed-app", issue.number, Some("perf"), "test"))?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    host.create_pr(
        "speed-app week",
        body,
        &format!("drover/issue-{}", issue.number),
        "staging",
    )?;
    Ok(())
}

#[test]
fn a_worse_job_pr_comes_back_as_a_fix_round_naming_ratchet_worse() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("worse", &[("status-ms", 10.0, 20.0)])?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    open_job_pr(
        &svc,
        &host,
        "Fixes #1\n\n## Biggest idea\nWhole goal: not possible:\n```\nx\n```\n```\ny\n```\n",
    )?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "checks failed"), "{reports:?}");
    let fail = events(&svc, "checks-fail")?;
    let tail = fail
        .first()
        .and_then(|d| d.get("tail"))
        .and_then(|t| t.as_str())
        .unwrap_or_default();
    assert!(tail.contains("REFUSED RATCHET_WORSE: status-ms 10 → 20 ms"), "{tail}");
    assert!(tail.contains("REFUSED RATCHET_FLAT"), "{tail}");
    Ok(())
}

#[test]
fn a_better_job_pr_merges_and_moves_the_held_value() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("better", &[("status-ms", 10.0, 5.0)])?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let body = "Fixes #1\n\n## Biggest idea\nWhole goal: not possible:\n```\nx\n```\n```\ny\n```\n";
    open_job_pr(&svc, &host, body)?;
    svc.with_store(|s| {
        store::record_run(
            s,
            "demo",
            "speed-app",
            "abc",
            "mini",
            &[store::Measured {
                metric: "status-ms".into(),
                unit: "ms".into(),
                better: crate::ratchet::recipe::Better::Lower,
                value: 10.0,
                band_pct: 0.0,
            }],
            "test",
        )
    })?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    // A green part's rows are `ratchet-row` events, not a longer `checks-pass` tail.
    let pass = events(&svc, "checks-pass")?;
    assert!(
        pass.iter()
            .all(|e| !e["tail"].as_str().unwrap_or_default().contains("ratchet")),
        "{pass:?}"
    );
    assert_eq!(events(&svc, "ratchet-row")?.len(), 1);
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    let merged = acted(&reports, "merged PR") || acted(&svc.drive_now(Some("demo"), "test")?, "merged PR");
    assert!(merged, "{reports:?}");
    let held = svc.with_store_ro(|s| store::held(s, "demo", "speed-app", "status-ms"))??;
    assert_eq!(held.map(|h| h.value), Some(5.0));
    Ok(())
}

fn sh(dir: &Path, cmd: &str) -> Result<()> {
    let ok = std::process::Command::new("sh")
        .args(["-c", cmd])
        .current_dir(dir)
        .status()?
        .success();
    if ok {
        Ok(())
    } else {
        Err(anyhow!("`{cmd}` failed in {}", dir.display()))
    }
}

/// The real lab: the recipe is read at the merge base, the base is checked out beside the head, and the measure
/// runs in both; a measure past its budget is killed.
#[test]
fn the_git_lab_measures_base_and_head_from_the_base_recipe() -> Result<()> {
    use crate::ratchet::lab::{GitLab, ShellRunner};
    use crate::ratchet::measure::Runner;
    let root = std::env::temp_dir().join(format!("drv-ratchet-git-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let head = root.join("issue-5");
    std::fs::create_dir_all(head.join(".drover/ratchet"))?;
    let recipe = "[[metric]]\nname = \"n\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"cat n.txt\"\n";
    std::fs::write(head.join(".drover/ratchet/shrink.toml"), recipe)?;
    std::fs::write(head.join("n.txt"), "100\n")?;
    sh(
        &head,
        "git init -q -b staging && git -c user.email=t@t -c user.name=t add -A && \
         git -c user.email=t@t -c user.name=t commit -qm base && git update-ref refs/remotes/origin/staging HEAD && \
         git checkout -qb drover/issue-5 && echo 60 > n.txt && rm .drover/ratchet/shrink.toml && \
         echo 1 > café.rs && git add -A && git -c user.email=t@t -c user.name=t commit -qm head",
    )?;
    let mut lab = GitLab::new(&head, "staging", 1, 10);
    // The head deleted the recipe; the part still judges it by the base's.
    let crate::ratchet::recipe::Resolved::Recipe { metrics, .. } = lab.resolve("shrink")? else {
        return Err(anyhow!("no recipe at the base"));
    };
    let mut changed = lab.changed_files()?;
    changed.sort();
    // A non-ASCII path comes back as itself, not C-quoted, so globs match it.
    assert_eq!(changed, [".drover/ratchet/shrink.toml", "café.rs", "n.txt"]);
    assert!(changed.iter().any(|f| crate::ratchet::check::glob("*.rs", f)));
    let metric = metrics.first().ok_or_else(|| anyhow!("no metric"))?;
    assert_eq!(lab.ab(metric)?, (vec![100.0], vec![60.0]));
    assert!(root.join("issue-5-ratchet-base/n.txt").exists());
    let slow = ShellRunner.run(&head, "sleep 5; echo 1", 1);
    assert!(slow.is_err_and(|e| e.to_string().contains("past its budget")));
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

/// A measure that leaves a child holding its stdout ends when it exits: the child is killed, not waited for (left
/// running, it would print `late` 30s on).
#[test]
fn a_measure_leaving_a_child_running_still_returns() -> Result<()> {
    use crate::ratchet::lab::ShellRunner;
    use crate::ratchet::measure::Runner;
    let dir = std::env::temp_dir().join(format!("drv-ratchet-child-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let out = ShellRunner.run(&dir, "(sleep 30; echo late) & echo 7", 60)?;
    assert_eq!(out.trim(), "7");
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

/// Without `origin/<integration>` the base is an error naming the missing ref, not a bare git failure.
#[test]
fn the_git_lab_names_a_missing_integration_ref() -> Result<()> {
    use crate::ratchet::lab::GitLab;
    let dir = std::env::temp_dir().join(format!("drv-ratchet-noorigin-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    sh(
        &dir,
        "git init -q -b x && git -c user.email=t@t -c user.name=t commit -q --allow-empty -m a",
    )?;
    let err = GitLab::new(&dir, "staging", 1, 1).base_sha();
    assert!(err.is_err_and(|e| e.to_string().contains("`origin/staging` is missing")));
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}
