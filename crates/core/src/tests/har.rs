//! Ratchet S9 (`speed-app` network leg) end-to-end tests:
//! - Weekly `speed-app` run with `[network]` HAR capture, metric seeding, budget reporting, and repro bug filing
//! - PR `ratchet` check part with `[network]` A/B, hard budget breaches, finding dedupe, and held-value advance on merge
//! - Verify lane `$DROVER_HAR_DIR` injection and post-verify scrubbing + filing for verify & `## Explore` HAR dirs
//! - `PUBLIC_FINDING` guard on GitHub repos and `private_names` scrubbing
//! - Real `GitLab::ab_network` against a two-commit git checkout

use super::{acted, demo_service_with, finish};
use crate::config::{Config, Playbook, ProviderKind, RepoConfig, ScheduledJobConfig};
use crate::db::Store;
use crate::drive::WorktreeManager;
use crate::har::{self, EVENT_HAR_FINDING};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry};
use crate::ratchet::check::tests::FakeLab;
use crate::ratchet::check::Lab;
use crate::ratchet::lab::GitLab;
use crate::ratchet::measure::NetworkAb;
use crate::ratchet::recipe::{Better, Network};
use crate::ratchet::store;
use crate::ratchet::verdict::Row;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

struct NetworkWorktree {
    root: PathBuf,
    recipe: String,
    network_ab: Mutex<Option<NetworkAb>>,
}

impl NetworkWorktree {
    fn new(name: &str, recipe: &str, network_ab: Option<NetworkAb>) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("drv-har-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            recipe: recipe.to_string(),
            network_ab: Mutex::new(network_ab),
        })
    }

    fn ensure_subdir(&self, rel: &str) -> Result<PathBuf> {
        let dir = self.root.join(rel);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn set_network_ab(&self, ab: Option<NetworkAb>) -> Result<()> {
        *self
            .network_ab
            .lock()
            .map_err(|_| anyhow!("network_ab mutex poisoned"))? = ab;
        Ok(())
    }
}

impl Drop for NetworkWorktree {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

impl WorktreeManager for NetworkWorktree {
    fn prepare(&self, _r: &str, _c: &RepoConfig, issue: u64, _b: &str) -> Result<PathBuf> {
        self.ensure_subdir(&format!("issue-{issue}"))
    }

    fn issue_worktree(&self, _r: &str, _c: &RepoConfig, issue: u64) -> Option<PathBuf> {
        Some(self.root.join(format!("issue-{issue}")))
    }

    fn run_checks(&self, _cwd: &Path, _cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _r: &str, _c: &RepoConfig, job: &str) -> Result<PathBuf> {
        self.ensure_subdir(&format!("job-{job}"))
    }

    fn ratchet_lab(
        &self,
        _c: &RepoConfig,
        _cwd: &Path,
        _fixed_bugs: std::collections::BTreeSet<u64>,
    ) -> Option<Box<dyn Lab>> {
        Some(Box::new(FakeLab {
            recipes: [("speed-app".to_string(), self.recipe.clone())].into_iter().collect(),
            values: BTreeMap::new(),
            changed: vec![],
            measured: vec![],
            broken: vec![],
            network_ab: self.network_ab.lock().ok().and_then(|g| g.clone()),
            law_change: None,
        }))
    }
}

fn har_entry(url: &str, time_ms: f64, size: u64, req_hdrs: &[(&str, &str)], resp_hdrs: &[(&str, &str)]) -> Value {
    let hdrs = |xs: &[(&str, &str)]| {
        xs.iter()
            .map(|(k, v)| json!({ "name": k, "value": v }))
            .collect::<Vec<_>>()
    };
    json!({
        "startedDateTime": "2026-12-20T00:00:00.000Z",
        "time": time_ms,
        "request": { "method": "GET", "url": url, "headers": hdrs(req_hdrs), "queryString": [] },
        "response": { "status": 200, "headers": hdrs(resp_hdrs), "content": { "size": size }, "bodySize": size }
    })
}

fn har_doc(entries: &[Value]) -> String {
    json!({ "log": { "version": "1.2", "entries": entries } }).to_string()
}

fn speed_repo_cfg() -> RepoConfig {
    let job = ScheduledJobConfig {
        kind: "ratchet".into(),
        interval_secs: Some(7 * 86_400),
        prompt: Some("Cut frontend network requests and bytes.".into()),
        ratchet: true,
        playbook: Some(Playbook::Perf),
        ..ScheduledJobConfig::default()
    };
    RepoConfig {
        job: [("speed-app".to_string(), job)].into_iter().collect(),
        ..RepoConfig::default()
    }
}

fn sample_raw_har_with_issues() -> String {
    let mut entries = vec![
        har_entry(
            "https://app.example/api/profile?api_key=raw_secret_value_123",
            120.0,
            500,
            &[("Authorization", "Bearer sk_live_top_secret_999")],
            &[("Set-Cookie", "sid=super_secret_cookie_val; Path=/")],
        ),
        har_entry("https://app.example/api/export", 600.0, 3_000_000, &[], &[]),
    ];
    for i in 1..=5 {
        entries.push(har_entry(
            &format!("https://app.example/api/items/{i}"),
            20.0,
            50,
            &[],
            &[],
        ));
    }
    har_doc(&entries)
}

fn assert_repro_bugs_scrubbed_and_front(svc: &DroverService, host: &FakeHost, weekly_num: u64) -> Result<()> {
    let repros: Vec<_> = host
        .list_issues(false)?
        .into_iter()
        .filter(|i| i.labels.iter().any(|l| l == "repro"))
        .collect();
    assert!(repros.len() >= 4, "expected >=4 repro bugs, got {repros:?}");
    let queue = svc.queue_list(Some("demo"), false)?;
    let weekly_pos = queue
        .iter()
        .position(|e| e.issue == weekly_num)
        .ok_or_else(|| anyhow!("weekly issue not queued"))?;
    for bug in &repros {
        assert!(bug.body.contains("Proof: run"), "{}", bug.body);
        for raw in [
            "sk_live_top_secret_999",
            "raw_secret_value_123",
            "super_secret_cookie_val",
        ] {
            assert!(!bug.body.contains(raw), "leaked {raw} in #{}: {}", bug.number, bug.body);
        }
        let bug_pos = queue
            .iter()
            .position(|e| e.issue == bug.number)
            .ok_or_else(|| anyhow!("repro #{} not queued", bug.number))?;
        assert!(bug_pos < weekly_pos);
    }
    Ok(())
}

#[test]
fn speed_app_weekly_run_captures_hars_seeds_network_metrics_and_files_repro_bugs() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("weekly", "", None)?);
    let (svc, host, _lanes) = demo_service_with(speed_repo_cfg(), wt.clone())?;
    let job_dir = wt.ensure_subdir("job-speed-app")?;
    let recipe_dir = job_dir.join(".drover/ratchet");
    std::fs::create_dir_all(&recipe_dir)?;
    std::fs::write(job_dir.join("fixture.har"), sample_raw_har_with_issues())?;
    let recipe = "[network]\ncapture = \"cp fixture.har \\\"$DROVER_HAR_DIR/home.har\\\"\"\n\
                  runs = 2\nslow_ms = 500\nallow_hosts = [\"app.example\"]\nmax_requests = 4\n";
    std::fs::write(recipe_dir.join("speed-app.toml"), recipe)?;

    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert!(reports.iter().any(|r| r.job == "speed-app" && r.status == "filed"));

    assert_eq!(
        svc.with_store_ro(|s| store::held(s, "demo", "speed-app", "net-requests"))??
            .map(|h| h.value),
        Some(7.0)
    );
    assert_eq!(
        svc.with_store_ro(|s| store::held(s, "demo", "speed-app", "net-requests:home"))??
            .map(|h| h.value),
        Some(7.0)
    );
    assert_eq!(
        svc.with_store_ro(|s| store::held(s, "demo", "speed-app", "net-slow"))??
            .map(|h| h.value),
        Some(1.0)
    );

    let issues = host.list_issues(false)?;
    let weekly = issues
        .iter()
        .find(|i| i.title.starts_with("speed-app: demo week of "))
        .ok_or_else(|| anyhow!("weekly issue missing"))?;
    assert!(weekly.body.contains("net-requests") && weekly.body.contains("## Network budgets exceeded"));
    assert_repro_bugs_scrubbed_and_front(&svc, &host, weekly.number)?;

    let lines = crate::ratchet::job::measure(&job_dir, "speed-app", Some("net-requests"), 1)?;
    assert_eq!(lines.first().map(|l| l.median), Some(7.0));
    Ok(())
}

fn net_row(base: f64, head: f64) -> Row {
    Row {
        job: "speed-app".into(),
        metric: "net-requests".into(),
        unit: "reqs".into(),
        better: Better::Lower,
        base,
        head,
        band_pct: 5.0,
        runs: 1,
    }
}

fn setup_net_pr(svc: &DroverService, host: &FakeHost, lanes: &FakeLaneRunner) -> Result<u64> {
    svc.with_store(|s| {
        store::record_run(
            s,
            "demo",
            "speed-app",
            "base0",
            "mini",
            &[store::Measured {
                metric: "net-requests".into(),
                unit: "reqs".into(),
                better: Better::Lower,
                value: 5.0,
                band_pct: 5.0,
            }],
            "test",
        )
    })?;
    let issue = host.create_issue("speed-app: demo week of 2026-12-14", "", &[])?;
    svc.with_store(|s| store::record_job_issue(s, "demo", "speed-app", issue.number, Some("perf"), "test"))?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let pr = host.create_pr(
        "Cut requests",
        "Fixes #1\n\n## Biggest idea\nWhole goal: not possible:\n```\nx\n```\n```\ny\n```\n",
        "drover/issue-1",
        "staging",
    )?;
    finish(lanes, "drv-demo-1-impl", "done")?;
    Ok(pr.number)
}

