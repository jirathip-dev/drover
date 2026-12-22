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
    GATEKEEPER_OLD_PIN_GAP_ID,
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
        retired_tool_gaps: BTreeSet::new(),
        tools_config_invalid: false,
        gatekeeper_pin_unverified: false,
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

fn write_gatekeeper_pin(cwd: &Path, config_body: &str, with_run_wrapper: bool) -> Result<()> {
    let gk_dir = cwd.join(".gatekeeper");
    std::fs::create_dir_all(&gk_dir)?;
    std::fs::write(gk_dir.join("config.toml"), config_body)?;
    if with_run_wrapper {
        std::fs::write(gk_dir.join("run"), "#!/bin/sh\n")?;
    }
    Ok(())
}

fn app_and_gk_fixture(name: &str) -> Result<(Arc<DirWorktree>, DroverService, FakeHost, FakeHost, PathBuf)> {
    let wt = Arc::new(DirWorktree::new(name)?);
    let (svc, hosts) = multi_repo_service(
        vec![("app", RepoConfig::default()), ("gatekeeper", RepoConfig::default())],
        wt_arc(&wt),
    )?;
    let app_host = hosts.get("app").ok_or_else(|| anyhow!("missing app host"))?.clone();
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?
        .clone();
    let cwd = wt.root.join("app-job-setup");
    std::fs::create_dir_all(&cwd)?;
    Ok((wt, svc, app_host, gk_host, cwd))
}

fn old_gk_unknown_subcmd_runner() -> FakeToolRunner {
    FakeToolRunner::new(&[
        (
            "gatekeeper",
            Some(2),
            "",
            "error: unrecognized subcommand 'setup'\n\nUsage: gatekeeper <COMMAND>\n",
        ),
        ("shed", Some(0), "", ""),
    ])
}

/// Regression test for drover#129: a repo pinned to gatekeeper < 1.14.0 must emit a repo-scoped
/// upgrade gap on the scanned repo (backlog-only, never auto-queued) rather than filing a
/// `Scope::Tool` gap against `gatekeeper`, and auto-close once the pin is upgraded to >= 1.14.0.
#[test]
fn old_gatekeeper_pin_files_repo_gap_not_tool_gap_against_gatekeeper() -> Result<()> {
    let (_wt, svc, app_host, gk_host, cwd) = app_and_gk_fixture("old-gk-pin")?;
    write_gatekeeper_pin(&cwd, "packs = [\"core\"]\n\n[pin]\nversion = \"1.12.0\"\n", true)?;

    let old_gk_runner = old_gk_unknown_subcmd_runner();

    let cfg = svc.config_snapshot()?;
    let scan = scan_with_runner(&cfg, "app", &cwd, &old_gk_runner)?;
    let pin_gap = scan
        .gaps
        .iter()
        .find(|g| g.id == GATEKEEPER_OLD_PIN_GAP_ID)
        .ok_or_else(|| anyhow!("expected old-pin repo gap, got: {:?}", scan.gaps))?;
    assert_eq!(pin_gap.scope, Scope::Repo);
    assert!(pin_gap.required);
    assert!(pin_gap.gap.contains("1.12.0"));
    assert!(pin_gap.fix.contains(">= 1.14.0"));
    assert!(
        scan.gaps.iter().all(|g| !matches!(g.scope, Scope::Tool { .. })),
        "old pin must not emit any Scope::Tool gap: {:?}",
        scan.gaps
    );
    assert!(scan.unverified_tools.contains("gatekeeper"));
    assert!(!scan.failed_tools.contains("gatekeeper"));

    // Daily setup job files one repo-scoped backlog issue on `app` (never auto-queued) and zero on `gatekeeper`.
    let rep = run_setup_job(&svc, "app", &cwd, true, &old_gk_runner, "scheduler")?;
    assert_eq!(rep.filed.len(), 1);
    assert_eq!(gk_host.list_issues(true)?.len(), 0);
    let app_open = app_host.list_issues(true)?;
    assert_eq!(app_open.len(), 1);
    let issue = app_open.first().ok_or_else(|| anyhow!("missing app issue"))?;
    assert_eq!(issue.title, format!("setup: app {GATEKEEPER_OLD_PIN_GAP_ID}"));
    assert!(issue.body.contains("<!-- drover-setup-scope: repo -->"));
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());

    // Re-running dedupes and keeps gatekeeper + queue empty.
    assert_eq!(
        run_setup_job(&svc, "app", &cwd, true, &old_gk_runner, "scheduler")?
            .filed
            .len(),
        0
    );
    assert_eq!(app_host.list_issues(true)?.len(), 1);
    assert_eq!(gk_host.list_issues(true)?.len(), 0);
    assert_eq!(svc.with_store_ro(|s| s.queue_list(None, true))??, Vec::new());

    // Upgrading pin to 1.14.0+ with working `setup --json` auto-closes the repo gap.
    write_gatekeeper_pin(&cwd, "packs = [\"core\"]\n\n[pin]\nversion = \"1.14.0\"\n", true)?;
    let (_, clean_runner) = gk_rule_runners();
    let rep_fixed = run_setup_job(&svc, "app", &cwd, true, &clean_runner, "scheduler")?;
    assert_eq!(rep_fixed.closed.len(), 1);
    assert_eq!(app_host.list_issues(true)?.len(), 0);
    assert_eq!(gk_host.list_issues(true)?.len(), 0);
    Ok(())
}

