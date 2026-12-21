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
const GAP_MARKER_ENCODED_PREFIX: &str = "<!-- drover-setup-gap-enc: ";
const MARKER_SUFFIX: &str = " -->";
const SCOPE_MARKER_TOOL: &str = "<!-- drover-setup-scope: tool -->";
const SCOPE_MARKER_REPO: &str = "<!-- drover-setup-scope: repo -->";
const MIN_GATEKEEPER_SETUP_VERSION: Semver = Semver {
    major: 1,
    minor: 14,
    patch: 0,
    prerelease: false,
};
const MIN_GATEKEEPER_SETUP_VERSION_STR: &str = "1.14.0";
pub(crate) const MAX_CHECKOUT_CONFIG_BYTES: usize = 256 * 1024;
pub(crate) const GATEKEEPER_OLD_PIN_GAP_ID: &str = "gatekeeper-pin-version";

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
    /// Tool-scoped gap IDs explicitly superseded by this scan (e.g. `gatekeeper:no-setup-json` on an old pin).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retired_tool_gaps: BTreeSet<String>,
    /// True when `.agents/tools.toml` existed in the checkout but failed to parse.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tools_config_invalid: bool,
    /// True when `.gatekeeper/config.toml` existed in the checkout but its pin could not be verified.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gatekeeper_pin_unverified: bool,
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

#[derive(Default)]
struct ToolScanAcc {
    gaps: Vec<Gap>,
    verified_tools: BTreeSet<String>,
    unverified_tools: BTreeSet<String>,
    failed_tools: BTreeSet<String>,
    retired_tool_gaps: BTreeSet<String>,
    gatekeeper_pin_unverified: bool,
}

/// Scan `cwd` for declared feature needs, ratchet recipe status, and `<tool> setup --json` gaps.
pub(crate) fn scan_with_runner(cfg: &Config, repo: &str, cwd: &Path, runner: &dyn ToolRunner) -> Result<ScanResult> {
    let rcfg = cfg.repo(repo)?;
    let mut acc = ToolScanAcc {
        gaps: scan_needs(needs::all(), rcfg, cwd, runner),
        ..ToolScanAcc::default()
    };
    acc.gaps.extend(scan_ratchet_recipes(rcfg, cwd));

    let (tools, tools_err) = collect_tools(rcfg, cwd);
    let tools_config_invalid = tools_err.is_some();
    if let Some(err_gap) = tools_err {
        acc.gaps.push(err_gap);
    }

    for tool in tools {
        scan_tool(tool, cfg, cwd, runner, &mut acc);
    }

    let gaps = dedupe_gaps(acc.gaps);
    let items = items_from_gaps(&gaps);
    Ok(ScanResult {
        repo: repo.to_string(),
        gaps,
        items,
        verified_tools: acc.verified_tools,
        unverified_tools: acc.unverified_tools,
        failed_tools: acc.failed_tools,
        retired_tool_gaps: acc.retired_tool_gaps,
        tools_config_invalid,
        gatekeeper_pin_unverified: acc.gatekeeper_pin_unverified,
    })
}

