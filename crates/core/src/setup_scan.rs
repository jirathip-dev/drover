//! Setup gap discovery, `<tool> setup --json` collection, `setup-scanned` events, and `close_gone` reconciliation.
//!
//! Only this module writes `setup-scanned` events. Read paths (`/api/v1/setup`, `drover doctor`) read the
//! latest stored `setup-scanned` event per repo without touching git or spawning subprocesses.
//! Filed setup gap issues go into the forge backlog only and are never auto-queued.

use crate::config::{Config, RepoConfig, ScheduledJobConfig};
use crate::db::Store;
use crate::model::{HostIssue, IssueStage};
use crate::needs::{self, Kind, Need, NeedSpec, When};
use crate::ratchet::recipe::{self, Dir, Resolved};
use crate::service::DroverService;
use crate::setup_runner::{head_sha7, ToolOutput, ToolRunner};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) const JOB_NAME: &str = "setup";
pub(crate) const DEFAULT_INTERVAL_SECS: u64 = 86_400;
pub(crate) const EVENT_SCANNED: &str = "setup-scanned";
pub(crate) const EVENT_GAP_CLOSED: &str = "gap-closed";
const TOOL_TIMEOUT_SECS: u64 = 30;
const GAP_MARKER_PREFIX: &str = "<!-- drover-setup-gap: ";
const SCOPE_MARKER_TOOL: &str = "<!-- drover-setup-scope: tool -->";
const SCOPE_MARKER_REPO: &str = "<!-- drover-setup-scope: repo -->";

/// Whether a gap belongs to the scanned repo or to an external tool CLI's own repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Scope {
    Repo,
    Tool {
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fleet: Option<String>,
    },
}

/// One setup gap found by `setup scan` and stored in a `setup-scanned` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub id: String,
    pub gap: String,
    pub fix: String,
    pub scope: Scope,
    pub required: bool,
    pub feature: String,
}

/// One fileable item emitted by `drover setup scan --items` or a `close_gone` command job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupItem {
    pub item: String,
    pub report: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet: Option<String>,
}

/// Latest stored `setup-scanned` snapshot for one repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSetupSnapshot {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_at: Option<i64>,
    pub gaps: Vec<Gap>,
}

/// Read-only view of setup gaps across one or all repos, built solely from stored events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupSnapshot {
    pub repos: Vec<RepoSetupSnapshot>,
}

/// Output of one live `setup scan` run on a repo checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResult {
    pub repo: String,
    pub gaps: Vec<Gap>,
    pub items: Vec<SetupItem>,
    /// Tools whose `setup --json` exited 0 with valid JSONL in this scan.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub verified_tools: BTreeSet<String>,
    /// Declared tools that could not be cleanly verified (not found, error/timeout, non-zero exit, or bad JSONL).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unverified_tools: BTreeSet<String>,
    /// Subset of `unverified_tools` that were invoked and failed (error/timeout, non-zero exit, or bad JSONL).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub failed_tools: BTreeSet<String>,
    /// True when `.agents/tools.toml` existed in the checkout but failed to parse.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tools_config_invalid: bool,
}

/// Outcome of one daily `setup` job or `close_gone` reconciliation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupJobReport {
    pub filed: Vec<String>,
    pub closed: Vec<String>,
    pub errors: Vec<String>,
    pub gap_count: usize,
    pub required_count: usize,
}

impl SetupJobReport {
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        format!(
            "{} gap(s) ({} required), {} filed, {} closed{}",
            self.gap_count,
            self.required_count,
            self.filed.len(),
            self.closed.len(),
            if self.errors.is_empty() {
                String::new()
            } else {
                format!(", {} error(s): {}", self.errors.len(), self.errors.join("; "))
            }
        )
    }
}

/// Effective config for the built-in daily `setup` job, applying `[repo.<r>.job.setup]` overrides key by key.
#[must_use]
pub(crate) fn job_config(cfg: &RepoConfig) -> ScheduledJobConfig {
    let mut job = cfg.job.get(JOB_NAME).cloned().unwrap_or(ScheduledJobConfig {
        kind: JOB_NAME.into(),
        interval_secs: Some(DEFAULT_INTERVAL_SECS),
        close_gone: Some(true),
        ..ScheduledJobConfig::default()
    });
    job.kind = JOB_NAME.into();
    job.interval_secs = job.interval_secs.or(Some(DEFAULT_INTERVAL_SECS));
    job.close_gone = job.close_gone.or(Some(true));
    job
}

/// One tool CLI declared in `needs/*.toml` or `.agents/tools.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct DeclaredTool {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) bin: Option<String>,
    #[serde(default)]
    pub(crate) repo: Option<String>,
}

impl DeclaredTool {
    pub(crate) fn bin_name(&self) -> &str {
        self.bin
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.name)
    }
}

