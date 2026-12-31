use crate::model::rounds::FixRound;
use crate::model::{IssueStage, QueueEntry};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

const MARK: &str = "-fix-";
const ID_BYTES: usize = 8;
const PROVIDER_SECS: u64 = 15 * 60;
const SHED_START_SECS: u64 = 20 * 60;

/// A new id for a cloud fix. No two runs share one.
pub fn new_id() -> Result<String> {
    let mut bytes = [0u8; ID_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.map(|byte| format!("{byte:02x}")).concat())
}

/// The lane name of cloud fix `id`, from the name of the issue's fix lane on this host.
pub fn lane_of(fix_lane: &str, id: &str) -> String {
    format!("{fix_lane}-{id}")
}

/// The id in the lane name of a cloud fix. No other lane has such a name.
pub fn run_of(lane: &str) -> Option<&str> {
    let (start, id) = lane.rsplit_once(MARK)?;
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    (start.starts_with("drv-") && id.len() == 2 * ID_BYTES && id.bytes().all(hex)).then_some(id)
}

/// How far a cloud fix is. Each step is saved before the next begins, and none is ever taken back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Step {
    #[default]
    Reserved,
    Asked,
    Prompted,
    Running,
    Stopped,
    Noted,
    Decided,
}

/// What Shed knows about the end of a cloud lane. A field that Shed does not know is absent or false.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudEnd {
    /// The machine's last commit.
    pub head: Option<String>,
    /// The lane's branch here was at exactly `head` when the machine was closed.
    pub landed: bool,
    /// The ref here that keeps `head` while the branch is not at it.
    pub kept: Option<String>,
    /// Changes that the agent did not commit were lost. Absent: unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsaved_lost: Option<bool>,
    /// The machine is confirmed to be gone. Until then Shed may still copy something back.
    pub gone: bool,
}

impl CloudEnd {
    fn agrees(&self, later: &Self) -> bool {
        let result = |end: &Self| (end.gone, end.head.clone(), end.landed, end.kept.clone());
        result(self) == result(later)
    }
}

/// The last turn of the lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// It ended by itself.
    pub finished: bool,
    /// The PR text in its final answer.
    pub text: Option<String>,
}

/// A result that stays on this host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aside {
    pub why: String,
    /// The PR was still the same, so its fix goes on in the same round.
    pub goes_on: bool,
    /// The lane went wrong, so all later fixes of the PR run on this host and not only the next one.
    pub always: bool,
    /// What the leak scan found in commits that are on the host already.
    pub leak: Option<String>,
    /// The ref with the proposed text.
    pub text: Option<String>,
}

/// What Drover did with the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Published,
    Aside(Aside),
}

/// What Drover asked Shed for, once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub account: Option<String>,
    pub prompt: String,
    /// The machine's lifetime as Drover knew it then.
    pub ttl_mins: u64,
    pub asked_at: i64,
}

impl Ask {
    /// The machine must be gone: its lifetime is over, and the time that the provider adds.
    pub fn machine_is_over(&self, now: i64) -> bool {
        self.is_older(now, self.ttl_mins.saturating_mul(60).saturating_add(PROVIDER_SECS))
    }

    /// Shed has given up a start that got no answer.
    pub fn start_is_over(&self, now: i64) -> bool {
        self.is_older(now, SHED_START_SECS)
    }

    fn is_older(&self, now: i64, secs: u64) -> bool {
        let secs = i64::try_from(secs).unwrap_or(i64::MAX);
        now >= self.asked_at.saturating_add(secs)
    }
}

