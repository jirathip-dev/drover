use super::{DroverService, HousekeepPass, Turn};
use crate::config::Config;
use crate::disk::evict::{Candidate, Eviction, Trash};
use crate::disk::merged::{self, Cleared, Room};
use crate::disk::{is_low, usage::disk_usage, Pressure};
use anyhow::Result;
use std::path::Path;
use std::time::Duration;

impl DroverService {
    /// Clear the build output of merged issues and the scratch folders of ended ones that nothing uses, and while disk space is low the debug output of checkouts whose check runs on another machine and the build output in idle scratch folders, with one `disk-reclaimed` event per folder. Files are deleted after the drive lock is released.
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
        let cfg = self.read_cfg()?;
        let wanted = |room| room == Room::Merged || is_low(&cfg, disk_usage(&cfg.work_dir));
        self.clear_merged(&cfg, actor, &mut pass, &wanted, released)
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
        let low = |_| is_low(&cfg, disk_usage(&cfg.work_dir));
        self.clear_merged(&cfg, actor, &mut HousekeepPass::default(), &low, released)
    }

    pub(super) fn relieve_disk(&self, cfg: &Config, actor: &str, pass: &mut HousekeepPass<'_>) -> Result<Pressure> {
        let low = |_| is_low(cfg, disk_usage(&cfg.work_dir));
        let cleared = self.clear_merged(cfg, actor, pass, &low, &mut |_| {})?;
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
        wanted: &dyn Fn(Room) -> bool,
        released: &mut dyn FnMut(&Path),
    ) -> Result<Vec<Cleared>> {
        let still = |candidate: &Candidate| {
            wanted(match candidate.kind {
                Eviction::Elsewhere | Eviction::Scratch(Some(_)) => Room::Spare,
                _ => Room::Merged,
            })
        };
        let evict = |candidate: &Candidate, trash: &mut Trash| {
            let verdict = self
                .evict_under_drive_lock(pass, std::slice::from_ref(candidate), &still, trash)
                .pop();
            released(&candidate.path);
            pass.failure.take().map_or(Ok(verdict), Err)
        };
        let lanes = || self.protected_paths(cfg);
        merged::reclaim(cfg, self.store_access(), lanes, wanted, evict, |done| {
            self.append_event(&done.repo, done.issue, "disk-reclaimed", actor, &done.event())
        })
    }

    #[cfg(test)]
    pub(crate) fn clear_merged_for_test(
        &self,
        acquire: impl Fn(&std::fs::File, Duration) -> std::io::Result<bool>,
        wanted: &dyn Fn(Room) -> bool,
    ) -> Result<Vec<Cleared>> {
        let mut pass = HousekeepPass {
            acquire: Box::new(acquire),
            ..HousekeepPass::default()
        };
        let cfg = self.read_cfg()?;
        self.clear_merged(&cfg, "test", &mut pass, wanted, &mut |_| {})
    }
}
