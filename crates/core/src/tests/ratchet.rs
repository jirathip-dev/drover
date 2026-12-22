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
    law_change: Option<crate::ratchet::invariants::LawListChange>,
}

impl RatchetWorktree {
    fn new(name: &str, values: &[(&str, f64, f64)]) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("drv-ratchet-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            values: values.iter().map(|(m, b, h)| ((*m).to_string(), (*b, *h))).collect(),
            law_change: None,
        })
    }

    fn with_law_change(name: &str, about: &str) -> Result<Self> {
        let mut wt = Self::new(name, &[])?;
        wt.law_change = Some(sample_law_change(about));
        Ok(wt)
    }
}

const SPEED: &str = "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"echo 42\"\n";
const SPEED_BUILD: &str = "[[metric]]\nname = \"build-rust-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"echo 100\"\nruns = 5\nnoise_pct = 5\n";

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

    fn ratchet_lab(
        &self,
        _cfg: &RepoConfig,
        _cwd: &Path,
        _fixed_bugs: std::collections::BTreeSet<u64>,
    ) -> Option<Box<dyn Lab>> {
        let recipes = if self.law_change.is_some() {
            BTreeMap::new()
        } else {
            [
                ("speed-app".to_string(), SPEED.to_string()),
                ("speed-build".to_string(), SPEED_BUILD.to_string()),
            ]
            .into_iter()
            .collect()
        };
        let changed = if self.law_change.is_some() {
            vec![".gatekeeper/gates/law-new.toml".into()]
        } else {
            vec![]
        };
        Some(Box::new(FakeLab {
            recipes,
            values: self.values.clone(),
            changed,
            measured: vec![],
            broken: vec![],
            network_ab: None,
            law_change: self.law_change.clone(),
        }))
    }
}

fn speed_job() -> RepoConfig {
    let job = ScheduledJobConfig {
        kind: "ratchet".into(),
        interval_secs: Some(7 * 86_400),
        prompt: Some("Make drive, status and serve 100x faster.".into()),
        ratchet: true,
        playbook: Some(Playbook::Perf),
        ..ScheduledJobConfig::default()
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
    let shrink_rep = reports
        .iter()
        .find(|r| r.job == "shrink")
        .ok_or_else(|| anyhow!("{reports:?}"))?;
    assert_eq!(shrink_rep.status, "skipped");
    assert_eq!(
        shrink_rep.detail,
        "skip: no recipe for no detected language (add .drover/ratchet/shrink.toml)"
    );
    let build_rep = reports
        .iter()
        .find(|r| r.job == "speed-build")
        .ok_or_else(|| anyhow!("{reports:?}"))?;
    assert_eq!(build_rep.status, "skipped");
    assert_eq!(
        build_rep.detail,
        "skip: no recipe for no detected language (add .drover/ratchet/speed-build.toml)"
    );
    assert_eq!(host.list_issues(false)?.len(), 0, "a skip files nothing");
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0, "a skip spawns no lane");
    // Once per reason per job: a second run logs no extra `job-skipped` events.
    let before_skips = events(&svc, "job-skipped")?.len();
    assert_eq!(before_skips, crate::ratchet::job::BUILTIN_JOBS.len());
    svc.run_due_jobs(true, Some("demo"), "test")?;
    assert_eq!(events(&svc, "job-skipped")?.len(), before_skips);
    let ls = crate::ratchet::job::ls(&svc, "demo")?;
    assert_eq!(
        ls.iter().find(|l| l.job == "speed-app").and_then(|l| l.skip.as_deref()),
        Some(rep.detail.as_str())
    );
    assert_eq!(
        ls.iter().find(|l| l.job == "shrink").and_then(|l| l.skip.as_deref()),
        Some(shrink_rep.detail.as_str())
    );
    assert_eq!(
        ls.iter()
            .find(|l| l.job == "speed-build")
            .and_then(|l| l.skip.as_deref()),
        Some(build_rep.detail.as_str())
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
fn open_job_pr(svc: &DroverService, host: &dyn RepoHost, job: &str, body: &str) -> Result<()> {
    let issue = host.create_issue(&format!("{job}: demo week of 2026-12-14"), "", &[])?;
    svc.with_store(|s| store::record_job_issue(s, "demo", job, issue.number, Some("perf"), "test"))?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    host.create_pr(
        &format!("{job} week"),
        body,
        &format!("drover/issue-{}", issue.number),
        "staging",
    )?;
    Ok(())
}

/// Open a job PR with a valid `Whole goal:` body, finish its impl lane, assert checks fail, and return the tail.
fn run_worse_job_pr(
    svc: &DroverService,
    host: &dyn RepoHost,
    lanes: &crate::shed::FakeLaneRunner,
    job: &str,
) -> Result<String> {
    open_job_pr(
        svc,
        host,
        job,
        "Fixes #1\n\n## Biggest idea\nWhole goal: not possible:\n```\nx\n```\n```\ny\n```\n",
    )?;
    finish(lanes, "drv-demo-1-impl", "done")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "checks failed"), "{reports:?}");
    let fail = events(svc, "checks-fail")?;
    Ok(fail
        .first()
        .and_then(|d| d.get("tail"))
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string())
}

#[test]
fn a_worse_job_pr_comes_back_as_a_fix_round_naming_ratchet_worse() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("worse", &[("status-ms", 10.0, 20.0)])?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let tail = run_worse_job_pr(&svc, &host, &lanes, "speed-app")?;
    assert!(tail.contains("REFUSED RATCHET_WORSE: status-ms 10 → 20 ms"), "{tail}");
    assert!(tail.contains("REFUSED RATCHET_FLAT"), "{tail}");
    Ok(())
}

#[test]
fn a_better_job_pr_merges_and_moves_the_held_value() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("better", &[("status-ms", 10.0, 5.0)])?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let body = "Fixes #1\n\n## Biggest idea\nWhole goal: not possible:\n```\nx\n```\n```\ny\n```\n";
    open_job_pr(&svc, &host, "speed-app", body)?;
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
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", super::test_git_config())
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
    let slow = ShellRunner::default().exec_within(&head, "sleep 5; echo 1", std::time::Duration::from_millis(50), &[]);
    assert!(slow.is_err_and(|e| e.to_string().contains("past its budget")));
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

/// A measure's background child that redirects its stdout away is still killed when the measure exits: closing
/// stdout early must not let it skip the process-group cleanup.
#[test]
fn a_measure_child_with_redirected_stdout_does_not_outlive_it() -> Result<()> {
    use crate::ratchet::lab::ShellRunner;
    use crate::ratchet::measure::Runner;
    let dir = std::env::temp_dir().join(format!("drv-ratchet-redirect-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let out = ShellRunner::default().run(&dir, "sleep 30 >/dev/null 2>&1 & echo $!", 60)?;
    let pid = out.trim().to_string();
    let alive = |pid: &str| -> Result<bool> {
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()?;
        let stat = String::from_utf8_lossy(&ps.stdout);
        Ok(ps.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z'))
    };
    // No clock: `kill -KILL` has already been sent, so the child only has to be reaped; a bounded number of `ps` runs
    // (each a process spawn, seconds in all) paces the poll, far short of the child's own 30s.
    let mut still_alive = alive(&pid)?;
    for _ in 0..1000 {
        if !still_alive {
            break;
        }
        still_alive = alive(&pid)?;
    }
    if still_alive {
        drop(std::process::Command::new("kill").args(["-KILL", &pid]).status());
    }
    drop(std::fs::remove_dir_all(&dir));
    assert!(!still_alive, "background child {pid} outlived its measure");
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
    let out = ShellRunner::default().run(&dir, "(sleep 30; echo late) & echo 7", 60)?;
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

#[test]
fn counterexample_files_bug_repro_at_queue_front_and_enforces_lane() -> Result<()> {
    let (svc, host, _lanes) = demo_service_with(speed_job(), Arc::new(DummyWorktree { checks_ok: true }))?;
    let existing = host.create_issue("normal work", "", &[])?;
    svc.queue_add("demo", existing.number, "test")?;
    let bug_job = host.create_issue("bug-tests: demo week of 2026-12-14", "", &["ratchet".into()])?;
    let inv_job = host.create_issue("invariants: demo week of 2026-12-14", "", &["ratchet".into()])?;
    let speed = host.create_issue("speed-app: demo week of 2026-12-14", "", &["ratchet".into()])?;
    svc.with_store(|s| {
        store::record_job_issue(s, "demo", "bug-tests", bug_job.number, None, "test")?;
        store::record_job_issue(s, "demo", "invariants", inv_job.number, None, "test")?;
        store::record_job_issue(s, "demo", "speed-app", speed.number, Some("perf"), "test")
    })?;

    let cx1 = file::file_counterexample(
        &svc,
        "demo",
        bug_job.number,
        "bug: panic on empty input",
        "repro",
        "test",
    )?;
    let cx2 = file::file_counterexample(&svc, "demo", inv_job.number, "law L2 counterexample", "seed", "test")?;
    assert_eq!(cx1.job, "bug-tests");
    assert_eq!(cx2.job, "invariants");
    assert_eq!(host.get_issue(cx1.issue)?.labels, ["bug", "repro"]);
    assert_eq!(cx2.queue.first().copied(), Some(cx2.issue));
    assert_eq!(cx2.queue.get(1).copied(), Some(cx1.issue));
    assert!(svc.list_asks(Some("demo"), true)?.is_empty(), "no owner card");

    // Refused from non-bug-tests/invariants jobs, non-ratchet issues, or closed ratchet issues.
    let wrong_job = file::file_counterexample(&svc, "demo", speed.number, "x", "y", "test");
    assert!(wrong_job.is_err_and(|e| e.to_string().contains("REFUSED RATCHET_LANE")));
    let non_ratchet = file::file_counterexample(&svc, "demo", existing.number, "x", "y", "test");
    assert!(non_ratchet.is_err_and(|e| e.to_string().contains("REFUSED RATCHET_LANE")));
    host.close_issue(bug_job.number)?;
    let closed = file::file_counterexample(&svc, "demo", bug_job.number, "x", "y", "test");
    assert!(closed.is_err_and(|e| e.to_string().contains("REFUSED RATCHET_LANE")));
    Ok(())
}

fn sample_law_change(about: &str) -> crate::ratchet::invariants::LawListChange {
    use crate::ratchet::invariants::{diff_law_lists, LawGate};
    let head = vec![LawGate {
        name: "law-new".into(),
        path: ".gatekeeper/gates/law-new.toml".into(),
        about: about.into(),
        holds: vec![],
    }];
    diff_law_lists(&[], &head).unwrap_or_else(|| crate::ratchet::invariants::LawListChange {
        base_digest: String::new(),
        head_digest: String::new(),
        added: vec![],
        removed: vec![],
        diff: String::new(),
    })
}

#[test]
fn law_list_change_requires_owner_approval_and_merges_once_approved() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::with_law_change(
        "law-ok",
        "L4: never drop ratchet rows",
    )?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let issue = host.create_issue("add L4 law", "", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    host.create_pr(
        "add L4",
        &format!("Fixes #{}", issue.number),
        "drover/issue-1",
        "staging",
    )?;
    finish(&lanes, "drv-demo-1-impl", "done")?;

    // Checks pass and open one `law-list` owner ask; while open, drive waits and refuses merge.
    let r1 = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&r1, "opened law-list owner ask"), "{r1:?}");
    let asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1);
    let ask = asks.first().ok_or_else(|| anyhow!("no ask"))?;
    assert_eq!(ask.kind, "law-list");
    assert_eq!(ask.options, ["approve", "reject"]);
    assert!(svc
        .drive_now(Some("demo"), "test")?
        .iter()
        .all(|r| r.actions.is_empty()));

    // Approving the digest lets the PR pass review and merge cleanly.
    svc.answer_ask(&ask.id, "approve", "owner")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    let merged = acted(&svc.drive_now(Some("demo"), "test")?, "merged PR")
        || acted(&svc.drive_now(Some("demo"), "test")?, "merged PR");
    assert!(merged);
    assert_eq!(svc.list_asks(Some("demo"), false)?.len(), 1, "one ask for this digest");
    Ok(())
}

#[test]
fn law_list_rejection_blocks_merge_and_triggers_fix_round() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::with_law_change("law-rej", "L5: overly broad law")?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let issue = host.create_issue("add L5 law", "", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let pr = host.create_pr(
        "add L5",
        &format!("Fixes #{}", issue.number),
        "drover/issue-1",
        "staging",
    )?;
    finish(&lanes, "drv-demo-1-impl", "done")?;

    svc.drive_now(Some("demo"), "test")?;
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no ask"))?;
    svc.answer_ask(&ask.id, "reject", "owner")?;

    // Merge guard refuses OWNER_APPROVE and the next drive tick spawns a fix round.
    let refusal =
        svc.with_store_ro(|s| crate::ratchet::invariants::merge_law_refusal(s, "demo", 1, &pr.head_sha))??;
    assert!(refusal.as_deref().is_some_and(|r| r.contains("REFUSED OWNER_APPROVE")));
    let r = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&r, "spawned fix round 1"), "{r:?}");
    Ok(())
}

