use super::{end_choices, show, OpenPrs, Running};
use crate::config::runners::RunnerName;
use crate::config::Config;
use crate::db::Store;
use crate::drive::checks::Reservation;
use crate::model::{BatchState, HostPr, IssueStage, QueueEntry, RunnerSkip, SlotNeed, StatusSnapshot, WorkflowState};
use crate::records::batch::{Batch, RUNNING};
use crate::test_support::{green_pr, sample_entry};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::Arc;

const CONFIG: &str = r#"
[check_runner.local]
label = "Workbench"
max_running = 3

[check_runner.runners]
enabled = true
repos = ["demo"]
max_running = 2
label = "Nimbus"

[check_runner.own-one]
bin = "own-check"
enabled = true
repos = ["third"]
label = "Barn"

[cloud]
label = "Far away"

[repo.demo]
provider = "anvil"
slug = "demo"
check_runners = ["runners", "local"]

[repo.other]
provider = "anvil"
slug = "other"
check_runners = ["runners", "local"]

[repo.third]
provider = "anvil"
slug = "third"
check_runners = ["runners", "own-one", "local"]

[repo.asleep]
provider = "anvil"
slug = "asleep"
paused = true
"#;

fn running(repo: &str, issue: u64, runner: &str, batch: Option<&str>) -> Result<Reservation> {
    Ok(serde_json::from_value(json!({
        "repo": repo, "issue": issue, "pr": 70, "branch": "b", "head": batch.unwrap_or("h"), "heavy": runner == "local",
        "overflow": false, "runner": runner, "batch": batch.is_some(), "batch_id": batch, "since": 1_798_074_063,
    }))?)
}

fn batch(id: &str, issues: &[u64]) -> Result<Batch> {
    let member =
        |n: &u64| json!({"issue": n, "pr": n * 10, "head": "h", "branch": "b", "title": "", "body": "", "commit": id});
    let members: Vec<_> = issues.iter().map(member).collect();
    Ok(serde_json::from_value(json!({
        "repo": "demo", "id": id, "base": "f", "members": members, "phase": "checking", "good": 0, "bad": null,
        "log": "", "pr": null, "errors": 0, "retry_at": 0, "tree_checked": false,
    }))?)
}

fn entry(repo: &str, issue: u64, waiting: &str) -> QueueEntry {
    QueueEntry {
        repo: repo.into(),
        waiting: Some(waiting.into()),
        pr_number: Some(70),
        head_sha: Some("h".into()),
        ..sample_entry(issue, IssueStage::Checking)
    }
}

fn member(issue: u64, waiting: &str) -> QueueEntry {
    QueueEntry {
        pr_number: Some(issue * 10),
        ..entry("demo", issue, waiting)
    }
}

fn full() -> Result<Vec<Reservation>> {
    let others = [
        (90, "local"),
        (91, "local"),
        (92, "local"),
        (93, "runners"),
        (94, "runners"),
    ];
    let run = |(issue, runner)| running("elsewhere", issue, runner, None);
    others.into_iter().map(run).collect()
}

fn waits(entry: QueueEntry) -> QueueEntry {
    QueueEntry {
        workflow: WorkflowState {
            slot_wait: Some(SlotNeed {
                finishing: false,
                ..SlotNeed::local("h")
            }),
            ..entry.workflow
        },
        ..entry
    }
}

fn status(cfg: &str, items: &[QueueEntry], lanes: &Value, running: &[Reservation]) -> Result<Value> {
    status_while(None, cfg, items, lanes, running)
}

fn status_while(
    held: Option<&str>,
    cfg: &str,
    items: &[QueueEntry],
    lanes: &Value,
    running: &[Reservation],
) -> Result<Value> {
    let store = Store::open_memory()?;
    status_from(&store, held, cfg, items, lanes, running)
}

fn listed(prs: &[(u64, &str)]) -> OpenPrs {
    let pr = |&(number, head): &(u64, &str)| HostPr {
        number,
        ..green_pr(head)
    };
    OpenPrs::from([("demo".into(), prs.iter().map(pr).collect())])
}

fn status_from(
    store: &Store,
    held: Option<&str>,
    cfg: &str,
    items: &[QueueEntry],
    lanes: &Value,
    running: &[Reservation],
) -> Result<Value> {
    status_listing(store, OpenPrs::new(), held, cfg, items, lanes, running)
}

