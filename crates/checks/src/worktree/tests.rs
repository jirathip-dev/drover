use super::{run_check_command, run_shell_command, Bounds};
use crate::scratch::ScratchDir;
use anyhow::{Context, Result};
use drover_lanes::test_support::script;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

mod bare;
mod checkout;
mod landed;
mod leases;
mod measure;
mod merge;
mod moving;
mod resolve;

type Env = BTreeMap<String, String>;

const CACHE: &str = "sccache";

#[test]
fn cache_restarts_keep_a_live_temp_root_after_failed_and_successful_checks() -> Result<()> {
    let owner = ScratchDir::new("cache-owner")?;
    let bin = owner.join("bin with spaces");
    fs::create_dir(&bin)?;
    let cache = bin.join(CACHE);
    script(
        &cache,
        "[ \"$1\" = 'one argument' ] || exit 4\n(printf '%s' \"$TMPDIR\" > server-root) & wait",
    )?;
    let by_name = Env::from([
        ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
        ("RUSTC_WRAPPER".into(), CACHE.into()),
    ]);
    let by_path = Env::from([
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("RUSTC_WRAPPER".into(), cache.display().to_string()),
    ]);
    for (code, env) in [(0, by_name), (1, by_path)] {
        let cmd = format!(r#"echo "$TMPDIR"; $RUSTC_WRAPPER 'one argument' || exit 4; exit {code}"#);
        let (ok, out) = run_check_command(&owner, &cmd, &env)?;
        assert_eq!(ok, code == 0, "{out}");
        let server = PathBuf::from(fs::read_to_string(owner.join("server-root"))?);
        assert_eq!(server, std::env::temp_dir());
        assert!(server.is_dir());
        assert!(!Path::new(out.trim()).exists());
        fs::remove_file(owner.join("server-root"))?;
    }
    Ok(())
}

#[test]
fn shim_covers_relative_entries_and_keeps_runtime_path_changes() -> Result<()> {
    let owner = ScratchDir::new("runtime-path")?;
    for dir in ["bin", "extra"] {
        fs::create_dir(owner.join(dir))?;
    }
    script(&owner.join("bin").join(CACHE), "echo \"cache $TMPDIR\"\nexec \"$@\"")?;
    script(&owner.join("extra/review-compiler"), "echo compiler-ok")?;
    let parent = std::env::temp_dir().display().to_string();
    for path in [
        format!("{}:/usr/bin:/bin", owner.join("bin").display()),
        "bin:/usr/bin:/bin".into(),
    ] {
        let env = Env::from([("PATH".into(), path)]);
        let cmd = r#"export PATH="$PWD/extra:$PATH"; sccache review-compiler"#;
        let (ok, out) = run_check_command(&owner, cmd, &env)?;
        assert!(ok, "{out}");
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            [format!("cache {parent}").as_str(), "compiler-ok"]
        );
    }
    Ok(())
}

#[test]
fn shim_keeps_every_path_entry_and_its_precedence() -> Result<()> {
    let owner = ScratchDir::new("path-order")?;
    let cache_bin = owner.join("cache-bin");
    for dir in ["tools", "local", "cache-bin"] {
        fs::create_dir(owner.join(dir))?;
    }
    script(&owner.join("tools/local-command"), "echo tool")?;
    script(&owner.join("local").join(CACHE), "echo local-cache")?;
    script(&cache_bin.join(CACHE), "echo host-cache")?;
    script(&owner.join("cwd-command"), "echo cwd")?;
    let tail = format!("{}:/usr/bin:/bin", cache_bin.display());
    let original = Env::from([("PATH".into(), format!("tools::{tail}"))]);
    let cmd = "local-command && cwd-command && sccache";
    let (ok, out) = run_check_command(&owner, cmd, &original)?;
    assert!(ok, "{out}");
    assert_eq!(
        out.split_whitespace().collect::<Vec<_>>(),
        ["tool", "cwd", "host-cache"]
    );
    let earlier = Env::from([("PATH".into(), format!("local:{tail}"))]);
    let (ok, out) = run_check_command(&owner, "sccache", &earlier)?;
    assert!(ok && out.trim() == "local-cache", "{out}");
    Ok(())
}

