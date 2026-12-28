use crate::check_runner::Runner;
use crate::db::StoreAccess;
use crate::drive::batch::{BatchCheck, Verdict};
use crate::drive::checks::repeat::tests::Rig;
use anyhow::Result;
use serde_json::json;
use std::time::Duration;

fn batch(rig: &Rig) -> BatchCheck {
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
        match check.run(&rig.cfg, store, &rig.trees, "test", Duration::ZERO)? {
            Some(Verdict::Green) => assert!(green),
            Some(Verdict::Red(_, failed)) => assert_eq!((green, failed), (false, vec!["rust/test".to_string()])),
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
        let verdict = batch(&rig).run(&rig.cfg, store, &rig.trees, "test", Duration::ZERO)?;
        let host = matches!(verdict, Some(Verdict::HostError(_)));
        assert_eq!(
            (host, matches!(verdict, Some(Verdict::Green))),
            (fault, !fault),
            "{how}"
        );
        let runs = if fault { 1 } else { 2 };
        assert_eq!(rig.log()?, vec!["here all"; runs], "{how}");
        assert_eq!(rig.events("batch-checks-repeat")?.len(), runs - 1, "{how}");
    }
    Ok(())
}
