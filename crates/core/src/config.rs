pub(crate) mod cloud;
pub(crate) mod labels;
pub(crate) mod outbound;
pub(crate) mod runners;

use crate::config::cloud::CloudConfig;
use crate::config::runners::{RunnerConfig, RunnerName};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use drover_hosts::model::ProviderKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorConfig {
    pub remote_url: String,
    #[serde(default = "default_main")]
    pub branch: String,
    #[serde(default = "default_true")]
    pub leak_check: bool,
    /// GitHub Actions runs to watch on this mirror: `"push"`, `"nightly"`, or `[]` to watch nothing. Unset watches `push`, plus `nightly` unless the repo runs `local_nightly`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Vec<String>>,
    /// Workflow file the `nightly` watch reads on this mirror (default `nightly.yml`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nightly_workflow: Option<String>,
    /// Branch the scheduled nightly checks out when GitHub lists its runs under the default branch; unset means the listed branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nightly_tested_branch: Option<String>,
    /// Publish GitHub Releases on this mirror for local tags whose commit is on a mirrored branch.
    #[serde(default)]
    pub publish_releases: bool,
    /// Optional directory holding release assets as `<releases_dir>/<tag>/*`, uploaded with each new release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub releases_dir: Option<PathBuf>,
    /// Tag prefixes whose releases are marked as prereleases (e.g. `["build-staging-"]`); none by default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prerelease_prefixes: Vec<String>,
    /// Raise an owner ask for each new issue on this GitHub mirror, and copy the approved ones to the repo's own host. Off by default.
    #[serde(default)]
    pub issue_intake: bool,
    /// Most intake asks about single issues that may be open at once for this mirror (default 5). Further issues share one ask.
    #[serde(default = "default_issue_intake_max_asks")]
    pub issue_intake_max_asks: usize,
}

const MIRROR_WATCHES: [&str; 2] = ["push", "nightly"];

impl MirrorConfig {
    #[must_use]
    pub(crate) fn active_watches(&self, local_nightly: bool) -> Vec<&'static str> {
        MIRROR_WATCHES
            .into_iter()
            .filter(|w| match &self.watch {
                Some(list) => list.iter().any(|x| x == w),
                None => *w == "push" || !local_nightly,
            })
            .collect()
    }

    #[must_use]
    pub(crate) fn nightly_is_implicit(&self) -> bool {
        self.watch.is_none() && self.nightly_workflow.is_none()
    }

    #[must_use]
    pub(crate) fn is_prerelease(&self, tag: &str) -> bool {
        self.prerelease_prefixes.iter().any(|p| tag.starts_with(p.as_str()))
    }

    #[must_use]
    pub(crate) fn nightly_workflow(&self) -> &str {
        self.nightly_workflow.as_deref().unwrap_or("nightly.yml")
    }

    pub(crate) fn validate(&self, repo: &str) -> Result<()> {
        let at = format!("repo.{repo}.mirror `{}`", self.remote_url);
        for w in self.watch.iter().flatten() {
            if !MIRROR_WATCHES.contains(&w.as_str()) {
                return Err(anyhow!("{at}: unknown watch `{w}` (expected `push` or `nightly`)"));
            }
        }
        if self.nightly_workflow.as_deref().is_some_and(|w| w.trim().is_empty()) {
            return Err(anyhow!("{at}: nightly_workflow is empty"));
        }
        if let Some(b) = self.nightly_tested_branch.as_deref() {
            if b.is_empty() || b == "*" || b.contains(char::is_whitespace) {
                return Err(anyhow!("{at}: nightly_tested_branch `{b}` is not one branch name"));
            }
        }
        if self.prerelease_prefixes.iter().any(String::is_empty) {
            return Err(anyhow!("{at}: prerelease_prefixes has an empty prefix"));
        }
        Ok(())
    }

    pub(crate) fn validate_intake(&self, repo: &str, rcfg: &RepoConfig) -> Result<()> {
        if !self.issue_intake {
            return Ok(());
        }
        let at = format!("repo.{repo}.mirror `{}`", self.remote_url);
        let Some(slug) = crate::mirror_watch::github_slug(&self.remote_url) else {
            return Err(anyhow!("{at}: issue_intake needs a GitHub mirror"));
        };
        if rcfg.provider == ProviderKind::Github && rcfg.slug.eq_ignore_ascii_case(&slug) {
            return Err(anyhow!("{at}: issue_intake would copy the repo's issues onto itself"));
        }
        if self.issue_intake_max_asks == 0 {
            return Err(anyhow!("{at}: issue_intake_max_asks must be greater than 0"));
        }
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct WebhookConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// File holding the address, instead of `url`. It is read for every event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_file: Option<PathBuf>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub secret: String,
    /// File holding the signing secret, instead of `secret`. An event is not sent while it cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_file: Option<PathBuf>,
    /// Adds the full record as `data`, with question, answer and option texts. Off by default.
    #[serde(default)]
    pub full_data: bool,
}

impl std::fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hide = |text: &str| if text.is_empty() { "" } else { "***" };
        f.debug_struct("WebhookConfig")
            .field("url", &hide(&self.url))
            .field("url_file", &self.url_file)
            .field("events", &self.events)
            .field("secret", &hide(&self.secret))
            .field("secret_file", &self.secret_file)
            .field("full_data", &self.full_data)
            .finish()
    }
}

impl WebhookConfig {
    fn validate(&self) -> Result<()> {
        if !self.url.is_empty() && self.url_file.is_some() {
            return Err(anyhow!("set url or url_file, not both"));
        }
        if !self.secret.is_empty() && self.secret_file.is_some() {
            return Err(anyhow!("set secret or secret_file, not both"));
        }
        if self.url.trim().is_empty() && self.url_file.is_none() {
            return Err(anyhow!("needs url or url_file"));
        }
        Ok(())
    }

    pub(crate) fn wants(&self, event: &str) -> bool {
        self.events.is_empty() || self.events.iter().any(|e| e == "*" || e == event)
    }

    pub(crate) fn load_url(&self) -> Result<String> {
        match &self.url_file {
            Some(file) => read_private_file("url_file", file),
            None => Ok(self.url.clone()),
        }
    }

    pub(crate) fn load_secret(&self) -> Result<Option<String>> {
        match &self.secret_file {
            Some(file) => read_private_file("secret_file", file).map(Some),
            None => Ok(Some(self.secret.clone()).filter(|s| !s.is_empty())),
        }
    }
}

