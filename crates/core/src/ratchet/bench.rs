//! Built-in benchmark and wall-clock timing helpers for ratchet recipes (S4 `speed-app` and S5 `speed-build`).
//!
//! - [`status_ms`] and [`idle_pass_peak_mb`] exercise drover's own runtime paths against a deterministic in-memory
//!   fleet so `.drover/ratchet/speed-app.toml` measures real changes without touching `~/.config/drover` or live
//!   daemons.
//! - [`wall_ms`] measures a build or test command's wall-clock duration in milliseconds with optional untimed prep
//!   steps (`--prep`, `--clean-rust-workspace`, `--pm-script`), printing one finite number for `speed-build`.

use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::WorktreeManager;
use crate::host::fake::FakeHost;
use crate::model::{IssueStage, QueueEntry, WorkflowState};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default status benchmark iterations.
pub const DEFAULT_STATUS_ITERS: u32 = 50;
/// Default idle drive pass benchmark iterations.
pub const DEFAULT_IDLE_PASSES: u32 = 10;

/// Minimal worktree manager for in-memory runtime benchmarks; never touches the filesystem.
struct BenchWorktree;

impl WorktreeManager for BenchWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-bench-issue-{issue}")))
    }

    fn run_checks(&self, _cwd: &Path, _cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-bench-job-{job}")))
    }
}

/// Populate deterministic queue items, events, and asks for one benchmark repo.
fn seed_repo_state(store: &Store, name: &str, idle: bool) -> Result<()> {
    const STAGES: [IssueStage; 5] = [
        IssueStage::Queued,
        IssueStage::Impl,
        IssueStage::Checking,
        IssueStage::Review,
        IssueStage::Merged,
    ];
    for i in 1_u64..=40 {
        let stage = if idle {
            IssueStage::Merged
        } else {
            let idx = usize::try_from(i).unwrap_or(0) % STAGES.len();
            STAGES.get(idx).copied().unwrap_or(IssueStage::Merged)
        };
        let entry = QueueEntry {
            repo: name.to_string(),
            issue: i,
            position: i64::try_from(i).unwrap_or(0),
            stage,
            round: 0,
            blocked_by: vec![],
            lane: None,
            pr_number: if stage == IssueStage::Checking || stage == IssueStage::Review {
                Some(i + 100)
            } else {
                None
            },
            pr_url: None,
            pr_draft: false,
            issue_url: None,
            title: Some(format!("Bench issue {name}#{i}")),
            head_sha: None,
            failed_heads: vec![],
            last_verdict: None,
            waiting: None,
            updated_at: 1_700_000_000,
            workflow: WorkflowState::default(),
        };
        store.queue_upsert(&entry)?;
    }
    for e in 0_u64..100 {
        store.append_event(
            name,
            Some((e % 40) + 1),
            "drive-pass",
            "bench",
            &serde_json::json!({"step": e}),
        )?;
    }
    for a in 1_u64..=4 {
        store.create_ask(
            name,
            Some(a),
            "owner",
            &format!("Bench ask {name}#{a}?"),
            &["Approve".into(), "Hold".into()],
            "bench",
        )?;
    }
    Ok(())
}

/// Build a deterministic in-memory service seeded with realistic fleet state (5 repos, queue items, events, asks).
/// When `idle` is true every queue item is terminal so `drive_now` executes a full idle pass without spawning lanes.
fn seeded_service(idle: bool) -> Result<DroverService> {
    let repo_names = ["alpha", "beta", "gamma", "delta", "epsilon"];
    let mut repos = BTreeMap::new();
    for name in repo_names {
        repos.insert(
            name.to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: format!("bench/{name}"),
                check_cmd: Some("true".into()),
                ..RepoConfig::default()
            },
        );
    }
    let cfg = Config {
        repo: repos,
        ..Config::default()
    };
    let store = Store::open_memory()?;
    for name in repo_names {
        seed_repo_state(&store, name, idle)?;
    }
    let host = FakeHost::new();
    let lanes = Arc::new(FakeLaneRunner::new());
    Ok(DroverService::with_components(
        cfg,
        store,
        lanes,
        Arc::new(BenchWorktree),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    ))
}

fn mean_ms_per_iter(elapsed: Duration, iters: u32) -> f64 {
    elapsed.as_secs_f64() * 1000.0 / f64::from(iters.max(1))
}

