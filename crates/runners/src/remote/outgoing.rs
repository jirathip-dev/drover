use super::Remote;
use crate::git_push::scan_new_commits;
use crate::process;
use crate::scratch::ScratchDir;
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};

const OBJECTS: &str = ".git/drover-outgoing";

impl Remote<'_> {
    fn git(&self, dir: &Path, args: &[&str], stdin: Stdio) -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.hooksPath=/dev/null", "-C"]).arg(dir).args(args);
        let out = process::run_until(&mut cmd, self.clock.left()?, stdin, self.stop)?;
        ensure!(
            out.status.success(),
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub(super) fn outgoing(&self) -> Result<ScratchDir> {
        let (cwd, head) = (self.request.cwd, self.request.head);
        let base = format!("refs/remotes/origin/{}", self.cfg.integration);
        let tip = self.git(
            cwd,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
            Stdio::null(),
        )?;
        let store = self.git(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-path", "objects"],
            Stdio::null(),
        )?;
        let dir = ScratchDir::new("remote-check")?;
        self.git(&dir, &["init", "-q", "--template="], Stdio::null())?;
        let info = dir.join(".git/objects/info");
        std::fs::create_dir_all(&info)?;
        std::fs::write(info.join("alternates"), store)?;
        self.git(&dir, &["update-ref", &base, tip.trim()], Stdio::null())?;
        self.scan(&dir, head, &base)?;
        self.git(&dir, &["checkout", "-q", "--detach", head], Stdio::null())?;
        Ok(dir)
    }

    fn scan(&self, dir: &Path, head: &str, base: &str) -> Result<()> {
        let list = ["rev-list", "--objects", "--no-object-names", head, "--not", base];
        let new = self.git(dir, &list, Stdio::null())?;
        let path = dir.join(OBJECTS);
        std::fs::write(&path, new)?;
        let listed = File::open(&path).context("the list of commits to send")?;
        let sent = self.git(dir, &["cat-file", "--batch"], listed.into())?;
        ensure!(
            !self.cfg.holds_private_name(&sent)?,
            "a commit on this PR branch holds a private name, so nothing was sent"
        );
        let report = scan_new_commits(dir, self.cfg, &[head, "--not", base])?;
        ensure!(
            report.is_clean(),
            "the leak scan found {}, so nothing was sent",
            report.summary()
        );
        Ok(())
    }
}