fn read_private_file(key: &str, file: &Path) -> Result<String> {
    let path = expand_tilde(file);
    let raw = std::fs::read_to_string(&path).with_context(|| format!("reading {key} {}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("{key} {} is empty", path.display()));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn parse_without_values<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    toml::from_str(raw).map_err(|err| {
        let said = err.message();
        let said = if said.starts_with("invalid ") {
            said.rsplit_once(", expected ")
                .map_or_else(|| said.to_string(), |(_, wanted)| format!("expected {wanted}"))
        } else {
            said.to_string()
        };
        match err.span().and_then(|at| raw.get(..at.start)) {
            Some(before) => anyhow!("line {}: {said}", before.matches('\n').count() + 1),
            None => anyhow!(said),
        }
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostToolConfig {
    pub bin: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub detect: Vec<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub fleets: Vec<String>,
    pub hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupConfig {
    pub bucket: String,
    pub endpoint: String,
    pub access_key_file: PathBuf,
    pub secret_key_file: PathBuf,
    pub ssec_key_file: PathBuf,
    #[serde(default = "default_sync_interval")]
    pub sync_interval: String,
    #[serde(default)]
    pub extra_dbs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledJobConfig {
    /// `nightly`, `triage`, `deps`, `advisory`, `shrink`, `security`, `integration`, or `command`.
    #[serde(default = "default_job_kind")]
    pub kind: String,
    /// Interval between runs in seconds. Unset: the built-in job's own default, else 86400 (daily); see [`ScheduledJobConfig::interval`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// Optional shell command to run (for `command` or custom `nightly` jobs).
    #[serde(default)]
    pub cmd: Option<String>,
    /// Optional prompt for agent-driven jobs (e.g. `triage`, `deps`, `advisory`, `security`).
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// A ratchet job (`docs/ratchet.md`): its recipe resolves first and no recipe is a quiet skip; a recipe files one issue a run with the held values and the shared ratchet prompt.
    #[serde(default)]
    pub ratchet: bool,
    /// The playbook mark on the issue a ratchet job files: `perf` or `refactor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<Playbook>,
    /// Close an open `<job>: <fleet> <item>` issue when the job's check no longer prints that item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_gone: Option<bool>,
    /// Optional agent override for this job's lane (defaults to the repo's `agent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Optional model override for this job's lane (defaults to the repo's `model` when using the repo's `agent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning effort override for this job's lane (defaults to the repo's `effort`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl Default for ScheduledJobConfig {
    fn default() -> Self {
        Self {
            kind: default_job_kind(),
            interval_secs: None,
            cmd: None,
            prompt: None,
            enabled: default_true(),
            ratchet: false,
            playbook: None,
            close_gone: None,
            agent: None,
            model: None,
            effort: None,
        }
    }
}

/// A ratchet job issue's playbook. `perf`: its PR's baseline is the `ratchet` check part's row (`NO_BASELINE` without one). `refactor`: behaviour kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Playbook {
    Perf,
    Refactor,
}

impl Playbook {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Perf => "perf",
            Self::Refactor => "refactor",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_state_db")]
    pub state_db: PathBuf,
    #[serde(default = "default_work_dir")]
    pub work_dir: PathBuf,
    #[serde(default = "default_shed_socket")]
    pub shed_socket: PathBuf,
    #[serde(default = "default_bind")]
    pub bind: String,
    /// Heavy build slots shared by every `heavy = true` repo: building impl/fix lanes and check runs of heavy repos past this many wait with `heavy build slot busy` (default: 2; `0` pauses heavy builds, as `max_heavy = 0` always did). Read through [`Config::heavy_cap`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_heavy_in_flight: Option<usize>,
    #[serde(default)]
    pub heavy_commands: bool,
    /// Absolute paths of the shells that must find the heavy command wrappers (default: zsh, bash and sh from `/bin` and `PATH`, plus `$SHELL`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heavy_shells: Vec<PathBuf>,
    /// Why `heavy_commands` is on but lane limits stay in effect; empty when every shell finds the wrappers.
    #[serde(skip)]
    pub heavy_bypass: Vec<String>,
    /// Old name of `max_heavy_in_flight`, used only when that is unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_heavy: Option<usize>,
    /// Heavy repo check runs allowed per drive tick even while `max_heavy_in_flight` building slots are full (default: 1; `0` makes checks strictly share the building slots; ignored when `max_heavy_in_flight = 0`). Read through [`Config::heavy_check_cap`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_heavy_checks: Option<usize>,
    #[serde(default = "default_mirror_push_secs")]
    pub mirror_push_secs: u64,
    /// Seconds between GitHub mirror watch passes (Actions runs + release publishing); `0` disables.
    #[serde(default = "default_mirror_watch_secs")]
    pub mirror_watch_secs: u64,
    /// Seconds each `gh` or `git` call of a mirror watch pass may run before it is killed.
    #[serde(default = "default_mirror_watch_timeout_secs")]
    pub mirror_watch_timeout_secs: u64,
    /// Seconds a `gh release upload` (which sends release assets) may run before it is killed.
    #[serde(default = "default_mirror_upload_timeout_secs")]
    pub mirror_upload_timeout_secs: u64,
    #[serde(default = "default_worktree_budget_gb")]
    pub worktree_budget_gb: u64,
    /// Free space to keep on the work volume in GiB. Unset reserves 10% (up to 32 GiB), zero disables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_gb: Option<u64>,
    #[serde(default = "default_derived_data_max_age_hours")]
    pub derived_data_max_age_hours: u64,
    /// Override for the Xcode `DerivedData` root directory; unset uses `~/Library/Developer/Xcode/DerivedData` on macOS and disables `DerivedData` pruning on other platforms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_data_dir: Option<PathBuf>,
    /// Milliseconds the daemon gathers event kicks (Shed lane events, Anvil webhooks, answered asks) before it runs the drive tick they ask for, so a burst runs one tick.
    #[serde(default = "default_kick_debounce_ms")]
    pub kick_debounce_ms: u64,
    /// Milliseconds a drive tick waits for another drive (a CLI `drover drive` or the daemon) to release `drive.lock` before it gives up with an error; `0` tries once. A slow drive never stalls the daemon.
    #[serde(default = "default_drive_lock_wait_ms")]
    pub drive_lock_wait_ms: u64,
    /// Seconds a live lane may go without progress before `drover needs-you` lists it (default: 28800, 8h); `0` never lists one.
    #[serde(default = "default_stuck_lane_secs")]
    pub stuck_lane_secs: u64,
    #[serde(default)]
    pub backup: Option<BackupConfig>,
    #[serde(default)]
    pub default_account: Option<String>,
    /// Shed accounts to rotate through, in order, when a lane is rate-limited or out of quota (#23). Empty uses the signed-in accounts `shed account ls` lists for the lane's provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    #[serde(default)]
    pub policy_file: Option<PathBuf>,
    #[serde(default)]
    pub host_tools: Vec<HostToolConfig>,
    #[serde(default)]
    pub webhook: Vec<WebhookConfig>,
    /// Web Push (VAPID) alerts to subscribed browsers/PWAs.
    #[serde(default, skip_serializing_if = "PushConfig::is_unset")]
    pub push: PushConfig,
    /// The `drover-ui` dist directory `drover serve` serves when `--ui-dir` is not given; `drover self-update` installs a UI release here and `ui_sync_repo` pulls the git checkout that holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_dir: Option<PathBuf>,
    /// The attached repo (e.g. `drover-ui`) whose integration-branch merges are pulled into `ui_dir`'s checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_sync_repo: Option<String>,
    /// `drover self-update`: where drover's (and optionally the UI's) release builds come from.
    #[serde(default, skip_serializing_if = "SelfUpdateConfig::is_default")]
    pub self_update: SelfUpdateConfig,
    /// `drover timer install`: the launchd/systemd jobs' settings.
    #[serde(default, skip_serializing_if = "ServiceConfig::is_default")]
    pub service: ServiceConfig,
    /// `[check_runner.<name>]`: each check runner's switch, allowed repos, concurrency and time limit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub check_runner: BTreeMap<RunnerName, RunnerConfig>,
    /// `[cloud]`: repos whose lanes may run on a throwaway cloud VM, through Shed.
    #[serde(default, skip_serializing_if = "CloudConfig::is_unset")]
    pub cloud: CloudConfig,
    #[serde(default)]
    pub repo: BTreeMap<String, RepoConfig>,
}

/// `[self_update]`: which branch's release builds install, and from where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdateConfig {
    /// Branch whose head build installs: `main` reads `build-<sha7>`, another `build-<branch>-<sha7>`.
    #[serde(default = "default_main")]
    pub channel: String,
    /// drover's own builds.
    #[serde(default = "ReleaseSource::drover")]
    pub drover: ReleaseSource,
    /// The UI's builds (`drover-ui-dist.tar.gz`), installed into `ui_dir`; unset leaves the UI alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<ReleaseSource>,
    /// Seconds the restarted serve has to answer `/api/v1/health` with the new build before it is rolled back.
    #[serde(default = "default_health_timeout_secs")]
    pub health_timeout_secs: u64,
    /// Seconds each `git`, `gh` or `tar` call may run before it is killed.
    #[serde(default = "default_mirror_upload_timeout_secs")]
    pub fetch_timeout_secs: u64,
    /// `drover serve` installs newer builds of the channel by itself, once no check runs (default off).
    #[serde(default)]
    pub auto: bool,
    /// Seconds between two looks for a newer build.
    #[serde(default = "default_update_check_secs")]
    pub check_secs: u64,
    /// Seconds new checks are held back for the running ones to finish.
    #[serde(default = "default_update_max_wait_secs")]
    pub max_wait_secs: u64,
    /// What happens when checks still run after `max_wait_secs`.
    #[serde(default)]
    pub on_timeout: OnTimeout,
    /// Seconds until the next wait after `on_timeout = "later"`.
    #[serde(default = "default_update_retry_secs")]
    pub retry_secs: u64,
}

/// When checks outlast `[self_update] max_wait_secs`: `later` waits anew after `retry_secs`, `restart` updates now and the checks start over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnTimeout {
    #[default]
    Later,
    Restart,
}

impl Default for SelfUpdateConfig {
    fn default() -> Self {
        Self {
            channel: default_main(),
            drover: ReleaseSource::drover(),
            ui: None,
            health_timeout_secs: default_health_timeout_secs(),
            fetch_timeout_secs: default_mirror_upload_timeout_secs(),
            auto: false,
            check_secs: default_update_check_secs(),
            max_wait_secs: default_update_max_wait_secs(),
            on_timeout: OnTimeout::default(),
            retry_secs: default_update_retry_secs(),
        }
    }
}

impl SelfUpdateConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> Result<()> {
        if self.channel.trim().is_empty() {
            return Err(anyhow!("self_update.channel is empty"));
        }
        if self.fetch_timeout_secs == 0 || self.health_timeout_secs == 0 {
            return Err(anyhow!("self_update timeouts must be greater than 0"));
        }
        if [self.check_secs, self.max_wait_secs, self.retry_secs].contains(&0) {
            return Err(anyhow!(
                "self_update check_secs, max_wait_secs and retry_secs must be greater than 0"
            ));
        }
        Ok(())
    }
}

/// One attached repo's release builds: a local `<releases_dir>/<tag>/` is read first, then its GitHub release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSource {
    /// The attached repo whose branch head names the build.
    pub repo: String,
    /// GitHub `owner/repo` holding the releases; unset uses the repo's first GitHub mirror.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<String>,
    /// A local directory of `<tag>/<asset>` and `<tag>/SHA256SUMS`, read before GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub releases_dir: Option<PathBuf>,
}

