//! Tests for Ratchet Jobs S2: gap registry, `<tool> setup --json` collector, daily `setup` job,
//! deduplication, `close_gone` auto-close (repo & tool scopes), `doctor` rows, and read-only snapshots.

use super::demo_service_with;
use crate::config::{Config, Playbook, RepoConfig, ScheduledJobConfig};
use crate::db::Store;
use crate::doctor::{self, Status};
use crate::drive::WorktreeManager;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::needs::{Kind, Need, NeedSpec, When};
use crate::service::DroverService;
use crate::setup_runner::{ToolOutput, ToolRunner};
use crate::setup_scan::{
    self, parse_tool_output_checked, record_scan_result, run_setup_job, scan_needs, scan_with_runner,
    snapshot_from_store, DeclaredTool, Gap, ScanResult, Scope, EVENT_GAP_CLOSED, EVENT_SCANNED,
};
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct FakeToolRunner {
    tools: BTreeMap<String, Result<ToolOutput, String>>,
}

impl FakeToolRunner {
    fn new(entries: &[(&str, Option<i32>, &str, &str)]) -> Self {
        let mut tools = BTreeMap::new();
        for (bin, exit_code, stdout, stderr) in entries {
            tools.insert(
                (*bin).to_string(),
                Ok(ToolOutput {
                    exit_code: *exit_code,
                    stdout: (*stdout).to_string(),
                    stderr: (*stderr).to_string(),
                }),
            );
        }
        Self { tools }
    }

    fn with_error(mut self, bin: &str, err: &str) -> Self {
        self.tools.insert(bin.to_string(), Err(err.to_string()));
        self
    }
}

impl ToolRunner for FakeToolRunner {
    fn has_tool(&self, _cwd: &Path, bin: &str) -> bool {
        self.tools.contains_key(bin)
    }

    fn run_setup_json(&self, _cwd: &Path, bin: &str, _timeout_secs: u64) -> Result<ToolOutput> {
        match self.tools.get(bin) {
            Some(Ok(out)) => Ok(out.clone()),
            Some(Err(msg)) => Err(anyhow!("{msg}")),
            None => Err(anyhow!("fake tool `{bin}` not configured")),
        }
    }
}

struct DirWorktree {
    root: PathBuf,
}

