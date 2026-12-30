use crate::check_runner::Runner;
use crate::db::StoreAccess;
use crate::drive::base_tests::without_base;
use crate::drive::batch::{BatchCheck, Verdict};
use crate::drive::checks::repeat::tests::Rig;
use crate::records::batch::Member;
use anyhow::Result;
use serde_json::json;
use std::time::Duration;

pub(in crate::drive) fn batch(rig: &Rig) -> BatchCheck {
    BatchCheck {
        repo: "demo".into(),
        id: "b1".into(),
        lead: 1,
        head: rig.head.clone(),
        base: rig.head.clone(),
        members: Vec::new(),
        measured: false,
        gate_body: None,
        count: 2,
        cwd: rig.cwd.clone(),
        command: rig.command(),
        overflow: false,
        runner: Runner::default(),
    }
}

#[test]
fn issue_440_a_batch_repeats_only_its_failed_gates_and_names_them() -> Result<()> {
    for (plan, green) in [("red pass", true), ("red red", false), ("red after", false)] {
        let rig = Rig::new(&[("rust/test", plan)])?;
        let check = batch(&rig);
        let store = StoreAccess::Direct(&rig.store);
        match check.run(&rig.cfg, store, &rig.trees, "test", Duration::ZERO, &|| false)? {
            Some(Verdict::Green(_)) => assert!(green),
            Some(Verdict::Red(_, failed)) => assert_eq!((green, failed.gates), (false, vec!["rust/test".to_string()])),
            _ => anyhow::bail!("no verdict"),
        }
        assert_eq!(rig.log()?, ["here all", "here rust/test"]);
        let repeats = rig.events("batch-checks-repeat")?;
        assert_eq!(repeats.len(), 1);
        assert_eq!(
            (&repeats[0]["failed_gates"], &repeats[0]["batch"]),
            (&json!(["rust/test"]), &json!("b1"))
        );
    }
    Ok(())
}

#[test]
fn issue_440_a_host_fault_while_a_batch_plans_its_repeat_starts_no_repeat() -> Result<()> {
    for (how, fault) in [
        ("echo 'write failed: No space left on device' >&2; exit 1", true),
        ("exit 137", true),
        ("exit 2", false),
    ] {
        let rig = Rig::new(&[("rust/test", "red pass")])?;
        rig.break_the_plan(how)?;
        let store = StoreAccess::Direct(&rig.store);
        let verdict = batch(&rig).run(&rig.cfg, store, &rig.trees, "test", Duration::ZERO, &|| false)?;
        let host = matches!(verdict, Some(Verdict::HostError(_)));
        assert_eq!(
            (host, matches!(verdict, Some(Verdict::Green(_)))),
            (fault, !fault),
            "{how}"
        );
        let runs = if fault { 1 } else { 2 };
        assert_eq!(rig.log()?, vec!["here all"; runs], "{how}");
        assert_eq!(rig.events("batch-checks-repeat")?.len(), runs - 1, "{how}");
    }
    Ok(())
}

#[test]
fn issue_439_a_batch_check_brings_a_missing_base_back_or_blames_no_member() -> Result<()> {
    let (rig, origin) = without_base()?;
    let run = || {
        let store = StoreAccess::Direct(&rig.store);
        batch(&rig).run(&rig.cfg, store, &rig.trees, "test", Duration::ZERO, &|| false)
    };
    assert!(matches!(run()?, Some(Verdict::Green(_))));
    std::fs::remove_dir_all(origin)?;
    drover_checks::test_support::git(&rig.cwd, &["update-ref", "-d", "refs/remotes/origin/staging"])?;
    let err = run().err();
    assert!(err.is_some_and(|err| format!("{err:#}").contains("`origin/staging` is missing")));
    assert_eq!(rig.log()?, ["here all"], "no gate ran without a base");
    Ok(())
}

#[test]
fn issue_439_a_missing_base_leaves_no_guarded_member_out() -> Result<()> {
    let (rig, origin) = without_base()?;
    let mut check = batch(&rig);
    check.members.push(Member {
        issue: 1,
        pr: 10,
        head: rig.head.clone(),
        branch: "drover/issue-1".into(),
        title: "PR".into(),
        body: "Fixes #1".into(),
        commit: rig.head.clone(),
        guarded: true,
        commented: false,
        close_failed: false,
        part: false,
        done: false,
    });
    let run = |check: &BatchCheck| {
        let store = StoreAccess::Direct(&rig.store);
        check.run(&rig.cfg, store, &rig.trees, "test", Duration::ZERO, &|| false)
    };
    assert!(matches!(run(&check)?, Some(Verdict::Green(_))));
    let lose = || drover_checks::test_support::git(&rig.cwd, &["update-ref", "-d", "refs/remotes/origin/staging"]);
    let upload = |cmd| drover_checks::test_support::git(&rig.cwd, &["config", "remote.origin.uploadpack", cmd]);
    lose()?;
    upload("sleep 60; git-upload-pack")?;
    check.runner.settings.timeout_secs = Some(1);
    let err = run(&check).err();
    assert!(err.is_some_and(|err| format!("{err:#}").contains("`origin/staging` was not confirmed")));
    upload("git-upload-pack")?;
    check.runner.settings.timeout_secs = None;
    std::fs::remove_dir_all(origin)?;
    let err = run(&check).err();
    assert!(err.is_some_and(|err| format!("{err:#}").contains("`origin/staging` is missing")));
    assert_eq!(rig.log()?, ["here all"], "no gate ran without a base");
    Ok(())
}