/// Measure mean milliseconds per `DroverService::status()` call over `iters` iterations (after a short warmup).
pub fn status_ms(iters: u32) -> Result<f64> {
    let iters = iters.max(1);
    let svc = seeded_service(false)?;
    for _ in 0..3 {
        let snap = svc.status()?;
        let _ = black_box(snap);
    }
    let start = Instant::now();
    for _ in 0..iters {
        let snap = svc.status()?;
        let _ = black_box(snap);
    }
    Ok(mean_ms_per_iter(start.elapsed(), iters))
}

/// Parse Linux `/proc/self/status` for `VmHWM: <kB>` (peak resident set size in KiB).
pub(crate) fn parse_vm_hwm_kib(status_text: &str) -> Option<f64> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let num = rest.split_whitespace().next()?;
            return num.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0);
        }
    }
    None
}

/// Parse macOS `/usr/bin/time -l` stderr for `<bytes>  maximum resident set size`.
pub(crate) fn parse_time_l_max_rss_bytes(stderr: &str) -> Option<f64> {
    for line in stderr.lines().rev() {
        if let Some(num) = line.trim().strip_suffix("maximum resident set size") {
            return num.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0);
        }
    }
    None
}

fn stderr_tail(bytes: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(bytes);
    stderr
        .lines()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Measure a child process's kernel peak resident set size in MiB via macOS `/usr/bin/time -l` (no `unsafe`).
pub(crate) fn measure_child_peak_rss_mib(exe: &Path, args: &[&str]) -> Result<f64> {
    let out = Command::new("/usr/bin/time")
        .arg("-l")
        .arg(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("measuring peak RSS via `/usr/bin/time -l {}`", exe.display()))?;
    if !out.status.success() {
        bail!(
            "peak RSS child `{}` failed ({}): {}",
            exe.display(),
            out.status,
            stderr_tail(&out.stderr)
        );
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let bytes = parse_time_l_max_rss_bytes(&stderr)
        .ok_or_else(|| anyhow!("could not parse `maximum resident set size` from `/usr/bin/time -l`"))?;
    Ok(bytes / (1024.0 * 1024.0))
}

/// Current process true kernel peak resident memory (Linux `/proc/self/status` `VmHWM`) in MiB, without `unsafe`.
fn self_peak_rss_mib() -> Result<f64> {
    let text = std::fs::read_to_string("/proc/self/status").context(
        "true peak RSS is unavailable on this platform (requires Linux `/proc/self/status` `VmHWM` or macOS `/usr/bin/time -l`)",
    )?;
    let kib = parse_vm_hwm_kib(&text).ok_or_else(|| anyhow!("`/proc/self/status` did not report `VmHWM`"))?;
    Ok(kib / 1024.0)
}

/// Run `passes` idle `drive_now` passes over a seeded fleet (used both directly and as the `--inner` macOS child).
pub fn run_idle_passes(passes: u32) -> Result<()> {
    let passes = passes.max(1);
    let svc = seeded_service(true)?;
    for _ in 0..passes {
        let reports = svc.drive_now(None, "bench")?;
        let _ = black_box(reports);
    }
    drop(svc);
    Ok(())
}

/// Run `passes` idle `drive_now` passes over a seeded fleet and report kernel peak RSS in MiB.
///
/// On macOS, `inner_exe` (the current `drover` binary) is required so `bench idle-pass --inner` runs under
/// `/usr/bin/time -l` and reports true `maximum resident set size` (`ru_maxrss`). On Linux, `/proc/self/status`
/// `VmHWM` is read directly in-process. Never falls back to end-of-run `ps` RSS.
pub fn idle_pass_peak_mb(passes: u32, inner_exe: Option<&Path>) -> Result<f64> {
    let passes = passes.max(1);
    if cfg!(target_os = "macos") {
        let exe = inner_exe.ok_or_else(|| {
            anyhow!(
                "macOS peak RSS requires `inner_exe` so `/usr/bin/time -l` can measure true maximum resident set size"
            )
        })?;
        let passes_s = passes.to_string();
        return measure_child_peak_rss_mib(exe, &["bench", "idle-pass", "--passes", &passes_s, "--inner"]);
    }
    let svc = seeded_service(true)?;
    for _ in 0..passes {
        let reports = svc.drive_now(None, "bench")?;
        let _ = black_box(reports);
    }
    let mib = self_peak_rss_mib()?;
    drop(svc);
    Ok(mib)
}

/// Package manager detected in a Node / TypeScript repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackageManager {
    Pnpm,
    Yarn,
    Bun,
    Npm,
}

impl PackageManager {
    pub(crate) fn program(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
            Self::Npm => "npm",
        }
    }
}

