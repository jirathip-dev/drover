use super::copies::{self, TERM_GRACE};
use super::status::{fields, Origin, Status};
use super::{config_path, lock, origins, section, settings, status_path, write_settings};
use crate::config::{expand_tilde, Config};
use crate::lockfile::wait_within;
use crate::schedule::now_ts;
use anyhow::{anyhow, Context, Result};
use rustix::process::Signal;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(100);
const SAVE_EVERY: Duration = Duration::from_secs(5);
const FIRST_BACKOFF: Duration = Duration::from_secs(2);
const WAITING_LINES: usize = 256;
const LONGEST_BACKOFF: Duration = Duration::from_secs(60);

/// Why the stream ended without an error: it was told to stop, or Litestream itself finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Stopped,
    Finished,
}

/// Run `litestream replicate` until `stop`, with the R2 and SSE-C secrets only in the environment of that child.
pub fn run(cfg: &Config, stop: &dyn Fn() -> bool) -> Result<End> {
    let b = section(cfg)?;
    let secrets = [
        ("LITESTREAM_ACCESS_KEY_ID", read_secret(&b.access_key_file)?),
        ("LITESTREAM_SECRET_ACCESS_KEY", read_secret(&b.secret_key_file)?),
        ("DROVER_BACKUP_SSE_C_KEY", read_secret(&b.ssec_key_file)?),
    ];
    let config = config_path();
    let settings = settings(cfg)?;
    let origins = origins(cfg, b)?;
    let _only_stream = lock(&config)?;

    let status_file = status_path(cfg);
    let mut backoff = FIRST_BACKOFF;
    while !stop() {
        copies::end_all(&config)?;
        write_settings(&config, &settings)?;
        let mut litestream = Litestream::start(&config, &secrets, status_file.clone(), origins.clone())?;
        let Some(ended) = litestream.wait(stop)? else {
            return Ok(End::Stopped);
        };
        drop(litestream);
        if ended.success() {
            return Ok(End::Finished);
        }
        eprintln!("litestream exited ({ended}); restarting in {}s", backoff.as_secs());
        let resume = Instant::now();
        while resume.elapsed() < backoff && !stop() {
            std::thread::sleep(POLL);
        }
        backoff = (backoff * 2).min(LONGEST_BACKOFF);
    }
    Ok(End::Stopped)
}

fn read_secret(path: &Path) -> Result<String> {
    let path = expand_tilde(path);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading backup secret {}", path.display()))?;
    let secret = text.trim();
    if secret.is_empty() {
        return Err(anyhow!("backup secret {} is empty", path.display()));
    }
    Ok(secret.to_string())
}

struct Litestream {
    child: Child,
    log: Option<JoinHandle<()>>,
}

impl Litestream {
    fn start(
        config: &Path,
        secrets: &[(&str, String)],
        status_file: PathBuf,
        origins: Vec<(PathBuf, Origin)>,
    ) -> Result<Self> {
        let mut child = Command::new("litestream")
            .args(["replicate", "-config"])
            .arg(config)
            .envs(secrets.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("spawning litestream replicate")?;
        let log = child
            .stdout
            .take()
            .map(|out| std::thread::spawn(move || follow(out, &status_file, &origins, SAVE_EVERY)));
        Ok(Self { child, log })
    }

    fn wait(&mut self, stop: &dyn Fn() -> bool) -> Result<Option<ExitStatus>> {
        while !stop() {
            if let Some(status) = self.child.try_wait()? {
                return Ok(Some(status));
            }
            std::thread::sleep(POLL);
        }
        Ok(None)
    }

    fn end(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            copies::end(i32::try_from(self.child.id())?, Signal::TERM)?;
            wait_within(TERM_GRACE, || self.child.try_wait())?;
        }
        Ok(())
    }
}

impl Drop for Litestream {
    fn drop(&mut self) {
        if let Err(e) = self.end() {
            eprintln!("litestream did not take the stop signal: {e:#}");
        }
        drop(self.child.kill());
        drop(self.child.wait());
        if let Some(log) = self.log.take() {
            drop(log.join());
        }
    }
}

fn follow(out: impl Read + Send, status_file: &Path, origins: &[(PathBuf, Origin)], save_every: Duration) {
    let (to_status, lines) = sync_channel(WAITING_LINES);
    std::thread::scope(|scope| {
        scope.spawn(move || read_lines(out, &to_status));
        let mut saved = Status::load(status_file).unwrap_or_default().unwrap_or_default();
        let mut status = saved.clone();
        status.begin(origins, now_ts());
        let mut next_save = Instant::now();
        loop {
            let wait = if status == saved {
                save_every
            } else {
                next_save.saturating_duration_since(Instant::now())
            };
            let got = lines.recv_timeout(wait);
            if let Ok(line) = &got {
                note(&mut status, line);
            }
            let ended = matches!(got, Err(RecvTimeoutError::Disconnected));
            let due = ended || Instant::now() >= next_save || status.errors() != saved.errors();
            if status != saved && due {
                match status.save(status_file) {
                    Ok(()) => saved.clone_from(&status),
                    Err(e) => eprintln!("the backup status was not saved: {e:#}"),
                }
                next_save = Instant::now() + save_every;
            }
            if ended {
                return;
            }
        }
    });
}

fn read_lines(out: impl Read, to_status: &SyncSender<Vec<u8>>) {
    let mut out = BufReader::new(out);
    let mut line = Vec::new();
    while out.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        if to_status.send(std::mem::take(&mut line)).is_err() {
            return;
        }
    }
}

fn note(status: &mut Status, line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    status.note(&text, now_ts());
    if fields(&text).get("level").is_none_or(|level| level != "DEBUG") {
        drop(std::io::stdout().lock().write_all(line));
    }
}

#[cfg(test)]
mod tests;
