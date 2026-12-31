use super::*;
use crate::db::Store;
use crate::ratchet::check::{run, run_guards, Pr};
use crate::ratchet::store::record_job_issue;
use crate::test_support::FakeLab;

const SPEED: &str = "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"true\"\n";
const AIMED: &str = "## Biggest idea\nWhole goal: not possible:\n```\nx\n```\n```\ny\n```\n";

fn job_pr(speed: f64, bugs: f64, broken: &[&'static str]) -> Result<Outcome> {
    let mut lab = FakeLab::guards(&[("bugs-covered", 10.0, bugs)], broken);
    lab.recipes.insert("speed-app".into(), SPEED.into());
    lab.values.insert("status-ms".into(), (10.0, speed));
    let store = Store::open_memory()?;
    record_job_issue(&store, "demo", "speed-app", 5, Some("perf"), "t")?;
    let pr = Pr {
        repo: "demo",
        issue: 5,
        head_sha: "h1",
        body: AIMED,
    };
    run(&store, &pr, Some(&mut lab), "t")
}

#[test]
fn issue_288_a_host_error_refuses_nothing_and_a_real_refusal_stands_next_to_it() -> Result<()> {
    for (speed, bugs, broken, refused, no_verdict) in [
        (5.0, 10.0, &["files:status-ms"][..], &[][..], true),
        (5.0, 10.0, &["files:status-ms", "both"], &[], false),
        (10.0, 10.0, &["files:bugs-covered"], &["RATCHET_FLAT"], false),
        (
            12.0,
            10.0,
            &["files:bugs-covered"],
            &["RATCHET_WORSE", "RATCHET_FLAT"],
            false,
        ),
        (5.0, 9.0, &["files:status-ms"], &[], true),
    ] {
        let out = job_pr(speed, bugs, broken)?;
        let codes: Vec<_> = out.refusals.iter().map(Refusal::code).collect();
        assert_eq!(codes, refused, "{}", out.report());
        assert!(!out.ok() && out.report().contains("Too many open files"));
        let host = out.host_worked().is_err_and(|err| is_host_fault(&err));
        assert_eq!(host, no_verdict, "{broken:?} {refused:?}");
    }
    Ok(())
}

#[test]
fn issue_288_the_guards_of_a_batch_have_no_verdict_after_a_host_error() -> Result<()> {
    let mut lab = FakeLab::guards(&[("bugs-covered", 1.0, 1.0)], &["files:bugs-covered"]);
    let out = run_guards(&mut lab, "base1", "h1")?;
    assert!(out.host_worked().is_err_and(|err| is_host_fault(&err)));
    Ok(())
}
