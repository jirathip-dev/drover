use super::Premerge;
use crate::config::{Config, RepoConfig};
use crate::heavy::commands::{configure, run_shim, status, WAIT};
use crate::scratch::ScratchDir;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

#[test]
fn heavy_wrapper() -> Result<()> {
    run_shim(|_| bail!("nothing is sent to another machine"))
}

fn module() -> &'static str {
    module_path!().split_once("::").map_or("", |(_, path)| path)
}

fn script(path: &Path, text: &str) -> Result<()> {
    std::fs::write(path, text)?;
    Ok(std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?)
}

fn heavy(dir: &Path, slots: usize, limit: u64) -> Result<Config> {
    let real = dir.join("real");
    std::fs::create_dir(&real)?;
    let built = dir.join("built").display().to_string();
    script(
        &real.join("cargo"),
        &format!("#!/bin/sh\n[ \"$DROVER_HEAVY_LEASE\" ] || exit 2\necho \"$*\" >> '{built}'\n"),
    )?;
    script(&dir.join("shell"), "#!/bin/sh\nexec /bin/sh -c \"$2\"\n")?;
    let mut repo = RepoConfig {
        slug: "example/demo".into(),
        heavy: true,
        env: BTreeMap::from([("PATH".into(), format!("{}:/usr/bin:/bin", real.display()))]),
        ..RepoConfig::default()
    };
    repo.rebuild.premerge_cmd = Some(format!("cargo --exact {}::heavy_wrapper", module()));
    repo.rebuild.premerge_timeout_secs = limit;
    let mut cfg = Config {
        state_db: dir.join("state.db"),
        heavy_commands: true,
        heavy_shells: vec![dir.join("shell")],
        max_heavy_in_flight: Some(slots),
        repo: BTreeMap::from([("demo".into(), repo)]),
        ..Config::default()
    };
    let file = dir.join("config.toml");
    cfg.save(&file)?;
    configure(&mut cfg, Some(&file));
    Ok(cfg)
}

fn run(dir: &Path, cfg: &Config) -> Result<Option<String>> {
    let trees = GitWorktreeManager {
        work_dir: dir.to_path_buf(),
    };
    let cfg = cfg.repo("demo")?;
    let premerge = Premerge {
        repo: "demo",
        cfg,
        worktrees: &trees,
        tree: trees.batch_tree().context("no scratch trees")?,
        cmd: cfg.rebuild.premerge_cmd.as_deref().context("no command")?,
        issue: Some(1),
        stop: &|| false,
    };
    premerge.run(dir)
}

#[test]
fn a_build_tool_in_the_command_waits_for_a_slot_within_the_time_limit() -> Result<()> {
    for (slots, busy, limit, why) in [
        (0, false, 60, Some(WAIT)),
        (1, true, 2, Some("timed out after 2s")),
        (1, false, 60, None),
    ] {
        let dir = ScratchDir::new("premerge-heavy")?;
        let at = dir.canonicalize()?;
        let cfg = heavy(&at, slots, limit)?;
        let pool = cfg.repo("demo")?.command_pool.as_ref().context("no pool")?;
        let held = if busy { pool.check(99, Duration::ZERO)? } else { None };
        assert_eq!(held.is_some(), busy);
        let ran = run(&at, &cfg);
        let built = std::fs::read_to_string(at.join("built")).unwrap_or_default();
        if let Some(why) = why {
            let said = ran.err().context("it had a result")?.to_string();
            ensure!(said.contains(why), "{said}");
            assert_eq!(built, "", "{why}");
        } else {
            assert_eq!(ran?, None);
            assert_eq!(built.trim(), format!("--exact {}::heavy_wrapper", module()));
        }
        assert_eq!(status(&cfg)?.len(), usize::from(busy), "a wait outlived the limit");
    }
    Ok(())
}
