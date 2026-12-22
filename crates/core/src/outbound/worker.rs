use super::provider::{Cli, Remote, ResultState, Transport};
use super::{commit, Linux, Route};
use crate::config::{Config, RepoConfig};
use crate::db::outbound::{Delivery, MirrorTip};
use crate::db::Store;
use crate::host::anvil::AnvilHost;
use crate::ops::bare_branch_sha;
use crate::service::DroverService;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) trait Evidence {
    fn head(&self, cfg: &RepoConfig) -> Option<String>;
    fn checks(&self, cfg: &RepoConfig, sha: &str) -> Result<Value>;
}

struct Local;

impl Evidence for Local {
    fn head(&self, cfg: &RepoConfig) -> Option<String> {
        bare_branch_sha(cfg, &cfg.integration)
    }
    fn checks(&self, cfg: &RepoConfig, sha: &str) -> Result<Value> {
        AnvilHost::from_config(cfg)?.recorded_check(sha)
    }
}

pub(super) fn verified(checks: &Value, repo: &str, sha: &str, passed: bool) -> bool {
    let Some(list) = checks.as_array() else { return false };
    let mut matching = list
        .iter()
        .filter(|row| row.get("name") == Some(&json!("drover/checks")));
    let Some(row) = matching.next() else { return false };
    matching.next().is_none()
        && row.get("repo") == Some(&json!(repo))
        && row.get("sha") == Some(&json!(sha))
        && row.get("state") == Some(&json!(if passed { "pass" } else { "fail" }))
}

struct Worker<'a> {
    svc: &'a DroverService,
    config: &'a Arc<Config>,
    name: &'a str,
    cfg: &'a RepoConfig,
    local: &'a dyn Evidence,
    remote: Remote<'a>,
}

