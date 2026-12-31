use super::{CloudFixes, Go, Halt, OrWait, Told};
use crate::cloud::pr_body;
use crate::cloud::runs::Seen;
use crate::db::Store;
use crate::drive::lane_push::LanePush;
use crate::model::cloud::run::{CloudRun, Note, Outcome, Step};
use crate::model::report::DriveReport;
use crate::model::AskRecord;
use anyhow::Result;
use serde_json::json;

pub(super) struct Settling<'a, 't> {
    pub fixes: &'a CloudFixes<'a>,
    pub run: CloudRun,
    pub told: &'a mut Told<'t>,
}

impl CloudFixes<'_> {
    pub(in crate::drive) fn settle(
        &self,
        report: &mut DriveReport,
        asks: &mut Vec<AskRecord>,
    ) -> Result<Vec<(u64, String)>> {
        let runs = self.ctx.store.with(|s| s.open_cloud_runs(self.ctx.repo_name))?;
        let mut told = Told {
            report,
            asks,
            pushed: Vec::new(),
        };
        for run in runs {
            self.settle_one(run, &mut told)?;
        }
        Ok(told.pushed)
    }

    fn settle_one(&self, run: CloudRun, told: &mut Told<'_>) -> Result<()> {
        if run.step <= Step::Asked {
            return self.give_up(run, told.report);
        }
        let mut one = Settling { fixes: self, run, told };
        let went = one.go();
        let Settling { mut run, told, .. } = one;
        match went {
            Err(halt) => self.waits(&mut run, halt, told.report),
            Ok(true) => Ok(()),
            Ok(false) => self.ctx.store.with(|s| s.cloud_run_waits(&mut run, None)).map(drop),
        }
    }
}

impl Settling<'_, '_> {
    fn go(&mut self) -> Go<bool> {
        if self.run.step < Step::Stopped && !self.has_ended()? {
            return Ok(false);
        }
        let back = self.comes_back();
        self.fixes.watch_machine(&mut self.run, self.told.report)?;
        back?;
        self.fixes.pin(&mut self.run)?;
        if self.run.step < Step::Decided {
            self.decide()?;
        }
        self.end()?;
        Ok(true)
    }

    fn comes_back(&mut self) -> Go {
        if self.run.step < Step::Stopped {
            let what = format!("Shed has not stopped cloud lane {} yet", self.run.lane);
            let seen = self.fixes.runs.stop(&self.run.lane).or_wait(&what)?;
            self.hears(seen, |run| run.step = Step::Stopped)?;
        }
        if self.run.step == Step::Stopped {
            self.wait_for_end()?;
        }
        if self.run.step == Step::Stopped {
            self.note()?;
        }
        if !self.run.removed {
            self.fixes.remove(&mut self.run)?;
        }
        Ok(())
    }

    pub(super) fn say(&mut self, what: &str) {
        let line = format!("cloud lane {}: {what}", self.run.lane);
        self.fixes.say(self.run.issue, self.told.report, &line);
    }

    pub(super) fn reach(&mut self, step: Step) -> Result<()> {
        self.run.step = step;
        self.fixes.save(&self.run)
    }

    fn hears(&mut self, seen: Option<Seen>, then: impl FnOnce(&mut CloudRun)) -> Result<()> {
        self.fixes.hears(&mut self.run, seen, then)
    }

    fn has_ended(&mut self) -> Go<bool> {
        if self.run.step == Step::Prompted && self.run.cut.is_none() {
            self.run.cut = Some("nothing tells whether the prompt arrived".into());
        }
        let is_over = self.run.cut.is_some() || self.run.stopped;
        let what = format!("Shed does not answer about cloud lane {}", self.run.lane);
        let seen = self.fixes.runs.look(&self.run.lane);
        if is_over && seen.is_err() {
            return Ok(true);
        }
        let seen = seen.or_wait(&what)?;
        let ended = seen.as_ref().is_none_or(|seen| !seen.lane.is_live());
        self.hears(seen, |_| ())?;
        Ok(is_over || ended)
    }