#[derive(Deserialize)]
struct ToolsTomlFile {
    #[serde(default, alias = "tools")]
    tool: Vec<DeclaredTool>,
}

#[derive(Deserialize)]
struct ToolLine {
    gap: String,
    #[serde(default)]
    what: Option<String>,
    fix: String,
    scope: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    required: Option<bool>,
}

/// Scan `cwd` for declared feature needs, ratchet recipe status, and `<tool> setup --json` gaps.
pub(crate) fn scan_with_runner(cfg: &Config, repo: &str, cwd: &Path, runner: &dyn ToolRunner) -> Result<ScanResult> {
    let rcfg = cfg.repo(repo)?;
    let mut gaps = scan_needs(needs::all(), rcfg, cwd, runner);
    gaps.extend(scan_ratchet_recipes(rcfg, cwd));

    let (tools, tools_err) = collect_tools(rcfg, cwd);
    let tools_config_invalid = tools_err.is_some();
    if let Some(err_gap) = tools_err {
        gaps.push(err_gap);
    }

    let mut verified_tools = BTreeSet::new();
    let mut unverified_tools = BTreeSet::new();
    let mut failed_tools = BTreeSet::new();
    for tool in tools {
        if !runner.has_tool(cwd, tool.bin_name()) {
            unverified_tools.insert(tool.name);
            continue;
        }
        match runner.run_setup_json(cwd, tool.bin_name(), TOOL_TIMEOUT_SECS) {
            Ok(out) => {
                let (tool_gaps, clean) = parse_tool_output_checked(&tool, &out, cfg);
                if clean {
                    verified_tools.insert(tool.name);
                } else {
                    unverified_tools.insert(tool.name.clone());
                    failed_tools.insert(tool.name);
                }
                gaps.extend(tool_gaps);
            }
            Err(err) => {
                unverified_tools.insert(tool.name.clone());
                failed_tools.insert(tool.name.clone());
                gaps.push(tool_error_gap(&tool, cfg, &err.to_string()));
            }
        }
    }

    let gaps = dedupe_gaps(gaps);
    let items = items_from_gaps(&gaps);
    Ok(ScanResult {
        repo: repo.to_string(),
        gaps,
        items,
        verified_tools,
        unverified_tools,
        failed_tools,
        tools_config_invalid,
    })
}

/// Evaluate a slice of [`NeedSpec`] entries against `rcfg` and checkout `cwd`.
pub(crate) fn scan_needs(specs: &[NeedSpec], rcfg: &RepoConfig, cwd: &Path, runner: &dyn ToolRunner) -> Vec<Gap> {
    let mut out = Vec::new();
    for spec in specs {
        if !spec.check || !when_matches(spec.when, rcfg) {
            continue;
        }
        if !need_satisfied(spec.kind, rcfg, cwd, runner) {
            out.push(Gap {
                id: spec.id.to_string(),
                gap: describe_missing_need(spec.kind),
                fix: spec.fix.to_string(),
                scope: Scope::Repo,
                required: spec.required,
                feature: spec.feature.to_string(),
            });
        }
    }
    out
}

fn when_matches(when: When, rcfg: &RepoConfig) -> bool {
    match when {
        When::Always => true,
        When::Role(role) => rcfg.roles.iter().any(|r| r == role),
        When::Job(job) => rcfg.job.get(job).is_some_and(|j| j.enabled),
        When::Key(key) => repo_key_present(rcfg, key),
    }
}

fn need_satisfied(kind: Kind, rcfg: &RepoConfig, cwd: &Path, runner: &dyn ToolRunner) -> bool {
    match kind {
        Kind::File(rel) => cwd.join(rel).exists(),
        Kind::Key(key) => repo_key_present(rcfg, key),
        Kind::Secret(name) => {
            rcfg.env.get(name).is_some_and(|v| !v.trim().is_empty())
                || std::env::var(name).is_ok_and(|v| !v.trim().is_empty())
        }
        Kind::Tool(bin) => runner.has_tool(cwd, bin),
        Kind::Recipe(job) => matches!(recipe::resolve(&Dir(cwd), job), Ok(Resolved::Recipe { .. })),
    }
}

fn describe_missing_need(kind: Kind) -> String {
    match kind {
        Kind::File(rel) => format!("missing `{rel}`"),
        Kind::Key(key) => format!("missing repo config key `{key}`"),
        Kind::Secret(name) => format!("missing secret `{name}`"),
        Kind::Tool(bin) => format!("tool `{bin}` not found"),
        Kind::Recipe(job) => format!("missing ratchet recipe for `{job}`"),
    }
}

fn repo_key_present(rcfg: &RepoConfig, dotted: &str) -> bool {
    let Ok(val) = serde_json::to_value(rcfg) else {
        return false;
    };
    let mut cur = &val;
    for seg in dotted.split('.') {
        let Some(next) = cur.get(seg) else {
            return false;
        };
        cur = next;
    }
    match cur {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Number(_) => true,
    }
}

