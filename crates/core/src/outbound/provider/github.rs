use super::{positive, Adapter, Linux, Remote, ResultState};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::process::Command;
pub(super) struct Github;

impl Adapter for Github {
    fn valid_project(&self, project: &str) -> bool {
        project.split('/').count() == 2
    }
    fn matches(&self, project: &str, url: &str) -> bool {
        ["https://github.com/", "git@github.com:", "ssh://git@github.com/"]
            .iter()
            .any(|p| {
                url.strip_prefix(p)
                    .is_some_and(|name| name.eq_ignore_ascii_case(project))
            })
    }
    fn workflow(&self, name: &str) -> bool {
        matches!(
            std::path::Path::new(name).extension().and_then(|s| s.to_str()),
            Some("yml" | "yaml")
        )
    }
    fn command(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Command> {
        let mut cmd = Command::new("gh");
        cmd.env("GH_PROMPT_DISABLED", "1").env_remove("GH_DEBUG");
        cmd.args([
            "api",
            "--hostname",
            "github.com",
            "-H",
            "X-GitHub-Api-Version: 2026-03-10",
            "--method",
            method,
            path,
        ]);
        if let Some(body) = body {
            for (key, value) in body.as_object().context("GitHub request object expected")? {
                if key == "inputs" {
                    for (name, v) in value.as_object().context("expected input object")? {
                        cmd.args([
                            "--raw-field",
                            &format!("inputs[{name}]={}", v.as_str().context("expected string")?),
                        ]);
                    }
                } else {
                    cmd.args([
                        "--raw-field",
                        &format!("{key}={}", value.as_str().context("expected string")?),
                    ]);
                }
            }
        }
        Ok(cmd)
    }
    fn verify(&self, remote: &Remote<'_>, sha: &str) -> Result<bool> {
        let branch = remote.branch;
        let ok = {
            let path = format!("repos/{}/git/ref/heads/{branch}", remote.route.project);
            let v = remote.request(&path, None)?;
            v.get("ref") == Some(&json!(format!("refs/heads/{branch}")))
                && v.pointer("/object/type").and_then(Value::as_str) == Some("commit")
                && v.pointer("/object/sha").and_then(Value::as_str) == Some(sha)
        };
        Ok(ok)
    }
    fn publish(&self, remote: &Remote<'_>, sha: &str, passed: bool, description: &str) -> Result<u64> {
        remote.status_with_context(
            &format!("repos/{}/statuses/{sha}", remote.route.project),
            &json!({"context":"drover/checks","state":if passed {"success"}else{"failure"},"description":description}),
        )
    }
    fn dispatch(&self, remote: &Remote<'_>, linux: &Linux, sha: &str) -> Result<u64> {
        let workflow = &linux.workflow;
        let (path, body, key) = {
            (
                format!("repos/{}/actions/workflows/{workflow}/dispatches", remote.route.project),
                json!({"ref":remote.branch,"inputs":{"expected_sha":sha}}),
                "workflow_run_id",
            )
        };
        positive(&remote.request(&path, Some(body))?, key)
    }
    fn log_url(&self, remote: &Remote<'_>, id: u64) -> Result<String> {
        Ok(format!("https://github.com/{}/actions/runs/{id}", remote.route.project))
    }
    fn observe(&self, remote: &Remote<'_>, linux: &Linux, sha: &str, id: u64) -> Result<ResultState> {
        let project = &remote.route.project;
        let path = format!("repos/{project}/actions/runs/{id}");
        let run = remote.request(&path, None)?;
        ensure!(
            positive(&run, "id")? == id
                && run.get("event") == Some(&json!("workflow_dispatch"))
                && run.get("run_attempt") == Some(&json!(1))
                && run.get("head_sha") == Some(&json!(sha))
                && run.get("head_branch") == Some(&json!(remote.branch))
                && same_repo(&run, "/repository/full_name", project)
                && same_repo(&run, "/head_repository/full_name", project)
                && run.get("path") == Some(&json!(format!(".github/workflows/{}", linux.workflow))),
            "mismatched Actions run"
        );
        if run.get("status") != Some(&json!("completed")) {
            return Ok(ResultState::Waiting);
        }
        if run.get("conclusion") != Some(&json!("success")) {
            return Ok(ResultState::Done(false));
        }
        let jobs = remote.request(&format!("{path}/attempts/1/jobs"), None)?;
        let job = jobs.pointer("/jobs/0").context("missing Linux job")?;
        ensure!(
            jobs.get("total_count") == Some(&json!(1))
                && jobs.get("jobs").and_then(Value::as_array).is_some_and(|j| j.len() == 1)
                && job.get("labels") == Some(&json!(["ubuntu-latest"]))
                && job.get("name") == Some(&json!("linux-compat"))
                && job.get("run_id") == Some(&json!(id))
                && job.get("head_sha") == Some(&json!(sha))
                && job.get("conclusion") == Some(&json!("success")),
            "unverified Linux job"
        );
        let mut gates = job
            .get("steps")
            .and_then(Value::as_array)
            .context("no job steps")?
            .iter()
            .filter(|s| s.get("name") == Some(&json!("gate")));
        ensure!(
            gates.next().and_then(|s| s.get("conclusion")) == Some(&json!("success")) && gates.next().is_none(),
            "Linux gate did not run once"
        );
        Ok(ResultState::Done(true))
    }
}

/// GitHub owner and repository names are case-insensitive, so `Example/Demo` acknowledges `example/demo`.
fn same_repo(run: &Value, pointer: &str, project: &str) -> bool {
    run.pointer(pointer)
        .and_then(Value::as_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(project))
}
