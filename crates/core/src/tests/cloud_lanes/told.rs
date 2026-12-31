use super::super::bundle::{bundled, queued};
use super::super::liveness::backdate;
use super::super::spike::age_spike;
use super::super::{acted, entry, finish};
use super::slots::{full, BUSY};
use super::{Rig, LANE};
use crate::config::ProviderKind;
use crate::host::RepoHost;
use anyhow::Result;
use std::collections::BTreeMap;

fn runs_in_the_cloud(rig: &Rig, cloud: bool) -> Result<()> {
    rig.lanes
        .with_state(|s| s.lanes.values_mut().for_each(|lane| lane.cloud = cloud))
}

fn private_note(rig: &Rig, arrives: bool) -> Result<()> {
    let sent = || rig.lanes.with_state(|s| s.sent.len());
    let before = sent()?;
    let clean = rig.svc.amend("demo", 1, "Use the v2 API", false, "owner")?;
    assert_eq!((clean.lane_notified.as_deref(), sent()?), (Some(LANE), before + 1));

    let note = "Ask SecretClient first";
    let private = rig.svc.amend("demo", 1, note, false, "owner")?;
    let told = serde_json::to_string(&(&private, rig.events("amended")?))?;
    assert!(
        told.contains("Ask *** first") && !told.contains("SecretClient"),
        "{told}"
    );
    let saved = entry(&rig.svc, 1)?.workflow.notes;
    assert!(saved.values().any(|kept| kept.contains(note)), "for the next lane");
    assert!(rig.host.get_issue(1)?.body.contains(note));
    let why = private.lane_error.unwrap_or_default();
    assert_eq!(why.contains("not sent") && why.contains("private"), !arrives, "{why}");
    assert_eq!(
        (private.lane_notified.is_some(), sent()? == before + 2),
        (arrives, arrives)
    );
    Ok(())
}

#[test]
fn in_a_cloud_repo_a_private_note_reaches_no_running_lane_and_elsewhere_it_does() -> Result<()> {
    for (tag, enabled, body, in_cloud) in [
        ("away", true, "AC: notes", 1),
        ("here", true, "AC: notes for SecretClient", 0),
        ("no-cloud", false, "AC: notes", 0),
    ] {
        let rig = Rig::new(&format!("amend-{tag}"), ProviderKind::Anvil, enabled, |_| {})?;
        rig.queue(body)?;
        rig.tick()?;
        assert_eq!(rig.in_cloud()?.len(), in_cloud, "{tag}");
        private_note(&rig, !enabled)?;
    }
    Ok(())
}

#[test]
fn a_private_note_does_not_leave_after_a_late_start_a_removal_and_a_new_queue_entry() -> Result<()> {
    let rig = full("amend-requeued", true)?;
    rig.lanes.with_state(|s| s.cloud_error = Some("timed out".into()))?;
    rig.tick()?;
    assert!(entry(&rig.svc, 1)?.workflow.cloud_late);
    rig.svc.queue_remove("demo", 1, "test")?;
    rig.svc.queue_add("demo", 1, "test")?;
    rig.host.with_state(|s| {
        s.issues
            .values_mut()
            .for_each(|issue| issue.body = "for SecretClient".into());
    })?;
    finish(&rig.lanes, BUSY, "done")?;
    rig.tick()?;
    assert!(
        !entry(&rig.svc, 1)?.workflow.cloud_late,
        "the late machine is forgotten"
    );
    let here = rig.lanes.with_state(|s| s.lanes.get(LANE).map(|l| l.cloud))?;
    assert_eq!(here, Some(false));
    private_note(&rig, false)
}