fn scan_ratchet_recipes(rcfg: &RepoConfig, cwd: &Path) -> Vec<Gap> {
    let mut out = Vec::new();
    for (job_name, jcfg) in crate::ratchet::job::all_ratchet_jobs(rcfg) {
        if !jcfg.enabled {
            continue;
        }
        let job_name = job_name.as_str();
        match recipe::resolve(&Dir(cwd), job_name) {
            Ok(Resolved::Recipe { .. }) => {}
            Ok(Resolved::Skip(why)) => out.push(Gap {
                id: format!("ratchet-recipe-{job_name}"),
                gap: why,
                fix: format!("add {}", recipe::repo_recipe_path(job_name)),
                scope: Scope::Repo,
                required: false,
                feature: "ratchet".into(),
            }),
            Err(err) => out.push(Gap {
                id: format!("ratchet-recipe-{job_name}"),
                gap: format!("invalid ratchet recipe for `{job_name}`: {err}"),
                fix: format!("fix {}", recipe::repo_recipe_path(job_name)),
                scope: Scope::Repo,
                required: true,
                feature: "ratchet".into(),
            }),
        }
    }
    out
}

fn collect_tools(rcfg: &RepoConfig, cwd: &Path) -> (Vec<DeclaredTool>, Option<Gap>) {
    let mut tools = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();

    for spec in needs::all() {
        if !when_matches(spec.when, rcfg) {
            continue;
        }
        if let Kind::Tool(bin) = spec.kind {
            if !seen.contains_key(bin) {
                seen.insert(bin.to_string(), tools.len());
                tools.push(DeclaredTool {
                    name: bin.to_string(),
                    bin: Some(bin.to_string()),
                    repo: None,
                });
            }
        }
    }

    let tools_path = cwd.join(needs::path(Need::ToolsToml));
    let mut err_gap = None;
    if tools_path.is_file() {
        match parse_tools_toml(&tools_path) {
            Ok(extra) => {
                for t in extra {
                    if t.name.trim().is_empty() {
                        continue;
                    }
                    let bin = t.bin_name().to_string();
                    if let Some(&idx) = seen.get(&bin) {
                        if let Some(existing) = tools.get_mut(idx) {
                            if existing.repo.is_none() && t.repo.is_some() {
                                existing.repo = t.repo;
                            }
                        }
                    } else {
                        seen.insert(bin, tools.len());
                        tools.push(t);
                    }
                }
            }
            Err(err) => {
                err_gap = Some(Gap {
                    id: "tools-toml-invalid".into(),
                    gap: format!("invalid {}: {err}", needs::path(Need::ToolsToml)),
                    fix: format!("fix {}", needs::path(Need::ToolsToml)),
                    scope: Scope::Repo,
                    required: true,
                    feature: "conventions".into(),
                });
            }
        }
    }
    (tools, err_gap)
}

fn parse_tools_toml(path: &Path) -> Result<Vec<DeclaredTool>> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let parsed: ToolsTomlFile = toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    Ok(parsed.tool)
}

/// Parse one `<tool> setup --json` invocation into structured [`Gap`] entries and whether every line parsed cleanly.
pub(crate) fn parse_tool_output_checked(tool: &DeclaredTool, out: &ToolOutput, cfg: &Config) -> (Vec<Gap>, bool) {
    if out.exit_code != Some(0) {
        return (vec![parse_tool_failure(tool, out, cfg)], false);
    }
    let mut gaps = Vec::new();
    let mut saw_bad_line = false;
    for raw in out.stdout.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match parse_tool_line(tool, trimmed, cfg) {
            Some(gap) => gaps.push(gap),
            None if !saw_bad_line => {
                saw_bad_line = true;
                gaps.push(Gap {
                    id: format!("{}:bad-json-line", tool.name),
                    gap: format!("{} setup --json printed a bad line", tool.name),
                    fix: format!(
                        "fix `{} setup --json` to emit valid JSONL matching the setup schema",
                        tool.name
                    ),
                    scope: Scope::Tool {
                        tool: tool.name.clone(),
                        fleet: resolve_tool_fleet(cfg, &tool.name, tool.repo.as_deref()),
                    },
                    required: true,
                    feature: tool.name.clone(),
                });
            }
            None => {}
        }
    }
    (gaps, !saw_bad_line)
}

