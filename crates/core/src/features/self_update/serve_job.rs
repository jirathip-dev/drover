use crate::config::Config;
use anyhow::{anyhow, Context, Result};
use farrier_service::{Env, Platform, Runner, Service};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(100);

pub(crate) struct ServeJob {
    svc: Service,
    env: Env,
}

impl ServeJob {
    pub(crate) fn new(env: Env, cfg: &Config, cfg_path: &Path, exe: &Path) -> Result<Self> {
        let svc = crate::timer::serve_service(&env, cfg, cfg_path, exe)?;
        Ok(Self { svc, env })
    }

    pub(crate) fn loaded(&self) -> Result<bool> {
        Ok(self.svc.status()?.loaded)
    }

    pub(crate) fn pid(&self) -> Result<Option<u32>> {
        Ok(self.svc.status()?.pid)
    }

    pub(crate) fn restart(&self) -> Result<()> {
        if self.missing_plist().is_none() {
            return Ok(self.svc.restart()?);
        }
        let (ok, said) = self.launchctl(&["kickstart", "-k", &self.target()])?;
        if ok {
            Ok(())
        } else {
            Err(anyhow!("launchctl kickstart failed: {}", said.trim()))
        }
    }

    pub(crate) fn signature_refused(&self) -> Result<bool> {
        if self.env.platform != Platform::Launchd {
            return Ok(false);
        }
        let (loaded, text) = self.launchctl(&["print", &self.target()])?;
        Ok(loaded && refused_for_signature(&text))
    }

    pub(crate) fn reregister(&self) -> Result<()> {
        if let Some(plist) = self.missing_plist() {
            return Err(anyhow!("{} is missing, so the job was not unloaded", plist.display()));
        }
        let (_, said) = self.launchctl(&["bootout", &self.target()])?;
        let start = Instant::now();
        while self.loaded()? {
            if start.elapsed() >= self.env.limit {
                let secs = self.env.limit.as_secs();
                return Err(anyhow!("still loaded {secs}s after bootout: {}", said.trim()));
            }
            std::thread::sleep(POLL.min(self.env.backoff));
        }
        Ok(self.svc.start()?)
    }

    pub(crate) fn restore(&self) -> Result<()> {
        if self.missing_plist().is_some() {
            self.restart()
        } else {
            self.reregister()
        }
    }

    fn target(&self) -> String {
        format!("gui/{}/{}", self.env.uid, self.svc.label())
    }

    fn missing_plist(&self) -> Option<PathBuf> {
        if self.env.platform != Platform::Launchd {
            return None;
        }
        self.svc.files().into_iter().map(|(p, _)| p).find(|p| !p.is_file())
    }

    fn launchctl(&self, args: &[&str]) -> Result<(bool, String)> {
        let what = || format!("launchctl {}", args.join(" "));
        if let Some(Runner(run)) = &self.env.runner {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            return run("launchctl", &args, self.env.limit).with_context(what);
        }
        let mut cmd = Command::new("launchctl");
        cmd.args(args).env("PATH", &self.env.tools);
        let out = crate::process::run_capture(&mut cmd, self.env.limit).with_context(what)?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Ok((out.status.success(), text))
    }
}

pub(super) fn refused_for_signature(print: &str) -> bool {
    let has = |prefix: &str| print.lines().any(|l| l.trim().starts_with(prefix));
    has("last exit reason = OS_REASON_CODESIGNING") && !has("pid = ")
}
