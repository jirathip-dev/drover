use super::errored::errored;
use super::late_claim::late_changes;
use super::{done, folder, Bench, FIRST, LANE};
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo};
use anyhow::{anyhow, Result};
use std::path::PathBuf;

const TOKEN: &str = "ghp_SYNTHETIC_ONLY";
const NO_VERDICT: &str = "Looked at it, ran out of time.";

struct Captured {
    root: crate::scratch::ScratchDir,
    capture: PathBuf,
    bench: Bench,
}

impl Captured {
    fn new(name: &str) -> Result<Self> {
        let root = folder(name)?;
        let cwd = root.join("issue-1");
        std::fs::create_dir_all(&cwd)?;
        let captures = crate::har::resolve_verify_har_dir(&cwd);
        std::fs::create_dir_all(&captures)?;
        let at = Self {
            capture: captures.join("home.har"),
            bench: Bench::on_disk(&cwd, "verify")?,
            root,
        };
        at.record()?;
        Ok(at)
    }

    fn record(&self) -> Result<()> {
        let url = format!("https://app.example/open?next={TOKEN}");
        std::fs::write(&self.capture, crate::drive::tests::sample_har_json(&url, 10))?;
        Ok(())
    }

    fn ends(&self, lane: LaneInfo, said: &str) -> Result<()> {
        let lane = LaneInfo {
            cwd: self.bench.cwd.to_string_lossy().into_owned(),
            ..lane
        };
        self.bench.review_ends(lane, &[said], "")?;
        self.bench.lanes.with_state(|s| {
            for lane in s.lanes.values_mut() {
                lane.role = Some("verify".into());
            }
        })
    }

    fn filed(&self) -> Result<usize> {
        let issues = self.bench.host.list_issues(true)?;
        Ok(issues.iter().filter(|i| i.number != self.bench.issue).count())
    }

    fn assert_state(&self, filed: usize, case: &str) -> Result<()> {
        let kept = std::fs::read_to_string(&self.capture)?;
        assert!(!kept.contains(TOKEN), "{case}: {kept}");
        assert_eq!(self.filed()?, filed, "{case}");
        Ok(())
    }

    fn remove(self) -> Result<()> {
        std::fs::remove_dir_all(&self.root)?;
        Ok(())
    }
}

#[test]
fn bug_454_captures_are_scrubbed_while_the_host_is_down_and_their_findings_are_filed_later() -> Result<()> {
    for is_all_down in [false, true] {
        let at = Captured::new("har-outage")?;
        let bench = &at.bench;
        let before = bench.queued()?;
        let pr = before.pr_number.ok_or_else(|| anyhow!("no PR"))?;
        at.ends(done(), &format!("{FIRST}\nVERDICT: FAIL"))?;
        bench.host.with_state(|s| {
            s.fail_list_prs = is_all_down;
            s.fail_get_pr.insert(pr);
        })?;
        for tick in 0..3 {
            let case = format!("is_all_down={is_all_down} tick={tick}");
            assert_eq!(bench.drive().is_err(), is_all_down, "{case}");
            assert_eq!(bench.queued()?.lane, before.lane, "{case}");
            at.assert_state(0, &case)?;
        }

        bench.host.with_state(|s| {
            s.fail_list_prs = false;
            s.fail_get_pr.clear();
        })?;
        let case = format!("is_all_down={is_all_down}: {:?}", bench.drive()?);
        assert_eq!(
            bench.event("verify-verdict", "verdict")?.as_deref(),
            Some("FAIL"),
            "{case}"
        );
        at.assert_state(1, &case)?;
        at.remove()?;
    }
    Ok(())
}

#[test]
fn a_failed_drive_leaves_the_captures_of_a_working_lane_alone() -> Result<()> {
    let at = Captured::new("har-working")?;
    let working = LaneInfo {
        state: "working".into(),
        ..LaneInfo::default()
    };
    at.ends(working, "Capturing.")?;
    at.bench.host.with_state(|s| s.fail_list_prs = true)?;
    assert!(at.bench.drive().is_err());
    assert!(std::fs::read_to_string(&at.capture)?.contains(TOKEN));
    at.remove()
}