#[test]
fn pr_ratchet_check_enforces_network_budgets_dedupes_findings_and_moves_held_on_merge() -> Result<()> {
    let recipe =
        "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_requests = 2\nallow_hosts = [\"app.example\"]\n";
    let bad_har = har_doc(&[
        har_entry("https://app.example/a", 50.0, 50, &[], &[]),
        har_entry("https://tracker.evil/pixel", 100.0, 50, &[], &[]),
        har_entry("https://app.example/b", 50.0, 50, &[], &[]),
    ]);
    let wt = Arc::new(NetworkWorktree::new(
        "pr-net",
        recipe,
        Some(NetworkAb {
            rows: vec![net_row(5.0, 3.0)],
            base_runs: Vec::new(),
            head_runs: vec![vec![har::scrub_json("home", &bad_har)?]],
        }),
    )?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let pr_num = setup_net_pr(&svc, &host, &lanes)?;
    let repro_count = || -> Result<usize> {
        Ok(host
            .list_issues(true)?
            .iter()
            .filter(|i| i.labels.iter().any(|l| l == "repro"))
            .count())
    };

    let set_head = |ch: &str| {
        host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr_num) {
                p.head_sha = ch.repeat(40);
            }
        })
    };

    let fail_msg = format!("PR #{pr_num} checks failed");
    let pass_msg = format!("PR #{pr_num} checks passed");
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, &fail_msg));
    assert_eq!(repro_count()?, 1);

    // Re-running checks at the exact same breached head SHA must stay red (cached breach preserved).
    host.with_state(|s| s.checks.clear())?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, &fail_msg));
    assert_eq!(repro_count()?, 1);

    // Second head with same finding dedupes against the already-open repro bug.
    set_head("b")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, &fail_msg));
    assert_eq!(repro_count()?, 1);

    // Clean head within budget passes, merges, and moves held net-requests to 1.
    let clean_har = har_doc(&[har_entry("https://app.example/a", 40.0, 50, &[], &[])]);
    wt.set_network_ab(Some(NetworkAb {
        rows: vec![net_row(5.0, 1.0)],
        base_runs: Vec::new(),
        head_runs: vec![vec![har::scrub_json("home", &clean_har)?]],
    }))?;
    set_head("c")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, &pass_msg));
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "merged PR"));
    assert_eq!(
        svc.with_store_ro(|s| store::held(s, "demo", "speed-app", "net-requests"))??
            .map(|h| h.value),
        Some(1.0)
    );
    Ok(())
}

fn spawn_verify_lane(
    svc: &DroverService,
    host: &FakeHost,
    lanes: &FakeLaneRunner,
    issue_cwd: &Path,
) -> Result<PathBuf> {
    let issue = host.create_issue("Add dashboard", "Render dashboard", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    std::fs::create_dir_all(issue_cwd.join(".drover"))?;
    std::fs::write(
        issue_cwd.join(".drover/verify.md"),
        "# Verify\n\n## Explore\n\nHAR directory: .verify-explore-hars\n",
    )?;
    host.create_pr("Add dashboard", "Fixes #1", "drover/issue-1", "staging")?;
    finish(lanes, "drv-demo-1-impl", "done")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned verify"));
    Ok(har::resolve_verify_har_dir(issue_cwd))
}

#[test]
fn verify_lane_injects_har_dir_and_harvest_scrubs_verify_and_explore_hars() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("verify-har", "", None)?);
    let (svc, host, lanes) = demo_service_with(
        RepoConfig {
            roles: vec!["impl".into(), "rev".into(), "verify".into()],
            ..RepoConfig::default()
        },
        wt.clone(),
    )?;
    let issue_cwd = wt.root.join("issue-1");
    let verify_dir = spawn_verify_lane(&svc, &host, &lanes, &issue_cwd)?;

    let spec = lanes
        .with_state(|s| s.spawned.iter().find(|l| l.name == "drv-demo-1-verify").cloned())?
        .ok_or_else(|| anyhow!("verify lane not spawned"))?;
    assert_eq!(
        spec.env.get(har::HAR_DIR_ENV).map(String::as_str),
        Some(verify_dir.to_string_lossy().as_ref())
    );
    assert!(spec.prompt.contains(har::HAR_DIR_ENV));

    std::fs::create_dir_all(&verify_dir)?;
    let verify_har = verify_dir.join("login.har");
    std::fs::write(
        &verify_har,
        har_doc(&[har_entry(
            "https://app.example/login?token=verify_secret_tok",
            80.0,
            100,
            &[("Authorization", "Bearer raw_verify_bearer")],
            &[],
        )]),
    )?;
    let explore_dir = issue_cwd.join(".verify-explore-hars");
    std::fs::create_dir_all(&explore_dir)?;
    std::fs::write(
        explore_dir.join("browse.har"),
        har_doc(&[har_entry(
            "https://app.example/browse",
            40.0,
            100,
            &[],
            &[
                ("Access-Control-Allow-Origin", "*"),
                ("Access-Control-Allow-Credentials", "true"),
            ],
        )]),
    )?;

    finish(&lanes, "drv-demo-1-verify", "VERDICT: PASS")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "filed HAR finding"));

    let scrubbed = std::fs::read_to_string(&verify_har)?;
    assert!(!scrubbed.contains("verify_secret_tok") && !scrubbed.contains("raw_verify_bearer"));
    assert!(scrubbed.contains("<redacted>"));
    let repros = host
        .list_issues(true)?
        .into_iter()
        .filter(|i| i.labels.iter().any(|l| l == "repro"))
        .count();
    assert_eq!(repros, 2);
    drop(std::fs::remove_dir_all(&verify_dir));
    Ok(())
}

