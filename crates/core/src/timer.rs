//! `drover timer install` / `drover timer status` (#17): drover's per-user jobs as `farrier-service` values,
//! `dev.drover.serve` (kept alive) and, with `[backup]`, `dev.drover.backup`, rendered to launchd plists on macOS and
//! `systemctl --user` units on Linux. Installing is idempotent; a job file someone else wrote is only replaced with
//! `--force`.

use crate::config::Config;
use anyhow::{anyhow, Result};
use farrier_service::{Env, Files, Job, Launchd, Log, ProcessType, Restart, Schedule, Service};
use serde::Serialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// `drover serve`, kept alive.
pub(crate) const SERVE: &str = "dev.drover.serve";
/// `drover backup stream` (Litestream), restarted when it fails.
pub(crate) const BACKUP: &str = "dev.drover.backup";

/// One job's state, as `timer status` and `timer install` print it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct JobRow {
    pub label: String,
    /// `same`, `differs` or `missing`: the job's files against what this build renders.
    pub files: String,
    pub loaded: bool,
    pub pid: Option<u32>,
    /// Why the job manager refuses it (`spawn failed`, a failed unit), if it does.
    pub refused: Option<String>,
    /// What `install` did, or the fix for a job that is not current.
    pub note: String,
}

impl JobRow {
    /// Current: rendered files match and the job is loaded and not refused.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.files == "same" && self.loaded && self.refused.is_none()
    }
}

