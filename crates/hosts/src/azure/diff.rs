use anyhow::{bail, ensure, Context, Result};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

pub(super) struct FileText {
    pub(super) path: String,
    pub(super) text: String,
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("drover-azure-diff-{}-{id}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn write(&self, side: &str, files: &[FileText]) -> Result<()> {
        let root = self.0.join(side);
        std::fs::create_dir(&root)?;
        for file in files {
            let path = Path::new(&file.path);
            ensure!(
                path.components().all(|c| matches!(c, Component::Normal(_))),
                "refused the unsafe path `{}` from Azure DevOps",
                file.path
            );
            let target = root.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(target, &file.text)?;
        }
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

pub(super) fn unified(old: &[FileText], new: &[FileText]) -> Result<String> {
    let scratch = Scratch::new()?;
    scratch.write("a", old)?;
    scratch.write("b", new)?;
    let out = Command::new("git")
        .env("LC_ALL", "C")
        .current_dir(&scratch.0)
        .args([
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-index",
            "--no-color",
            "--no-ext-diff",
        ])
        .args(["--no-textconv", "--src-prefix=", "--dst-prefix=", "a", "b"])
        .output()
        .context("running git diff on the Azure DevOps files")?;
    if !matches!(out.status.code(), Some(0 | 1)) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "git diff on the Azure DevOps files failed ({}): {}",
            out.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
