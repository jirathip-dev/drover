use super::{DroverService, HousekeepPass, Turn};
use crate::config::Config;
use crate::disk::evict::{Candidate, Trash};
use crate::disk::merged::{self, Cleared};
use crate::disk::{is_low, usage::disk_usage, Pressure};
use anyhow::Result;
use std::path::Path;
use std::time::Duration;

impl DroverService {
    /// Clear the build output of merged issues whose folders nothing uses, with one `disk-reclaimed` event per folder. Files are deleted after the drive lock is released.
    pub fn reclaim_merged_output(&self, actor: &str) -> Result<Vec<Cleared>> {
        self.reclaim_merged_with(actor, &mut |_| {})
    }

    pub(crate) fn reclaim_merged_with(&self, actor: &str, released: &mut dyn FnMut(&Path)) -> Result<Vec<Cleared>> {
        let Some(_running) = self.maintenance.start() else {
            return Ok(Vec::new());
        };
        let mut pass = HousekeepPass {
            wait: Duration::from_mins(1),
            scheduled: true,
            ..HousekeepPass::default()
        };
        self.clear_merged(&*self.read_cfg()?, actor, &mut pass, &mut || true, released)
    }

    pub(crate) fn make_room(
        &self,
        repo: Option<&str>,
        actor: &str,
        released: &mut dyn FnMut(&Path),
    ) -> Result<Vec<Cleared>> {
        self.reload_config_file(actor)?;
        let cfg = self.read_cfg()?;
        repo.map(|name| cfg.repo(name)).transpose()?;
        let Some(_running) = self.maintenance.start() else {
            return Ok(Vec::new());
        };
        let mut low = || is_low(&cfg, disk_usage(&cfg.work_dir));
        self.clear_merged(&cfg, actor, &mut HousekeepPass::default(), &mut low, released)
    }

    pub(super) fn relieve_disk(&self, cfg: &Config, actor: &str, pass: &mut HousekeepPass<'_>) -> Result<Pressure> {
        let mut low = || is_low(cfg, disk_usage(&cfg.work_dir));
        let cleared = self.clear_merged(cfg, actor, pass, &mut low, &mut |_| {})?;
        let mut pressure = if let Turn::Held(_guard) = self.housekeep_guard(pass)? {
            self.maintain_disk(cfg, actor)
        } else {
            pass.busy = true;
            Pressure::default()
        };
        let merged = cleared.into_iter().flat_map(|done| done.removed);
        pressure.removed = merged.chain(pressure.removed).collect();
        Ok(pressure)
    }

    fn clear_merged(
        &self,
        cfg: &Config,
        actor: &str,
        pass: &mut HousekeepPass<'_>,
        wanted: &mut dyn FnMut() -> bool,
        released: &mut dyn FnMut(&Path),
    ) -> Result<Vec<Cleared>> {
        let evict = |candidate: &Candidate, trash: &mut Trash| {
            let verdict = self
                .evict_under_drive_lock(pass, std::slice::from_ref(candidate), trash)
                .pop();
            released(&candidate.path);
            pass.failure.take().map_or(Ok(verdict), Err)
        };
        let lanes = || self.protected_paths(cfg);
        merged::reclaim(cfg, self.store_access(), lanes, wanted, evict, |done| {
            self.append_event(&done.repo, Some(done.issue), "disk-reclaimed", actor, &done.event())
        })
    }
}