#[test]
fn law_list_free_text_answer_leaves_digest_undecided_and_reopens_ask() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::with_law_change(
        "law-freetext",
        "L6: never skip checks",
    )?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let issue = host.create_issue("add L6 law", "", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    host.create_pr(
        "add L6",
        &format!("Fixes #{}", issue.number),
        "drover/issue-1",
        "staging",
    )?;
    finish(&lanes, "drv-demo-1-impl", "done")?;

    svc.drive_now(Some("demo"), "test")?;
    let ask1 = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no ask"))?;
    let digest =
        crate::ratchet::invariants::extract_ask_digest(&ask1.question).ok_or_else(|| anyhow!("missing digest"))?;

    // Free-text answers like `yes` / `lgtm` must NOT permanently reject the law list or spawn a fix round.
    svc.answer_ask(&ask1.id, "yes", "owner")?;
    let approval = svc.with_store_ro(|s| store::law_approval(s, "demo", 1, &digest))??;
    assert_eq!(approval, store::LawApproval::None);
    assert_eq!(events(&svc, "checks-fail")?.len(), 0);

    // A fresh open `law-list` ask is re-opened so the PR stays cleanly waiting (not stranded with no card).
    let open = svc.list_asks(Some("demo"), true)?;
    assert_eq!(open.len(), 1);
    let ask2 = open.first().ok_or_else(|| anyhow!("expected reopened ask"))?;
    assert_ne!(ask2.id, ask1.id);
    assert_eq!(ask2.kind, "law-list");
    assert_eq!(ask2.options, ["approve", "reject"]);
    assert!(svc
        .drive_now(Some("demo"), "test")?
        .iter()
        .all(|r| r.actions.is_empty()));

    // Answering the re-opened ask with explicit `approve` lets the PR pass review and merge cleanly.
    svc.answer_ask(&ask2.id, "approve", "owner")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    let merged = acted(&svc.drive_now(Some("demo"), "test")?, "merged PR")
        || acted(&svc.drive_now(Some("demo"), "test")?, "merged PR");
    assert!(merged);
    Ok(())
}

#[test]
fn law_list_approval_carries_across_later_head_with_same_digest() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::with_law_change(
        "law-carry",
        "L7: approval follows digest across heads",
    )?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let issue = host.create_issue("add L7 law", "", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let pr = host.create_pr(
        "add L7",
        &format!("Fixes #{}", issue.number),
        "drover/issue-1",
        "staging",
    )?;
    finish(&lanes, "drv-demo-1-impl", "done")?;

    // First head opens one law-list ask; owner approves its digest.
    svc.drive_now(Some("demo"), "test")?;
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no ask"))?;
    svc.answer_ask(&ask.id, "approve", "owner")?;

    // Branch advances to a new head (e.g. merging `staging`) with the exact same law-list digest.
    let new_sha = "b".repeat(40);
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha = new_sha.clone();
        }
    })?;

    // Checks run on the new head without opening a second ask; merge guard allows the new head cleanly.
    let r_check = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&r_check, "checks passed"), "{r_check:?}");
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0);
    assert_eq!(
        svc.list_asks(Some("demo"), false)?.len(),
        1,
        "must not re-ask for an already-approved digest"
    );
    let refusal = svc.with_store_ro(|s| crate::ratchet::invariants::merge_law_refusal(s, "demo", 1, &new_sha))??;
    assert_eq!(refusal, None);

    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    let merged = acted(&svc.drive_now(Some("demo"), "test")?, "merged PR")
        || acted(&svc.drive_now(Some("demo"), "test")?, "merged PR");
    assert!(merged);
    Ok(())
}

fn init_bug_tests_git_repo(head: &Path, base_bug: u64, feat: u64, open_bug: u64) -> Result<()> {
    std::fs::create_dir_all(head.join("src"))?;
    std::fs::write(head.join("Cargo.toml"), "[package]\nname = \"x\"\n")?;
    std::fs::write(
        head.join("src/lib.rs"),
        format!("#[test]\nfn bug_{base_bug}_base() {{}}\n"),
    )?;
    sh(
        head,
        "git init -q -b staging && git -c user.email=t@t -c user.name=t add -A && \
         git -c user.email=t@t -c user.name=t commit -qm base && git update-ref refs/remotes/origin/staging HEAD && \
         git checkout -qb drover/issue-10",
    )?;
    std::fs::write(
        head.join("src/lib.rs"),
        format!(
            "#[test]\nfn bug_{base_bug}_base() {{}}\n\
             #[test]\nfn bug_99999_bogus() {{}}\n\
             #[test]\nfn bug_{feat}_feature() {{}}\n\
             #[test]\nfn bug_{open_bug}_unmerged() {{}}\n"
        ),
    )?;
    sh(
        head,
        "git add -A && git -c user.email=t@t -c user.name=t commit -qm spoof",
    )
}

