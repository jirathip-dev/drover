mod aside;
mod back;
mod leaves;
mod note;
mod publish;
mod rig;
mod start;
mod steps;
use crate::cloud::FULL_WAIT;
use crate::config::cloud::MayUse;
use crate::db::NewBundle;
use crate::drive::lookup::tests::{acted, at_its_limit, silent_after_a_nudge, tells};
use crate::git_push::run_folder::upstream_ref;
use crate::host::RepoHost;
use crate::model::{IssueStage, StageVerdict, UpdateConflict};
use crate::needs::{path, Need};
use anyhow::Result;
use drover_checks::test_support::{git, push_change};
use rig::Rig;

const FIX: &str = "drv-demo-1-fix";
const NEW_TEXT: &str = "Done.\nDROVER PR BODY START\nFixes #1\n\nNew text.\nDROVER PR BODY END";
const DONE: &str = "Fixes #1\n\nNew text.";
const BOTH: MayUse = MayUse {
    impls: true,
    fixes: true,
    ttl_mins: 120,
};

fn a_fix_after_a_review_or_a_check_runs_in_the_cloud_until_the_pr_is_right(why: &str) -> Result<()> {
    let mut rig = Rig::new(&format!("goes-{why}"), why)?;
    rig.busy = true;
    let long = format!("{}\nthe last finding", "a finding\n".repeat(2_000));
    rig.failed(why, &long)?;
    let head = rig.published()?;
    rig.tick(&format!("spawned fix round 1 ({why} failed)"))?;

    let sent = rig.vms.with_state(|s| s.runs.asked.clone())?;
    let [(spec, upstream)] = sent.as_slice() else {
        anyhow::bail!("expected one cloud lane: {sent:?}");
    };
    let run = rig.run()?;
    assert_eq!((upstream, &spec.name), (&upstream_ref(&run.id), &run.lane));
    let staging = git(&rig.tmp.join("origin.git"), &["rev-parse", "staging"])?;
    assert_eq!(git(&rig.clone, &["rev-parse", upstream])?, staging);
    assert_eq!(git(&spec.cwd, &["rev-parse", "HEAD"])?, head);
    assert!(!rig.wt.exists(), "the normal checkout is not needed");
    assert!(spec.env.is_empty());
    let (said, cwd) = (&spec.prompt, spec.cwd.to_string_lossy());
    assert!(said.starts_with("Run this first."));
    let (base, branch) = (format!("origin/staging {staging}"), format!("`{}`", run.local_branch));
    let fixed_text = "`issue-1`|throwaway cloud machine|exists already".split('|');
    for told in fixed_text.chain([&*base, &branch, &long]) {
        assert!(said.contains(told), "{told}: {said}");
    }
    for ours in [&*cwd, "findings.md", "/pr-body.md", "127.0.0.1", "full-check"] {
        assert!(!said.contains(ours), "{ours} is not on the VM: {said}");
    }

    let fixed = rig.commit("file", "fixed")?;
    rig.ends(if why == "review" { NEW_TEXT } else { "Done." })?;
    rig.tick(&format!("`issue-1` has its commits ({fixed})"))?;
    let text = if why == "review" { DONE } else { "Fixes #1" };
    assert_eq!(rig.shown()?, (fixed, text.into()));
    assert!(!run.folder.exists() && rig.vms.with_state(|s| s.lanes.is_empty())?);

    rig.failed(why, "one more")?;
    rig.tick("spawned fix round 2")?;
    assert_eq!(rig.ran()?, [true, true], "no slot was free here");
    assert_ne!(rig.run()?.id, run.id);
    Ok(())
}

#[test]
fn a_fix_after_a_failed_verify_runs_in_the_cloud_too() -> Result<()> {
    let mut rig = Rig::new("verify", "review")?;
    rig.each_repo(|demo| demo.roles.push("verify".into()));
    let (sha, pass) = (rig.published()?, false);
    rig.change(|e| {
        (e.stage, e.last_verdict) = (IssueStage::Verify, Some("PASS".into()));
        e.workflow.verify = Some(StageVerdict { sha, pass });
    })?;
    rig.tick("spawned fix round 1 (verify failed)")?;
    assert_eq!(rig.ran()?, [true]);
    Ok(())
}

