use crate::config_file::{beside, real};
use crate::lockfile::{self, LockGuard};
use crate::model::RepoStatus;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::{File, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

pub(crate) enum Found {
    Idle(LockGuard),
    Server(SocketAddr),
}

pub(crate) struct PauseCall<'a> {
    pub(crate) config: &'a Path,
    pub(crate) repo: &'a str,
    pub(crate) paused: bool,
    pub(crate) actor: &'a str,
}

pub(crate) fn open(config: &Path) -> Result<File> {
    lockfile::open(&beside(config, "serve")?)
}

pub(crate) fn find(config: &Path, wait: Duration) -> Result<Found> {
    let path = beside(config, "serve")?;
    let file = lockfile::open(&path)?;
    let found = lockfile::wait_within(wait, || match file.try_lock_shared() {
        Ok(()) => Ok(Some(None)),
        Err(TryLockError::WouldBlock) => Ok(address(&path).map(Some)),
        Err(TryLockError::Error(e)) => Err(anyhow!("lock {}: {e}", path.display())),
    })?;
    match found {
        Some(None) => Ok(Found::Idle(LockGuard::new(file))),
        Some(Some(addr)) => Ok(Found::Server(addr)),
        None => bail!("a drover server is starting for this config; nothing was changed, try again"),
    }
}

fn address(path: &Path) -> Option<SocketAddr> {
    let text = std::fs::read_to_string(path).ok()?;
    text.strip_suffix('\n')?.parse().ok()
}

pub(crate) fn note_address(lease: &LockGuard, addr: SocketAddr) -> Result<()> {
    let mut file = lease.file();
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(format!("{}\n", reachable(addr)).as_bytes())?;
    Ok(())
}

fn reachable(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

pub(crate) fn config_id(config: &Path) -> Result<String> {
    Ok(real(config)?.to_string_lossy().into_owned())
}

pub(crate) fn ask_to_pause(addr: SocketAddr, call: &PauseCall<'_>, wait: Duration) -> Result<RepoStatus> {
    confirmed(addr, call, wait).map_err(|err| {
        let done = if call.paused { "paused" } else { "resumed" };
        anyhow!(
            "the drover server at {addr} did not confirm that `{}` is {done}: {err:#}",
            call.repo
        )
    })
}

fn confirmed(addr: SocketAddr, call: &PauseCall<'_>, wait: Duration) -> Result<RepoStatus> {
    let body = json!({ "paused": call.paused, "actor": call.actor, "config": config_id(call.config)? }).to_string();
    let head = format!(
        "POST /api/v1/repos/{}/pause HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}",
        segment(call.repo),
        body.len()
    );
    let raw = crate::self_update::local_call(&addr.to_string(), &head, &body, wait)?;
    let answer = crate::self_update::json_body(&raw);
    if raw.split_whitespace().nth(1) != Some("200") {
        let answer = answer.unwrap_or_default();
        let said = answer.get("error").and_then(Value::as_str);
        bail!("{}", said.or(raw.lines().next()).unwrap_or("it closed the connection"));
    }
    let status: RepoStatus = serde_json::from_value(answer?).context("its answer is not a repo status")?;
    ensure!(
        status.name == call.repo && status.paused == call.paused,
        "it answered `{}` with paused = {}",
        status.name,
        status.paused
    );
    Ok(status)
}

fn segment(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests;
