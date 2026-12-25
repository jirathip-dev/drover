use crate::config::{Config, ProviderKind};
use crate::model::QueueEntry;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shed_client::{Calls, Shed};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

const ANVIL_DEFAULT_API: &str = "http://127.0.0.1:7781";
const QUIET_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

impl Status {
    #[must_use]
    pub fn mark(self) -> &'static str {
        match self {
            Self::Ok => "✓",
            Self::Warn => "!",
            Self::Fail => "✗",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
    /// The command (or step) that fixes a warn or fail row.
    pub fix: Option<String>,
}

impl Check {
    fn new(name: impl Into<String>, status: Status, detail: impl Into<String>, fix: Option<String>) -> Self {
        Self {
            name: name.into(),
            status,
            detail: detail.into(),
            fix,
        }
    }

    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(name, Status::Ok, detail, None)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub checks: Vec<Check>,
}

impl DoctorReport {
    /// Whether no row failed (warnings pass).
    #[must_use]
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|c| c.status != Status::Fail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountRow {
    pub(crate) provider: String,
    pub(crate) name: String,
    pub(crate) state: String,
}

impl AccountRow {
    fn signed_in(&self) -> bool {
        matches!(self.state.as_str(), "signed_in" | "at_limit")
    }
}

pub(crate) fn judge_accounts(
    accounts: &[AccountRow],
    agents: &BTreeSet<String>,
    named: &BTreeSet<String>,
) -> Vec<Check> {
    let mut out = Vec::new();
    for agent in agents {
        let signed: Vec<&str> = accounts
            .iter()
            .filter(|a| &a.provider == agent && a.signed_in())
            .map(|a| a.name.as_str())
            .collect();
        out.push(if signed.is_empty() {
            Check::new(
                format!("account {agent}"),
                Status::Fail,
                "no signed-in shed account: lanes of this agent can't start",
                Some(format!("shed account add {agent} <name>")),
            )
        } else {
            Check::ok(format!("account {agent}"), signed.join(", "))
        });
    }
    for name in named {
        let found: Vec<&AccountRow> = accounts.iter().filter(|a| &a.name == name).collect();
        out.push(match found.iter().find(|a| a.signed_in()) {
            Some(a) => Check::ok(format!("account `{name}`"), format!("{} {}", a.provider, a.state)),
            None if found.is_empty() => Check::new(
                format!("account `{name}`"),
                Status::Fail,
                "drover.toml names it, shed has no such account",
                Some(format!("shed account add <agent> {name}")),
            ),
            None => Check::new(
                format!("account `{name}`"),
                Status::Fail,
                format!(
                    "{}: not signed in",
                    found.iter().map(|a| a.state.as_str()).collect::<Vec<_>>().join(", ")
                ),
                Some(format!("shed account login <agent> {name}")),
            ),
        });
    }
    out
}

fn shed_checks(cfg: &Config) -> Vec<Check> {
    let socket = &cfg.shed_socket;
    if !socket.exists() {
        return vec![Check::new(
            "shed",
            Status::Fail,
            format!("no socket at {}", socket.display()),
            Some("start shed (or set `shed_socket` in drover.toml)".into()),
        )];
    }
    let shed = Shed::at(socket).client("drover").timeout(Some(Duration::from_secs(5)));
    let hello = match shed.hello() {
        Ok(h) => h,
        Err(e) => {
            return vec![Check::new(
                "shed",
                Status::Fail,
                format!("{} does not answer: {e}", socket.display()),
                Some("restart shed".into()),
            )]
        }
    };
    let mut out = vec![Check::ok(
        "shed",
        format!("{} {} (protocol {})", hello.product, hello.version, hello.protocol),
    )];
    match shed_accounts(&shed) {
        Ok(accounts) => {
            let (agents, named) = wanted_accounts(cfg);
            out.extend(judge_accounts(&accounts, &agents, &named));
        }
        Err(e) => out.push(Check::new(
            "accounts",
            Status::Fail,
            format!("shed won't list accounts: {e}"),
            None,
        )),
    }
    out
}

fn shed_accounts(shed: &Shed) -> Result<Vec<AccountRow>, shed_client::Error> {
    Ok(shed
        .accounts(None)?
        .into_iter()
        .map(|a| AccountRow {
            state: serde_json::to_value(&a.flow)
                .ok()
                .and_then(|f| f.get("state").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "unknown".into()),
            provider: a.provider,
            name: a.name,
        })
        .collect())
}

fn wanted_accounts(cfg: &Config) -> (BTreeSet<String>, BTreeSet<String>) {
    let agents = cfg
        .repo
        .values()
        .flat_map(|r| std::iter::once(r.agent.as_str()).chain(r.review_agent.as_deref()))
        .filter(|a| !a.trim().is_empty())
        .map(crate::shed::provider_of)
        .collect();
    let named = cfg
        .repo
        .values()
        .filter_map(|r| r.account.clone())
        .chain(cfg.default_account.clone())
        .collect();
    (agents, named)
}

pub(crate) fn health_ok(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|v| v.get("ok").and_then(Value::as_bool) == Some(true))
}

fn anvil_checks(cfg: &Config) -> Vec<Check> {
    let apis: BTreeMap<String, Vec<&str>> =
        cfg.repo
            .iter()
            .filter(|(_, r)| r.provider == ProviderKind::Anvil)
            .fold(BTreeMap::new(), |mut m, (name, r)| {
                let api = r
                    .api_url
                    .as_deref()
                    .unwrap_or(ANVIL_DEFAULT_API)
                    .trim_end_matches('/')
                    .to_string();
                m.entry(api).or_insert_with(Vec::new).push(name.as_str());
                m
            });
    apis.into_iter()
        .map(|(api, repos)| {
            let url = format!("{api}/api/v1/health");
            let out = Command::new("curl").args(["-sS", "--max-time", "5", &url]).output();
            let label = format!("anvil {api}");
            match out {
                Ok(o) if o.status.success() && health_ok(&String::from_utf8_lossy(&o.stdout)) => {
                    Check::ok(label, format!("healthy ({})", repos.join(", ")))
                }
                Ok(o) => Check::new(
                    label,
                    Status::Fail,
                    format!(
                        "{url} unhealthy: {}{}",
                        String::from_utf8_lossy(&o.stdout).trim(),
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                    Some("start anvil (`anvil serve`)".into()),
                ),
                Err(e) => Check::new(label, Status::Fail, format!("curl: {e}"), None),
            }
        })
        .collect()
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

fn gatekeeper_checks(cfg: &Config) -> Vec<Check> {
    let global = on_path("gatekeeper");
    cfg.repo
        .iter()
        .map(|(name, r)| {
            let label = format!("gatekeeper {name}");
            let bare = cfg.work_dir.join(name).join("repo.git");
            let at = |f: &str| format!("origin/{}:{f}", r.integration);
            if !bare.exists() {
                return Check::new(
                    label,
                    Status::Warn,
                    "not cloned yet: judged after its first drive",
                    Some(format!("drover drive --repo {name}")),
                );
            }
            if let Some(cmd) = r.check_cmd.as_deref().filter(|c| !c.trim().is_empty()) {
                return Check::ok(label, format!("check_cmd `{cmd}`"));
            }
            let gk_run = crate::needs::path(crate::needs::Need::GatekeeperRun);
            let gk_cfg = crate::needs::path(crate::needs::Need::GatekeeperConfig);
            if crate::git::ok(&bare, &["cat-file", "-e", &at(gk_run)]) {
                return Check::ok(label, format!("pinned `{}`", crate::needs::gatekeeper_check_cmd()));
            }
            if crate::git::ok(&bare, &["cat-file", "-e", &at(gk_cfg)]) {
                return if global {
                    Check::ok(label, "`gatekeeper check` (from PATH)")
                } else {
                    Check::new(
                        label,
                        Status::Fail,
                        format!("has {gk_cfg} but no `{gk_run}` and no `gatekeeper` on PATH: its gate never runs"),
                        Some(format!("install gatekeeper, or commit the pinned `{gk_run}` wrapper")),
                    )
                };
            }
            Check::new(
                label,
                Status::Warn,
                "no gatekeeper and no check_cmd: checks fall back to cargo defaults",
                Some(format!("set `check_cmd` under [repo.{name}] or add `{gk_cfg}`")),
            )
        })
        .collect()
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn newest_under(dir: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Some(t) = mtime(&p) {
                newest = Some(newest.map_or(t, |n| n.max(t)));
            }
        }
    }
    newest
}

fn litestream_meta(db: &Path) -> Option<PathBuf> {
    let file = db.file_name()?.to_string_lossy().into_owned();
    Some(db.with_file_name(format!(".{file}-litestream")))
}

pub(crate) fn stream_quiet(written: Option<SystemTime>, streamed: Option<SystemTime>) -> bool {
    match (written, streamed) {
        (Some(w), Some(s)) => w.duration_since(s).is_ok_and(|d| d.as_secs() > QUIET_SECS),
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn backup_checks(cfg: &Config) -> Vec<Check> {
    let Some(b) = cfg.backup.as_ref() else {
        return vec![Check::ok("backup", "off (no [backup] in drover.toml)")];
    };
    let version = Command::new("litestream").arg("version").output();
    let Ok(v) = version
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    else {
        return vec![Check::new(
            "backup",
            Status::Fail,
            "litestream is not installed",
            Some("brew install litestream".into()),
        )];
    };
    let mut out = vec![Check::ok("litestream", v)];
    let yml = crate::config::home_dir().join(".config/drover/backup/litestream.yml");
    if !yml.exists() {
        out.push(Check::new(
            "backup config",
            Status::Fail,
            format!("{} missing", yml.display()),
            Some("drover backup install".into()),
        ));
    }
    let running = Command::new("pgrep")
        .args(["-f", "litestream replicate"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !running {
        out.push(Check::new(
            "backup stream",
            Status::Fail,
            format!("no `litestream replicate` running (bucket `{}`)", b.bucket),
            Some("drover backup stream".into()),
        ));
        return out;
    }
    let mut dbs = vec![cfg.state_db.clone()];
    dbs.extend(b.extra_dbs.iter().map(|p| crate::config::expand_tilde(p)));
    for db in dbs {
        let file = db
            .file_name()
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        let label = format!("backup {file}");
        let wal = db.with_file_name(format!("{file}-wal"));
        let written = mtime(&wal).max(mtime(&db));
        let streamed = litestream_meta(&db).and_then(|m| newest_under(&m));
        out.push(if stream_quiet(written, streamed) {
            Check::new(
                label,
                Status::Warn,
                format!("written since the stream's last upload (> {QUIET_SECS}s): stream quiet"),
                Some("restart `drover backup stream`".into()),
            )
        } else {
            Check::ok(label, "streaming")
        });
    }
    out
}

pub(crate) fn worktree_check(repo: &str, repo_dir: &Path, entries: &[QueueEntry]) -> Check {
    let label = format!("worktrees {repo}");
    let Ok(rd) = std::fs::read_dir(repo_dir) else {
        return Check::ok(label, "none");
    };
    let mut wts: Vec<(u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let n = e
                .file_name()
                .into_string()
                .ok()?
                .strip_prefix("issue-")?
                .parse::<u64>()
                .ok()?;
            e.path().is_dir().then(|| (n, e.path()))
        })
        .collect();
    wts.sort();
    let mut dirty = Vec::new();
    let mut orphans = Vec::new();
    for (n, wt) in &wts {
        if entries
            .iter()
            .any(|e| e.repo == repo && e.issue == *n && !e.stage.is_terminal())
        {
            continue;
        }
        orphans.push(format!("#{n}"));
        let status = Command::new("git")
            .arg("-C")
            .arg(wt)
            .args(["status", "--porcelain"])
            .output();
        if status.is_ok_and(|o| !o.status.success() || !o.stdout.is_empty()) {
            dirty.push(format!("#{n}"));
        }
    }
    if orphans.is_empty() {
        return Check::ok(label, format!("{} clean", wts.len()));
    }
    let mut detail = Vec::new();
    detail.push(format!("no live issue: {}", orphans.join(" ")));
    if !dirty.is_empty() {
        detail.push(format!("dirty, so clean keeps them: {}", dirty.join(" ")));
    }
    Check::new(
        label,
        Status::Warn,
        detail.join("; "),
        Some(format!("drover clean --repo {repo} (then --yes)")),
    )
}

pub(crate) fn setup_gap_checks(setup: &crate::setup_scan::SetupSnapshot) -> Vec<Check> {
    let mut out = Vec::new();
    for repo in &setup.repos {
        for gap in repo.gaps.iter().filter(|g| g.required) {
            out.push(Check::new(
                format!("setup {} {}", repo.repo, gap.id),
                Status::Warn,
                gap.gap.clone(),
                Some(gap.fix.clone()),
            ));
        }
    }
    out
}

pub(crate) fn pet_checks(dir: &Path) -> Vec<Check> {
    crate::pets::broken_pets(dir)
        .into_iter()
        .map(|(name, why)| {
            Check::new(
                format!("pet {name}"),
                Status::Warn,
                format!("not shown: {why}"),
                Some(format!("fix or remove {}", dir.join(&name).display())),
            )
        })
        .collect()
}

fn heavy_command_check(cfg: &Config) -> Option<Check> {
    if !cfg.heavy_commands {
        return None;
    }
    Some(if cfg.command_mode() {
        Check::ok("heavy commands", "every lane shell finds the wrappers")
    } else {
        Check::new(
            "heavy commands",
            Status::Warn,
            format!("lane limits stay in effect: {}", cfg.heavy_bypass.join("; ")),
            Some("fix the shell startup files or set `heavy_shells`, then restart drover".into()),
        )
    })
}

#[must_use]
pub(crate) fn run_with_setup(
    cfg: &Config,
    entries: &[QueueEntry],
    setup: &crate::setup_scan::SetupSnapshot,
) -> DoctorReport {
    let mut checks = shed_checks(cfg);
    checks.extend(anvil_checks(cfg));
    checks.extend(gatekeeper_checks(cfg));
    checks.extend(backup_checks(cfg));
    checks.extend(heavy_command_check(cfg));
    checks.extend(
        cfg.repo
            .keys()
            .map(|name| worktree_check(name, &cfg.work_dir.join(name), entries)),
    );
    checks.extend(setup_gap_checks(setup));
    checks.extend(pet_checks(&crate::pets::pets_dir(&cfg.state_db)));
    DoctorReport { checks }
}

/// Run every check against `entries` (every queue entry), without stored setup gaps.
#[must_use]
pub fn run(cfg: &Config, entries: &[QueueEntry]) -> DoctorReport {
    run_with_setup(cfg, entries, &crate::setup_scan::SetupSnapshot::default())
}

#[cfg(test)]
mod tests;