fn parse_tool_line(tool: &DeclaredTool, trimmed: &str, cfg: &Config) -> Option<Gap> {
    let line: ToolLine = serde_json::from_str(trimmed).ok()?;
    let gap_text = line.gap.trim();
    let fix_text = line.fix.trim();
    if gap_text.is_empty() || fix_text.is_empty() {
        return None;
    }
    let scope = match line.scope.trim() {
        "repo" => Scope::Repo,
        "tool" => Scope::Tool {
            tool: tool.name.clone(),
            fleet: resolve_tool_fleet(cfg, &tool.name, line.repo.as_deref().or(tool.repo.as_deref())),
        },
        _ => return None,
    };
    let key_part = line
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(gap_text);
    let display_gap = match line.what.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(what) if what != gap_text => format!("{gap_text}: {what}"),
        _ => gap_text.to_string(),
    };
    Some(Gap {
        id: format!("{}:{key_part}", tool.name),
        gap: display_gap,
        fix: fix_text.to_string(),
        scope,
        required: line.required.unwrap_or(true),
        feature: tool.name.clone(),
    })
}

fn parse_tool_failure(tool: &DeclaredTool, out: &ToolOutput, cfg: &Config) -> Gap {
    let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
    let unknown_subcmd = [
        "unrecognized subcommand",
        "unknown command",
        "unknown subcommand",
        "no such subcommand",
        "unexpected argument",
        "unknown flag",
        "invalid option",
    ]
    .iter()
    .any(|needle| combined.contains(needle));

    let fleet = resolve_tool_fleet(cfg, &tool.name, tool.repo.as_deref());
    if unknown_subcmd {
        Gap {
            id: format!("{}:no-setup-json", tool.name),
            gap: format!("{} does not support `setup --json`", tool.name),
            fix: format!("add `setup --json` subcommand to {}", tool.name),
            scope: Scope::Tool {
                tool: tool.name.clone(),
                fleet,
            },
            required: true,
            feature: tool.name.clone(),
        }
    } else {
        let code = out.exit_code.map_or_else(|| "signal".into(), |c| format!("exit {c}"));
        let detail = out.stderr.trim();
        let why = if detail.is_empty() {
            code
        } else {
            format!("{code}: {}", detail.lines().next().unwrap_or(detail))
        };
        tool_error_gap(tool, cfg, &why)
    }
}

fn tool_error_gap(tool: &DeclaredTool, cfg: &Config, why: &str) -> Gap {
    Gap {
        id: format!("{}:setup-failed", tool.name),
        gap: format!("{} setup --json failed ({why})", tool.name),
        fix: format!("run `{} setup --json` and fix the failure", tool.bin_name()),
        scope: Scope::Tool {
            tool: tool.name.clone(),
            fleet: resolve_tool_fleet(cfg, &tool.name, tool.repo.as_deref()),
        },
        required: true,
        feature: tool.name.clone(),
    }
}

/// Match a tool's `repo` (`owner/repo` or fleet name) or tool name against attached repos in `cfg`.
pub(crate) fn resolve_tool_fleet(cfg: &Config, tool_name: &str, declared_repo: Option<&str>) -> Option<String> {
    if let Some(target) = declared_repo.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = find_fleet(cfg, target) {
            return Some(found);
        }
        if let Some(tail) = target.rsplit('/').next().filter(|s| *s != target) {
            if let Some(found) = find_fleet(cfg, tail) {
                return Some(found);
            }
        }
    }
    find_fleet(cfg, tool_name)
}

fn find_fleet(cfg: &Config, candidate: &str) -> Option<String> {
    if cfg.repo.contains_key(candidate) {
        return Some(candidate.to_string());
    }
    for (name, rcfg) in &cfg.repo {
        if name.eq_ignore_ascii_case(candidate) || rcfg.slug.eq_ignore_ascii_case(candidate) {
            return Some(name.clone());
        }
        if let Some(tail) = rcfg.slug.rsplit('/').next() {
            if tail.eq_ignore_ascii_case(candidate) {
                return Some(name.clone());
            }
        }
    }
    None
}

fn dedupe_gaps(gaps: Vec<Gap>) -> Vec<Gap> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for gap in gaps {
        if seen.insert(gap.id.clone()) {
            out.push(gap);
        }
    }
    out
}

/// Convert actionable (`required = true`) gaps into [`SetupItem`] entries for filing and `close_gone`.
pub(crate) fn items_from_gaps(gaps: &[Gap]) -> Vec<SetupItem> {
    let mut out = Vec::new();
    for g in gaps {
        if !g.required {
            continue;
        }
        let (fleet, scope_marker) = match &g.scope {
            Scope::Repo => (None, SCOPE_MARKER_REPO),
            Scope::Tool { fleet: Some(f), .. } => (Some(f.clone()), SCOPE_MARKER_TOOL),
            Scope::Tool { fleet: None, .. } => continue,
        };
        let report = format!(
            "**Gap:** {}\n**Fix:** {}\n**Feature:** `{}`\n\n{GAP_MARKER_PREFIX}{} -->\n{scope_marker}",
            g.gap, g.fix, g.feature, g.id
        );
        out.push(SetupItem {
            item: g.id.clone(),
            report,
            fleet,
        });
    }
    out
}