/// Detect the JS/TS package manager from lockfiles at `cwd`.
pub(crate) fn detect_package_manager(cwd: &Path) -> PackageManager {
    if cwd.join("pnpm-lock.yaml").exists() {
        PackageManager::Pnpm
    } else if cwd.join("yarn.lock").exists() {
        PackageManager::Yarn
    } else if cwd.join("bun.lock").exists() || cwd.join("bun.lockb").exists() {
        PackageManager::Bun
    } else {
        PackageManager::Npm
    }
}

/// Whether `cwd` uses Yarn Berry (v2+), which takes `--immutable` instead of `--frozen-lockfile`.
fn is_yarn_berry(cwd: &Path) -> bool {
    if cwd.join(".yarnrc.yml").exists() {
        return true;
    }
    let Ok(text) = std::fs::read_to_string(cwd.join("package.json")) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(pm) = val.get("packageManager").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(ver) = pm.strip_prefix("yarn@") else {
        return false;
    };
    ver.split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 2)
}

/// Lockfile-aware dependency install arguments for `pm` in `cwd`.
pub(crate) fn pm_install_args(cwd: &Path, pm: PackageManager) -> &'static [&'static str] {
    match pm {
        PackageManager::Pnpm | PackageManager::Bun => &["install", "--frozen-lockfile"],
        PackageManager::Yarn => {
            if is_yarn_berry(cwd) {
                &["install", "--immutable"]
            } else {
                &["install", "--frozen-lockfile"]
            }
        }
        PackageManager::Npm => {
            if cwd.join("package-lock.json").exists() || cwd.join("npm-shrinkwrap.json").exists() {
                &["ci", "--no-audit", "--no-fund"]
            } else {
                &["install", "--no-audit", "--no-fund"]
            }
        }
    }
}

const PM_STAMP_REL: &str = "node_modules/.drover-pm-stamp";
const RUST_WARMUP_STAMP_NAME: &str = ".drover-rust-warmup-stamp";
const PM_LOCKFILES: [&str; 6] = [
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "package-lock.json",
    "npm-shrinkwrap.json",
];

fn format_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// Content fingerprint of the detected package manager, `package.json`, and lockfiles in `cwd`.
pub(crate) fn pm_install_fingerprint(cwd: &Path, pm: PackageManager) -> String {
    let mut hasher = Sha256::new();
    hasher.update(pm.program().as_bytes());
    hasher.update(b"\0");
    for rel in std::iter::once("package.json").chain(PM_LOCKFILES) {
        if let Ok(bytes) = std::fs::read(cwd.join(rel)) {
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            hasher.update(&bytes);
            hasher.update(b"\0");
        }
    }
    format_hex(&hasher.finalize())
}

/// Whether JS/TS dependencies are installed in `cwd` (`node_modules/` or Yarn `PnP` `.pnp.{cjs,mjs}`).
fn pm_deps_present(cwd: &Path) -> bool {
    cwd.join("node_modules").is_dir() || cwd.join(".pnp.cjs").is_file() || cwd.join(".pnp.mjs").is_file()
}

/// Stamp file location for `--pm-install`: inside `node_modules/` when present, or in the system temp dir
/// (keyed by canonical `cwd`) for Yarn `PnP` so the working tree stays clean.
fn pm_stamp_path(cwd: &Path) -> PathBuf {
    if cwd.join("node_modules").is_dir() {
        return cwd.join(PM_STAMP_REL);
    }
    let canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canon.to_string_lossy().as_bytes());
    std::env::temp_dir().join(format!("drover-pm-stamp-{}", format_hex(&hasher.finalize())))
}

/// Install JS/TS dependencies via `install_fn` when deps are missing or `package.json`/lockfiles changed.
/// Recomputes the stamp *after* install so a newly created `package-lock.json` is reflected in the cache.
/// Returns `true` when `install_fn` ran and `false` when the cached stamp skipped it.
fn ensure_pm_installed_with<F>(cwd: &Path, pm: PackageManager, install_fn: F) -> Result<bool>
where
    F: FnOnce(&Path, PackageManager, &[&str]) -> Result<()>,
{
    let pre_fp = pm_install_fingerprint(cwd, pm);
    if pm_deps_present(cwd) && std::fs::read_to_string(pm_stamp_path(cwd)).is_ok_and(|s| s.trim() == pre_fp) {
        return Ok(false);
    }
    let args = pm_install_args(cwd, pm);
    install_fn(cwd, pm, args)?;
    if pm_deps_present(cwd) {
        let post_fp = pm_install_fingerprint(cwd, pm);
        drop(std::fs::write(pm_stamp_path(cwd), format!("{post_fp}\n")));
    }
    Ok(true)
}

