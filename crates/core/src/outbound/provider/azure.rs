use super::{positive, Adapter, Linux, Remote, ResultState};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::process::Command;
pub(super) struct Azure;

impl Remote<'_> {
    fn azure(&self) -> Result<(&str, &str)> {
        self.route.project.rsplit_once('/').context("invalid Azure project")
    }
}
impl Adapter for Azure {
    fn valid_project(&self, project: &str) -> bool {
        project.split('/').count() == 3
    }
    fn matches(&self, project: &str, url: &str) -> bool {
        let Some((base, repo)) = project.rsplit_once('/') else {
            return false;
        };
        url == format!("https://dev.azure.com/{base}/_git/{repo}")
            || ["git@ssh.dev.azure.com:v3/", "ssh://git@ssh.dev.azure.com/v3/"]
                .iter()
                .any(|p| url.strip_prefix(p) == Some(project))
    }
    fn workflow(&self, name: &str) -> bool {
        name.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == name)
    }
    fn command(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Command> {
        let mut cmd = Command::new("az");
        cmd.args([
            "rest",
            "--only-show-errors",
            "--method",
            method,
            "--output",
            "json",
            "--resource",
            "499b84ac-1321-427f-aa17-267ca6975798",
            "--url",
            &format!("https://dev.azure.com/{path}"),
        ]);
        if let Some(body) = body {
            cmd.arg("--body").arg(body.to_string());
        }
        Ok(cmd)
    }
    fn verify(&self, remote: &Remote<'_>, sha: &str) -> Result<bool> {
        let branch = remote.branch;
        let ok = {
            let (base, repo) = remote.azure()?;
            let path = format!("{base}/_apis/git/repositories/{repo}/refs?filter=heads/{branch}&api-version=7.1");
            let v = remote.request(&path, None)?;
            v.get("value").and_then(Value::as_array).is_some_and(|refs| {
                refs.iter().any(|r| {
                    r.get("name") == Some(&json!(format!("refs/heads/{branch}")))
                        && r.get("objectId").and_then(Value::as_str) == Some(sha)
                })
            })
        };
        Ok(ok)
    }
    fn preflight(&self, remote: &Remote<'_>, linux: &Linux) -> Result<()> {
        let (base, repo) = remote.azure()?;
        let id = linux.workflow.parse::<u64>()?;
        let source = remote.request(&format!("{base}/_apis/git/repositories/{repo}?api-version=7.1"), None)?;
        let source_id = source
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("unknown Azure repository")?;
        let definition = remote.request(&format!("{base}/_apis/build/definitions/{id}?api-version=7.1"), None)?;
        ensure!(
            source.get("name") == Some(&json!(repo))
                && definition.get("id") == Some(&json!(id))
                && definition.pointer("/repository/type") == Some(&json!("TfsGit"))
                && definition.pointer("/repository/id") == Some(&json!(source_id))
                && definition.pointer("/repository/name") == Some(&json!(repo)),
            "pipeline is not bound to the mirrored repository"
        );
        Ok(())
    }
    fn publish(&self, remote: &Remote<'_>, sha: &str, passed: bool, description: &str) -> Result<u64> {
        let (base, repo) = remote.azure()?;
        remote.status_with_context(
            &format!("{base}/_apis/git/repositories/{repo}/commits/{sha}/statuses?api-version=7.1"),
            &json!({"context":{"name":"checks","genre":"drover"},"state":if passed{"succeeded"}else{"failed"},"description":description}),
        )
    }
    fn dispatch(&self, remote: &Remote<'_>, linux: &Linux, sha: &str) -> Result<u64> {
        let workflow = &linux.workflow;
        let (path, body, key) = {
            let (base, _) = remote.azure()?;
            (
                format!("{base}/_apis/pipelines/{workflow}/runs?api-version=7.1"),
                json!({"resources":{"repositories":{"self":{"refName":format!("refs/heads/{}",remote.branch),"version":sha}}},
                 "templateParameters":{"expected_sha":sha}}),
                "id",
            )
        };
        positive(&remote.request(&path, Some(body))?, key)
    }
    fn log_url(&self, remote: &Remote<'_>, id: u64) -> Result<String> {
        Ok(format!(
            "https://dev.azure.com/{}/_build/results?buildId={id}",
            remote.azure()?.0
        ))
    }
    fn observe(&self, remote: &Remote<'_>, linux: &Linux, sha: &str, id: u64) -> Result<ResultState> {
        let (base, repo) = remote.azure()?;
        let path = format!("{base}/_apis/pipelines/{}/runs/{id}?api-version=7.1", linux.workflow);
        let run = remote.request(&path, None)?;
        let src = run
            .pointer("/resources/repositories/self")
            .context("no Azure checkout")?;
        ensure!(
            positive(&run, "id")? == id
                && run.pointer("/pipeline/id") == Some(&json!(linux.workflow.parse::<u64>()?))
                && src.get("version") == Some(&json!(sha))
                && src.get("refName") == Some(&json!(format!("refs/heads/{}", remote.branch)))
                && run.pointer("/templateParameters/expected_sha") == Some(&json!(sha)),
            "mismatched pipeline run"
        );
        if run.get("state") != Some(&json!("completed")) {
            return Ok(ResultState::Waiting);
        }
        if run.get("result") != Some(&json!("succeeded")) {
            return Ok(ResultState::Done(false));
        }
        let build = remote.request(&format!("{base}/_apis/build/builds/{id}?api-version=7.1"), None)?;
        ensure!(
            build.pointer("/repository/name") == Some(&json!(repo))
                && build.pointer("/repository/type") == Some(&json!("TfsGit"))
                && build.pointer("/definition/id") == Some(&json!(linux.workflow.parse::<u64>()?))
                && build.get("sourceBranch") == Some(&json!(format!("refs/heads/{}", remote.branch)))
                && build.get("sourceVersion") == Some(&json!(sha))
                && build.get("id") == Some(&json!(id)),
            "mismatched Azure build"
        );
        let timeline = remote.request(
            &format!("{base}/_apis/build/builds/{id}/timeline?api-version=7.1"),
            None,
        )?;
        Self::azure_steps(&timeline)
    }
}
impl Azure {
    fn azure_steps(timeline: &Value) -> Result<ResultState> {
        let records = timeline
            .get("records")
            .and_then(Value::as_array)
            .context("no Azure timeline")?;
        let success = |r: &Value, kind: &str, name: &str| {
            r.get("type") == Some(&json!(kind))
                && r.get("name") == Some(&json!(name))
                && r.get("result") == Some(&json!("succeeded"))
                && r.get("attempt") == Some(&json!(1))
        };
        let mut jobs = records.iter().filter(|r| r.get("type") == Some(&json!("Job")));
        let job = jobs.next().context("no Linux job")?;
        ensure!(
            jobs.next().is_none() && success(job, "Job", "linux-compat"),
            "unexpected pipeline jobs"
        );
        let parent = job.get("id").and_then(Value::as_str).context("no job ID")?;
        let mut steps = records
            .iter()
            .filter(|r| r.get("type") == Some(&json!("Task")) && r.get("name") == Some(&json!("gate")));
        let step = steps.next().context("no Linux gate")?;
        ensure!(
            steps.next().is_none()
                && success(step, "Task", "gate")
                && step.get("parentId").and_then(Value::as_str) == Some(parent),
            "Linux gate did not run once"
        );
        Ok(ResultState::Done(true))
    }
}
