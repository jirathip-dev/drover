use super::{demo_mirror, demo_service, git, tagged_bare_repo};
use crate::config::{MirrorConfig, RepoConfig};
use crate::mirror_watch::{watch_mirrors, GhRunner};
use crate::service::DroverService;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

const DONE: i64 = 1_797_674_400;

type Shown = (String, Option<i64>, Option<String>, Option<String>);

struct Nightly(&'static str, Value);

impl GhRunner for Nightly {
    fn gh(&self, args: &[String]) -> Result<String> {
        let cmd = args.join(" ");
        ensure!(
            cmd.contains("--workflow nightly.yml") && cmd.contains("updatedAt"),
            "{cmd}"
        );
        let on_branch = cmd.contains(&format!("--branch {} ", self.0));
        Ok(if on_branch { json!([self.1]) } else { json!([]) }.to_string())
    }
}

fn repo(local_nightly: bool, watch: &str) -> RepoConfig {
    RepoConfig {
        local_nightly,
        mirror: vec![MirrorConfig {
            watch: Some(vec![watch.into()]),
            publish_releases: false,
            ..demo_mirror()
        }],
        ..RepoConfig::default()
    }
}

struct Mirrored {
    svc: DroverService,
    root: PathBuf,
    bare: PathBuf,
}

impl Drop for Mirrored {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

impl Mirrored {
    fn new() -> Result<Self> {
        let (root, bare, _) = tagged_bare_repo()?;
        git(&bare, &["branch", "staging", "main"])?;
        let (svc, _, _) = demo_service(RepoConfig {
            clone_url: Some(bare.to_string_lossy().into_owned()),
            ..repo(false, "nightly")
        })?;
        Ok(Self { svc, root, bare })
    }

    fn observe(&self, branch: &'static str, attempt: u64, conclusion: &str, done: &str) -> Result<()> {
        self.observe_from("schedule", "main", branch, attempt, conclusion, done)
    }

    fn observe_from(
        &self,
        event: &str,
        commit: &str,
        branch: &'static str,
        attempt: u64,
        conclusion: &str,
        done: &str,
    ) -> Result<()> {
        let run = json!({"databaseId": 70, "attempt": attempt, "workflowName": "nightly", "event": event,
            "status": "completed", "conclusion": conclusion, "updatedAt": done,
            "headSha": git(&self.bare, &["rev-parse", commit])?});
        for _ in 0..2 {
            let reports = watch_mirrors(&self.svc, &Nightly(branch, run.clone()), Some("demo"), "test")?;
            assert!(reports.iter().all(|r| r.status != "error"), "{reports:?}");
        }
        Ok(())
    }
}

fn shown(svc: &DroverService) -> Result<Shown> {
    let jobs = svc.list_jobs_status(Some("demo"))?;
    let job = jobs.into_iter().find(|j| j.job == "nightly").context("no nightly")?;
    assert_eq!(job.enabled, job.due, "a mirror run never makes the local job due");
    Ok((job.status, job.last_run_at, job.last_summary, job.source))
}

fn mirrored(status: &str, at: i64, summary: &str) -> Shown {
    (status.into(), Some(at), Some(summary.into()), Some("mirror".into()))
}

#[test]
fn mirror_nightly_shows_the_newest_attempt_across_branches_and_records_each_once() -> Result<()> {
    let mirrored_repo = Mirrored::new()?;
    let svc = &mirrored_repo.svc;
    assert_eq!(shown(svc)?, ("never".into(), None, None, None));
    mirrored_repo.observe("main", 1, "failure", "2026-12-19T10:00:00Z")?;
    assert_eq!(shown(svc)?, mirrored("failed", DONE, "o/r run 70: failure on main"));
    mirrored_repo.observe("main", 2, "success", "2026-12-19T11:00:00Z")?;
    mirrored_repo.observe("staging", 1, "timed_out", "2026-12-19T10:30:00Z")?;
    assert_eq!(shown(svc)?, mirrored("ok", DONE + 3600, "o/r run 70: success on main"));
    let events = svc.list_events(Some("demo"), None, &["mirror-nightly-run".into()], 10)?;
    assert_eq!(events.len(), 3);
    Ok(())
}

#[test]
fn mirror_nightly_yields_to_a_newer_local_run_only() -> Result<()> {
    let mirrored_repo = Mirrored::new()?;
    let svc = &mirrored_repo.svc;
    mirrored_repo.observe("main", 1, "failure", "2026-12-19T10:00:00Z")?;
    for (ts, source) in [(DONE - 10, Some("mirror")), (DONE + 10, None)] {
        let done = json!({"status": "pass", "detail": "green"});
        svc.with_store(|s| s.append_event_at(ts, "demo", None, "job-nightly", "http", &done))?;
        assert_eq!(shown(svc)?.3.as_deref(), source);
    }
    Ok(())
}

#[test]
fn mirror_nightly_never_shows_an_untrusted_run() -> Result<()> {
    let mirrored_repo = Mirrored::new()?;
    for (event, commit) in [("pull_request", "main"), ("", "main"), ("schedule", "side")] {
        mirrored_repo.observe_from(event, commit, "main", 1, "failure", "2026-12-19T10:00:00Z")?;
        assert_eq!(
            shown(&mirrored_repo.svc)?,
            ("never".into(), None, None, None),
            "{event} {commit}"
        );
    }
    Ok(())
}

#[test]
fn mirror_nightly_shows_only_watched_runs_and_never_on_a_local_nightly() -> Result<()> {
    let mut switched = repo(false, "nightly");
    switched.mirror.first_mut().context("no mirror")?.nightly_tested_branch = Some("staging".into());
    for (cfg, mirror, branch, listed, expect) in [
        (repo(false, "nightly"), "o/r", "main", None, true),
        (repo(false, "nightly"), "o/old", "main", None, false),
        (repo(false, "nightly"), "o/r", "retired", None, false),
        (repo(false, "nightly"), "o/r", "staging", Some("main"), false),
        (switched.clone(), "o/r", "staging", Some("main"), true),
        (switched.clone(), "o/r", "staging", Some("staging"), false),
        (switched, "o/r", "staging", None, false),
        (repo(false, "push"), "o/r", "main", None, false),
        (repo(true, "nightly"), "o/r", "main", None, false),
    ] {
        let (svc, _, _) = demo_service(cfg)?;
        let run = json!({"mirror": mirror, "branch": branch, "listed_branch": listed, "run_id": 70,
            "conclusion": "success", "run_at": null});
        svc.with_store(|s| s.append_event_at(DONE, "demo", None, "mirror-nightly-run", "test", &run))?;
        let seen = if expect {
            mirrored("ok", DONE, &format!("o/r run 70: success on {branch}"))
        } else {
            ("never".into(), None, None, None)
        };
        assert_eq!(shown(&svc)?, seen, "{run}");
    }
    Ok(())
}