/// Parse `{item, report, fleet?}` JSONL stdout from a generic `close_gone` command job.
///
/// Rejects malformed non-empty lines or empty `item` keys so a broken command never triggers false `close_gone` closures.
pub(crate) fn parse_items_jsonl_checked(raw: &str) -> Result<Vec<SetupItem>> {
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: SetupItem = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSONL item on line {}", idx.saturating_add(1)))?;
        if item.item.trim().is_empty() {
            anyhow::bail!("empty `item` key on line {}", idx.saturating_add(1));
        }
        out.push(item);
    }
    Ok(out)
}

/// Append one `setup-scanned` event holding the full gap list and tool-probe status for `scan.repo`.
pub(crate) fn record_scan_result(store: &Store, scan: &ScanResult, actor: &str) -> Result<()> {
    let _ = store.append_event(
        &scan.repo,
        None,
        EVENT_SCANNED,
        actor,
        &json!({
            "gaps": scan.gaps,
            "verified_tools": scan.verified_tools,
            "unverified_tools": scan.unverified_tools,
            "failed_tools": scan.failed_tools,
            "tools_config_invalid": scan.tools_config_invalid,
        }),
    )?;
    Ok(())
}

/// Build the read-only setup snapshot purely from the latest stored `setup-scanned` event per repo.
pub(crate) fn snapshot_from_store(store: &Store, cfg: &Config, repo: Option<&str>) -> Result<SetupSnapshot> {
    let targets = cfg.target_repos(repo)?;
    let events = store.latest_events_of_kind_per_repo(EVENT_SCANNED)?;
    let mut latest: BTreeMap<String, (i64, Vec<Gap>)> = BTreeMap::new();
    for ev in events {
        if let Some(gaps) = ev
            .data
            .get("gaps")
            .and_then(|v| serde_json::from_value::<Vec<Gap>>(v.clone()).ok())
        {
            latest.insert(ev.repo, (ev.ts, gaps));
        }
    }
    let repos = targets
        .into_iter()
        .map(|name| {
            let (scanned_at, gaps) = latest.remove(&name).map_or((None, Vec::new()), |(ts, g)| (Some(ts), g));
            RepoSetupSnapshot {
                repo: name,
                scanned_at,
                gaps,
            }
        })
        .collect();
    Ok(SetupSnapshot { repos })
}

/// Run the daily built-in `setup` job on `repo`: scan checkout, record `setup-scanned`, file/dedupe in the backlog
/// (never auto-queued), and auto-close resolved gaps.
pub(crate) fn run_setup_job(
    svc: &DroverService,
    repo: &str,
    cwd: &Path,
    close_gone: bool,
    runner: &dyn ToolRunner,
    actor: &str,
) -> Result<SetupJobReport> {
    if !cwd.is_dir() {
        return Ok(SetupJobReport::default());
    }
    let cfg_all = svc.config_snapshot()?;
    let scan = scan_with_runner(&cfg_all, repo, cwd, runner)?;
    svc.with_store(|s| record_scan_result(s, &scan, actor))?;
    let sha7 = head_sha7(cwd);
    let guard = ToolClosureGuard::from_scan(&scan);
    let mut report = reconcile_items_with_guard(svc, repo, JOB_NAME, &scan.items, close_gone, &sha7, &guard, actor)?;
    report.gap_count = scan.gaps.len();
    report.required_count = scan.gaps.iter().filter(|g| g.required).count();
    if close_gone {
        reconcile_tool_closures(svc, &cfg_all, repo, &scan.items, &sha7, actor, &mut report)?;
    }
    Ok(report)
}

/// Reconcile a set of `{item, report, fleet?}` items against open issues on each target fleet.
pub(crate) fn reconcile_items(
    svc: &DroverService,
    repo: &str,
    job_name: &str,
    items: &[SetupItem],
    close_gone: bool,
    sha7: &str,
    actor: &str,
) -> Result<SetupJobReport> {
    reconcile_items_with_guard(
        svc,
        repo,
        job_name,
        items,
        close_gone,
        sha7,
        &ToolClosureGuard::none(),
        actor,
    )
}