impl DirWorktree {
    fn new(name: &str) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("drv-setup-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }
}

impl Drop for DirWorktree {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

impl WorktreeManager for DirWorktree {
    fn prepare(&self, repo_name: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
        let dir = self.root.join(format!("{repo_name}-issue-{issue}"));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn run_checks(&self, _cwd: &Path, _cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        let dir = self.root.join(format!("{repo_name}-job-{job}"));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

fn multi_repo_service(
    repos: Vec<(&str, RepoConfig)>,
    worktrees: Arc<dyn WorktreeManager>,
) -> Result<(DroverService, BTreeMap<String, FakeHost>)> {
    let mut cfg = Config::default();
    let mut hosts: BTreeMap<String, FakeHost> = BTreeMap::new();
    for (name, mut rcfg) in repos {
        if rcfg.slug.is_empty() {
            rcfg.slug = name.to_string();
        }
        cfg.repo.insert(name.to_string(), rcfg);
        hosts.insert(name.to_string(), FakeHost::new());
    }
    let hosts_map = hosts.clone();
    let slug_to_host: BTreeMap<String, FakeHost> = cfg
        .repo
        .iter()
        .filter_map(|(name, rcfg)| hosts_map.get(name).map(|h| (rcfg.slug.clone(), h.clone())))
        .collect();
    let store = Store::open_memory()?;
    let lanes = Arc::new(FakeLaneRunner::new());
    let svc = DroverService::with_components(
        cfg,
        store,
        lanes,
        worktrees,
        Arc::new(move |rcfg: &RepoConfig| -> Result<Box<dyn RepoHost>> {
            let host = slug_to_host
                .get(&rcfg.slug)
                .ok_or_else(|| anyhow!("unknown test host slug {}", rcfg.slug))?;
            Ok(Box::new(host.clone()))
        }),
    );
    Ok((svc, hosts))
}

fn spec(id: &'static str, when: When, kind: Kind, required: bool, check: bool) -> NeedSpec {
    NeedSpec {
        need: Need::RulesMd,
        id,
        feature: "test",
        when,
        kind,
        fix: "fix it",
        required,
        check,
    }
}

fn ratchet_job_cfg() -> ScheduledJobConfig {
    ScheduledJobConfig {
        kind: "ratchet".into(),
        interval_secs: Some(7 * 86_400),
        ratchet: true,
        playbook: Some(Playbook::Perf),
        ..ScheduledJobConfig::default()
    }
}

fn wt_arc(wt: &Arc<DirWorktree>) -> Arc<dyn WorktreeManager> {
    let cloned: Arc<DirWorktree> = Arc::clone(wt);
    cloned
}

fn variant_specs() -> [NeedSpec; 9] {
    [
        spec(
            "missing-verify",
            When::Role("verify"),
            Kind::File(".drover/verify.md"),
            true,
            true,
        ),
        spec(
            "inactive-role",
            When::Role("design"),
            Kind::File(".drover/arch.toml"),
            true,
            true,
        ),
        spec(
            "check-false-skipped",
            When::Always,
            Kind::File(".drover/pr-body.md"),
            true,
            false,
        ),
        spec(
            "job-key-present",
            When::Job("speed-app"),
            Kind::Key("check_cmd"),
            true,
            true,
        ),
        spec(
            "key-missing",
            When::Key("check_cmd"),
            Kind::Key("nightly_cmd"),
            false,
            true,
        ),
        spec(
            "secret-present",
            When::Always,
            Kind::Secret("PRESENT_SECRET"),
            true,
            true,
        ),
        spec(
            "secret-missing",
            When::Always,
            Kind::Secret("DROVER_TEST_UNSET_97"),
            true,
            true,
        ),
        spec("tool-missing", When::Always, Kind::Tool("missing-bin"), false, true),
        spec(
            "recipe-missing",
            When::Job("speed-app"),
            Kind::Recipe("speed-app"),
            false,
            true,
        ),
    ]
}

#[test]
fn scan_needs_evaluates_all_when_and_kind_variants() -> Result<()> {
    let wt = DirWorktree::new("needs-variants")?;
    let mut rcfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        check_cmd: Some("cargo test".into()),
        ..RepoConfig::default()
    };
    rcfg.env.insert("PRESENT_SECRET".into(), "topsecret".into());
    rcfg.job.insert("speed-app".into(), ratchet_job_cfg());

    let gaps = scan_needs(&variant_specs(), &rcfg, &wt.root, &FakeToolRunner::new(&[]));
    let ids: Vec<&str> = gaps.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "missing-verify",
            "key-missing",
            "secret-missing",
            "tool-missing",
            "recipe-missing",
        ]
    );
    Ok(())
}

fn tool_test_config() -> Config {
    let mut cfg = Config::default();
    cfg.repo.insert(
        "app".into(),
        RepoConfig {
            slug: "org/app".into(),
            ..RepoConfig::default()
        },
    );
    cfg.repo.insert(
        "gatekeeper".into(),
        RepoConfig {
            slug: "org/gatekeeper".into(),
            ..RepoConfig::default()
        },
    );
    cfg
}

#[test]
fn tool_setup_json_parses_real_schema_and_collapses_bad_lines() -> Result<()> {
    let cfg = tool_test_config();
    let gk = DeclaredTool {
        name: "gatekeeper".into(),
        bin: Some("gatekeeper".into()),
        repo: None,
    };
    let out = ToolOutput {
        exit_code: Some(0),
        stdout: [
            r#"{"gap":"rust/coverage","what":"rust has no line coverage set up","fix":"install cargo-llvm-cov","scope":"repo"}"#,
            r#"{"gap":"stale-pin","id":"pin-v1","fix":"update pin","scope":"tool","repo":"org/gatekeeper"}"#,
            "not json at all",
            "{also broken",
            r#"{"gap":"missing-fix","fix":"","scope":"repo"}"#,
        ]
        .join("\n"),
        stderr: String::new(),
    };
    let (gaps, clean) = parse_tool_output_checked(&gk, &out, &cfg);
    assert!(!clean, "malformed JSONL lines must mark the tool probe unverified");
    assert_eq!(gaps.len(), 3, "two valid lines + one collapsed bad-json-line gap");
    let g0 = gaps.first().ok_or_else(|| anyhow!("missing gap 0"))?;
    let g1 = gaps.get(1).ok_or_else(|| anyhow!("missing gap 1"))?;
    let g2 = gaps.get(2).ok_or_else(|| anyhow!("missing gap 2"))?;
    assert_eq!(g0.id, "gatekeeper:rust/coverage");
    assert_eq!(g0.gap, "rust/coverage: rust has no line coverage set up");
    assert_eq!(g0.scope, Scope::Repo);
    assert_eq!(g1.id, "gatekeeper:pin-v1");
    assert_eq!(
        g1.scope,
        Scope::Tool {
            tool: "gatekeeper".into(),
            fleet: Some("gatekeeper".into())
        }
    );
    assert_eq!(g2.id, "gatekeeper:bad-json-line");
    assert_eq!(
        g2.scope,
        Scope::Tool {
            tool: "gatekeeper".into(),
            fleet: Some("gatekeeper".into())
        }
    );
    Ok(())
}

#[test]
fn tool_setup_json_handles_unknown_subcommand_and_clean_exit() -> Result<()> {
    let cfg = tool_test_config();
    let shed = DeclaredTool {
        name: "shed".into(),
        bin: None,
        repo: None,
    };
    let shed_out = ToolOutput {
        exit_code: Some(2),
        stdout: String::new(),
        stderr: "error: unrecognized subcommand 'setup'\n".into(),
    };
    let (shed_gaps, shed_clean) = parse_tool_output_checked(&shed, &shed_out, &cfg);
    assert!(!shed_clean);
    let sg0 = shed_gaps.first().ok_or_else(|| anyhow!("missing shed gap"))?;
    assert_eq!(shed_gaps.len(), 1);
    assert_eq!(sg0.id, "shed:no-setup-json");
    assert_eq!(
        sg0.scope,
        Scope::Tool {
            tool: "shed".into(),
            fleet: None
        }
    );

    let gk = DeclaredTool {
        name: "gatekeeper".into(),
        bin: Some("gatekeeper".into()),
        repo: None,
    };
    let (clean, gk_clean) = parse_tool_output_checked(
        &gk,
        &ToolOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        },
        &cfg,
    );
    assert!(gk_clean);
    assert_eq!(clean.len(), 0);
    Ok(())
}

#[test]
fn setup_scan_reads_agents_tools_toml_and_ratchet_recipes() -> Result<()> {
    let wt = DirWorktree::new("tools-toml")?;
    std::fs::create_dir_all(wt.root.join(".agents"))?;
    std::fs::write(
        wt.root.join(".agents/tools.toml"),
        "[[tool]]\nname = \"blocks\"\nbin = \"blocks-cli\"\nrepo = \"org/blocks\"\n",
    )?;
    std::fs::write(wt.root.join("Cargo.toml"), "[package]\nname = \"demo\"\n")?;

    let mut cfg = Config::default();
    let mut rcfg = RepoConfig {
        slug: "org/demo".into(),
        ..RepoConfig::default()
    };
    rcfg.job.insert("speed-app".into(), ratchet_job_cfg());
    cfg.repo.insert("demo".into(), rcfg);
    cfg.repo.insert(
        "blocks".into(),
        RepoConfig {
            slug: "org/blocks".into(),
            ..RepoConfig::default()
        },
    );

    let runner = FakeToolRunner::new(&[(
        "blocks-cli",
        Some(0),
        r#"{"gap":"blocks schema old","id":"schema-v2","fix":"upgrade blocks","scope":"tool"}"#,
        "",
    )]);
    let res = scan_with_runner(&cfg, "demo", &wt.root, &runner)?;
    assert!(res
        .gaps
        .iter()
        .any(|g| g.id == "ratchet-recipe-speed-app" && !g.required));
    let blocks_gap = res
        .gaps
        .iter()
        .find(|g| g.id == "blocks:schema-v2")
        .ok_or_else(|| anyhow!("missing blocks gap"))?;
    assert_eq!(
        blocks_gap.scope,
        Scope::Tool {
            tool: "blocks".into(),
            fleet: Some("blocks".into())
        }
    );
    assert_eq!(res.items.len(), 1);
    let item0 = res.items.first().ok_or_else(|| anyhow!("missing item 0"))?;
    assert_eq!(item0.item, "blocks:schema-v2");
    assert_eq!(item0.fleet.as_deref(), Some("blocks"));
    Ok(())
}

fn verify_demo_fixture(name: &str) -> Result<(Arc<DirWorktree>, DroverService, FakeHost, PathBuf)> {
    let wt = Arc::new(DirWorktree::new(name)?);
    let rcfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        ..RepoConfig::default()
    };
    let (svc, hosts) = multi_repo_service(vec![("demo", rcfg)], wt_arc(&wt))?;
    let host = hosts.get("demo").ok_or_else(|| anyhow!("missing demo host"))?.clone();
    let cwd = wt.root.join("demo-job-setup");
    std::fs::create_dir_all(&cwd)?;
    Ok((wt, svc, host, cwd))
}

