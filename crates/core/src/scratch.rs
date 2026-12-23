use std::fs::{self, DirBuilder};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    pub(crate) fn new(label: &str) -> io::Result<Self> {
        Self::in_dir(&std::env::temp_dir(), label)
    }

    pub(crate) fn for_check() -> io::Result<Self> {
        Self::in_dir(&short_base(std::env::temp_dir())?, "ci")
    }

    pub(crate) fn keep(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }

    pub(crate) fn in_dir(base: &Path, label: &str) -> io::Result<Self> {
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

pub(crate) fn short_base(host: PathBuf) -> io::Result<PathBuf> {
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