/// Install JS/TS dependencies untimed when dependencies are missing or `package.json`/lockfiles changed.
fn ensure_pm_installed(cwd: &Path, pm: PackageManager) -> Result<()> {
    let _ = ensure_pm_installed_with(cwd, pm, |dir, mgr, args| {
        let label = format!("`{} {}`", mgr.program(), args.join(" "));
        run_checked(dir, mgr.program(), args, &label)
    })?;
    Ok(())
}

/// Whether `cmd` is npm's default `init` placeholder (`echo "Error: no test specified" && exit 1`).
fn is_npm_placeholder_script(script: &str, cmd: &str) -> bool {
    if script != "test" {
        return false;
    }
    let lower = cmd.to_ascii_lowercase();
    lower.contains("error: no test specified") && lower.contains("exit 1")
}

/// Whether `package.json` text defines a usable (non-empty, non-npm-placeholder) `scripts.<script>` entry.
pub(crate) fn package_has_script(package_json: &str, script: &str) -> Result<bool> {
    let val: serde_json::Value = serde_json::from_str(package_json).context("parsing package.json")?;
    Ok(val
        .get("scripts")
        .and_then(|s| s.get(script))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|cmd| !cmd.trim().is_empty() && !is_npm_placeholder_script(script, cmd)))
}

/// Parsed subset of `cargo metadata --no-deps --format-version 1` needed for cached warmup and package cleaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustWorkspaceMeta {
    pub target_dir: PathBuf,
    /// Unambiguous `name@version` package specs (or `name` when version is absent).
    pub package_specs: Vec<String>,
    pub manifest_paths: Vec<PathBuf>,
}

/// Extract Cargo workspace `target_directory`, `name@version` package specs, and manifest paths from
/// `cargo metadata --no-deps --format-version 1` JSON.
pub(crate) fn parse_rust_workspace_meta(cwd: &Path, metadata_json: &str) -> Result<RustWorkspaceMeta> {
    let val: serde_json::Value = serde_json::from_str(metadata_json).context("parsing cargo metadata")?;
    let pkgs = val
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("cargo metadata missing `packages` array"))?;
    let target_dir = val
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| cwd.join("target"), PathBuf::from);
    let mut package_specs = Vec::new();
    let mut manifest_paths = Vec::new();
    for p in pkgs {
        if let Some(name) = p
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let spec = match p
                .get("version")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            {
                Some(ver) => format!("{name}@{ver}"),
                None => name.to_string(),
            };
            if !package_specs.iter().any(|s| s == &spec) {
                package_specs.push(spec);
            }
        }
        if let Some(mp) = p
            .get("manifest_path")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let pb = PathBuf::from(mp);
            if !manifest_paths.iter().any(|m| m == &pb) {
                manifest_paths.push(pb);
            }
        }
    }
    manifest_paths.sort();
    Ok(RustWorkspaceMeta {
        target_dir,
        package_specs,
        manifest_paths,
    })
}

fn rust_warmup_fingerprint(cwd: &Path, warmup_args: &[&str], manifest_paths: &[PathBuf]) -> String {
    let mut hasher = Sha256::new();
    for arg in warmup_args {
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    for path in [cwd.join("Cargo.lock"), cwd.join("Cargo.toml")]
        .into_iter()
        .chain(manifest_paths.iter().cloned())
    {
        if let Ok(bytes) = std::fs::read(&path) {
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update(b"\0");
            hasher.update(&bytes);
            hasher.update(b"\0");
        }
    }
    format_hex(&hasher.finalize())
}

fn rust_deps_dir(target_dir: &Path, warmup_args: &[&str]) -> PathBuf {
    let profile = if warmup_args.contains(&"--release") {
        "release"
    } else {
        "debug"
    };
    target_dir.join(profile).join("deps")
}

fn run_checked(cwd: &Path, program: &str, args: &[&str], label: &str) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("starting {label}"))?;
    if !out.status.success() {
        bail!("{label} failed ({}): {}", out.status, stderr_tail(&out.stderr));
    }
    Ok(())
}

