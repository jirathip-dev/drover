#![cfg(unix)]
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

fn checked(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "core.fsync=none",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ]);
    cmd
}

fn seed(dir: &Path) -> Result<(String, String)> {
    let bare = dir.join("demo.git");
    checked(git_cmd().args(["init", "--bare", "-q", "-b", "main"]).arg(&bare))?;
    let mut child = git_cmd()
        .arg("--git-dir")
        .arg(&bare)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(
            b"commit refs/heads/main\n\
mark :1\n\
committer Tester <test@example.org> 1700000000 +0000\n\
data 4\n\
test\n\
commit refs/heads/staging\n\
mark :2\n\
committer Tester <test@example.org> 1700000001 +0000\n\
data 4\n\
test\n\
from :1\n\
commit refs/heads/staging\n\
mark :3\n\
committer Tester <test@example.org> 1700000002 +0000\n\
data 4\n\
test\n\
from :2\n\
done\n",
        )?;
    }
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let revs = checked(
        git_cmd()
            .arg("--git-dir")
            .arg(&bare)
            .args(["rev-parse", "staging~1", "staging"]),
    )?;
    let mut lines = revs.lines();
    let older = lines.next().unwrap_or_default().to_owned();
    let tip = lines.next().unwrap_or_default().to_owned();
    Ok((older, tip))
}

fn mirror(dir: &Path, branch: &str, scan: bool) -> Result<()> {
    fs::write(
        dir.join("config.toml"),
        format!(
            r#"
[repo.demo]
provider="anvil"
slug="demo"
clone_url="{}"
[[repo.demo.mirror]]
branch="{branch}"
leak_check={scan}
remote_url="https://github.com/org/demo.git"
"#,
            dir.join("demo.git").display()
        ),
    )?;
    Ok(())
}

