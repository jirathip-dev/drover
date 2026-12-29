use crate::config::{ProviderKind, RepoConfig};
use crate::process::{is_timeout, Clock, Stopped};
use crate::scratch::ScratchDir;
use crate::test_support::{git, init_git_fixture, push_change};
use crate::worktree::bare::settle;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use crate::worktree::{ensure_bare, ensure_issue_worktree, BaseMissing, Bounds, FETCH_BRANCHES};
use anyhow::{ensure, Context, Result};
use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const BASE: &str = "refs/remotes/origin/staging";

struct Rig {
    tmp: PathBuf,
    seed: PathBuf,
    work: PathBuf,
    cfg: RepoConfig,
    lane: PathBuf,
    other: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.tmp));
    }
}

impl Rig {
    fn new(tag: &str) -> Result<Self> {
        let (tmp, seed, work, cfg) = init_git_fixture(tag)?;
        push_change(&seed, "staging", "", "a.txt", "one")?;
        let lane = ensure_issue_worktree(&work, "demo", &cfg, 1, "drover/issue-1")?.worktree;
        let other = ensure_issue_worktree(&work, "demo", &cfg, 2, "drover/issue-2")?.worktree;
        Ok(Self {
            tmp,
            seed,
            work,
            cfg,
            lane,
            other,
        })
    }

    fn bare(&self) -> PathBuf {
        self.work.join("demo/repo.git")
    }

    fn settings(&self, key: &str) -> String {
        git(&self.bare(), &["config", "--local", "--get-all", key]).unwrap_or_default()
    }

    fn unset(&self) -> Result<()> {
        for key in ["fetch.prune", "remote.origin.prune", "remote.origin.fetch"] {
            git(&self.bare(), &["config", "--local", "--unset-all", key])?;
        }
        Ok(())
    }

    fn lose_the_base(&self) -> Result<()> {
        git(&self.bare(), &["update-ref", "-d", BASE]).map(drop)
    }

    fn confirm(&self) -> Result<()> {
        self.confirm_within(&Bounds::default())
    }

    fn confirm_within(&self, bounds: &Bounds<'_>) -> Result<()> {
        let trees = GitWorktreeManager {
            work_dir: self.work.clone(),
        };
        trees.confirm_base(&self.cfg, &self.other, bounds)
    }
}

fn pruning_fetch(dir: &Path, section: &str, refspec: &str) -> Result<()> {
    let home = ScratchDir::new("prune-config")?;
    let global = home.join("gitconfig");
    std::fs::write(&global, format!("[{section}]\n\tprune = true\n"))?;
    let out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &global)
        .args(["fetch", "origin", refspec])
        .current_dir(dir)
        .output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(())
}

#[test]
fn issue_439_a_short_form_fetch_in_a_lane_keeps_the_base_of_every_worktree() -> Result<()> {
    let rig = Rig::new("bare-prune")?;
    let short = format!("+staging:{BASE}");
    let sections = ["fetch", "remote \"origin\""];
    let head = push_change(&rig.seed, "staging", "", "a.txt", "two")?;
    for section in sections {
        pruning_fetch(&rig.lane, section, &short)?;
        assert_eq!(git(&rig.other, &["rev-parse", "origin/staging"])?, head, "{section}");
    }
    rig.unset()?;
    for section in sections {
        git(&rig.bare(), &["update-ref", BASE, &head])?;
        pruning_fetch(&rig.lane, section, &short)?;
        assert!(
            git(&rig.other, &["rev-parse", "--verify", BASE]).is_err(),
            "{section}: the settings are what keeps the ref"
        );
    }
    Ok(())
}

#[test]
fn issue_439_a_plain_fetch_in_a_lane_moves_the_base() -> Result<()> {
    let rig = Rig::new("bare-plain")?;
    let head = push_change(&rig.seed, "staging", "", "a.txt", "two")?;
    assert_ne!(git(&rig.lane, &["rev-parse", BASE])?, head);
    git(&rig.lane, &["fetch", "origin", "staging"])?;
    assert_eq!(git(&rig.other, &["rev-parse", BASE])?, head);
    Ok(())
}