impl ReleaseSource {
    fn drover() -> Self {
        Self {
            repo: "drover".into(),
            github: None,
            releases_dir: None,
        }
    }
}

/// `[service]`: the per-user jobs `drover timer install` writes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// The jobs' `PATH`; unset uses the binary's folder, `~/.cargo/bin`, Homebrew and the system folders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `drover serve --drive-secs` in the serve job; unset keeps serve's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_secs: Option<u64>,
}

impl ServiceConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `[push]`: without a `subject`, subscriptions are kept but nothing is sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushConfig {
    /// VAPID `sub` claim: `mailto:you@example.com` or an `https:` URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// How long the push service keeps an undelivered alert (default 86400).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    /// Native iOS alerts and Live Activities (`[push.apns]`), independent of `subject`.
    #[serde(default, skip_serializing_if = "ApnsConfig::is_unset")]
    pub apns: ApnsConfig,
}

/// `[push.apns]`: iOS pushes through a loopback relay, which alone holds Apple's `.p8` key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApnsConfig {
    /// Send pushes (default off). Needs the three settings below.
    #[serde(default)]
    pub enabled: bool,
    /// The relay's push URL, `http://` on a loopback host, used exactly as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// The iOS app's bundle id: the APNs topic, and the app name the relay knows drover by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    /// PEM P-256 private key that signs drover's relay requests, readable only by its owner. Never Apple's key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_identity_key_file: Option<PathBuf>,
}

impl ApnsConfig {
    fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> Result<()> {
        if let Some(url) = &self.relay_url {
            crate::local_http::check_relay_url(url)?;
        }
        if let Some(id) = &self.bundle_id {
            let ok = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
            if id.is_empty() || id.len() > 155 || !id.chars().all(ok) {
                return Err(anyhow!(
                    "push.apns.bundle_id must be a bundle id such as com.example.app"
                ));
            }
        }
        if self.enabled
            && (self.relay_url.is_none() || self.bundle_id.is_none() || self.app_identity_key_file.is_none())
        {
            return Err(anyhow!(
                "push.apns.enabled needs relay_url, bundle_id and app_identity_key_file"
            ));
        }
        Ok(())
    }
}