#[allow(clippy::too_many_arguments, reason = "internal reconciliation entry point")]
fn reconcile_items_with_guard(
    svc: &DroverService,
    repo: &str,
    job_name: &str,
    items: &[SetupItem],
    close_gone: bool,
    sha7: &str,
    guard: &ToolClosureGuard<'_>,
    actor: &str,
) -> Result<SetupJobReport> {
    let cfg_all = svc.config_snapshot()?;
    let mut report = SetupJobReport::default();
    let mut by_fleet: BTreeMap<String, Vec<&SetupItem>> = BTreeMap::new();
    for it in items {
        let target = it.fleet.as_deref().unwrap_or(repo).to_string();
        by_fleet.entry(target).or_default().push(it);
    }

    for (fleet, fleet_items) in &by_fleet {
        if !cfg_all.repo.contains_key(fleet) {
            continue;
        }
        file_missing_items(svc, fleet, job_name, fleet_items, actor, &mut report);
    }

    if close_gone {
        let active_repo_keys: BTreeSet<String> = items
            .iter()
            .filter(|it| it.fleet.is_none() || it.fleet.as_deref() == Some(repo))
            .map(|it| it.item.clone())
            .collect();
        close_gone_repo_items(svc, repo, job_name, &active_repo_keys, guard, sha7, actor, &mut report);
    }

    Ok(report)
}

struct ToolClosureGuard<'a> {
    verified_tools: Option<&'a BTreeSet<String>>,
    unverified_tools: Option<&'a BTreeSet<String>>,
    tools_config_invalid: bool,
}

impl<'a> ToolClosureGuard<'a> {
    fn none() -> Self {
        Self {
            verified_tools: None,
            unverified_tools: None,
            tools_config_invalid: false,
        }
    }

    fn from_scan(scan: &'a ScanResult) -> Self {
        Self {
            verified_tools: Some(&scan.verified_tools),
            unverified_tools: Some(&scan.unverified_tools),
            tools_config_invalid: scan.tools_config_invalid,
        }
    }

    fn blocks_repo_key(&self, key: &str) -> bool {
        let Some((tool, _)) = key.split_once(':') else {
            return false;
        };
        if self.unverified_tools.is_some_and(|set| set.contains(tool)) {
            return true;
        }
        self.tools_config_invalid && !self.verified_tools.is_some_and(|set| set.contains(tool))
    }
}

fn file_missing_items(
    svc: &DroverService,
    fleet: &str,
    job_name: &str,
    items: &[&SetupItem],
    actor: &str,
    report: &mut SetupJobReport,
) {
    let open = match svc.host(fleet).and_then(|h| h.list_issues(true)) {
        Ok(list) => list,
        Err(e) => {
            report.errors.push(format!("{fleet}: list open issues failed: {e}"));
            return;
        }
    };
    let label = vec![job_name.to_string()];
    let mut seen_items: BTreeSet<&str> = BTreeSet::new();
    for it in items {
        if !seen_items.insert(it.item.as_str()) {
            continue;
        }
        let title = item_title(job_name, fleet, &it.item);
        let exists = open.iter().any(|iss| {
            iss.title == title || match_job_issue_key(iss, job_name, fleet).as_deref() == Some(it.item.as_str())
        });
        if exists {
            continue;
        }
        let body = if it.report.contains(GAP_MARKER_PREFIX) {
            it.report.clone()
        } else {
            format!(
                "{}\n\n{GAP_MARKER_PREFIX}{} -->\n{SCOPE_MARKER_REPO}",
                it.report, it.item
            )
        };
        // Advisory setup/discovery gaps are filed into the forge backlog only — never auto-queued.
        match svc.create_issue(fleet, &title, &body, &label, false, actor) {
            Ok(iss) => report.filed.push(format!("{fleet}#{} {title}", iss.number)),
            Err(e) => report.errors.push(format!("{fleet}: filing `{title}` failed: {e}")),
        }
    }
}

#[allow(clippy::too_many_arguments, reason = "repo close_gone pass needs guard and sha")]
fn close_gone_repo_items(
    svc: &DroverService,
    repo: &str,
    job_name: &str,
    active_keys: &BTreeSet<String>,
    guard: &ToolClosureGuard<'_>,
    sha7: &str,
    actor: &str,
    report: &mut SetupJobReport,
) {
    let open = match svc.host(repo).and_then(|h| h.list_issues(true)) {
        Ok(list) => list,
        Err(e) => {
            report
                .errors
                .push(format!("{repo}: list open issues for close_gone failed: {e}"));
            return;
        }
    };
    for iss in open {
        if is_tool_scoped_issue(&iss.body) {
            continue;
        }
        let Some(key) = match_job_issue_key(&iss, job_name, repo) else {
            continue;
        };
        if active_keys.contains(&key) || guard.blocks_repo_key(&key) {
            continue;
        }
        let close_ref = CloseRef::RepoSha(sha7);
        match close_resolved_issue(svc, repo, job_name, iss.number, &key, close_ref, actor) {
            Ok(true) => report.closed.push(format!("{repo}#{} {key}", iss.number)),
            Ok(false) => {}
            Err(e) => report.errors.push(format!("{repo}#{}: close failed: {e}", iss.number)),
        }
    }
}

