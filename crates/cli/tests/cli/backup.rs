use anyhow::{anyhow, ensure, Result};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::Duration;

const LITESTREAM: &str = r#"
$| = 1;
sub note { open(my $f, '>>', "$ENV{HOME}/$_[0]") or exit 1; print $f "$$\n"; close($f); }
$SIG{TERM} = sub { select(undef, undef, undef, 0.3); note('ended'); exit 0; };
note('started');
print qq(level=DEBUG msg="ltx file uploaded" db=state.db\n);
print qq(level=ERROR msg="sync error" db=state.db error="database is locked"\n);
print qq(level=INFO msg="litestream started"\n);
for (1 .. 6000) { last unless -e "$ENV{HOME}/started"; select(undef, undef, undef, 0.1); }
"#;
const END_WAIT: Duration = Duration::from_secs(60);

struct Host(PathBuf);

impl Host {
    fn new(name: &str) -> Result<Self> {
        let dir = std::env::temp_dir()
            .canonicalize()?
            .join(format!("drover-backup-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bin"))?;
        let host = Self(dir);
        std::fs::copy("/usr/bin/perl", host.0.join("bin/litestream"))?;
        std::fs::write(host.0.join("replicate"), LITESTREAM)?;
        std::fs::write(host.0.join("key"), "secret")?;
        host.configure("b", "")?;
        Ok(host)
    }

    fn configure(&self, bucket: &str, extra: &str) -> Result<()> {
        let config = format!(
            "state_db=\"{0}/state.db\"\nshed_socket=\"{0}/none.sock\"\n[backup]\nbucket=\"{bucket}\"\nendpoint=\"e\"\n\
             access_key_file=\"{0}/key\"\nsecret_key_file=\"{0}/key\"\nssec_key_file=\"{0}/key\"\n{extra}",
            self.0.display()
        );
        Ok(std::fs::write(self.0.join("config.toml"), config)?)
    }

    fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(&self.0)
            .env_remove("DROVER_MANAGED_LANE")
            .env("HOME", &self.0)
            .env("PATH", format!("{}/bin:/usr/bin:/bin", self.0.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn stream(&self) -> Result<Running> {
        Running::begun(self.spawn_stream()?)
    }

    fn settings(&self) -> PathBuf {
        self.0.join(".config/drover/backup/litestream.yml")
    }

    fn spawn_stream(&self) -> Result<Child> {
        self.spawn_backup("stream")
    }

    fn spawn_backup(&self, what: &str) -> Result<Child> {
        self.drover(&["backup", what])
    }

    fn drover(&self, args: &[&str]) -> Result<Child> {
        let mut cmd = self.command(Path::new(env!("CARGO_BIN_EXE_drover")));
        cmd.arg("--config").arg(self.0.join("config.toml"));
        Ok(cmd.args(args).spawn()?)
    }

    fn litestream(&self, config: &str) -> Result<Running> {
        let mut cmd = self.command(&self.0.join("bin/litestream"));
        cmd.args(["replicate", "-config"]).arg(self.0.join(config));
        Running::begun(cmd.spawn()?)
    }

    fn pids(&self, file: &str) -> Vec<u32> {
        let text = std::fs::read_to_string(self.0.join(file)).unwrap_or_default();
        text.lines().filter_map(|l| l.parse().ok()).collect()
    }
}

struct Running {
    process: Child,
    log: BufReader<ChildStdout>,
    seen: String,
}

impl Running {
    fn begun(mut process: Child) -> Result<Self> {
        let out = process.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let (mut log, mut seen) = (BufReader::new(out), String::new());
        while !seen.contains("litestream started") {
            if log.read_line(&mut seen)? == 0 {
                let said = process.wait_with_output()?.stderr;
                return Err(anyhow!("it ended early: {seen}{}", String::from_utf8_lossy(&said)));
            }
        }
        Ok(Self { process, log, seen })
    }

    fn wait_for_restart(&mut self) -> Result<()> {
        let mut line = String::new();
        while !line.contains("litestream started") {
            line.clear();
            ensure!(self.log.read_line(&mut line)? > 0, "it did not start litestream again");
            self.seen.push_str(&line);
        }
        Ok(())
    }

    fn stop(mut self, name: &str) -> Result<(Option<i32>, String, String)> {
        signal(name, self.process.id())?;
        self.log.read_to_string(&mut self.seen)?;
        let mut said = String::new();
        if let Some(mut err) = self.process.stderr.take() {
            err.read_to_string(&mut said)?;
        }
        let code = self.process.wait()?.code();
        Ok((code, std::mem::take(&mut self.seen), said))
    }

    fn ends_within(&mut self, wait: Duration) -> Result<ExitStatus> {
        let mut held = self.process.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;
        let (ended, end) = std::sync::mpsc::channel();
        std::thread::spawn(move || ended.send(held.read_to_end(&mut Vec::new())));
        let pid = self.process.id();
        end.recv_timeout(wait)
            .map_err(|_| anyhow!("pid {pid} still runs after {wait:?}"))??;
        Ok(self.process.wait()?)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        drop(self.process.kill());
        drop(self.process.wait());
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn signal(name: &str, pid: u32) -> Result<()> {
    Command::new("kill")
        .args([&format!("-{name}"), &pid.to_string()])
        .stderr(Stdio::null())
        .status()?;
    Ok(())
}

fn alive(pid: u32) -> bool {
    let ps = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output();
    ps.is_ok_and(|o| {
        let stat = String::from_utf8_lossy(&o.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    })
}

#[test]
fn a_failed_test_leaves_no_litestream_behind_wherever_it_started() -> Result<()> {
    let host = Host::new("cleanup")?;
    let sub = host.0.join("sub");
    std::fs::create_dir(&sub)?;
    std::fs::copy(host.0.join("replicate"), sub.join("replicate"))?;
    let start = || -> Result<Running> {
        let mut cmd = host.command(&host.0.join("bin/litestream"));
        Running::begun(cmd.current_dir(&sub).arg("replicate").spawn()?)
    };
    let mut guarded = start()?;
    let mut unguarded = start()?;
    let pid = guarded.process.id();
    assert_eq!(host.pids("started"), [pid, unguarded.process.id()]);
    assert!(guarded.ends_within(Duration::ZERO).is_err(), "the wait has an end");
    drop(guarded);
    assert!(!alive(pid), "its guard ends it");
    drop(host);
    unguarded.ends_within(END_WAIT)?;
    Ok(())
}

#[test]
fn the_cleanup_spares_a_process_that_only_has_a_number_from_the_list() -> Result<()> {
    let host = Host::new("reused")?;
    let mut stranger = Command::new("sleep").arg("20").spawn()?;
    std::fs::write(host.0.join("started"), format!("{}\n", stranger.id()))?;
    let folder = host.0.clone();
    drop(host);
    let spared = alive(stranger.id());
    stranger.kill()?;
    stranger.wait()?;
    assert!(spared && !folder.exists(), "only the folder goes");
    Ok(())
}

#[test]
fn a_stopped_stream_ends_its_litestream_and_waits_for_it() -> Result<()> {
    for name in ["TERM", "HUP"] {
        let host = Host::new(name)?;
        let stream = host.stream()?;
        let child = host.pids("started");
        let (code, log, said) = stream.stop(name)?;
        assert_eq!(host.pids("ended"), child, "{name}: it got time for its last upload");
        assert!(child.len() == 1 && !child.iter().any(|pid| alive(*pid)), "{name}");
        assert_eq!(code, Some(143), "{said}");
        assert!(log.contains("sync error") && !log.contains("DEBUG"), "{log}");
        let status = std::fs::read_to_string(host.0.join("backup-status.json"))?;
        assert!(status.contains("database is locked"), "{status}");
    }
    Ok(())
}

#[test]
fn a_start_ends_the_litestream_of_a_killed_stream_and_no_other() -> Result<()> {
    let host = Host::new("leftover")?;
    let other = host.litestream("other.yml")?;
    let mut killed = host.stream()?;
    killed.process.kill()?;
    killed.process.wait()?;
    let leftover = *host.pids("started").get(1).ok_or_else(|| anyhow!("no leftover"))?;
    assert!(alive(leftover), "a killed stream cannot end its child");

    let next = host.stream()?;
    let child = *host.pids("started").get(2).ok_or_else(|| anyhow!("no child"))?;
    assert_eq!(host.pids("ended"), [leftover], "it ended before the new one started");
    assert!(!alive(leftover) && alive(child) && alive(other.process.id()));
    let (_, _, said) = next.stop("TERM")?;
    assert!(said.contains(&format!("pid {leftover}")), "{said}");
    assert!(
        alive(other.process.id()),
        "a litestream with other settings is left alone"
    );
    other.stop("TERM")?;
    Ok(())
}

#[test]
fn a_restart_first_ends_a_litestream_that_started_in_the_meantime() -> Result<()> {
    let host = Host::new("restart")?;
    let mut stream = host.stream()?;
    let intruder = host.litestream(".config/drover/backup/litestream.yml")?;
    let named_alike = host.litestream(".config/drover/backup/litestream.yml old")?;
    let first = *host.pids("started").first().ok_or_else(|| anyhow!("no child"))?;
    signal("KILL", first)?;
    stream.wait_for_restart()?;
    let child = *host.pids("started").get(3).ok_or_else(|| anyhow!("no restart"))?;
    assert_eq!(
        host.pids("ended"),
        [intruder.process.id()],
        "it ended before the restart"
    );
    assert!(alive(child) && alive(named_alike.process.id()));
    stream.stop("TERM")?;
    named_alike.stop("TERM")?;
    Ok(())
}

#[test]
fn a_second_stream_is_refused_and_leaves_the_first_alone() -> Result<()> {
    let host = Host::new("second")?;
    let first = host.stream()?;
    let second = host.spawn_stream()?.wait_with_output()?;
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(!second.status.success() && said.contains("already runs"), "{said}");
    let started = host.pids("started");
    assert!(started.len() == 1 && started.iter().all(|pid| alive(*pid)));
    first.stop("TERM")?;
    Ok(())
}

#[test]
fn a_running_stream_keeps_its_own_settings() -> Result<()> {
    let host = Host::new("settings")?;
    let mut stream = host.stream()?;
    let own = std::fs::read_to_string(host.settings())?;
    host.configure("other", "")?;
    let install = host.spawn_backup("install")?.wait_with_output()?;
    let said = String::from_utf8_lossy(&install.stderr);
    assert!(!install.status.success() && said.contains("already runs"), "{said}");
    assert_eq!(std::fs::read_to_string(host.settings())?, own);

    std::fs::write(host.settings(), "dbs: []\n")?;
    let first = *host.pids("started").first().ok_or_else(|| anyhow!("no child"))?;
    signal("KILL", first)?;
    stream.wait_for_restart()?;
    assert_eq!(
        std::fs::read_to_string(host.settings())?,
        own,
        "restored for the restart"
    );
    stream.stop("TERM")?;

    let install = host.spawn_backup("install")?.wait_with_output()?;
    let settings = std::fs::read_to_string(host.settings())?;
    assert!(
        install.status.success() && settings.contains("bucket: \"other\""),
        "{settings}"
    );
    Ok(())
}

#[test]
fn a_database_named_like_the_status_file_is_left_untouched() -> Result<()> {
    let host = Host::new("overlap")?;
    let db = host.0.join("backup-status.json");
    std::fs::write(&db, "SQLite format 3")?;
    host.configure("b", &format!("extra_dbs=[\"{}\"]\n", db.display()))?;
    let refused = host.spawn_stream()?.wait_with_output()?;
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success() && said.contains("cannot stream"), "{said}");
    assert_eq!(std::fs::read_to_string(&db)?, "SQLite format 3");
    assert!(host.pids("started").is_empty() && !host.settings().exists());
    Ok(())
}

#[test]
fn a_file_behind_a_link_at_an_unfinished_status_is_left_untouched() -> Result<()> {
    let host = Host::new("status-link")?;
    let precious = host.0.join("precious");
    std::fs::write(&precious, "keep me")?;
    for name in ["backup-status.json", "backup-status.json.tmp"] {
        std::os::unix::fs::symlink(&precious, host.0.join(name))?;
    }
    host.stream()?.stop("TERM")?;
    assert_eq!(std::fs::read_to_string(&precious)?, "keep me");
    let status = std::fs::read_to_string(host.0.join("backup-status.json"))?;
    assert!(status.contains("database is locked"), "{status}");
    Ok(())
}

#[test]
fn a_link_without_an_end_is_a_configuration_error() -> Result<()> {
    let host = Host::new("endless-link")?;
    std::os::unix::fs::symlink("loop/sub", host.0.join("loop"))?;
    host.configure("b", &format!("extra_dbs=[\"{}/loop\"]\n", host.0.display()))?;
    for what in ["install", "stream"] {
        let refused = host.spawn_backup(what)?.wait_with_output()?;
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(
            refused.status.code() == Some(1) && said.contains("symbolic links"),
            "{said}"
        );
    }
    let doctor = host.drover(&["doctor"])?.wait_with_output()?;
    let rows = String::from_utf8_lossy(&doctor.stdout);
    assert!(
        doctor.status.code().is_some() && rows.contains("symbolic links"),
        "{rows}"
    );
    Ok(())
}

fn is_counted_and_ended(name: &str, works_in: &str, config: &str) -> Result<()> {
    let host = Host::new(name)?;
    let stream = host.stream()?;
    let sub = host.0.join("sub");
    std::fs::create_dir(&sub)?;
    std::fs::copy(host.0.join("replicate"), sub.join("replicate"))?;
    std::fs::hard_link(host.settings(), host.0.join("hard.yml"))?;
    std::fs::write(sub.join("hard.yml"), "dbs: []\n")?;
    let start = |works_in: &Path, config: &Path| -> Result<Running> {
        let mut cmd = host.command(&host.0.join("bin/litestream"));
        cmd.current_dir(works_in).args(["replicate", "-config"]).arg(config);
        Running::begun(cmd.spawn()?)
    };
    let other = start(&sub, Path::new("hard.yml"))?;
    let config = config.replace("HOST", &host.0.display().to_string());
    let mut copy = start(&host.0.join(works_in), Path::new(&config))?;
    let doctor = host.drover(&["doctor"])?.wait_with_output()?;
    let rows = String::from_utf8_lossy(&doctor.stdout);
    assert!(rows.contains("more than one litestream"), "{rows}");
    stream.stop("TERM")?;

    let next = host.stream()?;
    assert!(
        copy.ends_within(END_WAIT)?.success(),
        "it was told to end before the start"
    );
    let (_, _, said) = next.stop("TERM")?;
    assert!(said.contains(&format!("pid {}", copy.process.id())), "{said}");
    assert!(
        alive(other.process.id()),
        "the same name in another folder is another file"
    );
    other.stop("TERM")?;
    Ok(())
}

#[test]
fn a_copy_that_uses_a_hard_link_to_the_settings_is_counted_and_ended() -> Result<()> {
    is_counted_and_ended("hard-link", "", "HOST/hard.yml")
}

#[test]
fn a_copy_that_uses_a_relative_path_to_the_settings_is_counted_and_ended() -> Result<()> {
    is_counted_and_ended("relative", "sub", "../.config/drover/backup/litestream.yml")
}

#[test]
fn a_copy_that_uses_a_relative_path_to_a_hard_link_is_counted_and_ended() -> Result<()> {
    is_counted_and_ended("relative-link", "", "hard.yml")
}

#[test]
fn a_litestream_with_the_settings_in_its_environment_stops_the_start() -> Result<()> {
    let host = Host::new("environment")?;
    let bare = |config: Option<PathBuf>| -> Result<Running> {
        let mut cmd = host.command(&host.0.join("bin/litestream"));
        cmd.arg("replicate").env_remove("LITESTREAM_CONFIG");
        Running::begun(cmd.envs(config.map(|c| ("LITESTREAM_CONFIG", c))).spawn()?)
    };
    let default = bare(None)?;
    host.stream()?.stop("TERM")?;
    let started = host.pids("started").len();
    let hidden = bare(Some(host.settings()))?;
    let refused = host.spawn_stream()?.wait_with_output()?;
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains(&format!("(pid {})", hidden.process.id())),
        "{said}"
    );
    assert_eq!(host.pids("started").len(), started + 1, "nothing was started");
    assert!(alive(hidden.process.id()) && alive(default.process.id()));
    hidden.stop("TERM")?;
    default.stop("TERM")?;
    Ok(())
}

#[test]
fn a_litestream_with_an_argument_terminator_stops_the_start() -> Result<()> {
    let host = Host::new("terminator")?;
    let mut cmd = host.command(&host.0.join("bin/litestream"));
    cmd.args(["replicate", "-config"]).arg(host.settings()).arg("--");
    let copy = Running::begun(cmd.spawn()?)?;
    let pid = copy.process.id();
    let status = host.0.join("backup-status.json");
    std::fs::write(&status, r#"{"databases":{}}"#)?;
    let refused = host.spawn_stream()?.wait_with_output()?;
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains(&format!("pid {pid}")),
        "{said}"
    );
    assert!(alive(pid) && host.pids("started") == [pid], "it is named, not ended");
    assert_eq!(
        std::fs::read_to_string(&status)?,
        r#"{"databases":{}}"#,
        "a refused start is no start"
    );
    copy.stop("TERM")?;
    Ok(())
}

#[test]
fn a_key_named_like_the_status_file_is_left_untouched() -> Result<()> {
    let host = Host::new("key-overlap")?;
    let key = host.0.join("backup-status.json");
    std::fs::rename(host.0.join("key"), &key)?;
    std::os::unix::fs::symlink(&key, host.0.join("key"))?;
    for what in ["install", "stream"] {
        let refused = host.spawn_backup(what)?.wait_with_output()?;
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success() && said.contains("move the key"), "{said}");
    }
    assert_eq!(std::fs::read_to_string(&key)?, "secret");
    assert!(host.pids("started").is_empty() && !host.settings().exists());
    Ok(())
}

#[test]
fn a_restart_keeps_the_first_start_and_another_bucket_begins_anew() -> Result<()> {
    let host = Host::new("history")?;
    let status = host.0.join("backup-status.json");
    let database = || -> Result<serde_json::Value> {
        let all: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&status)?)?;
        Ok(all["databases"]["state.db"].clone())
    };
    host.stream()?.stop("TERM")?;
    let mut old = database()?;
    old["first_started_at"] = 7.into();
    std::fs::write(
        &status,
        serde_json::json!({ "databases": { "state.db": old } }).to_string(),
    )?;