#[test]
fn issue_439_an_existing_clone_gets_the_settings_once_and_keeps_its_own() -> Result<()> {
    let rig = Rig::new("bare-existing")?;
    rig.unset()?;
    let own = "+refs/notes/*:refs/notes/*";
    git(&rig.bare(), &["config", "remote.origin.fetch", own])?;
    let prunes = ["fetch.prune", "remote.origin.prune"];
    for key in prunes {
        for prune in ["true", "yes"] {
            git(&rig.bare(), &["config", "--add", key, prune])?;
        }
    }
    for _ in 0..2 {
        ensure_bare(&rig.work, "demo", &rig.cfg)?;
        assert_eq!(prunes.map(|key| rig.settings(key)), ["false", "false"]);
        assert_eq!(rig.settings("remote.origin.fetch"), format!("{own}\n{FETCH_BRANCHES}"));
    }
    Ok(())
}

#[test]
fn issue_439_a_clone_that_can_not_save_the_settings_is_an_error() -> Result<()> {
    let rig = Rig::new("bare-locked")?;
    let lock = rig.bare().join("config.lock");
    let ensure = || ensure_bare(&rig.work, "demo", &rig.cfg);
    std::fs::write(&lock, "")?;
    ensure().context("settings that are there need no write")?;
    std::fs::remove_file(&lock)?;
    for key in ["remote.origin.prune", "remote.origin.fetch"] {
        git(&rig.bare(), &["config", "--local", "--unset-all", key])?;
        std::fs::write(&lock, "")?;
        let err = ensure().err().with_context(|| format!("{key}: no error"))?;
        assert!(
            format!("{err:#}").contains("can not keep its `origin/*` refs"),
            "{err:#}"
        );
        std::fs::remove_file(&lock)?;
        ensure()?;
        assert!(!rig.settings(key).is_empty(), "{key}");
    }
    Ok(())
}

