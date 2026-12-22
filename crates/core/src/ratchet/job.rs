//! A ratchet job's weekly run (`ratchet = true` on a `[repo.<r>.job.<name>]`), `drover ratchet ls` and
//! `drover ratchet measure`.
//!
//! The run resolves the recipe at the integration head first; no recipe is a quiet skip (`job-skipped`, nothing
//! filed). Otherwise it measures the head, seeds or slips each held value, and files one issue for the week,
//! queued at the end with the job's prompt behind the shared ratchet head.

use super::lab::{drover_exe, head_sha, host_name, ShellRunner};
use super::measure::{band_pct, median, sample, sample_network, Runner};
use super::prompt::HEAD;
use super::recipe::{resolve, Better, Dir, Resolved};
use super::share::Goal;
use super::store::{self, Measured, Step};
use crate::config::{Playbook, RepoConfig, ScheduledJobConfig};
use crate::har::{self, BudgetBreach, HarFinding};
use crate::host::civil_date;
use crate::service::DroverService;
use anyhow::{anyhow, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Default run interval for built-in weekly ratchet jobs: 7 days.
pub(crate) const INTERVAL_SECS: u64 = 7 * 86_400;

/// Built-in job name for runtime speed and memory ratchets (S4).
pub(crate) const SPEED_APP: &str = "speed-app";
/// Built-in job name for build and test wall-clock ratchets (S5).
pub(crate) const SPEED_BUILD: &str = "speed-build";
/// Built-in job name for weekly non-test source-line shrink ratchets (S6, absorbs `prune`).
pub(crate) const SHRINK: &str = "shrink";
/// Built-in job name for weekly bug-test & mutation-survivor ratchets (S7).
pub(crate) const BUG_TESTS: &str = "bug-tests";
/// Built-in job name for weekly formal invariants & property-test ratchets (S8).
pub(crate) const INVARIANTS: &str = "invariants";

/// Specification of one built-in weekly ratchet job.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BuiltinJob {
    pub name: &'static str,
    pub interval_secs: u64,
    pub playbook: Option<Playbook>,
    pub prompt: &'static str,
}

/// Built-in weekly ratchet jobs enabled by default on every repo (overridable key by key under
/// `[repo.<r>.job.<name>]`; `enabled = false` switches one off).
pub(crate) const BUILTIN_JOBS: &[BuiltinJob] = &[
    BuiltinJob {
        name: SPEED_APP,
        interval_secs: INTERVAL_SECS,
        playbook: Some(Playbook::Perf),
        prompt: include_str!("../../../../roles/speed-app.md"),
    },
    BuiltinJob {
        name: SPEED_BUILD,
        interval_secs: INTERVAL_SECS,
        playbook: Some(Playbook::Perf),
        prompt: include_str!("../../../../roles/speed-build.md"),
    },
    BuiltinJob {
        name: SHRINK,
        interval_secs: INTERVAL_SECS,
        playbook: Some(Playbook::Refactor),
        prompt: include_str!("../../../../roles/shrink.md"),
    },
    BuiltinJob {
        name: BUG_TESTS,
        interval_secs: INTERVAL_SECS,
        playbook: None,
        prompt: include_str!("../../../../roles/bug-tests.md"),
    },
    BuiltinJob {
        name: INVARIANTS,
        interval_secs: INTERVAL_SECS,
        playbook: None,
        prompt: include_str!("../../../../roles/invariants.md"),
    },
];

/// Whether `name` is one of the built-in ratchet jobs.
#[must_use]
pub(crate) fn is_builtin(name: &str) -> bool {
    BUILTIN_JOBS.iter().any(|b| b.name == name)
}

/// Effective configuration of built-in ratchet job `spec` on `rcfg`: weekly and on by default, overridden key by
/// key by `[repo.<r>.job.<name>]`.
#[must_use]
pub(crate) fn builtin_config(rcfg: &RepoConfig, spec: &BuiltinJob) -> ScheduledJobConfig {
    let mut job = rcfg.job.get(spec.name).cloned().unwrap_or_default();
    job.kind = "ratchet".into();
    job.ratchet = true;
    job.interval_secs = job.interval_secs.or(Some(spec.interval_secs));
    job.playbook = job.playbook.or(spec.playbook);
    job.prompt = job.prompt.or_else(|| Some(spec.prompt.to_string()));
    job
}

