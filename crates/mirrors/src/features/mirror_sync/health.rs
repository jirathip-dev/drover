use crate::config::{ProviderKind, RepoConfig};
use crate::db::Store;
use crate::git::resolve_mirror_branches;
use crate::records::mirror::{mirror_address, public_remote, PushReason};
use crate::records::needs_you::PushFailure;
use anyhow::Result;

const FAILED_PUSHES: usize = 3;
const ASK_AFTER_SECS: i64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorState {
    Fine,
    Retrying,
    Failing { since: i64, leak: bool },
    Unknown { pushes: usize },
}

/// How the pushes of one branch to one mirror go.
#[derive(Debug, Clone)]
pub struct MirrorHealth {
    /// The same for every address of the same place.
    pub id: String,
    pub branch: String,
    pub host: String,
    pub state: MirrorState,
    /// Why the last push failed, or that the leak scan refused one since the last success.
    pub reason: Option<PushReason>,
    pub(super) refused: Option<String>,
    pub(super) failures: usize,
    pub(super) address: String,
    failed_at: i64,
}

impl MirrorHealth {
    pub(super) fn is_leak(&self) -> bool {
        matches!(self.state, MirrorState::Failing { leak: true, .. })
    }

    pub(super) fn needs_owner(&self) -> bool {
        matches!(self.state, MirrorState::Failing { since, leak }
            if leak || self.failed_at.saturating_sub(since) >= ASK_AFTER_SECS)
    }
}

fn judge(streak: &[PushFailure], failed: &[&PushFailure]) -> MirrorState {
    let leak = streak.iter().any(PushFailure::is_leak_refusal);
    match failed.first() {
        Some(first) if leak || failed.len() >= FAILED_PUSHES => MirrorState::Failing { since: first.at, leak },
        _ if streak.is_empty() => MirrorState::Fine,
        _ if streak.len() >= FAILED_PUSHES => MirrorState::Unknown { pushes: streak.len() },
        _ => MirrorState::Retrying,
    }
}

/// The health of every configured mirror branch of `repo`, one entry for each address.
pub fn mirror_health(store: &Store, repo: &str, cfg: &RepoConfig) -> Result<Vec<MirrorHealth>> {
    let mut all = Vec::new();
    for mirror in cfg.mirror.iter().filter(|_| cfg.provider == ProviderKind::Anvil) {
        let place = public_remote(&mirror.remote_url);
        for branch in resolve_mirror_branches(cfg, &mirror.branch) {
            let streak = store.mirror_failures(repo, &mirror.remote_url, &branch)?;
            let confirmed = |f: &&PushFailure| f.is_leak_refusal() || !f.is_unconfirmed();
            let refusal = streak.iter().rfind(|f| f.is_leak_refusal());
            let failed: Vec<&PushFailure> = streak.iter().filter(confirmed).collect();
            all.push(MirrorHealth {
                id: format!("mirror:{repo}:{branch}:{place}"),
                host: place.split('/').next().unwrap_or_default().to_string(),
                state: judge(&streak, &failed),
                reason: refusal.or(streak.last()).map(|f| f.reason),
                refused: refusal.and_then(|f| f.sha.clone()),
                failures: failed.len(),
                address: mirror_address(&mirror.remote_url),
                failed_at: failed.last().map_or(0, |f| f.at),
                branch,
            });
        }
    }
    Ok(all)
}