fn status_listing(
    store: &Store,
    open: OpenPrs,
    held: Option<&str>,
    cfg: &str,
    items: &[QueueEntry],
    lanes: &Value,
    running: &[Reservation],
) -> Result<Value> {
    let mut snapshot: StatusSnapshot = serde_json::from_value(json!({
        "now": 1, "repos": [], "active_lanes": lanes, "open_asks": [], "recent_events": [], "queue_items": items,
        "heavy": {"active": 0, "max": 4, "holders": []},
    }))?;
    let running = Running::load(store, running.to_vec(), Arc::new(open))?;
    show(&mut snapshot, &toml::from_str::<Config>(cfg)?, &running, held);
    Ok(serde_json::to_value(snapshot)?)
}

fn checks(status: &Value) -> Vec<(u64, Value)> {
    let items = status.pointer("/queue_items").and_then(Value::as_array);
    let shown = |e: &Value| Some((e.get("issue")?.as_u64()?, e.get("check")?.clone()));
    items.into_iter().flatten().filter_map(shown).collect()
}

fn slot(place: &str, name: &str, active: usize, max: usize, waiting: usize) -> Value {
    json!({"runs_on": {"place": place, "name": name}, "active": active, "max": max, "waiting": waiting})
}

#[test]
fn a_status_names_the_machine_of_each_check_and_counts_its_slots() -> Result<()> {
    let items = vec![
        entry("demo", 1, "checks running"),
        entry("demo", 2, "checks running"),
        waits(entry("demo", 3, "waiting for a free check runner (runners, local)")),
        waits(entry("other", 1, "waiting for a free check runner (runners, local)")),
        waits(entry(
            "other",
            2,
            "checks error, retrying after other ready checks: no disk",
        )),
        waits(entry("asleep", 1, "waiting for local check worker")),
        waits(entry("gone", 1, "waiting for local check worker")),
        entry("third", 7, "checks running"),
        waits(entry("third", 8, "waiting for a free check runner (own-one, local)")),
    ];
    let mut on = full()?;
    on.truncate(4);
    on.remove(0);
    on.extend([running("demo", 1, "local", None)?, running("demo", 2, "runners", None)?]);
    on.push(running("third", 7, "own-one", None)?);
    let seen = status(CONFIG, &items, &json!([]), &on)?;
    let run = |place: &str, name: &str| json!({"runs_on": {"place": place, "name": name}, "since": 1_798_074_063});
    assert_eq!(
        checks(&seen),
        [
            (1, run("host", "Workbench")),
            (2, run("cloud", "Nimbus")),
            (7, run("cloud", "Barn"))
        ]
    );
    assert_eq!(
        seen.get("check_slots"),
        Some(&json!([
            slot("host", "Workbench", 3, 3, 2),
            slot("cloud", "Nimbus", 2, 2, 1),
            slot("cloud", "Barn", 1, 1, 1)
        ]))
    );
    assert_eq!(seen.get("heavy_in_flight"), Some(&json!(3)));
    Ok(())
}