    fn machine_is_over(&self) -> bool {
        let ask = self.run.ask.as_ref();
        ask.is_none_or(|ask| ask.machine_is_over(Store::now_ts()))
    }

    fn wait_for_end(&mut self) -> Go {
        if self.run.machine_is_gone() {
            return Ok(());
        }
        let over = self.machine_is_over();
        if over {
            self.run
                .doubt("Shed did not confirm within the machine's lifetime that everything came back");
        }
        let what = format!("Shed still copies the commits of cloud lane {}", self.run.lane);
        let seen = self.fixes.runs.look(&self.run.lane);
        if over && seen.is_err() {
            return Ok(());
        }
        self.hears(seen.or_wait(&what)?, |_| ())?;
        if over || self.run.machine_is_gone() || self.run.step > Step::Stopped {
            return Ok(());
        }
        Err(Halt::Wait {
            what,
            why: "Drover notes the result after that".into(),
        })
    }

    fn note(&mut self) -> Go {
        match self.fixes.runs.last_turn(&self.run.lane) {
            Ok(Some(turn)) => {
                self.run.note = Some(Note {
                    finished: turn.finished,
                    text: pr_body(&turn.text),
                });
            }
            Ok(None) => return Ok(self.hears(None, |_| ())?),
            Err(err) if self.machine_is_over() => {
                let why = self.fixes.ctx.cfg.scrub(&format!("{err:#}"));
                self.run
                    .doubt(format!("the lane's last answer could not be read: {why}"));
            }
            Err(err) => {
                let what = format!("Shed does not give the last answer of cloud lane {}", self.run.lane);
                return Err(err).or_wait(&what);
            }
        }
        self.fixes.pin(&mut self.run)?;
        if let Some(why) = self.run.end_fault() {
            self.run.doubt(why);
        }
        let end = self.run.end.clone().unwrap_or_default();
        if let Some((kept, head)) = end.kept.zip(end.head) {
            let clone = self.fixes.clone_dir();
            let holds = self.fixes.folder(&clone, &self.run).holds(&kept, &head);
            if !holds.is_ok_and(|holds| holds) {
                self.run
                    .doubt(format!("`{kept}` does not hold the machine's last commit"));
            }
        }
        Ok(self.reach(Step::Noted)?)
    }

    fn end(&mut self) -> Result<()> {
        if let Some(Outcome::Aside(aside)) = self.run.outcome.clone() {
            if let Some(found) = aside.leak {
                self.ask_owner(found)?;
            }
            let what = self.run.left().unwrap_or_default();
            self.say(&what);
        }
        let run = &self.run;
        let aside = match &run.outcome {
            Some(Outcome::Aside(aside)) => Some(aside),
            _ => None,
        };
        let end = run.end.clone().unwrap_or_default();
        let data = json!({"lane": run.lane, "pr": run.pr, "round": run.round, "branch": run.branch,
                          "head_sha": run.from, "published": aside.is_none(), "reason": aside.map(|a| &a.why),
                          "result": end.head, "kept": run.pins, "text": aside.and_then(|a| a.text.as_ref()),
                          "unsaved_lost": end.unsaved_lost});
        let mut events = vec![("cloud-fix-ended", data)];
        events.extend(self.fixes.tidy(run, run.tip.as_deref(), self.told.report));
        let actor = self.fixes.actor;
        self.fixes.ctx.store.with(|s| s.end_cloud_run(run, &events, actor))
    }

    fn ask_owner(&mut self, found: String) -> Result<()> {
        let (ctx, host, actor) = (self.fixes.ctx, self.fixes.host, self.fixes.actor);
        let entry = ctx.store.with(|s| s.queue_get(&self.run.repo, self.run.issue))?;
        let Some(mut entry) = entry.filter(|entry| !entry.stage.is_terminal()) else {
            return Ok(());
        };
        let (push, branch) = (LanePush { ctx, host, actor }, (self.run.branch.as_str(), true));
        push.ask_about_leak(
            &mut entry,
            None,
            branch,
            (found, true),
            self.told.report,
            self.told.asks,
        )
    }
}