fn public_github_service() -> Result<(DroverService, FakeHost)> {
    let fake_host = FakeHost::new();
    let host_clone = fake_host.clone();
    let mut repos = BTreeMap::new();
    repos.insert(
        "pub".to_string(),
        RepoConfig {
            provider: ProviderKind::Github,
            slug: "org/pub".into(),
            private_names: vec!["secret-codename".into()],
            ..RepoConfig::default()
        },
    );
    let svc = DroverService::with_components(
        Config {
            repo: repos,
            ..Config::default()
        },
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(super::DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    Ok((svc, fake_host))
}

#[test]
fn public_github_tracker_holds_security_findings_and_scrubs_private_names() -> Result<()> {
    let (svc, fake_host) = public_github_service()?;
    let mut entries = vec![har_entry(
        "https://app.example/auth?token=leaked_value",
        50.0,
        50,
        &[],
        &[],
    )];
    for i in 1..=5 {
        entries.push(har_entry(
            &format!("https://app.example/secret-codename/items/{i}"),
            20.0,
            50,
            &[],
            &[],
        ));
    }
    let scrubbed = har::scrub_json("home", &har_doc(&entries))?;
    let findings: Vec<_> = har::findings(&[scrubbed], &har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    assert_eq!(findings.len(), 2);

    let first = har::file_findings(&svc, "pub", &findings, "test")?;
    assert!(first.iter().any(|f| f.held_public && !f.deduped && f.issue.is_none()));
    assert!(first.iter().any(|f| !f.held_public && !f.deduped && f.issue.is_some()));

    let gh_issues = fake_host.list_issues(true)?;
    assert_eq!(gh_issues.len(), 1);
    let n_plus_one = gh_issues.first().ok_or_else(|| anyhow!("missing issue"))?;
    assert!(!n_plus_one.title.contains("secret-codename") && !n_plus_one.body.contains("secret-codename"));
    assert_eq!(svc.list_asks(Some("pub"), true)?.len(), 1);
    assert!(svc
        .recent_events(Some("pub"), 50)?
        .iter()
        .any(|e| e.kind == EVENT_HAR_FINDING && e.data.get("held").and_then(|v| v.as_str()) == Some("public")));

    let second = har::file_findings(&svc, "pub", &findings, "test")?;
    assert!(second.iter().all(|f| f.deduped));
    assert_eq!(svc.list_asks(Some("pub"), true)?.len(), 1);
    assert_eq!(fake_host.list_issues(true)?.len(), 1);
    Ok(())
}

#[test]
fn public_tracker_security_alert_dedupe_requires_exact_key_match() -> Result<()> {
    let (svc, fake_host) = public_github_service()?;
    let mk_unknown = |screen: &str, path: &str| {
        (
            har::HarFinding {
                kind: har::Unsafe::UnknownHost,
                screen: screen.into(),
                host: "evil.example".into(),
                path: path.into(),
                entry: r#"{"request":{"method":"GET","url":"https://evil.example/x"}}"#.into(),
            },
            None,
        )
    };
    let mk_secret = |screen: &str, param: &str| {
        (
            har::HarFinding {
                kind: har::Unsafe::SecretInUrl { param: param.into() },
                screen: screen.into(),
                host: "app.example".into(),
                path: "/auth".into(),
                entry: r#"{"request":{"method":"GET","url":"https://app.example/auth"}}"#.into(),
            },
            None,
        )
    };

    // File `/users/123` first, then prefix-overlapping `/users/12`, plus `token2` before `token`
    // and a path containing `): ` before its prefix. None may suppress a distinct alert.
    let first_batch = vec![
        mk_unknown("home", "/users/123"),
        mk_unknown("home", "/users/12"),
        mk_unknown("home", "/users/12): extra"),
        mk_secret("home", "token2"),
        mk_secret("home", "token"),
    ];
    let first = har::file_findings(&svc, "pub", &first_batch, "test")?;
    assert_eq!(first.len(), 5);
    assert!(
        first.iter().all(|f| f.held_public && !f.deduped && f.issue.is_none()),
        "every distinct finding must open its own public-tracker ask: {first:?}"
    );
    assert_eq!(svc.list_asks(Some("pub"), true)?.len(), 5);
    assert_eq!(fake_host.list_issues(true)?.len(), 0);

    // Re-filing the exact same keys (including from a different screen) must dedupe all 5.
    let repeat_batch = vec![
        mk_unknown("profile", "/users/123"),
        mk_unknown("profile", "/users/12"),
        mk_unknown("profile", "/users/12): extra"),
        mk_secret("profile", "token2"),
        mk_secret("profile", "token"),
    ];
    let second = har::file_findings(&svc, "pub", &repeat_batch, "test")?;
    assert!(
        second.iter().all(|f| f.held_public && f.deduped && f.issue.is_none()),
        "exact duplicate keys must dedupe cleanly: {second:?}"
    );
    assert_eq!(svc.list_asks(Some("pub"), true)?.len(), 5);
    assert_eq!(fake_host.list_issues(true)?.len(), 0);
    Ok(())
}

fn git_in(dir: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", super::test_git_config())
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("git {:?}: {}", args, String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

#[test]
fn git_lab_ab_network_measures_real_base_and_head_har_captures() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drv-git-ab-net-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    let make_har = |n: usize| {
        let entries: Vec<_> = (0..n)
            .map(|i| har_entry(&format!("https://app.example/r/{i}"), 50.0, 100, &[], &[]))
            .collect();
        har_doc(&entries)
    };

    git_in(&dir, &["init", "-b", "staging"])?;
    std::fs::write(dir.join("sample.har"), make_har(4))?;
    git_in(&dir, &["add", "."])?;
    git_in(&dir, &["commit", "-m", "base"])?;
    git_in(&dir, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
    git_in(&dir, &["checkout", "-b", "drover/issue-1"])?;
    std::fs::write(dir.join("sample.har"), make_har(2))?;
    git_in(&dir, &["add", "."])?;
    git_in(&dir, &["commit", "-m", "head"])?;

    let mut lab = GitLab::new(&dir, "staging", 2, 2);
    let net = Network {
        capture: "cp sample.har \"$DROVER_HAR_DIR/home.har\"".into(),
        runs: 2,
        budget_secs: Some(30),
        noise_pct: 5.0,
        slow_ms: 500,
        allow_hosts: vec!["app.example".into()],
        unbounded_bytes: 1_048_576,
        n_plus_one_threshold: 5,
        max_requests: None,
        max_bytes: None,
        max_dupes: None,
        max_slow: None,
        max_waterfall_ms: None,
    };
    let ab = lab.ab_network("speed-app", &net)?;
    let reqs = ab
        .rows
        .iter()
        .find(|r| r.metric == "net-requests")
        .ok_or_else(|| anyhow!("net-requests row missing"))?;
    assert_eq!(
        (reqs.base, reqs.head, ab.base_runs.len(), ab.head_runs.len()),
        (4.0, 2.0, 2, 2)
    );
    drop(lab);
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn distinct_findings_on_same_endpoint_are_all_filed_and_deduped_independently() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("dedupe-same-ep", "", None)?);
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let raw = har_doc(&[har_entry(
        "https://app.example/login?token=secret_tok_1&api_key=secret_key_2",
        50.0,
        200,
        &[("Referer", "https://app.example/prev?token=plainsecret42")],
        &[
            ("Set-Cookie", "a=val_a; Path=/"),
            ("Set-Cookie", "b=val_b; Path=/"),
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Credentials", "true"),
            ("Location", "https://app.example/next?api_key=plainloc99"),
        ],
    )]);
    let scrubbed = har::scrub_json("login", &raw)?;
    let findings: Vec<_> = har::findings(&[scrubbed], &har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    // Expect 5 distinct findings on /login: 2 SecretInUrl (api_key, token) + 2 LooseCookie (a, b) + 1 WildcardCors.
    assert_eq!(findings.len(), 5, "{findings:?}");

    let first = har::file_findings(&svc, "demo", &findings, "test")?;
    assert_eq!(first.len(), 5);
    assert!(first.iter().all(|f| !f.deduped && f.issue.is_some()), "{first:?}");
    let open = host.list_issues(true)?;
    assert_eq!(open.len(), 5, "all 5 distinct findings must produce separate issues");
    for issue in &open {
        for secret in [
            "plainsecret42",
            "plainloc99",
            "secret_tok_1",
            "secret_key_2",
            "val_a",
            "val_b",
        ] {
            assert!(
                !issue.body.contains(secret),
                "leaked `{secret}` in #{}: {}",
                issue.number,
                issue.body
            );
        }
    }

    let second = har::file_findings(&svc, "demo", &findings, "test")?;
    assert!(second.iter().all(|f| f.deduped), "rerun must dedupe all 5: {second:?}");
    assert_eq!(host.list_issues(true)?.len(), 5);
    Ok(())
}

#[test]
fn best_effort_har_filing_continues_past_public_leak_without_aborting() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("best-effort", "", None)?);
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let bad = har::HarFinding {
        kind: har::Unsafe::UnknownHost,
        screen: "home".into(),
        host: "evil.example".into(),
        path: "/leak".into(),
        entry: r#"{"request":{"headers":[{"name":"Referer","value":"https://app.example/cb?token=plainsecret42"}]}}"#
            .into(),
    };
    let good = har::HarFinding {
        kind: har::Unsafe::WildcardCorsWithCredentials,
        screen: "home".into(),
        host: "app.example".into(),
        path: "/api".into(),
        entry: r#"{"request":{"url":"https://app.example/api"}}"#.into(),
    };
    let (filed, errs) = har::file_findings_best_effort(
        "demo",
        &RepoConfig::default(),
        svc.store_access(),
        &host,
        &[(bad, None), (good, None)],
        "test",
    );
    assert_eq!(
        errs.len(),
        1,
        "PUBLIC_LEAK refusal should be captured as an error: {errs:?}"
    );
    assert!(errs.first().is_some_and(|e| e.contains("PUBLIC_LEAK")), "{errs:?}");
    assert_eq!(
        filed.len(),
        1,
        "valid finding after bad one must still be filed: {filed:?}"
    );
    assert_eq!(host.list_issues(true)?.len(), 1);
    Ok(())
}

#[test]
fn second_verify_round_clears_old_hars_so_closed_findings_are_not_refiled() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("verify-rounds", "", None)?);
    let cfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        ..RepoConfig::default()
    };
    let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
    let verify_dir = spawn_verify_lane(&svc, &host, &lanes, &wt.root.join("issue-1"))?;
    std::fs::create_dir_all(&verify_dir)?;
    let stale_har = verify_dir.join("old-screen.har");
    std::fs::write(
        &stale_har,
        har_doc(&[har_entry(
            "https://app.example/old?token=round1_secret",
            40.0,
            100,
            &[],
            &[],
        )]),
    )?;

    // Round 1 verify fails and files the finding; close the repro bug as fixed before round 2.
    finish(&lanes, "drv-demo-1-verify", "VERDICT: FAIL")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "filed HAR finding"));
    let repro_num = host
        .list_issues(true)?
        .into_iter()
        .find(|i| i.labels.iter().any(|l| l == "repro"))
        .ok_or_else(|| anyhow!("missing repro"))?
        .number;
    host.close_issue(repro_num)?;

    // Advance PR to a new head, pass review, and spawn round 2 verify.
    svc.drive_now(Some("demo"), "test")?; // spawns fix lane
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&1) {
            p.head_sha = "d".repeat(40);
        }
    })?;
    finish(&lanes, "drv-demo-1-fix", "fixed")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned verify"));
    assert!(!stale_har.exists(), "stale HAR from round 1 must be cleared on round 2");

    // Round 2 verify writes no new bad HAR -> closed finding must NOT be re-filed.
    finish(&lanes, "drv-demo-1-verify", "VERDICT: PASS")?;
    svc.drive_now(Some("demo"), "test")?;
    let reopened = host
        .list_issues(true)?
        .into_iter()
        .filter(|i| i.labels.iter().any(|l| l == "repro"))
        .count();
    assert_eq!(reopened, 0, "closed finding from round 1 must not be re-filed");
    drop(std::fs::remove_dir_all(&verify_dir));
    Ok(())
}