fn scan_tool(tool: DeclaredTool, cfg: &Config, cwd: &Path, runner: &dyn ToolRunner, acc: &mut ToolScanAcc) {
    let gk_pin = is_gatekeeper_tool(&tool).then(|| {
        let pin = read_gatekeeper_pin(cwd);
        if matches!(pin, GatekeeperPin::Invalid) {
            acc.gatekeeper_pin_unverified = true;
        }
        pin
    });
    if let Some(GatekeeperPin::Version { ref display, semver }) = gk_pin {
        if semver.is_older_than(MIN_GATEKEEPER_SETUP_VERSION) {
            acc.retired_tool_gaps.insert(no_setup_json_gap_id(&tool.name));
            acc.unverified_tools.insert(tool.name);
            acc.gaps.push(old_gatekeeper_pin_gap(Some(display)));
            return;
        }
    }
    if !runner.has_tool(cwd, tool.bin_name()) {
        acc.unverified_tools.insert(tool.name);
        return;
    }
    match runner.run_setup_json(cwd, tool.bin_name(), TOOL_TIMEOUT_SECS) {
        Ok(out) => {
            if is_old_pinned_gatekeeper_unknown_subcommand(&tool, cwd, &out, gk_pin.as_ref()) {
                acc.retired_tool_gaps.insert(no_setup_json_gap_id(&tool.name));
                acc.unverified_tools.insert(tool.name);
                acc.gaps.push(old_gatekeeper_pin_gap(None));
                return;
            }
            let (tool_gaps, clean) = parse_tool_output_checked(&tool, &out, cfg);
            if clean {
                acc.verified_tools.insert(tool.name);
            } else {
                acc.unverified_tools.insert(tool.name.clone());
                acc.failed_tools.insert(tool.name);
            }
            acc.gaps.extend(tool_gaps);
        }
        Err(err) => {
            acc.unverified_tools.insert(tool.name.clone());
            acc.failed_tools.insert(tool.name.clone());
            acc.gaps.push(tool_error_gap(&tool, cfg, &err.to_string()));
        }
    }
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

    let mut err_gap = None;
    match parse_tools_toml(cwd) {
        Ok(Some(extra)) => {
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
        Ok(None) => {}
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
    (tools, err_gap)
}

fn check_no_symlink_parents(cwd: &Path, parents: &[std::path::Component<'_>]) -> Result<Option<std::path::PathBuf>> {
    let mut cur = cwd.to_path_buf();
    for comp in parents {
        let std::path::Component::Normal(seg) = comp else {
            anyhow::bail!("invalid relative config path component");
        };
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                anyhow::bail!("refusing to follow symlink at {}", cur.display());
            }
            Ok(meta) if !meta.file_type().is_dir() => {
                anyhow::bail!("expected directory at {}", cur.display());
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("stat {}", cur.display())),
        }
    }
    Ok(Some(cur))
}

fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0100); // O_NOFOLLOW
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x20000); // O_NOFOLLOW
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x10000); // O_NOFOLLOW
    }
    opts.open(path)
}