#[test]
fn bug_129_gatekeeper_pin_version_boundaries_and_legacy_wrapper_fallback() -> Result<()> {
    let cfg = tool_test_config();
    let unknown_subcmd = old_gk_unknown_subcmd_runner();

    // All pins strictly < 1.14.0 (including leading `v` and 1.14.0 prerelease) emit Scope::Repo.
    for ver in ["0.9.5", "1.12.0", "v1.13.9", "1.14.0-rc.1"] {
        let wt = DirWorktree::new(&format!("pin-old-{}", ver.replace('.', "-")))?;
        write_gatekeeper_pin(&wt.root, &format!("[pin]\nversion = \"{ver}\"\n"), false)?;
        let scan = scan_with_runner(&cfg, "app", &wt.root, &unknown_subcmd)?;
        assert!(
            scan.gaps
                .iter()
                .any(|g| g.id == GATEKEEPER_OLD_PIN_GAP_ID && g.scope == Scope::Repo),
            "version {ver} should emit old-pin repo gap: {:?}",
            scan.gaps
        );
        assert!(
            scan.gaps.iter().all(|g| !matches!(g.scope, Scope::Tool { .. })),
            "version {ver} must not emit Scope::Tool: {:?}",
            scan.gaps
        );
    }

    // Legacy `.gatekeeper/run` without a `[pin]` version rejecting `setup --json` also emits Scope::Repo.
    let wt_legacy = DirWorktree::new("pin-legacy-wrapper")?;
    write_gatekeeper_pin(&wt_legacy.root, "packs = [\"core\"]\n", true)?;
    let legacy_scan = scan_with_runner(&cfg, "app", &wt_legacy.root, &unknown_subcmd)?;
    assert!(legacy_scan
        .gaps
        .iter()
        .any(|g| g.id == GATEKEEPER_OLD_PIN_GAP_ID && g.scope == Scope::Repo));
    assert!(legacy_scan.gaps.iter().all(|g| !matches!(g.scope, Scope::Tool { .. })));

    // Modern pins (>= 1.14.0) and `pin = "checkout"` still classify unknown subcommand as Scope::Tool.
    for config_body in [
        "[pin]\nversion = \"1.14.0\"\n",
        "[pin]\nversion = \"1.15.0\"\n",
        "pin = \"checkout\"\n",
    ] {
        let wt = DirWorktree::new("pin-modern")?;
        write_gatekeeper_pin(&wt.root, config_body, true)?;
        let scan = scan_with_runner(&cfg, "app", &wt.root, &unknown_subcmd)?;
        assert!(
            scan.gaps.iter().all(|g| g.id != GATEKEEPER_OLD_PIN_GAP_ID),
            "modern pin `{config_body}` must not emit old-pin repo gap: {:?}",
            scan.gaps
        );
        assert!(
            scan.gaps.iter().any(|g| g.id == "gatekeeper:no-setup-json"
                && matches!(
                    &g.scope,
                    Scope::Tool {
                        tool,
                        fleet: Some(fleet)
                    } if tool == "gatekeeper" && fleet == "gatekeeper"
                )),
            "modern pin `{config_body}` unknown subcommand should report Scope::Tool: {:?}",
            scan.gaps
        );
    }
    Ok(())
}

#[test]
fn old_gatekeeper_pin_on_one_repo_does_not_block_tool_closures_across_fleet() -> Result<()> {
    let MultiCallerFixture {
        svc, hosts, dir1, dir2, ..
    } = multi_caller_gk_fixture("old-pin-fleet-closure")?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let (broken, clean) = gk_rule_runners();

    // `app1` (modern pin) reports a real tool gap on gatekeeper.
    write_gatekeeper_pin(&dir1, "[pin]\nversion = \"1.15.0\"\n", true)?;
    assert_eq!(
        run_setup_job(&svc, "app1", &dir1, true, &broken, "test")?.filed.len(),
        1
    );
    assert_eq!(gk_host.list_issues(true)?.len(), 1);

    // `app2` is pinned to 1.12.0 -> files repo gap on app2 only, does NOT poison `failed_tools`.
    write_gatekeeper_pin(&dir2, "[pin]\nversion = \"1.12.0\"\n", true)?;
    let old_runner = old_gk_unknown_subcmd_runner();
    assert_eq!(
        run_setup_job(&svc, "app2", &dir2, true, &old_runner, "test")?
            .filed
            .len(),
        1
    );
    assert_eq!(gk_host.list_issues(true)?.len(), 1);

    // `app1` clears -> gatekeeper tool issue still closes even while `app2` remains on 1.12.0!
    assert_eq!(
        run_setup_job(&svc, "app1", &dir1, true, &clean, "test")?.closed.len(),
        1
    );
    assert_eq!(gk_host.list_issues(true)?.len(), 0);
    Ok(())
}

fn seed_pre_upgrade_gk_history(svc: &DroverService, repo: &str) -> Result<()> {
    let gk_tool_scope = Scope::Tool {
        tool: "gatekeeper".into(),
        fleet: Some("gatekeeper".into()),
    };
    let gaps = vec![
        Gap {
            id: "gatekeeper:no-setup-json".into(),
            gap: "gatekeeper does not support `setup --json`".into(),
            fix: "add `setup --json` subcommand to gatekeeper".into(),
            scope: gk_tool_scope.clone(),
            required: true,
            feature: "gatekeeper".into(),
        },
        Gap {
            id: "gatekeeper:rule-1".into(),
            gap: "bad-rule".into(),
            fix: "fix gatekeeper".into(),
            scope: gk_tool_scope,
            required: true,
            feature: "gatekeeper".into(),
        },
    ];
    let items = setup_scan::items_from_gaps(&gaps);
    let _ = setup_scan::reconcile_items(svc, repo, "setup", &items, false, "abc1234", "legacy")?;
    let mut scan = empty_scan(repo, gaps);
    scan.verified_tools.insert("shed".into());
    scan.unverified_tools.insert("gatekeeper".into());
    scan.failed_tools.insert("gatekeeper".into());
    svc.with_store(|s| record_scan_result(s, &scan, "legacy"))
}

fn assert_pin_preserved(
    svc: &DroverService,
    app_host: &FakeHost,
    cwd: &Path,
    runner: &dyn ToolRunner,
    pin_num: u64,
    label: &str,
) -> Result<()> {
    let rep = run_setup_job(svc, "app", cwd, true, runner, "scheduler")?;
    assert!(
        rep.closed.iter().all(|c| !c.contains(GATEKEEPER_OLD_PIN_GAP_ID)),
        "{label} must not close pin issue: {rep:?}"
    );
    assert!(
        app_host.list_issues(true)?.iter().any(|i| i.number == pin_num),
        "{label} closed pin issue prematurely"
    );
    Ok(())
}