    host.stream()?.stop("TERM")?;
    let kept = database()?;
    assert_eq!(
        (&kept["first_started_at"], &kept["reading"]["count"]),
        (&7.into(), &2.into())
    );

    host.configure("other", "")?;
    host.stream()?.stop("TERM")?;
    let anew = database()?;
    assert!(anew["first_started_at"].as_i64() > Some(7), "{anew}");
    assert_eq!(
        (&anew["reading"]["count"], &anew["origin"]["bucket"]),
        (&1.into(), &"other".into())
    );
    Ok(())
}

#[test]
fn a_database_that_litestream_finds_in_the_place_of_the_status_is_left_untouched() -> Result<()> {
    let host = Host::new("climbing-database")?;
    std::fs::create_dir_all(host.0.join("elsewhere/sub"))?;
    std::os::unix::fs::symlink(host.0.join("elsewhere/sub"), host.0.join("link"))?;
    let db = host.0.join("backup-status.json");
    std::fs::write(&db, "SQLite format 3")?;
    let extra = format!("extra_dbs=[\"{}/link/../backup-status.json\"]\n", host.0.display());
    host.configure("b", &extra)?;
    for what in ["install", "stream"] {
        let refused = host.spawn_backup(what)?.wait_with_output()?;
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(
            !refused.status.success() && said.contains("Litestream would use"),
            "{said}"
        );
    }
    assert_eq!(std::fs::read_to_string(&db)?, "SQLite format 3");
    assert!(host.pids("started").is_empty() && !host.settings().exists());
    Ok(())
}