/// Every ratchet job of `rcfg`: the built-ins (with any `[repo.<r>.job.<name>]` override applied) plus any other
/// configured `ratchet = true` job, in deterministic name order.
#[must_use]
pub(crate) fn all_ratchet_jobs(rcfg: &RepoConfig) -> Vec<(String, ScheduledJobConfig)> {
    let mut jobs: BTreeMap<String, ScheduledJobConfig> = BUILTIN_JOBS
        .iter()
        .map(|spec| (spec.name.to_string(), builtin_config(rcfg, spec)))
        .collect();
    for (name, jcfg) in rcfg
        .job
        .iter()
        .filter(|(n, j)| j.ratchet && !crate::ops::is_builtin_job(n))
    {
        jobs.insert(name.clone(), jcfg.clone());
    }
    jobs.into_iter().collect()
}

/// The Monday (UTC) of the week holding unix time `ts`, as `YYYY-MM-DD`.
pub(crate) fn monday(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    // 1970-01-01 was a Thursday: (days + 3) mod 7 is days since Monday.
    civil_date((days - (days + 3).rem_euclid(7)) * 86_400)
}

/// The label that marks a ratchet job's issue with its playbook.
pub(crate) fn playbook_label(p: Playbook) -> String {
    format!("playbook:{}", p.as_str())
}

fn ratchet_block(rows: &[(Measured, Step, Option<store::Held>)]) -> String {
    let mut out = String::from("## Ratchet\n\n| Metric | Held | Head | |\n|---|---|---|---|\n");
    for (m, step, before) in rows {
        let held = before
            .as_ref()
            .map_or_else(|| "none".into(), |h| format!("{} {}", h.value, m.unit));
        let note = match step {
            Step::Seed(why) => format!("seeded ({why})"),
            Step::Slip => "**slipped**: restoring it is this issue's first task".into(),
            Step::Hold => "held".into(),
        };
        out.push_str(&format!(
            "| {} | {held} | {} {} | {note} |\n",
            m.metric, m.value, m.unit
        ));
    }
    out
}

