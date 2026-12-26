use super::*;
use serde_json::{json, Value};

struct Runs(Value);

impl crate::mirror_watch::GhRunner for Runs {
    fn gh(&self, _: &[String]) -> Result<String> {
        Ok(self.0.to_string())
    }
}

fn watch(clone: &str, runs: &[(u64, &str, &str, &str)]) -> Result<String> {
    let (tmp, bare, _) = tagged_bare_repo()?;
    let mut mirror = demo_mirror();
    (mirror.branch, mirror.watch, mirror.publish_releases) = ("main".into(), Some(strings(&["nightly"])), false);
    let (svc, host, _) = demo_service(RepoConfig {
        clone_url: Some(tmp.join(clone).to_string_lossy().into_owned()),
        mirror: vec![mirror],
        ..RepoConfig::default()
    })?;
    let runs = runs.iter().map(|(id, event, conclusion, commit)| {
        let sha = git(&bare, &["rev-parse", "--verify", commit]).unwrap_or_else(|_| (*commit).to_string());
        json!({"databaseId":id, "workflowName":"HOSTILE", "event":event, "status":"completed",
            "conclusion":conclusion, "headSha":sha, "url":format!("https://gh/run/{id}")})
    });
    let reports = watch_mirrors(&svc, &Runs(runs.collect()), Some("demo"), "test")?;
    let issues = host.list_issues(true)?;
    assert_eq!(svc.queue_list(None, true)?.len(), issues.len());
    drop(std::fs::remove_dir_all(&tmp));
    let filed = issues.iter().map(|i| format!("{}: {}", i.title, i.body));
    let seen: Vec<String> = reports.into_iter().map(|r| r.status).chain(filed).collect();
    Ok(seen.join(" "))
}

#[test]
fn mirror_trust_nightly_never_files_an_untrusted_run() -> Result<()> {
    for (clone, event, commit, expected) in [
        ("demo.git", "pull_request", "main", ""),
        ("demo.git", "", "main", ""),
        ("demo.git", "schedule", "side", "untrusted"),
        ("demo.git", "schedule", "0123456789abcdef", "untrusted"),
        ("missing.git", "schedule", "main", "error"),
    ] {
        let got = watch(clone, &[(9, event, "failure", commit)])?;
        assert_eq!(got, expected, "{clone} {event} {commit}");
    }
    Ok(())
}

#[test]
fn mirror_trust_nightly_files_the_genuine_failure_behind_untrusted_runs() -> Result<()> {
    for event in ["schedule", "workflow_dispatch"] {
        let hidden = [(9, "pull_request", "success", "main"), (8, event, "success", "side")];
        let got = watch("demo.git", &[hidden[0], hidden[1], (7, event, "failure", "main")])?;
        let title = "untrusted filed nightly: demo `nightly.yml` failed on main: ";
        assert!(got.starts_with(title) && got.contains("https://gh/run/7"), "{got}");
        assert!(!got.contains("HOSTILE"), "{got}");
    }
    Ok(())
}
