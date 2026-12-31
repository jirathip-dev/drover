use super::settle::Settling;
use super::start::is_open_at;
use super::{Go, Halt, OrWait};
use crate::git_push::fix::FixCommit;
use crate::git_push::fix_git::FixGit;
use crate::host::is_refused;
use crate::model::cloud::run::{Aside, Outcome, Step};
use crate::model::HostPr;
use anyhow::{Context, Result};
use std::path::Path;

const STOPPED: &str = "the owner stopped the lane or parked the issue";
const OTHER_COMMITS: &str = "the PR got other commits while the lane ran";
const PUSHES: u32 = 3;
const CHANGED_TEXT: &str = "somebody changed the PR's text while the lane ran";

type Kept = Option<Aside>;

impl Settling<'_, '_> {
    pub(super) fn decide(&mut self) -> Go {
        let clone = self.fixes.clone_dir();
        let kept = self.publish(&clone)?;
        self.run.outcome = Some(match kept {
            None => Outcome::Published,
            Some(aside) => Outcome::Aside(Aside {
                why: self.fixes.ctx.cfg.scrub(&aside.why),
                text: self.keep_text(&clone)?,
                ..aside
            }),
        });
        Ok(self.reach(Step::Decided)?)
    }

    fn keep_text(&self, clone: &Path) -> Go<Option<String>> {
        let note = self.run.note.as_ref();
        let text = note.and_then(|note| note.text.as_deref());
        let kept = text.map(|text| self.fixes.folder(clone, &self.run).keep_text(text));
        kept.transpose().or_wait("Git does not keep the text of a cloud fix")
    }

    fn silent(&self) -> String {
        format!("the host does not answer about PR #{}", self.run.pr)
    }

    fn commit<'b>(&'b self, clone: &'b Path) -> Result<FixCommit<'b>> {
        let run = &self.run;
        Ok(FixCommit {
            git: FixGit {
                cfg: self.fixes.ctx.cfg,
                clone,
            },
            branch: &run.branch,
            from: &run.from,
            tip: run.result().context("the cloud fix has no result")?,
            upstream: &run.upstream,
        })
    }

    fn known_faults(&self, clone: &Path) -> Go<Vec<String>> {
        let mut faults = self.run.faults();
        if faults.is_empty() {
            let adds = self.commit(clone)?.only_adds();
            if !adds.or_wait("Git does not compare the commits of a cloud fix")? {
                faults.push("the lane replaced commits that the PR already has".into());
            }
        }
        Ok(faults)
    }

    fn shown(&self) -> Result<Result<HostPr, String>> {
        let run = &self.run;
        let pr = match self.fixes.host.get_pr_fresh(run.pr) {
            Ok(pr) => pr,
            Err(err) if is_refused(&err) => return Ok(Err(format!("the host does not show PR #{}: {err:#}", run.pr))),
            Err(err) => return Err(err),
        };
        if is_open_at(&pr, run.pr, &run.branch, &run.base) {
            return Ok(Ok(pr));
        }
        Ok(Err(if pr.number != run.pr {
            format!("the host shows PR #{} instead of PR #{}", pr.number, run.pr)
        } else if pr.state.eq_ignore_ascii_case("open") {
            format!("PR #{} has other branches now", run.pr)
        } else {
            format!("PR #{} is {}", run.pr, pr.state)
        }))
    }

    fn aside(&self, why: impl Into<String>) -> Go<Kept> {
        let shown = self.shown().or_wait(&self.silent())?;
        Ok(Some(Aside {
            why: why.into(),
            goes_on: shown.is_ok(),
            ..Aside::default()
        }))
    }

