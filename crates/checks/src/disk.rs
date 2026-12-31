use crate::config::Config;
use crate::db::StoreAccess;
use crate::disk::usage::DiskUsage;
use crate::model::{IssueStage, LaneInfo};
use crate::worktree::hold::is_live_cwd;
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

mod activity;
mod elsewhere;
pub mod evict;
mod locks;
pub mod merged;
pub mod old_copies;
mod outputs;
pub mod recheck;
pub mod report;
pub mod scratch;
mod targets;
pub mod usage;
pub use locks::checkout_locks;
use locks::Held;

const GIB: u64 = 1 << 30;
const IDLE: Duration = Duration::from_secs(300);
const PROFILES: &[&str] = &[
    "target/debug",
    "target/aarch64-apple-darwin/debug",
    "target/x86_64-apple-darwin/debug",
    "target/aarch64-apple-ios/debug",
    "target/aarch64-apple-ios-sim/debug",
];

pub const LOW: &str = "low disk space:";

pub fn is_disk_wait(reason: &str) -> bool {
    reason.starts_with(LOW) || reason.starts_with("disk space unavailable:")
}

const LANE_HELD: &str = "; no lane starts until there is room";

pub fn hold_lane(reason: &str) -> String {
    format!("{reason}{LANE_HELD}")
}

pub fn holds_lane(reason: &str) -> bool {
    is_disk_wait(reason) && reason.ends_with(LANE_HELD)
}

pub fn issue_number(name: &str) -> Option<u64> {
    let number = name
        .strip_suffix("-ratchet-base")
        .unwrap_or(name)
        .strip_prefix("issue-")?;
    let issue = number.parse::<u64>().ok()?;
    (issue.to_string() == number).then_some(issue)
}

pub fn lane_paths<'a>(root: &Path, lanes: impl Iterator<Item = &'a LaneInfo>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for lane in lanes {
        if !lane.cwd.is_empty() {
            paths.push(PathBuf::from(&lane.cwd));
        }
        if let (Some(repo), Some(n)) = (&lane.repo, lane.issue.filter(|n| *n > 0)) {
            paths.push(root.join(repo).join(format!("issue-{n}")));
        }
    }
    paths
}

/// The folders that are in use, and the checkouts whose check runs on another machine.
#[derive(Debug, Clone, Default)]
pub struct Live {
    pub here: Vec<PathBuf>,
    pub elsewhere: Vec<PathBuf>,
}

impl Live {
    pub fn all(mut self) -> Vec<PathBuf> {
        self.here.append(&mut self.elsewhere);
        self.here
    }
}

impl From<Vec<PathBuf>> for Live {
    fn from(here: Vec<PathBuf>) -> Self {
        Self {
            here,
            ..Self::default()
        }
    }
}

pub struct Inventory {
    pub active: HashSet<(String, u64)>,
    pub protected: Vec<PathBuf>,
    elsewhere: Vec<PathBuf>,
    merged: HashMap<PathBuf, Option<String>>,
}

impl Inventory {
    pub fn load(cfg: &Config, store: StoreAccess<'_>, live: impl Into<Live>) -> Result<Self> {
        let mut live = live.into();
        let mut active = HashSet::new();
        let mut merged = HashMap::new();
        for row in store.with(|s| s.queue_list(None, true))? {
            let owner = cfg.work_dir.join(&row.repo).join(format!("issue-{}", row.issue));
            if !row.stage.is_terminal() {
                active.insert((row.repo, row.issue));
                if row.lane.is_some() {
                    live.here.push(owner);
                }
            } else if row.stage == IssueStage::Merged {
                merged.insert(owner, row.head_sha);
            }
        }
        live.elsewhere.retain(|wt| {
            let name = wt.file_name().unwrap_or_default().to_string_lossy();
            let base = wt.with_file_name(format!("{name}-ratchet-base"));
            !is_live_cwd(&live.here, wt) && !is_live_cwd(&live.here, &base)
        });
        Ok(Self {
            active,
            elsewhere: live.elsewhere.clone(),
            protected: live.all(),
            merged,
        })
    }

    pub fn in_use(&self, wt: &Path, name: &str) -> bool {
        if is_live_cwd(&self.protected, wt) {
            return true;
        }
        let Some(issue) = issue_number(name) else { return false };
        let sibling = if name.ends_with("-ratchet-base") {
            format!("issue-{issue}")
        } else {
            format!("issue-{issue}-ratchet-base")
        };
        is_live_cwd(&self.protected, &wt.with_file_name(sibling))
    }

