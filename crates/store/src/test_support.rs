use crate::db::{ExpectedPrState, Store};
use crate::model::cloud::run::CloudRun;
use crate::model::{IssueStage, QueueEntry, WorkflowState};
use anyhow::{Context, Result};
use drover_base::lockfile::{self, Mode};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

#[must_use]
pub fn queue_entry(repo: &str, issue: u64, position: i64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        repo: repo.into(),
        issue,
        position,
        stage,
        round: 0,
        blocked_by: vec![],
        lane: None,
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: None,
        head_sha: None,
        failed_heads: vec![],
        last_verdict: None,
        waiting: None,
        updated_at: 0,
        workflow: WorkflowState::default(),
        claimed_by: None,
        claimed_until: None,
        batch: None,
        checks_alone: None,
        check: None,
        bundle: None,
    }
}

fn read_request(mut stream: &TcpStream) -> Result<String> {
    let mut seen = Vec::new();
    let mut part = [0; 1024];
    loop {
        let n = stream.read(&mut part)?;
        seen.extend_from_slice(part.get(..n).unwrap_or_default());
        let text = String::from_utf8_lossy(&seen).into_owned();
        if n == 0 || text.ends_with('}') || (text.starts_with("GET") && text.ends_with("\r\n\r\n")) {
            return Ok(text);
        }
    }
}

/// An HTTP host for one JSON request. Its thread returns that request; without a reply it closes the connection.
pub fn answer_once(
    reply: impl FnOnce() -> Option<String> + Send + 'static,
) -> Result<(String, JoinHandle<Result<String>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    let host = std::thread::spawn(move || answer(&listener, reply));
    Ok((base, host))
}

/// Like [`answer_once`] for one request after another. Its thread returns them all.
pub fn answer_each(replies: Vec<Option<String>>) -> Result<(String, JoinHandle<Result<Vec<String>>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    let host = std::thread::spawn(move || replies.into_iter().map(|reply| answer(&listener, || reply)).collect());
    Ok((base, host))
}

fn answer(listener: &TcpListener, reply: impl FnOnce() -> Option<String>) -> Result<String> {
    let (mut stream, _) = listener.accept()?;
    let request = read_request(&stream)?;
    if let Some(body) = reply() {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close", body.len());
        stream.write_all(format!("{head}\r\n\r\n{body}").as_bytes())?;
    }
    Ok(request)
}

/// A cloud fix of PR 2 for `issue`, as Drover reserves it.
#[must_use]
pub fn cloud_run(repo: &str, issue: u64) -> CloudRun {
    let id = format!("{issue:016x}");
    CloudRun {
        repo: repo.into(),
        issue,
        pr: 2,
        branch: "issue-1".into(),
        base: "staging".into(),
        from: "aaa".into(),
        upstream: "bbb".into(),
        text: "Fixes #1".into(),
        round: 1,
        reason: "checks failed".into(),
        back_to: Some((IssueStage::Checking, None)),
        lane: format!("drv-{repo}-{issue}-fix-{id}"),
        folder: PathBuf::from(format!("/nowhere/cloud-fix-{id}")),
        local_branch: format!("drover-cloud/{id}"),
        id,
        ..CloudRun::default()
    }
}

/// Queue `issue` with PR 2 and give it to a cloud fix.
pub fn lend(store: &Store, repo: &str, issue: u64) -> Result<CloudRun> {
    let entry = QueueEntry {
        pr_number: Some(2),
        ..queue_entry(repo, issue, 0, IssueStage::Checking)
    };
    store.queue_upsert(&entry)?;
    let mut run = cloud_run(repo, issue);
    let expected = (entry.stage, &ExpectedPrState::from_entry(&entry));
    anyhow::ensure!(
        store.reserve_cloud_run(&mut run, expected, &HashSet::new())?,
        "not reserved"
    );
    Ok(run)
}

pub fn test_git(dir: &Path, args: &[&str]) -> Result<String> {
    test_git_env(dir, args, &[])
}

/// Like [`test_git`] with more environment, as the dates of a commit.
pub fn test_git_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
    let out = std::process::Command::new("git")
        .envs(envs.iter().copied())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", test_git_config())
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

const GIT_CONFIG: &str = concat!(
    "[core]\n\tfsync = none\n",
    "[user]\n\tuseConfigOnly = true\n",
    "[gc]\n\tauto = 0\n\tautoDetach = false\n",
    "[maintenance]\n\tauto = false\n\tautoDetach = false\n",
    "[receive]\n\tautogc = false\n",
);

pub fn test_git_config() -> &'static Path {
    static CFG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let written = shared_fixture("gitconfig", GIT_CONFIG, |dir| {
            Ok(std::fs::write(dir.join("config"), GIT_CONFIG)?)
        });
        written.map_or_else(|_| PathBuf::from("/dev/null"), |dir| dir.join("config"))
    })
    .as_path()
}

/// The folder for the shared fixtures of the test program `exe`: beside the Cargo profile it was built in, never inside it, so that the profile can be cleared.
pub fn fixture_folder(exe: &Path) -> Result<PathBuf> {
    let profile = exe.ancestors().find(|dir| dir.join(".cargo-lock").is_file());
    let target = profile.and_then(Path::parent);
    let target = target.with_context(|| format!("{} is in no Cargo profile", exe.display()))?;
    Ok(target.join("tmp").join("drover-tests"))
}