struct MultiCallerFixture {
    _wt: Arc<DirWorktree>,
    svc: DroverService,
    hosts: BTreeMap<String, FakeHost>,
    dir1: PathBuf,
    dir2: PathBuf,
}

fn multi_caller_gk_fixture(name: &str) -> Result<MultiCallerFixture> {
    let wt = Arc::new(DirWorktree::new(name)?);
    let (svc, hosts) = multi_repo_service(
        vec![
            ("app1", RepoConfig::default()),
            ("app2", RepoConfig::default()),
            ("gatekeeper", RepoConfig::default()),
        ],
        wt_arc(&wt),
    )?;
    let dir1 = wt.root.join("app1-job-setup");
    let dir2 = wt.root.join("app2-job-setup");
    std::fs::create_dir_all(&dir1)?;
    std::fs::create_dir_all(&dir2)?;
    Ok(MultiCallerFixture {
        _wt: wt,
        svc,
        hosts,
        dir1,
        dir2,
    })
}

fn gk_rule_runners() -> (FakeToolRunner, FakeToolRunner) {
    let broken = FakeToolRunner::new(&[
        (
            "gatekeeper",
            Some(0),
            r#"{"gap":"bad-rule","id":"rule-1","fix":"fix gatekeeper","scope":"tool"}"#,
            "",
        ),
        ("shed", Some(0), "", ""),
    ]);
    let clean = FakeToolRunner::new(&[("gatekeeper", Some(0), "", ""), ("shed", Some(0), "", "")]);
    (broken, clean)
}

fn issue_comments(host: &FakeHost, issue_num: u64) -> Result<Vec<String>> {
    host.with_state(|s| {
        s.comments
            .iter()
            .filter(|(n, _)| *n == issue_num)
            .map(|(_, body)| body.clone())
            .collect()
    })
}

