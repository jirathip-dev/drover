use super::{expand_tilde, RepoConfig};
use anyhow::{anyhow, ensure, Context, Result};
use std::fs::{Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const OTHER_USERS: u32 = 0o077;

impl RepoConfig {
    /// The token in `token_file`. Fails when another user of this machine could read or change that file.
    pub fn load_token(&self) -> Result<Option<String>> {
        self.token_file.as_deref().map(read_token).transpose()
    }
}

fn read_token(file: &Path) -> Result<String> {
    let path = expand_tilde(file);
    filled_text("token_file", &path, &read_own_file("token_file", &path)?)
}

pub(super) fn read_private_file(key: &str, file: &Path) -> Result<String> {
    let path = expand_tilde(file);
    let raw = std::fs::read_to_string(&path).with_context(|| format!("reading {key} {}", path.display()))?;
    filled_text(key, &path, &raw)
}

fn filled_text(key: &str, path: &Path, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("{key} {} is empty", path.display()));
    }
    Ok(trimmed.to_string())
}

pub(super) fn read_own_file(key: &str, file: &Path) -> Result<String> {
    let reading = || format!("reading {key} {}", file.display());
    let no_wait = rustix::fs::OFlags::NONBLOCK.bits().cast_signed();
    let mut open = OpenOptions::new()
        .read(true)
        .custom_flags(no_wait)
        .open(expand_tilde(file))
        .with_context(reading)?;
    let meta = open.metadata().with_context(reading)?;
    ensure!(meta.is_file(), "{}: this is not a file", reading());
    ensure_private(key, file, &meta, rustix::process::geteuid().as_raw())?;
    let mut raw = String::new();
    open.read_to_string(&mut raw).with_context(reading)?;
    Ok(raw)
}

fn ensure_private(key: &str, path: &Path, meta: &Metadata, user: u32) -> Result<()> {
    let (file, mode) = (path.display(), meta.mode() & 0o777);
    ensure!(
        meta.uid() == user,
        "{key} {file} belongs to another user of this machine, so Drover does not use it: `chown` it to the user Drover runs as, and `chmod 600` it"
    );
    ensure!(
        mode & OTHER_USERS == 0,
        "{key} {file} is open to other users of this machine (mode {mode:03o}), so Drover does not use it: run `chmod 600 {file}`"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bug_200_a_token_file_open_to_other_users_is_refused() -> Result<()> {
        let dir = ScratchDir::new("token-file")?;
        let file = dir.join("token");
        std::fs::write(&file, " test-token\n")?;
        let repo = RepoConfig {
            token_file: Some(file.clone()),
            ..RepoConfig::default()
        };
        for (mode, is_private) in [
            (0o600, true),
            (0o400, true),
            (0o644, false),
            (0o640, false),
            (0o604, false),
            (0o620, false),
        ] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode))?;
            match repo.load_token() {
                Ok(token) => {
                    assert!(is_private, "{mode:o} was read");
                    assert_eq!(token.as_deref(), Some("test-token"));
                }
                Err(why) => {
                    let why = format!("{why:#}");
                    assert!(!is_private, "{mode:o}: {why}");
                    assert!(why.contains(&format!("chmod 600 {}", file.display())), "{why}");
                    assert!(!why.contains("test-token"), "{why}");
                }
            }
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
        let meta = std::fs::metadata(&file)?;
        ensure_private("token_file", &file, &meta, meta.uid())?;
        let foreign = ensure_private("token_file", &file, &meta, meta.uid() + 1)
            .err()
            .context("not refused")?;
        assert!(foreign.to_string().contains("belongs to another user"), "{foreign}");
        Ok(())
    }
}