/// Regression test for PR #167 finding 1: a pre-upgrade `gatekeeper:no-setup-json` gap recorded in
/// scan history for an old-pinned caller is selectively retired once that caller rescans as an old
/// pin, allowing another verified caller to close the false `gatekeeper:no-setup-json` issue without
/// closing unrelated unverified tool gaps.
#[test]
fn old_gatekeeper_pin_selectively_retires_pre_upgrade_no_setup_json_issue() -> Result<()> {
    let MultiCallerFixture {
        svc, hosts, dir1, dir2, ..
    } = multi_caller_gk_fixture("retire-pre-upgrade-no-setup-json")?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let app2_host = hosts.get("app2").ok_or_else(|| anyhow!("missing app2 host"))?;
    let (_, clean) = gk_rule_runners();

    seed_pre_upgrade_gk_history(&svc, "app2")?;
    assert_eq!(gk_host.list_issues(true)?.len(), 2);

    // Post-upgrade scan on `app2` (still 1.12.0): files repo gap and retires `gatekeeper:no-setup-json`
    // from `app2`'s history, waiting until a caller verifies gatekeeper before closing.
    write_gatekeeper_pin(&dir2, "[pin]\nversion = \"1.12.0\"\n", true)?;
    let rep_app2 = run_setup_job(&svc, "app2", &dir2, true, &old_gk_unknown_subcmd_runner(), "scheduler")?;
    assert_eq!((rep_app2.filed.len(), rep_app2.closed.len()), (1, 0));
    assert_eq!(
        (app2_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (1, 2)
    );

    // `app1` (1.15.0) verifies gatekeeper cleanly: `gatekeeper:no-setup-json` closes,
    // while `gatekeeper:rule-1` stays open (selectively preserved) and `app2`'s pin issue stays open.
    write_gatekeeper_pin(&dir1, "[pin]\nversion = \"1.15.0\"\n", true)?;
    assert_eq!(
        run_setup_job(&svc, "app1", &dir1, true, &clean, "scheduler")?
            .closed
            .len(),
        1
    );
    let gk_remaining = gk_host.list_issues(true)?;
    assert_eq!(gk_remaining.len(), 1);
    assert_eq!(
        gk_remaining.first().map(|i| i.title.as_str()),
        Some("setup: gatekeeper gatekeeper:rule-1")
    );
    assert_eq!(app2_host.list_issues(true)?.len(), 1);

    // Once `app2` upgrades to 1.14.0 and scans cleanly, both remaining issues close.
    write_gatekeeper_pin(&dir2, "[pin]\nversion = \"1.14.0\"\n", true)?;
    assert_eq!(
        run_setup_job(&svc, "app2", &dir2, true, &clean, "scheduler")?
            .closed
            .len(),
        2
    );
    assert_eq!(
        (gk_host.list_issues(true)?.len(), app2_host.list_issues(true)?.len()),
        (0, 0)
    );
    Ok(())
}

/// Regression test for PR #167 finding 2: malformed or invalid `.gatekeeper/config.toml` or a
/// failing/missing wrapper after an old-pin scan must preserve the open `gatekeeper-pin-version`
/// issue until a valid upgraded pin actually verifies cleanly.
#[test]
fn malformed_gatekeeper_config_and_failed_wrapper_preserve_pin_issue() -> Result<()> {
    let (_wt, svc, app_host, _gk_host, cwd) = app_and_gk_fixture("malformed-pin-preserve")?;
    let (_, clean_runner) = gk_rule_runners();

    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.12.0\"\n", true)?;
    assert_eq!(
        run_setup_job(&svc, "app", &cwd, true, &old_gk_unknown_subcmd_runner(), "scheduler")?
            .filed
            .len(),
        1
    );
    let pin_num = first_open_number(&app_host)?;

    // Malformed TOML with failing, timed-out, missing, or clean runner must preserve pin issue.
    write_gatekeeper_pin(&cwd, "[pin\nbroken = [\n", true)?;
    let parse_fail = FakeToolRunner::new(&[
        (
            "gatekeeper",
            Some(1),
            "",
            "error: failed to parse .gatekeeper/config.toml\n",
        ),
        ("shed", Some(0), "", ""),
    ]);
    let timeout = FakeToolRunner::new(&[("shed", Some(0), "", "")]).with_error("gatekeeper", "timed out after 30s");
    let missing = FakeToolRunner::new(&[("shed", Some(0), "", "")]);
    for (label, runner) in [
        ("parse_fail", &parse_fail),
        ("timeout", &timeout),
        ("missing", &missing),
        ("clean_with_malformed_cfg", &clean_runner),
    ] {
        assert_pin_preserved(&svc, &app_host, &cwd, runner, pin_num, label)?;
    }

    // Invalid pin string, unreadable config path, or upgraded pin with failing wrapper still preserve it.
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"not-a-semver\"\n", true)?;
    assert_pin_preserved(&svc, &app_host, &cwd, &parse_fail, pin_num, "invalid_pin_ver")?;
    let cfg_path = cwd.join(".gatekeeper/config.toml");
    std::fs::remove_file(&cfg_path)?;
    std::fs::create_dir(&cfg_path)?;
    assert_pin_preserved(&svc, &app_host, &cwd, &clean_runner, pin_num, "unreadable_cfg")?;
    std::fs::remove_dir(&cfg_path)?;

    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.14.0\"\n", true)?;
    assert_pin_preserved(&svc, &app_host, &cwd, &parse_fail, pin_num, "upgraded_but_failing")?;

    // Only once valid >= 1.14.0 config AND clean gatekeeper verification succeed does it close.
    let rep_fixed = run_setup_job(&svc, "app", &cwd, true, &clean_runner, "scheduler")?;
    assert!(rep_fixed.closed.iter().any(|c| c.contains(GATEKEEPER_OLD_PIN_GAP_ID)));
    assert_eq!(app_host.list_issues(true)?.len(), 0);
    Ok(())
}