#[test]
fn daily_setup_job_dedupes_auto_closes_and_reopens_on_regression() -> Result<()> {
    let (_wt, svc, host, cwd) = verify_demo_fixture("dedupe-autoclose")?;
    let (_, runner) = gk_rule_runners();

    // Run 1: `.drover/verify.md` missing -> files one required gap issue in backlog only (never auto-queued).
    let rep1 = run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?;
    assert_eq!((rep1.filed.len(), rep1.closed.len()), (1, 0));
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());
    let open1 = host.list_issues(true)?;
    let first_open = open1.first().ok_or_else(|| anyhow!("missing open issue"))?;
    assert_eq!(first_open.title, "setup: demo verify-recipe");
    assert!(first_open.labels.iter().any(|l| l == "setup"));
    let issue_num = first_open.number;

    // Run 2: still missing -> zero duplicates, still unqueued.
    let rep2 = run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?;
    assert_eq!((rep2.filed.len(), rep2.closed.len()), (0, 0));
    assert_eq!(host.list_issues(true)?.len(), 1);
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());

    // Fix the gap: close_gone = false keeps open; close_gone = true comments, closes, logs event (no queue entry).
    std::fs::create_dir_all(cwd.join(".drover"))?;
    std::fs::write(cwd.join(".drover/verify.md"), "# Verify\ncargo test\n")?;
    assert_eq!(
        run_setup_job(&svc, "demo", &cwd, false, &runner, "test")?.closed.len(),
        0
    );
    assert_eq!(
        run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?.closed.len(),
        1
    );
    assert_eq!(host.list_issues(true)?.len(), 0);

    let comments = issue_comments(&host, issue_num)?;
    assert!(comments.iter().any(|c| c.starts_with("gap fixed at ")));
    assert_eq!(svc.with_store_ro(|s| s.queue_get("demo", issue_num))??, None);
    let closed_ev = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .find(|e| e.kind == EVENT_GAP_CLOSED)
        .ok_or_else(|| anyhow!("missing gap-closed event"))?;
    assert_eq!(
        closed_ev.data.get("item").and_then(|v| v.as_str()),
        Some("verify-recipe")
    );

    // Gap regresses -> fresh issue is filed in backlog only because the title is free again.
    std::fs::remove_file(cwd.join(".drover/verify.md"))?;
    assert_eq!(run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?.filed.len(), 1);
    assert_ne!(host.list_issues(true)?.first().map(|i| i.number), Some(issue_num));
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());
    Ok(())
}

#[test]
fn multi_caller_tool_gap_files_once_on_tool_fleet_and_closes_when_all_callers_clear() -> Result<()> {
    let MultiCallerFixture {
        svc, hosts, dir1, dir2, ..
    } = multi_caller_gk_fixture("tool-fleet")?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let app1_host = hosts.get("app1").ok_or_else(|| anyhow!("missing app1 host"))?;
    let (broken, clean) = gk_rule_runners();

    // Both app1 and app2 report the same tool gap -> exactly ONE issue on gatekeeper, zero on app1.
    assert_eq!(
        run_setup_job(&svc, "app1", &dir1, true, &broken, "test")?.filed.len(),
        1
    );
    assert_eq!(
        run_setup_job(&svc, "app2", &dir2, true, &broken, "test")?.filed.len(),
        0
    );
    assert_eq!(app1_host.list_issues(true)?.len(), 0);
    let gk_open = gk_host.list_issues(true)?;
    let gk_issue = gk_open.first().ok_or_else(|| anyhow!("missing gk issue"))?;
    assert_eq!(gk_issue.title, "setup: gatekeeper gatekeeper:rule-1");
    let gk_num = gk_issue.number;

    // app1 clears, app2 still reports -> stays open; then app2 clears -> closes with caller-attributed comment.
    assert_eq!(
        run_setup_job(&svc, "app1", &dir1, true, &clean, "test")?.closed.len(),
        0
    );
    assert_eq!(gk_host.list_issues(true)?.len(), 1);
    assert_eq!(
        run_setup_job(&svc, "app2", &dir2, true, &clean, "test")?.closed.len(),
        1
    );
    assert_eq!(gk_host.list_issues(true)?.len(), 0);

    let comments = issue_comments(gk_host, gk_num)?;
    assert!(
        comments
            .iter()
            .any(|c| c.contains("verified on app2 at ") && !c.starts_with("gap fixed at ")),
        "expected caller-attributed closure comment, got {comments:?}"
    );
    let closed_ev = svc
        .recent_events(Some("gatekeeper"), 20)?
        .into_iter()
        .find(|e| e.kind == EVENT_GAP_CLOSED)
        .ok_or_else(|| anyhow!("missing gatekeeper gap-closed event"))?;
    assert!(closed_ev.data.get("sha").is_some_and(serde_json::Value::is_null));
    assert_eq!(
        closed_ev.data.get("scanned_repo").and_then(|v| v.as_str()),
        Some("app2")
    );
    Ok(())
}

#[test]
fn generic_close_gone_command_job_files_and_auto_closes_items() -> Result<()> {
    let wt = Arc::new(DirWorktree::new("cmd-close-gone")?);
    let marker = wt.root.join("trigger.txt");
    std::fs::write(&marker, "on")?;

    let mut rcfg = RepoConfig::default();
    rcfg.job.insert(
        "setup".into(),
        ScheduledJobConfig {
            enabled: false,
            ..setup_scan::job_config(&RepoConfig::default())
        },
    );
    rcfg.job.insert(
        "lint-gap".into(),
        ScheduledJobConfig {
            kind: "command".into(),
            interval_secs: Some(60),
            cmd: Some(format!(
                "if [ -f '{}' ]; then printf '{{\"item\":\"rust-fmt\",\"report\":\"run cargo fmt\"}}\\n'; fi",
                marker.display()
            )),
            close_gone: Some(true),
            ..ScheduledJobConfig::default()
        },
    );

    let (svc, host, _lanes) = demo_service_with(rcfg, wt_arc(&wt))?;
    let _ = svc.run_due_jobs(true, Some("demo"), "test")?;
    let open = host.list_issues(true)?;
    assert_eq!(open.len(), 1);
    assert_eq!(open.first().map(|i| i.title.as_str()), Some("lint-gap: demo rust-fmt"));
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());

    // Second run with marker still present -> zero duplicates.
    let _ = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert_eq!(host.list_issues(true)?.len(), 1);

    // Remove marker -> command prints nothing -> close_gone closes the issue.
    std::fs::remove_file(&marker)?;
    let _ = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert_eq!(host.list_issues(true)?.len(), 0);
    Ok(())
}

