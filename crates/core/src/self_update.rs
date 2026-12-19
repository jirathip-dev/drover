//! `drover self-update` (#17): install the release build of the channel's head. The binary is downloaded to
//! `<exe>.new`, checked against the release's `SHA256SUMS`, made to name the expected commit in `--version`, then
//! swapped in by one rename (the old binary kept as `<exe>.old`) and `dev.drover.serve` is restarted. A serve that
//! does not answer `/api/v1/health` with the new build in time is rolled back to `<exe>.old`. With
//! `[self_update.ui]` the `drover-ui` release tarball is installed into `ui_dir` the same way.

use crate::config::{Config, ReleaseSource};
use crate::release::{self, NotPublished, Origin, SUMS, UI_ASSET};
use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// What `drover self-update` was asked to do.
#[derive(Debug, Clone)]
pub struct UpdateOpts {
    /// The binary to replace (the running one, canonicalized, unless `--exe`).
    pub exe: PathBuf,
    /// Report what would install; download and change nothing.
    pub dry_run: bool,
    /// Branch to follow instead of `[self_update] channel`.
    pub channel: Option<String>,
    /// Restart `dev.drover.serve` after a swap (off: `--no-restart`).
    pub restart: bool,
}

/// What `drover self-update` did, line by line; `ok` is false when anything failed or was rolled back.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateReport {
    pub lines: Vec<String>,
    pub ok: bool,
}

/// Everything `self-update` does outside the files it swaps; a test scripts it.
pub(crate) trait World {
    /// The head commit of `branch` in attached repo `repo`.
    fn head(&self, repo: &str, branch: &str) -> Result<String>;
    /// Copy asset `name` of release `tag` of `src` to `dest`.
    fn fetch(&self, src: &ReleaseSource, tag: &str, name: &str, dest: &Path) -> Result<()>;
    /// `<exe> --version`'s output.
    fn version_of(&self, exe: &Path) -> Result<String>;
    /// Unpack gzip tarball `tarball` into directory `into`.
    fn untar(&self, tarball: &Path, into: &Path) -> Result<()>;
    /// Whether `dir` is inside a git work tree.
    fn in_git(&self, dir: &Path) -> bool;
    /// Whether the serve job is loaded.
    fn serve_loaded(&self) -> Result<bool>;
    /// Restart the serve job on the binary now at `exe`.
    fn restart_serve(&self) -> Result<()>;
    /// Wait until the serve answers `/api/v1/health` naming commit `sha`.
    fn wait_healthy(&self, sha: &str) -> Result<()>;
}

/// `path` with `suffix` appended to its file name (`drover` → `drover.new`).
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Run `drover self-update` on this host.
pub fn run(cfg: &Config, cfg_path: &Path, opts: &UpdateOpts) -> UpdateReport {
    let world = Host { cfg, cfg_path, opts };
    update(&world, cfg, opts)
}

/// Update the UI (when configured), then the binary; each failure is a line and `ok = false`.
pub(crate) fn update(world: &dyn World, cfg: &Config, opts: &UpdateOpts) -> UpdateReport {
    let mut rep = UpdateReport {
        lines: Vec::new(),
        ok: true,
    };
    let channel = opts.channel.as_deref().unwrap_or(&cfg.self_update.channel);
    if let Some(src) = &cfg.self_update.ui {
        if let Err(e) = update_ui(world, cfg, src, channel, opts.dry_run, &mut rep) {
            fail(&mut rep, "drover-ui", &e);
        }
    }
    if let Err(e) = update_binary(world, cfg, channel, opts, &mut rep) {
        fail(&mut rep, "drover", &e);
    }
    rep
}

/// A not-yet-published release only waits; anything else fails the run.
fn fail(rep: &mut UpdateReport, what: &str, e: &anyhow::Error) {
    if let Some(np) = e.downcast_ref::<NotPublished>() {
        rep.lines.push(format!("= {what}: waiting for the build: {np}"));
    } else {
        rep.ok = false;
        rep.lines.push(format!("✗ {what}: {e:#}"));
    }
}

/// Fetch `SHA256SUMS` and asset `name` of `tag` into `work` and verify the asset; returns its path there.
fn fetch_verified(world: &dyn World, src: &ReleaseSource, tag: &str, name: &str, work: &Path) -> Result<PathBuf> {
    if work.exists() {
        std::fs::remove_dir_all(work).with_context(|| format!("clearing {}", work.display()))?;
    }
    std::fs::create_dir_all(work).with_context(|| format!("creating {}", work.display()))?;
    let sums_path = work.join(SUMS);
    world.fetch(src, tag, SUMS, &sums_path)?;
    let sums = release::parse_sums(&std::fs::read_to_string(&sums_path)?);
    if !sums.contains_key(name) {
        return Err(NotPublished(format!("{tag}'s {SUMS} lists no `{name}` (its build may have failed)")).into());
    }
    let asset = work.join(name);
    world.fetch(src, tag, name, &asset)?;
    release::verify(&sums, name, &asset)?;
    Ok(asset)
}

