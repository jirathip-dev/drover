use super::{group, WAITING_ENV};
use crate::lockfile::{self, Mode as Lock};
use anyhow::{anyhow, ensure, Context, Result};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::process::Pid;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

mod kept;
pub use kept::{KEEP, KEPT_LOGIN};

const RECORD_ENV: &str = "DROVER_CHECK_RECORD";
const PLACE: &str = "drover-checks";
const RECORD_FILE: &str = "record";
const ALIVE: &str = "alive";
const OVER: &str = ".over";
const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub(crate) const TURN_ENV: &str = "DROVER_FULL_CHECK_TURN";

/// Starts the shell script of a check that leads its own process group, before a login profile or anything else of the check runs. It opens a pipe that stays open while anything it starts still runs, and writes down that group and when it began. Without that record it ends before the check starts. In a turn for a full check it writes the same down there first.
pub const RECORD: &str = r#"if [ -n "${DROVER_FULL_CHECK_TURN:-}" ]; then
  LC_ALL=C TZ=UTC command -p ps -o pid=,lstart= -p "$$" >"$DROVER_FULL_CHECK_TURN.new" || exit 75
  command -p mv "$DROVER_FULL_CHECK_TURN.new" "$DROVER_FULL_CHECK_TURN" || exit 75
  unset DROVER_FULL_CHECK_TURN
fi
if [ -n "${DROVER_CHECK_RECORD:-}" ]; then
  command -p mkfifo "$DROVER_CHECK_RECORD/alive" || exit 75
  exec 7<>"$DROVER_CHECK_RECORD/alive" || exit 75
  LC_ALL=C TZ=UTC command -p ps -o pid=,lstart= -p "$$" >"$DROVER_CHECK_RECORD/new" || exit 75
  command -p mv "$DROVER_CHECK_RECORD/new" "$DROVER_CHECK_RECORD/record" || exit 75
  unset DROVER_CHECK_RECORD
fi
"#;

/// A check did not start, or its result does not count, because this host could not make sure that nothing else runs in its checkout, or could not write the check down. It says nothing about the commit.
#[derive(Debug)]
pub struct Unsettled(pub(super) String);

impl std::fmt::Display for Unsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsettled {}

#[derive(Debug, PartialEq, Eq)]
struct Process {
    pid: i32,
    began: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Now {
    Runs,
    Gone,
    Replaced,
}

fn number(text: &str, digits: usize) -> Option<u32> {
    let whole = text.len() == digits && text.bytes().all(|b| b.is_ascii_digit());
    text.parse().ok().filter(|_| whole)
}

fn is_lstart(words: &[&str]) -> bool {
    let [day, month, date, time, year] = words else {
        return false;
    };
    let date = number(date, 1).or_else(|| number(date, 2));
    let time: Vec<_> = time.split(':').map(|part| number(part, 2)).collect();
    DAYS.contains(day)
        && MONTHS.contains(month)
        && matches!(date, Some(1..=31))
        && matches!(time.as_slice(), [Some(0..=23), Some(0..=59), Some(0..=60)])
        && number(year, 4).is_some()
}

impl Process {
    fn parse(line: &str) -> Option<Self> {
        let (pid, at) = line.trim().split_once(' ')?;
        let words: Vec<_> = at.split_whitespace().collect();
        is_lstart(&words).then_some(())?;
        Some(Self {
            pid: pid.parse().ok().filter(|pid| *pid > 1)?,
            began: words.join("-").replace(':', "."),
        })
    }

    fn recorded(text: &str) -> Option<Self> {
        Self::parse(text.strip_suffix('\n')?)
    }

    fn within(&self, listed: &[Self]) -> Now {
        match listed.iter().find(|p| p.pid == self.pid) {
            Some(found) if found.began == self.began => Now::Runs,
            Some(_) => Now::Replaced,
            None => Now::Gone,
        }
    }

    fn now(&self) -> Result<Now> {
        Ok(self.within(&list(self.pid)?))
    }