#[test]
fn housekeep_prunes_completed_and_orphaned_har_dirs() -> Result<()> {
    let work_dir = std::env::temp_dir().join(format!("drv-har-hk-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&work_dir));
    let repo_dir = work_dir.join("demo");
    std::fs::create_dir_all(repo_dir.join("issue-10"))?;
    std::fs::create_dir_all(repo_dir.join("issue-10-har"))?;
    std::fs::write(repo_dir.join("issue-10-har/home.har"), "{}")?;
    std::fs::create_dir_all(repo_dir.join("issue-11-har"))?;
    std::fs::write(repo_dir.join("issue-11-har/orphan.har"), "{}")?;
    std::fs::create_dir_all(repo_dir.join("issue-12"))?;
    std::fs::create_dir_all(repo_dir.join("issue-12-har"))?;
    let store = Store::open_memory()?;
    store.queue_add("demo", 12, None, None, "test")?;
    let cfg = Config {
        work_dir: work_dir.clone(),
        ..Config::default()
    };
    let hk = crate::ops::housekeep(&cfg, &store, &[], "test")?;
    assert!(!repo_dir.join("issue-10").exists());
    assert!(
        !repo_dir.join("issue-10-har").exists(),
        "completed worktree HAR dir must be pruned: {hk:?}"
    );
    assert!(
        !repo_dir.join("issue-11-har").exists(),
        "orphaned HAR dir must be pruned: {hk:?}"
    );
    assert!(
        repo_dir.join("issue-12-har").exists(),
        "active issue HAR dir must be kept"
    );
    drop(std::fs::remove_dir_all(&work_dir));
    Ok(())
}

#[test]
fn public_github_filing_never_discloses_security_findings_through_performance_entries() -> Result<()> {
    let (svc, fake_host) = public_github_service()?;
    let raw = har_doc(&[
        // Same entry has SecretInUrl (%74oken), WildcardCorsWithCredentials, LooseCookie, AND UnboundedResponse.
        har_entry(
            "https://app.example/api/export?%74oken=query-canary",
            100.0,
            3_000_000,
            &[],
            &[
                ("Access-Control-Allow-Origin", "*"),
                ("Access-Control-Allow-Credentials", "true"),
                ("Set-Cookie", "sid=cookie-canary; Path=/"),
            ],
        ),
        // Same entry has UnknownHost AND UnboundedResponse -> must be held on public tracker.
        har_entry("https://secret-vendor.test/blob", 50.0, 3_000_000, &[], &[]),
        // Same entry has MixedContent AND UnboundedResponse -> must be held on public tracker.
        har_entry("http://app.example/plain-blob", 50.0, 3_000_000, &[], &[]),
    ]);
    let scrubbed = har::scrub_json("home", &raw)?;
    let findings: Vec<_> = har::findings(&[scrubbed], &har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();

    let results = har::file_findings(&svc, "pub", &findings, "test")?;
    let gh_issues = fake_host.list_issues(true)?;
    assert_eq!(
        gh_issues.len(),
        1,
        "only the safe app.example UnboundedResponse should be filed publicly: {gh_issues:?}"
    );
    let public_issue = gh_issues.first().ok_or_else(|| anyhow!("missing public issue"))?;
    assert!(
        public_issue.title.contains("unbounded-response"),
        "{}",
        public_issue.title
    );
    for forbidden in [
        "Access-Control-Allow-Credentials",
        "Access-Control-Allow-Origin",
        "Set-Cookie",
        "query-canary",
        "cookie-canary",
        "%74oken",
        "secret-vendor.test",
        "plain-blob",
    ] {
        assert!(
            !public_issue.body.contains(forbidden),
            "public issue disclosed `{forbidden}`:\n{}",
            public_issue.body
        );
    }
    assert!(
        results.iter().filter(|r| r.held_public).count() >= 6,
        "security findings + UnknownHost/MixedContent-tainted perf findings must be held: {results:?}"
    );
    Ok(())
}

#[test]
fn url_path_token_is_scrubbed_held_on_public_tracker_and_blocked_by_public_leak() -> Result<()> {
    let (svc, fake_host) = public_github_service()?;
    let token = concat!("ghp_", "1234567890abcdef1234");
    let raw = har_doc(&[har_entry(
        &format!("https://app.example/v1/{token}/export"),
        100.0,
        3_000_000,
        &[],
        &[],
    )]);
    let scrubbed = har::scrub_json("home", &raw)?;
    let findings: Vec<_> = har::findings(&[scrubbed], &har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    assert!(
        findings
            .iter()
            .any(|(f, _)| matches!(&f.kind, har::Unsafe::SecretInUrl { param } if param == "path")),
        "expected SecretInUrl for URL path token: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|(f, _)| matches!(f.kind, har::Unsafe::UnboundedResponse { .. })),
        "expected UnboundedResponse finding: {findings:?}"
    );
    for (f, _) in &findings {
        assert!(!f.path.contains(token), "token leaked in finding path: {}", f.path);
        assert!(!f.entry.contains(token), "token leaked in finding entry: {}", f.entry);
    }

    let results = har::file_findings(&svc, "pub", &findings, "test")?;
    assert!(
        fake_host.list_issues(true)?.is_empty(),
        "public tracker must hold both SecretInUrl and path-redacted UnboundedResponse: {results:?}"
    );
    assert!(results.iter().all(|r| r.held_public), "{results:?}");

    // Even if a raw unscrubbed performance finding reaches the filing layer, PUBLIC_LEAK must refuse it.
    let raw_perf = har::HarFinding {
        kind: har::Unsafe::UnboundedResponse {
            bytes: 3_000_000,
            limit: 2_000_000,
        },
        screen: "home".into(),
        host: "app.example".into(),
        path: format!("/v1/{token}/export"),
        entry: format!(r#"{{"request":{{"method":"GET","url":"https://app.example/v1/{token}/export"}}}}"#),
    };
    let err = har::file_findings(&svc, "pub", &[(raw_perf, None)], "test")
        .err()
        .ok_or_else(|| anyhow!("raw URL path token must be refused by PUBLIC_LEAK"))?;
    assert!(err.to_string().contains("PUBLIC_LEAK"), "{err:#}");
    assert_eq!(fake_host.list_issues(true)?.len(), 0);
    Ok(())
}

#[test]
fn drive_harvest_never_exposes_raw_secrets_in_malformed_har_errors() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("malformed-harvest", "", None)?);
    let cfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        ..RepoConfig::default()
    };
    let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
    let verify_dir = spawn_verify_lane(&svc, &host, &lanes, &wt.root.join("issue-1"))?;
    std::fs::create_dir_all(&verify_dir)?;
    let bad_har = verify_dir.join("bad.har");
    std::fs::write(
        &bad_har,
        r#"{"log":{"entries":[{"request":{"cookies":"session=CanarySensitive42","method":"POST","url":"https://app.example/"},"response":{"status":200}}]}}"#,
    )?;

    finish(&lanes, "drv-demo-1-verify", "VERDICT: PASS")?;
    let rep = svc.drive_now(Some("demo"), "test")?;
    assert!(!bad_har.exists(), "raw malformed HAR must be deleted by drive harvest");
    assert!(
        acted(&rep, "HAR scrub in"),
        "drive report should record HAR scrub failure: {rep:?}"
    );
    for r in &rep {
        for action in &r.actions {
            assert!(
                !action.contains("CanarySensitive42") && !action.contains("session="),
                "drive action leaked raw HAR secret: {action}"
            );
        }
    }
    Ok(())
}

#[test]
fn public_tracker_holds_url_userinfo_and_blocks_raw_multipart_secret_leak() -> Result<()> {
    let (svc, fake_host) = public_github_service()?;
    let raw = har_doc(&[har_entry("https://user:password@app.example/", 25.0, 200, &[], &[])]);
    let scrubbed = har::scrub_json("home", &raw)?;
    let findings: Vec<_> = har::findings(&[scrubbed], &har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    assert!(
        findings
            .iter()
            .any(|(f, _)| matches!(&f.kind, har::Unsafe::SecretInUrl { param } if param == "userinfo")),
        "expected SecretInUrl userinfo finding: {findings:?}"
    );
    let results = har::file_findings(&svc, "pub", &findings, "test")?;
    assert!(fake_host.list_issues(true)?.is_empty(), "{results:?}");
    assert!(results.iter().all(|r| r.held_public), "{results:?}");

    let raw_mp = har::HarFinding {
        kind: har::Unsafe::UnboundedResponse {
            bytes: 3_000_000,
            limit: 2_000_000,
        },
        screen: "home".into(),
        host: "app.example".into(),
        path: "/upload".into(),
        entry: r#"{"request":{"method":"POST","url":"https://app.example/upload","postData":{"mimeType":"multipart/form-data; boundary=xyz","text":"--xyz\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nCanaryPass42\r\n--xyz--\r\n"}}}"#.into(),
    };
    let err = har::file_findings(&svc, "pub", &[(raw_mp, None)], "test")
        .err()
        .ok_or_else(|| anyhow!("unredacted multipart password must be refused by PUBLIC_LEAK"))?;
    assert!(err.to_string().contains("PUBLIC_LEAK"), "{err:#}");
    Ok(())
}

#[test]
fn signed_url_and_explicit_allowlist_are_held_on_public_tracker_and_guarded_by_public_leak() -> Result<()> {
    let sig = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let raw = har_doc(&[har_entry(
        &format!("https://other.example/export?X-Amz-Signature={sig}&X-Amz-Credential=demo"),
        40.0,
        3_500_000,
        &[],
        &[],
    )]);
    let scrubbed = har::scrub_json("home", &raw)?;
    let cfg = har::AnalysisConfig {
        allow_hosts: vec!["app.example".into()],
        ..har::AnalysisConfig::default()
    };
    let findings: Vec<_> = har::findings(&[scrubbed], &cfg)
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    assert_eq!(
        findings.len(),
        4,
        "expected 2 SecretInUrl + UnknownHost + UnboundedResponse: {findings:?}"
    );

    let (pub_svc, pub_host) = public_github_service()?;
    let results = har::file_findings(&pub_svc, "pub", &findings, "test")?;
    assert!(pub_host.list_issues(true)?.is_empty(), "{results:?}");
    assert!(results.iter().all(|r| r.held_public), "{results:?}");

    let wt = Arc::new(NetworkWorktree::new("signed-leak", "", None)?);
    let (priv_svc, _, _) = demo_service_with(RepoConfig::default(), wt)?;
    let raw_signed = har::HarFinding {
        kind: har::Unsafe::UnboundedResponse {
            bytes: 3_500_000,
            limit: 2_000_000,
        },
        screen: "home".into(),
        host: "other.example".into(),
        path: "/export".into(),
        entry: format!(
            r#"{{"request":{{"url":"https://other.example/export?X-Amz-Signature={sig}&X-Amz-Credential=demo"}}}}"#
        ),
    };
    let err = har::file_findings(&priv_svc, "demo", &[(raw_signed, None)], "test")
        .err()
        .ok_or_else(|| anyhow!("unredacted signed URL must be refused by PUBLIC_LEAK"))?;
    assert!(err.to_string().contains("PUBLIC_LEAK"), "{err:#}");
    Ok(())
}

const OAUTH_MULTILINE_COOKIE_HAR: &str = r#"{
    "log": {
        "version": "1.2",
        "entries": [{
            "startedDateTime": "2026-12-20T10:00:00.000Z",
            "time": 45.0,
            "request": {
                "method": "GET",
                "url": "https://app.example/oauth/callback?code=demoAuthCode&state=ok",
                "queryString": [
                    {"name": "code", "value": "demoAuthCode"},
                    {"name": "state", "value": "ok"}
                ]
            },
            "response": {
                "status": 200,
                "headers": [{
                    "name": "Set-Cookie",
                    "value": "sid=cookieSec1; Path=/; HttpOnly\ncsrf=cookieSec2; Path=/"
                }],
                "content": { "size": 3100000, "mimeType": "application/json" }
            }
        }]
    }
}"#;

#[test]
fn oauth_code_and_multiline_cookie_never_leak_to_public_issues() -> Result<()> {
    let scrubbed = har::scrub_json("oauth", OAUTH_MULTILINE_COOKIE_HAR)?;
    let report = har::analyze(
        std::slice::from_ref(&scrubbed),
        &har::AnalysisConfig {
            max_bytes: Some(2_000_000),
            ..har::AnalysisConfig::default()
        },
    );
    assert_eq!(report.bytes, 3_100_000);
    assert!(report.budget_breaches.iter().any(|b| b.metric == "net-bytes"));

    let findings: Vec<_> = report
        .findings
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    let (pub_svc, pub_host) = public_github_service()?;
    let results = har::file_findings(&pub_svc, "pub", &findings, "test")?;
    assert!(
        results.iter().any(|r| r.kind == "secret-in-url" && r.held_public),
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| r.kind == "loose-cookie" && r.held_public)
            .count(),
        2,
        "{results:?}"
    );

    let gh_issues = pub_host.list_issues(true)?;
    assert_eq!(
        gh_issues.len(),
        1,
        "only UnboundedResponse should be filed publicly: {gh_issues:?}"
    );
    let public_issue = gh_issues.first().ok_or_else(|| anyhow!("missing public issue"))?;
    for forbidden in [
        "demoAuthCode",
        "cookieSec1",
        "cookieSec2",
        "code=",
        "Set-Cookie",
        "<redacted>",
    ] {
        assert!(
            !public_issue.body.contains(forbidden),
            "public issue leaked `{forbidden}`:\n{}",
            public_issue.body
        );
    }
    Ok(())
}

#[test]
fn public_leak_blocks_unredacted_oauth_code_and_multiline_cookie() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("oauth-cookie-leak", "", None)?);
    let (priv_svc, _, _) = demo_service_with(RepoConfig::default(), wt)?;
    let raw_oauth = har::HarFinding {
        kind: har::Unsafe::UnboundedResponse {
            bytes: 3_100_000,
            limit: 2_000_000,
        },
        screen: "oauth".into(),
        host: "app.example".into(),
        path: "/oauth/callback".into(),
        entry: r#"{"request":{"url":"https://app.example/oauth/callback?code=demoAuthCode"}}"#.into(),
    };
    let oauth_err = har::file_findings(&priv_svc, "demo", &[(raw_oauth, None)], "test")
        .err()
        .ok_or_else(|| anyhow!("unredacted OAuth code must be refused by PUBLIC_LEAK"))?;
    assert!(oauth_err.to_string().contains("PUBLIC_LEAK"), "{oauth_err:#}");

    let raw_cookie = har::HarFinding {
        kind: har::Unsafe::LooseCookie {
            name: "csrf".into(),
            missing: vec!["Secure".into()],
        },
        screen: "oauth".into(),
        host: "app.example".into(),
        path: "/oauth/callback".into(),
        entry: r#"{"response":{"headers":[{"name":"Set-Cookie","value":"sid=<redacted>; Path=/\ncsrf=cookieSec2; Path=/"}]}}"#.into(),
    };
    let cookie_err = har::file_findings(&priv_svc, "demo", &[(raw_cookie, None)], "test")
        .err()
        .ok_or_else(|| anyhow!("unredacted second Set-Cookie must be refused by PUBLIC_LEAK"))?;
    assert!(cookie_err.to_string().contains("PUBLIC_LEAK"), "{cookie_err:#}");
    Ok(())
}