#[test]
fn bug_454_a_verify_result_that_is_not_saved_files_nothing_from_its_captures() -> Result<()> {
    let at = Captured::new("har-saved")?;
    at.ends(done(), "VERDICT: PASS")?;
    let actions = at.bench.drive()?;
    at.assert_state(1, &format!("{actions:?}"))?;
    at.remove()?;

    let fail = format!("{FIRST}\nVERDICT: FAIL");
    let ends = [
        (done(), fail.as_str()),
        (done(), "VERDICT: PASS"),
        (done(), NO_VERDICT),
        (errored(), NO_VERDICT),
    ];
    for (lane, said) in ends {
        for (name, change) in late_changes() {
            let at = Captured::new("har-not-saved")?;
            at.ends(lane.clone(), said)?;
            let actions = at.bench.drive_while(change)?;
            at.assert_state(0, &format!("{} {said} {name}: {actions:?}", lane.state))?;
            at.remove()?;
        }
    }
    Ok(())
}

#[test]
fn bug_454_a_missing_verify_lane_files_findings_only_when_its_end_is_saved() -> Result<()> {
    for is_stopped in [false, true] {
        let at = Captured::new("har-missing")?;
        let actions = if is_stopped {
            at.bench
                .drive_while(|store| store.queue_stop_lane(LANE, "owner").map(drop))?
        } else {
            at.bench.drive()?
        };
        at.assert_state(
            usize::from(!is_stopped),
            &format!("is_stopped={is_stopped}: {actions:?}"),
        )?;
        at.remove()?;
    }
    Ok(())
}

#[test]
fn bug_454_a_verify_lane_of_an_issue_in_another_stage_files_findings_only_when_its_end_is_saved() -> Result<()> {
    for is_stopped in [false, true] {
        let at = Captured::new("har-stage")?;
        let mut entry = at.bench.queued()?;
        entry.stage = IssueStage::Checking;
        at.bench.store.queue_upsert(&entry)?;
        at.ends(done(), "VERDICT: PASS")?;
        let actions = if is_stopped {
            at.bench
                .drive_while(|store| store.queue_stop_lane(LANE, "owner").map(drop))?
        } else {
            at.bench.drive()?
        };
        at.assert_state(
            usize::from(!is_stopped),
            &format!("is_stopped={is_stopped}: {actions:?}"),
        )?;
        at.remove()?;
    }
    Ok(())
}

#[test]
fn bug_454_a_stalled_verify_lane_files_findings_only_when_its_stop_is_saved() -> Result<()> {
    for max_rounds in [0, 3] {
        let changes = late_changes().into_iter().filter(|(name, _)| name.contains("parked"));
        for change in changes.map(|(_, change)| Some(change)).chain([None]) {
            let mut at = Captured::new("har-stalled")?;
            at.bench.cfg.max_rounds = max_rounds;
            let working = LaneInfo {
                state: "working".into(),
                ..LaneInfo::default()
            };
            at.ends(working, "Capturing.")?;
            for _ in 0..2 {
                at.bench.drive()?;
                at.bench.store.lane_watch_backdate(LANE, 100_000)?;
            }
            let stalls = || Ok::<_, anyhow::Error>(at.bench.store.events_of_kinds("demo", &["lane-stalled"])?.len());
            if let Some(change) = change {
                let actions = at.bench.drive_while(change)?;
                assert_eq!((stalls()?, at.filed()?), (1, 0), "{actions:?}");
                assert!(
                    at.bench.lanes.with_state(|s| s.lanes.contains_key(LANE))?,
                    "{actions:?}"
                );
            }
            let actions = at.bench.drive()?;
            let case = format!("max_rounds={max_rounds} parked={}: {actions:?}", change.is_some());
            assert_eq!(stalls()?, 2, "{case}");
            at.assert_state(1, &case)?;
            at.remove()?;
        }
    }
    Ok(())
}