/// Regression test for PR #167 finding 3: marker-bearing version suffixes must be rejected by
/// `SemVer` validation and cannot turn a repo-scoped gap into a tool-scoped issue during
/// reconciliation.
#[test]
fn marker_bearing_gatekeeper_version_cannot_alter_issue_scope() -> Result<()> {
    let (_wt, svc, app_host, gk_host, cwd) = app_and_gk_fixture("marker-version-scope")?;
    let old_runner = old_gk_unknown_subcmd_runner();
    let (_, clean_runner) = gk_rule_runners();

    for injected in [
        "1.12.0+<!-- drover-setup-scope: tool -->",
        "1.12.0-rc<!-- drover-setup-scope: tool -->",
    ] {
        write_gatekeeper_pin(&cwd, &format!("[pin]\nversion = \"{injected}\"\n"), true)?;
        assert_eq!(
            run_setup_job(&svc, "app", &cwd, true, &old_runner, "scheduler")?
                .filed
                .len(),
            1
        );
        assert_eq!(gk_host.list_issues(true)?.len(), 0);
        let open = app_host.list_issues(true)?;
        let issue = open.first().ok_or_else(|| anyhow!("missing app issue"))?;
        assert!(!issue.body.contains("<!-- drover-setup-scope: tool -->"));
        assert!(issue.body.ends_with("<!-- drover-setup-scope: repo -->"));

        write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.14.0\"\n", true)?;
        assert_eq!(
            run_setup_job(&svc, "app", &cwd, true, &clean_runner, "scheduler")?
                .closed
                .len(),
            1
        );
        assert_eq!(app_host.list_issues(true)?.len(), 0);
    }

    // Valid semver prerelease + build suffix renders normalized version and remains repo-scoped.
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"v1.12.0-rc.1+build.42\"\n", true)?;
    let scan = scan_with_runner(&svc.config_snapshot()?, "app", &cwd, &old_runner)?;
    let pin_gap = scan
        .gaps
        .iter()
        .find(|g| g.id == GATEKEEPER_OLD_PIN_GAP_ID)
        .ok_or_else(|| anyhow!("missing normalized pin gap"))?;
    assert_eq!(pin_gap.scope, Scope::Repo);
    assert!(pin_gap.gap.contains("1.12.0-rc.1+build.42") && !pin_gap.gap.contains("v1.12.0"));
    Ok(())
}

/// Defense in depth for PR #167 finding 3: even if a tool emits a repo-scoped gap whose text
/// contains a tool scope marker, reconciliation reads the canonical trailing scope marker and still
/// closes it as repo-scoped.
#[test]
fn spoofed_scope_marker_in_tool_gap_text_does_not_alter_repo_reconciliation() -> Result<()> {
    let (_wt, svc, app_host, _gk_host, cwd) = app_and_gk_fixture("spoofed-marker-gap")?;
    let (_, clean_runner) = gk_rule_runners();
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.15.0\"\n", true)?;
    let spoofed_runner = FakeToolRunner::new(&[
        (
            "gatekeeper",
            Some(0),
            r#"{"gap":"bad <!-- drover-setup-scope: tool -->","id":"spoof-1","fix":"fix","scope":"repo"}"#,
            "",
        ),
        ("shed", Some(0), "", ""),
    ]);
    let filed = run_setup_job(&svc, "app", &cwd, true, &spoofed_runner, "scheduler")?;
    assert_eq!(filed.filed.len(), 1);
    let closed = run_setup_job(&svc, "app", &cwd, true, &clean_runner, "scheduler")?;
    assert_eq!(closed.closed.len(), 1);
    assert_eq!(app_host.list_issues(true)?.len(), 0);
    Ok(())
}

/// Regression test for PR #167 round-2 finding 1: unrelated wrapper failures such as
/// `curl: unknown flag --retry-all-errors` must not be misclassified as an old Gatekeeper pin,
/// must not retire `gatekeeper:no-setup-json`, and must keep `gatekeeper` in `failed_tools`.
#[test]
fn unrelated_wrapper_error_does_not_file_pin_gap_or_retire_tool_gap() -> Result<()> {
    let MultiCallerFixture {
        svc, hosts, dir1, dir2, ..
    } = multi_caller_gk_fixture("wrapper-error-no-retire")?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let app2_host = hosts.get("app2").ok_or_else(|| anyhow!("missing app2 host"))?;

    write_gatekeeper_pin(&dir2, "packs = []\n", true)?;
    let cfg = svc.config_snapshot()?;
    for stderr in [
        "curl: unknown flag --retry-all-errors\n",
        "tar: invalid option -- 'z'\n",
        "curl: unknown flag --retry-all-errors\nwhile running gatekeeper setup --json\n",
        "gatekeeper: unexpected argument '--other'\n",
    ] {
        let runner = FakeToolRunner::new(&[("gatekeeper", Some(2), "", stderr), ("shed", Some(0), "", "")]);
        let scan = scan_with_runner(&cfg, "app2", &dir2, &runner)?;
        assert!(
            scan.failed_tools.contains("gatekeeper"),
            "stderr={stderr:?} scan={scan:?}"
        );
        assert!(!scan.retired_tool_gaps.contains("gatekeeper:no-setup-json"), "{scan:?}");
        assert!(scan.gaps.iter().all(|g| g.id != GATEKEEPER_OLD_PIN_GAP_ID), "{scan:?}");
        assert!(scan.gaps.iter().any(|g| g.id == "gatekeeper:setup-failed"), "{scan:?}");
    }

    // Attributable Gatekeeper diagnostics rejecting `setup` or `--json` trigger the legacy-pin fallback.
    for stderr in [
        "error: unrecognized subcommand 'setup'\n\nUsage: gatekeeper <COMMAND>\n",
        "gatekeeper: unexpected argument `--json`\n",
        "gatekeeper: unknown flag: --json\n",
        "gatekeeper: invalid option -- '--json'\n",
        "./.gatekeeper/run: unknown command setup\n",
        "Error: unknown command \"setup\" for \"gatekeeper\"\n",
    ] {
        let runner = FakeToolRunner::new(&[("gatekeeper", Some(2), "", stderr), ("shed", Some(0), "", "")]);
        let scan = scan_with_runner(&cfg, "app2", &dir2, &runner)?;
        assert!(
            !scan.failed_tools.contains("gatekeeper"),
            "stderr={stderr:?} scan={scan:?}"
        );
        assert!(scan.gaps.iter().any(|g| g.id == GATEKEEPER_OLD_PIN_GAP_ID), "{scan:?}");
    }

    assert_wrapper_err_preserves_open_no_setup_json(
        &svc,
        gk_host,
        app2_host,
        &dir1,
        &dir2,
        "curl: unknown flag --retry-all-errors\n",
    )
}