#[test]
fn a_repo_that_does_not_list_its_fixes_runs_them_here() -> Result<()> {
    let mut rig = Rig::new("off", "checks")?;
    rig.may.fixes = false;
    rig.tick("spawned fix round 1")?;
    assert_eq!((rig.ran()?, rig.entry()?.workflow.fixes_here), (vec![false], None));
    Ok(())
}

#[test]
fn a_repo_that_lists_only_its_fixes_builds_new_work_here() -> Result<()> {
    let mut only = Rig::new("only-fixes", "checks")?;
    only.may.impls = false;
    only.host.create_issue("Next", "AC", &[])?;
    only.store.queue_add("demo", 3, None, None, "t")?;
    tells(&only.drive()?, &["spawned fix round 1", "spawned impl lane"]);
    assert_eq!(only.ran()?, [true]);
    assert!(only.vms.with_state(|s| s.cloud_asked.is_empty())?);
    Ok(())
}

#[test]
fn a_fix_that_is_out_is_settled_after_the_owner_turned_it_off() -> Result<()> {
    let mut turned_off = Rig::started("turned-off")?;
    turned_off.may = MayUse::default();
    let made = turned_off.commit("file", "from the VM")?;
    turned_off.ends(NEW_TEXT)?;
    turned_off.tick("`issue-1` has its commits")?;
    assert_eq!(turned_off.published()?, made, "a fix that is out is settled");
    turned_off.failed("checks", "one more")?;
    turned_off.tick("spawned fix round 2")?;
    assert_eq!(turned_off.ran()?, [true, false]);
    Ok(())
}

fn a_fix_that_needs_something_of_this_host_stays_here(case: &str) -> Result<()> {
    let mut rig = Rig::new(&format!("stays-{case}"), "checks")?;
    match case {
        "conflict" => rig.mergeable(false)?,
        "update" => rig.change(|e| {
            e.workflow.update_conflict = Some(UpdateConflict {
                head: e.head_sha.clone().unwrap_or_default(),
                files: vec!["file".into()],
                extra: Vec::new(),
            });
        })?,
        "leak" => rig.change(|e| drop(e.workflow.notes.insert("leak_scan".into(), "a name".into())))?,
        "left" => rig.change(|e| crate::records::cloud::remember_left(e, "commits at refs/shed-cloud/abc"))?,
        "bundle" => {
            let part = rig.host.create_issue("Next", "AC", &[])?;
            rig.store.queue_remove("demo", 1, "t")?;
            rig.store.queue_add("demo", part.number, None, None, "t")?;
            rig.store.bundle_form(&NewBundle {
                repo: "demo",
                filed: &rig.host.get_issue(1)?,
                issues: &[part],
                keep_open: true,
                undo: "",
                actor: "t",
            })?;
            rig.failed("checks", "the parser drops a row")?;
        }
        _ => {
            let tools = r#"{"mcpServers": {"tool": {"command": "tool"}}}"#;
            push_change(&rig.tmp.join("seed"), "issue-1", &rig.published()?, ".mcp.json", tools)?;
            rig.failed("checks", "the parser drops a row")?;
            rig.each_repo(|demo| demo.mcp = vec!["tool".into()]);
        }
    }
    rig.drive()?;
    assert_eq!(rig.ran()?, [false], "{case}");
    Ok(())
}

fn a_fix_that_goes_on_with_edits_in_the_checkout_stays_here(stalled: bool) -> Result<()> {
    let mut rig = Rig::new(&format!("edits-{stalled}"), "checks")?;
    rig.may.fixes = false;
    rig.tick("spawned fix round 1")?;
    rig.may.fixes = true;
    std::fs::write(rig.wt.join("file"), "half")?;
    rig.pin_account();
    if stalled {
        silent_after_a_nudge(&rig.store, FIX, || rig.drive())?;
    } else {
        at_its_limit(&rig.vms, FIX)?;
    }
    rig.tick("spawned fix round 1")?;
    assert_eq!(rig.ran()?, [false, false], "stalled={stalled}");
    assert_eq!(std::fs::read_to_string(rig.wt.join("file"))?, "half");
    Ok(())
}

