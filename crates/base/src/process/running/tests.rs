use super::{answered, end_leftovers, list, settle, Leftovers, Now, Process, Run, Running, Unsettled, RECORD};
use crate::lockfile::wait_within;
use crate::scratch::ScratchDir;
use anyhow::{bail, ensure, Context, Result};
use rustix::process::{kill_process, Signal};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

const LONG_AGO: &str = "Thu-Jan-1-00.00.00-1970";
const BROKEN_PS: &str = "DROVER_TEST_BROKEN_PS";

pub(super) struct Rig {
    pub(super) dir: ScratchDir,
    pub(super) cwd: PathBuf,
}

impl Rig {
    pub(super) fn new(label: &str) -> Result<Self> {
        let dir = ScratchDir::new(label)?;
        let (cwd, git) = (dir.join("demo/issue-7"), dir.join("demo/repo.git/worktrees/issue-7"));
        std::fs::create_dir_all(&cwd)?;
        std::fs::create_dir_all(&git)?;
        std::fs::write(cwd.join(".git"), format!("gitdir: {}\n", git.display()))?;
        Ok(Self { dir, cwd })
    }

    pub(super) fn work(&self, name: &str) -> String {
        format!(
            "trap 'echo {name} >>order; exit 143' TERM; touch {name}; i=0; \
             while [ -d '{}' ] && [ $i -lt 600 ]; do i=$((i+1)); sleep 0.1; done",
            self.dir.display()
        )
    }

    fn start(&self, running: &Running, script: &str) -> Result<Child> {
        let mut sh = Command::new("sh");
        sh.args(["-c", &format!("{RECORD}{script}")]).envs(running.envs());
        Ok(sh.current_dir(&self.cwd).process_group(0).spawn()?)
    }

    fn look(&self) -> Result<Leftovers> {
        end_leftovers(&self.dir, &|_| false)
    }

    fn ended(&self) -> Result<usize> {
        let left = self.look()?;
        ensure!(left.unsettled.is_empty(), "{:?}", left.unsettled);
        Ok(left.ended)
    }

    fn refuses(&self, why: &str) -> Result<()> {
        let err = Running::begin(&self.cwd).err().context("a check could start")?;
        ensure!(err.is::<Unsettled>() && format!("{err:#}").contains(why), "{err:#}");
        let left = self.look()?;
        let told = left.unsettled.get("demo").context("the repo is settled")?;
        ensure!(left.ended == 0 && told.contains(why), "{left:?}");
        Ok(())
    }

    pub(super) fn appears(&self, name: &str) -> Result<()> {
        appears(&self.cwd.join(name))
    }

    pub(super) fn order(&self) -> String {
        std::fs::read_to_string(self.cwd.join("order")).unwrap_or_default()
    }
}

pub(super) fn appears(file: &Path) -> Result<()> {
    let seen = wait_within(Duration::from_secs(20), || {
        file.try_exists().map(|there| there.then_some(()))
    })?;
    seen.with_context(|| format!("no {}", file.display()))
}

fn record(running: &Running) -> Result<PathBuf> {
    let (_, place) = running.record().context("no place for a record")?;
    let record = place.join("record");
    appears(&record)?;
    Ok(record)
}

pub(super) fn lose_the_owner(running: &Running) -> Result<PathBuf> {
    let (_, run) = running.record().context("no place for a record")?;
    let me = std::process::id();
    let lost = run.with_file_name(format!("{me}-0-{LONG_AGO}"));
    std::fs::rename(run, &lost)?;
    Ok(lost)
}

#[test]
fn a_check_left_by_a_dead_drover_ends_before_a_new_one_starts_there() -> Result<()> {
    let rig = Rig::new("leftover")?;
    let running = Running::begin(&rig.cwd)?;
    let mut old = rig.start(&running, &rig.work("old"))?;
    let ended = std::thread::spawn(move || old.wait());
    rig.appears("old")?;
    record(&running)?;
    drop(Running::begin(&rig.cwd)?);
    assert_eq!(rig.ended()?, 0, "the Drover that started it still runs");
    assert_eq!(rig.order(), "");

    let lost = lose_the_owner(&running)?;
    let next = Running::begin(&rig.cwd)?;
    assert_eq!(rig.order(), "old\n");
    assert!(ended.join().is_ok_and(|status| status.is_ok()));
    assert!(!lost.exists() && next.record().is_some_and(|(_, place)| place.exists()));
    Ok(())
}