#[test]
fn issue_439_a_broken_clone_is_an_error_and_leaves_the_repo_around_it_alone() -> Result<()> {
    for files in [&[][..], &["HEAD"], &[".git/HEAD"]] {
        let (tmp, _, work, cfg) = init_git_fixture("bare-broken")?;
        let broken = work.join("demo/repo.git");
        std::fs::create_dir_all(broken.join(".git"))?;
        for file in files {
            std::fs::write(broken.join(file), "ref: refs/heads/staging\n")?;
        }
        git(&work, &["init", "-q", "-b", "staging"])?;
        git(&work, &["remote", "add", "origin", &cfg.resolved_clone_url()])?;
        git(&work, &["update-ref", "refs/remotes/origin/kept", &commit_in(&work)?])?;
        let around = || -> Result<_> {
            let refs = git(&work, &["for-each-ref"])?;
            Ok((std::fs::read_to_string(work.join(".git/config"))?, refs))
        };
        let before = around()?;
        let err = ensure_bare(&work, "demo", &cfg)
            .err()
            .context("a broken clone passed")?;
        assert!(format!("{err:#}").contains("is not a usable clone"), "{err:#}");
        assert_eq!(around()?, before, "{files:?}");
        std::fs::remove_dir_all(&broken)?;
        ensure_bare(&work, "demo", &cfg).context("a new clone")?;
        assert_eq!(around()?, before, "{files:?}: after a new clone");
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

fn commit_in(dir: &Path) -> Result<String> {
    let tree = git(dir, &["write-tree"])?;
    git(dir, &["commit-tree", "-m", "one", tree.trim()]).map(|sha| sha.trim().to_string())
}

#[test]
fn issue_439_a_config_lock_that_goes_away_is_waited_for() -> Result<()> {
    let (tries, saved) = (Cell::new(0), Cell::new(false));
    let write = || {
        tries.set(tries.get() + 1);
        ensure!(tries.get() > 2, "could not lock config file");
        saved.set(true);
        Ok(String::new())
    };
    settle(&|| saved.get(), &write)?;
    assert_eq!((tries.get(), saved.get()), (3, true));
    settle(&|| saved.get(), &write)?;
    assert_eq!(tries.get(), 3, "a saved setting is not written again");
    Ok(())
}

#[test]
fn issue_439_a_slow_fetch_of_the_base_ends_at_the_callers_limit_as_a_host_error() -> Result<()> {
    let rig = Rig::new("bare-slow")?;
    rig.lose_the_base()?;
    let slow = "sleep 60; git-upload-pack";
    git(&rig.bare(), &["config", "remote.origin.uploadpack", slow])?;
    let err = rig
        .confirm_within(&Bounds::within(Some(Duration::from_millis(200))))
        .err();
    let err = err.context("no error")?;
    assert!(err.is::<BaseMissing>() && !is_timeout(&err), "{err:?}");
    Ok(())
}

fn is_pipe(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|seen| seen.file_type().is_fifo())
}

fn block_a_probe(rig: &Rig, after_the_fetch: bool) -> Result<PathBuf> {
    rig.lose_the_base()?;
    let pipe = rig.bare().join(BASE);
    std::fs::create_dir_all(pipe.parent().context("no folder")?)?;
    let block = format!("rm -f '{0}' && mkfifo '{0}'", pipe.display());
    if after_the_fetch {
        let hooks = rig.tmp.join("hooks");
        std::fs::create_dir_all(&hooks)?;
        let hook = hooks.join("reference-transaction");
        std::fs::write(&hook, format!("#!/bin/sh\n[ \"$1\" != committed ] || {{ {block}; }}\n"))?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        git(&rig.bare(), &["config", "core.hooksPath", &hooks.to_string_lossy()])?;
    } else {
        ensure!(Command::new("sh").args(["-c", &block]).status()?.success(), "mkfifo");
    }
    Ok(pipe)
}

#[test]
fn issue_439_a_stop_ends_each_probe_of_the_base() -> Result<()> {
    for after_the_fetch in [false, true] {
        let rig = Rig::new("bare-stop")?;
        let pipe = block_a_probe(&rig, after_the_fetch)?;
        let ended = rig.confirm_within(&Bounds {
            stop: Some(&|| is_pipe(&pipe)),
            ..Bounds::default()
        });
        assert!(ended.is_err_and(|err| err.is::<Stopped>()), "{after_the_fetch}");
        assert!(is_pipe(&pipe), "{after_the_fetch}");
    }
    Ok(())
}

#[test]
fn issue_439_the_probes_and_the_fetch_share_one_limit() -> Result<()> {
    let limit = Duration::from_secs(1);
    for (first, slow_fetch) in [(true, false), (false, true), (false, false)] {
        let rig = Rig::new("bare-share")?;
        if slow_fetch {
            rig.lose_the_base()?;
            git(
                &rig.bare(),
                &["config", "remote.origin.uploadpack", "sleep 60; git-upload-pack"],
            )?;
        } else {
            block_a_probe(&rig, !first)?;
        }
        let err = rig.confirm_within(&Bounds::within(Some(limit))).err();
        let err = err.context("no error")?;
        assert!(err.is::<BaseMissing>(), "{err:?}");
        assert!(format!("{err}").ends_with("timed out after 0s"), "{err}");
    }
    Ok(())
}

#[test]
fn issue_439_work_before_a_command_uses_up_its_limit() -> Result<()> {
    let spent = Duration::from_millis(5);
    let work = |_: &Bounds<'_>| {
        let clock = Clock::start(spent);
        while clock.left().is_ok() {
            std::thread::yield_now();
        }
        Ok(())
    };
    let limit = Duration::from_secs(60);
    let left = Bounds::within(Some(limit)).after(work)?.limit.context("no limit")?;
    assert!(left.run <= limit.saturating_sub(spent), "{left:?}");
    assert!(Bounds::default().after(work)?.limit.is_none());
    let over = Bounds::within(Some(spent)).after(work).err();
    assert!(over.as_ref().is_some_and(is_timeout), "{over:?}");
    Ok(())
}

