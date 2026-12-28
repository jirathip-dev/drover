use super::{configured_providers_of, DroverService};
use crate::config::Config;
use crate::drive::machines::end_choices;
use crate::model::RepoStatus;
use crate::serving::{self, Found, PauseCall};
use crate::{check_runner, config_file, lockfile};
use anyhow::{anyhow, ensure, Result};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const LEASE_WAIT: Duration = Duration::from_secs(2);
const CONFIRM_WAIT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct RunnerSettings {
    told: Mutex<Option<String>>,
    settled: Mutex<Option<Arc<Config>>>,
}

impl DroverService {
    /// Pause or resume a repo. When another process serves this config, that server makes the change and the call fails unless it confirms.
    pub fn set_repo_paused(&self, repo_name: &str, paused: bool, actor: &str) -> Result<RepoStatus> {
        let idle = match self.config_path.as_deref().filter(|_| !self.is_serving()) {
            Some(config) => match serving::find(config, LEASE_WAIT)? {
                Found::Idle(guard) => Some(guard),
                Found::Server(addr) => {
                    let call = PauseCall {
                        config,
                        repo: repo_name,
                        paused,
                        actor,
                    };
                    let status = serving::ask_to_pause(addr, &call, CONFIRM_WAIT)?;
                    drop(self.follow_config_file());
                    return Ok(status);
                }
            },
            None => None,
        };
        self.apply_pause(repo_name, paused)?;
        drop(idle);
        self.append_event(
            repo_name,
            None,
            if paused { "repo-paused" } else { "repo-resumed" },
            actor,
            &serde_json::json!({ "paused": paused }),
        )?;
        self.invalidate_open_prs_cache(repo_name);
        if paused {
            self.harvest_paused(Some(repo_name), actor);
        }
        let snap = self.status()?;
        snap.repos
            .iter()
            .find(|r| r.name == repo_name)
            .cloned()
            .ok_or_else(|| anyhow!("repo `{repo_name}` missing after update"))
    }

    fn apply_pause(&self, repo_name: &str, paused: bool) -> Result<()> {
        self.read_cfg()?.repo(repo_name)?;
        let _saved = self
            .config_path
            .as_deref()
            .map(|path| config_file::set_paused(path, repo_name, paused))
            .transpose()
            .map_err(|err| anyhow!("nothing was changed: {err:#}"))?;
        let mut guard = self.config.write().map_err(|_| anyhow!("config lock poisoned"))?;
        let mut next = (*guard.config).clone();
        if let Some(rcfg) = next.repo.get_mut(repo_name) {
            rcfg.paused = paused;
        }
        guard.configured_providers = configured_providers_of(&next);
        guard.config = Arc::new(next);
        guard.gen = guard.gen.wrapping_add(1);
        Ok(())
    }

    fn is_serving(&self) -> bool {
        self.lease.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    /// Refuse a change meant for the server of another config file.
    pub fn check_serves(&self, config: &str) -> Result<()> {
        let own = self.config_path.as_deref().map(serving::config_id).transpose()?;
        ensure!(
            self.is_serving() && own.as_deref() == Some(config),
            "this server does not serve {config}"
        );
        Ok(())
    }

    /// Tell other processes that this one serves its config at `addr`. Returns `false` while another server holds that place; this one takes it when that server ends.
    pub fn announce_server(self: &Arc<Self>, addr: SocketAddr) -> Result<bool> {
        let Some(path) = self.config_path.as_deref() else {
            return Ok(true);
        };
        let file = serving::open(path)?;
        if lockfile::lock_within(&file, LEASE_WAIT)? {
            self.hold_lease(lockfile::LockGuard::new(file), addr)?;
            return Ok(true);
        }
        let svc = Arc::clone(self);
        std::thread::spawn(move || {
            if file.lock().is_ok() {
                drop(svc.hold_lease(lockfile::LockGuard::new(file), addr));
            }
        });
        Ok(false)
    }

    fn hold_lease(&self, lease: lockfile::LockGuard, addr: SocketAddr) -> Result<()> {
        drop(self.follow_config_file());
        let mut held = self.lease.lock().unwrap_or_else(PoisonError::into_inner);
        serving::note_address(&lease, addr)?;
        *held = Some(lease);
        Ok(())
    }

    /// Take over what may change in the config file without a restart: `paused` and the check runners. Returns the repos whose check runners changed.
    pub fn follow_config_file(&self) -> Result<Vec<String>> {
        self.settle_choices()?;
        let Some(path) = self.config_path.as_deref() else {
            return Ok(Vec::new());
        };
        if check_runner::adopt(&*self.read_cfg()?, path)?.is_none() {
            return Ok(Vec::new());
        }
        let mut guard = self.config.write().map_err(|_| anyhow!("config lock poisoned"))?;
        let Some(found) = check_runner::adopt(&guard.config, path)? else {
            return Ok(Vec::new());
        };
        guard.config = Arc::new(found.config);
        guard.gen = guard.gen.wrapping_add(1);
        drop(guard);
        for repo in &found.paused {
            self.invalidate_open_prs_cache(repo);
        }
        self.settle_choices()?;
        Ok(found.runners)
    }

    fn settle_choices(&self) -> Result<()> {
        let mut settled = self.runners.settled.lock().unwrap_or_else(PoisonError::into_inner);
        let cfg = self.read_cfg()?;
        if !settled.as_ref().is_some_and(|done| Arc::ptr_eq(done, &cfg)) {
            self.with_store(|s| end_choices(s, &cfg))?;
            *settled = Some(cfg);
        }
        Ok(())
    }

    pub(super) fn reload_config_file(&self, actor: &str) -> Result<()> {
        let (kind, repos, data) = match self.follow_config_file() {
            Ok(changed) => {
                *self.runners.told.lock().unwrap_or_else(PoisonError::into_inner) = None;
                ("check-runners", changed, serde_json::json!({}))
            }
            Err(err) => {
                let error = format!("{err:#}");
                let mut told = self.runners.told.lock().unwrap_or_else(PoisonError::into_inner);
                if told.as_ref() == Some(&error) {
                    return Ok(());
                }
                *told = Some(error.clone());
                let repos = self.read_cfg()?.repo.keys().cloned().collect();
                ("check-runners-invalid", repos, serde_json::json!({ "error": error }))
            }
        };
        for name in repos {
            self.append_event(&name, None, kind, actor, &data)?;
        }
        Ok(())
    }
}