#[test]
fn doctor_and_snapshot_read_only_surface_latest_setup_scanned_gaps() -> Result<()> {
    let mut cfg = Config::default();
    cfg.repo.insert("demo".into(), RepoConfig::default());
    let store = Store::open_memory()?;

    // Before any scan: snapshot has scanned_at = None and 0 gaps.
    let empty = snapshot_from_store(&store, &cfg, None)?;
    let empty0 = empty.repos.first().ok_or_else(|| anyhow!("missing demo repo"))?;
    assert_eq!(empty.repos.len(), 1);
    assert_eq!(empty0.scanned_at, None);
    assert_eq!(empty0.gaps.len(), 0);

    // Record a scan with 1 required gap + 1 optional gap.
    let gaps = vec![
        Gap {
            id: "verify-recipe".into(),
            gap: "missing `.drover/verify.md`".into(),
            fix: "write verify recipe".into(),
            scope: Scope::Repo,
            required: true,
            feature: "verify".into(),
        },
        Gap {
            id: "rules-md".into(),
            gap: "missing `.drover/rules.md`".into(),
            fix: "add rules".into(),
            scope: Scope::Repo,
            required: false,
            feature: "conventions".into(),
        },
    ];
    record_scan_result(&store, &empty_scan("demo", gaps), "test")?;
    assert_eq!(store.events_of_kind_all_repos(EVENT_SCANNED)?.len(), 1);

    let snap = snapshot_from_store(&store, &cfg, Some("demo"))?;
    let snap0 = snap.repos.first().ok_or_else(|| anyhow!("missing snap repo"))?;
    assert!(snap0.scanned_at.is_some());
    assert_eq!(snap0.gaps.len(), 2);

    // Doctor adds one Warn row per required gap (and ignores optional gaps).
    let rows = doctor::setup_gap_checks(&snap);
    let first = rows.first().ok_or_else(|| anyhow!("missing doctor row"))?;
    assert_eq!(rows.len(), 1);
    assert_eq!(first.name, "setup demo verify-recipe");
    assert_eq!(first.status, Status::Warn);
    assert_eq!(first.fix.as_deref(), Some("write verify recipe"));

    // Subsequent clean scan supersedes the earlier one.
    record_scan_result(&store, &empty_scan("demo", Vec::new()), "test")?;
    let snap2 = snapshot_from_store(&store, &cfg, None)?;
    let snap2_0 = snap2.repos.first().ok_or_else(|| anyhow!("missing snap2 repo"))?;
    assert_eq!(snap2_0.gaps.len(), 0);
    assert_eq!(doctor::setup_gap_checks(&snap2).len(), 0);
    Ok(())
}

fn empty_scan(repo: &str, gaps: Vec<Gap>) -> ScanResult {
    ScanResult {
        repo: repo.to_string(),
        gaps,
        items: Vec::new(),
        verified_tools: BTreeSet::new(),
        unverified_tools: BTreeSet::new(),
        failed_tools: BTreeSet::new(),
        tools_config_invalid: false,
    }
}

#[test]
fn setup_job_is_overridable_key_by_key() {
    let mut rcfg = RepoConfig::default();
    let default_job = setup_scan::job_config(&rcfg);
    assert!(default_job.enabled);
    assert_eq!(default_job.interval(), 86_400);
    assert!(default_job.close_gone());

    // Overriding interval_secs alone keeps close_gone = true.
    rcfg.job.insert(
        "setup".into(),
        ScheduledJobConfig {
            kind: "command".into(),
            interval_secs: Some(3600),
            ..ScheduledJobConfig::default()
        },
    );
    let overridden = setup_scan::job_config(&rcfg);
    assert_eq!(overridden.interval(), 3600);
    assert!(overridden.close_gone());

    // Explicitly setting close_gone = false disables auto-close.
    rcfg.job.insert(
        "setup".into(),
        ScheduledJobConfig {
            close_gone: Some(false),
            ..overridden
        },
    );
    assert!(!setup_scan::job_config(&rcfg).close_gone());
}

fn gk_outage_runners() -> Vec<(&'static str, FakeToolRunner)> {
    vec![
        (
            "crash",
            FakeToolRunner::new(&[("gatekeeper", Some(1), "", "boom"), ("shed", Some(0), "", "")]),
        ),
        (
            "timeout",
            FakeToolRunner::new(&[("shed", Some(0), "", "")]).with_error("gatekeeper", "timed out after 30s"),
        ),
        ("missing", FakeToolRunner::new(&[("shed", Some(0), "", "")])),
        (
            "bad_jsonl",
            FakeToolRunner::new(&[
                ("gatekeeper", Some(0), "not valid json\n", ""),
                ("shed", Some(0), "", ""),
            ]),
        ),
    ]
}

fn first_open_number(host: &FakeHost) -> Result<u64> {
    Ok(host
        .list_issues(true)?
        .first()
        .ok_or_else(|| anyhow!("missing open issue"))?
        .number)
}

