use super::{health_ok, judge_accounts, shed_checks, stream_quiet, worktree_check, AccountRow, Status};
use crate::config::{Config, RepoConfig};
use crate::model::{IssueStage, QueueEntry, WorkflowState};
use anyhow::Result;
use serde_json::json;
use shed_client::fake::Server;
use shed_client::proto::Method;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

fn acct(provider: &str, name: &str, state: &str) -> AccountRow {
    AccountRow {
        provider: provider.into(),
        name: name.into(),
        state: state.into(),
    }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn accounts_need_a_signed_in_one_per_agent_and_every_named_one() {
    let accounts = [
        acct("claude", "work", "signed_in"),
        acct("claude", "spare", "signed_out"),
        acct("codex", "default", "signed_out"),
    ];
    let rows = judge_accounts(&accounts, &set(&["claude", "codex"]), &set(&["work", "spare", "gone"]));
    let status = |name: &str| rows.iter().find(|c| c.name == name).map(|c| c.status);
    assert_eq!(status("account claude"), Some(Status::Ok));
    assert_eq!(status("account codex"), Some(Status::Fail));
    assert_eq!(status("account `work`"), Some(Status::Ok));
    assert_eq!(status("account `spare`"), Some(Status::Fail));
    let gone = rows.iter().find(|c| c.name == "account `gone`");
    assert!(gone.is_some_and(|c| c.status == Status::Fail && c.detail.contains("no such account")));
    assert!(rows
        .iter()
        .find(|c| c.name == "account codex")
        .and_then(|c| c.fix.clone())
        .is_some_and(|f| f == "shed account add codex <name>"));
    assert_eq!(
        judge_accounts(
            &[acct("claude", "work", "at_limit")],
            &set(&["claude"]),
            &BTreeSet::new()
        )
        .first()
        .map(|c| c.status),
        Some(Status::Ok),
        "an account at its limit is still signed in"
    );
}

#[test]
fn anvil_health_and_stream_freshness() {
    assert!(health_ok(r#"{"ok": true, "service": "anvil"}"#));
    assert!(!health_ok(r#"{"ok": false}"#));
    assert!(!health_ok("<html>bad gateway</html>"));
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    assert!(!stream_quiet(Some(t0), Some(t0)));
    assert!(!stream_quiet(Some(t0 + Duration::from_secs(500)), Some(t0)));
    assert!(stream_quiet(Some(t0 + Duration::from_secs(700)), Some(t0)));
    assert!(stream_quiet(Some(t0), None), "written but never streamed");
    assert!(!stream_quiet(None, None));
}

fn entry(issue: u64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        repo: "demo".into(),
        issue,
        position: 0,
        stage,
        round: 0,
        blocked_by: vec![],
        lane: None,
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: None,
        head_sha: None,
        failed_heads: vec![],
        last_verdict: None,
        waiting: None,
        updated_at: 0,
        workflow: WorkflowState::default(),
        claimed_by: None,
        claimed_until: None,
        batch: None,
        checks_alone: None,
        bundle: None,
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let ok = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", crate::tests::test_git_config())
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()?
        .success();
    anyhow::ensure!(ok, "git {args:?} failed");
    Ok(())
}

#[test]
fn worktrees_are_flagged_dirty_or_unowned() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drv-doctor-wt-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    for n in [1, 2] {
        let wt = dir.join(format!("issue-{n}"));
        std::fs::create_dir_all(&wt)?;
        git(&wt, &["init", "-q"])?;
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "x"])?;
    }
    let live = [entry(1, IssueStage::Impl), entry(2, IssueStage::Review)];
    std::fs::write(dir.join("issue-2/new.txt"), "x")?;
    assert_eq!(
        worktree_check("demo", &dir, &live).status,
        Status::Ok,
        "a live issue's dirt is its lane's work"
    );
    let merged = [entry(1, IssueStage::Merged), entry(2, IssueStage::Review)];
    let c = worktree_check("demo", &dir, &merged);
    assert_eq!(c.status, Status::Warn);
    assert_eq!(c.detail, "no live issue: #1");
    let done = [entry(1, IssueStage::Merged), entry(2, IssueStage::Closed)];
    assert_eq!(
        worktree_check("demo", &dir, &done).detail,
        "no live issue: #1 #2; dirty, so clean keeps them: #2"
    );
    assert_eq!(worktree_check("demo", &dir.join("nope"), &merged).status, Status::Ok);
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

fn shed_account_statuses(accounts: serde_json::Value, demo: RepoConfig) -> Result<BTreeMap<String, Status>> {
    let server = Server::start()?;
    server.answer(Method::AccountLs, accounts);
    let cfg = Config {
        shed_socket: server.socket().to_path_buf(),
        repo: BTreeMap::from([("demo".to_string(), demo)]),
        ..Config::default()
    };
    Ok(shed_checks(&cfg).into_iter().map(|c| (c.name, c.status)).collect())
}

#[test]
fn shed_rows_report_the_socket_and_accounts() -> Result<()> {
    let missing = Config {
        shed_socket: std::env::temp_dir().join("drv-doctor-no-such.sock"),
        ..Config::default()
    };
    let rows = shed_checks(&missing);
    assert!(rows
        .first()
        .is_some_and(|c| c.status == Status::Fail && c.detail.starts_with("no socket")));

    let statuses = shed_account_statuses(
        json!([
            {"provider": "claude", "name": "work", "flow": {"state": "signed_in", "since": 1, "row": "r"}},
            {"provider": "claude", "name": "old", "flow": {"state": "signed_out", "since": 1, "row": "r"}}
        ]),
        RepoConfig {
            agent: "claude".into(),
            account: Some("old".into()),
            ..RepoConfig::default()
        },
    )?;
    assert_eq!(statuses.get("shed").copied(), Some(Status::Ok));
    assert_eq!(statuses.get("account claude").copied(), Some(Status::Ok));
    assert_eq!(statuses.get("account `old`").copied(), Some(Status::Fail));
    Ok(())
}

#[test]
fn antigravity_agents_match_shed_antigravity_acp_provider() -> Result<()> {
    let statuses = shed_account_statuses(
        json!([
            {"provider": "antigravity-acp", "name": "work", "flow": {"state": "signed_in", "since": 1, "row": "r"}},
            {"provider": "antigravity-acp", "name": "work-syn", "flow": {"state": "signed_in", "since": 1, "row": "r"}}
        ]),
        RepoConfig {
            agent: "antigravity".into(),
            review_agent: Some("antigravity-acp".into()),
            account: Some("work".into()),
            ..RepoConfig::default()
        },
    )?;
    assert_eq!(statuses.get("shed").copied(), Some(Status::Ok));
    assert_eq!(statuses.get("account antigravity-acp").copied(), Some(Status::Ok));
    assert_eq!(statuses.get("account antigravity"), None);
    assert_eq!(statuses.get("account `work`").copied(), Some(Status::Ok));
    Ok(())
}