#[test]
fn issue_439_the_fetch_setting_gives_no_lane_branch_an_upstream() -> Result<()> {
    let rig = Rig::new("bare-upstream")?;
    let pushed = push_change(&rig.seed, "drover/issue-1", "staging", "b.txt", "pr")?;
    let lane = ensure_issue_worktree(&rig.work, "demo", &rig.cfg, 1, "drover/issue-1")?.worktree;
    assert_eq!(git(&lane, &["rev-parse", "HEAD"])?, pushed);
    let upstreams = git(&rig.bare(), &["for-each-ref", "--format=%(upstream)", "refs/heads"])?;
    assert_eq!(
        upstreams.trim(),
        "",
        "a lane's plain push or pull must not reach staging"
    );
    Ok(())
}

#[test]
fn issue_439_a_missing_base_comes_back_or_is_an_error_that_names_it() -> Result<()> {
    let mut rig = Rig::new("bare-confirm")?;
    let head = git(&rig.other, &["rev-parse", BASE])?;
    rig.lose_the_base()?;
    rig.confirm()?;
    assert_eq!(git(&rig.other, &["rev-parse", BASE])?, head);

    let origin = rig.tmp.join("origin.git");
    std::fs::rename(&origin, rig.tmp.join("away"))?;
    rig.confirm().context("a base that is there needs no host")?;
    rig.lose_the_base()?;
    let err = rig.confirm().err().context("no error without a host")?;
    assert!(format!("{err:#}").contains("`origin/staging` is missing"), "{err:#}");
    let stopped = rig.confirm_within(&Bounds {
        stop: Some(&|| true),
        ..Bounds::default()
    });
    assert!(stopped.is_err_and(|err| err.downcast_ref::<Stopped>().is_some()));

    std::fs::rename(rig.tmp.join("away"), &origin)?;
    rig.cfg.integration = "gone".into();
    assert!(rig.confirm().is_err(), "the host has no such branch");
    Ok(())
}

#[test]
fn issue_141_an_existing_clone_follows_the_configured_address() -> Result<()> {
    let mut rig = Rig::new("bare-moved")?;
    let (old, new) = (rig.tmp.join("origin.git"), rig.tmp.join("final.git"));
    git(
        &rig.tmp,
        &["clone", "-q", "--bare", &old.to_string_lossy(), &new.to_string_lossy()],
    )?;
    git(&rig.seed, &["remote", "set-url", "origin", &new.to_string_lossy()])?;
    let head = push_change(&rig.seed, "staging", "", "a.txt", "at the final address")?;
    rig.cfg.clone_url = Some(new.to_string_lossy().into_owned());
    for _ in 0..2 {
        ensure_bare(&rig.work, "demo", &rig.cfg)?;
        assert_eq!(rig.settings("remote.origin.url"), new.to_string_lossy());
    }
    assert_eq!(
        git(&rig.lane, &["rev-parse", BASE])?,
        head,
        "a lane reads the final address"
    );
    git(&rig.lane, &["push", "-q", "origin", "HEAD:refs/heads/drover/issue-1"])?;
    assert!(git(&new, &["rev-parse", "--verify", "refs/heads/drover/issue-1"]).is_ok());
    assert!(git(&old, &["rev-parse", "--verify", "refs/heads/drover/issue-1"]).is_err());
    Ok(())
}

#[test]
fn issue_141_a_redirect_of_an_existing_clone_is_an_error_that_says_what_to_set() -> Result<()> {
    let mut rig = Rig::new("bare-redirect")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            drop(stream.read(&mut [0; 4096]));
            let answer = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/\r\nContent-Length: 0\r\n";
            drop(stream.write_all(format!("{answer}Connection: close\r\n\r\n").as_bytes()));
        }
    });
    let token = rig.tmp.join("token");
    std::fs::write(&token, "test-token")?;
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600))?;
    rig.cfg = RepoConfig {
        provider: ProviderKind::Forgejo,
        slug: "o/r".into(),
        clone_url: Some(format!("{base}/o/r.git")),
        token_file: Some(token),
        ..rig.cfg.clone()
    };
    let err = ensure_bare(&rig.work, "demo", &rig.cfg).err().context("no error")?;
    let said = format!("{err:#}");
    assert!(said.contains("set the final address as `clone_url`"), "{said}");
    assert!(!said.contains("test-token"), "{said}");
    Ok(())
}
