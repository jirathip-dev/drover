use crate::db::Store;
use crate::model::{BatchState, Failed, PendingMerge};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

pub const BRANCH_PREFIX: &str = "drover/batch-";

pub const MEMBER_WAIT: &str = "(in batch ";

pub const RUNNING: &str = "checks running";

const BODY_CHARS: usize = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    Checking,
    Landing,
    Settling,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub issue: u64,
    pub pr: u64,
    pub head: String,
    pub branch: String,
    pub title: String,
    pub body: String,
    pub commit: String,
    #[serde(default)]
    pub guarded: bool,
    #[serde(default)]
    pub commented: bool,
    #[serde(default)]
    pub close_failed: bool,
    #[serde(default)]
    pub part: bool,
    #[serde(default)]
    pub done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub repo: String,
    pub id: String,
    pub base: String,
    #[serde(default)]
    pub integration: String,
    pub members: Vec<Member>,
    pub phase: Phase,
    pub good: usize,
    pub bad: Option<usize>,
    pub log: String,
    #[serde(default)]
    pub measured: bool,
    #[serde(flatten)]
    pub failed: Failed,
    pub pr: Option<u64>,
    pub errors: u32,
    pub retry_at: i64,
    #[serde(default)]
    pub merge_sent: Option<i64>,
    #[serde(default)]
    pub merge_refused: Option<String>,
    #[serde(default)]
    pub merge_stale: Option<String>,
    pub tree_checked: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Check(usize),
    Culprit(usize),
    Land,
}

impl Batch {
    pub fn step(&self) -> Step {
        match self.bad {
            None if self.good == self.members.len() => Step::Land,
            None => Step::Check(self.members.len()),
            Some(bad) if bad <= self.good.saturating_add(1) => Step::Culprit(bad.saturating_sub(1)),
            Some(bad) => Step::Check(self.good.midpoint(bad)),
        }
    }

    pub fn active(&self) -> bool {
        matches!(self.phase, Phase::Checking | Phase::Landing)
    }

    pub fn paused_at(&self, now: i64) -> bool {
        self.retry_at > now
    }

    pub fn needs_worker(&self) -> bool {
        self.active()
            && (matches!(self.step(), Step::Check(_)) || self.paused_at(Store::now_ts()) || self.merge_sent.is_some())
    }

    pub fn work(&self) -> &'static str {
        if self.step() == Step::Land {
            "landing"
        } else {
            "batch check"
        }
    }

    pub fn state(&self, note: &str) -> BatchState {
        if note.starts_with(RUNNING) {
            BatchState::Checking
        } else if self.phase == Phase::Landing || self.step() == Step::Land {
            BatchState::Landing
        } else {
            BatchState::Waiting
        }
    }

    pub(crate) fn lands(&self, issue: u64) -> bool {
        matches!(self.phase, Phase::Landing | Phase::Settling) && self.members.iter().any(|m| m.issue == issue)
    }

    pub fn holds(&self, issue: u64) -> bool {
        self.active() && self.members.iter().any(|m| m.issue == issue)
    }

    pub fn requeue(&self, remaining: &mut std::collections::VecDeque<u64>) {
        remaining.retain(|n| !self.holds(*n));
        for m in self.members.iter().rev() {
            remaining.push_front(m.issue);
        }
    }

    pub fn head(&self, count: usize) -> Result<&str> {
        self.members
            .get(count.saturating_sub(1))
            .map(|m| m.commit.as_str())
            .ok_or_else(|| anyhow!("batch {} has no member {count}", self.id))
    }

    pub fn branch(&self) -> Result<String> {
        let head = self.head(self.members.len())?;
        Ok(format!("{BRANCH_PREFIX}{}", short(head)))
    }

    pub fn target(&self, pr: u64) -> Result<PendingMerge> {
        Ok(PendingMerge {
            pr,
            head: self.head(self.members.len())?.to_string(),
            branch: self.branch()?,
            base: self.integration.clone(),
        })
    }

    pub fn wait_text(&self, issue: u64, note: &str) -> String {
        let peers = numbers(self.members.iter().map(|m| m.issue).filter(|n| *n != issue));
        if peers.is_empty() {
            format!("{note} {MEMBER_WAIT}{})", self.id)
        } else {
            format!("{note} {MEMBER_WAIT}{} with {peers})", self.id)
        }
    }

    pub fn pr_text(&self) -> Result<(String, String)> {
        let title = format!("batch: {}", numbers(self.members.iter().map(|m| m.issue)));
        Ok((title, self.body(self.members.len())?))
    }

    pub fn body(&self, count: usize) -> Result<String> {
        let head = self.head(count)?;
        let members: Vec<&Member> = self.members.iter().take(count).collect();
        let list: String = members
            .iter()
            .map(|m| format!("- #{} in PR #{} at `{}`: {}\n", m.issue, m.pr, m.head, m.title))
            .collect();
        let closes: String = members.iter().map(|m| issue_line(m)).collect();
        let room = BODY_CHARS.checked_div(count).unwrap_or(BODY_CHARS);
        let notes: String = members.iter().map(|m| member_notes(m, room)).collect();
        Ok(format!(
            "Batch of {count} reviewed pull requests on `{}`.\n\nChecked head: `{head}`\n\n{list}\n{closes}\n\
             ## For humans\n\n\
             This lands {count} pull requests together.\n\
             Each one passed its own review first.\n\
             The checks ran once on all of them combined, at the head named above.\n{notes}",
            self.base
        ))
    }
}