#[test]
fn bug_tests_counts_only_merged_bug_or_repro_issues_from_drover_log() -> Result<()> {
    use crate::ratchet::lab::GitLab;
    use crate::ratchet::recipe::Resolved;

    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), Arc::new(DummyWorktree { checks_ok: true }))?;
    let bug1 = host.create_issue("bug one", "", &["bug".into()])?;
    svc.queue_add("demo", bug1.number, "test")?;
    let job_issue = host.create_issue("bug-tests: demo week", "", &["ratchet".into()])?;
    svc.with_store(|s| store::record_job_issue(s, "demo", "bug-tests", job_issue.number, None, "test"))?;
    let cx = file::file_counterexample(&svc, "demo", job_issue.number, "repro crash", "proof", "test")?;
    let feat = host.create_issue("feature work", "", &["enhancement".into()])?;
    svc.queue_add("demo", feat.number, "test")?;
    let open_bug = host.create_issue("still open bug", "", &["bug".into()])?;
    svc.queue_add("demo", open_bug.number, "test")?;

    svc.with_store(|s| {
        for n in [bug1.number, cx.issue, feat.number] {
            s.append_event("demo", Some(n), "merged", "test", &serde_json::json!({}))?;
        }
        Ok(())
    })?;

    let fixed = crate::ratchet::bugs::fixed_bug_issues(&svc, "demo")?;
    let expected: std::collections::BTreeSet<u64> = [bug1.number, cx.issue].into_iter().collect();
    assert_eq!(fixed, expected);

    let root = std::env::temp_dir().join(format!("drv-ratchet-fixed-bugs-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let head = root.join("issue-10");
    init_bug_tests_git_repo(&head, bug1.number, feat.number, open_bug.number)?;

    let mut lab = GitLab::new(&head, "staging", 1, 10).with_fixed_bugs(fixed);
    let Resolved::Recipe { metrics, .. } = lab.resolve("bug-tests")? else {
        return Err(anyhow!("bug-tests recipe did not resolve"));
    };
    let bugs_metric = metrics
        .iter()
        .find(|m| m.name == "bugs-covered-rust")
        .ok_or_else(|| anyhow!("missing bugs-covered-rust metric"))?;
    // Adding bug_99999 / feature / unmerged bug tests does NOT raise the metric (1 -> 1: flat).
    assert_eq!(lab.ab(bugs_metric)?, (vec![1.0], vec![1.0]));

    // Covering the real merged counterexample bug DOES raise the metric (1 -> 2).
    std::fs::write(
        head.join("src/lib.rs"),
        format!(
            "#[test]\nfn bug_{}_base() {{}}\n#[test]\nfn bug_{}_counterexample() {{}}\n#[test]\nfn bug_99999_bogus() {{}}\n",
            bug1.number, cx.issue
        ),
    )?;
    sh(
        &head,
        "git add -A && git -c user.email=t@t -c user.name=t commit -qm real",
    )?;
    assert_eq!(lab.ab(bugs_metric)?, (vec![1.0], vec![2.0]));

    let lines = crate::ratchet::job::measure_for_repo(&svc, "demo", &head, "bug-tests", Some("bugs-covered-rust"))?;
    assert_eq!(lines.first().map(|l| l.median), Some(2.0));
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

fn init_s7s8_repo(head: &Path) -> Result<()> {
    std::fs::create_dir_all(head.join(".gatekeeper/gates/nested"))?;
    std::fs::create_dir_all(head.join(".gatekeeper/baseline"))?;
    std::fs::create_dir_all(head.join("src"))?;
    std::fs::write(head.join("Cargo.toml"), "[package]\nname = \"x\"\n")?;
    std::fs::write(
        head.join(".gatekeeper/gates/law-a.toml"),
        "about = \"L1: base law\"\n[law]\nholds = [\"src/lib.rs\"]\n",
    )?;
    std::fs::write(
        head.join(".gatekeeper/gates/nested/law-sub.toml"),
        "about = \"L1b: nested base law\"\n[law]\nholds = [\"src/lib.rs\"]\n",
    )?;
    std::fs::write(
        head.join(".gatekeeper/baseline/rust-mutants.txt"),
        "src/lib.rs:1: mut_a\nsrc/lib.rs:2: mut_b\n",
    )?;
    std::fs::write(
        head.join("src/lib.rs"),
        "#[test]\nfn bug_1_base() {}\n#[kani::proof]\nfn p1() {}\n",
    )?;
    sh(
        head,
        "git init -q -b staging && git -c user.email=t@t -c user.name=t add -A && \
         git -c user.email=t@t -c user.name=t commit -qm base && git update-ref refs/remotes/origin/staging HEAD && \
         git checkout -qb drover/issue-7",
    )?;
    std::fs::write(
        head.join(".gatekeeper/gates/law-b.toml"),
        "about = \"L2: new law\"\n[law]\nholds = [\"src/lib.rs\"]\n",
    )?;
    std::fs::write(
        head.join(".gatekeeper/baseline/rust-mutants.txt"),
        "src/lib.rs:1: mut_a\n",
    )?;
    std::fs::write(
        head.join("src/lib.rs"),
        "#[test]\nfn bug_1_base() {}\n#[test]\nfn bug_2_head() {}\n#[kani::proof]\nfn p1() {}\n#[kani::proof]\nfn p2() {}\n",
    )?;
    sh(
        head,
        "git add -A && git -c user.email=t@t -c user.name=t commit -qm head",
    )
}

#[test]
fn git_lab_resolves_builtin_bug_tests_and_invariants_and_diffs_law_gates() -> Result<()> {
    use crate::ratchet::bugs::{count_mutant_survivors, scan_bugs};
    use crate::ratchet::invariants::scan_invariants;
    use crate::ratchet::lab::{drover_exe, GitLab, ShellRunner};
    use crate::ratchet::measure::Runner;
    use crate::ratchet::recipe::{Lang, Resolved};

    let root = std::env::temp_dir().join(format!("drv-ratchet-s7s8-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let head = root.join("issue-7");
    init_s7s8_repo(&head)?;

    let mut lab = GitLab::new(&head, "staging", 1, 10);
    let Resolved::Recipe { metrics: bug_m, .. } = lab.resolve("bug-tests")? else {
        return Err(anyhow!("bug-tests built-in did not resolve"));
    };
    let Resolved::Recipe { metrics: inv_m, .. } = lab.resolve("invariants")? else {
        return Err(anyhow!("invariants built-in did not resolve"));
    };
    assert_eq!(bug_m.len(), 2);
    assert_eq!(inv_m.len(), 3);
    // Both base (ls-tree -r) and head (recursive walk) see `.gatekeeper/gates/nested/law-sub.toml`,
    // so only the newly added `L2: new law` appears in the diff (nothing falsely removed).
    let change = lab
        .law_list_change()?
        .ok_or_else(|| anyhow!("expected law list change"))?;
    assert_eq!(change.added, ["L2: new law"]);
    assert!(change.removed.is_empty(), "{:?}", change.removed);
    assert!(change.diff.contains("+ L2: new law"), "{}", change.diff);
    assert_eq!(scan_bugs(&head, Some(Lang::Rust), None)?.count, 2);
    assert_eq!(count_mutant_survivors(&head)?.survivors, 1);
    let inv = scan_invariants(&head, Some(Lang::Rust))?;
    assert_eq!((inv.laws_count, inv.kani_count), (3, 2));
    // Omitting `--kind` in the in-process scanner matches the CLI default (`laws`), not `all`.
    let default_inv =
        ShellRunner::default().run(&head, &format!("{} ratchet invariants --root .", drover_exe()), 10)?;
    assert_eq!(default_inv.trim(), "3");
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

/// Write `files` into `dir` and initialize a git repository with one commit on `staging`.
fn init_git_repo(dir: &Path, files: &[(&str, &str)]) -> Result<()> {
    drop(std::fs::remove_dir_all(dir));
    std::fs::create_dir_all(dir)?;
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, content)?;
    }
    sh(
        dir,
        "git init -q -b staging && git -c user.email=t@t -c user.name=t add -A && \
         git -c user.email=t@t -c user.name=t commit -qm init && \
         git update-ref refs/remotes/origin/staging HEAD",
    )
}

struct ShrinkLangCase {
    label: &'static str,
    metric: &'static str,
    files: &'static [(&'static str, &'static str)],
    expected: f64,
}

const SHRINK_LANG_CASES: &[ShrinkLangCase] = &[
    ShrinkLangCase {
        label: "rust",
        metric: "src-lines-rust",
        files: &[
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
            ("src/lib.rs", "pub fn a() {}\npub fn b() {}\n"),
            ("src/no_nl.rs", "pub fn c() {}"),
            ("tests/int.rs", "fn t1() {}\nfn t2() {}\n"),
            ("crates/a/src/tests/unit.rs", "fn t3() {}\n"),
            ("crates/a/src/tests.rs", "fn t4() {}\n"),
            ("src/foo_test.rs", "fn t5() {}\n"),
            ("src/foo_tests.rs", "fn t6() {}\n"),
            ("benches/b.rs", "fn b1() {}\n"),
            ("examples/e.rs", "fn e1() {}\n"),
        ],
        expected: 3.0,
    },
    ShrinkLangCase {
        label: "ts",
        metric: "src-lines-ts",
        files: &[
            ("package.json", "{}\n"),
            ("src/app.ts", "export const a = 1;\nexport const b = 2;\n"),
            ("src/view.tsx", "export const V = () => null;\n"),
            ("src/util.js", "export const u = 3;\n"),
            ("src/app.test.ts", "test('x', () => {});\n"),
            ("src/view.spec.tsx", "test('y', () => {});\n"),
            ("src/types.d.ts", "declare const x: number;\n"),
            ("src/__tests__/helper.ts", "export const h = 1;\n"),
            ("dist/bundle.js", "console.log(1);\n"),
            ("e2e/flow.ts", "export const e = 1;\n"),
        ],
        expected: 4.0,
    },
    ShrinkLangCase {
        label: "swift",
        metric: "src-lines-swift",
        files: &[
            ("Package.swift", "// swift-tools-version: 5.9\n"),
            ("Sources/App/Main.swift", "let a = 1\nlet b = 2\n"),
            ("Sources/App/Helper.swift", "let c = 3\n"),
            ("Tests/AppTests/MainTests.swift", "let t = 1\n"),
            ("Sources/App/HelperTest.swift", "let t2 = 2\n"),
            (".build/gen.swift", "let g = 1\n"),
        ],
        expected: 3.0,
    },
    ShrinkLangCase {
        label: "python",
        metric: "src-lines-python",
        files: &[
            ("pyproject.toml", "[project]\nname = \"x\"\n"),
            ("pkg/mod.py", "def a():\n    return 1\n"),
            ("pkg/my_test_helper.py", "X = 1\n"),
            ("pkg/test_mod.py", "def test_a(): pass\n"),
            ("pkg/mod_test.py", "def test_b(): pass\n"),
            ("tests/test_int.py", "def test_c(): pass\n"),
            ("conftest.py", "import pytest\n"),
            (".venv/lib.py", "Y = 2\n"),
        ],
        expected: 3.0,
    },
    ShrinkLangCase {
        label: "go",
        metric: "src-lines-go",
        files: &[
            ("go.mod", "module example.com/x\n"),
            ("main.go", "package main\nfunc main() {}\n"),
            ("pkg/a.go", "package pkg\nfunc A() {}\n"),
            ("pkg/a_test.go", "package pkg\nfunc TestA() {}\n"),
            ("vendor/dep/d.go", "package dep\n"),
            ("pkg/testdata/sample.go", "package sample\n"),
        ],
        expected: 4.0,
    },
    ShrinkLangCase {
        label: "rust-empty",
        metric: "src-lines-rust",
        files: &[
            ("Cargo.toml", "[package]\nname = \"empty\"\n"),
            ("tests/only_test.rs", "fn t() {}\n"),
        ],
        expected: 0.0,
    },
];

/// Built-in `shrink` recipes count non-test source lines accurately for Rust, TypeScript, Swift, Python, and Go,
/// excluding test/vendor/build files, counting lines without trailing newlines, and returning 0 when no source files
/// remain.
#[test]
fn shrink_builtin_recipes_measure_non_test_src_lines_for_all_five_languages() -> Result<()> {
    for case in SHRINK_LANG_CASES {
        let dir = std::env::temp_dir().join(format!("drv-shrink-{}-{}", case.label, std::process::id()));
        init_git_repo(&dir, case.files)?;
        let lines = crate::ratchet::job::measure(&dir, "shrink", None, 1)?;
        assert_eq!(lines.len(), 1, "{}: {lines:?}", case.label);
        let got = lines.first().ok_or_else(|| anyhow!("{}: missing metric", case.label))?;
        assert_eq!(got.job, "shrink", "{}", case.label);
        assert_eq!(got.metric, case.metric, "{}", case.label);
        assert_eq!(got.unit, "lines", "{}", case.label);
        assert!(
            (got.median - case.expected).abs() < f64::EPSILON,
            "{}: expected {}, got {}",
            case.label,
            case.expected,
            got.median
        );
        assert!(got.band_pct.abs() < f64::EPSILON, "{}: band 0", case.label);
        drop(std::fs::remove_dir_all(&dir));
    }
    Ok(())
}

/// Built-in `shrink` runs weekly on a default repo without explicit config, seeds language src-line counts, and files
/// a `playbook:refactor` issue with `roles/shrink.md`.
#[test]
fn weekly_invariants_reports_execution_separately_from_held_counts() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("proof-evidence", &[])?);
    let (svc, host, _lanes) = demo_service_with(
        RepoConfig {
            local_nightly: true,
            ..RepoConfig::default()
        },
        wt.clone(),
    )?;
    let dir = wt.root.join("job-invariants");
    init_git_repo(
        &dir,
        &[
            ("Cargo.toml", "[package]\nname = \"demo\"\n"),
            (
                "src/lib.rs",
                "#[kani::proof]\nfn first() {}\n#[kani::proof]\nfn second() {}\n",
            ),
        ],
    )?;
    let head = crate::ratchet::lab::head_sha(&dir);
    let report = serde_json::json!({"proofs":{"schema":1,"head":head},"jobs":[{"shard":"1/1","gates":[{
        "id":"local/deep", "outcome":{"passed":{"slow":false}},
        "proof":{"law":false, "kani":true, "nightly":true, "status":"verified", "harnesses":["deep::first"]}
    }]}]});
    let nightly = wt.root.join("job-nightly/target/gatekeeper");
    std::fs::create_dir_all(&nightly)?;
    std::fs::write(nightly.join("report.json"), report.to_string())?;
    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert!(
        reports.iter().any(|r| r.job == "invariants" && r.status == "filed"),
        "{reports:?}"
    );
    let issue = host
        .list_issues(false)?
        .into_iter()
        .find(|i| i.title.starts_with("invariants:"))
        .ok_or_else(|| anyhow!("no invariants issue"))?;
    assert!(issue.body.contains("verified 1/2 Kani harnesses"));
    assert!(issue.body.contains("## Execution evidence"));
    assert!(issue.body.contains("--evidence"));
    assert_eq!(
        svc.with_store_ro(|s| store::held(s, "demo", "invariants", "kani-proofs"))??
            .map(|h| h.value),
        Some(2.0)
    );
    Ok(())
}

#[test]
fn builtin_shrink_runs_weekly_and_seeds_held_counts() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("shrink-builtin", &[])?);
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    init_git_repo(
        &wt.root.join("job-shrink"),
        &[
            ("Cargo.toml", "[package]\nname = \"demo\"\n"),
            ("src/lib.rs", "pub fn one() {}\npub fn two() {}\n"),
            ("tests/smoke.rs", "fn test_one() {}\n"),
            ("package.json", "{}\n"),
            ("web/app.ts", "export const x = 1;\n"),
            ("web/app.test.ts", "test('x', () => {});\n"),
        ],
    )?;

    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert!(
        reports.iter().any(|r| r.job == "shrink" && r.status == "filed"),
        "{reports:?}"
    );
    let issues = host.list_issues(false)?;
    let shrink_issue = issues
        .iter()
        .find(|i| i.title.starts_with("shrink: demo week of "))
        .ok_or_else(|| anyhow!("missing shrink issue: {issues:?}"))?;
    assert_eq!(shrink_issue.labels, ["ratchet", "playbook:refactor"]);
    assert!(shrink_issue.body.contains("# Role: `shrink`"), "{}", shrink_issue.body);
    assert!(shrink_issue
        .body
        .contains("| src-lines-rust | none | 2 lines | seeded (first) |"));
    assert!(shrink_issue
        .body
        .contains("| src-lines-ts | none | 1 lines | seeded (first) |"));
    assert_eq!(
        svc.with_store_ro(|s| store::held(s, "demo", "shrink", "src-lines-rust"))??
            .map(|h| h.value),
        Some(2.0)
    );
    assert_eq!(
        svc.with_store_ro(|s| store::held(s, "demo", "shrink", "src-lines-ts"))??
            .map(|h| h.value),
        Some(1.0)
    );
    Ok(())
}

