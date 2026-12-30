use super::{next_account, rotation_order, LaneAccounts};
use crate::account_limit::is_account_limit;
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::disk::scratch;
use crate::host::format_utc_timestamp;
use crate::model::{binding_window, AccountInfo, LaneInfo};
use crate::shed::{provider_of, spawn_recorded, LaneRunner, SpawnSpec, StillOpen};
use crate::worktree::manager::repo_wide;
use anyhow::Result;
use serde_json::json;

const WAIT: &str = "no account has room for ";

pub(crate) fn is_account_wait(waiting: &str) -> bool {
    waiting.starts_with(WAIT)
}

/// Starts lanes of one repo on an account that has room.
pub struct LaneStart<'a> {
    pub repo: &'a str,
    pub issue: Option<u64>,
    pub cfg: &'a RepoConfig,
    pub accounts: LaneAccounts<'a>,
    pub store: StoreAccess<'a>,
    pub lanes: &'a dyn LaneRunner,
    pub actor: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Room {
    On(Option<String>),
    Full(String),
}

#[derive(Debug)]
pub enum Spawned {
    Lane(Box<LaneInfo>),
    NoRoom(String),
}

fn as_of(now: u64, mut account: AccountInfo) -> AccountInfo {
    let listed = account.windows.len();
    account.windows.retain(|w| w.resets_at.is_none_or(|t| t > now));
    if account.windows.len() < listed {
        let top = binding_window(&account.windows).cloned();
        account.used_pct = top.as_ref().map(|w| w.used_pct);
        account.max_used_pct = account.used_pct;
        account.resets_at = top.and_then(|w| w.resets_at);
    }
    account
}

fn at_limit(account: &AccountInfo, now: u64) -> bool {
    let kept = AccountInfo {
        ending: false,
        ..account.clone()
    };
    kept.is_signed_in() && !kept.has_headroom(now)
}

fn limit_ends(account: &AccountInfo, now: u64) -> Option<i64> {
    let full = account.used_pct.max(account.max_used_pct).is_some_and(|p| p >= 100);
    let reset = account.resets_at.filter(|_| full);
    let end = account.limited_until.max(reset).filter(|t| *t > now)?;
    i64::try_from(end).ok()
}

fn wait(provider: &str, first_end: Option<i64>) -> String {
    let end = first_end.map_or_else(
        || "Shed does not say when the first limit ends".into(),
        |t| format!("the first limit ends {}", format_utc_timestamp(t)),
    );
    format!("{WAIT}{provider} lanes: {end}")
}

impl LaneStart<'_> {
    pub fn room(&self, agent: &str, lane: &str) -> Result<Room> {
        self.pick(agent, lane, &[])
    }

    fn pick(&self, agent: &str, lane: &str, refused: &[Option<String>]) -> Result<Room> {
        let provider = provider_of(agent);
        let current = repo_wide(self.accounts.for_spawn(self.store, agent, self.cfg.account.as_deref()))?;
        let was_refused = refused.contains(&current);
        let Ok(listed) = self.lanes.accounts(&provider) else {
            return Ok(if was_refused {
                Room::Full(wait(&provider, None))
            } else {
                Room::On(current)
            });
        };
        let now = u64::try_from(Store::now_ts()).unwrap_or(0);
        let mut listed: Vec<AccountInfo> = listed.into_iter().map(|a| as_of(now, a)).collect();
        for account in &mut listed {
            if refused.iter().flatten().any(|name| *name == account.name) {
                account.state = "at_limit".into();
            }
        }
        let row = listed.iter().find(|a| Some(&a.name) == current.as_ref());
        let has_room = row.is_none_or(|a| a.state == "unknown" || a.has_headroom(now));
        if has_room && !was_refused {
            return Ok(Room::On(current));
        }
        let order = rotation_order(self.accounts.rotation, &listed);
        if let Some(to) = next_account(&order, current.as_deref(), &listed, now) {
            repo_wide(self.rotate(agent, lane, current.as_deref(), &to))?;
            return Ok(Room::On(Some(to)));
        }
        let limited: Vec<&AccountInfo> = listed
            .iter()
            .filter(|a| order.contains(&a.name) || Some(&a.name) == current.as_ref())
            .filter(|a| at_limit(a, now))
            .collect();
        let usable = row.is_some_and(|a| a.is_signed_in() && !at_limit(a, now));
        if !was_refused && (usable || limited.is_empty()) {
            return Ok(Room::On(current));
        }
        let first_end = limited.iter().filter_map(|a| limit_ends(a, now)).min();
        Ok(Room::Full(wait(&provider, first_end)))
    }

    fn rotate(&self, agent: &str, lane: &str, from: Option<&str>, to: &str) -> Result<()> {
        let provider = provider_of(agent);
        let data = json!({"new_lane": lane, "provider": provider, "from": from, "to": to});
        self.store.with(|s| {
            s.in_immediate_tx(|s| {
                let now = self
                    .accounts
                    .for_spawn(StoreAccess::Direct(s), agent, self.cfg.account.as_deref())?;
                if now.as_deref() == from {
                    s.set_active_account(&provider, to)?;
                    s.append_event(self.repo, self.issue, "account-rotated", self.actor, &data)?;
                }
                Ok(())
            })
        })
    }

    /// Starts the lane, and on the next account if Shed says that the picked one is at its limit after all.
    pub fn spawn(&self, mut spec: SpawnSpec) -> Result<Spawned> {
        repo_wide(scratch::give(&mut spec))?;
        let mut refused = Vec::new();
        loop {
            match self.pick(&spec.agent, &spec.name, &refused)? {
                Room::On(account) => spec.account = account,
                Room::Full(why) => return Ok(Spawned::NoRoom(why)),
            }
            let of = (self.repo, Some(self.cfg));
            match spawn_recorded(self.lanes, self.store, of, self.issue, (&spec, None), self.actor) {
                Err(err)
                    if is_account_limit(&err)
                        && err.downcast_ref::<StillOpen>().is_none()
                        && !refused.contains(&spec.account) =>
                {
                    refused.push(spec.account.clone());
                }
                started => return started.map(|lane| Spawned::Lane(Box::new(lane))),
            }
        }
    }
}

#[cfg(test)]
mod tests;