/// One cloud fix, from the reservation of its PR to its end.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudRun {
    pub id: String,
    pub repo: String,
    pub issue: u64,
    pub pr: u64,
    /// The PR's head and base branch.
    pub branch: String,
    pub base: String,
    /// The PR's head the fix starts from.
    pub from: String,
    /// The tip of the integration branch that the scan used and that the machine gets.
    pub upstream: String,
    /// The PR's text at the start.
    pub text: String,
    pub round: u32,
    pub reason: String,
    /// The stage and waiting text to go back to if the fix never starts.
    pub back_to: Option<(IssueStage, Option<String>)>,
    pub lane: String,
    pub folder: PathBuf,
    pub local_branch: String,
    pub step: Step,
    pub ask: Option<Ask>,
    /// Why Drover itself ended the lane.
    pub cut: Option<String>,
    /// Shed's report about the end: the newest one, or the first one after the machine was gone.
    pub end: Option<CloudEnd>,
    /// Every commit and ref that a report named.
    pub named: Vec<String>,
    /// Shed showed the lane at least once.
    pub seen: bool,
    /// Shed's name for the machine.
    pub machine: Option<String>,
    /// What Shed told people about the machine's end.
    pub told: Option<String>,
    /// Why nobody can know the result any more.
    pub unknown: Option<String>,
    /// The tip of the folder when it was last read, and after the note the one that counts.
    pub tip: Option<String>,
    pub pins: Vec<String>,
    pub note: Option<Note>,
    pub outcome: Option<Outcome>,
    /// How often Drover asked the host to take the commits.
    pub pushes: u32,
    /// What the run waits for, as last told.
    pub waiting: Option<String>,
    /// The wait for the machine is recorded.
    pub machine_told: bool,
    /// Shed has the lane no more.
    pub removed: bool,
    /// The run has the issue, the PR and its branch. Saved in a column of its own.
    #[serde(skip)]
    pub out: bool,
    /// The owner stopped the lane or parked the issue. Saved in a column of its own.
    #[serde(skip)]
    pub stopped: bool,
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl CloudRun {
    /// The result can not become good any more. The first reason stays.
    pub fn doubt(&mut self, why: impl Into<String>) {
        self.unknown.get_or_insert_with(|| why.into());
    }

    /// Take a report about the end. The first one after the machine was gone stays, and a later one that differs makes the result unknown.
    pub fn reported(&mut self, end: Option<CloudEnd>) {
        let Some(end) = end else { return };
        for name in [&end.head, &end.kept].into_iter().flatten() {
            if !self.named.contains(name) {
                self.named.push(name.clone());
            }
        }
        match self.end.as_ref().filter(|known| known.gone) {
            Some(known) if known.agrees(&end) => {}
            Some(_) => self.doubt("Shed changed its report about the machine's last commit"),
            None => self.end = Some(end),
        }
    }

    /// Shed has the lane no more. Before the note nobody can know its result then.
    pub fn is_lost(&mut self) {
        self.removed = true;
        if self.step > Step::Asked && self.step < Step::Noted {
            self.doubt("the lane is gone from Shed, so nothing tells whether its commits came back");
            self.step = Step::Noted;
        }
    }

    /// Nothing more can arrive in the folder: no lane was ever seen, or its machine is gone.
    pub fn has_all(&self) -> bool {
        !self.seen || self.machine_is_gone()
    }

    /// Shed confirmed that the machine is gone.
    pub fn machine_is_gone(&self) -> bool {
        self.end.as_ref().is_some_and(|end| end.gone)
    }

    /// The new text for the PR. The text from the start is not new.
    pub fn new_text(&self) -> Option<&str> {
        let text = self.note.as_ref()?.text.as_deref();
        text.filter(|text| text.trim() != self.text.trim())
    }

    /// The commit to publish.
    pub fn result(&self) -> Option<&str> {
        self.end.as_ref()?.head.as_deref()
    }

    pub fn has_commits(&self) -> bool {
        self.result().is_some_and(|head| !same(head, &self.from))
    }

    /// Why what is known about the end does not make a whole result.
    pub fn end_fault(&self) -> Option<&'static str> {
        let Some(end) = &self.end else {
            return Some("Shed does not say what the machine's last commit was");
        };
        let Some(head) = &end.head else {
            return Some("Shed does not know the machine's last commit");
        };
        if !end.gone {
            Some("Shed did not confirm that everything came back")
        } else if !end.landed {
            Some("the machine's last commit did not arrive on the lane's branch")
        } else if !self.tip.as_ref().is_some_and(|tip| same(tip, head)) {
            Some("the lane's folder is not at the machine's last commit")
        } else {
            None
        }
    }

    /// Every reason in what came back that keeps the result from the PR.
    pub fn faults(&self) -> Vec<String> {
        let mut faults: Vec<String> = self.unknown.iter().cloned().collect();
        if let Some(why) = &self.cut {
            faults.push(format!("Drover ended the lane: {why}"));
        } else if self.note.as_ref().is_some_and(|note| !note.finished) {
            faults.push("the lane's last turn did not end by itself".into());
        }
        if faults.is_empty() && !self.has_commits() && self.new_text().is_none() {
            faults.push("the lane brought nothing back".into());
        }
        faults
    }

    /// What the next lane on this host must know of a result that was set aside.
    pub fn left(&self) -> Option<String> {
        let Some(Outcome::Aside(aside)) = &self.outcome else {
            return None;
        };
        let mut left = format!("Drover pushed nothing, because {}.", aside.why);
        let own = |pin: &&String| !pin.ends_with(&self.from);
        let pins: Vec<&str> = self.pins.iter().filter(own).map(String::as_str).collect();
        if !pins.is_empty() {
            left.push_str(&format!(" Its commits are kept at {}.", pins.join(", ")));
        }
        if let Some(text) = &aside.text {
            left.push_str(&format!(" The PR text it proposed is kept at {text}."));
        }
        if let Some(told) = &self.told {
            left.push_str(&format!(" Shed says: {told}"));
        }
        Some(left)
    }
}

impl QueueEntry {
    /// The issue goes on after `run`, as its outcome says.
    pub fn after_cloud_fix(&mut self, run: &CloudRun) {
        let Some(Outcome::Aside(aside)) = &run.outcome else {
            self.workflow.fixes_here = None;
            return;
        };
        self.workflow.fixes_here = Some(run.from.clone());
        let before = self.workflow.review_rounds.fix.take();
        self.workflow.review_rounds.fix = aside.goes_on.then(|| FixRound {
            head: run.from.clone(),
            reason: run.reason.clone(),
            interrupted: true,
            failure: before.and_then(|fix| fix.failure),
        });
        self.round = run.round;
    }
}

#[cfg(test)]
mod tests;
