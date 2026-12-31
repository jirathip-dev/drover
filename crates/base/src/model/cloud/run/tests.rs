use super::{lane_of, new_id, run_of, Aside, Ask, CloudEnd, CloudRun, Note, Outcome, Step};
use crate::model::{IssueStage, QueueEntry};
use anyhow::Result;
use serde_json::json;

pub(super) fn run() -> Result<CloudRun> {
    Ok(serde_json::from_value(json!({
        "id": "0123456789abcdef", "repo": "demo", "issue": 1, "pr": 2, "branch": "issue-1", "base": "staging",
        "from": "aaa", "upstream": "bbb", "text": "Fixes #1", "round": 1, "reason": "checks failed",
        "back_to": ["checking", null], "lane": "drv-demo-1-fix-0123456789abcdef", "folder": "/tmp/x",
        "local_branch": "drover-cloud/x", "step": "stopped", "tip": "ccc", "pins": [], "named": [],
        "seen": false, "pushes": 0, "machine_told": false, "removed": false,
        "note": {"finished": true, "text": null}
    }))?)
}

fn whole() -> CloudEnd {
    CloudEnd {
        head: Some("ccc".into()),
        landed: true,
        gone: true,
        ..CloudEnd::default()
    }
}

#[test]
fn only_the_lane_of_a_cloud_fix_has_an_id_in_its_name() -> Result<()> {
    let (id, other) = (new_id()?, new_id()?);
    assert_ne!(id, other);
    assert_eq!(run_of(&lane_of("drv-demo-1-fix", &id)), Some(id.as_str()));
    let names = "drv-demo-1-fix drv-a-fix-12-impl drv-a-fix-0123456789abcde-1-fix my-fix-0123456789abcdef \
                 drv-demo-1-fix-0123456789ABCDEF drv-demo-1-fix-0123456789abcdef0";
    for name in names.split(' ') {
        assert_eq!(run_of(name), None, "{name}");
    }
    Ok(())
}

fn note(run: &mut CloudRun) {
    if let Some(why) = run.end_fault() {
        run.doubt(why);
    }
}

#[test]
fn a_report_that_changes_what_was_final_makes_the_result_unknown_for_good() -> Result<()> {
    let other = |change: fn(&mut CloudEnd)| {
        let mut end = whole();
        change(&mut end);
        end
    };
    for (later, known) in [
        (whole(), true),
        (other(|end| end.unsaved_lost = Some(true)), true),
        (other(|end| end.gone = false), false),
        (other(|end| end.head = Some("ddd".into())), false),
        (other(|end| end.landed = false), false),
        (other(|end| end.kept = Some("refs/x".into())), false),
    ] {
        let mut run = run()?;
        run.reported(Some(whole()));
        run.reported(None);
        run.reported(Some(later.clone()));
        run.reported(Some(whole()));
        note(&mut run);
        assert_eq!(run.faults().is_empty(), known, "{later:?}");
        assert_eq!(run.end, Some(whole()), "the first final report stays");
        assert!(run.named.contains(&later.head.clone().unwrap_or_default()));

        let mut copying = self::run()?;
        copying.reported(Some(CloudEnd { gone: false, ..later }));
        copying.reported(Some(whole()));
        note(&mut copying);
        assert_eq!(copying.faults(), Vec::<String>::new(), "it was not final");
    }
    Ok(())
}

#[test]
fn a_lane_that_is_gone_before_the_note_has_an_unknown_result() -> Result<()> {
    let mut lost = run()?;
    lost.seen = true;
    lost.is_lost();
    assert_eq!((lost.step, lost.has_all(), lost.removed), (Step::Noted, false, true));
    assert!(lost.faults().concat().contains("gone from Shed"));

    let mut after = run()?;
    after.reported(Some(whole()));
    note(&mut after);
    after.step = Step::Noted;
    after.is_lost();
    assert_eq!((after.faults(), after.removed), (Vec::new(), true));
    Ok(())
}

#[test]
fn a_text_is_new_only_if_more_than_its_edges_changed() -> Result<()> {
    for (text, is_new) in [("Fixes #1\n", false), ("Fixes #1\n\nMore.", true)] {
        let text = Some(text.to_string());
        let note = Some(Note { finished: true, text });
        assert_eq!(CloudRun { note, ..run()? }.new_text().is_some(), is_new);
    }
    Ok(())
}

#[test]
fn both_deadlines_run_from_the_one_request() -> Result<()> {
    let ask: Ask = serde_json::from_value(json!({
        "agent": "claude", "model": null, "effort": null, "account": null, "prompt": "go", "ttl_mins": 120,
        "asked_at": 1_000
    }))?;
    let (start, machine) = (1_000 + 20 * 60, 1_000 + 135 * 60);
    assert!(!ask.start_is_over(start - 1) && ask.start_is_over(start));
    assert!(!ask.machine_is_over(machine - 1) && ask.machine_is_over(machine));
    Ok(())
}

#[test]
fn a_result_that_was_set_aside_lets_the_fix_go_on_here() -> Result<()> {
    let mut before: QueueEntry = serde_json::from_value(
        json!({"repo": "demo", "issue": 1, "position": 0, "stage": "fix", "round": 1,
            "blocked_by": [], "lane": null, "pr_number": 2, "pr_url": null, "issue_url": null, "title": null,
            "head_sha": null, "failed_heads": [], "last_verdict": null, "waiting": null, "updated_at": 0}),
    )?;
    before.start_round(1, "aaa", "checks failed");
    let after = |mut entry: QueueEntry, outcome: Outcome| -> Result<QueueEntry> {
        let outcome = Some(outcome);
        entry.after_cloud_fix(&CloudRun { outcome, ..run()? });
        Ok(entry)
    };
    let aside = |goes_on: bool| {
        let nothing = Aside::default();
        Outcome::Aside(Aside { goes_on, ..nothing })
    };
    let mut here = before.clone();
    here.workflow.fixes_here = Some("bbb".into());
    let done = after(here, Outcome::Published)?;
    assert_eq!((&done.workflow.fixes_here, done.interrupted_fix("aaa")), (&None, None));

    let mut claimed = before.clone();
    claimed.forget_fix();
    claimed.stage = IssueStage::Queued;
    let same = after(claimed, aside(true))?;
    let reason = same.interrupted_fix("aaa");
    assert_eq!(reason, Some("checks failed"), "no claim changes it");
    assert_eq!(same.workflow.fixes_here.as_deref(), Some("aaa"));
    assert_eq!(same.interrupted_fix("bbb"), None, "another head is judged afresh");
    assert_eq!(after(before, aside(false))?.interrupted_fix("aaa"), None);
    Ok(())
}
