use super::{demo_mirror, demo_service, tagged_bare_repo};
use crate::config::{MirrorConfig, RepoConfig};
use crate::host::RepoHost;
use crate::mirror_watch::{watch_mirrors, GhRunner};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const CAPACITY: &str = "The job was not acquired by Runner of type hosted even after multiple attempts";

struct Runs {
    attempt: u64,
    evidence: Value,
}

fn fixture(attempt: u64) -> Runs {
    let job = |id, conclusion| {
        json!({
            "id": id, "run_id": 42, "run_attempt": attempt, "head_sha": SHA,
            "status": "completed", "conclusion": conclusion,
            "labels": ["macos-latest"], "runner_id": 0, "runner_name": "", "steps": [],
        })
    };
    let linux = json!({"id":8, "run_id":42, "run_attempt":attempt, "head_sha":SHA, "status":"completed",
        "conclusion":"success", "labels":["ubuntu-latest"], "runner_id":123, "runner_name":"hosted",
        "steps":[{"conclusion":"success"}]});
    let evidence = json!({
        "page":{"total_count":3, "jobs":[job(7, "cancelled"), linux, job(9, "skipped")]},
        "check":{"id":7, "head_sha":SHA, "app":{"slug":"github-actions"}, "status":"completed",
                 "conclusion":"cancelled", "output":{"annotations_count":2}},
        "notes":[
            {"path":".github", "annotation_level":"failure", "message":CAPACITY},
            {"path":".github", "annotation_level":"notice", "message":"Long queue times"},
        ],
    });
    Runs { attempt, evidence }
}

impl GhRunner for Runs {
    fn gh(&self, args: &[String]) -> Result<String> {
        let cmd = args.join(" ");
        if cmd.starts_with("run list -R github.com/o/r ") {
            assert!(cmd.contains("attempt"));
            return Ok(json!([{"databaseId":42,"attempt":self.attempt,"workflowName":"ci",
                "event":"schedule","status":"completed","conclusion":"failure",
                "headSha":SHA,"url":"https://github.com/o/r/actions/runs/42"}])
            .to_string());
        }
        let jobs = format!(
            "api --hostname github.com repos/o/r/actions/runs/42/attempts/{}/jobs?per_page=100",
            self.attempt
        );
        let key = match cmd.as_str() {
            s if s == jobs => "page",
            "api --hostname github.com repos/o/r/check-runs/7" => "check",
            "api --hostname github.com repos/o/r/check-runs/7/annotations?per_page=100" => "notes",
            _ => bail!("unexpected request {cmd}"),
        };
        let response = self.evidence.get(key).context("missing fixture")?;
        if response.is_null() {
            bail!("unavailable");
        }
        Ok(response.to_string())
    }
}

struct OnCommit(String);

impl GhRunner for OnCommit {
    fn gh(&self, args: &[String]) -> Result<String> {
        Ok(fixture(1).gh(args)?.replace(SHA, &self.0))
    }
}

fn repo() -> RepoConfig {
    RepoConfig {
        mirror: vec![MirrorConfig {
            branch: "staging".into(),
            watch: Some(vec!["push".into()]),
            publish_releases: false,
            ..demo_mirror()
        }],
        ..RepoConfig::default()
    }
}

#[test]
fn mirror_capacity_records_a_shortage_once_and_a_real_failure_on_the_same_run_still_queues() -> Result<()> {
    let (svc, host, _) = demo_service(repo())?;
    for attempt in [1, 1, 2] {
        let reports = watch_mirrors(&svc, &fixture(attempt), Some("demo"), "test")?;
        assert!(reports.iter().any(|r| r.status == "capacity"), "{reports:?}");
    }
    let events = svc.list_events(Some("demo"), None, &["mirror-ci-capacity".into()], 10)?;
    assert_eq!(events.len(), 2);
    assert!(events.iter().any(|e| e.data.get("attempt") == Some(&json!(2))
        && e.data.get("run_id") == Some(&json!(42))
        && e.data.get("sha") == Some(&json!(SHA))));
    assert_eq!(host.list_issues(true)?.len(), 0);
    assert_eq!(svc.queue_list(None, true)?.len(), 0);

    let mut rerun = fixture(3);
    *rerun
        .evidence
        .pointer_mut("/page/jobs/1/conclusion")
        .context("missing job")? = json!("failure");
    for _ in 0..2 {
        watch_mirrors(&svc, &rerun, Some("demo"), "test")?;
    }
    assert_eq!(host.list_issues(true)?.len(), 1);
    assert_eq!(svc.queue_list(None, true)?.len(), 1);
    Ok(())
}