const R13_REDACTION_HAR: &str = r#"{
    "log": {
        "version": "1.2",
        "entries": [
            {
                "startedDateTime": "2026-12-20T10:00:00.000Z",
                "time": 45.0,
                "request": {
                    "method": "POST",
                    "url": "https://app.example/login",
                    "postData": { "mimeType": "application/json", "text": "{\"password\":\"canary1" }
                },
                "response": {
                    "status": 200,
                    "headers": [
                        { "name": "Access-Control-Allow-Origin", "value": "*" },
                        { "name": "Access-Control-Allow-Credentials", "value": "true" }
                    ],
                    "content": { "size": 60, "mimeType": "application/json", "text": "\"{\\\"password\\\":\\\"canary2\\\"}\"" }
                }
            },
            {
                "startedDateTime": "2026-12-20T10:00:01.000Z",
                "time": 50.0,
                "request": {
                    "method": "GET",
                    "url": "https://app.example/api/export?filter=%7B%22password%22%3A%22canary4%22%7D&page=1#/callback?code=canary5",
                    "queryString": [
                        { "name": "filter", "value": "%7B%22password%22%3A%22canary4%22%7D" },
                        { "name": "page", "value": "1" }
                    ]
                },
                "response": { "status": 200, "content": { "size": 3000000, "mimeType": "application/json" } }
            }
        ]
    }
}"#;

#[test]
fn truncated_json_and_encoded_query_fragment_never_leak_to_disk_or_public_issues() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drv-har-r13-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    let har_path = dir.join("export.har");
    std::fs::write(&har_path, R13_REDACTION_HAR)?;

    let scrubbed = har::scrub_dir(&dir, true)?;
    let saved = std::fs::read_to_string(&har_path)?;
    for canary in ["canary1", "canary2", "canary4", "canary5"] {
        assert!(!saved.contains(canary), "saved HAR leaked `{canary}`:\n{saved}");
    }
    let findings: Vec<_> = har::findings(&scrubbed, &har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    for (f, _) in &findings {
        for canary in ["canary1", "canary2", "canary4", "canary5"] {
            assert!(
                !f.entry.contains(canary),
                "finding entry leaked `{canary}`:\n{}",
                f.entry
            );
        }
    }

    let (pub_svc, pub_host) = public_github_service()?;
    let results = har::file_findings(&pub_svc, "pub", &findings, "test")?;
    assert!(results.iter().any(|r| r.kind == "secret-in-url" && r.held_public));
    let gh_issues = pub_host.list_issues(true)?;
    assert_eq!(
        gh_issues.len(),
        1,
        "only UnboundedResponse should be public: {gh_issues:?}"
    );
    let public_issue = gh_issues.first().ok_or_else(|| anyhow!("missing public issue"))?;
    for forbidden in [
        "canary1",
        "canary2",
        "canary4",
        "canary5",
        "filter=",
        "#/callback",
        "<redacted>",
    ] {
        assert!(
            !public_issue.body.contains(forbidden),
            "public issue leaked `{forbidden}`:\n{}",
            public_issue.body
        );
    }
    assert!(public_issue.body.contains("page=1"), "{}", public_issue.body);
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn cached_ratchet_rerun_retries_undelivered_findings_after_filing_failure() -> Result<()> {
    let recipe = "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nallow_hosts = [\"app.example\"]\n";
    let bad_har = har_doc(&[
        har_entry("https://app.example/a", 50.0, 50, &[], &[]),
        har_entry("https://tracker.evil/pixel", 100.0, 50, &[], &[]),
    ]);
    let wt = Arc::new(NetworkWorktree::new(
        "pr-net-retry",
        recipe,
        Some(NetworkAb {
            rows: vec![net_row(5.0, 2.0)],
            base_runs: Vec::new(),
            head_runs: vec![vec![har::scrub_json("home", &bad_har)?]],
        }),
    )?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let _pr_num = setup_net_pr(&svc, &host, &lanes)?;
    let repro_count = || -> Result<usize> {
        Ok(host
            .list_issues(true)?
            .iter()
            .filter(|i| i.labels.iter().any(|l| l == "repro"))
            .count())
    };

    // First run measures and caches, but host rejects filing the network repro bug.
    host.with_state(|s| s.fail_issue_title = Some("tracker.evil".into()))?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(repro_count()?, 0, "initial filing failure must leave 0 repro issues");

    // Disable network_ab so any re-measurement would fail; clear checks & outage and rerun same head.
    wt.set_network_ab(None)?;
    host.with_state(|s| {
        s.fail_issue_title = None;
        s.checks.clear();
    })?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert_eq!(
        repro_count()?,
        1,
        "cached rerun at same head/base must restore and deliver the pending finding"
    );

    // Subsequent cached rerun at the same head/base must not re-file once delivered.
    host.with_state(|s| s.checks.clear())?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert_eq!(repro_count()?, 1);
    Ok(())
}

const R15_XML_HTML_SESSION_HAR: &str = r#"{
    "log": {
        "version": "1.2",
        "entries": [{
            "startedDateTime": "2026-12-20T10:00:00.000Z",
            "time": 45.0,
            "request": {
                "method": "POST",
                "url": "https://app.example/login",
                "headers": [
                    { "name": "X-Session-Id", "value": "sessionCanary" }
                ],
                "postData": {
                    "mimeType": "application/xml",
                    "text": "<login><password>xmlCanary</password></login>"
                }
            },
            "response": {
                "status": 200,
                "content": {
                    "size": 3000000,
                    "mimeType": "text/html",
                    "text": "<input type=\"hidden\" name=\"csrf_token\" value=\"htmlCanary\">"
                }
            }
        }]
    }
}"#;

#[test]
fn xml_html_bodies_and_session_headers_never_survive_scrubbing_or_findings() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drv-har-r15-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    let har_path = dir.join("home.har");
    std::fs::write(&har_path, R15_XML_HTML_SESSION_HAR)?;

    let scrubbed = har::scrub_dir(&dir, true)?;
    let saved = std::fs::read_to_string(&har_path)?;
    for canary in ["sessionCanary", "xmlCanary", "htmlCanary"] {
        assert!(!saved.contains(canary), "rewritten HAR leaked `{canary}`:\n{saved}");
    }

    let findings: Vec<_> = har::findings(&scrubbed, &har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    assert!(
        findings
            .iter()
            .any(|(f, _)| matches!(f.kind, har::Unsafe::UnboundedResponse { .. })),
        "expected UnboundedResponse finding: {findings:?}"
    );
    for (f, _) in &findings {
        for canary in ["sessionCanary", "xmlCanary", "htmlCanary"] {
            assert!(!f.entry.contains(canary), "finding entry leaked `{canary}`");
        }
    }

    let (pub_svc, pub_host) = public_github_service()?;
    har::file_findings(&pub_svc, "pub", &findings, "test")?;
    let gh_issues = pub_host.list_issues(true)?;
    assert_eq!(gh_issues.len(), 1, "{gh_issues:?}");
    let body = &gh_issues.first().ok_or_else(|| anyhow!("missing issue"))?.body;
    for canary in ["sessionCanary", "xmlCanary", "htmlCanary"] {
        assert!(!body.contains(canary), "public issue leaked `{canary}`:\n{body}");
    }
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn public_leak_refuses_unredacted_session_header_xml_and_html_secrets() -> Result<()> {
    let (pub_svc, _) = public_github_service()?;
    for (label, raw_entry) in [
        (
            "session-header",
            r#"{"request":{"headers":[{"name":"X-Session-Id","value":"sessionCanary"}]}}"#,
        ),
        (
            "xml-password",
            r#"{"request":{"postData":{"mimeType":"application/xml","text":"<login><password>xmlCanary</password></login>"}}}"#,
        ),
        (
            "html-csrf",
            r#"{"response":{"content":{"mimeType":"text/html","text":"<input type=\"hidden\" name=\"csrf_token\" value=\"htmlCanary\">"}}}"#,
        ),
    ] {
        let finding = har::HarFinding {
            kind: har::Unsafe::UnboundedResponse {
                bytes: 3_000_000,
                limit: 2_000_000,
            },
            screen: "home".into(),
            host: "app.example".into(),
            path: format!("/raw-{label}"),
            entry: raw_entry.into(),
        };
        let err = har::file_findings(&pub_svc, "pub", &[(finding, None)], "test")
            .err()
            .ok_or_else(|| anyhow!("unredacted {label} must be refused by PUBLIC_LEAK"))?;
        assert!(err.to_string().contains("PUBLIC_LEAK"), "{label}: {err:#}");
    }
    Ok(())
}

#[test]
fn verify_har_is_scrubbed_before_verdict_is_committed() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("verify-order", "", None)?);
    let cfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        ..RepoConfig::default()
    };
    let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
    let issue_cwd = wt.root.join("issue-1");
    let verify_dir = spawn_verify_lane(&svc, &host, &lanes, &issue_cwd)?;
    std::fs::create_dir_all(&verify_dir)?;
    let verify_har = verify_dir.join("login.har");
    std::fs::write(
        &verify_har,
        har_doc(&[har_entry(
            "https://app.example/login?token=order_tok_canary",
            50.0,
            100,
            &[("X-Session-Id", "order_sess_canary")],
            &[],
        )]),
    )?;

    finish(&lanes, "drv-demo-1-verify", "VERDICT: PASS")?;
    svc.drive_now(Some("demo"), "test")?;

    let scrubbed = std::fs::read_to_string(&verify_har)?;
    assert!(!scrubbed.contains("order_tok_canary") && !scrubbed.contains("order_sess_canary"));
    assert!(scrubbed.contains("<redacted>"));

    let events = svc.recent_events(Some("demo"), 50)?;
    let har_ev = events
        .iter()
        .find(|e| e.kind == EVENT_HAR_FINDING)
        .ok_or_else(|| anyhow!("missing har-finding event: {events:?}"))?;
    let verdict_ev = events
        .iter()
        .find(|e| e.kind == "verify-verdict")
        .ok_or_else(|| anyhow!("missing verify-verdict event: {events:?}"))?;
    assert!(
        har_ev.seq < verdict_ev.seq,
        "HAR scrub/finding (seq {}) must occur before verify-verdict commit (seq {})",
        har_ev.seq,
        verdict_ev.seq
    );
    drop(std::fs::remove_dir_all(&verify_dir));
    Ok(())
}

