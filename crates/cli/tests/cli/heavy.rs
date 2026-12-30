#![cfg(unix)]
use anyhow::{Context, Result};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod remote;

const BIN: &str = env!("CARGO_BIN_EXE_drover");

struct Fixture(PathBuf);
impl Fixture {
    fn make(tag: &str) -> Result<Self> {
        let dir = std::env::temp_dir()
            .canonicalize()?
            .join(format!("drover-exec-{tag}-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let f = Self(dir);
        f.limit(1)?;
        Ok(f)
    }
    fn limit(&self, n: u32) -> Result<()> {
        self.config(n, "127.0.0.1:1")
    }
    fn config(&self, n: u32, bind: &str) -> Result<()> {
        fs::write(
            self.0.join("config.toml"),
            format!(
                r#"state_db="{}"
bind="{bind}"
heavy_commands=true
heavy_shells=["/bin/bash"]
max_heavy_in_flight={n}
[repo.app]
provider="anvil"
slug="app"
heavy=true
[repo.other]
provider="anvil"
slug="other"
heavy=true
"#,
                self.0.join("state.db").display()
            ),
        )?;
        Ok(())
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_remove("DROVER_HEAVY_LEASE")
            .env("HOME", &self.0)
            .current_dir(&self.0)
            .args(["--config", "config.toml", "heavy"]);
        cmd
    }
    fn run(&self, repo: &str) -> Command {
        let mut cmd = self.command();
        cmd.args(["run", "--repo", repo, "--wait-secs", "0", "--"]);
        cmd
    }
    fn shim(&self, tool: &str) -> Result<Command> {
        let bin = self.0.join("state.heavy/bin");
        fs::create_dir_all(&bin)?;
        if !bin.join(tool).exists() {
            symlink(BIN, bin.join(tool))?;
        }
        let mut cmd = Command::new(bin.join(tool));
        cmd.env_remove("DROVER_HEAVY_LEASE")
            .env(
                "PATH",
                std::env::join_paths([&bin, &self.0, Path::new("/usr/bin"), Path::new("/bin")])?,
            )
            .env("DROVER_HEAVY_CONFIG", self.0.join("config.toml"))
            .env("DROVER_HEAVY_REPO", "app")
            .env("DROVER_HEAVY_ROLE", "fix")
            .env("DROVER_HEAVY_ISSUE", "23");
        Ok(cmd)
    }
    fn status(&self) -> Result<serde_json::Value> {
        let out = self.command().arg("status").output()?;
        anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[test]
fn exec_owns_the_slot_until_exit_even_across_processes() -> Result<()> {
    let f = Fixture::make("concurrent")?;
    let mut child = f
        .run("app")
        .args(["/bin/sh", "-c", "echo started; read -r line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut buf = String::new();
    BufReader::new(child.stdout.take().context("stdout")?).read_line(&mut buf)?;
    assert_eq!(buf, "started\n");
    let status = f.status()?;
    assert_eq!(status["active"], 1);
    assert_eq!(status["commands"][0]["pid"], child.id());
    assert!(!status.to_string().contains("nonce"));
    let contender = f
        .run("other")
        .args(["/bin/sh", "-c", "echo should-not-run"])
        .env("DROVER_HEAVY_LEASE", "fake")
        .output()?;
    assert!(!contender.status.success());
    assert_eq!(contender.stdout, Vec::<u8>::new());
    assert_eq!(f.status()?["active"], 1);
    child.kill()?;
    child.wait()?;
    assert_eq!(f.status()?["active"], 0);
    assert!(f.run("other").args(["/bin/sh", "-c", "exit 0"]).status()?.success());
    Ok(())
}

fn executable(p: &Path, body: &str) -> Result<()> {
    fs::write(p, body)?;
    fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
fn shim_covers_a_real_process_tree_and_keeps_exit_codes_and_arguments() -> Result<()> {
    let f = Fixture::make("shim")?;
    executable(
        &f.0.join("cargo"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo fixture; exit 0; fi\nexec rustc \"$@\"\n",
    )?;
    executable(
        &f.0.join("rustc"),
        "#!/bin/sh\n[ \"$DROVER_HEAVY_LEASE\" ] || exit 2\nprintf '%s\\n' \"$@\"\nexit 37\n",
    )?;
    f.shim("rustc")?;
    let shim = || f.shim("cargo");
    let out = shim()?.args(["test", "one arg", "$literal"]).output()?;
    assert_eq!(out.status.code(), Some(37), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, b"test\none arg\n$literal\n");
    assert_eq!(f.status()?["active"], 0);
    f.limit(0)?;
    assert!(shim()?.arg("--version").output()?.status.success());
    assert!(!shim()?
        .arg("build")
        .env("DROVER_HEAVY_LEASE", "fake")
        .output()?
        .status
        .success());
    assert!(!f
        .run("other")
        .args(["/bin/sh", "-c", "exit 0"])
        .output()?
        .status
        .success());
    Ok(())
}

struct Build(String);
impl Drop for Build {
    fn drop(&mut self) {
        drop(Command::new("kill").arg(&self.0).status());
    }
}

#[test]
fn a_killed_runner_leaves_its_running_build_holding_the_slot() -> Result<()> {
    let f = Fixture::make("crash")?;
    let git = |args: &[&str]| -> Result<()> {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(args)
            .current_dir(&f.0)
            .status()?
            .success();
        anyhow::ensure!(ok, "git {args:?}");
        Ok(())
    };
    git(&["init", "-q", "-b", "staging", "repo"])?;
    git(&["-C", "repo", "commit", "-qm", "init", "--allow-empty"])?;
    let fifo = f.0.join("started");
    anyhow::ensure!(Command::new("mkfifo").arg(&fifo).status()?.success(), "mkfifo");
    let config = fs::read_to_string(f.0.join("config.toml"))?.replace(
        "[repo.app]\n",
        &format!(
            "work_dir=\"{dir}/work\"\n[repo.app]\nclone_url=\"{dir}/repo\"\nintegration=\"staging\"\n\
             local_nightly=true\nenv={{TMPDIR=\"{dir}\"}}\n\
             nightly_cmd=\"exec 0</dev/null; echo $$ > {fifo}; exec /bin/sleep 60 </dev/null\"\n",
            dir = f.0.display(),
            fifo = fifo.display(),
        ),
    );
    fs::write(f.0.join("config.toml"), config)?;
    let mut runner = Command::new(BIN)
        .env_remove("DROVER_HEAVY_LEASE")
        .current_dir(&f.0)
        .args(["--config", "config.toml", "jobs", "run", "--repo", "app", "--force"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let build = Build(fs::read_to_string(&fifo)?.trim().to_owned());
    assert_eq!(f.status()?["active"], 1);
    runner.kill()?;
    runner.wait()?;
    assert_eq!(
        f.status()?["active"],
        1,
        "the build still runs, so its slot stays taken"
    );
    let contender = f.run("other").args(["/bin/sh", "-c", "echo should-not-run"]).output()?;
    assert!(!contender.status.success());
    assert_eq!(contender.stdout, Vec::<u8>::new());
    drop(build);
    let released = (0..400).any(|_| f.status().is_ok_and(|s| s["active"] == 0));
    assert!(released, "the slot frees once the build exits");
    assert!(f.run("other").args(["/bin/sh", "-c", "exit 0"]).status()?.success());
    Ok(())
}

#[test]
fn a_login_shell_runs_the_real_tool_once_through_its_wrapper() -> Result<()> {
    let f = Fixture::make("login")?;
    assert_eq!(f.status()?["command_mode"], true);
    let heavy = f.0.join("state.heavy");
    let real = f.0.join("real");
    fs::create_dir(&real)?;
    executable(
        &real.join("cargo"),
        "#!/bin/sh\n[ \"$DROVER_HEAVY_LEASE\" ] || exit 2\necho \"real $*\"\n",
    )?;
    let profile = format!(
        "export PATH=\"{0}:{1}/bin:{0}:$PATH\"\necho loaded\n",
        real.display(),
        heavy.display()
    );
    for name in [".bash_profile", ".zprofile"] {
        fs::write(f.0.join(name), &profile)?;
    }
    for shell in ["/bin/bash", "/bin/zsh"].into_iter().filter(|s| Path::new(s).exists()) {
        let out = Command::new(shell)
            .args(["-lc", "cargo build --locked"])
            .env_clear()
            .env("HOME", &f.0)
            .env("PATH", format!("{}/bin:/usr/bin:/bin", heavy.display()))
            .env("BASH_ENV", heavy.join("path.bash"))
            .env("ZDOTDIR", heavy.join("zsh"))
            .env("DROVER_HEAVY_ZDOTDIR", heavy.join("zsh"))
            .env("DROVER_HEAVY_BIN", heavy.join("bin"))
            .env("DROVER_HEAVY_CONFIG", f.0.join("config.toml"))
            .env("DROVER_HEAVY_REPO", "app")
            .env("DROVER_HEAVY_ROLE", "impl")
            .env("SHLVL", "1")
            .output()?;
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "loaded\nreal build --locked\n",
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

#[test]
fn status_shows_when_the_config_file_and_the_running_service_disagree() -> Result<()> {
    let f = Fixture::make("mismatch")?;
    let alone = f.status()?;
    assert!(alone["service"].is_null());
    assert!(alone["service_error"]
        .as_str()
        .is_some_and(|e| e.contains("127.0.0.1:1")));
    assert_eq!(alone["mismatch"], serde_json::json!([]));

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    f.config(4, &listener.local_addr()?.to_string())?;
    let serve = std::thread::spawn(move || -> Result<()> {
        for (mode, max) in [(false, 8), (true, 4)] {
            let (mut stream, _) = listener.accept()?;
            let request = BufReader::new(&stream)
                .lines()
                .take_while(|line| line.as_ref().is_ok_and(|l| !l.is_empty()))
                .collect::<std::io::Result<Vec<_>>>()?;
            anyhow::ensure!(
                request.first().is_some_and(|l| l.starts_with("GET /api/v1/status ")),
                "{request:?}"
            );
            let body = serde_json::json!({"heavy": {"active": 0, "max": max, "command_mode": mode}});
            std::io::Write::write_all(&mut stream, format!("HTTP/1.0 200 OK\r\n\r\n{body}").as_bytes())?;
        }
        Ok(())
    });
    let out = f.command().arg("status").output()?;
    let stale: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!((&stale["command_mode"], &stale["max"]), (&true.into(), &4.into()));
    assert_eq!(stale["service"]["command_mode"], false);
    assert_eq!(
        stale["mismatch"],
        serde_json::json!([
            "heavy_commands: config file true, running service false",
            "command_mode: config file true, running service false",
            "max: config file 4, running service 8"
        ])
    );
    let said = String::from_utf8(out.stderr)?;
    assert!(said.contains("max: config file 4, running service 8"), "{said}");
    assert_eq!(f.status()?["mismatch"], serde_json::json!([]));
    serve.join().map_err(|_| anyhow::anyhow!("stub service"))??;
    Ok(())
}