    pub fn hold(&self, bare: &Path, wt: &Path) -> Option<String> {
        let head = self.merged.get(wt).and_then(Option::as_deref);
        registration(bare, wt).or_else(|| crate::worktree::hold::worktree_hold(wt, head))
    }

    pub(crate) fn merged_hold(&self, bare: &Path, wt: &Path) -> Option<String> {
        if !self.is_merged(wt) {
            return Some("its issue is not merged".into());
        }
        self.hold(bare, wt)
    }

    fn output_hold(&self, bare: &Path, wt: &Path) -> Option<String> {
        self.is_merged(wt).then(|| self.merged_hold(bare, wt)).flatten()
    }

    fn is_merged(&self, wt: &Path) -> bool {
        let owner = wt.file_name().and_then(|n| n.to_str()).and_then(issue_number);
        owner.is_some_and(|n| self.merged.contains_key(&wt.with_file_name(format!("issue-{n}"))))
    }
}

fn registration(bare: &Path, wt: &Path) -> Option<String> {
    if !real_dir(bare) || !matches!(crate::worktree::broken_checkout(wt, bare), Ok(false)) {
        return Some("unverified worktree registration".into());
    }
    let settled = crate::worktree::hold::worktree_gitdir(wt).is_some_and(|admin| {
        ["locked", "index.lock"]
            .iter()
            .all(|name| matches!(admin.join(name).try_exists(), Ok(false)))
    });
    (!settled).then(|| "worktree locked or unreadable".into())
}

pub fn real_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

#[derive(Default)]
pub struct Pressure {
    pub removed: Vec<String>,
    pub wait: Option<String>,
}

pub fn maintain<L: Into<Live>>(
    cfg: &Config,
    store: StoreAccess<'_>,
    actor: &str,
    lanes: impl FnOnce() -> Option<L>,
) -> Pressure {
    let lanes = || lanes().map(|live| live.into().all());
    maintain_with(cfg, store, actor, lanes, || {
        crate::disk::usage::disk_usage(&cfg.work_dir)
    })
}

pub fn maintain_with(
    cfg: &Config,
    store: StoreAccess<'_>,
    actor: &str,
    lanes: impl FnOnce() -> Option<Vec<PathBuf>>,
    probe: impl FnMut() -> Option<DiskUsage>,
) -> Pressure {
    let result = reclaim(cfg, store, lanes, probe, SystemTime::now(), &|key| {
        std::env::var_os(key)
    });
    if !result.removed.is_empty() {
        let detail = serde_json::json!({"removed": result.removed, "wait": result.wait});
        drop(store.with(|s| s.append_event("drover", None, "disk-reclaimed", actor, &detail)));
    }
    result
}

type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

pub fn reclaim(
    cfg: &Config,
    store: StoreAccess<'_>,
    lanes: impl FnOnce() -> Option<Vec<PathBuf>>,
    mut probe: impl FnMut() -> Option<DiskUsage>,
    now: SystemTime,
    env: Env<'_>,
) -> Pressure {
    let mut result = Pressure::default();
    if cfg.min_free_disk_gb == Some(0) {
        return result;
    }
    let Some(usage) = probe().filter(|d| d.total_bytes > 0) else {
        result.wait = Some("disk space unavailable: cannot read work volume".into());
        return result;
    };
    let reserve = reserve(cfg, &usage);
    if usage.available_bytes >= reserve {
        return result;
    }
    let inventory = lanes().and_then(|paths| Inventory::load(cfg, store, paths).ok());
    let Some(known) = inventory else {
        result.wait = Some(low(&usage, reserve, "activity inventory unavailable"));
        return result;
    };
    sweep_caches(cfg, &known, &mut result, usage, reserve, &mut probe, now, env);
    result
}