fn issue_line(member: &Member) -> String {
    format!("{} #{}\n", if member.part { "Refs" } else { "Closes" }, member.issue)
}

fn member_notes(member: &Member, room: usize) -> String {
    let mut skipping = false;
    let kept: Vec<&str> = member
        .body
        .lines()
        .filter(|line| {
            if line.starts_with("## ") {
                skipping = line.trim().eq_ignore_ascii_case("## for humans");
            }
            !skipping
        })
        .collect();
    let text: String = kept.join("\n").trim().chars().take(room).collect();
    if text.is_empty() {
        return String::new();
    }
    format!("\n## From PR #{}\n\n{text}\n", member.pr)
}

pub fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

pub fn numbers(issues: impl Iterator<Item = u64>) -> String {
    issues.map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::{member_notes, Batch, Failed, Member, Phase, Step};
    use anyhow::{anyhow, Result};

    fn member(n: u64) -> Member {
        Member {
            issue: n,
            pr: n * 10,
            head: format!("{n:040x}"),
            branch: format!("drover/issue-{n}"),
            title: format!("Change {n}"),
            body: format!("Fixes #{n}"),
            commit: format!("{:040x}", n * 100),
            guarded: false,
            commented: false,
            close_failed: false,
            part: false,
            done: false,
        }
    }

    fn batch(size: u64) -> Batch {
        Batch {
            repo: "demo".into(),
            id: "b1".into(),
            base: "f".repeat(40),
            integration: "staging".into(),
            members: (1..=size).map(member).collect(),
            phase: Phase::Checking,
            good: 0,
            bad: None,
            log: String::new(),
            measured: false,
            pr: None,
            errors: 0,
            retry_at: 0,
            merge_sent: None,
            merge_refused: None,
            merge_stale: None,
            tree_checked: false,
            failed: Failed::default(),
        }
    }

    fn split(size: u64, first_bad: usize) -> (usize, Option<usize>) {
        let mut b = batch(size);
        let mut checks = 0;
        loop {
            match b.step() {
                Step::Land => return (checks, None),
                Step::Culprit(index) => return (checks, Some(index)),
                Step::Check(count) => {
                    checks += 1;
                    if count > first_bad {
                        b.bad = Some(count);
                    } else {
                        b.good = count;
                    }
                }
            }
        }
    }

    #[test]
    fn splitting_names_the_first_bad_member_in_few_checks() {
        assert_eq!(split(4, 9), (1, None));
        for size in 2..=9_usize {
            for bad in 0..size {
                let (checks, found) = split(u64::try_from(size).unwrap_or(0), bad);
                assert_eq!(found, Some(bad), "{size} members, {bad} bad");
                assert!(checks <= 5, "{checks} checks for {size} members");
            }
        }
    }

    #[test]
    fn the_batch_body_names_its_head_members_and_has_one_human_summary() -> Result<()> {
        let mut b = batch(3);
        let first = b.members.first_mut().ok_or_else(|| anyhow!("empty"))?;
        first.body = "Fixes #1\n\n## For humans\nown words\n\n## Mockup check\nmatches".into();
        let body = b.body(2)?;
        assert!(body.contains(b.head(2)?) && !body.contains(b.head(3)?), "{body}");
        assert!(
            body.contains("Closes #1\nCloses #2\n") && !body.contains("#3"),
            "{body}"
        );
        assert_eq!(body.matches("## For humans").count(), 1);
        assert!(
            body.contains("## Mockup check\nmatches") && !body.contains("own words"),
            "{body}"
        );
        let second = b.members.get_mut(1).ok_or_else(|| anyhow!("no second"))?;
        (second.body, second.part) = ("Refs #2".into(), true);
        let body = b.body(2)?;
        assert!(
            body.contains("Closes #1\nRefs #2\n") && !body.contains("Closes #2"),
            "{body}"
        );
        assert_eq!(member_notes(&member(4), 5), "\n## From PR #40\n\nFixes\n");
        Ok(())
    }
}