/// The folder that `build` filled once for every test process, kept in Cargo's target folder. A change to `recipe`, the text it is made from, makes a new one. Tests copy it and never write to it.
pub fn shared_fixture(name: &str, recipe: &str, build: impl FnOnce(&Path) -> Result<()>) -> Result<PathBuf> {
    shared_in(&fixture_folder(&std::env::current_exe()?)?, name, recipe, build)
}

fn shared_in(root: &Path, name: &str, recipe: &str, build: impl FnOnce(&Path) -> Result<()>) -> Result<PathBuf> {
    let key: String = Sha256::digest(recipe)
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let dir = root.join(format!("{name}-{key}"));
    let ready = dir.join("ready");
    if ready.is_file() {
        return Ok(dir);
    }
    let _building = lockfile::acquire(&dir.with_extension("lock"), Mode::Exclusive)?;
    if !ready.is_file() {
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        build(&dir)?;
        std::fs::write(&ready, "")?;
    }
    Ok(dir)
}

/// Make every save fail that turns a row of `table` into one that `when` describes, as if Drover stopped right before it.
pub fn stop_before(store: &Store, stop: Option<(&str, &str)>) -> Result<()> {
    store
        .conn
        .execute_batch("DROP TRIGGER IF EXISTS stops_new; DROP TRIGGER IF EXISTS stops_old;")?;
    if let Some((table, when)) = stop {
        for (name, change) in [("stops_new", "INSERT"), ("stops_old", "UPDATE")] {
            store.conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER {name} BEFORE {change} ON main.{table} WHEN {when} \
                 BEGIN SELECT RAISE(ABORT, 'Drover stops here'); END;"
            ))?;
        }
    }
    Ok(())
}

/// The owner stops every cloud fix as soon as a save turns it into one that `when` describes.
pub fn owner_stops_at(store: &Store, when: Option<&str>) -> Result<()> {
    store.conn.execute_batch("DROP TRIGGER IF EXISTS owner_stops;")?;
    if let Some(when) = when {
        store.conn.execute_batch(&format!(
            "CREATE TEMP TRIGGER owner_stops AFTER UPDATE OF data ON main.cloud_runs WHEN {when} \
             BEGIN UPDATE cloud_runs SET stopped = 1 WHERE id = NEW.id; END;"
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    #[test]
    fn test_git_config_disables_detached_maintenance_autogc_and_guessed_identity() -> Result<()> {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", test_git_config())
            .args(["config", "--list"])
            .output()?;
        anyhow::ensure!(out.status.success(), "git config --list failed");
        let text = String::from_utf8_lossy(&out.stdout);
        for expected in [
            "core.fsync=none",
            "user.useconfigonly=true",
            "gc.auto=0",
            "maintenance.auto=false",
            "receive.autogc=false",
        ] {
            assert!(text.contains(expected), "missing {expected} in:\n{text}");
        }
        Ok(())
    }

    #[test]
    fn many_processes_share_one_fixture_and_a_half_built_one_is_built_again() -> Result<()> {
        let tmp = drover_base::scratch::ScratchDir::new("shared-fixture")?;
        let built = AtomicUsize::new(0);
        let make = |recipe: &str| {
            shared_in(&tmp, "repo", recipe, |dir| {
                built.fetch_add(1, Ordering::SeqCst);
                assert_eq!(std::fs::read_dir(dir)?.count(), 0, "nothing of a half-built one stays");
                Ok(std::fs::write(dir.join("file"), "whole")?)
            })
        };
        let start = Barrier::new(8);
        let dirs: Vec<PathBuf> = std::thread::scope(|threads| {
            let one = || {
                start.wait();
                let dir = make("v1")?;
                assert_eq!(std::fs::read_to_string(dir.join("file"))?, "whole");
                Ok(dir)
            };
            let running: Vec<_> = (0..8).map(|_| threads.spawn(one)).collect();
            running.into_iter().map(|t| t.join().unwrap()).collect::<Result<_>>()
        })?;
        let first = dirs.first().context("no fixture")?;
        assert!(dirs.iter().all(|dir| dir == first));
        assert_eq!(built.load(Ordering::SeqCst), 1);

        std::fs::remove_file(first.join("ready"))?;
        assert_eq!(&make("v1")?, first);
        assert_ne!(&make("v2")?, first, "a new recipe makes a new fixture");
        assert_eq!(built.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[test]
    fn the_git_config_is_kept_with_the_build_and_not_in_the_temp_folder() -> Result<()> {
        let config = test_git_config();
        assert!(config.is_file(), "{}", config.display());
        let folder = fixture_folder(&std::env::current_exe()?)?;
        assert!(config.starts_with(folder), "{}", config.display());
        Ok(())
    }

    #[test]
    fn fixtures_stay_out_of_the_cargo_profile_without_a_cache_tag() -> Result<()> {
        let tmp = drover_base::scratch::ScratchDir::new("fixture-folder")?;
        for target in ["target", "target/aarch64-apple-darwin"].map(|dir| tmp.join(dir)) {
            let debug = target.join("debug");
            let programs = ["deps/store-1", "build/drover-store/1a/out/store-1"].map(|exe| debug.join(exe));
            std::fs::create_dir_all(&debug)?;
            assert!(fixture_folder(&debug.join("deps/store-1")).is_err(), "no profile yet");
            std::fs::write(debug.join(".cargo-lock"), "")?;
            for exe in programs {
                assert_eq!(
                    fixture_folder(&exe)?,
                    target.join("tmp/drover-tests"),
                    "{}",
                    exe.display()
                );
            }
        }
        Ok(())
    }
}