impl Worker<'_> {
    fn destination(&self, linux: Option<&Linux>) -> Result<String> {
        let route = self.remote.route;
        Ok(serde_json::to_string(&(
            route.provider,
            &route.project,
            &self.cfg.integration,
            &self.cfg.slug,
            linux.map(|l| &l.workflow),
        ))?)
    }

    fn mirrored(&self) -> Result<Option<String>> {
        let Some(head) = self.local.head(self.cfg).filter(|s| commit(s)) else {
            return Ok(None);
        };
        let tip = MirrorTip {
            repo: self.name,
            remote: self.remote.route.remote(self.cfg)?,
            branch: &self.cfg.integration,
            require_scan: true,
        };
        let receipt = self.svc.with_read_store(|s| s.last_mirror_tip(&tip, Store::now_ts()))?;
        Ok(receipt.filter(|s| s == &head))
    }

    /// Invalidate the push receipt after the forge confirmed a different tip, so the next sync repairs the mirror.
    fn drifted(&self, sha: &str) -> Result<()> {
        let url = self.remote.route.remote(self.cfg)?;
        self.svc.append_event(
            self.name,
            None,
            "mirror-drift",
            "daemon",
            &json!({"remote_url":url,"branch":self.cfg.integration,"sha":sha}),
        )?;
        anyhow::bail!("mirror is not at the expected commit")
    }

    fn current(&self, sha: &str) -> Result<bool> {
        Ok(Arc::ptr_eq(&self.svc.read_cfg()?, self.config) && self.mirrored()?.as_deref() == Some(sha))
    }

    fn observe(&self, linux: &Linux) -> Result<bool> {
        let Some((d, id)) = self.svc.with_read_store(|s| s.active_linux(self.name))? else {
            return Ok(false);
        };
        let id = id.context("Linux dispatch needs reconciliation")?;
        ensure!(
            d.destination == self.destination(Some(linux))? && commit(&d.sha),
            "unresolved dispatch on previous destination"
        );
        if let ResultState::Done(passed) = self.remote.observe(linux, &d.sha, id)? {
            let url = self.remote.log_url(id)?;
            self.svc.with_store(|s| s.finish_linux(&d, id, passed, &url))?;
        }
        Ok(true)
    }

    fn send(&self, d: &Delivery, linux: Option<&Linux>) -> Result<()> {
        let limit = linux.map_or(0, |l| l.daily_limit);
        if !self.svc.with_read_store(|s| s.can_send(d, Store::now_ts(), limit))? {
            return Ok(());
        }
        if !self.remote.at(&d.sha)? {
            return self.drifted(&d.sha);
        }
        if let Some(l) = linux {
            self.remote.preflight(l)?;
        }
        if let Some((_, passed)) = d.check {
            let checks = self.local.checks(self.cfg, &d.sha)?;
            ensure!(
                verified(&checks, &self.cfg.slug, &d.sha, passed),
                "no matching local check record"
            );
        }
        if !self.current(&d.sha)? || !self.svc.with_store(|s| s.reserve_delivery(d, Store::now_ts(), limit))? {
            return Ok(());
        }
        let (id, link) = match (d.check, linux) {
            (Some((_, passed)), None) => (self.remote.publish(&d.sha, passed)?, None),
            (None, Some(l)) => {
                let id = self.remote.dispatch(l, &d.sha)?;
                (id, Some(self.remote.log_url(id)?))
            }
            _ => anyhow::bail!("invalid outbound operation"),
        };
        self.svc.with_store(|s| s.acknowledge_delivery(d, id, link.as_deref()))
    }

    fn checks(&self, sha: &str) -> Result<()> {
        let Some(check) = self.svc.with_read_store(|s| s.checked_event(self.name, sha))? else {
            return Ok(());
        };
        let d = Delivery {
            repo: self.name.into(),
            destination: self.destination(None)?,
            sha: sha.into(),
            check: Some(check),
        };
        self.send(&d, None)
    }

    fn linux(&self, linux: &Linux) -> Result<()> {
        if self.observe(linux)? {
            return Ok(());
        }
        let Some(sha) = self.mirrored()? else { return Ok(()) };
        let d = Delivery {
            repo: self.name.into(),
            destination: self.destination(Some(linux))?,
            sha,
            check: None,
        };
        self.send(&d, Some(linux))
    }

    fn run(&self) -> Result<()> {
        let route = self.remote.route;
        let linux = route.linux.as_ref().map(|l| self.linux(l)).transpose();
        if route.publish_checks {
            if let Some(sha) = self.mirrored()? {
                self.checks(&sha)?;
            }
        }
        linux?;
        Ok(())
    }
}

impl DroverService {
    pub fn deliver_outbound_ci(&self) -> Result<()> {
        self.outbound_pass(&Local, &Cli)
    }

    pub(super) fn outbound_pass(&self, local: &dyn Evidence, transport: &dyn Transport) -> Result<()> {
        let (config, schedule) = self.scheduling_snapshot()?;
        let targets = schedule.outbound_ci.targets(&config, None, |cfg| {
            !cfg.paused && cfg.outbound_ci.as_ref().is_some_and(|r| r.enabled)
        })?;
        let mut failed = false;
        for name in targets {
            if self.with_read_store(|s| s.outbound_deferred(&name, Store::now_ts()))? {
                continue;
            }
            let cfg = config.repo(&name)?;
            let route: &Route = cfg.outbound_ci.as_ref().context("missing outbound route")?;
            route.validate(cfg)?;
            let remote = Remote {
                route,
                transport,
                branch: &cfg.integration,
            };
            let worker = Worker {
                svc: self,
                config: &config,
                name: &name,
                cfg,
                local,
                remote,
            };
            if worker.run().is_err() {
                failed = true;
                self.append_event(
                    &name,
                    None,
                    "outbound-ci-deferred",
                    "daemon",
                    &json!({"provider":route.provider,"cooldown_secs":300}),
                )?;
            }
        }
        ensure!(!failed, "outbound delivery needs attention");
        Ok(())
    }
}