impl PushConfig {
    #[must_use]
    pub(crate) fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    #[must_use]
    pub(crate) fn active_subject(&self) -> Option<&str> {
        self.subject.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    #[must_use]
    pub(crate) fn ttl(&self) -> u64 {
        self.ttl_secs.unwrap_or(86_400)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteHostConfig {
    /// Explicit host check names that must pass before merging on host-CI repos (GitHub/Azure).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_checks: Vec<String>,
    /// Extra repo-relative CI/policy paths that require owner approval before merging on host-CI repos.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_ci_paths: Vec<String>,
    /// Authors whose PRs Drover may adopt on remote hosts (in addition to repo slug owner and agent).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_authors: Vec<String>,
    /// Have Drover leak-scan, push, and open PRs after impl/fix lanes finish (default: true on GitHub/Azure, false on Anvil/Forgejo).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drover_push: Option<bool>,
    /// Seconds to cache remote host GET/GraphQL reads before revalidating with `ETag` (default: 15).
    #[serde(default = "default_poll_ttl_secs")]
    pub poll_ttl_secs: u64,
    /// Per-request HTTP timeout in seconds when talking to this repo's host (default: 15).
    #[serde(default = "default_host_timeout_secs")]
    pub host_timeout_secs: u64,
}

/// Bundling small related issues into one issue and one PR.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleConfig {
    /// Let the scheduled `triage` job bundle 2 to 5 queued issues of one area by itself (default: off).
    #[serde(default)]
    pub auto_bundle: bool,
    /// Most changed lines a bundle's PR may have before it goes back to a fix round (default: 800; `0` disables).
    #[serde(default = "default_bundle_max_lines")]
    pub bundle_max_lines: usize,
    /// Finished PRs waiting for a check or review at which no new bundle is filed (default: 3; `0` disables).
    #[serde(default = "default_bundle_max_waiting")]
    pub bundle_max_waiting: usize,
    /// Words that keep an issue out of every bundle when its title or a label has them, such as `security`.
    #[serde(default = "default_bundle_never")]
    pub bundle_never: Vec<String>,
}

impl Default for BundleConfig {
    fn default() -> Self {
        Self {
            auto_bundle: false,
            bundle_max_lines: default_bundle_max_lines(),
            bundle_max_waiting: default_bundle_max_waiting(),
            bundle_never: default_bundle_never(),
        }
    }
}

fn default_bundle_max_lines() -> usize {
    800
}

fn default_bundle_max_waiting() -> usize {
    3
}

fn default_bundle_never() -> Vec<String> {
    [
        "security",
        "vulnerability",
        "cve",
        "secret",
        "secrets",
        "production",
        "prod",
        "deploy",
        "rollout",
        "design first",
        "plan first",
    ]
    .map(String::from)
    .to_vec()
}

impl Default for RemoteHostConfig {
    fn default() -> Self {
        Self {
            required_checks: Vec::new(),
            protected_ci_paths: Vec::new(),
            trusted_authors: Vec::new(),
            drover_push: None,
            poll_ttl_secs: default_poll_ttl_secs(),
            host_timeout_secs: default_host_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConfig {
    pub provider: ProviderKind,
    /// Repo name on Anvil, or `owner/repo` on GitHub / Forgejo.
    pub slug: String,
    /// API base URL (Anvil defaults to `http://127.0.0.1:7781`; Forgejo to `http://127.0.0.1:3300`).
    #[serde(default)]
    pub api_url: Option<String>,
    /// Public/tailnet web URL for links in the UI.
    #[serde(default)]
    pub web_url: Option<String>,
    /// Path to a 0600 file containing API token (if needed by Forgejo/GitHub).
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Git clone/push URL (Anvil defaults to `~/forge/<repo>.git`).
    #[serde(default)]
    pub clone_url: Option<String>,
    /// Target integration branch (default: `staging`).
    #[serde(default = "default_integration")]
    pub integration: String,
    /// Explicit check command (otherwise auto-detects `.gatekeeper/run` or `.gatekeeper/config.toml`).
    #[serde(default)]
    pub check_cmd: Option<String>,
    /// Command that resolves and stages conflicted generated files when Drover merges `integration` into a PR. Unset sends every conflict to a fix lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve_cmd: Option<String>,
    /// Seconds one `resolve_cmd` run may take before it counts as failed (default: 300).
    #[serde(default = "default_resolve_timeout_secs")]
    pub resolve_timeout_secs: u64,
    /// Where this repo's PR check runs, first choice first: `local`, `runners` (`docs/configuration.md`). Empty is `["local"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_runners: Vec<RunnerName>,
    /// Max concurrent in-flight issues (default: 4).
    #[serde(default = "default_cap")]
    pub max_in_flight: usize,
    /// Max fix rounds before escalating to an owner ask (default: 3).
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u32,
    /// Seconds a live lane may go without new output before drover nudges it once, then closes and respawns it (at most `max_rounds` times before an owner ask). `0` disables (default: 1200).
    #[serde(default = "default_stall_timeout_secs")]
    pub stall_timeout_secs: u64,
    /// This repo's own `stuck_lane_secs`; unset uses the fleet's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck_lane_secs: Option<u64>,
    /// Wall-clock seconds a spike lane may run before drover tells it to wrap up (default: 7200, 2h). `queue add --spike --spike-timebox <dur>` overrides it for one spike.
    #[serde(default = "default_spike_timebox_secs")]
    pub spike_timebox_secs: u64,
    /// Seconds a spike lane gets after its wrap-up prompt before drover closes it and writes the note itself (default: 600).
    #[serde(default = "default_spike_grace_secs")]
    pub spike_grace_secs: u64,
    /// Opt-in repeated-failure recovery mode (#3392).
    #[serde(default = "default_true")]
    pub auto_recovery: bool,
    /// Pause scheduling new work for this repo.
    #[serde(default)]
    pub paused: bool,
    /// Before a review lane, merge `origin/<integration>` into a PR branch that is behind it (default: on).
    #[serde(default = "default_true")]
    pub update_before_review: bool,
    /// Hold review for shared files unless Git proves the earlier and later heads merge cleanly (default: on).
    #[serde(default = "default_true")]
    pub serialize_overlaps: bool,
    /// Mark repo builds as heavy: its impl/fix lanes and check runs share the global `max_heavy_in_flight` slots.
    #[serde(default)]
    pub heavy: bool,
    #[serde(skip)]
    pub command_pool: Option<crate::heavy::commands::Pool>,
    #[serde(default = "default_fast_path_max_files")]
    pub fast_path_max_files: usize,
    /// Max consecutive times fast-path PRs may jump ahead of a waiting higher-position item in a `heavy` repo before strict position order takes over (default: 2; `0` disables fast-path jumping).
    #[serde(default = "default_fast_path_max_bypasses")]
    pub fast_path_max_bypasses: u32,
    /// Prioritize ready PRs and share build opportunities with eligible new work in heavy repos.
    #[serde(default)]
    pub finish_prs_first: bool,
    /// Named serial locks (repos sharing a lock do not spawn conflicting lanes concurrently).
    #[serde(default)]
    pub serial: Vec<String>,
    /// Enabled workflow roles (defaults to `["impl", "rev"]`; can include `design`, `architect`, `verify`). Pre-impl stages (`design`, `architect`) run in the order they are listed here.
    #[serde(default = "default_roles")]
    pub roles: Vec<String>,
    /// Pause after each finished `design` / `architect` stage on an owner approval ask (with any `docs/design/*.png` mockups attached) before the next stage or impl starts. Repos without pre-impl stages never pause.
    #[serde(default = "default_true")]
    pub approve_pre_impl: bool,
    /// Issue labels that opt an issue into a pre-impl stage, per role (e.g. `design = ["needs-design"]`). A role without an entry matches a label equal to its own name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_labels: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub host_tools_skip: Vec<String>,
    /// External git mirrors to push (with leak check) after merges.
    #[serde(default)]
    pub mirror: Vec<MirrorConfig>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub batch_mirrors: bool,
    /// Most reviewed PRs checked and landed together. Unset or `1` checks and lands each PR alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_max: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound_ci: Option<crate::config::outbound::Route>,
    #[serde(default)]
    pub local_nightly: bool,
    #[serde(default)]
    pub nightly_cmd: Option<String>,
    #[serde(default = "default_flaky_retries")]
    pub ci_flaky_retries: u32,
    /// Fix lanes of a Gatekeeper repo rerun the failed gates, the core gates and related tests, not the full check (default: off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub light_fix_checks: bool,
    #[serde(default)]
    pub job: BTreeMap<String, ScheduledJobConfig>,
    /// Max scheduled job lanes running at once for this repo (default: 1). Due jobs past the cap wait their turn.
    #[serde(default = "default_max_job_lanes")]
    pub max_job_lanes: usize,
    /// The most one ratchet measure run may take, in minutes (a metric's `budget_secs` is capped by it).
    #[serde(default = "default_ratchet_measure_max_minutes")]
    pub ratchet_measure_max_minutes: u64,
    /// The most all of one PR check's ratchet measure runs may take together, in minutes; past it the part fails.
    #[serde(default = "default_ratchet_check_max_minutes")]
    pub ratchet_check_max_minutes: u64,
    /// Default ACP agent for impl/fix lanes (e.g. `claude`, `codex`, or `antigravity-acp`).
    #[serde(default = "default_agent")]
    pub agent: String,
    /// Optional model override for impl/fix lanes.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional reasoning effort for impl/fix lanes (e.g. `low`, `medium`, `high`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    /// Optional agent/model/effort override for review lanes.
    #[serde(default)]
    pub review_agent: Option<String>,
    #[serde(default)]
    pub review_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_effort: Option<String>,
    /// Names that must never appear in this repo's public output (client and employer names). Given to check runs and lanes as `$DROVER_PRIVATE_NAMES` (one per line), scrubbed from stored check and lane logs, never shown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_names: Vec<String>,
    /// Extra variables for this repo's check runs and lanes (`[repo.<name>.env]`). Never shown.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// MCP servers each lane gets, by name from the worktree's `.mcp.json`. Lanes get only these, never the user's global MCP servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<String>,
    /// Secret Anvil signs this repo's webhook deliveries with (`X-Anvil-Signature-256`); unset accepts unsigned deliveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_secret: Option<String>,
    /// Extra draft PR authors eligible for automatic adoption on first `impl` spawn (in addition to the repo slug owner and configured `agent`). Unset uses the default known-agent list; `[]` disables extra draft authors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_adopt_draft_authors: Option<Vec<String>>,
    /// Remote host CI, quarantine, push, and polling settings (flattened into `[repo.<name>]`).
    #[serde(flatten, default)]
    pub remote: RemoteHostConfig,
    /// Issue bundling settings (flattened into `[repo.<name>]`).
    #[serde(flatten, default)]
    pub bundle: BundleConfig,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Anvil,
            slug: String::new(),
            api_url: None,
            web_url: None,
            token_file: None,
            clone_url: None,
            integration: default_integration(),
            check_cmd: None,
            resolve_cmd: None,
            resolve_timeout_secs: default_resolve_timeout_secs(),
            check_runners: Vec::new(),
            max_in_flight: default_cap(),
            max_rounds: default_max_rounds(),
            stall_timeout_secs: default_stall_timeout_secs(),
            stuck_lane_secs: None,
            spike_timebox_secs: default_spike_timebox_secs(),
            spike_grace_secs: default_spike_grace_secs(),
            auto_recovery: true,
            paused: false,
            update_before_review: true,
            serialize_overlaps: true,
            heavy: false,
            command_pool: None,
            fast_path_max_files: default_fast_path_max_files(),
            fast_path_max_bypasses: default_fast_path_max_bypasses(),
            finish_prs_first: false,
            serial: Vec::new(),
            roles: default_roles(),
            approve_pre_impl: true,
            role_labels: BTreeMap::new(),
            host_tools_skip: Vec::new(),
            mirror: Vec::new(),
            batch_mirrors: false,
            batch_max: None,
            outbound_ci: None,
            local_nightly: false,
            nightly_cmd: None,
            ci_flaky_retries: default_flaky_retries(),
            light_fix_checks: false,
            job: BTreeMap::new(),
            max_job_lanes: default_max_job_lanes(),
            ratchet_measure_max_minutes: default_ratchet_measure_max_minutes(),
            ratchet_check_max_minutes: default_ratchet_check_max_minutes(),
            agent: default_agent(),
            model: None,
            effort: None,
            account: None,
            review_agent: None,
            review_model: None,
            review_effort: None,
            private_names: Vec::new(),
            env: BTreeMap::new(),
            mcp: Vec::new(),
            hook_secret: None,
            auto_adopt_draft_authors: None,
            remote: RemoteHostConfig::default(),
            bundle: BundleConfig::default(),
        }
    }
}

fn default_poll_ttl_secs() -> u64 {
    15
}

fn default_host_timeout_secs() -> u64 {
    15
}

impl RepoConfig {
    pub(crate) fn role_enabled(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r.eq_ignore_ascii_case(role))
    }

    pub(crate) fn batch_limit(&self) -> Option<usize> {
        let local_first = self.check_runners.first().is_none_or(|n| *n == RunnerName::Local);
        self.batch_max
            .filter(|n| *n > 1 && self.serial.is_empty() && local_first)
    }

    pub(crate) fn prefer_open_prs(&self) -> bool {
        self.heavy && self.finish_prs_first && self.fast_path_max_bypasses > 0
    }

    #[must_use]
    pub(crate) fn uses_host_ci(&self) -> bool {
        self.provider.uses_host_ci()
    }

    #[must_use]
    pub(crate) fn drover_pushes(&self) -> bool {
        self.remote
            .drover_push
            .unwrap_or_else(|| self.provider.drover_pushes_by_default())
    }

    fn azure_repo_url(&self) -> String {
        let base = self
            .api_url
            .as_deref()
            .unwrap_or("https://dev.azure.com")
            .trim_end_matches('/');
        let parts: Vec<&str> = self.slug.split('/').filter(|s| !s.is_empty()).collect();
        match parts.as_slice() {
            [org, proj, repo] => format!("{base}/{org}/{proj}/_git/{repo}"),
            [org, proj] => format!("{base}/{org}/{proj}/_git/{proj}"),
            _ => format!("{base}/{}", self.slug),
        }
    }

    #[must_use]
    pub fn web_base(&self) -> String {
        if let Some(u) = &self.web_url {
            return format!("{}/{}", u.trim_end_matches('/'), self.slug);
        }
        match self.provider {
            ProviderKind::Github => format!("https://github.com/{}", self.slug),
            ProviderKind::Azure => self.azure_repo_url(),
            ProviderKind::Anvil => {
                let base = self
                    .api_url
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:7781")
                    .trim_end_matches('/');
                let repo = self.slug.rsplit('/').next().unwrap_or(&self.slug);
                format!("{base}/api/v1/repos/{repo}")
            }
            ProviderKind::Forgejo => {
                let base = self
                    .api_url
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:3300")
                    .trim_end_matches('/');
                format!("{base}/{}", self.slug)
            }
        }
    }

    #[must_use]
    pub fn resolved_clone_url(&self) -> String {
        if let Some(u) = &self.clone_url {
            return u.clone();
        }
        match self.provider {
            ProviderKind::Github => format!("https://github.com/{}.git", self.slug),
            ProviderKind::Azure => self.azure_repo_url(),
            ProviderKind::Anvil => {
                let repo = self.slug.rsplit('/').next().unwrap_or(&self.slug);
                home_dir()
                    .join("forge")
                    .join(format!("{repo}.git"))
                    .display()
                    .to_string()
            }
            ProviderKind::Forgejo => {
                let base = self
                    .api_url
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:3300")
                    .trim_end_matches('/');
                format!("{base}/{}.git", self.slug)
            }
        }
    }

    #[must_use]
    pub(crate) fn private_names_env(&self) -> String {
        self.private_names
            .iter()
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[must_use]
    pub(crate) fn lane_env(&self) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        let names = self.private_names_env();
        if !names.is_empty() {
            env.insert(PRIVATE_NAMES_ENV.to_string(), names);
        }
        env
    }

    #[must_use]
    pub(crate) fn scrub(&self, text: &str) -> String {
        scrub_names(text, &self.private_names)
    }

    #[must_use]
    pub(crate) fn holds_private_name(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        let edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
        self.private_names
            .iter()
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty())
            .any(|name| {
                text.match_indices(&name).any(|(at, hit)| {
                    let (before, rest) = text.split_at(at);
                    let after = rest.strip_prefix(hit).unwrap_or_default();
                    edge(before.chars().next_back()) && edge(after.chars().next())
                })
            })
    }

    pub fn load_token(&self) -> Result<Option<String>> {
        self.token_file
            .as_deref()
            .map(|file| read_private_file("token_file", file))
            .transpose()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            state_db: default_state_db(),
            work_dir: default_work_dir(),
            shed_socket: default_shed_socket(),
            bind: default_bind(),
            max_heavy_in_flight: None,
            heavy_commands: false,
            heavy_shells: Vec::new(),
            heavy_bypass: Vec::new(),
            max_heavy: None,
            max_heavy_checks: None,
            mirror_push_secs: default_mirror_push_secs(),
            mirror_watch_secs: default_mirror_watch_secs(),
            mirror_watch_timeout_secs: default_mirror_watch_timeout_secs(),
            mirror_upload_timeout_secs: default_mirror_upload_timeout_secs(),
            worktree_budget_gb: default_worktree_budget_gb(),
            min_free_disk_gb: None,
            derived_data_max_age_hours: default_derived_data_max_age_hours(),
            derived_data_dir: None,
            kick_debounce_ms: default_kick_debounce_ms(),
            drive_lock_wait_ms: default_drive_lock_wait_ms(),
            stuck_lane_secs: default_stuck_lane_secs(),
            backup: None,
            default_account: None,
            accounts: Vec::new(),
            policy_file: None,
            host_tools: Vec::new(),
            webhook: Vec::new(),
            push: PushConfig::default(),
            ui_dir: None,
            ui_sync_repo: None,
            self_update: SelfUpdateConfig::default(),
            service: ServiceConfig::default(),
            check_runner: BTreeMap::new(),
            cloud: CloudConfig::default(),
            repo: BTreeMap::new(),
        }
    }
}