fn a_fix_without_a_free_machine_takes_whatever_is_free_first(slot_first: bool) -> Result<()> {
    let mut rig = Rig::new(&format!("full-{slot_first}"), "checks")?;
    rig.busy = true;
    rig.vms.with_state(|s| s.cloud_max = Some(0))?;
    rig.tick(FULL_WAIT)?;
    assert!(!acted(&rig.drive()?, FULL_WAIT), "told once");
    assert_eq!(rig.event("cloud-full")?.data["pr"].as_u64(), Some(rig.pr));
    let held = rig.entry()?;
    assert_eq!((held.round, held.lane), (0, None));
    assert_eq!(held.waiting.as_deref(), Some(FULL_WAIT));
    rig.busy = !slot_first;
    rig.vms.with_state(|s| s.cloud_max = Some(usize::from(!slot_first)))?;
    rig.tick("spawned fix round 1")?;
    assert_eq!(rig.ran()?, [!slot_first]);
    Ok(())
}

fn a_fix_gets_the_last_machine_before_new_work_that_is_ahead_in_the_queue(heavy: bool) -> Result<()> {
    let mut rig = Rig::new(&format!("first-{heavy}"), "checks")?;
    rig.busy = true;
    rig.each_repo(|demo| demo.heavy = heavy);
    let mut passed_over = rig.next_on_the_branch()?;
    (passed_over.workflow.impl_branch, passed_over.workflow.heavy_bypasses) = (None, 99);
    rig.store.queue_upsert(&passed_over)?;
    rig.change(|e| e.position = 99)?;
    rig.vms.with_state(|s| s.cloud_max = Some(1))?;
    rig.tick("spawned fix round 1")?;
    assert_eq!(rig.ran()?, [true], "heavy={heavy}");
    Ok(())
}

fn a_cloud_fix_that_stalls_or_meets_a_limit_goes_on_here(limit: bool) -> Result<()> {
    let mut rig = Rig::started(&format!("stop-{limit}"))?;
    rig.pin_account();
    let lane = rig.lane()?;
    if limit {
        at_its_limit(&rig.vms, &lane)?;
    } else {
        silent_after_a_nudge(&rig.store, &lane, || rig.drive())?;
    }
    rig.tick("Drover ends cloud lane")?;
    rig.tick("spawned fix round 1 (checks failed)")?;
    assert_eq!(rig.ran()?, [true, false], "limit={limit}");
    rig.goes_on(false)?;
    Ok(())
}

#[test]
fn the_early_look_at_the_pr_text_does_not_keep_a_machine() -> Result<()> {
    let rig = Rig::new("gate", "checks")?;
    let seed = rig.tmp.join("seed");
    for (need, text) in [
        (Need::GatekeeperConfig, "packs = [\"core\"]"),
        (Need::GatekeeperRun, "exit 1"),
    ] {
        push_change(&seed, "issue-1", &rig.published()?, path(need), text)?;
    }
    let bad = "Fixes #1\n\n## For humans\n[REPLACE: say what changed]";
    rig.host.edit_pr(rig.pr, None, Some(bad))?;
    rig.failed("checks", "the parser drops a row")?;
    rig.tick("spawned fix round 1")?;
    let lane = rig.lane()?;
    rig.vms.with_state(|s| {
        s.tails.insert(lane.clone(), NEW_TEXT.into());
        s.lanes.get_mut(&lane).map(|lane| lane.state = "done".into())
    })?;
    rig.drive()?;
    assert_eq!(rig.vms.with_state(|s| s.sent.len())?, 0, "no VM waits for an answer");
    assert_eq!(rig.body()?, DONE);
    Ok(())
}

drover_checks::cases! {
    a_fix_after_a_review_or_a_check_runs_in_the_cloud_until_the_pr_is_right {
        review: "review"; checks: "checks";
    }
    a_fix_that_needs_something_of_this_host_stays_here {
        conflict: "conflict"; update: "update"; leak: "leak"; left: "left"; bundle: "bundle"; tools: "tools";
    }
    a_fix_that_goes_on_with_edits_in_the_checkout_stays_here {
        stalled: true; at_its_limit: false;
    }
    a_fix_without_a_free_machine_takes_whatever_is_free_first {
        a_slot: true; a_machine: false;
    }
    a_fix_gets_the_last_machine_before_new_work_that_is_ahead_in_the_queue {
        heavy: true; light: false;
    }
    a_cloud_fix_that_stalls_or_meets_a_limit_goes_on_here {
        stalls: false; at_its_limit: true;
    }
}