fn setup(dir: &Path) -> Result<()> {
    mirror(dir, "staging", true)?;
    fs::write(
        dir.join("demo.git/promotion.json"),
        r#"{"github":"org/demo","ci":["ci.yml"],"nightly":["nightly.yml"]}"#,
    )?;
    let gh = dir.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
host=$GH_HOST
[ "$2" != --hostname ] || host=$3
[ "$host" = github.com ] || { printf '%s\n' "$*" >> other-host; exit 2; }
case "$4" in
*/attempts/1/jobs*) IFS= read -r l < jobs; printf '%s\n' "$l" ;;
*/annotations*) IFS= read -r l < notes; printf '%s\n' "$l" ;;
*/check-runs/*) IFS= read -r l < check; printf '%s\n' "$l" ;;
*/ci.yml/runs*) IFS= read -r l < ci; printf '%s\n' "$l" ;;
*/nightly.yml/runs*) IFS= read -r l < nightly; printf '%s\n' "$l" ;;
*/compare/*) printf '{"merge_base_commit":{"sha":"%s"}}\n' "$TIP" ;;
*/matching-refs/*) printf '[]\n' ;;
*/git/refs) printf '{"object":{"sha":"%s"}}\n' "$TIP" ;;
*/dispatches|*/rerun) printf '%s\n' "$*" >> sent ;;
*) exit 2 ;;
esac
"#,
    )?;
    fs::set_permissions(gh, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn run(sha: &str, file: &str, id: u64, conclusion: &str) -> Value {
    let repo = json!({"full_name":"org/demo"});
    json!({"id":id,"status":"completed","conclusion":conclusion,"run_attempt":1,
        "head_sha":sha,"head_branch":"staging","repository":repo,"head_repository":repo,
        "path":format!(".github/workflows/{file}.yml"),"event":if file=="ci"{"push"}else{"schedule"}})
}

fn a_run_without_a_machine_says_so(dir: &Path, sha: &str, cli: &dyn Fn(&[&str]) -> Result<String>) -> Result<()> {
    let job = |conclusion: &str| {
        json!({"id":9,"run_id":4,"run_attempt":1,"head_sha":sha,"status":"completed","conclusion":conclusion,
            "steps":[],"labels":["macos-latest"],"runner_id":0,"runner_name":""})
    };
    let check = json!({"id":9,"head_sha":sha,"status":"completed","conclusion":"cancelled",
        "app":{"slug":"github-actions"},"output":{"annotations_count":1}});
    let note = json!([{"path":".github","annotation_level":"failure",
        "message":"The job was not acquired by Runner of type hosted even after multiple attempts"}]);
    fs::write(dir.join("check"), check.to_string())?;
    fs::write(dir.join("notes"), note.to_string())?;
    for (conclusion, told) in [("cancelled", true), ("failure", false)] {
        fs::write(
            dir.join("jobs"),
            json!({"total_count":1,"jobs":[job(conclusion)]}).to_string(),
        )?;
        let report: Value = serde_json::from_str(&cli(&[])?)?;
        assert!(!dir.join("other-host").exists(), "a request went to GH_HOST");
        let nightly = report.pointer("/checks/nightly.yml").context("no nightly check")?;
        assert_eq!(nightly.get("state"), Some(&json!("failed")), "{report}");
        let reason = nightly.get("reason").and_then(Value::as_str).unwrap_or_default();
        assert_eq!(reason.contains("GitHub had no machine"), told, "{conclusion}: {report}");
        assert_eq!(report.pointer("/checks/ci.yml/reason"), Some(&Value::Null));
    }
    Ok(())
}

fn rejects_unscanned_or_wrong_branch_mirrors(dir: &Path, cli: &dyn Fn(&[&str]) -> Result<String>) -> Result<()> {
    for (branch, scan) in [("*", false), ("main", true)] {
        mirror(dir, branch, scan)?;
        let error = cli(&[])
            .expect_err("unscanned or wrong-branch mirror must fail")
            .to_string();
        assert!(
            error.contains("expected a scanned staging mirror"),
            "{branch} {scan}: {error}"
        );
    }
    Ok(())
}

#[test]
fn a_failed_tip_keeps_the_older_release_and_requests_are_pinned_once() -> Result<()> {
    let dir_buf = std::env::temp_dir().join(format!("drover-promote-test-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir_buf));
    fs::create_dir_all(&dir_buf)?;
    let dir = dir_buf.as_path();
    let (older, tip) = seed(dir)?;
    setup(dir)?;
    let path_env = format!("{}:{}", dir.display(), std::env::var("PATH")?);
    let cli = |args: &[&str]| {
        checked(
            Command::new(env!("CARGO_BIN_EXE_drover"))
                .current_dir(dir)
                .env("PATH", &path_env)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GH_HOST", "ghe.example.com")
                .env("TIP", &tip)
                .args(["--config", "config.toml", "promote", "demo"])
                .args(args),
        )
    };
    let results = |file: &str, runs: Vec<Value>| fs::write(dir.join(file), json!({"workflow_runs":runs}).to_string());
    results(
        "ci",
        vec![run(&older, "ci", 1, "success"), run(&tip, "ci", 2, "success")],
    )?;
    let green = run(&older, "nightly", 3, "success");
    results("nightly", vec![green.clone(), run(&tip, "nightly", 4, "failure")])?;
    let report: Value = serde_json::from_str(&cli(&[])?)?;
    assert_eq!(report.get("candidate"), Some(&json!(older)));
    assert_eq!(report.get("newer_waiting"), Some(&json!(1)));
    a_run_without_a_machine_says_so(dir, &tip, &cli)?;
    rejects_unscanned_or_wrong_branch_mirrors(dir, &cli)?;
    mirror(dir, "*", true)?;
    let wildcard: Value = serde_json::from_str(&cli(&[])?)?;
    assert_eq!(wildcard.get("candidate"), report.get("candidate"));
    assert!(cli(&["--prepare", &tip]).is_err());
    cli(&["--request", &tip])?;
    assert!(!dir.join("sent").exists());
    cli(&["--prepare", &older])?;
    let receipt = dir.join("demo.git/promotion-ready.json");
    let before = fs::read(&receipt)?;
    results("nightly", vec![green.clone(), run(&tip, "ci", 6, "success")])?;
    let request = || cli(&["--request", &tip]);
    request()?;
    request()?;
    let sent = || fs::read_to_string(dir.join("sent"));
    assert_eq!(sent()?.lines().count(), 1);
    assert!(sent()?.contains(&format!("ref=promotion/{tip}")));
    results("nightly", vec![green, run(&tip, "nightly", 7, "startup_failure")])?;
    request()?;
    request()?;
    assert_eq!(sent()?.lines().count(), 2);
    assert_eq!(fs::read(receipt)?, before);
    fs::remove_dir_all(dir)?;
    Ok(())
}