#[test]
fn shim_skips_a_cache_this_user_cannot_execute() -> Result<()> {
    let owner = ScratchDir::new("unrunnable")?;
    for dir in ["first", "second"] {
        fs::create_dir(owner.join(dir))?;
    }
    script(&owner.join("first").join(CACHE), "echo first")?;
    fs::set_permissions(owner.join("first").join(CACHE), fs::Permissions::from_mode(0o601))?;
    script(&owner.join("second").join(CACHE), "echo second")?;
    let path = format!("{0}/first:{0}/second:/usr/bin:/bin", owner.display());
    let env = Env::from([("PATH".into(), path)]);
    let (ok, plain, _) = run_shell_command(&owner, CACHE, &env, None, &Bounds::default())?;
    assert!(ok == Some(0) && plain.trim() == "second", "{plain}");
    let (ok, out) = run_check_command(&owner, CACHE, &env)?;
    assert!(ok && out.trim() == "second", "{out}");
    Ok(())
}

#[test]
fn check_scratch_stays_free_for_the_check() -> Result<()> {
    let owner = ScratchDir::new("free-scratch")?;
    fs::create_dir(owner.join("cache-bin"))?;
    script(&owner.join("cache-bin").join(CACHE), "echo cache")?;
    let path = format!("{}:/usr/bin:/bin", owner.join("cache-bin").display());
    let env = Env::from([
        ("PATH".into(), path),
        (
            "RUSTC_WRAPPER".into(),
            owner.join("cache-bin").join(CACHE).display().to_string(),
        ),
    ]);
    let cmd = r#"[ -z "$(ls -A "$TMPDIR")" ] || exit 3
        mkdir "$TMPDIR/bin" && : > "$TMPDIR/compiler-cache" || exit 4
        rm -rf "$TMPDIR"/* && sccache && "$RUSTC_WRAPPER""#;
    let (ok, out) = run_check_command(&owner, cmd, &env)?;
    assert!(ok, "{out}");
    assert_eq!(out.split_whitespace().collect::<Vec<_>>(), ["cache", "cache"]);
    Ok(())
}

#[test]
fn every_check_leads_the_process_group_that_its_record_names() -> Result<()> {
    use super::manager::{GitWorktreeManager, WorktreeManager};
    let owner = ScratchDir::new("own-group")?;
    fs::create_dir(owner.join(".git"))?;
    let trees = GitWorktreeManager {
        work_dir: owner.to_path_buf(),
    };
    let cmd = "echo $$; ps -o pgid= -p $$; awk '{ print $1 }' .git/drover-checks/*/record | head -n 1";
    let env = Env::new();
    let minute = Bounds::within(Some(std::time::Duration::from_secs(60)));
    let watched = Bounds {
        stop: Some(&|| false),
        ..Bounds::default()
    };
    let tree = trees.batch_tree().context("no batch tree")?;
    for (how, out) in [
        ("manual", trees.run_checks(&owner, cmd, &env)?.1),
        (
            "local",
            (trees.run_checks_limited(&owner, cmd, &env, None, &Bounds::default())?).1,
        ),
        ("limited", trees.run_checks_limited(&owner, cmd, &env, None, &minute)?.1),
        (
            "watched",
            trees.run_checks_limited(&owner, cmd, &env, None, &watched)?.1,
        ),
        ("batch", tree.check(&owner, cmd, &env, None, &Bounds::default())?.tail),
    ] {
        let seen: Vec<_> = out.split_whitespace().collect();
        let [shell, group, recorded] = seen[..] else {
            anyhow::bail!("{how}: {out}")
        };
        assert_eq!((group, recorded), (shell, shell), "{how}");
        assert_eq!(fs::read_dir(owner.join(".git/drover-checks"))?.count(), 0, "{how}");
    }
    Ok(())
}

#[test]
fn a_check_without_a_limit_leaves_no_worker_behind_that_holds_its_lease() -> Result<()> {
    let dir = ScratchDir::new("unlimited-worker")?;
    fs::create_dir(dir.join(".git"))?;
    let path = dir.join("lease");
    let lease = crate::lockfile::open(&path)?;
    lease.lock()?;
    let work = "touch ready; i=0; while [ $i -lt 200 ]; do i=$((i+1)); sleep 0.1; done";
    let cmd = format!("({work}) >/dev/null 2>&1 & while ! [ -e ready ]; do sleep 0.05; done; echo passed");
    let bounds = Bounds::default();
    let (ok, out) = super::run_check_command_leased(&dir, &cmd, &Env::new(), Some(&lease), &bounds)?;
    drop(lease);
    assert!(ok && out.contains("passed"), "{out}");
    crate::lockfile::open(&path)?
        .try_lock()
        .context("the worker still holds the lease")?;
    assert_eq!(fs::read_dir(dir.join(".git/drover-checks"))?.count(), 0);
    Ok(())
}
