use super::{demo_mirror, demo_service, git, tagged_bare_repo};
use crate::config::{MirrorConfig, RepoConfig};
use crate::host::RepoHost;
use crate::mirror_watch::{watch_mirrors, GhRunner};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

type Run = (u64, &'static str, &'static str, &'static str);
struct Runs(Vec<Value>);

impl GhRunner for Runs {
    fn gh(&self, args: &[String]) -> Result<String> {
        let cmd = args.join(" ");
        if cmd == "api --hostname github.com repos/o/r/actions/runs/20/attempts/1/jobs?per_page=100" {
            bail!("no evidence of a runner shortage");
        }
        assert!(
            cmd.starts_with("run list -R github.com/o/r ") && cmd.contains("--workflow nightly.yml"),
            "{cmd}"
        );
        let listed = |run: &&Value| {
            let is = |flag, key| cmd.contains(&format!("--{flag} {} ", run[key].as_str().unwrap_or_default()));
            is("branch", "headBranch") && is("event", "event")
        };
        Ok(self.0.iter().filter(listed).cloned().collect::<Value>().to_string())
    }
}

fn mirror(branch: &str, tested: Option<&str>) -> MirrorConfig {
    MirrorConfig {
        branch: branch.into(),
        watch: Some(vec!["nightly".into()]),
        nightly_tested_branch: tested.map(String::from),
        publish_releases: false,
        ..demo_mirror()
    }
}

fn check(mirror: MirrorConfig, runs: &[Run], want: &[&str], filed: Option<(&str, &str, Value)>) -> Result<()> {
    let (tmp, bare, _) = tagged_bare_repo()?;
    git(&bare, &["branch", "staging", "main"])?;
    git(&bare, &["branch", "-f", "main", "side"])?;
    let (svc, host, _) = demo_service(RepoConfig {
        clone_url: Some(bare.to_string_lossy().into_owned()),
        integration: "staging".into(),
        mirror: vec![mirror],
        ..RepoConfig::default()
    })?;
    let listed = runs.iter().map(|(id, branch, event, conclusion)| {
        let sha = git(&bare, &["rev-parse", branch])?;
        Ok(
            json!({"databaseId": id, "attempt": 1, "workflowName": "nightly", "headBranch": branch, "event": event,
            "status": "completed", "conclusion": conclusion, "headSha": sha, "url": "https://gh/run"}),
        )
    });
    let gh = Runs(listed.collect::<Result<_>>()?);
    let main = git(&bare, &["rev-parse", "main"])?;
    let reports = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
    let got: Vec<String> = reports.iter().map(|r| format!("{} {}", r.target, r.status)).collect();
    assert_eq!(got, want);
    watch_mirrors(&svc, &gh, Some("demo"), "test")?;
    drop(std::fs::remove_dir_all(&tmp));
    let issues = host.list_issues(true)?;
    assert_eq!(issues.len(), usize::from(filed.is_some()));
    assert_eq!(svc.queue_list(Some("demo"), false)?.len(), issues.len());
    let Some((branch, commit, shas)) = filed else {
        return Ok(());
    };
    let issue = issues.first().context("no issue")?;
    assert_eq!(issue.title, format!("nightly: demo `nightly.yml` failed on {branch}"));
    let body = host.get_issue(issue.number)?.body;
    assert!(
        body.contains(&format!("on `{branch}` (")) && body.contains(&commit.replace("SHA", &main)),
        "{body}"
    );
    assert_eq!(body.contains("- Commit:"), commit.starts_with("- Commit:"), "{body}");
    for kind in ["mirror-ci-red", "mirror-nightly-run"] {
        let events = svc.list_events(Some("demo"), None, &[kind.into()], 10)?;
        let on_main = events.iter().find(|e| e.data["listed_branch"] == "main");
        let data = &on_main.context(kind)?.data;
        let got = json!([data["branch"], data["sha"], data["listed_sha"]]);
        assert_eq!(got.to_string().replace(&main, "SHA"), shas.to_string(), "{kind}");
    }
    Ok(())
}

#[test]
fn mirror_tested_branch_names_the_branch_a_scheduled_nightly_tested() -> Result<()> {
    let stale = (10, "staging", "schedule", "failure");
    let red = (20, "main", "schedule", "failure");
    for branch in ["*", "main"] {
        let commit = "- Listed under: `main` at `SHA`, which is not the tested commit";
        let filed = Some(("staging", commit, json!(["staging", null, "SHA"])));
        let tested = mirror(branch, Some("staging"));
        check(tested.clone(), &[stale, red], &["nightly.yml@staging filed"], filed)?;
        let green = (20, "main", "schedule", "success");
        check(tested.clone(), &[stale, green], &["nightly.yml@staging green"], None)?;
        let manual = (20, "main", "workflow_dispatch", "failure");
        let fork = (30, "main", "pull_request", "failure");
        check(tested, &[stale, manual, fork], &["nightly.yml@staging pending"], None)?;
    }
    Ok(())
}

#[test]
fn mirror_tested_branch_unset_keeps_the_listed_branch_and_commit() -> Result<()> {
    let runs = [
        (10, "staging", "schedule", "success"),
        (20, "main", "workflow_dispatch", "failure"),
    ];
    let filed = Some(("main", "- Commit: `SHA`", json!(["main", "SHA", null])));
    check(
        mirror("*", None),
        &runs,
        &["nightly.yml@staging green", "nightly.yml@main filed"],
        filed,
    )?;
    check(mirror("*", None), &[], &[], None)?;
    assert!(mirror("*", Some("staging")).validate("demo").is_ok());
    for bad in ["", " ", "*", "a b"] {
        assert!(mirror("*", Some(bad)).validate("demo").is_err(), "{bad:?}");
    }
    Ok(())
}