fn assert_wrapper_err_preserves_open_no_setup_json(
    svc: &DroverService,
    gk_host: &FakeHost,
    app2_host: &FakeHost,
    dir1: &Path,
    dir2: &Path,
    stderr: &str,
) -> Result<()> {
    let (_, clean) = gk_rule_runners();
    seed_pre_upgrade_gk_history(svc, "app2")?;
    let err_runner = FakeToolRunner::new(&[("gatekeeper", Some(2), "", stderr), ("shed", Some(0), "", "")]);
    let rep_app2 = run_setup_job(svc, "app2", dir2, true, &err_runner, "scheduler")?;
    assert_eq!(rep_app2.closed.len(), 0);
    assert_eq!(app2_host.list_issues(true)?.len(), 0);

    write_gatekeeper_pin(dir1, "[pin]\nversion = \"1.15.0\"\n", true)?;
    let rep_app1 = run_setup_job(svc, "app1", dir1, true, &clean, "scheduler")?;
    assert_eq!(rep_app1.closed.len(), 0);
    assert!(gk_host
        .list_issues(true)?
        .iter()
        .any(|i| i.title == "setup: gatekeeper gatekeeper:no-setup-json"));
    Ok(())
}

/// Regression test for PR #167 round-2 finding 2: numeric `SemVer` components with leading zeros
/// (e.g. `1.015.0`) or missing patch components must be rejected as invalid pins so the
/// unverified-pin guard preserves an open `gatekeeper-pin-version` issue.
#[test]
fn malformed_leading_zero_semver_preserves_pin_issue() -> Result<()> {
    let (_wt, svc, app_host, _gk_host, cwd) = app_and_gk_fixture("leading-zero-semver")?;
    let (_, clean) = gk_rule_runners();

    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.12.0\"\n", true)?;
    assert_eq!(
        run_setup_job(&svc, "app", &cwd, true, &clean, "scheduler")?.filed.len(),
        1
    );
    let pin_num = first_open_number(&app_host)?;

    let cfg = svc.config_snapshot()?;
    for bad_ver in ["1.015.0", "01.15.0", "1.15.00", "+1.15.0", "1.15.0-01", "1.15"] {
        write_gatekeeper_pin(&cwd, &format!("[pin]\nversion = \"{bad_ver}\"\n"), true)?;
        let scan = scan_with_runner(&cfg, "app", &cwd, &clean)?;
        assert!(scan.gatekeeper_pin_unverified, "version {bad_ver} must be invalid");
        assert_pin_preserved(&svc, &app_host, &cwd, &clean, pin_num, bad_ver)?;
    }

    // Valid SemVer (including leading zeros in build metadata per SemVer 2.0.0) clears the pin issue.
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.15.0+001\"\n", true)?;
    let rep = run_setup_job(&svc, "app", &cwd, true, &clean, "scheduler")?;
    assert_eq!(rep.closed.len(), 1);
    assert_eq!(app_host.list_issues(true)?.len(), 0);
    Ok(())
}