#[test]
fn an_amendment_is_reported_as_not_sent_when_shed_does_not_list_its_lanes() -> Result<()> {
    let rig = Rig::new("amend-deaf", ProviderKind::Anvil, false, |_| {})?;
    rig.queue("AC: notes")?;
    rig.tick()?;
    rig.lanes.with_state(|s| s.fail_list = true)?;
    let saved = rig.svc.amend("demo", 1, "Use the v2 API", false, "owner")?;
    assert!(saved.notes.contains("Use the v2 API"));
    assert_eq!(saved.lane_notified, None);
    let why = saved.lane_error.unwrap_or_default();
    assert!(why.contains("not sent, because Shed did not list its lanes"), "{why}");
    assert_eq!(rig.lanes.with_state(|s| s.sent.len())?, 0);

    rig.lanes.with_state(|s| {
        s.fail_list = false;
        s.lanes.values_mut().for_each(|lane| lane.state = "done".into());
    })?;
    let ended = rig.svc.amend("demo", 1, "Keep the old route", false, "owner")?;
    assert_eq!((ended.lane_notified, ended.lane_error), (None, None));
    rig.lanes.with_state(|s| s.lanes = BTreeMap::new())?;
    let alone = rig.svc.amend("demo", 1, "Keep the old name", false, "owner")?;
    assert_eq!((alone.lane_notified, alone.lane_error), (None, None));
    assert_eq!(rig.lanes.with_state(|s| s.sent.len())?, 0);
    Ok(())
}

#[test]
fn a_nudge_that_does_not_arrive_is_reported_and_the_silent_lane_is_still_replaced() -> Result<()> {
    for cloud in [true, false] {
        let rig = Rig::new("nudge-refused", ProviderKind::Anvil, true, |r| {
            r.private_names = vec!["what blocks you".into()];
            r.max_rounds = 1;
        })?;
        rig.queue("AC: notes")?;
        rig.tick()?;
        assert_eq!(rig.in_cloud()?.len(), 1);
        runs_in_the_cloud(&rig, cloud)?;
        rig.tick()?;
        backdate(&rig.svc, 1300)?;
        let quiet = rig.tick()?;
        assert!(
            acted(&quiet, "the nudge did not arrive: not sent") && !acted(&quiet, "nudged"),
            "{quiet:?}"
        );
        assert_eq!(rig.lanes.with_state(|s| s.sent.len())?, 0);
        backdate(&rig.svc, 1300)?;
        let closed = rig.tick()?;
        assert!(
            acted(&closed, "closed for respawn 1/1") && !acted(&closed, "nudge"),
            "{closed:?}"
        );
    }
    Ok(())
}

#[test]
fn the_lane_of_a_bundle_in_a_cloud_repo_does_not_get_a_private_reason() -> Result<()> {
    for (cloud_repo, why, arrives) in [
        (true, "for SecretClient", false),
        (true, "too large", true),
        (false, "for SecretClient", true),
    ] {
        let rig = Rig::new("bundle-told", ProviderKind::Anvil, cloud_repo, |_| {})?;
        let issues = queued(&rig.svc, &rig.host, &["One", "Two", "Three"])?;
        let bundle = bundled(&rig.svc, &issues, true)?;
        rig.tick()?;
        runs_in_the_cloud(&rig, false)?;
        let report = rig.svc.triage_unbundle("demo", bundle, &[3], Some(why), None, "test")?;
        let refused = report.left.iter().any(|left| left.contains("not sent"));
        let sent = rig.lanes.with_state(|s| s.sent.len())?;
        assert_eq!((refused, sent), (!arrives, usize::from(arrives)), "{why}: {report:?}");
    }
    Ok(())
}

#[test]
fn a_spike_lane_that_could_not_be_told_to_wrap_up_is_reported_and_still_closed() -> Result<()> {
    let rig = Rig::new("wrap-up-refused", ProviderKind::Anvil, true, |r| {
        r.private_names = vec!["Time is up".into()];
        r.spike_grace_secs = 120;
    })?;
    let issue = rig
        .host
        .create_issue("Try gadgets", "Question: can they stream?", &[])?;
    rig.svc.queue_add_spike("demo", issue.number, Some(600), "test")?;
    rig.tick()?;
    runs_in_the_cloud(&rig, false)?;
    age_spike(&rig.svc, issue.number, 601)?;
    let up = rig.tick()?;
    assert!(
        acted(&up, "could not be told to wrap up") && !acted(&up, "told lane"),
        "{up:?}"
    );
    assert_eq!(rig.lanes.with_state(|s| s.sent.len())?, 0);
    let kept = rig.events("spike-timebox")?;
    let error = kept.first().and_then(|e| e.data.get("error")?.as_str());
    assert!(error.is_some_and(|why| why.contains("not sent")), "{kept:?}");
    age_spike(&rig.svc, issue.number, 120)?;
    let closed = rig.tick()?;
    assert!(acted(&closed, "spike time box and grace ran out"), "{closed:?}");
    Ok(())
}
