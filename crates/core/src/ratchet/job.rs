//! A ratchet job's weekly run (`ratchet = true` on a `[repo.<r>.job.<name>]`), `drover ratchet ls` and
//! `drover ratchet measure`.
//!
//! The run resolves the recipe at the integration head first; no recipe is a quiet skip (`job-skipped`, nothing
//! filed). Otherwise it measures the head, seeds or slips each held value, and files one issue for the week,
//! queued at the end with the job's prompt behind the shared ratchet head.

use super::lab::{drover_exe, head_sha, host_name, ShellRunner};
use super::measure::{band_pct, median, sample, Runner};
use super::prompt::HEAD;
use super::recipe::{resolve, Dir, Resolved};
use super::share::Goal;
use super::store::{self, Measured, Step};
use crate::config::{Playbook, RepoConfig, ScheduledJobConfig};
use crate::host::civil_date;
use crate::service::DroverService;
use anyhow::{anyhow, Result};
use serde::Serialize;
use std::path::Path;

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
fn body(job: &str, goal: Goal, prompt: Option<&str>, block: &str, slipped_prs: &[u64]) -> String {
    let mut out = format!("{HEAD}\n{block}\n");
    if !slipped_prs.is_empty() {
        let prs = slipped_prs
            .iter()
            .map(|p| format!("#{p}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("PRs merged since the held value: {prs}.\n\n"));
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
    run_with(svc, repo, rcfg, job, jcfg, &ShellRunner, actor)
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
    let goal = Goal::of(job).ok_or_else(|| {
        anyhow!(
            "job `{job}` has ratchet = true but is not a ratchet job ({})",
            super::share::RATCHET_JOBS.join(", ")
        )
    })?;
    if let Some(open) = svc.with_store_ro(|s| -> Result<Option<u64>> {
        let Some(n) = store::last_job_issue(s, repo, job)? else {
            return Ok(None);
        };
        Ok(s.queue_get(repo, n)?.filter(|e| !e.stage.is_terminal()).map(|_| n))
    })?? {
        return Ok(("skipped".into(), format!("its issue #{open} is open")));
    }
    let cwd = svc.worktrees().prepare_job(repo, rcfg, job)?;
    let metrics = match resolve(&Dir(&cwd), job)? {
        Resolved::Skip(why) => {
            svc.with_store(|s| store::record_skip(s, repo, job, &why, actor))?;
            return Ok(("skipped".into(), format!("skip: {why}")));
        }
        Resolved::Recipe { metrics, .. } => metrics,
    };
    let max_secs = rcfg.ratchet_measure_max_minutes.saturating_mul(60);
    let drover = drover_exe();
    let mut measured = Vec::new();
    for m in &metrics {
        let values = sample(runner, &cwd, m, &drover, max_secs)?;
        measured.push(Measured {
            metric: m.name.clone(),
            unit: m.unit.clone(),
            better: m.better,
            value: median(&values),
            band_pct: band_pct(m.noise_pct, &values),
        });
    }
    let sha = head_sha(&cwd);
    let rows = svc.with_store(|s| store::record_run(s, repo, job, &sha, &host_name(), &measured, actor))?;
    let slipped_prs = svc.with_store_ro(|s| -> Result<Vec<u64>> {
        let since = rows
            .iter()
            .filter(|(_, step, _)| *step == Step::Slip)
            .filter_map(|(_, _, h)| h.as_ref().map(|h| h.at))
            .min();
        since.map_or(Ok(Vec::new()), |ts| store::merged_prs_since(s, repo, ts))
    })??;
    let title = format!("{job}: {repo} week of {}", monday(crate::db::Store::now_ts()));
    let text = body(job, goal, jcfg.prompt.as_deref(), &ratchet_block(&rows), &slipped_prs);
    let mut labels = vec!["ratchet".to_string()];
    labels.extend(jcfg.playbook.map(playbook_label));
    let issue = svc.create_issue(repo, &title, &text, &labels, true, actor)?;
    svc.with_store(|s| {
        store::record_job_issue(s, repo, job, issue.number, jcfg.playbook.map(Playbook::as_str), actor)
    })?;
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

/// Every `ratchet = true` job of `repo` with its skip line or held values.
pub fn ls(svc: &DroverService, repo: &str) -> Result<Vec<JobLine>> {
    let cfg = svc.config_snapshot()?;
    let rcfg = cfg.repo(repo)?;
    svc.with_store_ro(|s| -> Result<Vec<JobLine>> {
        let seeded = s.events_of_kinds(repo, &[store::SEEDED])?;
        let mut out = Vec::new();
        for (job, jcfg) in rcfg.job.iter().filter(|(_, j)| j.ratchet) {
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

/// Measure `job`'s metrics (or just `metric`) in checkout `dir`: the lane's own before/after. Records nothing.
pub fn measure(dir: &Path, job: &str, metric: Option<&str>, max_minutes: u64) -> Result<Vec<MeasureLine>> {
    let metrics = match resolve(&Dir(dir), job)? {
        Resolved::Skip(why) => return Err(anyhow!("{job}: {why}")),
        Resolved::Recipe { metrics, .. } => metrics,
    };
    let picked: Vec<_> = metrics.iter().filter(|m| metric.is_none_or(|n| m.name == n)).collect();
    if picked.is_empty() {
        return Err(anyhow!("{job} has no metric `{}`", metric.unwrap_or_default()));
    }
    let drover = drover_exe();
    picked
        .into_iter()
        .map(|m| {
            let values = sample(&ShellRunner, dir, m, &drover, max_minutes.saturating_mul(60))?;
            Ok(MeasureLine {
                job: job.to_string(),
                metric: m.name.clone(),
                unit: m.unit.clone(),
                median: median(&values),
                band_pct: band_pct(m.noise_pct, &values),
                values,
            })
        })
        .collect()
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
}