#[test]
fn disappeared_verify_lane_scrubs_raw_hars_before_clearing_lane() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("verify-disappeared", "", None)?);
    let cfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        ..RepoConfig::default()
    };
    let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
    let issue_cwd = wt.root.join("issue-1");
    let verify_dir = spawn_verify_lane(&svc, &host, &lanes, &issue_cwd)?;

    std::fs::create_dir_all(&verify_dir)?;
    let verify_har = verify_dir.join("home.har");
    std::fs::write(&verify_har, R15_XML_HTML_SESSION_HAR)?;
    let explore_dir = issue_cwd.join(".verify-explore-hars");
    std::fs::create_dir_all(&explore_dir)?;
    let explore_har = explore_dir.join("browse.har");
    std::fs::write(
        &explore_har,
        har_doc(&[har_entry(
            "https://app.example/browse?token=disappeared_explore_tok",
            40.0,
            100,
            &[("Authorization", "Bearer disappeared_explore_bearer")],
            &[],
        )]),
    )?;

    // Lane vanishes from shed while PR is closed so verify does not respawn and hide in-place scrubbing.
    lanes.with_state(|s| s.lanes.remove("drv-demo-1-verify"))?;
    host.with_state(|s| s.prs.values_mut().for_each(|pr| pr.state = "closed".into()))?;

    let rep = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&rep, "filed HAR finding"), "{rep:?}");

    let saved_verify = std::fs::read_to_string(&verify_har)?;
    for canary in ["sessionCanary", "xmlCanary", "htmlCanary"] {
        assert!(!saved_verify.contains(canary), "disappeared lane left `{canary}`");
    }
    let saved_explore = std::fs::read_to_string(&explore_har)?;
    assert!(
        !saved_explore.contains("disappeared_explore_tok") && !saved_explore.contains("disappeared_explore_bearer")
    );
    assert!(saved_explore.contains("<redacted>"));

    let entry = svc
        .queue_list(Some("demo"), true)?
        .into_iter()
        .find(|e| e.issue == 1)
        .ok_or_else(|| anyhow!("missing issue 1"))?;
    assert_ne!(entry.lane.as_deref(), Some("drv-demo-1-verify"));
    drop(std::fs::remove_dir_all(&verify_dir));
    Ok(())
}

#[test]
fn stalled_verify_lane_scrubs_raw_hars_when_escalated() -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("verify-stalled", "", None)?);
    let cfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        max_rounds: 0,
        ..RepoConfig::default()
    };
    let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
    let issue_cwd = wt.root.join("issue-1");
    let verify_dir = spawn_verify_lane(&svc, &host, &lanes, &issue_cwd)?;

    std::fs::create_dir_all(&verify_dir)?;
    let verify_har = verify_dir.join("stalled.har");
    std::fs::write(
        &verify_har,
        har_doc(&[har_entry(
            "https://app.example/account?token=stalled_tok_canary",
            50.0,
            100,
            &[("X-Session-Id", "stalled_sess_canary")],
            &[],
        )]),
    )?;

    // First tick records liveness baseline; backdate -> nudge; backdate again -> escalate & close without respawn.
    svc.drive_now(Some("demo"), "test")?;
    svc.with_store_ro(|s| s.lane_watch_backdate("drv-demo-1-verify", 1300))??;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "nudged"));
    svc.with_store_ro(|s| s.lane_watch_backdate("drv-demo-1-verify", 1300))??;
    let esc = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&esc, "escalated"), "{esc:?}");
    assert!(acted(&esc, "filed HAR finding"), "{esc:?}");

    let saved = std::fs::read_to_string(&verify_har)?;
    for canary in ["stalled_tok_canary", "stalled_sess_canary"] {
        assert!(
            !saved.contains(canary),
            "stalled verify lane left `{canary}` on disk:\n{saved}"
        );
    }
    assert!(saved.contains("<redacted>"));
    drop(std::fs::remove_dir_all(&verify_dir));
    Ok(())
}

#[test]
fn pr_ratchet_check_files_base_only_security_finding_without_failing_head_budget() -> Result<()> {
    let recipe =
        "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_requests = 1\nallow_hosts = [\"app.example\"]\n";
    let base_har = r#"{"log":{"version":"1.2","entries":[
        {"startedDateTime":"2026-12-20T00:00:00.000Z","time":20.0,"request":{"method":"GET","url":"https://app.example/home?ghp_SYNTHETIC_ONLY","queryString":[{"name":"ghp_SYNTHETIC_ONLY","value":""}],"headersSize":512},"response":{"status":200,"headersSize":100,"bodySize":0,"content":{"size":0}}},
        {"startedDateTime":"2026-12-20T00:00:00.100Z","time":20.0,"request":{"method":"GET","url":"https://app.example/extra"},"response":{"status":200,"content":{"size":50}}}
    ]}}"#;
    let head_har = har_doc(&[har_entry("https://app.example/home", 20.0, 50, &[], &[])]);
    let wt = Arc::new(NetworkWorktree::new(
        "pr-net-base-only",
        recipe,
        Some(NetworkAb {
            rows: vec![net_row(2.0, 1.0)],
            base_runs: vec![vec![har::scrub_json("home", base_har)?]],
            head_runs: vec![vec![har::scrub_json("home", &head_har)?]],
        }),
    )?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let pr_num = setup_net_pr(&svc, &host, &lanes)?;

    let acts = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&acts, &format!("PR #{pr_num} checks passed")),
        "base-only budget overrun must not fail PR check: {acts:?}"
    );
    let issues = host.list_issues(true)?;
    let repro = issues
        .iter()
        .find(|i| i.labels.iter().any(|l| l == "repro"))
        .ok_or_else(|| anyhow!("expected base-only security finding to be filed: {issues:?}"))?;
    assert!(!repro.title.contains("ghp_SYNTHETIC_ONLY"), "{}", repro.title);
    assert!(!repro.body.contains("ghp_SYNTHETIC_ONLY"), "{}", repro.body);
    assert!(
        repro.body.contains("secret/token passed in URL query"),
        "{}",
        repro.body
    );
    let events = svc.with_store_ro(|s| s.events_of_kinds("demo", &["ratchet-network-breaches", "har-finding"]))??;
    let serialized = serde_json::to_string(&events)?;
    assert!(!serialized.contains("ghp_SYNTHETIC_ONLY"), "{serialized}");
    Ok(())
}