fn update_binary(
    world: &dyn World,
    cfg: &Config,
    channel: &str,
    opts: &UpdateOpts,
    rep: &mut UpdateReport,
) -> Result<()> {
    let src = &cfg.self_update.drover;
    let exe = &opts.exe;
    let head = world.head(&src.repo, channel)?;
    let tag = release::tag(channel, &head);
    let live = world.version_of(exe).ok().and_then(|v| release::sha_of(&v));
    if live.as_deref() == Some(head.as_str()) {
        rep.lines.push(format!("= drover is at {tag}"));
        return Ok(());
    }
    let name = release::asset_name().ok_or_else(|| anyhow!("no release asset for this platform"))?;
    if opts.dry_run {
        let from = live
            .as_deref()
            .map_or("an unknown build".into(), |s| release::tag(channel, s));
        rep.lines.push(format!(
            "would install drover {tag} ({name}) over {from} at {}",
            exe.display()
        ));
        return Ok(());
    }
    let work = sibling(exe, ".update");
    let new = sibling(exe, ".new");
    let staged = (|| {
        let asset = fetch_verified(world, src, &tag, name, &work)?;
        set_executable(&asset)?;
        std::fs::rename(&asset, &new).with_context(|| format!("moving the download to {}", new.display()))?;
        let said = world.version_of(&new).context("the download does not run")?;
        if release::sha_of(&said).as_deref() != Some(head.as_str()) {
            return Err(anyhow!("the download says {:?}, not {head}", said.trim()));
        }
        Ok(())
    })();
    drop(std::fs::remove_dir_all(&work));
    if let Err(e) = staged {
        drop(std::fs::remove_file(&new));
        return Err(e);
    }
    let old = sibling(exe, ".old");
    if exe.exists() {
        std::fs::copy(exe, &old).with_context(|| format!("keeping the old binary at {}", old.display()))?;
    }
    std::fs::rename(&new, exe).with_context(|| format!("swapping {} in", exe.display()))?;
    rep.lines.push(format!("✓ installed drover {tag} at {}", exe.display()));
    if opts.restart {
        restart_checked(world, &head, exe, &old, rep)?;
    }
    Ok(())
}

/// Restart the serve on the new binary and wait for its health; on failure put `old` back and restart again.
fn restart_checked(world: &dyn World, head: &str, exe: &Path, old: &Path, rep: &mut UpdateReport) -> Result<()> {
    if !world.serve_loaded()? {
        rep.lines.push(format!(
            "= {} is not loaded: nothing restarted (`drover timer install` loads it)",
            crate::timer::SERVE
        ));
        return Ok(());
    }
    let short = head.get(..7).unwrap_or(head);
    let checked = world.restart_serve().and_then(|()| world.wait_healthy(head));
    let Err(e) = checked else {
        rep.lines
            .push(format!("✓ restarted {}: healthy on {short}", crate::timer::SERVE));
        return Ok(());
    };
    if !old.exists() {
        return Err(e.context("the new serve is not healthy and there is no old binary to roll back to"));
    }
    std::fs::rename(old, exe).with_context(|| format!("rolling {} back", exe.display()))?;
    let back = world
        .restart_serve()
        .map_or_else(|r| format!("; its restart failed too: {r:#}"), |()| String::new());
    Err(e.context(format!(
        "the new serve is not healthy: rolled back to the old binary{back}"
    )))
}

/// The marker `self-update` writes into an installed UI: the commit it came from.
const UI_MARK: &str = ".drover-ui-build";