#[test]
fn what_a_check_started_is_ended_also_when_its_first_process_is_gone() -> Result<()> {
    let rig = Rig::new("leftover-worker")?;
    for (name, closed, ended) in [("worker", "", 1), ("stranger", "7<&-", 0)] {
        let running = Running::begin(&rig.cwd)?;
        let work = rig.work(name);
        let mut first = rig.start(&running, &format!("({work}) {closed} >/dev/null 2>&1 &"))?;
        assert!(first.wait()?.success());
        rig.appears(name)?;
        record(&running)?;
        assert_eq!(rig.ended()?, 0, "{name}: its Drover still runs");
        lose_the_owner(&running)?;
        assert_eq!(rig.ended()?, ended, "{name}");
        assert_eq!(rig.order(), "worker\n");
        assert_eq!(rig.ended()?, 0, "{name}: nothing is left");
    }
    Ok(())
}

#[test]
fn a_check_whose_drover_died_before_its_record_never_starts() -> Result<()> {
    let rig = Rig::new("leftover-early")?;
    let running = Running::begin(&rig.cwd)?;
    let script = format!("touch early; while ! [ -e go ]; do sleep 0.05; done; {RECORD}touch started");
    let mut sh = Command::new("sh");
    sh.args(["-c", &script])
        .env("DROVER_CHECK_RECORD", lose_the_owner(&running)?);
    let mut shell = sh.current_dir(&rig.cwd).process_group(0).spawn()?;
    rig.appears("early")?;
    let next = Running::begin(&rig.cwd)?;
    std::fs::write(rig.cwd.join("go"), "")?;
    assert_eq!(shell.wait()?.code(), Some(75));
    assert!(!rig.cwd.join("started").exists());
    drop(next);
    assert_eq!(rig.ended()?, 0);
    Ok(())
}

#[test]
fn a_check_that_can_not_be_written_down_does_not_start() -> Result<()> {
    let rig = Rig::new("leftover-unwritten")?;
    let running = Running::begin(&rig.cwd)?;
    let (_, run) = running.record().context("no place for a record")?;
    std::fs::write(run.join("alive"), "")?;
    let mut sh = Command::new("sh");
    sh.args(["-c", &format!("{RECORD}touch started")]).envs(running.envs());
    let out = sh.current_dir(&rig.cwd).process_group(0).output()?;
    assert!(running.started(&out).is_err_and(|err| err.is::<Unsettled>()));
    assert!(!rig.cwd.join("started").exists());
    Ok(())
}

#[test]
fn a_record_that_can_not_be_read_keeps_the_next_check_out_until_it_can() -> Result<()> {
    let rig = Rig::new("leftover-unread")?;
    let running = Running::begin(&rig.cwd)?;
    let mut check = rig.start(&running, &rig.work("check"))?;
    rig.appears("check")?;
    record(&running)?;
    let record = lose_the_owner(&running)?.join("record");
    let whole = std::fs::read_to_string(&record)?;
    std::fs::remove_file(&record)?;
    std::fs::create_dir(&record)?;
    rig.refuses("reading the record of a check")?;
    std::fs::remove_dir(&record)?;
    for cut in [whole.trim_end(), ""] {
        std::fs::write(&record, cut)?;
        rig.refuses("cut")?;
    }
    assert!(check.try_wait()?.is_none(), "nothing ended it");

    std::fs::write(&record, whole)?;
    let ended = std::thread::spawn(move || check.wait());
    assert_eq!(rig.ended()?, 1);
    assert!(ended.join().is_ok_and(|status| status.is_ok()));
    assert_eq!(rig.order(), "check\n");
    drop(Running::begin(&rig.cwd)?);
    Ok(())
}

#[test]
fn a_cut_record_of_a_check_that_is_gone_is_removed() -> Result<()> {
    let rig = Rig::new("leftover-cut")?;
    let running = Running::begin(&rig.cwd)?;
    assert!(rig.start(&running, "true")?.wait()?.success());
    let lost = lose_the_owner(&running)?;
    let whole = std::fs::read_to_string(lost.join("record"))?;
    assert!(Process::recorded(&whole).is_some());
    let mut cuts = (0..whole.len()).filter_map(|end| whole.get(..end));
    assert!(cuts.all(|cut| Process::recorded(cut).is_none()));
    std::fs::write(lost.join("record"), "")?;
    assert_eq!(rig.ended()?, 0);
    assert!(!lost.exists());
    Ok(())
}

#[test]
fn a_check_that_could_not_be_ended_stays_written_down_for_the_next_look() -> Result<()> {
    let rig = Rig::new("leftover-survivor")?;
    let running = Running::begin(&rig.cwd)?;
    let mut check = rig.start(&running, &rig.work("check"))?;
    rig.appears("check")?;
    record(&running)?;
    let lost = lose_the_owner(&running)?;
    let run = Run::at(lost.clone()).context("no run")?;
    assert!(run
        .end_if_lost(|group| bail!("{group} still runs"), &BTreeSet::new())
        .is_err());
    let over = super::over(&lost);
    assert!(over.join("record").exists() && check.try_wait()?.is_none());
    let ended = std::thread::spawn(move || check.wait());
    assert_eq!(rig.ended()?, 1);
    assert!(ended.join().is_ok_and(|status| status.is_ok()));
    assert!(!lost.exists() && !over.exists());
    Ok(())
}