#[test]
fn mirror_capacity_ambiguous_or_mixed_failures_still_open_a_bug() -> Result<()> {
    let cases = [
        ("/page/total_count", json!(4)),
        ("/page/jobs/0/id", json!(8)),
        ("/page/jobs/0/run_id", json!(41)),
        ("/page/jobs/0/status", json!("queued")),
        ("/page/jobs/0/run_attempt", json!(2)),
        ("/page/jobs/0/head_sha", json!("other")),
        ("/page/jobs/0/runner_id", json!(1)),
        ("/page/jobs/0/runner_name", json!("assigned")),
        ("/page/jobs/0/labels", json!(["self-hosted", "macOS"])),
        ("/page/jobs/0/steps", json!([{"conclusion":"cancelled"}])),
        ("/page/jobs/1/steps", json!([{"conclusion":"failure"}])),
        ("/page/jobs/2/conclusion", json!("timed_out")),
        ("/page/jobs/2/conclusion", json!("cancelled")),
        ("/page/jobs/0/conclusion", json!("skipped")),
        ("/check/id", json!(12)),
        ("/check/status", json!("in_progress")),
        ("/check/head_sha", json!("another")),
        ("/check/app/slug", json!("another-app")),
        ("/check/output/annotations_count", json!(3)),
        ("/notes/0/message", json!("Cancelled by operator")),
        ("/notes/0/path", json!("build.rs")),
        ("/notes/1/annotation_level", json!("failure")),
        ("/page", json!({})),
        ("/page", Value::Null),
        ("/check", Value::Null),
        ("/notes", Value::Null),
    ];
    for (case, (path, value)) in cases.into_iter().enumerate() {
        let (svc, host, _) = demo_service(repo())?;
        let mut runs = fixture(1);
        *runs.evidence.pointer_mut(path).context("fixture field")? = value;
        let reports = watch_mirrors(&svc, &runs, Some("demo"), "test")?;
        assert_eq!(host.list_issues(true)?.len(), 1, "case {case}: {reports:?}");
        assert_eq!(svc.queue_list(None, true)?.len(), 1, "case {case}");
    }
    Ok(())
}

#[test]
fn mirror_capacity_after_a_red_attempt_gets_its_own_decision() -> Result<()> {
    let (svc, host, _) = demo_service(repo())?;
    let mut red = fixture(1);
    *red.evidence
        .pointer_mut("/page/jobs/1/conclusion")
        .context("missing job")? = json!("failure");
    watch_mirrors(&svc, &red, Some("demo"), "test")?;
    let reports = watch_mirrors(&svc, &red, Some("demo"), "test")?;
    assert!(reports.iter().any(|r| r.status == "seen"), "{reports:?}");
    assert_eq!(host.list_issues(true)?.len(), 1);

    let reports = watch_mirrors(&svc, &fixture(2), Some("demo"), "test")?;
    assert!(reports.iter().any(|r| r.status == "capacity"), "{reports:?}");
    let events = svc.list_events(Some("demo"), None, &["mirror-ci-capacity".into()], 10)?;
    assert_eq!(events.len(), 1);
    assert_eq!(host.list_issues(true)?.len(), 1);
    Ok(())
}

#[test]
fn mirror_capacity_legacy_red_events_cover_only_the_first_attempt() -> Result<()> {
    let (svc, host, _) = demo_service(repo())?;
    let legacy = json!({"mirror":"o/r", "watch":"push", "workflow":"ci", "branch":"staging", "run_id":42,
        "conclusion":"failure", "url":"https://github.com/o/r/actions/runs/42", "sha":SHA});
    svc.append_event("demo", None, "mirror-ci-red", "test", &legacy)?;
    for _ in 0..2 {
        let reports = watch_mirrors(&svc, &fixture(1), Some("demo"), "test")?;
        assert!(reports.iter().any(|r| r.status == "seen"), "{reports:?}");
    }
    for _ in 0..2 {
        let reports = watch_mirrors(&svc, &fixture(2), Some("demo"), "test")?;
        assert!(reports.iter().any(|r| r.status == "capacity"), "{reports:?}");
    }
    let events = svc.list_events(Some("demo"), None, &["mirror-ci-capacity".into()], 10)?;
    assert_eq!(events.len(), 1);
    assert_eq!(host.list_issues(true)?.len(), 0);
    assert_eq!(svc.queue_list(None, true)?.len(), 0);
    Ok(())
}

#[test]
fn mirror_capacity_is_recorded_once_for_a_nightly_listed_under_another_branch() -> Result<()> {
    let (tmp, bare, sha) = tagged_bare_repo()?;
    let mut nightly = repo();
    nightly.clone_url = Some(bare.to_string_lossy().into_owned());
    let mirror = nightly.mirror.first_mut().context("no mirror")?;
    mirror.branch = "main".into();
    mirror.watch = Some(vec!["nightly".into()]);
    mirror.nightly_tested_branch = Some("staging".into());
    let (svc, host, _) = demo_service(nightly)?;
    for _ in 0..2 {
        let reports = watch_mirrors(&svc, &OnCommit(sha.clone()), Some("demo"), "test")?;
        let got: Vec<_> = reports.iter().map(|r| (r.target.as_str(), r.status.as_str())).collect();
        assert_eq!(got, [("nightly.yml@staging", "capacity")]);
    }
    drop(std::fs::remove_dir_all(&tmp));
    let events = svc.list_events(Some("demo"), None, &["mirror-ci-capacity".into()], 10)?;
    assert_eq!(events.len(), 1);
    assert_eq!(host.list_issues(true)?.len(), 0);
    Ok(())
}
