use std::fs::{self, DirBuilder};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct ScratchDir(PathBuf);

impl ScratchDir {
    pub fn new(label: &str) -> io::Result<Self> {
        Self::in_dir(&std::env::temp_dir(), label)
    }

    pub fn for_check() -> io::Result<Self> {
        Self::in_dir(&short_base(std::env::temp_dir())?, "ci")
    }

    pub(crate) fn of_check(path: &str) -> Option<Self> {
        let path = PathBuf::from(path);
        let mut parts = path.file_name()?.to_str()?.splitn(4, '-');
        let number = |part: &str| part.parse::<u64>().is_ok();
        let ours = parts.next()? == "drv" && number(parts.next()?) && number(parts.next()?);
        let label = parts.next()?;
        (ours && path.is_absolute() && matches!(label, "ci" | "ci-tools")).then_some(Self(path))
    }

    pub fn keep(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }

    pub fn in_dir(base: &Path, label: &str) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if Path::new(label).file_name() != Some(label.as_ref()) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        loop {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("drv-{}-{seq}-{label}", std::process::id()));
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }
}

pub fn short_base(host: PathBuf) -> io::Result<PathBuf> {
    if cfg!(target_os = "macos") && host.canonicalize()?.as_os_str().len() > 32 {
        return Ok("/tmp".into());
    }
    Ok(host)
}

impl std::ops::Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        self
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            drop(fs::remove_dir_all(&self.0));
        }
    }
}