#[test]
fn a_worker_that_closed_the_pipe_is_not_forgotten_when_ending_its_check_failed() -> Result<()> {
    let rig = Rig::new("leftover-half-ended")?;
    let running = Running::begin(&rig.cwd)?;
    let work = rig.work("worker");
    let mut first = rig.start(&running, &format!("({work}) 7<&- >/dev/null 2>&1 & wait"))?;
    rig.appears("worker")?;
    record(&running)?;
    let lost = lose_the_owner(&running)?;
    let only_the_first = |group| {
        kill_process(group, Signal::KILL)?;
        bail!("{group} still runs")
    };
    let run = Run::at(lost.clone()).context("no run")?;
    assert!(run.end_if_lost(only_the_first, &BTreeSet::new()).is_err());
    first.wait()?;
    let over = super::over(&lost);
    let again = Run::at(over.clone()).context("no run")?;
    assert!(again
        .end_if_lost(|group| bail!("{group} still runs"), &BTreeSet::new())
        .is_err());
    assert!(over.join("record").exists() && !lost.exists());
    assert_eq!(rig.order(), "", "the worker still runs");

    drop(Running::begin(&rig.cwd)?);
    assert_eq!(rig.order(), "worker\n", "a check could start beside it");
    assert!(!over.exists());
    Ok(())
}

#[test]
fn what_closed_the_pipe_and_outlives_its_own_run_is_not_forgotten() -> Result<()> {
    let rig = Rig::new("leftover-closed")?;
    let running = Running::begin(&rig.cwd)?;
    let work = rig.work("closed");
    let mut first = rig.start(&running, &format!("({work}) 7<&- >/dev/null 2>&1 &"))?;
    assert!(first.wait()?.success());
    rig.appears("closed")?;
    drop(running);
    assert_eq!((rig.ended()?, rig.order().as_str()), (1, "closed\n"));
    assert_eq!(rig.ended()?, 0);
    Ok(())
}

#[test]
fn what_outlives_its_own_run_is_ended_before_the_next_one_under_the_same_drover() -> Result<()> {
    let rig = Rig::new("leftover-own")?;
    let running = Running::begin(&rig.cwd)?;
    let mut check = rig.start(&running, &rig.work("check"))?;
    rig.appears("check")?;
    record(&running)?;
    drop(running);
    assert!(check.try_wait()?.is_none());
    let ended = std::thread::spawn(move || check.wait());
    let next = Running::begin(&rig.cwd)?;
    assert_eq!(rig.order(), "check\n");
    assert!(ended.join().is_ok_and(|status| status.is_ok()));
    drop(next);
    let place = rig.dir.join("demo/repo.git/worktrees/issue-7/drover-checks");
    assert_eq!(
        (
            settle(&place, &BTreeSet::new())?.ended,
            std::fs::read_dir(place)?.count()
        ),
        (0, 0)
    );
    Ok(())
}

fn part_of_a_list_ends_no_check_of_a_live_drover(rig: &Rig, lost: &Path, check: &mut Child) -> Result<()> {
    let broken = rig.dir.join("broken");
    std::fs::remove_file(&broken)?;
    let mut owner = Command::new("sleep").arg("60").spawn()?;
    let pid = i32::try_from(owner.id())?;
    let listed = list(pid)?.into_iter().find(|p| p.pid == pid).context("no owner")?;
    let live = lost.with_file_name(format!("{pid}-0-{}", listed.began));
    std::fs::rename(lost, &live)?;
    ensure!(rig.ended()? == 0, "its Drover still runs");
    let whole = "/bin/ps -o pid=,lstart= -p \"${4##*,}\"";
    for (rest, why) in [
        ("echo \"${4%%,*} Mon Dec\"", "cut or unknown line"),
        ("printf '%s Mon Dec 28 16:07:00 20' \"${4%%,*}\"", "cut or unknown line"),
        ("echo \"${4%%,*} Mon Dec 28 16:07:00 20\"", "cut or unknown line"),
        ("exit 1", "`ps` failed"),
    ] {
        std::fs::write(&broken, format!("{whole}; {rest}"))?;
        rig.refuses(why)?;
        ensure!(live.join("record").exists() && check.try_wait()?.is_none(), "{rest}");
    }
    owner.kill()?;
    owner.wait()?;
    std::fs::rename(&live, lost)?;
    Ok(())
}