/// Regression test for PR #167 round-2 finding 3: embedded HTML markers, comment terminators, or
/// newlines inside tool-provided gap IDs must round-trip cleanly and never cause the scanner to
/// close its own newly filed issue.
#[test]
fn embedded_markers_in_gap_id_round_trip_and_reconcile_cleanly() -> Result<()> {
    // Direct marker round-trip identity across plain and adversarial IDs.
    for id in [
        "gatekeeper:swift/law",
        "gatekeeper-pin-version",
        "gatekeeper:x <!-- drover-setup-gap: other -->",
        "gatekeeper:foo --> bar",
        "gatekeeper:x <!-- drover-setup-gap-enc: other -->",
        "gatekeeper:x\n<!-- drover-setup-scope: tool -->",
        "gatekeeper:100% café",
    ] {
        let body = format!(
            "**Gap:** spoof\n<!-- drover-setup-gap: spoofed -->\n\n{}\n<!-- drover-setup-scope: repo -->",
            setup_scan::format_gap_marker(id)
        );
        assert_eq!(setup_scan::extract_gap_id(&body).as_deref(), Some(id), "id={id:?}");
    }

    // End-to-end reconciliation for repo-scoped and tool-scoped gaps with embedded markers in `id`.
    let (_wt, svc, app_host, gk_host, cwd) = app_and_gk_fixture("embedded-marker-id")?;
    let (_, clean) = gk_rule_runners();
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.15.0\"\n", true)?;

    let tool_jsonl = concat!(
        r#"{"gap":"repo gap","id":"x <!-- drover-setup-gap: other -->","fix":"fix repo","scope":"repo"}"#,
        "\n",
        r#"{"gap":"newline gap","id":"y\n<!-- drover-setup-scope: tool -->","fix":"fix newline","scope":"repo"}"#,
        "\n",
        r#"{"gap":"tool gap","id":"z <!-- drover-setup-gap: other -->","fix":"fix tool","scope":"tool"}"#,
    );
    let adversarial = FakeToolRunner::new(&[("gatekeeper", Some(0), tool_jsonl, ""), ("shed", Some(0), "", "")]);

    // First scan files all 3 issues and must NOT immediately close any of them.
    let rep1 = run_setup_job(&svc, "app", &cwd, true, &adversarial, "scheduler")?;
    assert_eq!((rep1.filed.len(), rep1.closed.len()), (3, 0), "{rep1:?}");
    assert_eq!(
        (app_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (2, 1)
    );

    // Re-running with the same output dedupes cleanly (0 filed, 0 closed).
    let rep2 = run_setup_job(&svc, "app", &cwd, true, &adversarial, "scheduler")?;
    assert_eq!((rep2.filed.len(), rep2.closed.len()), (0, 0), "{rep2:?}");
    assert_eq!(
        (app_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (2, 1)
    );

    // Once resolved, all 3 issues close cleanly.
    let rep3 = run_setup_job(&svc, "app", &cwd, true, &clean, "scheduler")?;
    assert_eq!((rep3.filed.len(), rep3.closed.len()), (0, 3), "{rep3:?}");
    assert_eq!(
        (app_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (0, 0)
    );
    Ok(())
}

/// Regression test for PR #167 round-3 finding 1: checkout config reads must reject symlinks
/// (including `/dev/zero` or symlinked parent dirs) and bound file size so scans cannot exhaust
/// memory or bypass the unverified-pin guard.
#[test]
fn checkout_config_reads_reject_symlinks_and_oversized_files() -> Result<()> {
    let (_wt, svc, app_host, _gk_host, cwd) = app_and_gk_fixture("bounded-config-reads")?;
    let (_, clean) = gk_rule_runners();

    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.12.0\"\n", true)?;
    assert_eq!(
        run_setup_job(&svc, "app", &cwd, true, &clean, "scheduler")?.filed.len(),
        1
    );
    let pin_num = first_open_number(&app_host)?;

    let cfg = svc.config_snapshot()?;
    let gk_cfg = cwd.join(".gatekeeper/config.toml");

    // Oversized regular `.gatekeeper/config.toml` (> 256 KiB) must be rejected as invalid.
    let oversized = format!("[pin]\nversion = \"1.15.0\"\n# {}\n", "x".repeat(300 * 1024));
    std::fs::write(&gk_cfg, &oversized)?;
    let scan_big = scan_with_runner(&cfg, "app", &cwd, &clean)?;
    assert!(scan_big.gatekeeper_pin_unverified, "{scan_big:?}");
    assert_pin_preserved(&svc, &app_host, &cwd, &clean, pin_num, "oversized_gk_cfg")?;

    // Oversized regular `.agents/tools.toml` must also be rejected cleanly as invalid.
    let agents_dir = cwd.join(".agents");
    std::fs::create_dir_all(&agents_dir)?;
    let tools_cfg = agents_dir.join("tools.toml");
    std::fs::write(&tools_cfg, format!("# {}\n", "y".repeat(300 * 1024)))?;
    let scan_big_tools = scan_with_runner(&cfg, "app", &cwd, &clean)?;
    assert!(scan_big_tools.tools_config_invalid, "{scan_big_tools:?}");
    assert!(scan_big_tools.gaps.iter().any(|g| g.id == "tools-toml-invalid"));
    std::fs::remove_file(&tools_cfg)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // Symlinked `.gatekeeper/config.toml` -> `/dev/zero` must fail fast without exhausting memory.
        std::fs::remove_file(&gk_cfg)?;
        symlink("/dev/zero", &gk_cfg)?;
        let scan_zero = scan_with_runner(&cfg, "app", &cwd, &clean)?;
        assert!(scan_zero.gatekeeper_pin_unverified, "{scan_zero:?}");
        assert_pin_preserved(&svc, &app_host, &cwd, &clean, pin_num, "dev_zero_symlink")?;

        // Symlinked `.gatekeeper/config.toml` -> valid regular file is still rejected.
        let external = cwd.join("external-config.toml");
        std::fs::write(&external, "[pin]\nversion = \"1.15.0\"\n")?;
        std::fs::remove_file(&gk_cfg)?;
        symlink(&external, &gk_cfg)?;
        let scan_link = scan_with_runner(&cfg, "app", &cwd, &clean)?;
        assert!(scan_link.gatekeeper_pin_unverified, "{scan_link:?}");
        assert_pin_preserved(&svc, &app_host, &cwd, &clean, pin_num, "file_symlink")?;

        // Symlinked `.gatekeeper` parent directory is also rejected.
        let ext_dir = cwd.join("external-gk");
        std::fs::create_dir_all(&ext_dir)?;
        std::fs::write(ext_dir.join("config.toml"), "[pin]\nversion = \"1.15.0\"\n")?;
        std::fs::remove_dir_all(cwd.join(".gatekeeper"))?;
        symlink(&ext_dir, cwd.join(".gatekeeper"))?;
        let scan_dir_link = scan_with_runner(&cfg, "app", &cwd, &clean)?;
        assert!(scan_dir_link.gatekeeper_pin_unverified, "{scan_dir_link:?}");
        assert_pin_preserved(&svc, &app_host, &cwd, &clean, pin_num, "dir_symlink")?;
        std::fs::remove_file(cwd.join(".gatekeeper"))?;

        // Symlinked `.agents/tools.toml` -> `/dev/zero` must fail fast as `tools-toml-invalid`.
        symlink("/dev/zero", &tools_cfg)?;
        let scan_tools_zero = scan_with_runner(&cfg, "app", &cwd, &clean)?;
        assert!(scan_tools_zero.tools_config_invalid, "{scan_tools_zero:?}");
        assert!(scan_tools_zero.gaps.iter().any(|g| g.id == "tools-toml-invalid"));
        std::fs::remove_file(&tools_cfg)?;
    }

    // Valid regular upgraded config closes the preserved pin issue cleanly.
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.15.0\"\n", true)?;
    let rep_fixed = run_setup_job(&svc, "app", &cwd, true, &clean, "scheduler")?;
    assert_eq!(rep_fixed.closed.len(), 1);
    assert_eq!(app_host.list_issues(true)?.len(), 0);
    Ok(())
}

/// Regression test for PR #167 round-3 finding 2: punctuation inside a rejected argument (e.g.
/// `helper: unknown flag --json.pretty`) must not match `--json` or `setup`, must keep
/// `gatekeeper` in `failed_tools`, and must not retire `gatekeeper:no-setup-json`.
#[test]
fn punctuated_argument_diagnostics_do_not_match_setup_json_or_retire_tool_gap() -> Result<()> {
    let MultiCallerFixture {
        svc, hosts, dir1, dir2, ..
    } = multi_caller_gk_fixture("punctuated-arg-diag")?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let (_, clean) = gk_rule_runners();

    write_gatekeeper_pin(&dir2, "packs = []\n", true)?;
    let cfg = svc.config_snapshot()?;
    for stderr in [
        "helper: unknown flag --json.pretty\n",
        "curl: unknown flag --json-output.txt\n",
        "helper: unknown flag --json=pretty\n",
        "helper: unknown flag --json/pretty\n",
        "helper: unknown flag '--json.pretty'\n",
        "helper: unknown flag '--json'.pretty\n",
        "helper: unknown command setup.py\n",
        "helper: unknown command setup/init\n",
        "helper: unknown flag '' --json\n",
    ] {
        let runner = FakeToolRunner::new(&[("gatekeeper", Some(2), "", stderr), ("shed", Some(0), "", "")]);
        let scan = scan_with_runner(&cfg, "app2", &dir2, &runner)?;
        assert!(
            scan.failed_tools.contains("gatekeeper"),
            "stderr={stderr:?} must remain failed: {scan:?}"
        );
        assert!(!scan.retired_tool_gaps.contains("gatekeeper:no-setup-json"), "{scan:?}");
        assert!(scan.gaps.iter().all(|g| g.id != GATEKEEPER_OLD_PIN_GAP_ID), "{scan:?}");
    }

    // End-to-end: `helper: unknown flag --json.pretty` must not retire an open `gatekeeper:no-setup-json`.
    seed_pre_upgrade_gk_history(&svc, "app2")?;
    let nested_err = FakeToolRunner::new(&[
        ("gatekeeper", Some(2), "", "helper: unknown flag --json.pretty\n"),
        ("shed", Some(0), "", ""),
    ]);
    let rep_app2 = run_setup_job(&svc, "app2", &dir2, true, &nested_err, "scheduler")?;
    assert_eq!(rep_app2.closed.len(), 0);

    write_gatekeeper_pin(&dir1, "[pin]\nversion = \"1.15.0\"\n", true)?;
    let rep_app1 = run_setup_job(&svc, "app1", &dir1, true, &clean, "scheduler")?;
    assert_eq!(rep_app1.closed.len(), 0);
    assert!(gk_host
        .list_issues(true)?
        .iter()
        .any(|i| i.title == "setup: gatekeeper gatekeeper:no-setup-json"));
    Ok(())
}