#[test]
fn tool_failure_timeout_missing_and_bad_jsonl_do_not_close_real_open_gaps() -> Result<()> {
    let wt = Arc::new(DirWorktree::new("tool-outage-no-false-close")?);
    let (svc, hosts) = multi_repo_service(
        vec![("demo", RepoConfig::default()), ("gatekeeper", RepoConfig::default())],
        wt_arc(&wt),
    )?;
    let demo_host = hosts.get("demo").ok_or_else(|| anyhow!("missing demo host"))?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let cwd = wt.root.join("demo-job-setup");
    std::fs::create_dir_all(&cwd)?;

    let two_gaps = [
        r#"{"gap":"missing-pin","id":"pin-1","fix":"pin gatekeeper","scope":"repo"}"#,
        r#"{"gap":"bad-rule","id":"rule-1","fix":"fix gatekeeper","scope":"tool"}"#,
    ]
    .join("\n");
    let with_gaps = FakeToolRunner::new(&[("gatekeeper", Some(0), &two_gaps, ""), ("shed", Some(0), "", "")]);
    assert_eq!(
        run_setup_job(&svc, "demo", &cwd, true, &with_gaps, "test")?.filed.len(),
        2
    );
    let demo_num = first_open_number(demo_host)?;
    let gk_num = first_open_number(gk_host)?;

    // Outages: non-zero exit, timeout/spawn error, missing tool, and malformed JSONL must NOT close real gaps.
    for (label, runner) in &gk_outage_runners() {
        let rep = run_setup_job(&svc, "demo", &cwd, true, runner, "test")?;
        assert_eq!(rep.closed.len(), 0, "{label} must not close real gaps: {rep:?}");
        assert!(demo_host.list_issues(true)?.iter().any(|i| i.number == demo_num));
        assert!(gk_host.list_issues(true)?.iter().any(|i| i.number == gk_num));
    }

    // Recovery 1: tool works again with same gaps -> zero duplicate re-filing, and failure issues close!
    let r_recover = run_setup_job(&svc, "demo", &cwd, true, &with_gaps, "test")?;
    assert_eq!(
        r_recover.filed.len(),
        0,
        "must not re-file existing gaps: {r_recover:?}"
    );
    assert_eq!(demo_host.list_issues(true)?.len(), 1);
    assert_eq!(first_open_number(gk_host)?, gk_num);
    assert_eq!(gk_host.list_issues(true)?.len(), 1);

    // Recovery 2: gaps fixed -> gatekeeper exits 0 cleanly -> both original issues auto-close!
    let (_, clean) = gk_rule_runners();
    assert_eq!(run_setup_job(&svc, "demo", &cwd, true, &clean, "test")?.closed.len(), 2);
    assert_eq!(demo_host.list_issues(true)?.len(), 0);
    assert_eq!(gk_host.list_issues(true)?.len(), 0);
    Ok(())
}

#[test]
fn invalid_agents_tools_toml_does_not_close_open_custom_tool_gaps() -> Result<()> {
    let wt = Arc::new(DirWorktree::new("invalid-tools-toml")?);
    let (svc, hosts) = multi_repo_service(
        vec![("demo", RepoConfig::default()), ("blocks", RepoConfig::default())],
        wt_arc(&wt),
    )?;
    let demo_host = hosts.get("demo").ok_or_else(|| anyhow!("missing demo host"))?;
    let blocks_host = hosts.get("blocks").ok_or_else(|| anyhow!("missing blocks host"))?;
    let cwd = wt.root.join("demo-job-setup");
    std::fs::create_dir_all(cwd.join(".agents"))?;
    std::fs::write(
        cwd.join(".agents/tools.toml"),
        "[[tool]]\nname = \"blocks\"\nrepo = \"blocks\"\n",
    )?;

    let out = [
        r#"{"gap":"missing-cfg","id":"cfg-1","fix":"add cfg","scope":"repo"}"#,
        r#"{"gap":"schema-old","id":"schema-1","fix":"upgrade","scope":"tool"}"#,
    ]
    .join("\n");
    let runner = FakeToolRunner::new(&[
        ("gatekeeper", Some(0), "", ""),
        ("shed", Some(0), "", ""),
        ("blocks", Some(0), &out, ""),
    ]);
    assert_eq!(run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?.filed.len(), 2);

    // Corrupt `.agents/tools.toml` -> files `tools-toml-invalid`, must NOT close `blocks:cfg-1` or `blocks:schema-1`!
    std::fs::write(cwd.join(".agents/tools.toml"), "[[tool\nbroken = [")?;
    assert_eq!(
        run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?.closed.len(),
        0
    );
    assert!(demo_host
        .list_issues(true)?
        .iter()
        .any(|i| i.title == "setup: demo blocks:cfg-1"));
    assert!(blocks_host
        .list_issues(true)?
        .iter()
        .any(|i| i.title == "setup: blocks blocks:schema-1"));
    Ok(())
}

fn set_queue_stage(svc: &DroverService, repo: &str, issue: u64, stage: IssueStage, lane: Option<&str>) -> Result<()> {
    svc.with_store(|s| {
        let mut entry = s
            .queue_get(repo, issue)?
            .ok_or_else(|| anyhow!("missing queue entry"))?;
        entry.stage = stage;
        entry.lane = lane.map(str::to_string);
        s.queue_upsert(&entry)
    })
}

