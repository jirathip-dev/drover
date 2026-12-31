use super::{executable, Fixture};
use anyhow::{Context, Result};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

const RUNNERS: &str = r#"#!/bin/sh
printf '%s\n' "$@" >"$FAKE/call"
[ -z "$DROVER_PRIVATE_NAMES" ] || exit 9
status=$6; shift 7
end() { echo "outcome=$1 exit=$2 $3" >"$status"; exit "$2"; }
case "$(cat "$FAKE/mode")" in
    up) { git for-each-ref; git log --all --format=%B --name-only; } >"$FAKE/got"
        [ ! -f "$FAKE/edit" ] || sh "$FAKE/edit"
        env -i PATH="$FAKE/machine:/usr/bin:/bin" "$@"; end ran $? machine=m1 ;;
    down) "$@"; end ran $? "machine=local why=no VM created" ;;
    lost) echo half; end lost 76 "machine=m1 why=no result from m1" ;;
    hang) trap 'echo >"$FAKE/stopped"; end not-run 143' TERM
        echo started; tail -f /dev/null & wait $! ;;
esac
"#;
const HERE: &str = r#"#!/bin/sh
[ "$DROVER_HEAVY_LEASE" ] || exit 2
echo "here: $(sed -n 's/.*"fell_back":"\([^"]*\)".*/\1/p' "$FAKE/state.heavy/queue.json")"
[ "$1" != build ] || cargo nextest run
"#;
const THERE: &str = "#!/bin/sh\nprintf '%s\\n' \"$@\"\npwd >&2\necho made >made.txt\nexit 3\n";
const PINNED: &str = r#"#!/bin/sh
[ "$1" = list ] || { echo "pinned $*"; exit; }
id=${4:-core/hygiene} on=linux
[ "$id" != mac/app ] || on=macos
echo "{\"jobs\":[{\"gates\":[{\"gate\":{\"id\":\"$id\",\"platform\":\"$on\"}}]}]}"
"#;

impl Fixture {
    fn lane(tag: &str, slots: u32, mode: &str) -> Result<Self> {
        let f = Self::make(tag)?;
        f.remote(slots, "app")?;
        for dir in ["machine", "lanes/app", "work/.gatekeeper"] {
            fs::create_dir_all(f.0.join(dir))?;
        }
        for (path, body) in [
            ("runners", RUNNERS),
            ("cargo", HERE),
            ("gatekeeper", HERE),
            ("machine/cargo", THERE),
            ("work/.gatekeeper/run", PINNED),
            ("work/.gatekeeper/config.toml", "[pin]\nversion = \"1.0.0\"\n"),
        ] {
            executable(&f.0.join(path), body)?;
        }
        fs::write(f.0.join("work/.gitignore"), "target/\n")?;
        f.git(&["init", "-q", "--separate-git-dir", "../lanes/app/repo.git"])?;
        f.commit("init")?;
        f.git(&["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
        f.mode(mode)?;
        Ok(f)
    }
    fn remote(&self, slots: u32, allowed: &str) -> Result<()> {
        self.limit(slots)?;
        let path = self.0.join("config.toml");
        let (dir, app) = (self.0.display(), "[repo.app]\n");
        let more = format!(
            "work_dir=\"{dir}/lanes\"\n[check_runner.runners]\nenabled=true\nrepos=[\"{allowed}\"]\nbin=\"{dir}/runners\"\n\
             {app}private_names=[\"Hooli\"]\nheavy_remote=[\"nextest\", \"gatekeeper\"]\n"
        );
        Ok(fs::write(&path, fs::read_to_string(&path)?.replace(app, &more))?)
    }
    fn mode(&self, mode: &str) -> Result<()> {
        Ok(fs::write(self.0.join("mode"), mode)?)
    }
    fn git(&self, args: &[&str]) -> Result<()> {
        let mut git = Command::new("git");
        git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
        anyhow::ensure!(
            git.args(args).current_dir(self.0.join("work")).status()?.success(),
            "git {args:?}"
        );
        Ok(())
    }
    fn commit(&self, message: &str) -> Result<()> {
        self.git(&["add", "."])?;
        self.git(&["commit", "-qm", message])
    }
    fn lane_command(&self, line: &str) -> Result<Command> {
        let mut words = line.split(' ');
        let mut cmd = self.shim(words.next().context("no tool")?)?;
        cmd.args(words).current_dir(self.0.join("work"));
        cmd.env("FAKE", &self.0).env("DROVER_PRIVATE_NAMES", "Hooli");
        Ok(cmd)
    }
    fn said(&self, line: &str) -> Result<String> {
        Ok(text(&self.lane_command(line)?.output()?.stdout))
    }
    fn stays(&self, line: &str, why: &str) -> Result<()> {
        let said = self.said(line)?;
        assert!(said.starts_with("here: ") && said.contains(why), "{line}: {said}");
        assert!(!self.sent() && !said.contains("Hooli"), "{line}: {said}");
        Ok(())
    }
    fn sent(&self) -> bool {
        fs::remove_file(self.0.join("call")).is_ok()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn started(cmd: &mut Command) -> Result<Child> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().context("stdout")?).read_line(&mut line)?;
    assert_eq!(line, "started\n");
    Ok(child)
}

#[test]
fn a_listed_command_runs_elsewhere_as_typed_and_takes_no_slot() -> Result<()> {
    let f = Fixture::lane("sent", 0, "up")?;
    let args = ["run", "one arg", "it's \"$x\"", ""];
    let out = f.lane_command("cargo nextest")?.args(args).output()?;
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), format!("nextest\n{}\n", args.join("\n")));
    let lane = f.0.join("work");
    assert_eq!(
        text(&out.stderr),
        format!("{}\n", lane.display()),
        "paths are the lane's"
    );
    assert_eq!(fs::read_to_string(f.0.join("work/made.txt"))?, "made\n");
    let call = fs::read_to_string(f.0.join("call"))?;
    let (flags, rest) = call.split_once("\n--status\n").context("no status")?;
    assert_eq!(flags, "run\n--tag\nlinux\n--or-local");
    assert!(rest.ends_with(&format!("\n--\ncargo\nnextest\n{}\n", args.join("\n"))));
    assert!(f.sent());

    assert_eq!(
        f.said("gatekeeper check --gate rust/clippy")?,
        "pinned check --gate rust/clippy\n"
    );
    assert!(f.sent());
    assert_eq!(
        f.said("cargo build")?,
        "",
        "no slot is free for a command that is not listed"
    );
    assert!(!f.sent());
    Ok(())
}

#[test]
fn a_command_that_falls_back_waits_for_a_slot_and_status_says_why() -> Result<()> {
    let f = Fixture::lane("back", 1, "down")?;
    assert_eq!(f.said("cargo nextest run")?, "here: no VM created\n");
    let mut holder = started(f.run("other").args(["/bin/sh", "-c", "echo started; read -r line"]))?;
    let waiting = f.lane_command("cargo nextest run")?.stdout(Stdio::piped()).spawn()?;
    let shown = (0..400).any(|_| {
        f.status().is_ok_and(|s| {
            let of = |c: &serde_json::Value| c["fell_back"] == "no VM created" && c["started_at"].is_null();
            s["active"] == 1 && s["commands"].as_array().is_some_and(|all| all.iter().any(of))
        })
    });
    assert!(shown, "{}", f.status()?);
    drop(holder.stdin.take());
    holder.wait()?;
    assert_eq!(text(&waiting.wait_with_output()?.stdout), "here: no VM created\n");
    f.remote(0, "app")?;
    assert_eq!(
        f.said("cargo nextest run")?,
        "",
        "an outage starts no build without a slot"
    );
    Ok(())
}

#[test]
fn a_lost_connection_is_no_test_result_and_a_stopped_lane_stops_the_run() -> Result<()> {
    let f = Fixture::lane("lost", 1, "lost")?;
    let Output { status, stdout, stderr } = f.lane_command("cargo nextest run")?.output()?;
    assert_eq!((status.code(), text(&stdout).as_str()), (Some(76), "half\n"));
    let said = text(&stderr);
    assert!(
        said.contains("infrastructure error") && said.contains("no result from m1"),
        "{said}"
    );

    let mut deaf = f.lane_command("cargo nextest run")?;
    let mut deaf = deaf.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    drop(deaf.stderr.take());
    let deaf = deaf.wait_with_output()?;
    assert_eq!((deaf.status.code(), text(&deaf.stdout).as_str()), (Some(76), "half\n"));

    f.mode("hang")?;
    let mut lane = started(&mut f.lane_command("cargo nextest run")?)?;
    let status = f.status()?;
    assert_eq!(
        (&status["active"], &status["commands"][0]["tool"]),
        (&0.into(), &"cargo".into())
    );
    assert_eq!(
        status["commands"][0]["runs_on"],
        serde_json::json!({"place": "cloud", "name": "runners"})
    );
    Command::new("kill").arg(lane.id().to_string()).status()?;
    assert_eq!(lane.wait()?.code(), Some(143));
    assert!(Path::exists(&f.0.join("stopped")));
    assert!(f.status()?["commands"].is_null());
    Ok(())
}

#[test]
fn nested_and_unsafe_commands_stay_on_this_host() -> Result<()> {
    let f = Fixture::lane("stay", 1, "up")?;
    f.stays("cargo build", "\nhere: ")?;
    f.stays("cargo nextest run hooli", "in the command")?;
    f.stays("gatekeeper check", "core/hygiene needs the private names")?;
    f.stays("gatekeeper check --gate mac/app", "does not run on Linux")?;
    f.stays(
        "gatekeeper check --gate rust/clippy --base mine",
        "only origin/staging is sent",
    )?;
    f.stays("gatekeeper check --pr-body body.md", "PR body file")?;
    f.remote(1, "other")?;
    f.stays("cargo nextest run", "does not list this repo")
}

#[test]
fn private_files_and_other_checkouts_stay_on_this_host() -> Result<()> {
    let f = Fixture::lane("private", 1, "up")?;
    fs::write(f.0.join("work/.env.local"), "A=1")?;
    f.stays("cargo nextest run", "Git does not ignore `.env.local`")?;
    fs::remove_file(f.0.join("work/.env.local"))?;
    for (file, body) in [
        ("new.txt", "for Hooli"),
        (".gitignore", "target/\nHooli"),
        ("for-hooli.txt", ""),
        ("signing.p12", ""),
    ] {
        fs::write(f.0.join("work").join(file), body)?;
    }
    std::os::unix::fs::symlink("/srv/hooli", f.0.join("work/link"))?;
    let said = f.said("cargo nextest run")?;
    for why in [":new.txt", ":.gitignore", "in the file name", "sensitive-file", ":link"] {
        assert!(said.contains(why), "{why}: {said}");
    }
    f.git(&["stash", "-qu"])?;
    assert!(!f.sent());
    let config = f.0.join("work/.gatekeeper/config.toml");
    fs::write(&config, "pin = \"checkout\"\n")?;
    f.stays(
        "gatekeeper check --gate rust/clippy",
        "would build Gatekeeper on this host",
    )?;
    f.git(&["checkout", "-q", "."])?;
    f.git(&["init", "-q", "../elsewhere"])?;
    let other = f
        .lane_command("cargo nextest run")?
        .current_dir(f.0.join("elsewhere"))
        .output()?;
    assert!(text(&other.stdout).contains("not in a checkout of this lane's repo"));
    assert!(!f.sent());
    let hook = f
        .lane_command("cargo nextest run")?
        .env("GIT_INDEX_FILE", "index")
        .output()?;
    assert!(text(&hook.stdout).contains("such as a hook") && !f.sent());
    assert_eq!(f.said("cargo nextest run")?, "nextest\nrun\n");
    assert!(f.sent());
    Ok(())
}

#[test]
fn only_scanned_files_leave_and_never_the_history_or_a_branch_name() -> Result<()> {
    let f = Fixture::lane("history", 1, "up")?;
    let file = |name: &str| f.0.join("work").join(name);
    fs::write(file(".env"), "A=1")?;
    f.commit("for Hooli")?;
    fs::remove_file(file(".env"))?;
    f.commit("clean")?;
    for branch in ["staging", "hooli"] {
        f.git(&["update-ref", &format!("refs/remotes/origin/{branch}"), "HEAD"])?;
    }
    fs::write(file("mine.txt"), "mine")?;
    assert_eq!(f.said("cargo nextest run")?, "nextest\nrun\n");
    let got = fs::read_to_string(f.0.join("got"))?;
    assert!(
        got.contains("refs/remotes/origin/staging") && got.contains(".gitignore"),
        "{got}"
    );
    assert!(!got.to_lowercase().contains("hooli") && !got.contains(".env"), "{got}");
    assert!(f.sent());

    fs::write(file("mine.txt"), "for Hooli")?;
    f.commit("work")?;
    f.git(&["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
    fs::write(file("mine.txt"), "mine")?;
    assert!(f.said("cargo nextest run")?.contains(":mine.txt") && !f.sent());
    Ok(())
}

#[test]
fn a_private_name_in_the_integration_branch_keeps_the_command_here() -> Result<()> {
    let f = Fixture::lane("ref", 1, "up")?;
    f.git(&["update-ref", "refs/remotes/origin/client/Hooli", "HEAD"])?;
    let (path, app) = (f.0.join("config.toml"), "[repo.app]\n");
    let named = format!("{app}integration=\"client/Hooli\"\n");
    fs::write(&path, fs::read_to_string(&path)?.replace(app, &named))?;
    f.stays("cargo nextest run", "in a ref name")
}

#[test]
fn an_edit_during_the_run_is_not_sent_and_not_lost() -> Result<()> {
    let f = Fixture::lane("edit", 1, "up")?;
    let made = f.0.join("work/made.txt");
    fs::write(
        f.0.join("edit"),
        format!("echo Hooli >'{0}'; ! grep -r Hooli .", made.display()),
    )?;
    let out = f.lane_command("cargo nextest run")?.output()?;
    assert_eq!(
        (out.status.code(), text(&out.stdout).as_str()),
        (Some(76), "nextest\nrun\n")
    );
    assert_eq!(fs::read_to_string(&made)?, "Hooli\n");
    let said = text(&out.stderr);
    let patch = said
        .split_once("they are in ")
        .and_then(|(_, rest)| rest.split_once(": "));
    let patch = fs::read_to_string(patch.context("no patch named")?.0)?;
    assert!(patch.contains("+made") && !patch.contains("Hooli"), "{patch}");
    Ok(())
}
