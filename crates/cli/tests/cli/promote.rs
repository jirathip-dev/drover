//! Exercise the CLI with an isolated forge and a stub Actions service.
#![cfg(unix)]
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn checked(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn seed(dir: &Path) -> Result<(String, String)> {
    let git = |args: &[&str]| checked(Command::new("git").current_dir(dir).args(args));
    git(&["init", "-q", "-b", "main"])?;
    git(&["config", "user.name", "Tester"])?;
    git(&["config", "user.email", "test@example.org"])?;
    let commit = || git(&["commit", "--allow-empty", "-qm", "test"]);
    commit()?;
    git(&["checkout", "-qb", "staging"])?;
    commit()?;
    let older = git(&["rev-parse", "HEAD"])?;
    commit()?;
    git(&["clone", "--bare", ".", "demo.git"])?;
    Ok((older, git(&["rev-parse", "HEAD"])?))
}

fn setup(dir: &Path) -> Result<()> {
    fs::write(
        dir.join("config.toml"),
        format!(
            r#"
[repo.demo]
provider="anvil"
slug="demo"
clone_url="{}"
[[repo.demo.mirror]]
branch="staging"
remote_url="https://github.com/org/demo.git"
"#,
            dir.join("demo.git").display()
        ),
    )?;
    fs::write(
        dir.join("demo.git/promotion.json"),
        r#"{"github":"org/demo","ci":["ci.yml"],"nightly":["nightly.yml"]}"#,
    )?;
    let gh = dir.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
case "$4" in
*/ci.yml/runs*) cat ci ;;
*/nightly.yml/runs*) cat nightly ;;
*/compare/*) echo "{\"merge_base_commit\":{\"sha\":\"$TIP\"}}" ;;
*/matching-refs/*) echo '[]' ;;
*/git/refs) echo "{\"object\":{\"sha\":\"$TIP\"}}" ;;
*/dispatches|*/rerun) echo "$*" >> sent ;;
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

#[test]
fn a_failed_tip_keeps_the_older_release_and_requests_are_pinned_once() -> Result<()> {
    let tmp = checked(Command::new("mktemp").arg("-d"))?;
    let dir = Path::new(&tmp);
    let (older, tip) = seed(dir)?;
    setup(dir)?;
    let cli = |args: &[&str]| {
        checked(
            Command::new(env!("CARGO_BIN_EXE_drover"))
                .current_dir(dir)
                .env("PATH", format!("{tmp}:{}", std::env::var("PATH")?))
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
