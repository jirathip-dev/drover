#![cfg(unix)]
use anyhow::{Context, Result};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
        fs::write(
            self.0.join("config.toml"),
            format!(
                r#"state_db="{}"
heavy_commands=true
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
            .current_dir(&self.0)
            .args(["--config", "config.toml", "heavy"]);
        cmd
    }
    fn run(&self, repo: &str) -> Command {
        let mut cmd = self.command();
        cmd.args(["run", "--repo", repo, "--wait-secs", "0", "--"]);
        cmd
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
    let bin = f.0.join("state.heavy/bin");
    fs::create_dir_all(&bin)?;
    symlink(BIN, bin.join("cargo"))?;
    symlink(BIN, bin.join("rustc"))?;
    executable(
        &f.0.join("cargo"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo fixture; exit 0; fi\nexec rustc \"$@\"\n",
    )?;
    executable(
        &f.0.join("rustc"),
        "#!/bin/sh\n[ \"$DROVER_HEAVY_LEASE\" ] || exit 2\nprintf '%s\\n' \"$@\"\nexit 37\n",
    )?;
    let shim = || -> Result<Command> {
        let mut cmd = Command::new(bin.join("cargo"));
        cmd.env("PATH", std::env::join_paths([&bin, &f.0])?)
            .env("DROVER_HEAVY_CONFIG", f.0.join("config.toml"))
            .env("DROVER_HEAVY_REPO", "app")
            .env("DROVER_HEAVY_ROLE", "fix")
            .env("DROVER_HEAVY_ISSUE", "23");
        Ok(cmd)
    };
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

/// Stops a stray build if the test fails before it does.
struct Build(String);
impl Drop for Build {
    fn drop(&mut self) {
        drop(Command::new("kill").arg(&self.0).status());
    }
}

/// A one-slot pool: killing the `jobs run` runner while its build (which reset its own stdin) is still running keeps
/// the slot taken, so another repo cannot start until the build itself exits.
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
             local_nightly=true\n\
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