fn with_a_broken_ps(rig: &Rig) -> Result<()> {
    let broken = rig.dir.join("broken");
    let running = Running::begin(&rig.cwd)?;
    let mut check = rig.start(&running, &rig.work("check"))?;
    rig.appears("check")?;
    record(&running)?;
    let lost = lose_the_owner(&running)?;
    for (how, why) in [("exit 1", "`ps` failed"), ("echo 1 Mon Dec", "cut or unknown line")] {
        std::fs::write(&broken, how)?;
        rig.refuses(why)?;
        ensure!(lost.join("record").exists() && check.try_wait()?.is_none(), "{how}");
    }
    part_of_a_list_ends_no_check_of_a_live_drover(rig, &lost, &mut check)?;
    std::fs::remove_file(&broken)?;
    let ended = std::thread::spawn(move || check.wait());
    ensure!(rig.ended()? == 1 && rig.order() == "check\n", "{}", rig.order());
    ensure!(ended.join().is_ok_and(|status| status.is_ok()), "no end");
    drop(Running::begin(&rig.cwd)?);
    Ok(())
}

#[test]
fn without_a_process_list_no_check_starts_and_the_next_look_recovers() -> Result<()> {
    if std::env::var_os(BROKEN_PS).is_some() {
        return with_a_broken_ps(&Rig::new("leftover-ps")?);
    }
    let bin = ScratchDir::new("leftover-ps-bin")?;
    let ps = bin.join("ps");
    std::fs::write(
        &ps,
        "#!/bin/sh\nfor broken in \"${TMPDIR:-/tmp}\"/*leftover-ps*/broken; do [ ! -f \"$broken\" ] || { . \"$broken\"; exit; }; done\nexec /bin/ps \"$@\"\n",
    )?;
    std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o755))?;
    let path = std::env::var("PATH")?;
    let name = "process::running::tests::without_a_process_list_no_check_starts_and_the_next_look_recovers";
    let out = Command::new(std::env::current_exe()?)
        .args(["--exact", name])
        .env(BROKEN_PS, "1")
        .env("TMPDIR", &*bin)
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()?;
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
    Ok(())
}

#[test]
fn only_a_real_process_list_says_that_a_drover_is_gone() -> Result<()> {
    let at = "Mon Dec 28 16:07:00 2026";
    let known = Process::parse(&format!("  60 {at}")).context("no process")?;
    assert_eq!(known.began, "Mon-Dec-28-16.07.00-2026");
    for (processes, now) in [
        (format!("   60 {at}   \n   80 {at}\n"), Now::Runs),
        (format!("   60 Thu Jan  1 00:00:00 1970\n   80 {at}\n"), Now::Replaced),
        (format!("   70 {at}\n   80 {at}\n"), Now::Gone),
    ] {
        assert_eq!(known.within(&answered(&processes, 80)?), now, "{processes}");
    }
    for unusable in [
        String::new(),
        format!("70 {at}\n"),
        "80 Mon Dec\n".into(),
        format!("80 {at}\n60"),
        format!("80 {at}\n60 Mon Dec\n"),
        format!("60 {at}\n80 {at}"),
    ] {
        assert!(answered(&unusable, 80).is_err(), "{unusable}");
    }
    for malformed in [
        "Mon Dec 28 16:07:00 20",
        "Mon Dec 28 16:07:00 20261",
        "Mon Dec 28 16:07:00 +026",
        "Mon Dec 28 16:07 2026",
        "Mon Dec 28 16:07:0 2026",
        "Mon Dec 28 24:07:00 2026",
        "Mon Dec 28 16:60:00 2026",
        "Mon Dec 28 16:07:61 2026",
        "Mon Dec 32 16:07:00 2026",
        "Mon Dec 0 16:07:00 2026",
        "Mon Dez 28 16:07:00 2026",
        "Mo Dec 28 16:07:00 2026",
        "Mon Dec 28 16:07:00 2026 x",
    ] {
        let list = format!("60 {malformed}\n80 {at}\n");
        assert!(answered(&list, 80).is_err(), "{malformed}");
    }
    assert_eq!(
        Process::parse(&format!("1 {at}")),
        None,
        "its group would be every process"
    );
    Ok(())
}

#[test]
fn a_check_without_a_git_folder_or_after_its_end_leaves_no_record() -> Result<()> {
    let rig = Rig::new("leftover-none")?;
    assert_eq!(Running::begin(&rig.dir)?.envs().count(), 0);
    let running = Running::begin(&rig.cwd)?;
    let mut check = rig.start(&running, "[ -z \"${DROVER_CHECK_RECORD:-}\" ]")?;
    assert!(check.wait()?.success());
    let record = record(&running)?;
    drop(running);
    assert!(!record.exists());
    Ok(())
}