impl Config {
    #[must_use]
    pub fn default_path() -> PathBuf {
        home_dir().join(".config/drover/drover.toml")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
        let parsed: Self = parse_without_values(&raw).with_context(|| format!("parsing config {}", path.display()))?;
        let mut cfg = parsed.checked()?;
        if cfg.heavy_commands {
            let path = std::path::absolute(path)?;
            crate::heavy::commands::configure(&mut cfg, Some(&path));
        }
        Ok(cfg)
    }

    pub(crate) fn checked(self) -> Result<Self> {
        let mut cfg = self;
        cfg.state_db = expand_tilde(&cfg.state_db);
        cfg.work_dir = expand_tilde(&cfg.work_dir);
        cfg.shed_socket = expand_tilde(&cfg.shed_socket);
        cfg.ui_dir = cfg.ui_dir.as_deref().map(expand_tilde);
        cfg.derived_data_dir = cfg.derived_data_dir.as_deref().map(expand_tilde);
        cfg.push.apns.app_identity_key_file = cfg.push.apns.app_identity_key_file.as_deref().map(expand_tilde);
        for src in std::iter::once(&mut cfg.self_update.drover).chain(cfg.self_update.ui.as_mut()) {
            src.releases_dir = src.releases_dir.as_deref().map(expand_tilde);
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.heavy_commands && !self.state_db.is_absolute() {
            return Err(anyhow!("heavy_commands requires an absolute state_db"));
        }
        if let Some(shell) = self.heavy_shells.iter().find(|s| !s.is_absolute()) {
            return Err(anyhow!("heavy_shells needs absolute paths, not `{}`", shell.display()));
        }
        if self.mirror_watch_timeout_secs == 0 {
            return Err(anyhow!("mirror_watch_timeout_secs must be greater than 0"));
        }
        if self.mirror_upload_timeout_secs == 0 {
            return Err(anyhow!("mirror_upload_timeout_secs must be greater than 0"));
        }
        for (at, hook) in self.webhook.iter().enumerate() {
            hook.validate().with_context(|| format!("webhook {}", at + 1))?;
        }
        self.push.apns.validate()?;
        crate::config::runners::validate(self)?;
        crate::config::cloud::validate(self)?;
        let mut seen_job_lanes: BTreeMap<String, (&str, &str)> = BTreeMap::new();
        for (name, r) in &self.repo {
            for m in &r.mirror {
                m.validate(name)?;
                m.validate_intake(name, r)?;
            }
            if r.batch_mirrors && (self.mirror_push_secs == 0 || r.provider != ProviderKind::Anvil) {
                anyhow::bail!("batched mirrors require Anvil and a periodic mirror worker");
            }
            if r.batch_mirrors && !std::path::Path::new(&r.resolved_clone_url()).is_absolute() {
                anyhow::bail!("batched mirrors require a local bare clone path");
            }
            if r.outbound_ci.as_ref().is_some_and(|o| o.enabled && o.linux.is_some()) && !self.state_db.is_absolute() {
                anyhow::bail!("Linux dispatch budgets require a persistent, absolute state_db");
            }
            if let Some(route) = &r.outbound_ci {
                route.validate(r)?;
            }
            if r.batch_max == Some(0) {
                anyhow::bail!("repo.{name}.batch_max must be at least 1 (1 or unset turns batching off)");
            }
            if r.resolve_cmd.as_ref().is_some_and(|cmd| cmd.trim().is_empty()) {
                anyhow::bail!("repo.{name}.resolve_cmd is empty; remove it to send conflicts to a fix lane");
            }
            if r.resolve_timeout_secs == 0 {
                anyhow::bail!("repo.{name}.resolve_timeout_secs must be greater than 0");
            }
            validate_repo_jobs(name, r, &mut seen_job_lanes)?;
        }
        if let Some(r) = &self.ui_sync_repo {
            self.repo(r).with_context(|| "ui_sync_repo")?;
            if self.ui_dir.is_none() {
                return Err(anyhow!("ui_sync_repo `{r}` needs ui_dir"));
            }
        }
        self.self_update.validate()
    }

    #[must_use]
    pub(crate) fn mirror_watch_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.mirror_watch_timeout_secs.max(1))
    }

    #[must_use]
    pub(crate) fn mirror_upload_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.mirror_upload_timeout_secs.max(1))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let _guard = crate::config_file::lock(path)?;
        crate::config_file::write(path, &toml::to_string_pretty(self)?)
    }

    /// Change the config file at `path`, or a new one, while no other Drover process can write it.
    pub fn edit(path: &Path, change: impl FnOnce(&mut Self)) -> Result<()> {
        let _guard = crate::config_file::lock(path)?;
        let mut cfg = if path.exists() {
            Self::load(path)?
        } else {
            Self::default()
        };
        change(&mut cfg);
        crate::config_file::write(path, &toml::to_string_pretty(&cfg)?)
    }

    pub(crate) fn target_repos(&self, repo: Option<&str>) -> Result<Vec<String>> {
        match repo {
            Some(r) => self.repo(r).map(|_| vec![r.to_string()]),
            None => Ok(self.repo.keys().cloned().collect()),
        }
    }

    pub fn repo(&self, name: &str) -> Result<&RepoConfig> {
        self.repo.get(name).ok_or_else(|| anyhow!("unknown repo `{name}`"))
    }

    pub(crate) fn scrub_all(&self, text: &str) -> String {
        let mut names: Vec<String> = self.repo.values().flat_map(|r| r.private_names.clone()).collect();
        names.sort_by_key(|n| std::cmp::Reverse(n.trim().len()));
        scrub_names(text, &names)
    }

    pub(crate) fn stuck_lane_limit(&self, repo: &str) -> Option<i64> {
        let own = self.repo.get(repo).and_then(|r| r.stuck_lane_secs);
        let secs = own.unwrap_or(self.stuck_lane_secs);
        (secs > 0).then(|| i64::try_from(secs).unwrap_or(i64::MAX))
    }

    /// Whether heavy commands take the slots: `heavy_commands` is on and no shell bypasses the wrappers.
    #[must_use]
    pub fn command_mode(&self) -> bool {
        self.heavy_commands && self.heavy_bypass.is_empty()
    }

    #[must_use]
    pub(crate) fn heavy_cap(&self) -> usize {
        self.max_heavy_in_flight.or(self.max_heavy).unwrap_or_else(|| {
            if self.command_mode() {
                4
            } else {
                default_max_heavy()
            }
        })
    }

    #[must_use]
    pub(crate) fn heavy_check_cap(&self) -> usize {
        if self.command_mode() || self.heavy_cap() == 0 {
            0
        } else {
            self.max_heavy_checks.unwrap_or_else(default_max_heavy_checks)
        }
    }
}