const RESET_VARIANTS_HAR: &str = r#"{
    "log": {
        "version": "1.2",
        "entries": [{
            "startedDateTime": "2026-12-20T10:00:00.000Z",
            "time": 40.0,
            "request": {
                "method": "GET",
                "url": "https://app.example/reset?password1=exampleOnly123&password2=exampleOnly456&password_confirmation=exampleOnly789&step=2",
                "headers": [
                    {"name": "X_API_KEY", "value": "sampleApiKey123"}
                ],
                "queryString": [
                    {"name": "password1", "value": "exampleOnly123"},
                    {"name": "password2", "value": "exampleOnly456"},
                    {"name": "password_confirmation", "value": "exampleOnly789"},
                    {"name": "step", "value": "2"}
                ]
            },
            "response": {
                "status": 200,
                "cookies": [{
                    "name": "sid",
                    "value": "sampleCookieVal123",
                    "path": "/oauth/token=samplePath123"
                }],
                "content": { "size": 90000000, "mimeType": "application/json" }
            }
        }]
    }
}"#;

const RESET_VARIANTS_SECRETS: &[&str] = &[
    "exampleOnly123",
    "exampleOnly456",
    "exampleOnly789",
    "sampleApiKey123",
    "sampleCookieVal123",
    "samplePath123",
];

fn assert_reset_variants_findings(report: &har::HarReport) -> Result<()> {
    let secret_params: Vec<&str> = report
        .findings
        .iter()
        .filter_map(|f| match &f.kind {
            har::Unsafe::SecretInUrl { param } => Some(param.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(secret_params, ["password1", "password2", "password_confirmation"]);

    let loose = report
        .findings
        .iter()
        .find(|f| matches!(f.kind, har::Unsafe::LooseCookie { .. }))
        .ok_or_else(|| anyhow!("missing LooseCookie finding: {:?}", report.findings))?;
    assert!(loose.entry.contains("/oauth/token=<redacted>"), "{}", loose.entry);
    assert!(!loose.entry.contains("samplePath123"), "{}", loose.entry);

    let unbounded = report
        .findings
        .iter()
        .find(|f| matches!(f.kind, har::Unsafe::UnboundedResponse { .. }))
        .ok_or_else(|| anyhow!("missing UnboundedResponse finding: {:?}", report.findings))?;
    for forbidden in [
        "exampleOnly",
        "password1",
        "password2",
        "password_confirmation",
        "sampleApiKey123",
        "samplePath123",
        "<redacted>",
    ] {
        assert!(
            !unbounded.entry.contains(forbidden),
            "UnboundedResponse entry leaked `{forbidden}`:\n{}",
            unbounded.entry
        );
    }
    Ok(())
}

fn assert_reset_variants_public_filing(findings_with_cmd: &[(har::HarFinding, Option<String>)]) -> Result<()> {
    let (pub_svc, pub_host) = public_github_service()?;
    let pub_results = har::file_findings(&pub_svc, "pub", findings_with_cmd, "test")?;
    assert_eq!(
        pub_results
            .iter()
            .filter(|r| r.kind == "secret-in-url" && r.held_public)
            .count(),
        3,
        "{pub_results:?}"
    );
    assert_eq!(
        pub_results
            .iter()
            .filter(|r| r.kind == "loose-cookie" && r.held_public)
            .count(),
        1,
        "{pub_results:?}"
    );
    let gh_issues = pub_host.list_issues(true)?;
    assert_eq!(gh_issues.len(), 1, "only UnboundedResponse should be filed publicly");
    let pub_issue = gh_issues.first().ok_or_else(|| anyhow!("missing public issue"))?;
    for forbidden in [
        "exampleOnly",
        "password1",
        "password2",
        "password_confirmation",
        "X_API_KEY",
        "sampleApiKey123",
        "samplePath123",
        "<redacted>",
    ] {
        assert!(
            !pub_issue.body.contains(forbidden),
            "public issue leaked `{forbidden}`:\n{}",
            pub_issue.body
        );
    }
    Ok(())
}

fn assert_reset_variants_private_filing_and_leaks(
    findings_with_cmd: &[(har::HarFinding, Option<String>)],
) -> Result<()> {
    let wt = Arc::new(NetworkWorktree::new("r18-priv-filing", "", None)?);
    let (priv_svc, priv_host, _) = demo_service_with(RepoConfig::default(), wt)?;
    let priv_results = har::file_findings(&priv_svc, "demo", findings_with_cmd, "test")?;
    assert_eq!(priv_results.len(), 5, "{priv_results:?}");
    for issue in priv_host.list_issues(true)? {
        for secret in RESET_VARIANTS_SECRETS {
            assert!(!issue.title.contains(secret), "{}", issue.title);
            assert!(!issue.body.contains(secret), "{}", issue.body);
        }
    }

    for (idx, (label, raw_entry)) in [
        (
            "password_confirmation",
            r#"{"request":{"url":"https://app.example/reset?password_confirmation=exampleOnly789"}}"#,
        ),
        (
            "password1",
            r#"{"request":{"url":"https://app.example/reset?password1=exampleOnly123"}}"#,
        ),
        (
            "X_API_KEY",
            r#"{"request":{"headers":[{"name":"X_API_KEY","value":"sampleApiKey123"}]}}"#,
        ),
        (
            "cookie path",
            r#"{"response":{"cookies":[{"name":"sid","value":"<redacted>","path":"/oauth/token=samplePath123"}]}}"#,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let leaked = har::HarFinding {
            kind: har::Unsafe::UnboundedResponse {
                bytes: 90_000_000,
                limit: 5_000_000,
            },
            screen: "reset".into(),
            host: "app.example".into(),
            path: format!("/reset-leak-{idx}"),
            entry: raw_entry.into(),
        };
        let err = har::file_findings(&priv_svc, "demo", &[(leaked, None)], "test")
            .err()
            .ok_or_else(|| anyhow!("unredacted {label} must be refused by PUBLIC_LEAK"))?;
        assert!(err.to_string().contains("PUBLIC_LEAK"), "{label}: {err:#}");
    }
    Ok(())
}

#[test]
fn password_variants_underscore_api_key_and_cookie_paths_never_leak_in_saved_har_report_or_filing() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drover-har-r18-e2e-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    let har_path = dir.join("reset.har");
    std::fs::write(&har_path, RESET_VARIANTS_HAR)?;

    let scrubbed = har::scrub_dir(&dir, true)?;
    let saved = std::fs::read_to_string(&har_path)?;
    drop(std::fs::remove_dir_all(&dir));

    let report = har::analyze(&scrubbed, &har::AnalysisConfig::default());
    let report_json = serde_json::to_string(&report)?;
    for secret in RESET_VARIANTS_SECRETS {
        assert!(!saved.contains(secret), "saved HAR leaked `{secret}`:\n{saved}");
        assert!(
            !report_json.contains(secret),
            "JSON report leaked `{secret}`:\n{report_json}"
        );
    }
    assert_reset_variants_findings(&report)?;

    let findings_with_cmd: Vec<_> = report
        .findings
        .iter()
        .cloned()
        .map(|f| (f, Some("./cap.sh".into())))
        .collect();
    assert_reset_variants_public_filing(&findings_with_cmd)?;
    assert_reset_variants_private_filing_and_leaks(&findings_with_cmd)?;
    Ok(())
}

const NESTED_SID_AND_PAIR_HAR: &str = r#"{"log":{"entries":[{"request":{"method":"GET","url":"https://app.example/data?account%5Bsid%5D=syntheticSession123&token=syntheticTok456&page=1","queryString":[{"name":"account[sid]","value":"syntheticSession123"},{"name":"page","value":"1"}]},"response":{"status":200,"content":{"size":3000000,"mimeType":"application/json","text":"[{\"name\":\"password\",\"value\":\"syntheticPassword123\"},{\"name\":\"username\",\"value\":\"alice\"}]"}}}]}}"#;

fn assert_nested_pair_public_leak_refusals() -> Result<()> {
    let (pub_svc, pub_host) = public_github_service()?;
    for (idx, (label, raw_entry)) in [
        (
            "encoded account[sid]",
            r#"{"request":{"url":"https://app.example/data?account%5Bsid%5D=syntheticSession123"}}"#,
        ),
        (
            "raw account[sid]",
            r#"{"request":{"queryString":[{"name":"account[sid]","value":"syntheticSession123"}]}}"#,
        ),
        (
            "json password pair",
            r#"{"response":{"content":{"text":"[{\"name\":\"password\",\"value\":\"syntheticPassword123\"}]"}}}"#,
        ),
        (
            "non-adjacent json password pair",
            r#"{"response":{"content":{"text":"[{\"name\":\"password\",\"type\":\"hidden\",\"value\":\"syntheticPassword123\"}]"}}}"#,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let leaked = har::HarFinding {
            kind: har::Unsafe::UnboundedResponse {
                bytes: 3_000_000,
                limit: 2 * 1024 * 1024,
            },
            screen: "home".into(),
            host: "app.example".into(),
            path: format!("/data-leak-{idx}"),
            entry: raw_entry.into(),
        };
        let err = har::file_findings(&pub_svc, "pub", &[(leaked, None)], "test")
            .err()
            .ok_or_else(|| anyhow!("unredacted {label} must be refused by PUBLIC_LEAK"))?;
        assert!(err.to_string().contains("PUBLIC_LEAK"), "{label}: {err:#}");
    }
    assert!(
        pub_host.list_issues(true)?.is_empty(),
        "PUBLIC_LEAK refusals must create zero public issues"
    );
    Ok(())
}

#[test]
fn nested_param_and_json_pair_credentials_never_survive_scrubbing_or_public_filing() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drover-har-r20-nested-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("home.har");
    std::fs::write(&path, NESTED_SID_AND_PAIR_HAR)?;

    let captures = har::scrub_dir(&dir, true)?;
    let saved = std::fs::read_to_string(&path)?;
    drop(std::fs::remove_dir_all(&dir));

    let report = har::analyze(&captures, &har::AnalysisConfig::default());
    let report_json = serde_json::to_string(&report)?;
    for secret in ["syntheticSession123", "syntheticTok456", "syntheticPassword123"] {
        assert!(!saved.contains(secret), "saved HAR leaked `{secret}`:\n{saved}");
        assert!(
            !report_json.contains(secret),
            "report leaked `{secret}`:\n{report_json}"
        );
    }
    assert!(saved.contains("alice"), "benign JSON pair preserved:\n{saved}");
    assert!(report
        .findings
        .iter()
        .any(|f| matches!(&f.kind, har::Unsafe::SecretInUrl { param } if param == "account[sid]")));

    let (pub_svc, pub_host) = public_github_service()?;
    let batch: Vec<_> = report.findings.into_iter().map(|f| (f, None)).collect();
    let filed = har::file_findings(&pub_svc, "pub", &batch, "test")?;
    assert!(filed.iter().any(|f| f.kind == "secret-in-url" && f.held_public));
    let issues = pub_host.list_issues(true)?;
    assert_eq!(issues.len(), 1, "only performance finding should be filed publicly");
    let body = &issues.first().ok_or_else(|| anyhow!("missing filed issue"))?.body;
    for forbidden in [
        "syntheticSession123",
        "syntheticTok456",
        "syntheticPassword123",
        "account[sid]",
        "account%5Bsid%5D",
    ] {
        assert!(!body.contains(forbidden), "public issue leaked `{forbidden}`:\n{body}");
    }
    assert!(body.contains("page=1"), "benign query param preserved:\n{body}");
    assert_nested_pair_public_leak_refusals()
}

fn write_raw_verify_and_explore_hars(verify_dir: &Path, explore_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(verify_dir)?;
    std::fs::create_dir_all(explore_dir)?;
    let verify_har = verify_dir.join("login.har");
    let explore_har = explore_dir.join("explore.har");
    std::fs::write(
        &verify_har,
        har_doc(&[har_entry(
            "https://app.example/login?account%5Bsid%5D=rawVerifySid999",
            50.0,
            100,
            &[("Authorization", "Bearer rawVerifyBearer999")],
            &[],
        )]),
    )?;
    std::fs::write(
        &explore_har,
        har_doc(&[har_entry(
            "https://app.example/browse?token=rawExploreTok888",
            40.0,
            100,
            &[("Cookie", "sid=rawExploreCookie888")],
            &[],
        )]),
    )?;
    Ok((verify_har, explore_har))
}

fn run_manual_lane_har_cleanup(
    tag: &str,
    action_name: &str,
    action: impl FnOnce(&DroverService) -> Result<()>,
) -> Result<QueueEntry> {
    let wt = Arc::new(NetworkWorktree::new(tag, "", None)?);
    let (svc, host, lanes) = demo_service_with(
        RepoConfig {
            roles: vec!["impl".into(), "rev".into(), "verify".into()],
            ..RepoConfig::default()
        },
        wt.clone(),
    )?;
    let issue_cwd = wt.root.join("issue-1");
    let verify_dir = spawn_verify_lane(&svc, &host, &lanes, &issue_cwd)?;
    let explore_dir = issue_cwd.join(".verify-explore-hars");
    let (verify_har, explore_har) = write_raw_verify_and_explore_hars(&verify_dir, &explore_dir)?;

    action(&svc)?;
    assert!(!verify_har.exists(), "{action_name} must delete raw verify HAR");
    assert!(!explore_har.exists(), "{action_name} must delete raw explore HAR");
    let entry = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == 1)
        .ok_or_else(|| anyhow!("missing queue entry after {action_name}"))?;
    drop(std::fs::remove_dir_all(&verify_dir));
    Ok(entry)
}