    fn me() -> Result<&'static Self> {
        static ME: OnceLock<Process> = OnceLock::new();
        if let Some(me) = ME.get() {
            return Ok(me);
        }
        let pid = i32::try_from(std::process::id())?;
        let me = list(pid)?.into_iter().find(|p| p.pid == pid);
        let me = me.context("`ps` did not list this process")?;
        Ok(ME.get_or_init(|| me))
    }
}

pub(crate) fn leader(record: &str) -> Result<Option<i32>> {
    let Some(leader) = Process::recorded(record) else {
        return Ok(None);
    };
    Ok((leader.now()? == Now::Runs).then_some(leader.pid))
}

fn answered(processes: &str, me: i32) -> Result<Vec<Process>> {
    let rows = processes.split_inclusive('\n').map(Process::recorded);
    let listed: Option<Vec<_>> = rows.collect();
    let listed = listed.context("`ps` gave a cut or unknown line")?;
    ensure!(
        listed.iter().any(|p| p.pid == me),
        "`ps` did not even list this process"
    );
    Ok(listed)
}

fn list(pid: i32) -> Result<Vec<Process>> {
    let me = i32::try_from(std::process::id())?;
    let mut ps = Command::new("ps");
    ps.args(["-o", "pid=,lstart=", "-p", &format!("{pid},{me}")]);
    let out = ps.env("LC_ALL", "C").env("TZ", "UTC").output().context("running ps")?;
    ensure!(out.status.success(), "`ps` failed ({})", out.status);
    answered(&String::from_utf8_lossy(&out.stdout), me)
}

struct Run {
    path: PathBuf,
    owner: Process,
    over: bool,
}

fn over(run: &Path) -> PathBuf {
    let mut name = run.as_os_str().to_owned();
    name.push(OVER);
    name.into()
}

impl Run {
    fn at(path: PathBuf) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let open = name.strip_suffix(OVER);
        let mut parts = open.unwrap_or(name).splitn(3, '-');
        let (pid, _, began) = (parts.next()?, parts.next()?, parts.next()?);
        let owner = Process {
            pid: pid.parse().ok()?,
            began: began.into(),
        };
        let over = open.is_some();
        Some(Self { path, owner, over })
    }

    fn is_owned(&self) -> Result<bool> {
        if self.over {
            return Ok(false);
        }
        let taken_by = kept::owner(&self.path)?;
        let owner = taken_by.as_ref().unwrap_or(&self.owner);
        Ok(*owner == *Process::me()? || owner.now()? == Now::Runs)
    }

    fn close(&mut self) -> Result<bool> {
        let closed = over(&self.path);
        match std::fs::rename(&self.path, &closed) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            moved => moved.context("closing the record of a check")?,
        }
        self.path = closed;
        Ok(true)
    }

    fn end_if_lost(mut self, end: fn(Pid) -> Result<()>, wanted: &BTreeSet<String>) -> Result<Lost> {
        if self.is_owned()? {
            return Ok(Lost::Nothing);
        }
        if let Some(note) = self.kept_note()?.filter(|note| wanted.contains(note)) {
            kept::own(&self.path)?;
            let running = Running(Some(self.path));
            return Ok(Lost::Taken(Taken { note, running }));
        }
        let mut record = read_record(&self.path)?;
        if record.is_none() && !self.over {
            if !self.close()? {
                return Ok(Lost::Nothing);
            }
            record = read_record(&self.path)?;
        }
        let left = record.map_or(Ok(None), |text| self.what_is_left(&text))?;
        if let Some(group) = left {
            if !self.over && !self.close()? {
                return Ok(Lost::Nothing);
            }
            end(group)?;
        }
        kept::remove(&self.path).context("removing the record of a check")?;
        Ok(if left.is_some() { Lost::Ended } else { Lost::Nothing })
    }

    fn what_is_left(&self, record: &str) -> Result<Option<Pid>> {
        let Some(leader) = Process::recorded(record) else {
            ensure!(!is_open(&self.path)?, "the record of a check that still runs is cut");
            return Ok(None);
        };
        let ours = match leader.now()? {
            Now::Runs => true,
            Now::Gone => self.over || is_open(&self.path)?,
            Now::Replaced => false,
        };
        let Some(group) = Pid::from_raw(leader.pid).filter(|_| ours) else {
            return Ok(None);
        };
        Ok((!group::is_gone(group)?).then_some(group))
    }
}