pub(crate) fn read_checkout_config(cwd: &Path, rel: &str) -> Result<Option<String>> {
    use std::io::Read;

    let components: Vec<std::path::Component<'_>> = Path::new(rel).components().collect();
    let Some((std::path::Component::Normal(file_name), parents)) = components.split_last() else {
        anyhow::bail!("invalid relative config path `{rel}`");
    };
    let Some(mut path) = check_no_symlink_parents(cwd, parents)? else {
        return Ok(None);
    };
    path.push(file_name);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    let max_u64 = u64::try_from(MAX_CHECKOUT_CONFIG_BYTES).unwrap_or(u64::MAX);
    if !meta.file_type().is_file() {
        anyhow::bail!("refusing to read non-regular file {}", path.display());
    }
    if meta.len() > max_u64 {
        anyhow::bail!(
            "{} exceeds max size ({MAX_CHECKOUT_CONFIG_BYTES} bytes)",
            path.display()
        );
    }
    let file = open_regular_nofollow(&path).with_context(|| format!("opening {}", path.display()))?;
    let fd_meta = file.metadata().with_context(|| format!("fstat {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fd_meta.dev() != meta.dev() || fd_meta.ino() != meta.ino() {
            anyhow::bail!("file changed while opening {}", path.display());
        }
    }
    if !fd_meta.file_type().is_file() || fd_meta.len() > max_u64 {
        anyhow::bail!("refusing to read non-regular or oversized file {}", path.display());
    }
    let mut buf = Vec::new();
    file.take(max_u64.saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    if buf.len() > MAX_CHECKOUT_CONFIG_BYTES {
        anyhow::bail!(
            "{} exceeds max size ({MAX_CHECKOUT_CONFIG_BYTES} bytes)",
            path.display()
        );
    }
    String::from_utf8(buf)
        .map(Some)
        .with_context(|| format!("invalid UTF-8 in {}", path.display()))
}

fn parse_tools_toml(cwd: &Path) -> Result<Option<Vec<DeclaredTool>>> {
    let rel = needs::path(Need::ToolsToml);
    let Some(raw) = read_checkout_config(cwd, rel)? else {
        return Ok(None);
    };
    let parsed: ToolsTomlFile = toml::from_str(&raw).with_context(|| format!("parsing {rel}"))?;
    Ok(Some(parsed.tool))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: bool,
}

fn parse_semver_component(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

fn is_valid_semver_build(s: &str) -> bool {
    !s.is_empty()
        && s.split('.')
            .all(|ident| !ident.is_empty() && ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn is_valid_semver_prerelease(s: &str) -> bool {
    is_valid_semver_build(s)
        && s.split('.')
            .all(|ident| !(ident.len() > 1 && ident.starts_with('0') && ident.bytes().all(|b| b.is_ascii_digit())))
}

impl Semver {
    fn parse(raw: &str) -> Option<(Self, String)> {
        let trimmed = raw.trim();
        let stripped = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let (without_build, build) = match stripped.split_once('+') {
            Some((v, b)) if is_valid_semver_build(b) => (v, Some(b)),
            Some(_) => return None,
            None => (stripped, None),
        };
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) if is_valid_semver_prerelease(p) => (c, Some(p)),
            Some(_) => return None,
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parse_semver_component(parts.next()?)?;
        let minor = parse_semver_component(parts.next()?)?;
        let patch = parse_semver_component(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        let mut normalized = format!("{major}.{minor}.{patch}");
        if let Some(p) = pre {
            normalized.push('-');
            normalized.push_str(p);
        }
        if let Some(b) = build {
            normalized.push('+');
            normalized.push_str(b);
        }
        Some((
            Self {
                major,
                minor,
                patch,
                prerelease: pre.is_some(),
            },
            normalized,
        ))
    }

    fn is_older_than(self, min: Self) -> bool {
        match (self.major, self.minor, self.patch).cmp(&(min.major, min.minor, min.patch)) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => self.prerelease && !min.prerelease,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GatekeeperPin {
    Absent,
    Checkout,
    Version { display: String, semver: Semver },
    Invalid,
}

fn read_gatekeeper_pin(cwd: &Path) -> GatekeeperPin {
    let raw = match read_checkout_config(cwd, needs::path(Need::GatekeeperConfig)) {
        Ok(Some(raw)) => raw,
        Ok(None) => return GatekeeperPin::Absent,
        Err(_) => return GatekeeperPin::Invalid,
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&raw) else {
        return GatekeeperPin::Invalid;
    };
    let Some(pin) = doc.get("pin") else {
        return GatekeeperPin::Absent;
    };
    parse_gatekeeper_pin_value(pin)
}

fn parse_gatekeeper_pin_value(pin: &toml::Value) -> GatekeeperPin {
    let raw = match pin {
        toml::Value::String(s) => s.trim(),
        toml::Value::Table(tbl) => match tbl.get("version").and_then(toml::Value::as_str) {
            Some(ver) => ver.trim(),
            None => return GatekeeperPin::Invalid,
        },
        _ => return GatekeeperPin::Invalid,
    };
    if raw.eq_ignore_ascii_case("checkout") {
        return GatekeeperPin::Checkout;
    }
    match Semver::parse(raw) {
        Some((semver, display)) => GatekeeperPin::Version { display, semver },
        None => GatekeeperPin::Invalid,
    }
}

fn is_gatekeeper_tool(tool: &DeclaredTool) -> bool {
    let gk_tool = needs::path(Need::GatekeeperTool);
    let gk_run = needs::path(Need::GatekeeperRun);
    let bin = tool.bin_name().trim_start_matches("./");
    tool.name == gk_tool || bin == gk_tool || bin == gk_run
}

fn is_old_pinned_gatekeeper_unknown_subcommand(
    tool: &DeclaredTool,
    cwd: &Path,
    out: &ToolOutput,
    pin: Option<&GatekeeperPin>,
) -> bool {
    if !is_gatekeeper_tool(tool) || out.exit_code == Some(0) || !is_attributable_gatekeeper_unknown_subcommand(out) {
        return false;
    }
    if !cwd.join(needs::path(Need::GatekeeperRun)).is_file() {
        return false;
    }
    // Pins with a semver < MIN_GATEKEEPER_SETUP_VERSION already returned early in `scan_tool`;
    // any remaining `Version` (>= 1.14.0) or `Checkout` pin must not be misclassified as old.
    matches!(pin, Some(GatekeeperPin::Absent | GatekeeperPin::Invalid) | None)
}

fn no_setup_json_gap_id(tool_name: &str) -> String {
    format!("{tool_name}:no-setup-json")
}

fn old_gatekeeper_pin_gap(pinned_version: Option<&str>) -> Gap {
    let cfg_path = needs::path(Need::GatekeeperConfig);
    let gap = match pinned_version {
        Some(ver) => format!(
            "{cfg_path} pins gatekeeper {ver} (< {MIN_GATEKEEPER_SETUP_VERSION_STR}), which does not support `setup --json`"
        ),
        None => format!(
            "{} uses an older gatekeeper pin (< {MIN_GATEKEEPER_SETUP_VERSION_STR}) that does not support `setup --json`",
            needs::path(Need::GatekeeperRun)
        ),
    };
    Gap {
        id: GATEKEEPER_OLD_PIN_GAP_ID.into(),
        gap,
        fix: format!("upgrade {cfg_path} pin to >= {MIN_GATEKEEPER_SETUP_VERSION_STR} for `setup --json`"),
        scope: Scope::Repo,
        required: true,
        feature: needs::path(Need::GatekeeperTool).into(),
    }
}

const SUBCOMMAND_REJECT_PHRASES: &[&str] = &[
    "unrecognized subcommand",
    "unknown command",
    "unknown subcommand",
    "no such subcommand",
    "no such command",
];
const ARG_REJECT_PHRASES: &[&str] = &["unexpected argument", "unrecognized arguments", "unrecognized argument"];
const FLAG_REJECT_PHRASES: &[&str] = &[
    "unknown flag",
    "invalid option",
    "unknown option",
    "unrecognized option",
    "no such option",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiagnosticPrefix {
    Generic,
    Attributed,
}

fn is_phrase_boundary_char(c: char) -> bool {
    !(c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn matches_program_token(prog: &str, tool_names: &[&str], wrapper_paths: &[&str]) -> bool {
    if prog.is_empty() || prog.chars().any(char::is_whitespace) {
        return false;
    }
    let norm = prog.trim_start_matches("./").trim_start_matches(".\\");
    if wrapper_paths.iter().any(|w| {
        norm.strip_suffix(w)
            .is_some_and(|head| head.is_empty() || head.ends_with('/') || head.ends_with('\\'))
    }) {
        return true;
    }
    let base = norm.rsplit(['/', '\\']).next().unwrap_or(norm);
    let stem = base.strip_suffix(".exe").unwrap_or(base);
    tool_names.contains(&stem)
}

fn classify_diagnostic_prefix(before: &str, tool_names: &[&str], wrapper_paths: &[&str]) -> Option<DiagnosticPrefix> {
    let trimmed = before.trim();
    if trimmed.is_empty() {
        return Some(DiagnosticPrefix::Generic);
    }
    let head = trimmed.strip_suffix(':')?.trim();
    if head == "error" {
        return Some(DiagnosticPrefix::Generic);
    }
    let prog_part = head
        .strip_suffix(": error")
        .or_else(|| head.strip_suffix(":error"))
        .or_else(|| head.strip_prefix("error:"))
        .unwrap_or(head)
        .trim();
    let prog = prog_part.strip_suffix(" setup").map_or(prog_part, str::trim_end);
    matches_program_token(prog, tool_names, wrapper_paths).then_some(DiagnosticPrefix::Attributed)
}

fn parse_exact_rejected_arg(s: &str) -> Option<(&str, &str)> {
    let mut chars = s.chars();
    let first = chars.next()?;
    if matches!(first, '\'' | '"' | '`') {
        let inner = chars.as_str();
        let close_idx = inner.find(|c| match first {
            '`' => c == '`' || c == '\'',
            q => c == q,
        })?;
        let arg = inner.get(..close_idx)?;
        let after_quote = inner.get(close_idx.saturating_add(1)..)?;
        let valid_tail = match after_quote.chars().next() {
            None => true,
            Some(c) if c.is_whitespace() => true,
            Some(',' | ';' | ':' | '.') => after_quote
                .get(1..)
                .and_then(|t| t.chars().next())
                .is_none_or(char::is_whitespace),
            Some(_) => false,
        };
        return (valid_tail && !arg.is_empty()).then_some((arg, after_quote));
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    let raw = s.get(..end)?;
    let rest = s.get(end..).unwrap_or("");
    let trimmed = raw.strip_suffix(|c| matches!(c, ',' | ';' | ':' | '.')).unwrap_or(raw);
    (!trimmed.is_empty()).then_some((trimmed, rest))
}

fn apply_tail_attribution(
    prefix: DiagnosticPrefix,
    tail: &str,
    tool_names: &[&str],
    wrapper_paths: &[&str],
) -> Option<DiagnosticPrefix> {
    let Some(after_for) = tail.trim_start().strip_prefix("for ") else {
        return Some(prefix);
    };
    let (prog, _) = parse_exact_rejected_arg(after_for.trim_start())?;
    matches_program_token(prog, tool_names, wrapper_paths).then_some(DiagnosticPrefix::Attributed)
}

fn line_matches_rejected_arg(
    lower: &str,
    needle: &str,
    allowed: &[&str],
    tool_names: &[&str],
    wrapper_paths: &[&str],
) -> Option<DiagnosticPrefix> {
    let mut best = None;
    for (idx, _) in lower.match_indices(needle) {
        let before = lower.get(..idx)?;
        if !before.chars().next_back().is_none_or(is_phrase_boundary_char) {
            continue;
        }
        let Some(prefix) = classify_diagnostic_prefix(before, tool_names, wrapper_paths) else {
            continue;
        };
        let Some(rest) = lower.get(idx.saturating_add(needle.len())..) else {
            continue;
        };
        let after_sep = if let Some(after_colon) = rest.strip_prefix(':') {
            after_colon.trim_start()
        } else if rest.chars().next().is_some_and(char::is_whitespace) {
            let trimmed = rest.trim_start();
            trimmed.strip_prefix(':').map_or(trimmed, str::trim_start)
        } else {
            continue;
        };
        let after_opt_dash = match after_sep.strip_prefix("--") {
            Some(tail) if tail.chars().next().is_some_and(char::is_whitespace) => tail.trim_start(),
            _ => after_sep,
        };
        let Some((arg, tail)) = parse_exact_rejected_arg(after_opt_dash) else {
            continue;
        };
        if !allowed.contains(&arg) {
            continue;
        }
        let Some(kind) = apply_tail_attribution(prefix, tail, tool_names, wrapper_paths) else {
            continue;
        };
        if kind == DiagnosticPrefix::Attributed {
            return Some(DiagnosticPrefix::Attributed);
        }
        best = Some(kind);
    }
    best
}

fn line_rejects_setup_json(line: &str, tool_names: &[&str], wrapper_paths: &[&str]) -> Option<DiagnosticPrefix> {
    let lower = line.to_ascii_lowercase();
    let groups: [(&[&str], &[&str]); 3] = [
        (SUBCOMMAND_REJECT_PHRASES, &["setup"]),
        (ARG_REJECT_PHRASES, &["setup", "--json"]),
        (FLAG_REJECT_PHRASES, &["--json"]),
    ];
    let mut best = None;
    for (phrases, allowed) in groups {
        for needle in phrases {
            if let Some(kind) = line_matches_rejected_arg(&lower, needle, allowed, tool_names, wrapper_paths) {
                if kind == DiagnosticPrefix::Attributed {
                    return Some(DiagnosticPrefix::Attributed);
                }
                best = Some(kind);
            }
        }
    }
    best
}

fn line_usage_program(line: &str) -> Option<String> {
    let lower = line.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("usage:")?;
    rest.split_whitespace().next().map(str::to_string)
}

fn stream_rejects_setup_json(
    stream: &str,
    tool_names: &[&str],
    wrapper_paths: &[&str],
    require_attribution: bool,
) -> bool {
    let mut saw_generic = false;
    for line in stream.lines() {
        match line_rejects_setup_json(line, tool_names, wrapper_paths) {
            Some(DiagnosticPrefix::Attributed) => return true,
            Some(DiagnosticPrefix::Generic) => saw_generic = true,
            None => {}
        }
    }
    if !saw_generic {
        return false;
    }
    let mut saw_tool_usage = false;
    let mut saw_foreign_usage = false;
    for line in stream.lines() {
        if let Some(prog) = line_usage_program(line) {
            if matches_program_token(&prog, tool_names, wrapper_paths) {
                saw_tool_usage = true;
            } else {
                saw_foreign_usage = true;
            }
        }
    }
    if saw_foreign_usage {
        return false;
    }
    !require_attribution || saw_tool_usage
}

fn is_attributable_gatekeeper_unknown_subcommand(out: &ToolOutput) -> bool {
    let tool_names = [needs::path(Need::GatekeeperTool)];
    let wrapper_paths = [needs::path(Need::GatekeeperRun)];
    stream_rejects_setup_json(&out.stderr, &tool_names, &wrapper_paths, true)
        || stream_rejects_setup_json(&out.stdout, &tool_names, &wrapper_paths, true)
}

fn tool_diagnostic_identities(tool: &DeclaredTool) -> (Vec<String>, Vec<String>) {
    let mut names = vec![tool.name.to_ascii_lowercase()];
    let mut paths = Vec::new();
    let bin = tool
        .bin_name()
        .trim_start_matches("./")
        .trim_start_matches(".\\")
        .to_ascii_lowercase();
    let base = bin.rsplit(['/', '\\']).next().unwrap_or(&bin);
    let stem = base.strip_suffix(".exe").unwrap_or(base);
    if !stem.is_empty() && !names.iter().any(|n| n == stem) {
        names.push(stem.to_string());
    }
    if bin.contains('/') || bin.contains('\\') {
        paths.push(bin);
    }
    if is_gatekeeper_tool(tool) {
        let gk_tool = needs::path(Need::GatekeeperTool);
        if !names.iter().any(|n| n == gk_tool) {
            names.push(gk_tool.to_string());
        }
        let gk_run = needs::path(Need::GatekeeperRun);
        if !paths.iter().any(|p| p == gk_run) {
            paths.push(gk_run.to_string());
        }
    }
    (names, paths)
}

fn is_unknown_subcommand_output(tool: &DeclaredTool, out: &ToolOutput) -> bool {
    let (names, paths) = tool_diagnostic_identities(tool);
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    stream_rejects_setup_json(&out.stderr, &name_refs, &path_refs, false)
        || stream_rejects_setup_json(&out.stdout, &name_refs, &path_refs, false)
}

fn parse_tool_failure(tool: &DeclaredTool, out: &ToolOutput, cfg: &Config) -> Gap {
    let fleet = resolve_tool_fleet(cfg, &tool.name, tool.repo.as_deref());
    if is_unknown_subcommand_output(tool, out) {
        Gap {
            id: no_setup_json_gap_id(&tool.name),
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
        let gap_marker = format_gap_marker(&g.id);
        let report = format!(
            "**Gap:** {}\n**Fix:** {}\n**Feature:** `{}`\n\n{gap_marker}\n{scope_marker}",
            g.gap, g.fix, g.feature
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
            "retired_tool_gaps": scan.retired_tool_gaps,
            "tools_config_invalid": scan.tools_config_invalid,
            "gatekeeper_pin_unverified": scan.gatekeeper_pin_unverified,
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
    gatekeeper_pin_unverified: bool,
}

impl<'a> ToolClosureGuard<'a> {
    fn none() -> Self {
        Self {
            verified_tools: None,
            unverified_tools: None,
            tools_config_invalid: false,
            gatekeeper_pin_unverified: false,
        }
    }

    fn from_scan(scan: &'a ScanResult) -> Self {
        Self {
            verified_tools: Some(&scan.verified_tools),
            unverified_tools: Some(&scan.unverified_tools),
            tools_config_invalid: scan.tools_config_invalid,
            gatekeeper_pin_unverified: scan.gatekeeper_pin_unverified,
        }
    }

    fn blocks_repo_key(&self, key: &str) -> bool {
        let tool = if key == GATEKEEPER_OLD_PIN_GAP_ID {
            if self.gatekeeper_pin_unverified {
                return true;
            }
            needs::path(Need::GatekeeperTool)
        } else if let Some((tool, _)) = key.split_once(':') {
            tool
        } else {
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
        let exists = open
            .iter()
            .any(|iss| open_issue_matches_item(iss, job_name, fleet, &it.item, &title));
        if exists {
            continue;
        }
        let body = if extract_gap_id(&it.report).as_deref() == Some(it.item.as_str()) {
            it.report.clone()
        } else {
            let gap_marker = format_gap_marker(&it.item);
            format!("{}\n\n{gap_marker}\n{SCOPE_MARKER_REPO}", it.report)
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
    let has_old_gatekeeper_pin = gaps.iter().any(|g| g.id == GATEKEEPER_OLD_PIN_GAP_ID);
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
    let mut retired = parse_string_set(data, "retired_tool_gaps");
    if has_old_gatekeeper_pin {
        retired.insert(no_setup_json_gap_id(needs::path(Need::GatekeeperTool)));
    }
    let tools_invalid = data
        .get("tools_config_invalid")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    retire_superseded_tool_gaps(hist, &retired);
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

fn retire_superseded_tool_gaps(hist: &mut RepoToolHistory, retired: &BTreeSet<String>) {
    for gap_id in retired {
        let Some((tool, _)) = gap_id.split_once(':') else {
            continue;
        };
        if let Some(list) = hist.active_by_tool.get_mut(tool) {
            list.retain(|g| g.id != *gap_id);
            if list.is_empty() {
                hist.active_by_tool.remove(tool);
            }
        }
    }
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
    let single_line: String = item
        .chars()
        .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
        .collect();
    format!("{job_name}: {fleet} {single_line}")
}

fn open_issue_matches_item(issue: &HostIssue, job_name: &str, fleet: &str, item: &str, title: &str) -> bool {
    if let Some(key) = match_job_issue_key(issue, job_name, fleet) {
        return key == item;
    }
    extract_gap_id(&issue.body).is_none() && !item.contains(['\r', '\n']) && issue.title == title
}

fn match_job_issue_key(issue: &HostIssue, job_name: &str, fleet: &str) -> Option<String> {
    let prefix = format!("{job_name}: {fleet} ");
    let title_key = issue.title.strip_prefix(&prefix)?;
    let has_label = issue.labels.iter().any(|l| l == job_name);
    if let Some(body_key) = extract_gap_id(&issue.body) {
        return Some(body_key);
    }
    has_label
        .then(|| title_key.trim().to_string())
        .filter(|k| !k.is_empty())
}

fn is_plain_gap_marker_id(id: &str) -> bool {
    !id.is_empty()
        && id.trim() == id
        && !id.contains('<')
        && !id.contains('>')
        && !id.bytes().any(|b| b.is_ascii_control())
}

fn is_unreserved_encoded_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b':' | b'/' | b'.' | b'_')
}

fn encode_hex_nibble(n: u8) -> char {
    match n & 0x0f {
        v @ 0..=9 => char::from(b'0' + v),
        v => char::from(b'A' + (v - 10)),
    }
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_gap_marker_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for byte in id.bytes() {
        if is_unreserved_encoded_byte(byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(encode_hex_nibble(byte >> 4));
            out.push(encode_hex_nibble(byte));
        }
    }
    out
}

fn decode_gap_marker_id(encoded: &str) -> Option<String> {
    if encoded.is_empty() {
        return None;
    }
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut iter = encoded.bytes();
    while let Some(b) = iter.next() {
        if b == b'%' {
            let hi = decode_hex_nibble(iter.next()?)?;
            let lo = decode_hex_nibble(iter.next()?)?;
            bytes.push((hi << 4) | lo);
        } else if is_unreserved_encoded_byte(b) {
            bytes.push(b);
        } else {
            return None;
        }
    }
    let decoded = String::from_utf8(bytes).ok()?;
    (!decoded.is_empty()).then_some(decoded)
}

pub(crate) fn format_gap_marker(id: &str) -> String {
    if is_plain_gap_marker_id(id) {
        format!("{GAP_MARKER_PREFIX}{id}{MARKER_SUFFIX}")
    } else {
        format!("{GAP_MARKER_ENCODED_PREFIX}{}{MARKER_SUFFIX}", encode_gap_marker_id(id))
    }
}

fn parse_gap_marker_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix(GAP_MARKER_ENCODED_PREFIX) {
        let encoded = rest.strip_suffix(MARKER_SUFFIX)?;
        return decode_gap_marker_id(encoded);
    }
    let rest = trimmed.strip_prefix(GAP_MARKER_PREFIX)?;
    let id = rest.strip_suffix(MARKER_SUFFIX)?.trim();
    is_plain_gap_marker_id(id).then(|| id.to_string())
}

pub(crate) fn extract_gap_id(body: &str) -> Option<String> {
    body.lines().rev().find_map(parse_gap_marker_line)
}

fn is_tool_scoped_issue(body: &str) -> bool {
    body.lines()
        .rev()
        .find_map(|line| match line.trim() {
            SCOPE_MARKER_TOOL => Some(true),
            SCOPE_MARKER_REPO => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}