#[test]
fn only_a_litestream_that_reads_these_settings_through_a_link_is_ended() -> Result<()> {
    let host = Host::new("climbing-settings")?;
    ensure!(host.spawn_backup("install")?.wait()?.success(), "no settings");
    let ours = host.0.join(".config/drover/backup");
    let foreign = host.0.join("foreign");
    for folder in [&ours, &foreign] {
        std::fs::create_dir_all(folder.join("sub"))?;
        std::fs::copy(host.0.join("replicate"), folder.join("sub/replicate"))?;
    }
    std::fs::write(foreign.join("litestream.yml"), "dbs: []\n")?;
    std::os::unix::fs::symlink(ours.join("sub"), foreign.join("link"))?;
    std::os::unix::fs::symlink(foreign.join("sub"), ours.join("link"))?;
    let start = |works_in: &Path, config: &Path| -> Result<Running> {
        let mut cmd = host.command(&host.0.join("bin/litestream"));
        cmd.current_dir(works_in).env("PWD", works_in);
        Running::begun(cmd.args(["replicate", "-config"]).arg(config).spawn()?)
    };
    let both = |folder: &Path| -> Result<[Running; 2]> {
        let link = folder.join("link");
        let whole = start(&host.0, &link.join("../litestream.yml"))?;
        Ok([whole, start(&link, Path::new("../litestream.yml"))?])
    };
    let others = both(&foreign)?;
    let copies = both(&ours)?;
    let (_, _, said) = host.stream()?.stop("TERM")?;
    for mut copy in copies {
        assert!(
            copy.ends_within(END_WAIT)?.success(),
            "it was told to end before the start"
        );
        assert!(said.contains(&format!("pid {}", copy.process.id())), "{said}");
    }
    for other in others {
        assert!(alive(other.process.id()), "it replicates another database: {said}");
        other.stop("TERM")?;
    }
    Ok(())
}