fn read_record(run: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(run.join(RECORD_FILE)) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).context("reading the record of a check"),
    }
}

fn is_open(run: &Path) -> Result<bool> {
    match rustix::fs::open(run.join(ALIVE), OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
        Ok(_) => Ok(true),
        Err(Errno::NXIO | Errno::NOENT) => Ok(false),
        Err(err) => Err(err).context("looking for what a check started"),
    }
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let listing = || format!("listing {}", dir.display());
    let found = match std::fs::read_dir(dir) {
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(Vec::new()),
        found => found.with_context(listing)?,
    };
    found.map(|entry| Ok(entry.with_context(listing)?.path())).collect()
}

/// A check of a Drover that is gone, which this one owns now. `note` is what that Drover wrote down about it.
#[derive(Debug)]
pub struct Taken {
    pub note: String,
    pub running: Running,
}

enum Lost {
    Nothing,
    Ended,
    Taken(Taken),
}

fn settle(place: &Path, wanted: &BTreeSet<String>) -> Result<Leftovers> {
    if entries(place)?.is_empty() {
        return Ok(Leftovers::default());
    }
    let _turn = lockfile::acquire(&place.with_extension("lock"), Lock::Exclusive)?;
    let runs = entries(place)?.into_iter().filter_map(Run::at);
    let looks: Vec<_> = runs.map(|run| run.end_if_lost(group::end, wanted)).collect();
    let mut left = Leftovers::default();
    for look in looks {
        match look? {
            Lost::Nothing => {}
            Lost::Ended => left.ended = left.ended.saturating_add(1),
            Lost::Taken(run) => left.taken.push(run),
        }
    }
    Ok(left)
}

/// What a look for the checks of a Drover that is gone found: how many it ended, those it took back, and each repo where it could not make sure that none is left, with the reason.
#[derive(Debug, Default)]
pub struct Leftovers {
    pub ended: usize,
    pub taken: Vec<Taken>,
    pub unsettled: BTreeMap<String, String>,
}

/// Takes back each kept check of a Drover that is gone whose note is `wanted`, and ends every other one in a checkout under `work_dir`, with time to clean up. It needs no slot or lease, so a leftover that still holds one cannot hide.
pub fn end_leftovers(work_dir: &Path, wanted: &dyn Fn(&str) -> bool) -> Result<Leftovers> {
    let mut looked: Vec<(String, Result<Leftovers>)> = Vec::new();
    let mut places = Vec::new();
    for repo in entries(work_dir)? {
        let name = repo.file_name().unwrap_or_default().to_string_lossy().into_owned();
        match entries(&repo.join("repo.git/worktrees")) {
            Ok(checkouts) => places.extend(checkouts.into_iter().map(|git| (name.clone(), git.join(PLACE)))),
            Err(err) => looked.push((name, Err(err))),
        }
    }
    places.retain(|(_, place)| !entries(place).is_ok_and(|runs| runs.is_empty()));
    let runs = places.iter().flat_map(|(_, place)| entries(place).unwrap_or_default());
    let lost = runs
        .filter_map(Run::at)
        .filter(|run| run.is_owned().is_ok_and(|owned| !owned));
    let notes = lost.filter_map(|run| run.kept_note().ok().flatten());
    let wanted: BTreeSet<String> = notes.filter(|note| wanted(note)).collect();
    std::thread::scope(|scope| {
        let looks: Vec<_> = places
            .iter()
            .map(|(repo, place)| (repo, scope.spawn(|| settle(place, &wanted))))
            .collect();
        looked.extend(looks.into_iter().map(|(repo, look)| {
            let ended = look
                .join()
                .unwrap_or_else(|_| Err(anyhow!("the look for checks failed")));
            (repo.clone(), ended)
        }));
    });
    let mut left = Leftovers::default();
    for (repo, look) in looked {
        match look {
            Ok(found) => {
                left.ended = left.ended.saturating_add(found.ended);
                left.taken.extend(found.taken);
            }
            Err(err) => drop(left.unsettled.insert(repo, format!("{err:#}"))),
        }
    }
    Ok(left)
}