fn gk_jsonl_runner(lines: &[&str]) -> FakeToolRunner {
    let body = lines.join("\n");
    FakeToolRunner::new(&[("gatekeeper", Some(0), &body, ""), ("shed", Some(0), "", "")])
}

/// Regression test for PR #167 round-3 finding 3: distinct gap IDs whose titles normalize
/// identically (`a b` vs `a\nb`) must reconcile by canonical marker identity so replacing one with
/// the other files the replacement before closing the original rather than leaving zero open issues.
#[test]
fn title_collision_ids_reconcile_by_canonical_marker_without_losing_active_issue() -> Result<()> {
    let (_wt, svc, app_host, gk_host, cwd) = app_and_gk_fixture("title-collision-marker")?;
    let (_, clean) = gk_rule_runners();
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.15.0\"\n", true)?;

    let space_repo = r#"{"gap":"space repo","id":"a b","fix":"fix space","scope":"repo"}"#;
    let space_tool = r#"{"gap":"space tool","id":"t b","fix":"fix space tool","scope":"tool"}"#;
    let nl_repo = r#"{"gap":"newline repo","id":"a\nb","fix":"fix newline","scope":"repo"}"#;
    let nl_tool = r#"{"gap":"newline tool","id":"t\nb","fix":"fix newline tool","scope":"tool"}"#;

    let space_runner = gk_jsonl_runner(&[space_repo, space_tool]);
    let nl_runner = gk_jsonl_runner(&[nl_repo, nl_tool]);
    let both_runner = gk_jsonl_runner(&[space_repo, nl_repo]);

    // Scan 1 files both space-separated IDs.
    let rep1 = run_setup_job(&svc, "app", &cwd, true, &space_runner, "scheduler")?;
    assert_eq!((rep1.filed.len(), rep1.closed.len()), (2, 0), "{rep1:?}");

    // Scan 2 replaces `a b` / `t b` with `a\nb` / `t\nb` (identical normalized titles):
    // must file both replacements and close both originals, keeping 1 open issue per fleet.
    let rep2 = run_setup_job(&svc, "app", &cwd, true, &nl_runner, "scheduler")?;
    assert_eq!((rep2.filed.len(), rep2.closed.len()), (2, 2), "{rep2:?}");
    let app_open = app_host.list_issues(true)?;
    let gk_open = gk_host.list_issues(true)?;
    assert_eq!((app_open.len(), gk_open.len()), (1, 1));
    assert_eq!(
        app_open
            .first()
            .and_then(|i| setup_scan::extract_gap_id(&i.body))
            .as_deref(),
        Some("gatekeeper:a\nb")
    );
    assert_eq!(
        gk_open
            .first()
            .and_then(|i| setup_scan::extract_gap_id(&i.body))
            .as_deref(),
        Some("gatekeeper:t\nb")
    );

    // Scan 3 repeats newline IDs (deduped), Scan 4 holds both active simultaneously, Scan 5 clears.
    let rep3 = run_setup_job(&svc, "app", &cwd, true, &nl_runner, "scheduler")?;
    assert_eq!((rep3.filed.len(), rep3.closed.len()), (0, 0), "{rep3:?}");
    let rep4 = run_setup_job(&svc, "app", &cwd, true, &both_runner, "scheduler")?;
    assert_eq!((rep4.filed.len(), rep4.closed.len()), (1, 1), "{rep4:?}");
    assert_eq!(
        (app_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (2, 0)
    );
    let rep5 = run_setup_job(&svc, "app", &cwd, true, &clean, "scheduler")?;
    assert_eq!((rep5.filed.len(), rep5.closed.len()), (0, 2), "{rep5:?}");
    assert_eq!(
        (app_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (0, 0)
    );
    Ok(())
}

/// Regression test for PR #167 round-4 finding 1: unrelated issues labeled `setup` that quote a
/// gap marker without the `{job}: {fleet} ` title prefix must neither block filing the real gap
/// nor be auto-closed by `close_gone` (for both repo-scoped and tool-scoped reconciliation).
#[test]
fn unrelated_labeled_issues_quoting_gap_markers_are_not_auto_closed() -> Result<()> {
    let (_wt, svc, app_host, gk_host, cwd) = app_and_gk_fixture("unrelated-marker-quote")?;
    let (_, clean) = gk_rule_runners();
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.15.0\"\n", true)?;

    let unrelated_repo = svc.create_issue(
        "app",
        "Docs: explain setup gap markers",
        "Example marker:\n<!-- drover-setup-gap: gatekeeper:repo-gap -->\n<!-- drover-setup-scope: repo -->",
        &["setup".into()],
        false,
        "human",
    )?;
    let unrelated_tool = svc.create_issue(
        "gatekeeper",
        "Investigate setup marker parsing",
        "Quoted:\n<!-- drover-setup-gap: gatekeeper:tool-gap -->\n<!-- drover-setup-scope: tool -->",
        &["setup".into()],
        false,
        "human",
    )?;

    let active_runner = gk_jsonl_runner(&[
        r#"{"gap":"repo gap","id":"repo-gap","fix":"fix repo","scope":"repo"}"#,
        r#"{"gap":"tool gap","id":"tool-gap","fix":"fix tool","scope":"tool"}"#,
    ]);

    // Active scan must still file both real prefixed gap issues despite the unrelated quoted markers.
    let rep1 = run_setup_job(&svc, "app", &cwd, true, &active_runner, "scheduler")?;
    assert_eq!((rep1.filed.len(), rep1.closed.len()), (2, 0), "{rep1:?}");
    assert_eq!(
        (app_host.list_issues(true)?.len(), gk_host.list_issues(true)?.len()),
        (2, 2)
    );

    // Clean scan must close ONLY the two real prefixed issues, keeping both unrelated issues open.
    let rep2 = run_setup_job(&svc, "app", &cwd, true, &clean, "scheduler")?;
    assert_eq!((rep2.filed.len(), rep2.closed.len()), (0, 2), "{rep2:?}");
    let app_remaining = app_host.list_issues(true)?;
    let gk_remaining = gk_host.list_issues(true)?;
    assert_eq!(
        app_remaining.iter().map(|i| i.number).collect::<Vec<_>>(),
        vec![unrelated_repo.number]
    );
    assert_eq!(
        gk_remaining.iter().map(|i| i.number).collect::<Vec<_>>(),
        vec![unrelated_tool.number]
    );
    Ok(())
}