fn validate_repo_jobs<'a>(
    name: &'a str,
    r: &'a RepoConfig,
    seen_job_lanes: &mut BTreeMap<String, (&'a str, &'a str)>,
) -> Result<()> {
    let mut seen_worktree_dirs: BTreeMap<String, &str> = BTreeMap::new();
    for builtin in crate::jobs::builtin_job_names() {
        seen_worktree_dirs.insert(crate::jobs::job_worktree_dir(builtin).to_ascii_lowercase(), builtin);
        let lane = crate::jobs::job_lane_name(name, builtin);
        if let Some((prev_repo, prev_job)) = seen_job_lanes.insert(lane.clone(), (name, builtin)) {
            return Err(anyhow!(
                "jobs `{prev_repo}/{prev_job}` and `{name}/{builtin}` collide on lane name `{lane}`; rename one of them"
            ));
        }
    }
    for (jname, jcfg) in &r.job {
        if jname.trim().is_empty() {
            return Err(anyhow!("repo `{name}`: job name cannot be empty"));
        }
        if jname == "prune" || jcfg.kind.eq_ignore_ascii_case("prune") {
            return Err(anyhow!(
                "repo `{name}`: job `prune` was retired and absorbed into the built-in `shrink` ratchet job; \
                 configure `[repo.{name}.job.shrink]` (or remove `[repo.{name}.job.{jname}]`) instead"
            ));
        }
        if jname == crate::jobs::NIGHTLY_JOB_NAME {
            return Err(anyhow!(
                "repo `{name}`: `[repo.{name}.job.nightly]` conflicts with the built-in `nightly` job; \
                 configure `local_nightly` / `nightly_cmd` on `[repo.{name}]` or rename the custom job"
            ));
        }
        if crate::jobs::is_reserved_event_job_name(jname) {
            return Err(anyhow!(
                "repo `{name}`: `[repo.{name}.job.{jname}]` is reserved because `job-{jname}` is an internal drover event; rename the custom job"
            ));
        }
        if crate::jobs::is_builtin_non_ratchet_job(jname) && jcfg.ratchet {
            return Err(anyhow!(
                "repo `{name}`: `[repo.{name}.job.{jname}]` cannot set `ratchet = true` because `{jname}` is a built-in non-ratchet job"
            ));
        }
        if crate::jobs::is_builtin(jname) && jcfg.cmd.as_deref().is_some_and(|c| !c.trim().is_empty()) {
            let ratchet_dir = crate::needs::path(crate::needs::Need::RatchetDir);
            return Err(anyhow!(
                "repo `{name}`: `[repo.{name}.job.{jname}]` cannot set `cmd` because `{jname}` is a built-in ratchet job; rename the custom job or move its measurement into `{ratchet_dir}/{jname}.toml`"
            ));
        }
        if !crate::jobs::is_builtin_job(jname) {
            let dir = crate::jobs::job_worktree_dir(jname);
            let key = dir.to_ascii_lowercase();
            if let Some(prev) = seen_worktree_dirs.insert(key, jname.as_str()) {
                return Err(anyhow!(
                    "repo `{name}`: jobs `{prev}` and `{jname}` collide on worktree directory `{dir}`; rename one of them"
                ));
            }
            let lane = crate::jobs::job_lane_name(name, jname);
            if let Some((prev_repo, prev_job)) = seen_job_lanes.insert(lane.clone(), (name, jname.as_str())) {
                return Err(anyhow!(
                    "jobs `{prev_repo}/{prev_job}` and `{name}/{jname}` collide on lane name `{lane}`; rename one of them"
                ));
            }
        }
    }
    Ok(())
}