fn sweep_caches(
    cfg: &Config,
    known: &Inventory,
    result: &mut Pressure,
    mut usage: DiskUsage,
    reserve: u64,
    probe: &mut dyn FnMut() -> Option<DiskUsage>,
    now: SystemTime,
    env: Env<'_>,
) {
    let mut why = "no more safe idle caches";
    let mut batches = 0;
    'sweep: for kind in ["incremental", outputs::KINDS[0], outputs::KINDS[1]] {
        for (wt, profile, repo_env) in candidates(cfg, known, kind, env) {
            let cache = wt.join(profile).join(kind);
            let effective = |key: &str| repo_env.get(key).map(OsString::from).or_else(|| env(key));
            let Some(batch) = clear(&cfg.work_dir, known, &wt, &cache, now, &effective) else {
                continue;
            };
            if batch.removed > 0 {
                batches += usize::from(kind != "incremental");
                result.removed.push(relative(&cfg.work_dir, &cache));
                let Some(fresh) = probe().filter(|d| d.total_bytes > 0) else {
                    result.wait = Some(UNCHECKED.into());
                    return;
                };
                usage = fresh;
                if usage.available_bytes >= reserve {
                    return;
                }
            }
            if batch.aborted || batches >= outputs::LIMIT {
                why = if batch.aborted { CHANGED } else { LIMIT_REACHED };
                break 'sweep;
            }
        }
    }
    result.wait = Some(low(&usage, reserve, why));
}

const UNCHECKED: &str = "disk space unavailable: cannot recheck work volume";
const CHANGED: &str = "a library changed during cleanup; the rest was kept";
const LIMIT_REACHED: &str = "idle output cleanup limit reached";

fn clear(
    root: &Path,
    inventory: &Inventory,
    wt: &Path,
    cache: &Path,
    now: SystemTime,
    env: Env<'_>,
) -> Option<outputs::Batch> {
    let held = claim_cache(root, inventory, wt, cache, now, env)?;
    if cache.ends_with("incremental") {
        return Some(outputs::Batch {
            removed: usize::from(fs::remove_dir_all(cache).is_ok()),
            aborted: false,
        });
    }
    Some(outputs::reclaim(cache, wt, root, now, &held))
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).display().to_string()
}

fn reserve(cfg: &Config, usage: &DiskUsage) -> u64 {
    cfg.min_free_disk_gb
        .map_or_else(|| (usage.total_bytes / 10).min(32 * GIB), |gb| gb.saturating_mul(GIB))
}

/// Whether the work volume was measured below the reserve. An unreadable volume is not low.
pub fn is_low(cfg: &Config, usage: Option<DiskUsage>) -> bool {
    cfg.min_free_disk_gb != Some(0) && usage.is_some_and(|d| d.total_bytes > 0 && d.available_bytes < reserve(cfg, &d))
}

fn low(usage: &DiskUsage, reserve: u64, why: &str) -> String {
    format!(
        "{LOW} {} MiB free, {} MiB reserved; {why}",
        usage.available_bytes >> 20,
        reserve >> 20
    )
}

pub fn settle(cfg: &Config, wait: Option<String>, last: impl FnOnce() -> Option<DiskUsage>) -> Option<String> {
    let wait = wait?;
    if cfg.min_free_disk_gb == Some(0) {
        return None;
    }
    let Some(usage) = last().filter(|d| d.total_bytes > 0) else {
        return Some(wait);
    };
    let reserve = reserve(cfg, &usage);
    if usage.available_bytes >= reserve {
        return None;
    }
    let why = wait.split_once("; ").map_or("no more safe idle caches", |(_, why)| why);
    Some(low(&usage, reserve, why))
}

type Candidate = (PathBuf, &'static str, BTreeMap<String, String>);

fn candidates(cfg: &Config, inventory: &Inventory, kind: &str, env: Env<'_>) -> Vec<Candidate> {
    let mut found = Vec::new();
    if !real_dir(&cfg.work_dir) {
        return Vec::new();
    }
    for (repo, config) in &cfg.repo {
        if ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"]
            .iter()
            .any(|key| config.env.contains_key(*key) || env(key).is_some())
        {
            continue;
        }
        let dir = cfg.work_dir.join(repo);
        if dir.parent() != Some(cfg.work_dir.as_path()) || !real_dir(&dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else { continue };
        let repo_env = &config.env;
        for entry in entries.flatten() {
            let wt = entry.path();
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if issue_number(&name).is_none()
                || !real_dir(&wt)
                || inventory.is_merged(&wt)
                || inventory.in_use(&wt, &name)
            {
                continue;
            }
            for &profile in PROFILES {
                if !wt.join(profile).ancestors().take_while(|p| *p != wt).all(real_dir) {
                    continue;
                }
                let cache = wt.join(profile).join(kind);
                if let Some(meta) = cache.symlink_metadata().ok().filter(Metadata::is_dir) {
                    found.push((meta.modified().ok(), wt.clone(), profile, repo_env.clone()));
                }
            }
        }
    }
    found.sort_unstable();
    found
        .into_iter()
        .map(|(_, wt, profile, repo_env)| (wt, profile, repo_env))
        .collect()
}

fn disposable(meta: &Metadata, volume: &Metadata, now: SystemTime) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != volume.dev() || meta.uid() != volume.uid() {
            return false;
        }
    }
    meta.modified()
        .ok()
        .and_then(|m| now.duration_since(m).ok())
        .is_some_and(|age| age > IDLE)
}