fn reconcile_tool_closures(
    svc: &DroverService,
    cfg: &Config,
    scanned_repo: &str,
    current_items: &[SetupItem],
    sha7: &str,
    actor: &str,
    report: &mut SetupJobReport,
) -> Result<()> {
    let mut state = svc.with_store_ro(|store| collect_tool_fleet_state(store, cfg))??;
    for it in current_items {
        if let Some(fleet) = &it.fleet {
            state.known_fleets.insert(fleet.clone());
        }
    }
    for tool in &state.verified_tools {
        if let Some(fleet) = resolve_tool_fleet(cfg, tool, None) {
            state.known_fleets.insert(fleet);
        }
    }
    for fleet in &state.known_fleets {
        if !cfg.repo.contains_key(fleet) {
            continue;
        }
        let Ok(open) = svc.host(fleet).and_then(|h| h.list_issues(true)) else {
            continue;
        };
        let active = state.active_by_fleet.get(fleet);
        let close_ref = if fleet == scanned_repo {
            CloseRef::RepoSha(sha7)
        } else {
            CloseRef::CallerScan {
                repo: scanned_repo,
                sha7,
            }
        };
        for iss in open {
            if !is_tool_scoped_issue(&iss.body) {
                continue;
            }
            let Some(key) = match_job_issue_key(&iss, JOB_NAME, fleet) else {
                continue;
            };
            if active.is_some_and(|keys| keys.contains(&key)) || tool_closure_blocked(&key, &state) {
                continue;
            }
            match close_resolved_issue(svc, fleet, JOB_NAME, iss.number, &key, close_ref, actor) {
                Ok(true) => report.closed.push(format!("{fleet}#{} {key}", iss.number)),
                Ok(false) => {}
                Err(e) => report.errors.push(format!("{fleet}#{}: close failed: {e}", iss.number)),
            }
        }
    }
    Ok(())
}

fn tool_closure_blocked(key: &str, state: &ToolFleetState) -> bool {
    let Some((tool, _)) = key.split_once(':') else {
        return false;
    };
    state.failed_tools.contains(tool) || !state.verified_tools.contains(tool)
}

struct ToolFleetState {
    known_fleets: BTreeSet<String>,
    active_by_fleet: BTreeMap<String, BTreeSet<String>>,
    verified_tools: BTreeSet<String>,
    failed_tools: BTreeSet<String>,
}

#[derive(Default)]
struct RepoToolHistory {
    active_by_tool: BTreeMap<String, Vec<Gap>>,
    verified_tools: BTreeSet<String>,
    failed_tools: BTreeSet<String>,
}

fn collect_tool_fleet_state(store: &Store, cfg: &Config) -> Result<ToolFleetState> {
    let events = store.events_of_kind_all_repos(EVENT_SCANNED)?;
    let mut known_fleets = BTreeSet::new();
    let mut history_by_repo: BTreeMap<String, RepoToolHistory> = BTreeMap::new();

    for ev in events {
        let Some(gaps) = ev
            .data
            .get("gaps")
            .and_then(|v| serde_json::from_value::<Vec<Gap>>(v.clone()).ok())
        else {
            continue;
        };
        for g in &gaps {
            if let Scope::Tool { fleet: Some(f), .. } = &g.scope {
                known_fleets.insert(f.clone());
            }
        }
        // Only configured repos contribute active gaps or tool verification state.
        if !cfg.repo.contains_key(&ev.repo) {
            continue;
        }
        let hist = history_by_repo.entry(ev.repo).or_default();
        apply_scan_event_to_history(hist, &ev.data, gaps);
    }

    let mut active_by_fleet: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut verified_tools = BTreeSet::new();
    let mut failed_tools = BTreeSet::new();
    for hist in history_by_repo.into_values() {
        verified_tools.extend(hist.verified_tools);
        failed_tools.extend(hist.failed_tools);
        for gaps in hist.active_by_tool.into_values() {
            for g in gaps {
                if let Scope::Tool { fleet: Some(f), .. } = g.scope {
                    active_by_fleet.entry(f).or_default().insert(g.id);
                }
            }
        }
    }
    Ok(ToolFleetState {
        known_fleets,
        active_by_fleet,
        verified_tools,
        failed_tools,
    })
}