/// The directory holding `state_db`, where the jobs log.
fn state_dir(cfg: &Config) -> PathBuf {
    cfg.state_db
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// The jobs' `PATH`: `[service] path`, else the binary's folder, `~/.cargo/bin`, Homebrew and the system folders.
fn job_path(cfg: &Config, exe: &Path) -> String {
    if let Some(p) = &cfg.service.path {
        return p.clone();
    }
    let home = crate::config::home_dir();
    let mut dirs: Vec<String> = exe.parent().map(|d| d.display().to_string()).into_iter().collect();
    dirs.push(home.join(".cargo/bin").display().to_string());
    dirs.extend(
        [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .map(String::from),
    );
    dirs.dedup();
    dirs.join(":")
}

/// `exe` and, for a config outside the default path, `--config <path>`.
fn base_argv(exe: &Path, cfg_path: &Path) -> Vec<OsString> {
    let mut argv = vec![exe.as_os_str().to_owned()];
    if cfg_path != Config::default_path() {
        argv.extend(["--config".into(), cfg_path.as_os_str().to_owned()]);
    }
    argv
}

/// `dev.drover.serve`: `drover serve` (bind and `ui_dir` from the config), kept alive, logging to `serve.log`.
fn serve_job(cfg: &Config, cfg_path: &Path, exe: &Path) -> Result<Job> {
    let mut argv = base_argv(exe, cfg_path);
    argv.push("serve".into());
    if let Some(secs) = cfg.service.drive_secs {
        argv.extend(["--drive-secs".into(), secs.to_string().into()]);
    }
    let job = Job::new(SERVE, argv, Schedule::KeepAlive(Restart::Always))?
        .path(&job_path(cfg, exe))
        .log(Log::File(state_dir(cfg).join("serve.log")))
        .launchd(Launchd {
            process_type: ProcessType::Interactive,
            abandon_process_group: false,
        });
    Ok(job)
}

/// `dev.drover.backup`: `drover backup stream`, restarted on failure; Litestream's own children outlive a stop.
fn backup_job(cfg: &Config, cfg_path: &Path, exe: &Path) -> Result<Job> {
    let mut argv = base_argv(exe, cfg_path);
    argv.extend(["backup".into(), "stream".into()]);
    let job = Job::new(BACKUP, argv, Schedule::KeepAlive(Restart::OnFailure))?
        .path(&job_path(cfg, exe))
        .log(Log::File(state_dir(cfg).join("backup.log")))
        .launchd(Launchd {
            process_type: ProcessType::Interactive,
            abandon_process_group: true,
        });
    Ok(job)
}

/// Every job this config runs: serve, and backup when `[backup]` is set.
pub(crate) fn jobs(cfg: &Config, cfg_path: &Path, exe: &Path) -> Result<Vec<Job>> {
    if !exe.is_absolute() {
        return Err(anyhow!("{} is not an absolute path", exe.display()));
    }
    let mut jobs = vec![serve_job(cfg, cfg_path, exe)?];
    if cfg.backup.is_some() {
        jobs.push(backup_job(cfg, cfg_path, exe)?);
    }
    Ok(jobs)
}

/// The serve job on this host, for `self-update`'s restart.
pub(crate) fn serve_service(cfg: &Config, cfg_path: &Path, exe: &Path) -> Result<Service> {
    Ok(Service::new(serve_job(cfg, cfg_path, exe)?, &Env::host()?))
}

fn files_word(f: Files) -> &'static str {
    match f {
        Files::Same => "same",
        Files::Differs => "differs",
        Files::Missing => "missing",
    }
}

fn row(svc: &Service, note: String) -> Result<JobRow> {
    let st = svc.status()?;
    let files = files_word(st.files).to_string();
    let note = if !note.is_empty() {
        note
    } else if st.files == Files::Differs {
        "other contents: `drover timer install --force` replaces them".into()
    } else if st.files == Files::Missing || !st.loaded {
        "`drover timer install` writes and loads it".into()
    } else if st.refused.is_some() {
        format!("refused: {}", svc.commands().load)
    } else {
        String::new()
    };
    Ok(JobRow {
        label: svc.label().to_string(),
        files,
        loaded: st.loaded,
        pid: st.pid,
        refused: st.refused,
        note,
    })
}

/// Each job's state against this build, on host `env`.
pub(crate) fn status_in(env: &Env, cfg: &Config, cfg_path: &Path, exe: &Path) -> Result<Vec<JobRow>> {
    jobs(cfg, cfg_path, exe)?
        .into_iter()
        .map(|j| row(&Service::new(j, env), String::new()))
        .collect()
}

/// Write and load each job on host `env`; a job file with other contents is kept unless `force`.
pub(crate) fn install_in(env: &Env, cfg: &Config, cfg_path: &Path, exe: &Path, force: bool) -> Result<Vec<JobRow>> {
    let mut rows = Vec::new();
    for job in jobs(cfg, cfg_path, exe)? {
        let svc = Service::new(job, env);
        if svc.status()?.files == Files::Differs && !force {
            rows.push(row(
                &svc,
                "kept: it has other contents; `--force` replaces them".into(),
            )?);
            continue;
        }
        let note = match svc.install() {
            Ok(done) => done.to_string(),
            Err(e) => format!("{e} → {}", svc.commands().load),
        };
        rows.push(row(&svc, note)?);
    }
    Ok(rows)
}

/// `drover timer status` on this host.
pub fn status(cfg: &Config, cfg_path: &Path, exe: &Path) -> Result<Vec<JobRow>> {
    status_in(&Env::host()?, cfg, cfg_path, exe)
}

/// `drover timer install [--force]` on this host.
pub fn install(cfg: &Config, cfg_path: &Path, exe: &Path, force: bool) -> Result<Vec<JobRow>> {
    install_in(&Env::host()?, cfg, cfg_path, exe, force)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BackupConfig;
    use farrier_service::{Platform, Runner};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("drover-timer-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&d));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A launchd host over `home` whose `launchctl` records calls and reports a job loaded once bootstrapped.
    fn launchd(home: &Path) -> (Env, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let loaded = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&calls);
        let run = move |tool: &str, args: &[String], _: Duration| {
            log.lock().unwrap().push(format!("{tool} {}", args.join(" ")));
            let mut up = loaded.lock().unwrap();
            let target = args.last().cloned().unwrap_or_default();
            Ok(match args.first().map(String::as_str) {
                Some("bootstrap") => {
                    up.push(target);
                    (true, String::new())
                }
                Some("print") => {
                    let on = up
                        .iter()
                        .any(|p| p.ends_with(&format!("{}.plist", target.rsplit('/').next().unwrap())));
                    (
                        on,
                        if on {
                            "pid = 42\n".into()
                        } else {
                            "Could not find service".into()
                        },
                    )
                }
                _ => (true, String::new()),
            })
        };
        let env = Env {
            platform: Platform::Launchd,
            home: home.to_path_buf(),
            config_home: home.join(".config"),
            uid: 501,
            tools: "/usr/bin:/bin".into(),
            backoff: Duration::ZERO,
            runner: Some(Runner(Arc::new(run))),
            limit: Duration::from_secs(5),
        };
        (env, calls)
    }

    fn cfg(home: &Path, backup: bool) -> Config {
        let mut c = Config {
            state_db: home.join("state/drover.db"),
            ..Config::default()
        };
        c.service.path = Some("/usr/bin:/bin".into());
        if backup {
            c.backup = Some(BackupConfig {
                bucket: "b".into(),
                endpoint: "e".into(),
                access_key_file: "a".into(),
                secret_key_file: "s".into(),
                ssec_key_file: "k".into(),
                sync_interval: "1m".into(),
                extra_dbs: Vec::new(),
            });
        }
        c
    }

    #[test]
    fn serve_and_backup_render_to_plists_with_config_and_logs() -> Result<()> {
        let home = temp("render");
        let (env, _) = launchd(&home);
        let c = cfg(&home, true);
        let exe = Path::new("/opt/drover/bin/drover");
        let jobs = jobs(&c, &home.join("drover.toml"), exe)?;
        assert_eq!(jobs.len(), 2);
        let files: Vec<_> = jobs.into_iter().map(|j| Service::new(j, &env).files()).collect();
        let (path, serve) = &files[0][0];
        assert!(path.ends_with("Library/LaunchAgents/dev.drover.serve.plist"));
        for want in [
            "<string>/opt/drover/bin/drover</string>",
            "<string>--config</string>",
            "<string>serve</string>",
        ] {
            assert!(serve.contains(want), "{want} missing in {serve}");
        }
        assert!(serve.contains("serve.log"));
        let (_, backup) = &files[1][0];
        assert!(backup.contains("<string>stream</string>") && backup.contains("AbandonProcessGroup"));
        assert!(backup.contains("SuccessfulExit"));
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn no_backup_config_means_serve_only_and_relative_exe_is_refused() -> Result<()> {
        let home = temp("serve-only");
        let c = cfg(&home, false);
        assert_eq!(jobs(&c, &Config::default_path(), Path::new("/x/drover"))?.len(), 1);
        assert!(jobs(&c, &Config::default_path(), Path::new("drover")).is_err());
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn install_is_idempotent_and_status_reads_it_back() -> Result<()> {
        let home = temp("install");
        let (env, calls) = launchd(&home);
        let c = cfg(&home, true);
        let (cp, exe) = (home.join("drover.toml"), Path::new("/opt/drover/bin/drover"));
        let before = status_in(&env, &c, &cp, exe)?;
        assert!(before.iter().all(|r| r.files == "missing" && !r.ok()));
        let first = install_in(&env, &c, &cp, exe, false)?;
        assert!(first.iter().all(JobRow::ok), "{first:?}");
        let loads =
            |calls: &Mutex<Vec<String>>| calls.lock().unwrap().iter().filter(|c| c.contains("bootstrap")).count();
        assert_eq!(loads(&calls), 2);
        let again = install_in(&env, &c, &cp, exe, false)?;
        assert!(again.iter().all(|r| r.ok() && r.note == "unchanged"), "{again:?}");
        assert_eq!(loads(&calls), 2, "a second install loads nothing");
        assert!(status_in(&env, &c, &cp, exe)?.iter().all(JobRow::ok));
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn a_foreign_plist_is_kept_without_force() -> Result<()> {
        let home = temp("foreign");
        let (env, _) = launchd(&home);
        let c = cfg(&home, false);
        let (cp, exe) = (home.join("drover.toml"), Path::new("/opt/drover/bin/drover"));
        let plist = home.join("Library/LaunchAgents/dev.drover.serve.plist");
        std::fs::create_dir_all(plist.parent().unwrap())?;
        std::fs::write(&plist, "hand-written")?;
        let kept = install_in(&env, &c, &cp, exe, false)?;
        assert_eq!(kept[0].files, "differs");
        assert_eq!(std::fs::read_to_string(&plist)?, "hand-written");
        let forced = install_in(&env, &c, &cp, exe, true)?;
        assert!(forced[0].ok(), "{forced:?}");
        assert!(std::fs::read_to_string(&plist)?.contains("dev.drover.serve"));
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }
}