pub(crate) const PRIVATE_NAMES_ENV: &str = "DROVER_PRIVATE_NAMES";

#[must_use]
pub(crate) fn scrub_names(text: &str, names: &[String]) -> String {
    let mut out = text.to_string();
    for name in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        out = replace_ascii_ci(&out, name, "***");
    }
    out
}

fn replace_ascii_ci(hay: &str, needle: &str, with: &str) -> String {
    let (lower_hay, lower_needle) = (hay.to_ascii_lowercase(), needle.to_ascii_lowercase());
    let mut out = String::with_capacity(hay.len());
    let mut last = 0;
    for (idx, m) in lower_hay.match_indices(&lower_needle) {
        if let Some(kept) = hay.get(last..idx) {
            out.push_str(kept);
        }
        out.push_str(with);
        last = idx + m.len();
    }
    if let Some(rest) = hay.get(last..) {
        out.push_str(rest);
    }
    out
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

#[must_use]
pub fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        home_dir().join(rest)
    } else if s == "~" {
        home_dir()
    } else {
        p.to_path_buf()
    }
}

fn default_state_db() -> PathBuf {
    home_dir().join(".local/state/drover/drover.db")
}

fn default_work_dir() -> PathBuf {
    home_dir().join(".local/share/drover-work")
}

