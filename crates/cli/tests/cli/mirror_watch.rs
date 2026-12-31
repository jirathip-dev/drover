#![cfg(unix)]
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const GH: &str = r#"#!/bin/sh
host=$GH_HOST
last=
for arg; do
  case "$last $arg" in
  "--hostname "*) host=$arg ;;
  "-R "*/*/*) host=${arg%%/*} ;;
  esac
  last=$arg
done
[ "$host" = github.com ] || printf '%s\n' "$*" >> other-host
printf '%s\n' "$*" >> asked
case "$*" in
"run list "*) cat runs ;;
"workflow list "*|"issue list "*) printf '[]\n' ;;
*/attempts/1/jobs*) cat jobs ;;
*/annotations*) cat notes ;;
*/check-runs/*) cat check ;;
*) exit 2 ;;
esac
"#;

#[test]
fn a_mirror_watch_reads_everything_from_github_when_gh_host_names_another_server() -> Result<()> {
    let dir = std::env::temp_dir()
        .canonicalize()?
        .join(format!("drover-mirror-watch-cli-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir(&dir)?;
    let db = dir.join("state.db");
    let config = format!(
        "state_db=\"{}\"\n[repo.demo]\nprovider=\"anvil\"\nslug=\"demo\"\n\
         [[repo.demo.mirror]]\nbranch=\"staging\"\nissue_intake=true\nremote_url=\"https://github.com/o/r.git\"\n",
        db.display()
    );
    let runs = json!([{"databaseId":42,"attempt":1,"workflowName":"ci","event":"push","status":"completed",
        "conclusion":"failure","headSha":SHA,"url":"https://github.com/o/r/actions/runs/42"}]);
    let jobs = json!({"total_count":1,"jobs":[{"id":7,"run_id":42,"run_attempt":1,"head_sha":SHA,
        "status":"completed","conclusion":"cancelled","steps":[],"labels":["macos-latest"],
        "runner_id":0,"runner_name":""}]});
    let check = json!({"id":7,"head_sha":SHA,"status":"completed","conclusion":"cancelled",
        "app":{"slug":"github-actions"},"output":{"annotations_count":1}});
    let notes = json!([{"path":".github","annotation_level":"failure",
        "message":"The job was not acquired by Runner of type hosted even after multiple attempts"}]);
    fs::write(dir.join("config.toml"), config)?;
    for (file, reply) in [("runs", runs), ("jobs", jobs), ("check", check), ("notes", notes)] {
        fs::write(dir.join(file), reply.to_string())?;
    }
    fs::write(dir.join("gh"), GH)?;
    fs::set_permissions(dir.join("gh"), fs::Permissions::from_mode(0o700))?;

    let out = Command::new(env!("CARGO_BIN_EXE_drover"))
        .current_dir(&dir)
        .env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH")?))
        .env("GH_HOST", "ghe.example.com")
        .args(["--config", "config.toml", "mirror-watch"])
        .output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reports: Value = serde_json::from_slice(&out.stdout)?;
    let got: Vec<_> = reports
        .as_array()
        .context("no reports")?
        .iter()
        .map(|r| [&r["kind"], &r["status"]].map(|v| v.as_str().unwrap_or_default()))
        .collect();
    let asked = fs::read_to_string(dir.join("asked"))?;
    let elsewhere = fs::read_to_string(dir.join("other-host")).unwrap_or_default();
    assert_eq!(elsewhere, "", "requests went to GH_HOST");
    assert_eq!(got, [["push", "capacity"], ["nightly", "skipped"]], "{reports}");
    for request in ["run list ", "workflow list ", "issue list ", "api "] {
        assert!(
            asked.lines().any(|l| l.starts_with(request)),
            "no `{request}` in {asked}"
        );
    }
    fs::remove_dir_all(&dir)?;
    Ok(())
}