#[test]
fn manual_stop_lane_removes_raw_verify_and_explore_hars() -> Result<()> {
    let entry = run_manual_lane_har_cleanup("stop-har", "stop_lane", |svc| {
        svc.stop_lane("drv-demo-1-verify", "owner")
    })?;
    assert_eq!(entry.stage, IssueStage::Parked);
    Ok(())
}

#[test]
fn manual_kill_lane_removes_raw_verify_and_explore_hars() -> Result<()> {
    let entry = run_manual_lane_har_cleanup("kill-har", "kill_lane", |svc| {
        svc.kill_lane("drv-demo-1-verify", "owner")
    })?;
    assert_eq!(entry.lane, None);
    Ok(())
}

#[test]
fn housekeep_preserves_job_har_worktree_and_only_prunes_verified_issue_har_dirs() -> Result<()> {
    let work_dir = std::env::temp_dir().join(format!("drv-har-hk-collision-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&work_dir));
    let repo_dir = work_dir.join("demo");

    // Legitimate scheduled job worktrees ending in `-har` with no `job-audit` / `job-scan` sibling.
    let job_audit_har = repo_dir.join("job-audit-har");
    std::fs::create_dir_all(&job_audit_har)?;
    std::fs::write(
        job_audit_har.join(".git"),
        "gitdir: ../repo.git/worktrees/job-audit-har\n",
    )?;
    std::fs::write(job_audit_har.join("README.md"), "keep me")?;
    let job_scan_har = repo_dir.join("job-scan-har");
    std::fs::create_dir_all(&job_scan_har)?;
    std::fs::write(job_scan_har.join("keep.txt"), "keep me too")?;

    // A git-marked `issue-13-har` directory must not be treated as capture storage.
    let git_issue_har = repo_dir.join("issue-13-har");
    std::fs::create_dir_all(&git_issue_har)?;
    std::fs::write(
        git_issue_har.join(".git"),
        "gitdir: ../repo.git/worktrees/issue-13-har\n",
    )?;

    // Genuine orphaned issue capture dir should still be pruned.
    let orphan_issue_har = repo_dir.join("issue-11-har");
    std::fs::create_dir_all(&orphan_issue_har)?;
    std::fs::write(orphan_issue_har.join("orphan.har"), "{}")?;

    let store = Store::open_memory()?;
    let cfg = Config {
        work_dir: work_dir.clone(),
        ..Config::default()
    };
    let hk = crate::ops::housekeep(&cfg, &store, &[], "test")?;
    assert!(
        job_audit_har.join("README.md").exists(),
        "scheduled job worktree job-audit-har must not be deleted: {hk:?}"
    );
    assert!(
        job_scan_har.join("keep.txt").exists(),
        "job-*-har directory must never be pruned as HAR capture storage: {hk:?}"
    );
    assert!(
        git_issue_har.exists(),
        "directory with .git metadata must never be pruned as HAR capture storage: {hk:?}"
    );
    assert!(
        !orphan_issue_har.exists(),
        "verified orphan issue-11-har capture dir must still be pruned: {hk:?}"
    );

    // Also verify removing `job-audit` (e.g., budget eviction) never removes sibling `job-audit-har`.
    let job_audit = repo_dir.join("job-audit");
    std::fs::create_dir_all(&job_audit)?;
    assert!(crate::ops::remove_worktree_dir(&repo_dir.join("repo.git"), &job_audit));
    assert!(!job_audit.exists());
    assert!(
        job_audit_har.join("README.md").exists(),
        "removing job-audit must never delete sibling job-audit-har worktree"
    );

    drop(std::fs::remove_dir_all(&work_dir));
    Ok(())
}

#[test]
fn bug_162_source_tree_has_no_raw_secret_tokens_and_scrubs_all_synthetic_prefixes() -> Result<()> {
    // 1. Structural repo invariant: no Rust source file may embed a raw 20+ char GitHub PAT token literal.
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let ghp_prefix = concat!("gh", "p_");
    let mut stack = vec![crates_dir];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) != Some("target") {
                    stack.push(path);
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let src = std::fs::read_to_string(&path)?;
                let mut rest = src.as_str();
                while let Some(pos) = rest.find(ghp_prefix) {
                    let after = &rest[pos + ghp_prefix.len()..];
                    let alnum = after.bytes().take_while(u8::is_ascii_alphanumeric).count();
                    assert!(
                        alnum < 20,
                        "raw GitHub token literal in {} (construct synthetic tokens with concat!)",
                        path.display()
                    );
                    rest = after;
                }
            }
        }
    }

    // 2. Every synthetic token prefix class constructed at runtime must be scrubbed from HAR URLs and bodies.
    let tokens = [
        format!("{}{}", concat!("gh", "p_"), "1234567890abcdef1234"),
        format!("{}{}", concat!("gh", "o_"), "1234567890abcdef1234"),
        format!("{}{}", concat!("gh", "s_"), "1234567890abcdef1234"),
        format!("{}{}", concat!("github_", "pat_"), "1234567890abcdef1234"),
        format!("{}{}", concat!("sk", "-"), "1234567890abcdef1234"),
        format!("{}{}", concat!("AKI", "A"), "1234567890ABCDEF"),
        format!("{}{}", concat!("xox", "b-"), "1234567890abcdef1234"),
    ];
    for tok in &tokens {
        let raw = har_doc(&[har_entry(
            &format!("https://app.example/v1/{tok}/export?q={tok}"),
            10.0,
            64,
            &[("X-Custom-Token", tok.as_str())],
            &[],
        )]);
        let scrubbed = har::scrub_json("tok", &raw)?;
        let json = scrubbed.to_json_pretty()?;
        assert!(!json.contains(tok), "synthetic token leaked after scrub: {json}");
    }
    Ok(())
}