fn default_shed_socket() -> PathBuf {
    if cfg!(target_os = "macos") {
        home_dir().join("Library/Caches/shed/shed.sock")
    } else {
        PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into())).join("shed.sock")
    }
}

fn default_bind() -> String {
    "127.0.0.1:7780".into()
}

fn default_integration() -> String {
    "staging".into()
}

fn default_main() -> String {
    "main".into()
}

fn default_cap() -> usize {
    4
}

fn default_ratchet_measure_max_minutes() -> u64 {
    30
}

fn default_ratchet_check_max_minutes() -> u64 {
    60
}

fn default_max_job_lanes() -> usize {
    1
}

fn default_max_heavy() -> usize {
    2
}

fn default_max_heavy_checks() -> usize {
    1
}

fn default_fast_path_max_files() -> usize {
    8
}

fn default_fast_path_max_bypasses() -> u32 {
    2
}

fn default_max_rounds() -> u32 {
    3
}

pub(crate) const DEFAULT_STALL_TIMEOUT_SECS: u64 = 1200;

fn default_stuck_lane_secs() -> u64 {
    28_800
}

fn default_stall_timeout_secs() -> u64 {
    DEFAULT_STALL_TIMEOUT_SECS
}

fn default_spike_timebox_secs() -> u64 {
    7200
}

fn default_spike_grace_secs() -> u64 {
    600
}

fn default_true() -> bool {
    true
}

fn default_roles() -> Vec<String> {
    vec!["impl".into(), "rev".into()]
}

fn default_agent() -> String {
    "claude".into()
}

fn default_issue_intake_max_asks() -> usize {
    5
}

fn default_mirror_push_secs() -> u64 {
    3600
}

fn default_mirror_watch_secs() -> u64 {
    900
}

fn default_mirror_watch_timeout_secs() -> u64 {
    120
}

fn default_mirror_upload_timeout_secs() -> u64 {
    1800
}

fn default_health_timeout_secs() -> u64 {
    30
}

fn default_worktree_budget_gb() -> u64 {
    120
}

fn default_derived_data_max_age_hours() -> u64 {
    24
}

fn default_kick_debounce_ms() -> u64 {
    500
}

fn default_update_check_secs() -> u64 {
    300
}

fn default_update_max_wait_secs() -> u64 {
    7200
}

fn default_update_retry_secs() -> u64 {
    3600
}

fn default_drive_lock_wait_ms() -> u64 {
    30_000
}

fn default_resolve_timeout_secs() -> u64 {
    300
}

fn default_sync_interval() -> String {
    "1m".into()
}

fn default_job_kind() -> String {
    "command".into()
}

impl ScheduledJobConfig {
    /// Interval between runs in seconds: `interval_secs`, else 86400 (daily).
    #[must_use]
    pub fn interval(&self) -> u64 {
        self.interval_secs.unwrap_or(86_400)
    }

    #[must_use]
    pub(crate) fn close_gone(&self) -> bool {
        self.close_gone.unwrap_or(false)
    }
}

fn default_flaky_retries() -> u32 {
    1
}