/// Setting `enabled = false` on `[repo.<r>.job.shrink]` suppresses the built-in weekly run.
#[test]
fn builtin_shrink_honors_enabled_false() -> Result<()> {
    let mut cfg = RepoConfig::default();
    cfg.job.insert(
        "shrink".into(),
        ScheduledJobConfig {
            enabled: false,
            ..ScheduledJobConfig::default()
        },
    );
    let wt = Arc::new(RatchetWorktree::new("shrink-off", &[])?);
    let (svc, _host, _lanes) = demo_service_with(cfg, wt)?;
    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert!(reports.iter().all(|r| r.job != "shrink"), "{reports:?}");
    Ok(())
}

fn setup_shrink_branch(name: &str) -> Result<(PathBuf, PathBuf)> {
    let root = std::env::temp_dir().join(format!("drv-shrink-{name}-{}", std::process::id()));
    let head = root.join("issue-7");
    init_git_repo(
        &head,
        &[
            ("Cargo.toml", "[package]\nname = \"demo\"\n"),
            ("src/lib.rs", "pub fn a() {}\npub fn b() {}\npub fn c() {}\n"),
        ],
    )?;
    sh(
        &head,
        "git checkout -qb drover/issue-7 && \
         printf 'pub fn a() {}\\npub fn b() {}\\npub fn c() {}\\npub fn d() {}\\npub fn e() {}\\n' > src/lib.rs && \
         git add -A && git -c user.email=t@t -c user.name=t commit -qm grow",
    )?;
    Ok((root, head))
}

/// `guard = "run"` on built-in `shrink` recipes skips unrelated feature PRs; any slip is flagged on the next weekly
/// run.
#[test]
fn shrink_guard_run_skips_feature_prs_and_flags_next_run_slip() -> Result<()> {
    use crate::ratchet::check::{self, Pr};
    use crate::ratchet::lab::GitLab;

    let (root, head) = setup_shrink_branch("feat")?;
    let store = crate::db::Store::open_memory()?;
    let mut lab = GitLab::new(&head, "staging", 1, 5);
    let feature_pr = Pr {
        repo: "demo",
        issue: 99,
        head_sha: "grow1",
        body: "Fixes #99",
    };
    let out = check::run(&store, &feature_pr, Some(&mut lab), "test")?;
    assert!(out.ok(), "{out:?}");
    assert!(
        !out.rows.iter().any(|r| r.row.job == "shrink"),
        "shrink (guard = \"run\") must not gate feature PRs: {out:?}"
    );

    let host = crate::ratchet::lab::host_name();
    let sample = |v| {
        [store::Measured {
            metric: "src-lines-rust".into(),
            unit: "lines".into(),
            better: crate::ratchet::recipe::Better::Lower,
            value: v,
            band_pct: 0.0,
        }]
    };
    store::record_run(&store, "demo", "shrink", "base1", &host, &sample(2.0), "test")?;
    let next = store::record_run(&store, "demo", "shrink", "feat1", &host, &sample(4.0), "test")?;
    assert_eq!(next.first().map(|(_, s, _)| s), Some(&store::Step::Slip));

    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

/// `shrink`'s own PRs refuse regressions (`RATCHET_WORSE`) while accepting cuts and moving the held count on merge.
#[test]
fn shrink_pr_blocks_regressions_and_moves_held_on_cuts() -> Result<()> {
    use crate::ratchet::check::{self, Pr};
    use crate::ratchet::lab::GitLab;

    let (root, head) = setup_shrink_branch("own")?;
    let store = crate::db::Store::open_memory()?;
    let mut lab = GitLab::new(&head, "staging", 1, 5);
    store::record_job_issue(&store, "demo", "shrink", 7, Some("refactor"), "test")?;

    let shrink_pr = Pr {
        repo: "demo",
        issue: 7,
        head_sha: "grow1",
        body: "Fixes #7\n\n## Biggest idea\nWhole goal: not possible:\n```\nx\n```\n```\ny\n```\n",
    };
    let worse = check::run(&store, &shrink_pr, Some(&mut lab), "test")?;
    assert!(worse.ran && !worse.ok(), "{worse:?}");
    assert!(
        worse
            .report()
            .contains("REFUSED RATCHET_WORSE: src-lines-rust 3 → 5 lines"),
        "{}",
        worse.report()
    );

    sh(
        &head,
        "printf 'pub fn a() {}\\n' > src/lib.rs && \
         git add -A && git -c user.email=t@t -c user.name=t commit -qm shrink",
    )?;
    let cut_pr = Pr {
        head_sha: "cut1",
        ..shrink_pr
    };
    let better = check::run(&store, &cut_pr, Some(&mut lab), "test")?;
    assert!(better.ran && better.ok(), "{better:?}");
    let moved = store::on_merge(&store, "demo", 7, 70, "cut1", cut_pr.body, "test")?;
    assert_eq!(moved, ["src-lines-rust"]);
    assert_eq!(
        store::held(&store, "demo", "shrink", "src-lines-rust")?.map(|h| h.value),
        Some(1.0)
    );

    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

/// `drover ratchet file --kind removal` enforces `RATCHET_LANE` so only open `shrink` job issues may file removals.
#[test]
fn shrink_removal_enforces_ratchet_lane() -> Result<()> {
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), Arc::new(DummyWorktree { checks_ok: true }))?;
    let speed_issue = host.create_issue("speed-app: demo week of 2026-12-14", "", &[])?;
    svc.queue_add("demo", speed_issue.number, "test")?;
    svc.with_store(|s| store::record_job_issue(s, "demo", "speed-app", speed_issue.number, Some("perf"), "test"))?;

    let wrong_job = file::file_removal(&svc, "demo", speed_issue.number, "remove flag", "evidence", "test")
        .err()
        .map_or_default(|e| format!("{e:#}"));
    assert!(wrong_job.contains("RATCHET_LANE"), "{wrong_job}");

    let not_ratchet = file::file_removal(&svc, "demo", 999, "remove flag", "evidence", "test")
        .err()
        .map_or_default(|e| format!("{e:#}"));
    assert!(not_ratchet.contains("RATCHET_LANE"), "{not_ratchet}");
    Ok(())
}

