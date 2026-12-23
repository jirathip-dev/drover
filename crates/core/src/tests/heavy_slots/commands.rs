use super::{Config, Fleet, RepoHost, Result};
use crate::heavy::commands::WAIT;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

struct Root(PathBuf);

impl Root {
    fn fleet(tag: &str, limit: usize) -> Result<(Self, Fleet)> {
        let path = std::env::temp_dir()
            .canonicalize()?
            .join(format!("drover-slots-{tag}-{}", std::process::id()));
        fs::create_dir(&path)?;
        let root = Self(path);
        let mut cfg = Fleet::new(limit)?.svc.config_snapshot()?;
        cfg.heavy_commands = true;
        cfg.state_db = root.0.join("state.db");
        cfg.heavy_shells = vec![root.shell("")?];
        let config = root.0.join("config.toml");
        cfg.save(&config)?;
        let fleet = Fleet::configured(Config::load(&config)?)?;
        Ok((root, fleet))
    }

    fn shell(&self, before: &str) -> Result<PathBuf> {
        let shell = self.0.join("shell");
        fs::write(&shell, format!("#!/bin/sh\n{before}\nexec /bin/sh -c \"$2\"\n"))?;
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o700))?;
        Ok(shell)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[test]
fn agents_and_reviews_do_not_use_capacity_and_a_busy_check_stays_pending() -> Result<()> {
    let (_dir, fleet) = Root::fleet("pending", 1)?;
    let cfg = fleet.svc.config_snapshot()?;
    let other = cfg
        .repo("big")?
        .command_pool
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing pool"))?;
    let permit = other
        .check(12, Duration::ZERO)?
        .ok_or_else(|| anyhow::anyhow!("slot missing"))?;
    let pr = fleet
        .host("big")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert_eq!(fleet.lane_names("web")?, ["drv-web-1-impl"]);
    let envs = fleet.lanes.with_state(|s| s.spawned.clone())?;
    let app = envs
        .iter()
        .find(|s| s.repo == "app")
        .ok_or_else(|| anyhow::anyhow!("missing app lane"))?;
    assert_eq!(app.env["DROVER_HEAVY_ROLE"], "impl");
    assert_eq!(app.env["DROVER_HEAVY_ISSUE"], "1");
    assert!(envs
        .iter()
        .filter(|s| s.repo == "web")
        .all(|s| !s.env.contains_key("DROVER_HEAVY_ROLE")));
    let big = fleet.entry("big", 1)?;
    assert_eq!(big.waiting.as_deref(), Some(WAIT));
    assert_eq!(big.round, 0);
    assert!(fleet
        .host("big")?
        .with_state(|s| !s.checks.contains_key(&pr.head_sha))?);
    assert_eq!(fleet.events("checks-fail")?, 0);
    let status = fleet.svc.status()?;
    assert_eq!(status.heavy_in_flight, 1);
    assert_eq!(status.heavy.commands.len(), 1);
    drop(permit);
    fleet.daemon_tick()?;
    assert_eq!(fleet.events("checks-pass")?, 1);
    assert_eq!(fleet.svc.status()?.heavy_in_flight, 0);
    let held = other
        .check(13, Duration::ZERO)?
        .ok_or_else(|| anyhow::anyhow!("slot not returned"))?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-review"]);
    assert_eq!(fleet.svc.status()?.heavy_in_flight, 1);
    drop(held);
    Ok(())
}

#[test]
fn a_zero_build_cap_does_not_stop_reading_or_start_checks() -> Result<()> {
    let (_dir, fleet) = Root::fleet("pause", 0)?;
    fleet
        .host("big")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    fleet.daemon_tick()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert_eq!(fleet.lane_names("web")?, ["drv-web-1-impl"]);
    assert_eq!(fleet.checks_started("big", 1)?, 0);
    assert_eq!(fleet.events("checks-fail")?, 0);
    assert_eq!(fleet.svc.status()?.heavy_in_flight, 0);
    Ok(())
}

#[test]
fn a_shell_that_bypasses_the_wrappers_keeps_lane_limits_and_is_reported() -> Result<()> {
    let (dir, fleet) = Root::fleet("bypass", 1)?;
    assert!(fleet.svc.status()?.heavy.command_mode);
    dir.shell("set -- \"$1\" 'exit 0'")?;
    fleet.drive()?;
    let status = fleet.svc.status()?;
    assert!(!status.heavy.command_mode);
    assert_eq!((status.heavy_in_flight, status.heavy_cap), (1, 1));
    assert_eq!(status.heavy.bypass.len(), 2, "{:?}", status.heavy.bypass);
    let heavy = [fleet.lane_names("app")?, fleet.lane_names("big")?].concat();
    assert_eq!(heavy.len(), 1, "one building lane at the cap: {heavy:?}");
    assert_eq!(fleet.lane_names("web")?, ["drv-web-1-impl"]);
    let spawned = fleet.lanes.with_state(|s| s.spawned.clone())?;
    assert!(spawned.iter().all(|s| !s.env.contains_key("DROVER_HEAVY_BIN")));
    let told = fleet.events("heavy-bypass")?;
    assert!(told > 0);
    fleet.drive()?;
    assert_eq!(fleet.events("heavy-bypass")?, told, "reported once");
    assert!(fleet.svc.config_snapshot()?.heavy_commands);
    let report = crate::doctor::run(&fleet.svc.config_snapshot()?, &[]);
    assert!(report
        .checks
        .iter()
        .any(|c| c.name == "heavy commands" && c.status == crate::doctor::Status::Warn));
    Ok(())
}

#[test]
fn a_bypass_is_recorded_once_across_restarts_until_the_shells_pass() -> Result<()> {
    let (dir, fleet) = Root::fleet("told", 1)?;
    let config = dir.0.join("config.toml");
    let reopened = || -> Result<usize> {
        let fleet = Fleet::configured(Config::load(&config)?)?;
        fleet.drive()?;
        fleet.events("heavy-bypass")
    };
    let broken = "set -- \"$1\" 'exit 0'";
    dir.shell(broken)?;
    fleet.drive()?;
    let heavy = fleet.events("heavy-bypass")?;
    assert!(heavy > 0);
    assert_eq!(reopened()?, 0, "the next process does not repeat the event");
    dir.shell("")?;
    assert_eq!(reopened()?, 0);
    dir.shell(broken)?;
    assert_eq!(reopened()?, heavy, "a bypass after a pass is news");
    Ok(())
}