fn rustc_cache(dir: &Path, volume: &Metadata, now: SystemTime, depth: u8, held: &Held) -> Option<()> {
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        let meta = path.symlink_metadata().ok()?;
        if !disposable(&meta, volume, now) {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        let ext = path.extension().and_then(|e| e.to_str());
        match depth {
            0 if meta.is_dir() && name.contains('-') => rustc_cache(&path, volume, now, 1, held)?,
            1 if meta.is_dir() && name.starts_with("s-") => rustc_cache(&path, volume, now, 2, held)?,
            1 if meta.is_file() && name.starts_with("s-") && ext == Some("lock") => held.verify(&path)?,
            2 if meta.is_file()
                && (matches!(name, "dep-graph.bin" | "query-cache.bin" | "work-products.bin")
                    || matches!(ext, Some("o" | "rmeta"))) => {}
            _ => return None,
        }
    }
    Some(())
}

fn only_ignored(wt: &Path, cache: &Path) -> Option<()> {
    let ignored = Command::new("git")
        .current_dir(wt)
        .args(["check-ignore", "--quiet", "--"])
        .arg(cache.strip_prefix(wt).ok()?)
        .output()
        .ok()?;
    let tracked = Command::new("git")
        .current_dir(wt)
        .args(["ls-files", "--", ":(icase)target/"])
        .output()
        .ok()?;
    (ignored.status.success() && tracked.status.success() && tracked.stdout.is_empty()).then_some(())
}

fn claim_cache(
    root: &Path,
    inventory: &Inventory,
    wt: &Path,
    cache: &Path,
    now: SystemTime,
    env: Env<'_>,
) -> Option<Held> {
    let volume = root.symlink_metadata().ok()?;
    let meta = cache.symlink_metadata().ok()?;
    if !meta.is_dir() || !disposable(&meta, &volume, now) {
        return None;
    }
    let held = checkout_locks(wt)?;
    held.verify(&cache.parent()?.join(".cargo-lock"))?;
    let bare = wt.parent()?.join("repo.git");
    if inventory.hold(&bare, wt).is_some() {
        return None;
    }
    only_ignored(wt, cache)?;
    if cache.ends_with("incremental") {
        rustc_cache(cache, &volume, now, 0, &held)?;
    } else if !outputs::KINDS.iter().any(|kind| cache.ends_with(kind)) || !local_outputs(wt, env) {
        return None;
    }
    let expected = root.canonicalize().ok()?.join(cache.strip_prefix(root).ok()?);
    (cache.canonicalize().ok()? == expected).then_some(held)
}

fn local_outputs(wt: &Path, env: Env<'_>) -> bool {
    let home = match (env("CARGO_HOME"), env("HOME")) {
        (Some(cargo), _) => PathBuf::from(cargo),
        (None, Some(home)) => PathBuf::from(home).join(".cargo"),
        (None, None) => return false,
    };
    if !home.is_absolute() {
        return false;
    }
    wt.ancestors().map(|dir| dir.join(".cargo")).chain([home]).all(|dir| {
        ["config.toml", "config"].iter().all(|name| {
            let config = dir.join(name);
            match config.symlink_metadata() {
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                Ok(meta) => {
                    meta.is_file()
                        && fs::read_to_string(config)
                            .ok()
                            .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
                            .is_some_and(|value| !redirects(&value))
                }
            }
        })
    })
}

fn redirects(value: &toml::Value) -> bool {
    let names = |text: &str| {
        let folded = text.to_ascii_lowercase().replace('_', "-");
        ["target-dir", "build-dir"].iter().any(|field| folded.contains(field))
    };
    match value {
        toml::Value::String(text) => names(text),
        toml::Value::Array(items) => items.iter().any(redirects),
        toml::Value::Table(table) => table
            .iter()
            .any(|(key, value)| key.eq_ignore_ascii_case("include") || names(key) || redirects(value)),
        _ => false,
    }
}