fn git_dir(cwd: &Path) -> Result<Option<PathBuf>> {
    let git = cwd.join(".git");
    if git.is_dir() {
        return Ok(Some(git));
    }
    let link = match std::fs::read_to_string(&git) {
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(None),
        link => link.with_context(|| format!("reading {}", git.display()))?,
    };
    let dir = link.trim().strip_prefix("gitdir: ").map(|dir| cwd.join(dir));
    Ok(dir.filter(|dir| dir.is_dir()))
}

fn place(cwd: &Path) -> Result<Option<PathBuf>> {
    Ok(git_dir(cwd)?.map(|git| git.join(PLACE)))
}

/// Ends what a Drover that is gone, or a run that could not be ended, left running in `cwd`. The error is `Unsettled`, and then something may still use the checkout.
pub fn settle_checkout(cwd: &Path) -> Result<()> {
    let settled = place(cwd).and_then(|place| place.map_or(Ok(()), |place| settle(&place, &BTreeSet::new()).map(drop)));
    settled.map_err(|err| {
        let at = cwd.display();
        anyhow!(Unsettled(format!("something may still run in {at}: {err:#}")))
    })
}

/// The place where a running check in a checkout is written down, for the next Drover if this one dies. It is gone when this is dropped after the check has ended.
#[derive(Debug)]
pub struct Running(Option<PathBuf>);

impl Running {
    /// Ends what a Drover that is gone left running in `cwd`, then makes a place there for a new check, which names this Drover as its owner. The error is `Unsettled`, and then no check may start there.
    pub fn begin(cwd: &Path) -> Result<Self> {
        let run = Self::place(cwd).map_err(|err| {
            let at = cwd.display();
            anyhow!(Unsettled(format!("no check can start in {at} yet: {err:#}")))
        })?;
        Ok(Self(run))
    }

    fn place(cwd: &Path) -> Result<Option<PathBuf>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let Some(place) = place(cwd)? else {
            return Ok(None);
        };
        settle(&place, &BTreeSet::new())?;
        let me = Process::me()?;
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let run = place.join(format!("{}-{next}-{}", me.pid, me.began));
        std::fs::create_dir_all(&run).with_context(|| format!("making {}", run.display()))?;
        Ok(Some(run))
    }

    /// What `RECORD` needs in the environment of the check.
    pub fn record(&self) -> Option<(&'static str, PathBuf)> {
        Some((RECORD_ENV, self.0.clone()?))
    }

    /// The environment of a check that `RECORD` starts and that may wait for a machine.
    pub fn envs(&self) -> impl Iterator<Item = (&'static str, PathBuf)> {
        let waiting = self.0.as_ref().map(|run| (WAITING_ENV, run.join("waiting")));
        self.record().into_iter().chain(waiting)
    }

    /// Fails with `Unsettled` if `out` comes from a shell that ended before the check, because `RECORD` could not write it down.
    pub fn started(&self, out: &Output) -> Result<()> {
        let Some(run) = self.0.as_ref().filter(|_| !out.status.success()) else {
            return Ok(());
        };
        if read_record(run)?.is_none() {
            let said = String::from_utf8_lossy(&out.stderr);
            let why = format!("the check did not start, it could not be written down: {}", said.trim());
            return Err(Unsettled(why).into());
        }
        Ok(())
    }
}

fn still_runs(run: &Path) -> Result<bool> {
    let leader = read_record(run)?.and_then(|text| Process::recorded(&text));
    let Some(group) = leader.and_then(|leader| Pid::from_raw(leader.pid)) else {
        return Ok(false);
    };
    Ok(!group::is_gone(group)?)
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(run) = &self.0 {
            drop(if still_runs(run).unwrap_or(true) {
                std::fs::rename(run, over(run))
            } else {
                kept::remove(run)
            });
        }
    }
}

#[cfg(test)]
mod tests;