fn apply_scan_event_to_history(hist: &mut RepoToolHistory, data: &Value, gaps: Vec<Gap>) {
    let mut ev_by_tool: BTreeMap<String, Vec<Gap>> = BTreeMap::new();
    for g in gaps {
        if !g.required {
            continue;
        }
        if let Scope::Tool { ref tool, .. } = g.scope {
            ev_by_tool.entry(tool.clone()).or_default().push(g);
        }
    }

    let has_meta = data.get("verified_tools").is_some() || data.get("unverified_tools").is_some();
    if !has_meta {
        hist.active_by_tool = ev_by_tool;
        hist.verified_tools.clear();
        hist.failed_tools.clear();
        return;
    }

    let verified = parse_string_set(data, "verified_tools");
    let unverified = parse_string_set(data, "unverified_tools");
    let failed = parse_string_set(data, "failed_tools");
    let tools_invalid = data
        .get("tools_config_invalid")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    for tool in &verified {
        match ev_by_tool.remove(tool) {
            Some(list) if !list.is_empty() => {
                hist.active_by_tool.insert(tool.clone(), list);
            }
            _ => {
                hist.active_by_tool.remove(tool);
            }
        }
    }
    for tool in &unverified {
        if let Some(extra) = ev_by_tool.remove(tool) {
            let entry = hist.active_by_tool.entry(tool.clone()).or_default();
            merge_gaps_by_id(entry, extra);
        }
    }
    if !tools_invalid {
        hist.active_by_tool
            .retain(|tool, _| verified.contains(tool) || unverified.contains(tool) || ev_by_tool.contains_key(tool));
    }
    for (tool, list) in ev_by_tool {
        hist.active_by_tool.insert(tool, list);
    }
    hist.verified_tools = verified;
    hist.failed_tools = failed;
}

fn parse_string_set(data: &Value, key: &str) -> BTreeSet<String> {
    data.get(key)
        .and_then(|v| serde_json::from_value::<BTreeSet<String>>(v.clone()).ok())
        .unwrap_or_default()
}

fn merge_gaps_by_id(existing: &mut Vec<Gap>, extra: Vec<Gap>) {
    let mut ids: BTreeSet<String> = existing.iter().map(|g| g.id.clone()).collect();
    for g in extra {
        if ids.insert(g.id.clone()) {
            existing.push(g);
        }
    }
}

#[derive(Clone, Copy)]
enum CloseRef<'a> {
    RepoSha(&'a str),
    CallerScan { repo: &'a str, sha7: &'a str },
}

fn is_issue_busy(svc: &DroverService, fleet: &str, issue_number: u64) -> Result<bool> {
    svc.with_store_ro(|store| {
        Ok(store.queue_get(fleet, issue_number)?.is_some_and(|e| {
            e.stage.is_in_flight() || e.stage == IssueStage::WaitingAsk || (!e.stage.is_terminal() && e.lane.is_some())
        }))
    })?
}

fn close_resolved_issue(
    svc: &DroverService,
    fleet: &str,
    job_name: &str,
    issue_number: u64,
    item_key: &str,
    close_ref: CloseRef<'_>,
    actor: &str,
) -> Result<bool> {
    if is_issue_busy(svc, fleet, issue_number)? {
        return Ok(false);
    }
    let (comment, event_data) = match close_ref {
        CloseRef::RepoSha(sha7) => (
            format!("gap fixed at {sha7}"),
            json!({
                "job": job_name,
                "item": item_key,
                "issue": issue_number,
                "sha": sha7,
            }),
        ),
        CloseRef::CallerScan { repo, sha7 } => (
            format!("gap fixed (no longer reported by any caller; verified on {repo} at {sha7})"),
            json!({
                "job": job_name,
                "item": item_key,
                "issue": issue_number,
                "sha": Value::Null,
                "scanned_repo": repo,
                "scanned_sha": sha7,
            }),
        ),
    };
    let host = svc.host(fleet)?;
    host.comment_issue(issue_number, &comment)?;
    host.close_issue(issue_number)?;
    svc.with_store(|store| {
        if let Some(mut entry) = store.queue_get(fleet, issue_number)? {
            if matches!(entry.stage, IssueStage::Queued | IssueStage::Parked) {
                entry.stage = IssueStage::Closed;
                entry.updated_at = Store::now_ts();
                store.queue_upsert(&entry)?;
            }
        }
        let _ = store.append_event(fleet, Some(issue_number), EVENT_GAP_CLOSED, actor, &event_data)?;
        Ok(())
    })?;
    Ok(true)
}

pub(crate) fn item_title(job_name: &str, fleet: &str, item: &str) -> String {
    format!("{job_name}: {fleet} {item}")
}

fn match_job_issue_key(issue: &HostIssue, job_name: &str, fleet: &str) -> Option<String> {
    let prefix = format!("{job_name}: {fleet} ");
    let title_key = issue.title.strip_prefix(&prefix)?;
    let has_label = issue.labels.iter().any(|l| l == job_name);
    let body_key = extract_gap_id(&issue.body);
    if !has_label && body_key.is_none() {
        return None;
    }
    Some(body_key.unwrap_or_else(|| title_key.trim().to_string()))
}

fn extract_gap_id(body: &str) -> Option<String> {
    let rest = body.split_once(GAP_MARKER_PREFIX)?.1;
    let id = rest.split_once(" -->")?.0.trim();
    (!id.is_empty()).then(|| id.to_string())
}

fn is_tool_scoped_issue(body: &str) -> bool {
    body.contains(SCOPE_MARKER_TOOL)
}
