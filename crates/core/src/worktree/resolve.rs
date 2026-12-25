use super::{
    checked_out_head, committer, is_dirty, merge_parent, merge_tree, pending_operation, run_check_command_code,
    untracked_files, Bounds, INDEX_LOCK,
};
use crate::config::RepoConfig;
use crate::git::git_with_stdin;
use crate::heavy::commands::Permit;
use crate::lockfile::lock_within;
use crate::process::{is_timeout, TimedOut};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const RUNNING: &str = "drover-resolve";
const MARKER_LEN: usize = 7;
const SETTLE: Duration = Duration::from_millis(200);

/// A checkout ready for an update of `branch` at `head`. `stop` turns true when Drover shuts down.
#[derive(Clone, Copy)]
pub struct Prepared<'a> {
    pub cwd: &'a Path,
    pub branch: &'a str,
    pub head: &'a str,
    pub stop: &'a dyn Fn() -> bool,
}

pub(crate) struct Merging<'a> {
    pub(super) cfg: &'a RepoConfig,
    pub(super) update: Prepared<'a>,
    mark: File,
}

pub(super) enum Slot {
    Unneeded,
    Held(Permit),
    Full,
}

fn paths(listed: &str) -> impl Iterator<Item = String> + '_ {
    listed.split_terminator('\0').map(ToString::to_string)
}