fn update_ui(
    world: &dyn World,
    cfg: &Config,
    src: &ReleaseSource,
    channel: &str,
    dry_run: bool,
    rep: &mut UpdateReport,
) -> Result<()> {
    let ui_dir = cfg
        .ui_dir
        .as_deref()
        .ok_or_else(|| anyhow!("[self_update.ui] is set but ui_dir is not"))?;
    if world.in_git(ui_dir) {
        rep.lines.push(format!(
            "= drover-ui: {} is a git checkout; ui_sync_repo keeps it current, no tarball installed",
            ui_dir.display()
        ));
        return Ok(());
    }
    let head = world.head(&src.repo, channel)?;
    let tag = release::tag(channel, &head);
    let live = std::fs::read_to_string(ui_dir.join(UI_MARK)).unwrap_or_default();
    if live.trim() == head {
        rep.lines.push(format!("= drover-ui is at {tag}"));
        return Ok(());
    }
    if dry_run {
        rep.lines
            .push(format!("would install drover-ui {tag} at {}", ui_dir.display()));
        return Ok(());
    }
    let work = sibling(ui_dir, ".update");
    let installed = (|| {
        let tarball = fetch_verified(world, src, &tag, UI_ASSET, &work)?;
        let unpacked = work.join("unpacked");
        std::fs::create_dir_all(&unpacked)?;
        world.untar(&tarball, &unpacked)?;
        let dist = unpacked.join("dist");
        if !dist.join("index.html").is_file() {
            return Err(anyhow!("{UI_ASSET} of {tag} has no dist/index.html"));
        }
        std::fs::write(dist.join(UI_MARK), format!("{head}\n"))?;
        let old = sibling(ui_dir, ".old");
        if old.exists() {
            std::fs::remove_dir_all(&old)?;
        }
        if ui_dir.exists() {
            std::fs::rename(ui_dir, &old).with_context(|| format!("moving {} aside", ui_dir.display()))?;
        }
        std::fs::rename(&dist, ui_dir).with_context(|| format!("swapping {} in", ui_dir.display()))?;
        drop(std::fs::remove_dir_all(&old));
        Ok(())
    })();
    drop(std::fs::remove_dir_all(&work));
    installed?;
    rep.lines
        .push(format!("✓ installed drover-ui {tag} at {}", ui_dir.display()));
    Ok(())
}

fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod 755 {}", path.display()))
}

/// This host: git, `gh`, `tar`, launchd/systemd and the serve's HTTP port.
struct Host<'a> {
    cfg: &'a Config,
    cfg_path: &'a Path,
    opts: &'a UpdateOpts,
}

impl Host<'_> {
    fn timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.self_update.fetch_timeout_secs.max(1))
    }

    fn run(&self, cmd: &mut Command, what: &str) -> Result<String> {
        let out = crate::mirror_watch::run_capture(cmd, self.timeout()).with_context(|| what.to_string())?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(anyhow!("{what} failed ({}): {said}", out.status));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl World for Host<'_> {
    fn head(&self, repo: &str, branch: &str) -> Result<String> {
        release::head(self.cfg, repo, branch)
    }

    fn fetch(&self, src: &ReleaseSource, tag: &str, name: &str, dest: &Path) -> Result<()> {
        Origin::of(self.cfg, src).fetch(tag, name, dest)
    }

    fn version_of(&self, exe: &Path) -> Result<String> {
        self.run(
            Command::new(exe).arg("--version"),
            &format!("{} --version", exe.display()),
        )
    }

    fn untar(&self, tarball: &Path, into: &Path) -> Result<()> {
        let mut cmd = Command::new("tar");
        cmd.arg("-xzf").arg(tarball).arg("-C").arg(into);
        self.run(&mut cmd, "tar -xzf").map(drop)
    }

    fn in_git(&self, dir: &Path) -> bool {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(["rev-parse", "--is-inside-work-tree"]);
        self.run(&mut cmd, "git rev-parse").is_ok_and(|o| o.trim() == "true")
    }

    fn serve_loaded(&self) -> Result<bool> {
        let svc = crate::timer::serve_service(self.cfg, self.cfg_path, &self.opts.exe)?;
        Ok(svc.status()?.loaded)
    }

    fn restart_serve(&self) -> Result<()> {
        crate::timer::serve_service(self.cfg, self.cfg_path, &self.opts.exe)?.restart()?;
        Ok(())
    }

    fn wait_healthy(&self, sha: &str) -> Result<()> {
        let limit = Duration::from_secs(self.cfg.self_update.health_timeout_secs.max(1));
        let start = Instant::now();
        let mut last = String::from("no answer");
        while start.elapsed() < limit {
            match health_sha(&self.cfg.bind) {
                Ok(got) if got == sha => return Ok(()),
                Ok(got) => last = format!("it serves {got}"),
                Err(e) => last = format!("{e:#}"),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err(anyhow!("no healthy serve on {sha} within {}s: {last}", limit.as_secs()))
    }
}

/// The `sha` the serve at `bind` reports on `/api/v1/health` (a wildcard bind is asked on loopback).
fn health_sha(bind: &str) -> Result<String> {
    let addr = bind
        .replacen("0.0.0.0:", "127.0.0.1:", 1)
        .replacen("[::]:", "[::1]:", 1);
    let sock = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow!("{addr} resolves to nothing"))?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        s,
        "GET /api/v1/health HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let mut raw = String::new();
    s.read_to_string(&mut raw)?;
    health_body_sha(&raw)
}

/// The `sha` field of a raw `/api/v1/health` HTTP response.
fn health_body_sha(raw: &str) -> Result<String> {
    let body = raw.split_once("\r\n\r\n").map_or(raw, |(_, b)| b);
    let v: serde_json::Value = serde_json::from_str(body.trim()).context("health is not JSON")?;
    v.get("sha")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("health names no sha (an older build)"))
}

#[cfg(test)]
mod tests;