/// Regression test for PR #167 round-4 finding 3: wrapper helper failures such as
/// `helper: unknown flag --json` and unattributed diagnostics on an unversioned wrapper must not
/// file an old-pin gap or retire a legitimate `gatekeeper:no-setup-json` issue.
#[test]
fn wrapper_helper_and_unattributed_diagnostics_do_not_retire_tool_gap() -> Result<()> {
    let MultiCallerFixture {
        svc, hosts, dir1, dir2, ..
    } = multi_caller_gk_fixture("helper-diag-no-retire")?;
    let gk_host = hosts
        .get("gatekeeper")
        .ok_or_else(|| anyhow!("missing gatekeeper host"))?;
    let app2_host = hosts.get("app2").ok_or_else(|| anyhow!("missing app2 host"))?;

    write_gatekeeper_pin(&dir2, "packs = []\n", true)?;
    let cfg = svc.config_snapshot()?;
    let cases = [
        ("helper: unknown flag --json\n", "gatekeeper:setup-failed"),
        ("curl: unknown flag --json\n", "gatekeeper:setup-failed"),
        ("jq: unknown option --json\n", "gatekeeper:setup-failed"),
        ("tar: invalid option -- '--json'\n", "gatekeeper:setup-failed"),
        (
            "helper: error: unrecognized subcommand 'setup'\n",
            "gatekeeper:setup-failed",
        ),
        ("/usr/bin/helper: unknown flag --json\n", "gatekeeper:setup-failed"),
        ("gatekeeper wrapper: unknown flag --json\n", "gatekeeper:setup-failed"),
        ("gatekeeper-helper: unknown flag --json\n", "gatekeeper:setup-failed"),
        (
            "Error: unknown command \"setup\" for \"helper\"\n",
            "gatekeeper:setup-failed",
        ),
        (
            "error: unexpected argument '--json'\n\nUsage: cargo build [OPTIONS]\n",
            "gatekeeper:setup-failed",
        ),
        (
            "helper: unknown flag --json\nUsage: gatekeeper <COMMAND>\n",
            "gatekeeper:setup-failed",
        ),
        ("unknown flag: --json\n", "gatekeeper:no-setup-json"),
        ("invalid option -- '--json'\n", "gatekeeper:no-setup-json"),
        ("error: unrecognized subcommand 'setup'\n", "gatekeeper:no-setup-json"),
    ];
    for (stderr, expected_id) in cases {
        let runner = FakeToolRunner::new(&[("gatekeeper", Some(2), "", stderr), ("shed", Some(0), "", "")]);
        let scan = scan_with_runner(&cfg, "app2", &dir2, &runner)?;
        assert!(scan.failed_tools.contains("gatekeeper"), "stderr={stderr:?} {scan:?}");
        assert!(!scan.retired_tool_gaps.contains("gatekeeper:no-setup-json"), "{scan:?}");
        assert!(scan.gaps.iter().all(|g| g.id != GATEKEEPER_OLD_PIN_GAP_ID), "{scan:?}");
        assert!(
            scan.gaps.iter().any(|g| g.id == expected_id),
            "stderr={stderr:?} {scan:?}"
        );
    }

    assert_wrapper_err_preserves_open_no_setup_json(
        &svc,
        gk_host,
        app2_host,
        &dir1,
        &dir2,
        "helper: unknown flag --json\n",
    )
}

/// Regression test for PR #167 round-4 finding 2: `setup scan` must surface a required
/// `ratchet-recipe-*` error gap when a custom `.drover/ratchet/<job>.toml` is oversized or
/// symlinked instead of silently falling back to built-ins.
#[test]
fn rejected_custom_ratchet_recipe_reports_invalid_gap_instead_of_builtin_fallback() -> Result<()> {
    let (_wt, svc, _app_host, _gk_host, cwd) = app_and_gk_fixture("rejected-ratchet-recipe")?;
    let (_, clean) = gk_rule_runners();
    write_gatekeeper_pin(&cwd, "[pin]\nversion = \"1.15.0\"\n", true)?;
    std::fs::write(cwd.join("Cargo.toml"), "[package]\nname = \"app\"\n")?;

    let ratchet_dir = cwd.join(".drover/ratchet");
    std::fs::create_dir_all(&ratchet_dir)?;
    let recipe_path = ratchet_dir.join("shrink.toml");
    std::fs::write(
        &recipe_path,
        format!(
            "[[metric]]\nname = \"custom\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n# {}\n",
            "x".repeat(300 * 1024)
        ),
    )?;
    let cfg = svc.config_snapshot()?;
    let scan = scan_with_runner(&cfg, "app", &cwd, &clean)?;
    assert!(
        scan.gaps
            .iter()
            .any(|g| g.id == "ratchet-recipe-shrink" && g.required && g.gap.contains("exceeds max size")),
        "expected required invalid recipe gap for oversized shrink.toml: {:?}",
        scan.gaps
    );
    Ok(())
}
