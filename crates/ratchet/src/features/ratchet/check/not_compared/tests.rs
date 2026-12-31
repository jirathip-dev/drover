use super::*;
use crate::db::Store;
use crate::ratchet::check::run;
use crate::ratchet::share::Share;
use crate::ratchet::store as records;
use crate::test_support::FakeLab;

const SPEED: &str = "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"true\"\n\
                     guard = \"pr\"\npaths = [\"src/**\"]\n";

fn lab(broken: &'static str) -> FakeLab {
    FakeLab {
        recipes: [("speed-app".into(), SPEED.into())].into(),
        values: [("status-ms".into(), (10.0, 10.0))].into(),
        changed: vec!["src/main.rs".into()],
        measured: Vec::new(),
        broken: vec![broken],
        law_change: None,
    }
}

fn outcome(store: &Store, issue: u64, body: &str, broken: &'static str) -> Result<Outcome> {
    let pr = Pr {
        repo: "demo",
        issue,
        head_sha: "h1",
        body,
    };
    run(store, &pr, Some(&mut lab(broken)), "t")
}

#[test]
fn bug_210_a_pr_passes_with_a_note_when_only_the_base_can_not_be_measured() -> Result<()> {
    let store = Store::open_memory()?;
    let out = outcome(&store, 1, "", "before")?;
    assert!(out.ok() && out.has_news() && out.rows.is_empty(), "{out:?}");
    assert!(out.checks_alone().is_none(), "it may still join a batch");
    assert_eq!(
        out.report(),
        "ratchet note, not a failure: speed-app status-ms: nothing to compare with, it fails before this change and \
         works with it: before is broken"
    );
    let events = store.events_of_kinds("demo", &["ratchet-not-compared"])?;
    let told: Vec<_> = events.iter().map(|e| (e.issue, e.data.get("metric"))).collect();
    assert_eq!(told, [(Some(1), Some(&json!("status-ms")))]);
    let why = "nothing to compare with, it fails *** this change and works with it: *** is broken";
    let kept: Vec<_> = events.iter().filter_map(|e| e.data.get("why")).collect();
    assert_eq!(kept, [why], "the event keeps the masked text");
    let failed = outcome(&store, 1, "", "both")?;
    assert!(!failed.ok() && failed.not_compared.is_empty(), "{failed:?}");
    Ok(())
}

#[test]
fn bug_210_a_job_pr_need_not_prove_what_nobody_can_compare() -> Result<()> {
    let store = Store::open_memory()?;
    records::record_job_issue(&store, "demo", "speed-app", 5, Some("perf"), "t")?;
    records::record_idea(&store, "demo", "speed-app", 5, 9, "faster", Share::Times(120.0), "t")?;
    let aimed = "## Biggest idea\nWhole goal: #9\n";
    let refused = |body: &str, broken| -> Result<Vec<&str>> {
        Ok(outcome(&store, 5, body, broken)?
            .refusals
            .iter()
            .map(Refusal::code)
            .collect())
    };
    store.append_event("demo", Some(9), "spawn-impl", "t", &json!({}))?;
    assert_eq!(refused(aimed, "before")?, Vec::<&str>::new());
    assert_eq!(refused(aimed, "both")?, ["RATCHET_FLAT", "NO_BASELINE"]);
    assert_eq!(refused(&format!("{aimed}Idea: #77\n"), "before")?, ["RATCHET_FLAT"]);
    assert_eq!(refused("Fixes #5", "before")?, ["RATCHET_AIM"]);
    Ok(())
}