/// Warm third-party Cargo dependencies once per lockfile/manifest fingerprint (skipped on subsequent runs via a
/// stamp in `target_dir`), then clean only workspace packages using unambiguous `name@version` specs.
fn clean_rust_workspace_with<F>(
    cwd: &Path,
    meta: &RustWorkspaceMeta,
    warmup_args: &[&str],
    mut run_cargo: F,
) -> Result<()>
where
    F: FnMut(&[&str], &str) -> Result<()>,
{
    let stamp_path = meta.target_dir.join(RUST_WARMUP_STAMP_NAME);
    let deps_dir = rust_deps_dir(&meta.target_dir, warmup_args);
    let pre_fp = rust_warmup_fingerprint(cwd, warmup_args, &meta.manifest_paths);
    let warm = deps_dir.is_dir() && std::fs::read_to_string(&stamp_path).is_ok_and(|s| s.trim() == pre_fp);
    if !warm {
        run_cargo(warmup_args, "rust workspace dep warmup")?;
        if deps_dir.is_dir() {
            let post_fp = rust_warmup_fingerprint(cwd, warmup_args, &meta.manifest_paths);
            drop(std::fs::write(&stamp_path, format!("{post_fp}\n")));
        }
    }
    if meta.package_specs.is_empty() {
        return Ok(());
    }
    let mut args: Vec<&str> = vec!["clean", "--quiet"];
    for spec in &meta.package_specs {
        args.push("-p");
        args.push(spec.as_str());
    }
    run_cargo(&args, "cleaning rust workspace packages")
}

fn clean_rust_workspace(cwd: &Path, warmup_args: &[&str]) -> Result<()> {
    let meta_out = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .context("running `cargo metadata --no-deps`")?;
    if !meta_out.status.success() {
        bail!(
            "`cargo metadata --no-deps` failed ({}): {}",
            meta_out.status,
            String::from_utf8_lossy(&meta_out.stderr).trim()
        );
    }
    let meta = parse_rust_workspace_meta(cwd, &String::from_utf8_lossy(&meta_out.stdout))?;
    clean_rust_workspace_with(cwd, &meta, warmup_args, |args, label| {
        run_checked(cwd, "cargo", args, label)
    })
}

/// Options for [`wall_ms`].
#[derive(Debug, Clone, Default)]
pub struct WallSpec {
    /// Optional untimed shell prep command run via `sh -c` before starting the clock.
    pub prep: Option<String>,
    /// Warm Cargo deps (cached via stamp) and clean only workspace packages before timing.
    pub clean_rust_workspace: bool,
    /// Install JS/TS dependencies with the detected package manager before timing (cached via stamp).
    pub pm_install: bool,
    /// Run `<detected package manager> run <script>` when defined in `package.json` (fails if missing/placeholder).
    pub pm_script: Option<String>,
    /// Command and arguments to time when `pm_script` is unset.
    pub cmd: Vec<String>,
}

/// Derive `cargo` arguments for third-party dependency warmup: `cargo test ...` compiles test targets with `--no-run`
/// (stripping any `-- <test-args>`) so warmup never executes the full test suite before timing.
fn rust_warmup_args<'a>(program: &str, arg_refs: &[&'a str]) -> Vec<&'a str> {
    if program != "cargo" || arg_refs.is_empty() {
        return vec!["check", "--workspace", "--quiet"];
    }
    if arg_refs.first().copied() == Some("test") {
        let mut out: Vec<&'a str> = arg_refs.iter().copied().take_while(|a| *a != "--").collect();
        if !out.contains(&"--no-run") {
            out.push("--no-run");
        }
        return out;
    }
    arg_refs.to_vec()
}