fn remove_if_present(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

fn is_marker(line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(&mark) = line.first() else { return false };
    let run = line.iter().take_while(|c| **c == mark).count();
    match mark {
        b'<' | b'|' | b'>' => run >= MARKER_LEN && line.get(run).is_none_or(|c| *c == b' '),
        b'=' => run == MARKER_LEN && line.len() == run,
        _ => false,
    }
}

fn markers(text: &[u8]) -> usize {
    text.split(|c| *c == b'\n').filter(|line| is_marker(line)).count()
}

fn hold(path: &Path) -> Result<File> {
    let mark = File::open(path)?;
    ensure!(
        lock_within(&mark, SETTLE)?,
        "a command that Drover started for it is still running and holds {}",
        path.display()
    );
    Ok(mark)
}

pub(super) fn slot(cfg: &RepoConfig, cwd: &Path, base: &str) -> Result<Slot> {
    let Some(pool) = cfg.command_pool.as_ref().filter(|_| cfg.resolve_cmd.is_some()) else {
        return Ok(Slot::Unneeded);
    };
    if merge_tree(cwd, "HEAD", base) == Some(0) {
        return Ok(Slot::Unneeded);
    }
    Ok(pool.rebuild()?.map_or(Slot::Full, Slot::Held))
}

impl<'a> Merging<'a> {
    pub(crate) fn begin(cfg: &'a RepoConfig, update: Prepared<'a>) -> Result<Self> {
        let path = running(update.cwd)?;
        File::options().create(true).append(true).open(&path)?;
        let mark = hold(&path)?;
        std::fs::write(&path, update.head)?;
        Ok(Self { cfg, update, mark })
    }

    pub(super) fn held(&self) -> Result<Stdio> {
        Ok(self.mark.try_clone()?.into())
    }

    pub(super) fn git(&self, args: &[&str]) -> Result<String> {
        git_with_stdin(self.cfg, args, Some(self.update.cwd), self.held()?)
    }

    fn on_branch(&self) -> bool {
        self.git(&["symbolic-ref", "HEAD"])
            .is_ok_and(|name| name.trim() == format!("refs/heads/{}", self.update.branch))
    }

    pub(super) fn finish(&self) -> Result<()> {
        remove_if_present(&running(self.update.cwd)?)
    }

    pub(super) fn resolve(&self, cmd: &str, files: &[String], slot: &Slot) -> Result<Vec<String>, String> {
        self.rebuild(cmd, files, slot)
            .map_err(|err| self.cfg.scrub(&format!("{err:#}")))
    }

    fn rebuild(&self, cmd: &str, files: &[String], slot: &Slot) -> Result<Vec<String>> {
        let permit = match slot {
            Slot::Held(permit) => Some(permit),
            _ => None,
        };
        ensure!(
            permit.is_some() || self.cfg.command_pool.is_none(),
            "resolve_cmd has no heavy command slot"
        );
        let theirs = merge_parent(self.cfg, self.update.cwd)?;
        let merged = self.git(&["rev-parse", "--verify", "AUTO_MERGE^{tree}"])?;
        self.run(cmd, permit)?;
        ensure!(
            self.on_branch()
                && checked_out_head(self.cfg, self.update.cwd)? == self.update.head
                && theirs.is_some()
                && merge_parent(self.cfg, self.update.cwd)? == theirs,
            "resolve_cmd moved HEAD or ended the merge itself"
        );
        self.ensure_staged()?;
        let tree = self.git(&["write-tree"])?;
        let mut rebuilt = self.changed(merged.trim(), tree.trim())?;
        self.ensure_expected(&rebuilt, merged.trim())?;
        self.ensure_no_markers(files)?;
        let mut commit = committer(self.cfg, self.update.cwd);
        commit.extend(["commit", "--quiet", "--no-edit", "--cleanup=strip"]);
        self.git(&commit)?;
        ensure!(
            self.git(&["rev-parse", "--verify", "HEAD^{tree}"])?.trim() == tree.trim(),
            "a commit hook changed the resolved files"
        );
        rebuilt.extend(files.iter().cloned());
        Ok(rebuilt.into_iter().collect())
    }

    fn run(&self, cmd: &str, permit: Option<&Permit>) -> Result<()> {
        let mut env = self.cfg.lane_env();
        if let Some(permit) = permit {
            permit.mark(&mut env);
        }
        let limit = Duration::from_secs(self.cfg.resolve_timeout_secs);
        let bounds = Bounds {
            limit: Some(limit),
            stop: Some(self.update.stop),
            hold: Some(&self.mark),
        };
        let (code, tail) = run_check_command_code(self.update.cwd, cmd, &env, permit.map(Permit::lease), &bounds)
            .map_err(|err| match err {
                err if is_timeout(&err) => anyhow::Error::from(TimedOut(limit)).context("resolve_cmd"),
                err => err,
            })?;
        let how = code.map_or_else(|| "was killed by a signal".into(), |code| format!("exited {code}"));
        ensure!(code == Some(0), "resolve_cmd {how}: {}", tail.trim());
        Ok(())
    }

    fn ensure_staged(&self) -> Result<()> {
        let unmerged: Vec<_> = paths(&self.git(&["diff", "--name-only", "-z", "--diff-filter=U"])?).collect();
        ensure!(
            unmerged.is_empty(),
            "resolve_cmd left unmerged paths: {}",
            unmerged.join(", ")
        );
        let mut loose: Vec<_> = paths(&self.git(&["diff", "--name-only", "-z"])?).collect();
        loose.extend(paths(&untracked_files(self.cfg, self.update.cwd)?));
        ensure!(
            loose.is_empty(),
            "resolve_cmd left changes it did not stage: {}",
            loose.join(", ")
        );
        Ok(())
    }

    fn changed(&self, from: &str, to: &str) -> Result<BTreeSet<String>> {
        let listed = self.git(&["diff", "--name-only", "--no-renames", "-z", from, to])?;
        Ok(paths(&listed).collect())
    }

    fn ensure_expected(&self, rebuilt: &BTreeSet<String>, merged: &str) -> Result<()> {
        let side = |range| self.git(&["diff", "--name-only", "--no-renames", "-z", range]);
        let sides = side("MERGE_HEAD...HEAD")? + &side("HEAD...MERGE_HEAD")?;
        let sides: BTreeSet<String> = paths(&sides).collect();
        let mut strays: BTreeSet<&str> = rebuilt.difference(&sides).map(String::as_str).collect();
        if strays.is_empty() {
            return Ok(());
        }
        let mut args = vec!["check-attr", "-z", "--source", merged, "linguist-generated", "--"];
        args.extend(&strays);
        let attrs = self.git(&args)?;
        let mut fields = attrs.split_terminator('\0');
        while let (Some(path), Some(_), Some(value)) = (fields.next(), fields.next(), fields.next()) {
            if matches!(value, "set" | "true") {
                strays.remove(path);
            }
        }
        ensure!(
            strays.is_empty(),
            "resolve_cmd changed files that neither side changed and that are not marked linguist-generated: {}",
            strays.into_iter().collect::<Vec<_>>().join(", ")
        );
        Ok(())
    }

    fn ensure_no_markers(&self, files: &[String]) -> Result<()> {
        for file in files {
            let path = self.update.cwd.join(file);
            if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            let found = markers(&std::fs::read(path)?);
            let known = |side: &str| {
                self.git(&["cat-file", "blob", &format!("{side}:{file}")])
                    .map_or(0, |text| markers(text.as_bytes()))
            };
            ensure!(
                found == 0 || found <= known("HEAD").max(known("MERGE_HEAD")),
                "resolve_cmd left a conflict marker in {file}"
            );
        }
        Ok(())
    }

    pub(super) fn undo(&self) -> Result<()> {
        let lock = self.git(&["rev-parse", "--git-path", INDEX_LOCK])?;
        remove_if_present(&self.update.cwd.join(lock.trim_end()))?;
        self.git(&["symbolic-ref", "HEAD", &format!("refs/heads/{}", self.update.branch)])?;
        self.git(&["reset", "--hard", "--quiet", self.update.head])?;
        let gate_dir = format!("/{}", crate::drive::GATE_PR_BODY_DIR);
        self.git(&["clean", "-ffdq", "-e", &gate_dir, "--", ":/"])?;
        self.finish()
    }

    fn stopped(&self) -> Result<bool> {
        let pending = pending_operation(self.cfg, self.update.cwd)?;
        if !self.on_branch() || pending.is_some_and(|operation| operation != INDEX_LOCK) {
            return Ok(false);
        }
        if checked_out_head(self.cfg, self.update.cwd)? == self.update.head {
            return Ok(merge_parent(self.cfg, self.update.cwd)?.is_some()
                || (pending.is_some() && !is_dirty(self.cfg, self.update.cwd)?));
        }
        let unpushed = self.git(&["rev-list", "--parents", "HEAD", "--not", "--remotes"])?;
        let mut lines = unpushed.lines();
        let commit: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
        let own = lines.next().is_none() && matches!(commit.as_slice(), [_, ours, _] if *ours == self.update.head);
        Ok(own && !is_dirty(self.cfg, self.update.cwd)?)
    }
}

fn running(cwd: &Path) -> Result<PathBuf> {
    let git = cwd.join(".git");
    if git.is_dir() {
        return Ok(git.join(RUNNING));
    }
    let link = std::fs::read_to_string(git)?;
    let dir = link
        .trim_end()
        .strip_prefix("gitdir: ")
        .context("invalid Git pointer")?;
    Ok(cwd.join(dir).join(RUNNING))
}

pub(crate) fn left_at(cwd: &Path) -> Option<String> {
    std::fs::read_to_string(running(cwd).ok()?).ok()
}

pub(crate) fn recover(cfg: &RepoConfig, cwd: &Path, branch: &str, started: &str) -> Result<()> {
    let update = Prepared {
        cwd,
        branch,
        head: started.trim(),
        stop: &|| false,
    };
    let mark = hold(&running(cwd)?)?;
    let left = Merging { cfg, update, mark };
    if left.stopped()? {
        left.undo()
    } else {
        left.finish()
    }
}