    fn publish(&mut self, clone: &Path) -> Go<Kept> {
        let mut faults = self.known_faults(clone)?;
        let always = !faults.is_empty();
        faults.extend(self.run.stopped.then(|| STOPPED.into()));
        if !faults.is_empty() {
            let aside = self.aside(faults.join(", and "))?;
            return Ok(aside.map(|aside| Aside { always, ..aside }));
        }
        if self.fixes.ctx.cfg.paused {
            return Err(Halt::Wait {
                what: format!("the result of cloud lane {} waits", self.run.lane),
                why: "the repo is paused".into(),
            });
        }
        let leak = self.commit(clone)?.leak(self.run.new_text());
        let branch = self.commit(clone)?.on_host();
        let shown = self.shown().or_wait(&self.silent())?;
        let branch = match &shown {
            Ok(_) => branch.or_wait(&self.silent())?,
            Err(_) => branch.ok().flatten(),
        };
        match leak {
            Ok(None) => {}
            Ok(Some(leak)) => {
                let published = leak.published || branch.is_some_and(|branch| branch.has_result);
                let aside = self.aside(format!("the leak scan found {}", leak.found))?;
                let leak = published.then_some(leak.found);
                return Ok(aside.map(|aside| Aside { leak, ..aside }));
            }
            Err(err) => return self.aside(format!("the leak scan failed: {err:#}")),
        }
        let pr = match shown {
            Ok(pr) => pr,
            Err(why) => return self.aside(why),
        };
        let Some(branch) = branch else {
            return self.aside(format!("the host has no branch `{}` any more", self.run.branch));
        };
        if branch.has_result {
            self.has_landed(branch.at);
            return Ok(None);
        }
        if !pr.head_sha.eq_ignore_ascii_case(&branch.at) {
            let why = format!(
                "the host shows the PR at {} and its branch at {}",
                pr.head_sha, branch.at
            );
            return self.aside(why);
        }
        if !branch.at.eq_ignore_ascii_case(&self.run.from) {
            return self.aside(OTHER_COMMITS);
        }
        self.send(clone, &pr)
    }

    fn is_stopped_now(&self) -> Result<bool> {
        let saved = self.fixes.ctx.store.with(|s| s.cloud_run(&self.run.lane))?;
        Ok(saved.is_none_or(|run| run.stopped))
    }

    fn send(&mut self, clone: &Path, pr: &HostPr) -> Go<Kept> {
        if self.run.has_commits() && self.run.pushes >= PUSHES {
            return self.aside(format!("the push did not arrive in {PUSHES} tries"));
        }
        let kept = self.send_text(pr)?;
        if kept.is_some() || !self.run.has_commits() {
            return Ok(kept);
        }
        if self.is_stopped_now()? {
            return self.aside(STOPPED);
        }
        self.run.pushes = self.run.pushes.saturating_add(1);
        self.fixes.save(&self.run)?;
        let failed = self.commit(clone)?.push().err();
        self.fixes.host.invalidate_cache();
        let branch = self.commit(clone)?.on_host().or_wait(&self.silent())?;
        let why = failed.map_or_else(|| "the host does not show the commits".into(), |err| format!("{err:#}"));
        match branch {
            Some(branch) if branch.has_result => {
                self.has_landed(branch.at);
                Ok(None)
            }
            Some(branch) if !branch.at.eq_ignore_ascii_case(&self.run.from) => self.aside(OTHER_COMMITS),
            Some(_) if self.run.pushes < PUSHES => Err(Halt::Wait {
                what: format!(
                    "the push of cloud lane {} did not arrive, and Drover tries it again",
                    self.run.lane
                ),
                why,
            }),
            _ => self.aside(format!("the push did not arrive: {why}")),
        }
    }

    fn has_landed(&mut self, at: String) {
        self.fixes.host.invalidate_cache();
        self.say(&format!("`{}` has its commits ({at})", self.run.branch));
        self.told.pushed.push((self.run.pr, at));
    }

    fn send_text(&mut self, pr: &HostPr) -> Go<Kept> {
        let is_there = |new: &&str| new.trim() == pr.body.trim();
        let Some(new) = self.run.new_text().filter(|new| !is_there(new)) else {
            return Ok(None);
        };
        if pr.body != self.run.text {
            if !self.run.has_commits() {
                return self.aside(CHANGED_TEXT);
            }
            self.say(&format!("{CHANGED_TEXT}, so it stays"));
            return Ok(None);
        }
        if self.is_stopped_now()? {
            return self.aside(STOPPED);
        }
        match self.fixes.host.edit_pr(self.run.pr, None, Some(new)) {
            Ok(()) => {
                self.fixes.host.invalidate_cache();
                self.say(&format!("PR #{} has its new text", self.run.pr));
                Ok(None)
            }
            Err(err) if is_refused(&err) => self.aside(format!("the host refused the new text: {err:#}")),
            Err(err) => Err(err).or_wait(&self.silent()),
        }
    }
}