/// The issue body of one weekly run.
fn body(
    job: &str,
    goal: Goal,
    prompt: Option<&str>,
    block: &str,
    slipped_prs: &[u64],
    breaches: &[BudgetBreach],
) -> String {
    let mut out = format!("{HEAD}\n{block}\n");
    if !slipped_prs.is_empty() {
        let prs = slipped_prs
            .iter()
            .map(|p| format!("#{p}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("PRs merged since the held value: {prs}.\n\n"));
    }
    if !breaches.is_empty() {
        out.push_str("## Network budgets exceeded\n\n");
        for b in breaches {
            out.push_str(&format!("- {}\n", b.detail));
        }
        out.push('\n');
    }
    out.push_str(&format!("## This job: {job}\n\nWhole goal: {}.\n\n", goal.whole()));
    if let Some(p) = prompt {
        out.push_str(p.trim());
        out.push('\n');
    }
    out
}

/// One weekly run of ratchet job `job` on `repo`: `(status, detail)` for the job report.
pub(crate) fn run(
    svc: &DroverService,
    repo: &str,
    rcfg: &RepoConfig,
    job: &str,
    jcfg: &ScheduledJobConfig,
    actor: &str,
) -> Result<(String, String)> {
    let permit = rcfg.command_pool.as_ref().map(|pool| pool.job("ratchet")).transpose()?;
    let lease = permit.as_ref().map(|p| p.lease().try_clone()).transpose()?;
    let fixed_bugs = svc.with_store_ro(|s| store::fixed_bug_issues(s, repo))??;
    run_with(
        svc,
        repo,
        rcfg,
        job,
        jcfg,
        &ShellRunner::with_fixed_bugs(fixed_bugs).leased(lease),
        actor,
    )
}

struct RunSample {
    measured: Vec<Measured>,
    breaches: Vec<BudgetBreach>,
    net_findings: Vec<(HarFinding, Option<String>)>,
}

fn collect_measurements(
    runner: &dyn Runner,
    cwd: &Path,
    metrics: &[super::recipe::Metric],
    network: Option<&super::recipe::Network>,
    max_secs: u64,
) -> Result<RunSample> {
    let drover = drover_exe();
    let mut measured = Vec::new();
    for m in metrics {
        let values = sample(runner, cwd, m, &drover, max_secs)?;
        measured.push(Measured {
            metric: m.name.clone(),
            unit: m.unit.clone(),
            better: m.better,
            value: median(&values),
            band_pct: band_pct(m.noise_pct, &values),
        });
    }
    let mut breaches = Vec::new();
    let mut net_findings = Vec::new();
    if let Some(net) = network {
        let sample_net = sample_network(runner, cwd, net, &drover, max_secs)?;
        for s in &sample_net.series {
            measured.push(Measured {
                metric: s.metric.clone(),
                unit: s.unit.clone(),
                better: Better::Lower,
                value: median(&s.values),
                band_pct: band_pct(net.noise_pct, &s.values),
            });
        }
        let (budget_breaches, findings) = har::analyze_runs(&sample_net.runs, &net.analysis_config());
        breaches = budget_breaches;
        net_findings = findings.into_iter().map(|f| (f, Some(net.capture.clone()))).collect();
    }
    Ok(RunSample {
        measured,
        breaches,
        net_findings,
    })
}

fn open_job_issue(svc: &DroverService, repo: &str, job: &str) -> Result<Option<u64>> {
    svc.with_store_ro(|s| -> Result<Option<u64>> {
        let Some(n) = store::last_job_issue(s, repo, job)? else {
            return Ok(None);
        };
        Ok(s.queue_get(repo, n)?.filter(|e| !e.stage.is_terminal()).map(|_| n))
    })?
}

fn slipped_prs_for(
    svc: &DroverService,
    repo: &str,
    rows: &[(Measured, Step, Option<store::Held>)],
) -> Result<Vec<u64>> {
    svc.with_store_ro(|s| -> Result<Vec<u64>> {
        let since = rows
            .iter()
            .filter(|(_, step, _)| *step == Step::Slip)
            .filter_map(|(_, _, h)| h.as_ref().map(|h| h.at))
            .min();
        since.map_or(Ok(Vec::new()), |ts| store::merged_prs_since(s, repo, ts))
    })?
}

pub(crate) fn run_with(
    svc: &DroverService,
    repo: &str,
    rcfg: &RepoConfig,
    job: &str,
    jcfg: &ScheduledJobConfig,
    runner: &dyn Runner,
    actor: &str,
) -> Result<(String, String)> {
    if is_builtin(job) && jcfg.cmd.as_deref().is_some_and(|c| !c.trim().is_empty()) {
        let ratchet_dir = crate::needs::path(crate::needs::Need::RatchetDir);
        return Err(anyhow!(
            "job `{job}` is a built-in ratchet job and cannot run a custom `cmd`; rename the custom job or configure `{ratchet_dir}/{job}.toml`"
        ));
    }
    let goal = Goal::of(job).ok_or_else(|| {
        anyhow!(
            "job `{job}` has ratchet = true but is not a ratchet job ({})",
            super::share::RATCHET_JOBS.join(", ")
        )
    })?;
    if let Some(open) = open_job_issue(svc, repo, job)? {
        return Ok(("skipped".into(), format!("its issue #{open} is open")));
    }
    let cwd = svc.prepare_job_worktree(repo, rcfg, job)?;
    let (metrics, network) = match resolve(&Dir(&cwd), job)? {
        Resolved::Skip(why) => {
            svc.with_store(|s| store::record_skip(s, repo, job, &why, actor))?;
            return Ok(("skipped".into(), format!("skip: {why}")));
        }
        Resolved::Recipe { metrics, network, .. } => (metrics, network),
    };
    let max_secs = rcfg.ratchet_measure_max_minutes.saturating_mul(60);
    let sampled = collect_measurements(runner, &cwd, &metrics, network.as_deref(), max_secs)?;
    let sha = head_sha(&cwd);
    let rows = svc.with_store(|s| store::record_run(s, repo, job, &sha, &host_name(), &sampled.measured, actor))?;
    let slipped_prs = slipped_prs_for(svc, repo, &rows)?;
    let title = format!("{job}: {repo} week of {}", monday(crate::db::Store::now_ts()));
    let mut block = ratchet_block(&rows);
    if job == INVARIANTS {
        block.push_str(&super::evidence::weekly(&cwd, rcfg.local_nightly, &sha));
    }
    let text = body(
        job,
        goal,
        jcfg.prompt.as_deref(),
        &block,
        &slipped_prs,
        &sampled.breaches,
    );
    let mut labels = vec!["ratchet".to_string()];
    labels.extend(jcfg.playbook.map(playbook_label));
    let issue = svc.create_issue(repo, &title, &text, &labels, true, actor)?;
    svc.with_store(|s| {
        store::record_job_issue(s, repo, job, issue.number, jcfg.playbook.map(Playbook::as_str), actor)
    })?;
    if !sampled.net_findings.is_empty() {
        drop(har::file_findings(svc, repo, &sampled.net_findings, actor)?);
    }
    Ok(("filed".into(), format!("#{} {title}", issue.number)))
}

/// One metric's held value, as `drover ratchet ls` shows it.
#[derive(Debug, Clone, Serialize)]
pub struct HeldLine {
    pub metric: String,
    pub value: f64,
    pub sha: String,
    pub host: String,
    pub slipped: bool,
}

/// One ratchet job of a repo, as `drover ratchet ls` shows it.
#[derive(Debug, Clone, Serialize)]
pub struct JobLine {
    pub repo: String,
    pub job: String,
    pub every_secs: u64,
    pub enabled: bool,
    /// `skip: <why>` while the job skips quietly.
    pub skip: Option<String>,
    pub last_issue: Option<u64>,
    pub held: Vec<HeldLine>,
}

/// Every built-in or configured `ratchet = true` job of `repo` with its skip line or held values.
pub fn ls(svc: &DroverService, repo: &str) -> Result<Vec<JobLine>> {
    let cfg = svc.config_snapshot()?;
    let rcfg = cfg.repo(repo)?;
    let jobs = all_ratchet_jobs(rcfg);
    svc.with_store_ro(|s| -> Result<Vec<JobLine>> {
        let seeded = s.events_of_kinds(repo, &[store::SEEDED])?;
        let mut out = Vec::new();
        for (job, jcfg) in &jobs {
            let mut metrics: Vec<String> = Vec::new();
            for e in seeded
                .iter()
                .filter(|e| e.data.get("job").and_then(|v| v.as_str()) == Some(job.as_str()))
            {
                let m = e
                    .data
                    .get("metric")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if !metrics.contains(&m) {
                    metrics.push(m);
                }
            }
            let mut held = Vec::new();
            for m in metrics {
                if let Some(h) = store::held(s, repo, job, &m)? {
                    held.push(HeldLine {
                        metric: m,
                        value: h.value,
                        sha: h.sha,
                        host: h.host,
                        slipped: h.slipped,
                    });
                }
            }
            out.push(JobLine {
                repo: repo.to_string(),
                job: job.clone(),
                every_secs: jcfg.interval(),
                enabled: jcfg.enabled,
                skip: store::skip_reason(s, repo, job)?.map(|w| format!("skip: {w}")),
                last_issue: store::last_job_issue(s, repo, job)?,
                held,
            });
        }
        Ok(out)
    })?
}

/// One measured metric, as `drover ratchet measure` prints it.
#[derive(Debug, Clone, Serialize)]
pub struct MeasureLine {
    pub job: String,
    pub metric: String,
    pub unit: String,
    pub median: f64,
    pub band_pct: f64,
    pub values: Vec<f64>,
}

fn measure_with_runner(
    runner: &dyn Runner,
    dir: &Path,
    job: &str,
    metric: Option<&str>,
    max_minutes: u64,
) -> Result<Vec<MeasureLine>> {
    let (metrics, network) = match resolve(&Dir(dir), job)? {
        Resolved::Skip(why) => return Err(anyhow!("{job}: {why}")),
        Resolved::Recipe { metrics, network, .. } => (metrics, network),
    };
    let picked: Vec<_> = metrics.iter().filter(|m| metric.is_none_or(|n| m.name == n)).collect();
    let want_network = network.is_some() && metric.is_none_or(|n| n.starts_with("net-"));
    if picked.is_empty() && !want_network {
        return Err(anyhow!("{job} has no metric `{}`", metric.unwrap_or_default()));
    }
    let drover = drover_exe();
    let max_secs = max_minutes.saturating_mul(60);
    let mut lines = Vec::new();
    for m in picked {
        let values = sample(runner, dir, m, &drover, max_secs)?;
        lines.push(MeasureLine {
            job: job.to_string(),
            metric: m.name.clone(),
            unit: m.unit.clone(),
            median: median(&values),
            band_pct: band_pct(m.noise_pct, &values),
            values,
        });
    }
    if want_network {
        if let Some(net) = &network {
            let sampled = sample_network(runner, dir, net, &drover, max_secs)?;
            for s in sampled.series {
                if metric.is_some_and(|n| s.metric != n) {
                    continue;
                }
                lines.push(MeasureLine {
                    job: job.to_string(),
                    metric: s.metric,
                    unit: s.unit,
                    median: median(&s.values),
                    band_pct: band_pct(net.noise_pct, &s.values),
                    values: s.values,
                });
            }
        }
    }
    if lines.is_empty() {
        return Err(anyhow!("{job} has no metric `{}`", metric.unwrap_or_default()));
    }
    Ok(lines)
}

/// Measure `job`'s metrics (or just `metric`) in checkout `dir` without a repo store. Records nothing.
#[cfg(test)]
pub(crate) fn measure(dir: &Path, job: &str, metric: Option<&str>, max_minutes: u64) -> Result<Vec<MeasureLine>> {
    measure_with_runner(&ShellRunner::default(), dir, job, metric, max_minutes)
}

/// Measure `job`'s metrics (or just `metric`) for `repo` in checkout `dir`: the lane's own before/after,
/// filtering `bug-tests` against merged bug/`repro` issues in drover's event log. Records nothing.
pub fn measure_for_repo(
    svc: &DroverService,
    repo: &str,
    dir: &Path,
    job: &str,
    metric: Option<&str>,
) -> Result<Vec<MeasureLine>> {
    let max_minutes = svc.config_snapshot()?.repo(repo)?.ratchet_measure_max_minutes;
    let fixed_bugs = svc.with_store_ro(|s| store::fixed_bug_issues(s, repo))??;
    measure_with_runner(&ShellRunner::with_fixed_bugs(fixed_bugs), dir, job, metric, max_minutes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monday_of_the_week() {
        let day = |y, m, d| crate::host::days_from_civil(y, m, d).map_or(0, |n| n * 86_400);
        assert_eq!(monday(day(2026, 12, 20)), "2026-12-14");
        assert_eq!(monday(day(2026, 12, 21) + 3600), "2026-12-21");
        assert_eq!(monday(day(1970, 1, 1)), "1969-12-29");
    }

    #[test]
    fn builtin_ratchet_jobs_default_weekly_and_override_key_by_key() {
        let default_jobs = all_ratchet_jobs(&RepoConfig::default());
        let names: Vec<_> = default_jobs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, [BUG_TESTS, INVARIANTS, SHRINK, SPEED_APP, SPEED_BUILD]);
        for (name, jcfg) in &default_jobs {
            assert!(
                jcfg.enabled && jcfg.ratchet && jcfg.interval() == INTERVAL_SECS,
                "{name}"
            );
            let expected_playbook = match name.as_str() {
                SHRINK => Some(Playbook::Refactor),
                SPEED_APP | SPEED_BUILD => Some(Playbook::Perf),
                _ => None,
            };
            assert_eq!(jcfg.playbook, expected_playbook, "{name}");
            assert!(
                jcfg.prompt
                    .as_deref()
                    .is_some_and(|p| p.contains(&format!("# Role: `{name}`"))),
                "{name}"
            );
        }

        let cases = [
            (SHRINK, 3600, Some(Playbook::Refactor)),
            (SPEED_BUILD, 7200, Some(Playbook::Perf)),
            (BUG_TESTS, 1800, None),
        ];
        let mut custom = RepoConfig::default();
        for (name, interval, _) in cases {
            custom.job.insert(
                name.into(),
                ScheduledJobConfig {
                    enabled: false,
                    interval_secs: Some(interval),
                    ..ScheduledJobConfig::default()
                },
            );
        }
        let jobs: BTreeMap<_, _> = all_ratchet_jobs(&custom).into_iter().collect();
        for (name, interval, playbook) in cases {
            let job = jobs.get(name);
            assert_eq!(
                job.map(|j| (j.enabled, j.interval(), j.ratchet, j.playbook)),
                Some((false, interval, true, playbook)),
                "{name}"
            );
        }
    }
}