#[test]
fn close_gone_skips_in_flight_or_busy_issues() -> Result<()> {
    let (_wt, svc, host, cwd) = verify_demo_fixture("skip-busy-close")?;
    let (_, runner) = gk_rule_runners();
    let _ = run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?;
    let issue_num = host
        .list_issues(true)?
        .first()
        .ok_or_else(|| anyhow!("missing verify issue"))?
        .number;
    assert_eq!(svc.with_store_ro(|s| s.queue_list(Some("demo"), true))??, Vec::new());

    // Owner manually queues the backlog setup issue and a lane starts working on it -> must NOT close!
    let _ = svc.queue_add("demo", issue_num, "owner")?;
    set_queue_stage(&svc, "demo", issue_num, IssueStage::Impl, Some("drv-demo-1-impl"))?;
    std::fs::create_dir_all(cwd.join(".drover"))?;
    std::fs::write(cwd.join(".drover/verify.md"), "# Verify\n")?;
    assert_eq!(
        run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?.closed.len(),
        0
    );
    assert_eq!(host.list_issues(true)?.len(), 1);

    // Once lane ends and issue returns to Queued with no active lane -> closes cleanly and updates the queue entry.
    set_queue_stage(&svc, "demo", issue_num, IssueStage::Queued, None)?;
    assert_eq!(
        run_setup_job(&svc, "demo", &cwd, true, &runner, "test")?.closed.len(),
        1
    );
    assert_eq!(host.list_issues(true)?.len(), 0);
    assert_eq!(
        svc.with_store_ro(|s| s.queue_get("demo", issue_num))??.map(|e| e.stage),
        Some(IssueStage::Closed)
    );
    Ok(())
}

#[test]
fn removed_repo_from_config_does_not_keep_tool_gap_active_forever() -> Result<()> {
    let MultiCallerFixture {
        svc, hosts, dir1, dir2, ..
    } = multi_caller_gk_fixture("removed-repo-tool-gap")?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let (broken, clean) = gk_rule_runners();

    let _ = run_setup_job(&svc, "app1", &dir1, true, &broken, "test")?;
    assert_eq!(gk_host.list_issues(true)?.len(), 1);

    // Remove `app1` from config; `app2` scans cleanly -> gatekeeper issue closes!
    let mut updated_cfg = svc.config_snapshot()?;
    updated_cfg.repo.remove("app1");
    svc.replace_config(updated_cfg)?;
    assert_eq!(
        run_setup_job(&svc, "app2", &dir2, true, &clean, "test")?.closed.len(),
        1
    );
    assert_eq!(gk_host.list_issues(true)?.len(), 0);
    Ok(())
}

#[test]
fn ad_hoc_dir_scan_does_not_record_setup_scanned_event() -> Result<()> {
    let (wt, svc, _host, _cwd) = verify_demo_fixture("adhoc-dir-scan")?;
    let adhoc = wt.root.join("feature-branch-checkout");
    std::fs::create_dir_all(&adhoc)?;

    // Scanning with `dir = Some(...)` returns gaps but MUST NOT write `setup-scanned`.
    let res = svc.setup_scan("demo", Some(&adhoc), "cli")?;
    assert!(res.gaps.iter().any(|g| g.id == "verify-recipe"));
    assert_eq!(
        svc.with_store_ro(|s| s.events_of_kind_all_repos(EVENT_SCANNED))??.len(),
        0
    );

    // Scanning the repo's job worktree (`dir = None`) DOES record `setup-scanned`.
    let _ = svc.setup_scan("demo", None, "cli")?;
    assert_eq!(
        svc.with_store_ro(|s| s.events_of_kind_all_repos(EVENT_SCANNED))??.len(),
        1
    );
    Ok(())
}

#[test]
fn malformed_close_gone_command_output_returns_error_and_keeps_issues_open() -> Result<()> {
    let wt = Arc::new(DirWorktree::new("cmd-bad-jsonl")?);
    let mode = wt.root.join("mode.txt");
    std::fs::write(&mode, "good")?;

    let mut rcfg = RepoConfig::default();
    rcfg.job.insert(
        "setup".into(),
        ScheduledJobConfig {
            enabled: false,
            ..setup_scan::job_config(&RepoConfig::default())
        },
    );
    rcfg.job.insert(
        "lint-gap".into(),
        ScheduledJobConfig {
            kind: "command".into(),
            interval_secs: Some(60),
            cmd: Some(format!(
                "if [ \"$(cat '{}')\" = 'good' ]; then printf '{{\"item\":\"rust-fmt\",\"report\":\"run cargo fmt\"}}\\n'; else printf 'corrupt-line\\n'; fi",
                mode.display()
            )),
            close_gone: Some(true),
            ..ScheduledJobConfig::default()
        },
    );

    let (svc, host, _lanes) = demo_service_with(rcfg, wt_arc(&wt))?;
    let _ = svc.run_due_jobs(true, Some("demo"), "test")?;
    assert_eq!(host.list_issues(true)?.len(), 1);

    // Corrupt stdout line -> job reports error and MUST NOT falsely close the open issue!
    std::fs::write(&mode, "bad")?;
    let reports = svc.run_due_jobs(true, Some("demo"), "test")?;
    let rep = reports
        .iter()
        .find(|r| r.job == "lint-gap")
        .ok_or_else(|| anyhow!("missing lint-gap report"))?;
    assert_eq!(rep.status, "error");
    assert_eq!(host.list_issues(true)?.len(), 1);
    Ok(())
}