/// `drover ratchet file --kind removal` files an unqueued `proposal:` issue with owner ask `[queue it] [keep it]` and
/// queues or closes the proposal when the owner answers.
#[test]
fn shrink_removal_files_unqueued_proposal_and_acts_on_owner_answer() -> Result<()> {
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), Arc::new(DummyWorktree { checks_ok: true }))?;
    let shrink_issue = host.create_issue("shrink: demo week of 2026-12-14", "", &[])?;
    svc.queue_add("demo", shrink_issue.number, "test")?;
    svc.with_store(|s| store::record_job_issue(s, "demo", "shrink", shrink_issue.number, Some("refactor"), "test"))?;

    let first = file::file_removal(
        &svc,
        "demo",
        shrink_issue.number,
        "remove legacy phone view",
        "No callers in repo or live config.",
        "test",
    )?;
    assert_eq!(first.title, "proposal: remove legacy phone view");
    assert!(!svc
        .queue_list(Some("demo"), false)?
        .iter()
        .any(|e| e.issue == first.issue));
    assert_eq!(host.get_issue(first.issue)?.labels, ["proposal", "shrink"]);
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .find(|a| a.id == first.ask_id)
        .ok_or_else(|| anyhow!("missing removal ask"))?;
    assert_eq!(ask.options, ["queue it", "keep it"]);
    assert!(events(&svc, "ratchet-filed")?
        .iter()
        .any(|e| e["kind"] == "removal" && e["issue"] == first.issue));

    svc.answer_ask(&first.ask_id, "queue it", "owner")?;
    assert!(svc
        .queue_list(Some("demo"), false)?
        .iter()
        .any(|e| e.issue == first.issue));

    let second = file::file_removal(
        &svc,
        "demo",
        shrink_issue.number,
        "proposal: remove old export",
        "Zero usage.",
        "test",
    )?;
    assert_eq!(second.title, "proposal: remove old export");
    svc.answer_ask(&second.ask_id, "keep it", "owner")?;
    assert_eq!(host.get_issue(second.issue)?.state, "closed");
    assert!(!svc
        .queue_list(Some("demo"), false)?
        .iter()
        .any(|e| e.issue == second.issue));
    Ok(())
}

/// Built-in `speed-app` and `speed-build` run weekly on a default repo without any `[repo.<r>.job.*]` config,
/// carry their built-in prompts and `playbook:perf` labels, and respect `enabled = false`.
#[test]
fn builtin_speed_app_and_speed_build_run_by_default_and_honor_disable() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("builtins", &[])?);
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let app_dir = wt.root.join("job-speed-app/.drover/ratchet");
    let build_dir = wt.root.join("job-speed-build/.drover/ratchet");
    std::fs::create_dir_all(&app_dir)?;
    std::fs::create_dir_all(&build_dir)?;
    std::fs::write(app_dir.join("speed-app.toml"), SPEED)?;
    std::fs::write(build_dir.join("speed-build.toml"), SPEED_BUILD)?;

    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert!(
        reports.iter().any(|r| r.job == "speed-app" && r.status == "filed"),
        "{reports:?}"
    );
    assert!(
        reports.iter().any(|r| r.job == "speed-build" && r.status == "filed"),
        "{reports:?}"
    );
    let issues = host.list_issues(false)?;
    let app_issue = issues
        .iter()
        .find(|i| i.title.starts_with("speed-app: demo week of "))
        .ok_or_else(|| anyhow!("missing speed-app issue: {issues:?}"))?;
    let build_issue = issues
        .iter()
        .find(|i| i.title.starts_with("speed-build: demo week of "))
        .ok_or_else(|| anyhow!("missing speed-build issue: {issues:?}"))?;
    assert_eq!(app_issue.labels, ["ratchet", "playbook:perf"]);
    assert_eq!(build_issue.labels, ["ratchet", "playbook:perf"]);
    assert!(app_issue.body.contains("# Role: `speed-app`"), "{}", app_issue.body);
    assert!(
        build_issue.body.contains("# Role: `speed-build`"),
        "{}",
        build_issue.body
    );

    // Turning `speed-build` off skips it completely while `speed-app` still runs.
    let mut cfg = RepoConfig::default();
    cfg.job.insert(
        "speed-build".into(),
        ScheduledJobConfig {
            enabled: false,
            ..ScheduledJobConfig::default()
        },
    );
    let wt_off = Arc::new(RatchetWorktree::new("builtins-off", &[])?);
    let (svc_off, _host_off, _lanes_off) = demo_service_with(cfg, wt_off)?;
    let rep_off = svc_off.run_due_jobs(true, Some("demo"), "test")?;
    assert!(rep_off.iter().all(|r| r.job != "speed-build"), "{rep_off:?}");
    assert!(rep_off.iter().any(|r| r.job == "speed-app"), "{rep_off:?}");
    Ok(())
}

/// `speed-build` PR A/B interleaved measurement rejects regressions past the 5% noise band and records `ratchet-row`.
#[test]
fn speed_build_pr_ab_rejects_regression_past_noise_band_and_records_ratchet_row() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("build-worse", &[("build-rust-ms", 100.0, 115.0)])?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let tail = run_worse_job_pr(&svc, &host, &lanes, "speed-build")?;
    assert!(
        tail.contains("REFUSED RATCHET_WORSE: build-rust-ms 100 → 115 ms"),
        "{tail}"
    );
    let rows = events(&svc, "ratchet-row")?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows.first().and_then(|r| r["job"].as_str()), Some("speed-build"));
    assert_eq!(rows.first().and_then(|r| r["metric"].as_str()), Some("build-rust-ms"));
    Ok(())
}

const BROKEN_SPEED: &str =
    "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"false\"\nruns = 1\nnoise_pct = 0\n";

/// Finding #1: a ratchet job that errors backs off briefly (1h, doubling on consecutive errors up to 1d) so it
/// does not hammer every 15-minute tick yet retries automatically without stalling for a full week; `force = true`
/// still retries immediately, and a completed run still waits out its full weekly interval.
#[test]
fn a_failing_ratchet_job_backs_off_briefly_then_retries_without_waiting_a_week() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("err-backoff", &[])?);
    let (svc, host, _lanes) = demo_service_with(speed_app_only_repo_cfg(), wt.clone())?;
    let recipe_path = wt.root.join("job-speed-app/.drover/ratchet/speed-app.toml");
    std::fs::create_dir_all(wt.root.join("job-speed-app/.drover/ratchet"))?;
    std::fs::write(&recipe_path, BROKEN_SPEED)?;

    let run = |force: bool| svc.run_due_jobs(force, Some("demo"), "test");
    assert!(run(false)?.iter().any(|r| r.job == "speed-app" && r.status == "error"));
    // Immediate tick and 30m later remain backed off.
    assert!(run(false)?.iter().all(|r| r.job != "speed-app"));
    svc.with_store(|s| s.shift_event_timestamps_for_test(-1_800))?;
    assert!(run(false)?.iter().all(|r| r.job != "speed-app"));

    // Past the 1h initial backoff (well short of a week), it retries automatically.
    svc.with_store(|s| s.shift_event_timestamps_for_test(-1_860))?;
    assert!(run(false)?.iter().any(|r| r.job == "speed-app" && r.status == "error"));

    // Second consecutive error doubles backoff to 2h; fixing the recipe recovers once 2h elapses.
    svc.with_store(|s| s.shift_event_timestamps_for_test(-3_600))?;
    assert!(run(false)?.iter().all(|r| r.job != "speed-app"));
    std::fs::write(&recipe_path, SPEED)?;
    svc.with_store(|s| s.shift_event_timestamps_for_test(-3_660))?;
    assert!(run(false)?.iter().any(|r| r.job == "speed-app" && r.status == "filed"));

    // A completed run keeps its full weekly interval even if a manual `--force` run later errors.
    for issue in host.list_issues(false)? {
        svc.queue_remove("demo", issue.number, "test")?;
    }
    std::fs::write(&recipe_path, BROKEN_SPEED)?;
    assert!(run(true)?.iter().any(|r| r.job == "speed-app" && r.status == "error"));
    svc.with_store(|s| s.shift_event_timestamps_for_test(-7_200))?;
    assert!(run(false)?.iter().all(|r| r.job != "speed-app"));
    Ok(())
}

struct GatedRatchetWorktree {
    inner: RatchetWorktree,
    entered: (std::sync::Mutex<bool>, std::sync::Condvar),
    release: (std::sync::Mutex<bool>, std::sync::Condvar),
    finished: (std::sync::Mutex<bool>, std::sync::Condvar),
}

impl GatedRatchetWorktree {
    fn signal(pair: &(std::sync::Mutex<bool>, std::sync::Condvar)) {
        if let Ok(mut g) = pair.0.lock() {
            *g = true;
            pair.1.notify_all();
        }
    }