#[test]
fn a_saved_wait_counts_only_where_the_pr_may_go_and_no_slot_is_free_now() -> Result<()> {
    let waiting = |held: Option<&str>, cfg: &str, item: &QueueEntry, on: &[Reservation]| -> Result<Vec<u64>> {
        let seen = status_while(held, cfg, std::slice::from_ref(item), &json!([]), on)?;
        let rows = seen.get("check_slots").and_then(Value::as_array);
        let count = |row: &Value| row.get("waiting").and_then(Value::as_u64);
        Ok(rows.into_iter().flatten().take(2).filter_map(count).collect())
    };
    let either = waits(entry("demo", 3, "waiting for a free check runner (runners, local)"));
    assert_eq!(waiting(None, CONFIG, &either, &full()?)?, [0, 1]);
    for free in [0, 3] {
        let mut on = full()?;
        on.remove(free);
        assert_eq!(waiting(None, CONFIG, &either, &on)?, [0, 0], "slot {free} is free");
    }
    let draft = QueueEntry {
        pr_draft: true,
        ..either.clone()
    };
    assert_eq!(waiting(None, CONFIG, &draft, &full()?)?, [0, 0]);
    let updating = Some("waiting for Drover to update to v2");
    assert_eq!(waiting(updating, CONFIG, &either, &full()?)?, [0, 0]);
    let not_allowed = CONFIG.replace(r#"repos = ["demo"]"#, "repos = []");
    assert_eq!(waiting(None, &not_allowed, &either, &full()?)?, [1, 0]);

    let mut failed_there = either.clone();
    let skip = RunnerSkip::new(RunnerName::Runners, "h", 2, "no VM".into());
    failed_there.workflow.runner_skips.push(skip);
    assert_eq!(waiting(None, CONFIG, &failed_there, &full()?)?, [1, 0]);
    failed_there.workflow.runner_skips.iter_mut().for_each(|s| s.until = 1);
    assert_eq!(waiting(None, CONFIG, &failed_there, &full()?)?, [0, 1]);

    let mut own_command = either;
    own_command.workflow.slot_wait = Some(SlotNeed {
        plain_gate: false,
        finishing: false,
        ..SlotNeed::local("h")
    });
    assert_eq!(waiting(None, CONFIG, &own_command, &full()?)?, [1, 0]);
    let mut on = full()?;
    on.remove(0);
    assert_eq!(waiting(None, CONFIG, &own_command, &on)?, [0, 0]);
    Ok(())
}

#[test]
fn without_settings_only_this_host_shows_and_nothing_runs() -> Result<()> {
    let plain = "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n";
    let disk = waits(entry("demo", 1, "not enough disk space"));
    let seen = status(plain, &[disk], &json!([]), &[])?;
    assert_eq!(seen.get("check_slots"), Some(&json!([slot("host", "Host", 0, 1, 0)])));
    assert_eq!(checks(&seen), []);
    let off = running("demo", 1, "runners", None)?;
    let seen = status(plain, &[entry("demo", 1, "checks running")], &json!([]), &[off])?;
    assert_eq!(
        seen.pointer("/check_slots/1"),
        Some(&slot("cloud", "runners", 1, 0, 0)),
        "a runner that was just turned off shows until its check ends"
    );
    Ok(())
}

#[test]
fn a_batch_shows_its_check_on_every_member_and_waits_as_one() -> Result<()> {
    let store = Store::open_memory()?;
    store.batch_put(&batch("a", &[1, 2])?)?;
    store.batch_put(&batch("b", &[3, 4])?)?;
    let status = |items: &[QueueEntry], on: &[Reservation]| status_from(&store, None, CONFIG, items, &json!([]), on);
    let batched = |issue: u64, id: &str, state: BatchState, members: &[u64]| -> Result<QueueEntry> {
        let members: Vec<_> = members.iter().map(|i| json!({"issue": i, "pr": i * 10})).collect();
        let mut entry = waits(member(issue, "waiting for local check worker (in batch)"));
        entry.workflow.slot_wait = Some(SlotNeed::local("h"));
        entry.batch = serde_json::from_value(json!({"id": id, "state": state, "since": 1, "members": members}))?;
        Ok(entry)
    };
    let mut items = vec![entry("demo", 9, "")];
    for issue in [1, 2] {
        items.push(QueueEntry {
            waiting: None,
            ..batched(issue, "a", BatchState::Checking, &[1, 2])?
        });
    }
    for issue in [3, 4] {
        items.push(batched(issue, "b", BatchState::Waiting, &[3, 4])?);
    }
    let busy = |batch: &str| -> Result<Vec<Reservation>> {
        let mut on = full()?;
        on.remove(0);
        on.push(running("demo", 1, "local", Some(batch))?);
        Ok(on)
    };
    let seen = status(&items, &busy("a")?)?;
    let issues: Vec<_> = checks(&seen).into_iter().map(|(issue, _)| issue).collect();
    assert_eq!(issues, [1, 2]);
    assert_eq!(
        seen.pointer("/check_slots/0"),
        Some(&slot("host", "Workbench", 3, 3, 1))
    );
    let seen = status(&items, &busy("before")?)?;
    assert_eq!(checks(&seen), [], "a new batch took over the check of an older one");
    let drafts = |issues: &[u64]| -> Vec<QueueEntry> {
        let mark = |e: &QueueEntry| QueueEntry {
            pr_draft: issues.contains(&e.issue),
            ..e.clone()
        };
        items.iter().map(mark).collect()
    };
    for (issues, waiting) in [(&[3][..], 1), (&[3, 4], 0)] {
        let seen = status(&drafts(issues), &full()?)?;
        assert_eq!(seen.pointer("/check_slots/0/waiting"), Some(&json!(waiting)));
    }
    let same_id = |e: &QueueEntry| QueueEntry {
        repo: "other".into(),
        ..e.clone()
    };
    items.extend(items.clone().iter().map(same_id));
    let seen = status(&items, &full()?)?;
    assert_eq!(
        seen.pointer("/check_slots/0/waiting"),
        Some(&json!(2)),
        "batches of two repos may have the same id"
    );
    Ok(())
}

#[test]
fn a_replacement_pr_does_not_inherit_the_check_of_the_one_before_it() -> Result<()> {
    let same = entry("demo", 1, "checks running");
    let changed = [
        QueueEntry {
            pr_number: Some(71),
            ..same.clone()
        },
        QueueEntry {
            pr_number: None,
            ..same.clone()
        },
        QueueEntry {
            head_sha: Some("newer".into()),
            ..same.clone()
        },
    ];
    let on = [running("demo", 1, "local", None)?];
    assert_eq!(checks(&status(CONFIG, &[same], &json!([]), &on)?).len(), 1);
    for other in changed {
        let seen = status(CONFIG, &[other], &json!([]), &on)?;
        assert_eq!(checks(&seen), []);
        assert_eq!(seen.pointer("/check_slots/0/active"), Some(&json!(1)));
    }
    Ok(())
}

#[test]
fn a_new_commit_on_the_host_hides_the_old_check_before_the_queue_row_changes() -> Result<()> {
    let store = Store::open_memory()?;
    store.batch_put(&batch("a", &[1, 2])?)?;
    let batched = |issue: u64| -> Result<QueueEntry> {
        let place = json!({"id": "a", "state": BatchState::Checking, "since": 1, "members": []});
        Ok(QueueEntry {
            batch: serde_json::from_value(place)?,
            ..member(issue, "")
        })
    };
    let alone = [entry("demo", 1, "checks running")];
    let both = [batched(1)?, batched(2)?];
    let one = running("demo", 1, "local", None)?;
    let of_batch = running("demo", 1, "local", Some("a"))?;
    let cases = [
        (&alone[..], &one, vec![(70, "h")], vec![1]),
        (&alone[..], &one, vec![(70, "newer")], vec![]),
        (&alone[..], &one, vec![(70, "")], vec![1]),
        (&alone[..], &one, vec![(71, "newer")], vec![1]),
        (&both[..], &of_batch, vec![(10, "h"), (20, "h")], vec![1, 2]),
        (&both[..], &of_batch, vec![(10, "newer"), (20, "h")], vec![2]),
        (&both[..], &of_batch, vec![(10, "newer"), (20, "newer")], vec![]),
    ];
    for (items, check, open, shown) in cases {
        let on = std::slice::from_ref(check);
        let seen = status_listing(&store, listed(&open), None, CONFIG, items, &json!([]), on)?;
        let issues: Vec<_> = checks(&seen).into_iter().map(|(issue, _)| issue).collect();
        assert_eq!(issues, shown, "{open:?}");
        assert_eq!(seen.pointer("/check_slots/0/active"), Some(&json!(1)));
    }
    Ok(())
}

fn batch_members(store: &Store) -> Result<Vec<QueueEntry>> {
    let mut entries = store.queue_list(Some("demo"), false)?;
    for entry in &mut entries {
        entry.show_batch(true);
    }
    Ok(entries)
}

#[test]
fn a_member_with_a_new_commit_or_pr_leaves_the_check_of_its_batch() -> Result<()> {
    let store = Store::open_memory()?;
    for issue in [1, 2] {
        store.queue_add("demo", issue, None, None, "test")?;
        store.queue_upsert(&member(issue, ""))?;
    }
    let both = batch("a", &[1, 2])?;
    store.batch_put(&both)?;
    crate::drive::batch::show(&store, &both, RUNNING)?;
    let mut old = serde_json::to_value(running("demo", 1, "local", Some("a"))?)?;
    let fields = old.as_object_mut().ok_or_else(|| anyhow!("no fields"))?;
    fields.retain(|name, _| !matches!(name.as_str(), "batch_id" | "since"));
    let on = [
        running("demo", 1, "local", Some("a"))?,
        serde_json::from_value::<Reservation>(old)?,
    ];
    let checked = |on: &Reservation| -> Result<Vec<(u64, Value)>> {
        let items = batch_members(&store)?;
        let seen = status_from(&store, None, CONFIG, &items, &json!([]), std::slice::from_ref(on))?;
        assert_eq!(seen.pointer("/check_slots/0/active"), Some(&json!(1)));
        Ok(checks(&seen))
    };
    let host = json!({"place": "host", "name": "Workbench"});
    let new_run = json!({"runs_on": host, "since": 1_798_074_063});
    let old_run = json!({"runs_on": host});
    for (on, run) in on.iter().zip([&new_run, &old_run]) {
        assert_eq!(checked(on)?, [(1, run.clone()), (2, run.clone())]);
    }
    let other = running("demo", 1, "local", Some("before"))?;
    assert_eq!(checked(&other)?, [], "the check of another batch");
    for (number, head) in [(10, "newer"), (11, "h")] {
        let pr = HostPr {
            number,
            issue: Some(1),
            head_branch: "drover/issue-1".into(),
            ..green_pr(head)
        };
        store.queue_add_from_pr("demo", 1, None, None, &[], &pr, "test")?;
        let place = batch_members(&store)?.into_iter().find_map(|e| e.batch);
        assert_eq!(place.map(|b| b.state), Some(BatchState::Checking));
        for (on, run) in on.iter().zip([&new_run, &old_run]) {
            assert_eq!(checked(on)?, [(2, run.clone())], "PR #{number} at {head}");
        }
    }
    Ok(())
}

#[test]
fn a_live_lane_names_its_machine_and_an_ended_one_does_not() -> Result<()> {
    let lane = |name: &str, state: &str, cloud: bool| json!({"name": name, "state": state, "cwd": "/", "cloud": cloud});
    let lanes = json!([
        lane("a", "working", false),
        lane("b", "working", true),
        lane("c", "done", false)
    ]);
    let seen = status(CONFIG, &[], &lanes, &[])?;
    let on = |n: usize| seen.pointer(&format!("/active_lanes/{n}/runs_on")).cloned();
    assert_eq!(
        [on(0), on(1), on(2)],
        [
            Some(json!({"place": "host", "name": "Workbench"})),
            Some(json!({"place": "cloud", "name": "Far away"})),
            None
        ]
    );
    Ok(())
}

#[test]
fn only_the_choices_that_the_settings_allow_stay_saved() -> Result<()> {
    let list = r#"slug = "demo"
check_runners = ["runners", "local"]"#;
    let without_local = CONFIG.replace(list, "slug = \"demo\"\ncheck_runners = [\"runners\"]");
    let paused = |cfg: &str| cfg.replace("slug = \"demo\"", "slug = \"demo\"\npaused = true");
    let turned_off = CONFIG.replacen("enabled = true", "enabled = false", 1);
    for (cfg, stays) in [
        (CONFIG, true),
        (&paused(CONFIG), true),
        (&without_local, false),
        (&paused(&without_local), false),
        (&turned_off, false),
        (&CONFIG.replace("demo", "renamed"), false),
    ] {
        let store = Store::open_memory()?;
        let mut saved = entry("demo", 1, "");
        let later = Store::now_ts().saturating_add(900);
        let skip = |head: &str| RunnerSkip::new(RunnerName::Runners, head, later, "why".into());
        saved.workflow.runner_skips = vec![skip("failed"), skip("here").kept_here()];
        store.queue_upsert(&saved)?;
        end_choices(&store, &toml::from_str(cfg)?)?;
        let left = store.queue_get("demo", 1)?.map(|e| e.workflow.runner_skips);
        let left: Vec<_> = left.iter().flatten().map(|s| s.head.as_str()).collect();
        let expected = if stays { &["failed", "here"][..] } else { &["failed"] };
        assert_eq!(left, expected, "{cfg}");
    }
    Ok(())
}

#[test]
fn issue_541_a_claimed_issue_counts_in_the_status_while_a_check_of_it_runs() -> Result<()> {
    let store = Store::open_memory()?;
    store.batch_put(&batch("tip", &[2, 3])?)?;
    let claimed = |issue| QueueEntry {
        claimed_by: Some("alice".into()),
        claimed_until: Some(i64::MAX),
        ..member(issue, "claimed")
    };
    let repo = json!({"name": "demo", "provider": "anvil", "slug": "demo", "integration": "staging", "web_url": "",
        "paused": false, "auto_recovery": true, "recovery_active": false, "in_flight": 0, "effective_cap": 4,
        "configured_cap": 4, "queued": 4, "open_asks": 0});
    for (on, taken) in [
        (vec![], 0),
        (vec![running("demo", 1, "local", None)?], 1),
        (vec![running("demo", 2, "local", Some("tip"))?], 2),
        (vec![running("other", 1, "local", None)?], 0),
    ] {
        let mut snapshot: StatusSnapshot = serde_json::from_value(json!({
            "now": 1, "repos": [repo], "active_lanes": [], "open_asks": [], "recent_events": [],
            "queue_items": [claimed(1), claimed(2), claimed(3), claimed(4)],
            "heavy": {"active": 0, "max": 4, "holders": []},
        }))?;
        let running = Running::load(&store, on, Arc::default())?;
        show(&mut snapshot, &toml::from_str::<Config>(CONFIG)?, &running, None);
        assert!(snapshot.repos.iter().all(|r| r.limit.in_flight == taken), "{taken}");
    }
    Ok(())
}