/// Measure the wall-clock duration (in milliseconds) of a build or test command in `cwd`.
pub fn wall_ms(cwd: &Path, spec: &WallSpec) -> Result<f64> {
    let (program, owned_args, detected_pm): (String, Vec<String>, Option<PackageManager>) =
        if let Some(script) = &spec.pm_script {
            let pkg_path = cwd.join("package.json");
            let text = std::fs::read_to_string(&pkg_path).with_context(|| format!("reading {}", pkg_path.display()))?;
            if !package_has_script(&text, script)? {
                bail!("{} has no usable `scripts.{script}` entry", pkg_path.display());
            }
            let pm = detect_package_manager(cwd);
            (pm.program().to_string(), vec!["run".into(), script.clone()], Some(pm))
        } else {
            let (first, rest) = spec
                .cmd
                .split_first()
                .ok_or_else(|| anyhow!("`drover bench wall` needs `-- <cmd> [args...]` or `--pm-script <name>`"))?;
            (first.clone(), rest.to_vec(), None)
        };

    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    if spec.pm_install {
        let pm = detected_pm.unwrap_or_else(|| detect_package_manager(cwd));
        ensure_pm_installed(cwd, pm)?;
    }
    if let Some(prep) = spec.prep.as_deref().filter(|s| !s.trim().is_empty()) {
        run_checked(cwd, "sh", &["-c", prep], &format!("prep `{prep}`"))?;
    }
    if spec.clean_rust_workspace {
        let warmup_args = rust_warmup_args(&program, &arg_refs);
        clean_rust_workspace(cwd, &warmup_args)?;
    }

    let label = format!("`{program} {}`", owned_args.join(" "));
    let start = Instant::now();
    run_checked(cwd, &program, &arg_refs, &label)?;
    Ok(start.elapsed().as_secs_f64() * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("drv-bench-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn status_and_idle_pass_benchmarks_return_positive_finite_numbers() -> Result<()> {
        assert!((mean_ms_per_iter(Duration::from_millis(50), 10) - 5.0).abs() < f64::EPSILON);
        assert!((mean_ms_per_iter(Duration::from_millis(12), 0) - 12.0).abs() < f64::EPSILON);

        let ms = status_ms(2)?;
        assert!(ms.is_finite() && ms > 0.0, "status_ms={ms}");
        run_idle_passes(2)?;
        // On macOS, calling without `inner_exe` refuses instead of falling back to end-of-run `ps` RSS.
        #[cfg(target_os = "macos")]
        assert!(idle_pass_peak_mb(1, None).is_err());
        #[cfg(target_os = "linux")]
        {
            let mib = idle_pass_peak_mb(2, None)?;
            assert!(mib.is_finite() && mib > 0.0, "idle_pass_peak_mb={mib}");
        }
        Ok(())
    }

    #[test]
    fn rss_parsers_read_linux_vmhwm_and_macos_time_l_output() {
        let proc_status = "Name:\tdrover\nVmPeak:\t123456 kB\nVmHWM:\t  18432 kB\n";
        assert_eq!(parse_vm_hwm_kib(proc_status), Some(18_432.0));
        assert_eq!(parse_vm_hwm_kib("Name:\tdrover\n"), None);

        let time_l = "        0.02 real         0.01 user         0.00 sys\n             19922944  maximum resident set size\n                   0  average shared memory size\n";
        assert_eq!(parse_time_l_max_rss_bytes(time_l), Some(19_922_944.0));
        assert_eq!(parse_time_l_max_rss_bytes("no metrics here\n"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_time_l_measures_child_peak_rss() -> Result<()> {
        let mib = measure_child_peak_rss_mib(Path::new("/usr/bin/true"), &[])?;
        assert!(mib.is_finite() && mib > 0.0, "macos time -l peak rss={mib}");
        Ok(())
    }

    #[test]
    fn package_manager_detection_install_args_and_script_check() -> Result<()> {
        let dir = temp_dir("pm")?;
        assert_eq!(detect_package_manager(&dir), PackageManager::Npm);
        assert_eq!(
            pm_install_args(&dir, PackageManager::Npm),
            &["install", "--no-audit", "--no-fund"]
        );
        std::fs::write(dir.join("package-lock.json"), "{}")?;
        assert_eq!(
            pm_install_args(&dir, PackageManager::Npm),
            &["ci", "--no-audit", "--no-fund"]
        );

        std::fs::write(dir.join("bun.lock"), "")?;
        assert_eq!(detect_package_manager(&dir), PackageManager::Bun);
        assert_eq!(
            pm_install_args(&dir, PackageManager::Bun),
            &["install", "--frozen-lockfile"]
        );

        std::fs::write(dir.join("yarn.lock"), "")?;
        assert_eq!(detect_package_manager(&dir), PackageManager::Yarn);
        assert_eq!(
            pm_install_args(&dir, PackageManager::Yarn),
            &["install", "--frozen-lockfile"]
        );
        std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n")?;
        assert_eq!(pm_install_args(&dir, PackageManager::Yarn), &["install", "--immutable"]);

        std::fs::write(dir.join("pnpm-lock.yaml"), "")?;
        assert_eq!(detect_package_manager(&dir), PackageManager::Pnpm);
        assert_eq!(
            pm_install_args(&dir, PackageManager::Pnpm),
            &["install", "--frozen-lockfile"]
        );

        assert!(package_has_script(r#"{"scripts":{"build":"tsc"}}"#, "build")?);
        assert!(!package_has_script(r#"{"scripts":{"build":"  "}}"#, "build")?);
        assert!(!package_has_script(r#"{"scripts":{"build":"tsc"}}"#, "test")?);
        assert!(!package_has_script("{}", "build")?);
        // npm init default placeholder test script is treated as absent.
        assert!(!package_has_script(
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
            "test"
        )?);
        assert!(package_has_script(r#"{"scripts":{"test":"vitest run"}}"#, "test")?);

        // Stamp fingerprint changes when package.json or lockfile changes.
        std::fs::write(dir.join("package.json"), r#"{"name":"a"}"#)?;
        let fp1 = pm_install_fingerprint(&dir, PackageManager::Pnpm);
        std::fs::write(dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
        let fp2 = pm_install_fingerprint(&dir, PackageManager::Pnpm);
        assert_ne!(fp1, fp2);

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn pm_install_stamps_post_install_lockfile_and_supports_yarn_pnp() -> Result<()> {
        // 1. npm with no initial lockfile creates `package-lock.json` during install; the second run must reuse
        //    the post-install stamp instead of running a full `npm ci`.
        let npm_dir = temp_dir("pm-post-stamp")?;
        std::fs::write(npm_dir.join("package.json"), r#"{"name":"demo"}"#)?;
        let ran_first = ensure_pm_installed_with(&npm_dir, PackageManager::Npm, |d, _, _| {
            std::fs::create_dir_all(d.join("node_modules"))?;
            std::fs::write(d.join("package-lock.json"), r#"{"lockfileVersion":3}"#)?;
            Ok(())
        })?;
        assert!(ran_first);
        let ran_second = ensure_pm_installed_with(&npm_dir, PackageManager::Npm, |_, _, _| {
            bail!("expected post-install stamp to skip second npm install")
        })?;
        assert!(!ran_second);
        drop(std::fs::remove_dir_all(&npm_dir));

        // 2. Yarn PnP creates `.pnp.cjs` without `node_modules`; the second run must reuse its temp-dir stamp
        //    without leaving untracked stamp files in the repo working tree.
        let pnp_dir = temp_dir("pm-yarn-pnp")?;
        std::fs::write(pnp_dir.join("package.json"), r#"{"name":"pnp"}"#)?;
        std::fs::write(pnp_dir.join("yarn.lock"), "# yarn lockfile v1\n")?;
        let pnp_first = ensure_pm_installed_with(&pnp_dir, PackageManager::Yarn, |d, _, _| {
            std::fs::write(d.join(".pnp.cjs"), "module.exports = {};\n")?;
            Ok(())
        })?;
        assert!(pnp_first);
        let pnp_second = ensure_pm_installed_with(&pnp_dir, PackageManager::Yarn, |_, _, _| {
            bail!("expected Yarn PnP stamp to skip second yarn install")
        })?;
        assert!(!pnp_second);
        drop(std::fs::remove_file(pm_stamp_path(&pnp_dir)));
        drop(std::fs::remove_dir_all(&pnp_dir));
        Ok(())
    }

    #[test]
    fn rust_warmup_args_uses_no_run_for_cargo_test() {
        assert_eq!(
            rust_warmup_args("cargo", &["check", "--workspace", "--quiet"]),
            vec!["check", "--workspace", "--quiet"]
        );
        assert_eq!(
            rust_warmup_args("cargo", &["test", "--workspace", "--", "--nocapture"]),
            vec!["test", "--workspace", "--no-run"]
        );
        assert_eq!(
            rust_warmup_args("cargo", &["test", "--workspace", "--no-run"]),
            vec!["test", "--workspace", "--no-run"]
        );
        assert_eq!(
            rust_warmup_args("make", &["build"]),
            vec!["check", "--workspace", "--quiet"]
        );
    }

    #[test]
    fn rust_workspace_meta_uses_name_at_version_and_caches_dep_warmup() -> Result<()> {
        let dir = temp_dir("rust-clean")?;
        let target_dir = dir.join("custom-target");
        let manifest_a = dir.join("Cargo.toml");
        std::fs::write(&manifest_a, "[package]\nname = \"a\"\nversion = \"0.1.0\"\n")?;
        std::fs::write(dir.join("Cargo.lock"), "version = 3\n")?;
        let json = serde_json::json!({
            "target_directory": target_dir.to_string_lossy(),
            "packages": [
                { "name": "a", "version": "0.1.0", "manifest_path": manifest_a.to_string_lossy() },
                { "name": "b", "version": "2.3.4" },
                { "name": "a", "version": "0.1.0" },
                { "name": "noversion" }
            ]
        })
        .to_string();
        let meta = parse_rust_workspace_meta(&dir, &json)?;
        assert_eq!(meta.target_dir, target_dir);
        assert_eq!(meta.package_specs, vec!["a@0.1.0", "b@2.3.4", "noversion"]);
        assert!(parse_rust_workspace_meta(&dir, "{}").is_err());

        let warmup = ["check", "--workspace", "--quiet"];
        let record = |dir: &Path| -> Result<Vec<Vec<String>>> {
            let mut calls = Vec::new();
            clean_rust_workspace_with(dir, &meta, &warmup, |args, _| {
                calls.push(args.iter().map(|s| (*s).to_string()).collect());
                if args.first().copied() == Some("check") {
                    std::fs::create_dir_all(target_dir.join("debug/deps"))?;
                }
                Ok(())
            })?;
            Ok(calls)
        };

        // First call warms deps once and cleans workspace packages with `name@version`.
        let first = record(&dir)?;
        assert_eq!(
            first,
            vec![
                vec!["check", "--workspace", "--quiet"],
                vec!["clean", "--quiet", "-p", "a@0.1.0", "-p", "b@2.3.4", "-p", "noversion"],
            ]
        );
        // Second call hits the warmup stamp and skips redundant warmup; Cargo.lock change re-warms.
        let second = record(&dir)?;
        assert_eq!(second.len(), 1, "second run must skip warmup: {second:?}");
        assert_eq!(
            second.first().and_then(|c| c.first()).map(String::as_str),
            Some("clean")
        );
        std::fs::write(dir.join("Cargo.lock"), "version = 4\n")?;
        assert_eq!(record(&dir)?.len(), 2, "lockfile change must re-warm deps");
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn wall_ms_times_commands_runs_prep_rejects_missing_pm_script_and_reuses_pm_stamp() -> Result<()> {
        let dir = temp_dir("wall")?;
        let ms = wall_ms(
            &dir,
            &WallSpec {
                prep: Some("touch prepped.txt".into()),
                cmd: vec!["test".into(), "-f".into(), "prepped.txt".into()],
                ..WallSpec::default()
            },
        )?;
        assert!(ms.is_finite() && ms >= 0.0, "ms={ms}");

        // A failing command fails the measurement instead of returning a bogus time.
        let err = wall_ms(
            &dir,
            &WallSpec {
                cmd: vec!["false".into()],
                ..WallSpec::default()
            },
        );
        assert!(err.is_err());

        // Missing or placeholder script in package.json fails instead of returning 0.0.
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"demo","scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        )?;
        assert!(wall_ms(
            &dir,
            &WallSpec {
                pm_install: true,
                pm_script: Some("build".into()),
                ..WallSpec::default()
            },
        )
        .is_err());
        assert!(wall_ms(
            &dir,
            &WallSpec {
                pm_install: true,
                pm_script: Some("test".into()),
                ..WallSpec::default()
            },
        )
        .is_err());

        // Matching node_modules stamp skips reinstalling on subsequent runs (even without npm invocation).
        std::fs::create_dir_all(dir.join("node_modules"))?;
        let fp = pm_install_fingerprint(&dir, PackageManager::Npm);
        std::fs::write(dir.join(PM_STAMP_REL), format!("{fp}\n"))?;
        let stamped_ms = wall_ms(
            &dir,
            &WallSpec {
                pm_install: true,
                cmd: vec!["true".into()],
                ..WallSpec::default()
            },
        )?;
        assert!(stamped_ms.is_finite() && stamped_ms >= 0.0, "stamped_ms={stamped_ms}");

        // Missing cmd and pm_script is refused.
        assert!(wall_ms(&dir, &WallSpec::default()).is_err());
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }
}