    fn wait(pair: &(std::sync::Mutex<bool>, std::sync::Condvar)) {
        if let Ok(mut g) = pair.0.lock() {
            while !*g {
                g = pair.1.wait(g).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }
}

impl WorktreeManager for GatedRatchetWorktree {
    fn prepare(&self, r: &str, c: &RepoConfig, i: u64, b: &str) -> Result<PathBuf> {
        self.inner.prepare(r, c, i, b)
    }
    fn run_checks(&self, d: &Path, c: &str, e: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.inner.run_checks(d, c, e)
    }
    fn prepare_job(&self, r: &str, c: &RepoConfig, job: &str) -> Result<PathBuf> {
        if job == "speed-app" {
            Self::signal(&self.entered);
            Self::wait(&self.release);
            let dir = self.inner.prepare_job(r, c, job)?;
            Self::signal(&self.finished);
            return Ok(dir);
        }
        self.inner.prepare_job(r, c, job)
    }
}

/// Finding #2: `run_due_non_ratchet_jobs` never blocks on ratchet jobs, and `run_due_jobs_nonblocking` returns
/// immediately with `queued` reports while a serialized background thread executes the ratchet run.
#[test]
fn run_due_jobs_nonblocking_returns_while_ratchet_runs_in_background() -> Result<()> {
    use std::sync::{Condvar, Mutex};

    let wt = Arc::new(GatedRatchetWorktree {
        inner: RatchetWorktree::new("nonblocking", &[])?,
        entered: (Mutex::new(false), Condvar::new()),
        release: (Mutex::new(false), Condvar::new()),
        finished: (Mutex::new(false), Condvar::new()),
    });
    let mut cfg = RepoConfig::default();
    cfg.job.insert(
        "speed-build".into(),
        ScheduledJobConfig {
            enabled: false,
            ..ScheduledJobConfig::default()
        },
    );
    let (svc, _host, _lanes) = demo_service_with(cfg, wt.clone())?;
    let svc = Arc::new(svc);

    // Non-ratchet pass must not touch `speed-app` at all (would deadlock on the gate if it did).
    let fast = svc.run_due_non_ratchet_jobs(true, Some("demo"), "daemon")?;
    assert!(fast.iter().all(|r| r.job != "speed-app"), "{fast:?}");

    // Non-blocking call returns immediately with `status = "queued"` while the gate is still closed.
    let reports = svc.run_due_jobs_nonblocking(true, Some("demo"), "http")?;
    assert!(
        reports.iter().any(|r| r.job == "speed-app" && r.status == "queued"),
        "{reports:?}"
    );

    // Wait for the background worker to reach `prepare_job("speed-app")`, release it, and wait for completion.
    GatedRatchetWorktree::wait(&wt.entered);
    GatedRatchetWorktree::signal(&wt.release);
    GatedRatchetWorktree::wait(&wt.finished);
    let _ = svc.run_due_ratchet_jobs(false, Some("demo"), "test")?;
    assert!(
        !events(&svc, "job-speed-app")?.is_empty(),
        "background ratchet worker must record job-speed-app event"
    );
    Ok(())
}

/// Finding #4: `{drover}` installed under a path with spaces/quotes executes cleanly under `ShellRunner` (`sh -c`)
/// whether a recipe writes `{drover}` unquoted, double-quoted (`"{drover}"`), single-quoted (`'{drover}'`), or
/// inside a larger double-quoted string.
#[test]
fn shell_runner_executes_quoted_drover_path_with_spaces() -> Result<()> {
    use crate::ratchet::lab::ShellRunner;
    use crate::ratchet::measure::{self, Runner};
    use crate::ratchet::recipe;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("drv's space path-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    let bin = dir.join("drover");
    std::fs::write(&bin, "#!/bin/sh\necho 42\n")?;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
    let bin_str = bin.display().to_string();

    for measure_toml in [
        "{drover} bench status",
        r#"\"{drover}\" bench status"#,
        "'{drover}' bench status",
        r#"sh -c \"exec \\\"{drover}\\\" bench status\""#,
        r#"test \"bin={drover}\" != \"\" && \"{drover}\" bench status"#,
    ] {
        let toml_text = format!(
            "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"{measure_toml}\"\nruns = 1\nnoise_pct = 0\n"
        );
        let parsed = recipe::parse(&toml_text, "test.toml")?;
        let m = parsed
            .metrics
            .first()
            .ok_or_else(|| anyhow!("missing parsed metric for {measure_toml}"))?;
        let cmd = measure::command(m, &bin_str);
        let out = ShellRunner::default().run(&dir, &cmd, 10)?;
        assert_eq!(out.trim(), "42", "measure={measure_toml} cmd={cmd}");
    }
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

/// Finding #6: configuring a custom `cmd` on built-in ratchet job names (`speed-app`, `speed-build`, `shrink`) is
/// refused at config validation time and in the ratchet runner so the custom `cmd` is never silently ignored.
#[test]
fn config_and_runner_refuse_custom_cmd_on_builtin_ratchet_job_names() -> Result<()> {
    for job in ["speed-app", "speed-build", "shrink", "bug-tests", "invariants"] {
        let dir = std::env::temp_dir().join(format!("drv-builtin-cmd-{job}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let cfg_path = dir.join("drover.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "[repo.demo]\nprovider = \"forgejo\"\nslug = \"org/demo\"\n[repo.demo.job.{job}]\ncmd = \"echo hi\"\n"
            ),
        )?;
        let err = crate::config::Config::load(&cfg_path);
        drop(std::fs::remove_dir_all(&dir));
        assert!(
            err.is_err_and(|e| e.to_string().contains(job) && e.to_string().contains("cmd")),
            "expected Config::load to refuse `cmd` on built-in ratchet job `{job}`"
        );
    }

    // Even if a config bypasses `Config::load`, the ratchet job runner refuses `cmd` instead of ignoring it.
    let wt = Arc::new(RatchetWorktree::new("builtin-cmd-run", &[])?);
    let mut cfg = RepoConfig::default();
    cfg.job.insert(
        "speed-build".into(),
        ScheduledJobConfig {
            cmd: Some("echo hi".into()),
            ..ScheduledJobConfig::default()
        },
    );
    let (svc, _host, _lanes) = demo_service_with(cfg, wt)?;
    let reports = svc.run_due_ratchet_jobs(true, Some("demo"), "test")?;
    let rep = reports
        .iter()
        .find(|r| r.job == "speed-build")
        .ok_or_else(|| anyhow!("missing speed-build report: {reports:?}"))?;
    assert_eq!(rep.status, "error", "{rep:?}");
    assert!(rep.detail.contains("cannot run a custom `cmd`"), "{rep:?}");
    Ok(())
}

struct CountingRatchetWorktree {
    inner: RatchetWorktree,
    speed_app_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl WorktreeManager for CountingRatchetWorktree {
    fn prepare(&self, r: &str, c: &RepoConfig, i: u64, b: &str) -> Result<PathBuf> {
        self.inner.prepare(r, c, i, b)
    }
    fn run_checks(&self, d: &Path, c: &str, e: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.inner.run_checks(d, c, e)
    }
    fn prepare_job(&self, r: &str, c: &RepoConfig, job: &str) -> Result<PathBuf> {
        if job == "speed-app" {
            self.speed_app_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.prepare_job(r, c, job)
    }
}

struct SharedRatchetFixture {
    state_dir: PathBuf,
    host: crate::host::fake::FakeHost,
    daemon_wt: Arc<GatedRatchetWorktree>,
    cli_wt: Arc<CountingRatchetWorktree>,
    cli_calls: Arc<std::sync::atomic::AtomicUsize>,
    svc_daemon: Arc<DroverService>,
    svc_cli: Arc<DroverService>,
}

fn shared_ratchet_config(db_path: PathBuf) -> crate::config::Config {
    let mut repo_cfg = RepoConfig {
        provider: crate::config::ProviderKind::Forgejo,
        slug: "example/demo".into(),
        check_cmd: Some("cargo test".into()),
        ..RepoConfig::default()
    };
    for disabled in [
        "speed-build",
        "shrink",
        "bug-tests",
        "invariants",
        "rethink",
        "hotspots",
        "setup",
    ] {
        repo_cfg.job.insert(
            disabled.into(),
            ScheduledJobConfig {
                enabled: false,
                ..ScheduledJobConfig::default()
            },
        );
    }
    crate::config::Config {
        state_db: db_path,
        repo: [("demo".to_string(), repo_cfg)].into_iter().collect(),
        ..crate::config::Config::default()
    }
}

impl SharedRatchetFixture {
    fn new(name: &str) -> Result<Self> {
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Condvar, Mutex};

        let state_dir = std::env::temp_dir().join(format!("drv-ratchet-lock-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&state_dir));
        std::fs::create_dir_all(&state_dir)?;
        let db_path = state_dir.join("drover.db");
        let cfg = shared_ratchet_config(db_path.clone());
        let host = crate::host::fake::FakeHost::new();
        let daemon_wt = Arc::new(GatedRatchetWorktree {
            inner: RatchetWorktree::new(&format!("{name}-daemon"), &[])?,
            entered: (Mutex::new(false), Condvar::new()),
            release: (Mutex::new(false), Condvar::new()),
            finished: (Mutex::new(false), Condvar::new()),
        });
        let cli_calls = Arc::new(AtomicUsize::new(0));
        let cli_wt = Arc::new(CountingRatchetWorktree {
            inner: RatchetWorktree::new(&format!("{name}-cli"), &[])?,
            speed_app_calls: Arc::clone(&cli_calls),
        });
        for root in [&daemon_wt.inner.root, &cli_wt.inner.root] {
            let app_dir = root.join("job-speed-app/.drover/ratchet");
            std::fs::create_dir_all(&app_dir)?;
            std::fs::write(app_dir.join("speed-app.toml"), SPEED)?;
        }
        let open_svc = |wt: Arc<dyn WorktreeManager>| -> Result<Arc<DroverService>> {
            let h = host.clone();
            Ok(Arc::new(DroverService::with_components(
                cfg.clone(),
                crate::db::Store::open(&db_path)?,
                Arc::new(crate::shed::FakeLaneRunner::new()),
                wt,
                Arc::new(move |_| Ok(Box::new(h.clone()))),
            )))
        };
        let svc_daemon = open_svc(daemon_wt.clone())?;
        let svc_cli = open_svc(cli_wt.clone())?;
        Ok(Self {
            state_dir,
            host,
            daemon_wt,
            cli_wt,
            cli_calls,
            svc_daemon,
            svc_cli,
        })
    }
}

impl Drop for SharedRatchetFixture {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.daemon_wt.inner.root));
        drop(std::fs::remove_dir_all(&self.cli_wt.inner.root));
        drop(std::fs::remove_dir_all(&self.state_dir));
    }
}

/// Two separate `DroverService` instances sharing one on-disk `state_db` (e.g. `drover serve` and CLI
/// `drover jobs run`) share the advisory `ratchet.lock` file:
/// - `run_due_ratchet_jobs_if_idle` (daemon) skips immediately without blocking while the other service holds it.
/// - `run_due_jobs` (CLI) waits for the holder to finish, then reads the shared DB and skips instead of re-measuring
///   or filing a duplicate weekly issue.
#[test]
fn ratchet_file_lock_serializes_two_services_sharing_one_state_db() -> Result<()> {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let fx = SharedRatchetFixture::new("shared-db")?;
    let daemon_handle = {
        let svc = Arc::clone(&fx.svc_daemon);
        std::thread::spawn(move || svc.run_due_ratchet_jobs_if_idle(false, Some("demo"), "daemon"))
    };
    GatedRatchetWorktree::wait(&fx.daemon_wt.entered);

    // Non-blocking daemon tick on the second service skips immediately while `drover.ratchet.lock` is held.
    let skipped = fx
        .svc_cli
        .run_due_ratchet_jobs_if_idle(false, Some("demo"), "daemon-2")?;
    assert!(skipped.is_empty(), "daemon tick must skip: {skipped:?}");
    assert_eq!(fx.cli_calls.load(Ordering::SeqCst), 0);

    // Blocking CLI `drover jobs run` on the second service waits until the daemon releases the lock.
    let (cli_tx, cli_rx) = std::sync::mpsc::channel();
    let cli_handle = {
        let svc = Arc::clone(&fx.svc_cli);
        std::thread::spawn(move || {
            let res = svc.run_due_jobs(false, Some("demo"), "cli");
            cli_tx.send(()).ok();
            res
        })
    };
    assert!(cli_rx.recv_timeout(Duration::from_millis(30)).is_err());
    assert_eq!(fx.cli_calls.load(Ordering::SeqCst), 0);

    // Release the daemon; CLI then acquires the lock, reads `job-speed-app` from the shared DB, and does not re-run.
    GatedRatchetWorktree::signal(&fx.daemon_wt.release);
    let daemon_reports = daemon_handle
        .join()
        .map_err(|_| anyhow!("daemon ratchet thread panicked"))??;
    assert!(
        daemon_reports
            .iter()
            .any(|r| r.job == "speed-app" && r.status == "filed"),
        "{daemon_reports:?}"
    );
    cli_rx.recv_timeout(Duration::from_secs(10))?;
    let cli_reports = cli_handle.join().map_err(|_| anyhow!("cli jobs thread panicked"))??;
    assert!(cli_reports.iter().all(|r| r.job != "speed-app"), "{cli_reports:?}");
    assert_eq!(fx.cli_calls.load(Ordering::SeqCst), 0);

    let speed_issues: Vec<_> = fx
        .host
        .list_issues(false)?
        .into_iter()
        .filter(|i| i.title.starts_with("speed-app: "))
        .collect();
    assert_eq!(speed_issues.len(), 1, "must file weekly issue once: {speed_issues:?}");
    Ok(())
}

fn speed_app_only_repo_cfg() -> RepoConfig {
    let mut cfg = RepoConfig::default();
    for disabled in [
        "speed-build",
        "shrink",
        "bug-tests",
        "invariants",
        "rethink",
        "hotspots",
        "setup",
    ] {
        cfg.job.insert(
            disabled.into(),
            ScheduledJobConfig {
                enabled: false,
                ..ScheduledJobConfig::default()
            },
        );
    }
    cfg
}

fn write_speed_app_recipe(root: &Path) -> Result<()> {
    let app_dir = root.join("job-speed-app/.drover/ratchet");
    std::fs::create_dir_all(&app_dir)?;
    std::fs::write(app_dir.join("speed-app.toml"), SPEED)?;
    Ok(())
}

#[test]
fn ratchet_worker_deduplicates_active_and_pending_requests_across_actors_and_scopes() -> Result<()> {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    // Part 1: Calling `drover_jobs_run { force: true }` twice while the first is already active must NOT queue a
    // second identical pass (otherwise a multi-hour benchmark runs twice in a row).
    let wt_dup = Arc::new(GatedRatchetWorktree {
        inner: RatchetWorktree::new("worker-dedupe-active", &[])?,
        entered: (Mutex::new(false), Condvar::new()),
        release: (Mutex::new(false), Condvar::new()),
        finished: (Mutex::new(false), Condvar::new()),
    });
    write_speed_app_recipe(&wt_dup.inner.root)?;
    let (svc_dup, _host, _lanes) = demo_service_with(speed_app_only_repo_cfg(), wt_dup.clone())?;
    let svc_dup = Arc::new(svc_dup);

    let first = svc_dup.run_due_jobs_nonblocking(true, Some("demo"), "http")?;
    assert!(first.iter().any(|r| r.job == "speed-app" && r.status == "queued"));
    GatedRatchetWorktree::wait(&wt_dup.entered);

    // Same `(repo, force=true)` and weaker `(repo, force=false)` requests are covered by the active request.
    svc_dup.run_due_jobs_nonblocking(true, Some("demo"), "http")?;
    assert_eq!(svc_dup.ratchet_worker_snapshot(), (true, 0));
    svc_dup.run_due_jobs_nonblocking(true, Some("demo"), "mcp:alice")?;
    assert_eq!(svc_dup.ratchet_worker_snapshot(), (true, 0));
    svc_dup.run_due_jobs_nonblocking(false, Some("demo"), "mcp:bob")?;
    assert_eq!(svc_dup.ratchet_worker_snapshot(), (true, 0));

    GatedRatchetWorktree::signal(&wt_dup.release);
    assert!(svc_dup.wait_for_ratchet_worker(Duration::from_secs(10)));
    assert_eq!(svc_dup.ratchet_worker_snapshot(), (false, 0));
    assert_eq!(
        events(&svc_dup, "job-speed-app")?.len(),
        1,
        "duplicate requests while active must not run a second pass"
    );
    drop(std::fs::remove_dir_all(&wt_dup.inner.root));

    // Part 2: A stronger (`force=true`) or broader (`repo=None`) request arriving while a narrower pass is active
    // queues once and coalesces any subsequent duplicates in `pending`.
    let wt = Arc::new(GatedRatchetWorktree {
        inner: RatchetWorktree::new("worker-dedupe", &[])?,
        entered: (Mutex::new(false), Condvar::new()),
        release: (Mutex::new(false), Condvar::new()),
        finished: (Mutex::new(false), Condvar::new()),
    });
    write_speed_app_recipe(&wt.inner.root)?;
    let (svc, _host, _lanes) = demo_service_with(speed_app_only_repo_cfg(), wt.clone())?;
    let svc = Arc::new(svc);

    let first = svc.run_due_jobs_nonblocking(false, Some("demo"), "http")?;
    assert!(first.iter().any(|r| r.job == "speed-app" && r.status == "queued"));
    GatedRatchetWorktree::wait(&wt.entered);

    // Covered by active `(Some("demo"), false)`: stays at 0 pending.
    svc.run_due_jobs_nonblocking(false, Some("demo"), "http")?;
    assert_eq!(svc.ratchet_worker_snapshot(), (true, 0));
    svc.run_due_jobs_nonblocking(false, Some("demo"), "mcp:alice")?;
    assert_eq!(svc.ratchet_worker_snapshot(), (true, 0));
    // Stronger `force=true` queues once, then broader fleet-wide `None` coalesces it in place.
    svc.run_due_jobs_nonblocking(true, Some("demo"), "mcp:bob")?;
    assert_eq!(svc.ratchet_worker_snapshot(), (true, 1));
    svc.run_due_jobs_nonblocking(false, Some("demo"), "http")?;
    assert_eq!(svc.ratchet_worker_snapshot(), (true, 1));
    svc.run_due_jobs_nonblocking(true, None, "http")?;
    assert_eq!(svc.ratchet_worker_snapshot(), (true, 1));
    svc.run_due_jobs_nonblocking(false, Some("demo"), "mcp:carol")?;
    assert_eq!(svc.ratchet_worker_snapshot(), (true, 1));

    GatedRatchetWorktree::signal(&wt.release);
    assert!(svc.wait_for_ratchet_worker(Duration::from_secs(10)));
    assert_eq!(svc.ratchet_worker_snapshot(), (false, 0));
    // Initial pass + single coalesced stronger pending pass.
    assert_eq!(events(&svc, "job-speed-app")?.len(), 2);
    drop(std::fs::remove_dir_all(&wt.inner.root));
    Ok(())
}

struct PanickingRatchetWorktree {
    inner: RatchetWorktree,
    calls: std::sync::atomic::AtomicUsize,
    entered: (std::sync::Mutex<bool>, std::sync::Condvar),
    release: (std::sync::Mutex<bool>, std::sync::Condvar),
}

impl WorktreeManager for PanickingRatchetWorktree {
    fn prepare(&self, r: &str, c: &RepoConfig, i: u64, b: &str) -> Result<PathBuf> {
        self.inner.prepare(r, c, i, b)
    }
    fn run_checks(&self, d: &Path, c: &str, e: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.inner.run_checks(d, c, e)
    }
    fn prepare_job(&self, r: &str, c: &RepoConfig, job: &str) -> Result<PathBuf> {
        if job == "speed-app" && self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            GatedRatchetWorktree::signal(&self.entered);
            GatedRatchetWorktree::wait(&self.release);
            std::panic::panic_any("simulated benchmark panic");
        }
        self.inner.prepare_job(r, c, job)
    }
}

#[test]
fn ratchet_worker_recovers_after_panic_and_clears_running_and_poisoned_lock() -> Result<()> {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    let wt = Arc::new(PanickingRatchetWorktree {
        inner: RatchetWorktree::new("worker-panic", &[])?,
        calls: std::sync::atomic::AtomicUsize::new(0),
        entered: (Mutex::new(false), Condvar::new()),
        release: (Mutex::new(false), Condvar::new()),
    });
    write_speed_app_recipe(&wt.inner.root)?;
    let (svc, _host, _lanes) = demo_service_with(speed_app_only_repo_cfg(), wt.clone())?;
    let svc = Arc::new(svc);

    // Queue a stronger follow-up pass while the first (`force=false`) is about to panic: the panic poisons
    // `ratchet_run_lock`, yet the worker must log a `job-ratchet` error event, still drain the queued second pass
    // instead of stranding it in `pending`, and then clear `running`.
    let queued = svc.run_due_jobs_nonblocking(false, Some("demo"), "http")?;
    assert!(queued.iter().any(|r| r.job == "speed-app" && r.status == "queued"));
    GatedRatchetWorktree::wait(&wt.entered);
    svc.run_due_jobs_nonblocking(true, Some("demo"), "mcp:follow-up")?;
    assert_eq!(svc.ratchet_worker_snapshot(), (true, 1));
    GatedRatchetWorktree::signal(&wt.release);
    assert!(svc.wait_for_ratchet_worker(Duration::from_secs(10)));
    assert_eq!(svc.ratchet_worker_snapshot(), (false, 0));
    assert!(
        events(&svc, "job-speed-app")?.len() == 1,
        "queued follow-up pass must run after first pass panics"
    );
    let err_evs = events(&svc, "job-ratchet")?;
    assert!(
        err_evs.iter().any(|v| v["status"] == "error"
            && v["error"]
                .as_str()
                .is_some_and(|s| s.contains("simulated benchmark panic"))),
        "panic in background ratchet worker must record a job-ratchet error event: {err_evs:?}"
    );

    // Even an uncaught worker unwind clears `active_worker` via `RatchetWorkerGuard::drop`.
    svc.run_panicking_ratchet_worker_guard_for_test();
    assert_eq!(svc.ratchet_worker_snapshot(), (false, 0));

    // `run_due_ratchet_jobs_if_idle` recovers `TryLockError::Poisoned` instead of skipping forever.
    let daemon_reports = svc.run_due_ratchet_jobs_if_idle(true, Some("demo"), "daemon")?;
    assert!(
        daemon_reports.iter().any(|r| r.job == "speed-app"),
        "{daemon_reports:?}"
    );

    // A subsequent background call still spawns a fresh worker and completes cleanly.
    let again = svc.run_due_jobs_nonblocking(true, Some("demo"), "http")?;
    assert!(again.iter().any(|r| r.job == "speed-app" && r.status == "queued"));
    assert!(svc.wait_for_ratchet_worker(Duration::from_secs(10)));
    assert_eq!(svc.ratchet_worker_snapshot(), (false, 0));
    drop(std::fs::remove_dir_all(&wt.inner.root));
    Ok(())
}

#[test]
fn ratchet_worker_records_error_event_when_background_run_fails() -> Result<()> {
    use std::time::Duration;

    let wt = Arc::new(RatchetWorktree::new("worker-bg-err", &[])?);
    write_speed_app_recipe(&wt.root)?;
    let blocker_file = wt.root.join("not-a-dir");
    std::fs::write(&blocker_file, "x")?;
    let (svc, _host, _lanes) = demo_service_with(speed_app_only_repo_cfg(), wt.clone())?;
    let svc = Arc::new(svc.with_ratchet_lock_for_test(Some(blocker_file.join("drover.ratchet.lock"))));

    let queued = svc.run_due_jobs_nonblocking(true, Some("demo"), "http")?;
    assert!(queued.iter().any(|r| r.job == "speed-app" && r.status == "queued"));
    assert!(svc.wait_for_ratchet_worker(Duration::from_secs(10)));

    let err_evs = events(&svc, "job-ratchet")?;
    assert!(
        err_evs.iter().any(|v| v["status"] == "error"),
        "background ratchet lock failure must record a job-ratchet error event: {err_evs:?}"
    );
    drop(std::fs::remove_dir_all(&wt.root));
    Ok(())
}

#[test]
fn run_due_ratchet_jobs_notifying_invokes_callback_when_locked_and_skips_when_none_due() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let fx = SharedRatchetFixture::new("wait-callback")?;
    let daemon_handle = {
        let svc = Arc::clone(&fx.svc_daemon);
        std::thread::spawn(move || svc.run_due_ratchet_jobs_if_idle(false, Some("demo"), "daemon"))
    };
    GatedRatchetWorktree::wait(&fx.daemon_wt.entered);

    // While `drover.ratchet.lock` is held and `speed-app` is still due, `on_wait` fires before blocking.
    let wait_calls = Arc::new(AtomicUsize::new(0));
    let (wait_tx, wait_rx) = std::sync::mpsc::channel();
    let cli_handle = {
        let svc = Arc::clone(&fx.svc_cli);
        let calls = Arc::clone(&wait_calls);
        std::thread::spawn(move || {
            svc.run_due_ratchet_jobs_notifying(false, Some("demo"), "cli", || {
                calls.fetch_add(1, Ordering::SeqCst);
                wait_tx.send(()).ok();
            })
        })
    };
    wait_rx.recv_timeout(Duration::from_secs(5))?;
    assert_eq!(wait_calls.load(Ordering::SeqCst), 1);

    GatedRatchetWorktree::signal(&fx.daemon_wt.release);
    daemon_handle.join().map_err(|_| anyhow!("daemon thread panicked"))??;
    let cli_reports = cli_handle.join().map_err(|_| anyhow!("cli thread panicked"))??;
    assert!(cli_reports.is_empty(), "daemon already completed it: {cli_reports:?}");

    // Now that `speed-app` is no longer due, a non-forced call must return immediately without waiting on a
    // forced daemon pass holding the lock (and without firing `on_wait`).
    let fx2 = SharedRatchetFixture::new("skip-callback")?;
    // First complete `speed-app` on `svc_cli` so it is not due, then dequeue the filed issue so a forced daemon pass
    // enters `prepare_job` and holds `drover.ratchet.lock`.
    let done = fx2.svc_cli.run_due_ratchet_jobs(false, Some("demo"), "cli")?;
    assert!(done.iter().any(|r| r.job == "speed-app" && r.status == "filed"));
    for issue in fx2.host.list_issues(false)? {
        fx2.svc_cli.queue_remove("demo", issue.number, "test")?;
    }
    let forced_daemon = {
        let svc = Arc::clone(&fx2.svc_daemon);
        std::thread::spawn(move || svc.run_due_ratchet_jobs_if_idle(true, Some("demo"), "daemon"))
    };
    GatedRatchetWorktree::wait(&fx2.daemon_wt.entered);

    let skipped_wait = AtomicUsize::new(0);
    let skipped = fx2
        .svc_cli
        .run_due_ratchet_jobs_notifying(false, Some("demo"), "cli", || {
            skipped_wait.fetch_add(1, Ordering::SeqCst);
        })?;
    assert!(skipped.is_empty());
    assert_eq!(
        skipped_wait.load(Ordering::SeqCst),
        0,
        "must not block or fire on_wait when no ratchet jobs are due"
    );

    GatedRatchetWorktree::signal(&fx2.daemon_wt.release);
    forced_daemon
        .join()
        .map_err(|_| anyhow!("forced daemon thread panicked"))??;
    Ok(())
}

#[test]
fn ratchet_worker_spawn_failure_does_not_strand_pending_or_report_queued() -> Result<()> {
    use std::time::Duration;

    let wt = Arc::new(RatchetWorktree::new("worker-spawn-err", &[])?);
    write_speed_app_recipe(&wt.root)?;
    let (svc, _host, _lanes) = demo_service_with(speed_app_only_repo_cfg(), wt.clone())?;
    let svc = Arc::new(svc);

    let reports =
        svc.run_due_jobs_nonblocking_with(true, Some("demo"), "http", crate::ops::list_due_ratchet_jobs, |_, _| {
            Err(std::io::Error::other("simulated thread spawn error"))
        })?;
    let rep = reports
        .iter()
        .find(|r| r.job == "speed-app")
        .ok_or_else(|| anyhow!("missing speed-app report: {reports:?}"))?;
    assert_eq!(rep.status, "error", "{rep:?}");
    assert!(
        rep.detail.contains("failed to start background ratchet runner"),
        "{rep:?}"
    );
    assert_eq!(svc.ratchet_worker_snapshot(), (false, 0));

    // A later normal call still spawns and runs cleanly.
    let ok_reports = svc.run_due_jobs_nonblocking(true, Some("demo"), "http")?;
    assert!(ok_reports.iter().any(|r| r.job == "speed-app" && r.status == "queued"));
    assert!(svc.wait_for_ratchet_worker(Duration::from_secs(10)));
    assert_eq!(events(&svc, "job-speed-app")?.len(), 1);
    drop(std::fs::remove_dir_all(&wt.root));
    Ok(())
}

#[test]
fn run_due_jobs_nonblocking_preserves_non_ratchet_reports_when_listing_ratchet_fails() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("list-due-err", &[])?);
    let mut cfg = speed_app_only_repo_cfg();
    cfg.job.insert(
        "ping".into(),
        ScheduledJobConfig {
            cmd: Some("echo ok".into()),
            ..ScheduledJobConfig::default()
        },
    );
    let (svc, _host, _lanes) = demo_service_with(cfg, wt.clone())?;
    let svc = Arc::new(svc);

    let reports = svc.run_due_jobs_nonblocking_with(
        true,
        Some("demo"),
        "http",
        |_, _, _| Err(anyhow!("simulated store error")),
        |_, _| Ok(()),
    )?;
    assert!(
        reports.iter().any(|r| r.job == "ping" && r.status == "pass"),
        "non-ratchet job report must be preserved: {reports:?}"
    );
    assert!(
        reports
            .iter()
            .any(|r| r.job == "ratchet" && r.status == "error" && r.detail.contains("simulated store error")),
        "expected ratchet error report: {reports:?}"
    );
    drop(std::fs::remove_dir_all(&wt.root));
    Ok(())
}