/// Finding #5: `scan_ratchet_recipes` iterates built-in ratchet jobs (`all_ratchet_jobs`) so a broken
/// `.drover/ratchet/speed-build.toml` shows up as a required setup gap without needing `ratchet = true` in config.
#[test]
fn broken_builtin_ratchet_recipe_shows_up_as_required_setup_gap() -> Result<()> {
    let wt = DirWorktree::new("broken-builtin-recipe")?;
    std::fs::create_dir_all(wt.root.join(".drover/ratchet"))?;
    std::fs::write(wt.root.join(".drover/ratchet/speed-build.toml"), "not = [valid toml")?;

    let mut cfg = Config::default();
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            slug: "org/demo".into(),
            ..RepoConfig::default()
        },
    );
    let runner = FakeToolRunner::new(&[]);
    let res = scan_with_runner(&cfg, "demo", &wt.root, &runner)?;
    assert!(
        res.gaps
            .iter()
            .any(|g| g.id == "ratchet-recipe-speed-build" && g.required),
        "expected required gap for broken built-in speed-build recipe: {:?}",
        res.gaps
    );
    assert!(
        res.items.iter().any(|i| i.item == "ratchet-recipe-speed-build"),
        "expected required item for broken built-in speed-build recipe: {:?}",
        res.items
    );

    // Disabling the built-in job silences its recipe check.
    let mut cfg_off = Config::default();
    let mut rcfg_off = RepoConfig {
        slug: "org/demo".into(),
        ..RepoConfig::default()
    };
    rcfg_off.job.insert(
        "speed-build".into(),
        ScheduledJobConfig {
            enabled: false,
            ..ScheduledJobConfig::default()
        },
    );
    cfg_off.repo.insert("demo".into(), rcfg_off);
    let res_off = scan_with_runner(&cfg_off, "demo", &wt.root, &runner)?;
    assert!(
        res_off.gaps.iter().all(|g| g.id != "ratchet-recipe-speed-build"),
        "disabled built-in speed-build must not emit a gap: {:?}",
        res_off.gaps
    );
    Ok(())
}

fn backlog_demo_and_gk_fixture(name: &str) -> Result<(Arc<DirWorktree>, DroverService, FakeHost, FakeHost, PathBuf)> {
    let wt = Arc::new(DirWorktree::new(name)?);
    let demo_cfg = RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "verify".into()],
        ..RepoConfig::default()
    };
    let (svc, hosts) = multi_repo_service(
        vec![("demo", demo_cfg), ("gatekeeper", RepoConfig::default())],
        wt_arc(&wt),
    )?;
    let demo_host = hosts.get("demo").ok_or_else(|| anyhow!("missing demo host"))?.clone();
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gk host"))?
        .clone();
    let cwd = wt.root.join("demo-job-setup");
    std::fs::create_dir_all(&cwd)?;
    Ok((wt, svc, demo_host, gk_host, cwd))
}

/// Regression test for drover#121: the daily `setup` job must file required repo and tool gaps into the forge
/// backlog (deduped by `<!-- drover-setup-gap: ... -->` while open) without ever auto-queuing them, while still
/// surfacing gaps via `setup_snapshot` (`/api/v1/setup`) and allowing the owner to queue selectively.
#[test]
fn setup_job_files_gaps_in_backlog_only_never_auto_queues() -> Result<()> {
    let (_wt, svc, demo_host, gk_host, cwd) = backlog_demo_and_gk_fixture("backlog-only-never-auto-queues")?;
    let tool_gaps = concat!(
        r#"{"gap":"rust/coverage","fix":"install cargo-llvm-cov","scope":"repo"}"#,
        "\n",
        r#"{"gap":"swift/law","fix":"teach gatekeeper swift laws","scope":"tool"}"#,
    );
    let runner = FakeToolRunner::new(&[("gatekeeper", Some(0), tool_gaps, ""), ("shed", Some(0), "", "")]);

    let rep = run_setup_job(&svc, "demo", &cwd, true, &runner, "scheduler")?;
    assert_eq!(rep.filed.len(), 3);
    let demo_open = demo_host.list_issues(true)?;
    let gk_open = gk_host.list_issues(true)?;
    assert_eq!((demo_open.len(), gk_open.len()), (2, 1));
    assert!(demo_open.iter().all(|i| i.body.contains("<!-- drover-setup-gap: ")));
    assert!(gk_open
        .iter()
        .all(|i| i.body.contains("<!-- drover-setup-gap: gatekeeper:swift/law -->")));

    // Never auto-queued: both active and full queue_list stay empty across all repos.
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, false))??, Vec::new());
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());

    // `/api/v1/setup` snapshot still exposes all recorded gaps read-only.
    let snap = svc.setup_snapshot(Some("demo"))?;
    let demo_snap = snap.repos.first().ok_or_else(|| anyhow!("missing demo snapshot"))?;
    for expected in ["verify-recipe", "gatekeeper:rust/coverage", "gatekeeper:swift/law"] {
        assert!(demo_snap.gaps.iter().any(|g| g.id == expected));
    }

    // Re-running dedupes open backlog issues by marker and keeps the queue empty.
    let rep2 = run_setup_job(&svc, "demo", &cwd, true, &runner, "scheduler")?;
    assert_eq!(rep2.filed.len(), 0);
    assert_eq!(
        (demo_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (2, 1)
    );
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());

    // Owner can still manually queue a selected setup issue from the backlog.
    let chosen = first_open_number(&demo_host)?;
    let _ = svc.queue_add("demo", chosen, "owner")?;
    let queued = svc.with_store_ro(|s| s.queue_list(None, false))??;
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued.first().map(|e| (e.repo.as_str(), e.issue)),
        Some(("demo", chosen))
    );
    Ok(())
}
