mod backup;

use super::{demo_service, sample_entry};
use crate::config::{MirrorConfig, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::doctor::Status;
use crate::model::{AskRecord, IssueStage, LaneInfo, QueueEntry, StallRetry, FLEET_SCOPE};
use crate::needs_you::{NeedItem, NeedKind, NeedSource, NeedsYou, MIRROR_ASK_KIND};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::sync::Arc;

const LANE: &str = "drv-demo-1-impl";
const REMOTE: &str = "https://bot:hunter2@git.example.com/acme/demo.git";
const HOUR: i64 = 3600;
const LEAK: &str = "anvil HTTP 400 on POST /repos/demo/mirror: {\"error\":\"mirror push refused — potential secret leak detected: ghp_ in refs/heads/main:a.rs\"}";
const TIMEOUT: &str = "HTTP POST http://127.0.0.1:1/api/v1/repos/demo/mirror: operation timed out";

type Fixture = (DroverService, Arc<FakeLaneRunner>);

fn fixture(repo: RepoConfig) -> Result<Fixture> {
    let (svc, _, lanes) = demo_service(repo)?;
    Ok((svc, lanes))
}

fn mirrored() -> Result<Fixture> {
    let (svc, lanes) = fixture(RepoConfig::default())?;
    edit(&svc, |r| {
        r.provider = ProviderKind::Anvil;
        r.mirror = vec![mirror(REMOTE)];
    })?;
    Ok((svc, lanes))
}

fn mirror(remote: &str) -> MirrorConfig {
    serde_json::from_value(json!({ "remote_url": remote, "branch": "*" })).unwrap()
}

fn edit(svc: &DroverService, change: impl FnOnce(&mut RepoConfig)) -> Result<()> {
    let mut cfg = svc.config_snapshot()?;
    change(cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("no demo"))?);
    svc.replace_config(cfg)
}

fn ask(svc: &DroverService, issue: Option<u64>, kind: &str, question: &str) -> Result<AskRecord> {
    svc.create_ask("demo", issue, kind, question, &["Yes".into()], "test")
}

fn lane(name: &str, issue: u64, now: i64) -> LaneInfo {
    LaneInfo {
        name: name.into(),
        repo: Some("demo".into()),
        issue: Some(issue),
        state: "running".into(),
        acp: Some("codex-acp".into()),
        since: Some(now),
        ..LaneInfo::default()
    }
}

fn working(svc: &DroverService, lanes: &FakeLaneRunner, now: i64) -> Result<()> {
    svc.queue_upsert(&QueueEntry {
        lane: Some(LANE.into()),
        pr_number: Some(9),
        ..sample_entry(1, IssueStage::Impl)
    })?;
    lanes.with_state(|s| s.lanes.insert(LANE.into(), lane(LANE, 1, now)))?;
    say(lanes, "started")?;
    observe(svc, lanes, now)
}

fn say(lanes: &FakeLaneRunner, tail: &str) -> Result<()> {
    lanes.with_state(|s| {
        s.tails.insert(LANE.into(), tail.into());
    })
}

fn observe(svc: &DroverService, lanes: &FakeLaneRunner, now: i64) -> Result<()> {
    let listed: Vec<LaneInfo> = lanes.with_state(|s| s.lanes.values().cloned().collect())?;
    svc.note_progress_at(&svc.config_snapshot()?, Some(&listed), now)
}

fn pushed(svc: &DroverService, branch: &str, remote: &str) -> Result<()> {
    let data = json!({ "remote_url": remote, "branch": branch, "sha": "a" });
    svc.append_event("demo", None, "mirror-pushed", "daemon", &data)
        .map(drop)
}

fn failed(svc: &DroverService, branch: &str, remote: &str, error: &str) -> Result<()> {
    let data = json!({ "remote_url": remote, "branch": branch, "error": error });
    svc.append_event("demo", None, "mirror-failed", "daemon", &data)
        .map(drop)
}

fn ids(answer: &NeedsYou) -> Vec<&str> {
    assert_eq!(answer.ok, answer.items.is_empty() && answer.unreadable.is_empty());
    answer.items.iter().map(|i| i.id.as_str()).collect()
}

fn sources(answer: &NeedsYou) -> Vec<NeedSource> {
    assert!(!answer.ok);
    answer.unreadable.iter().map(|u| u.source).collect()
}

fn assert_clear(answer: &NeedsYou) {
    assert!(answer.ok, "{answer:?}");
}

#[test]
fn an_open_ask_is_listed_until_it_is_answered() -> Result<()> {
    let (svc, _) = fixture(RepoConfig::default())?;
    assert_clear(&svc.needs_you()?);
    svc.queue_upsert(&QueueEntry {
        pr_number: Some(9),
        ..sample_entry(12, IssueStage::WaitingAsk)
    })?;
    let one = ask(&svc, Some(12), "owner", "\n Which color?\nDetails")?;
    let two = ask(&svc, None, "mirror-intake", "outside words")?;
    let answer = svc.needs_you()?;
    assert_eq!(
        answer.items.first(),
        Some(&NeedItem {
            id: format!("ask:{}", one.id),
            kind: NeedKind::Ask,
            repo: "demo".into(),
            issue: Some(12),
            pr: Some(9),
            title: "Which color?".into(),
            since: one.created_at,
            agent: Some("claude".into()),
        })
    );
    let shown = serde_json::to_string(&answer)?;
    assert!(!shown.contains("outside words"), "{shown}");
    assert_eq!(ids(&answer).len(), 2);
    svc.answer_ask(&one.id, "Yes", "owner")?;
    assert_eq!(ids(&svc.needs_you()?), [format!("ask:{}", two.id)]);
    Ok(())
}

#[test]
fn a_paused_repo_hides_its_asks_but_not_its_failing_mirror() -> Result<()> {
    let (svc, _) = mirrored()?;
    let open = ask(&svc, None, "owner", "Go?")?;
    failed(&svc, "main", REMOTE, LEAK)?;
    let mirror = "mirror:demo:main:git.example.com/acme/demo";
    assert_eq!(ids(&svc.needs_you()?), [format!("ask:{}", open.id).as_str(), mirror]);
    edit(&svc, |r| r.paused = true)?;
    assert_eq!(ids(&svc.needs_you()?), [mirror]);
    Ok(())
}

#[test]
fn a_lane_is_stuck_from_the_limit_until_it_moves() -> Result<()> {
    let (svc, lanes) = fixture(RepoConfig::default())?;
    let start = Store::now_ts();
    working(&svc, &lanes, start)?;
    observe(&svc, &lanes, start + 7 * HOUR)?;
    assert_clear(&svc.needs_you_at(start + 8 * HOUR - 1)?);
    let stuck = svc.needs_you_at(start + 8 * HOUR)?;
    assert_eq!(
        stuck.items,
        [NeedItem {
            id: format!("stuck-lane:{LANE}"),
            kind: NeedKind::StuckLane,
            repo: "demo".into(),
            issue: Some(1),
            pr: Some(9),
            title: "Issue 1".into(),
            since: start,
            agent: Some("codex".into()),
        }]
    );
    observe(&svc, &lanes, start + 9 * HOUR)?;
    assert_eq!(svc.needs_you_at(start + 9 * HOUR)?, stuck, "the item does not change");
    say(&lanes, "working again")?;
    assert_clear(&svc.needs_you_at(start + 9 * HOUR)?);
    observe(&svc, &lanes, start + 9 * HOUR)?;
    assert_clear(&svc.needs_you_at(start + 17 * HOUR - 1)?);
    assert_eq!(ids(&svc.needs_you_at(start + 17 * HOUR)?).len(), 1);
    lanes.with_state(|s| s.lanes.clear())?;
    assert_clear(&svc.needs_you_at(start + 17 * HOUR)?);
    Ok(())
}

#[test]
fn the_limit_is_set_for_the_fleet_and_overridden_per_repo() -> Result<()> {
    let (svc, lanes) = fixture(RepoConfig::default())?;
    let start = Store::now_ts();
    working(&svc, &lanes, start)?;
    let stuck_at = |fleet: u64, own: Option<u64>, after: i64| -> Result<bool> {
        let mut cfg = svc.config_snapshot()?;
        cfg.stuck_lane_secs = fleet;
        svc.replace_config(cfg)?;
        edit(&svc, |r| r.stuck_lane_secs = own)?;
        Ok(!ids(&svc.needs_you_at(start + after)?).is_empty())
    };
    for (fleet, own, limit) in [(600, None, 600), (600, Some(1200), 1200), (28_800, Some(60), 60)] {
        assert!(!stuck_at(fleet, own, limit - 1)?, "{fleet} {own:?}");
        assert!(stuck_at(fleet, own, limit)?, "{fleet} {own:?}");
    }
    assert!(!stuck_at(600, Some(0), 100 * HOUR)?, "0 turns it off");
    let toml = "stuck_lane_secs = 7200\n[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\nstuck_lane_secs = 60\n[repo.b]\nprovider = \"anvil\"\nslug = \"b\"\n";
    let dir = crate::scratch::ScratchDir::new("stuck-limit")?;
    let path = dir.join("drover.toml");
    std::fs::write(&path, toml)?;
    let cfg = crate::config::Config::load(&path)?;
    assert_eq!(cfg.stuck_lane_limit("demo"), Some(60));
    assert_eq!(cfg.stuck_lane_limit("b"), Some(7200));
    assert_eq!(crate::config::Config::default().stuck_lane_limit("b"), Some(8 * HOUR));
    Ok(())
}

#[test]
fn a_nudge_reply_or_a_respawn_is_not_progress() -> Result<()> {
    let (svc, lanes) = fixture(RepoConfig {
        stuck_lane_secs: Some(7200),
        ..RepoConfig::default()
    })?;
    let start = Store::now_ts();
    working(&svc, &lanes, start)?;
    svc.with_store(|s| {
        s.lane_watch_observe(LANE, "x", start, 1200)?;
        s.lane_watch_set(LANE, start + 3600, true)
    })?;
    say(&lanes, "still waiting")?;
    observe(&svc, &lanes, start + 3660)?;
    assert_eq!(ids(&svc.needs_you_at(start + 7200)?).len(), 1);

    let mut entry = svc
        .with_store(|s| s.queue_get("demo", 1))?
        .ok_or_else(|| anyhow!("no entry"))?;
    entry.lane = None;
    entry.workflow.stall_retry = Some(StallRetry {
        lane: LANE.into(),
        pr: Some(9),
        head: None,
        respawns: 1,
    });
    svc.queue_upsert(&entry)?;
    let old = lanes.with_state(|s| s.lanes.remove(LANE))?;
    observe(&svc, &lanes, start + 5000)?;
    svc.with_store(|s| s.lane_watch_resume(LANE, start + 5100, 1))?;
    lanes.with_state(|s| s.lanes.extend(old.map(|l| (l.name.clone(), l))))?;
    say(&lanes, "fresh lane")?;
    observe(&svc, &lanes, start + 5200)?;
    assert_eq!(ids(&svc.needs_you_at(start + 7200)?).len(), 1, "respawned lane");

    say(&lanes, "real work")?;
    observe(&svc, &lanes, start + 6400)?;
    assert_clear(&svc.needs_you_at(start + 7200)?);
    Ok(())
}

#[test]
fn a_new_lane_with_an_old_name_starts_its_own_clock() -> Result<()> {
    let (svc, lanes) = fixture(RepoConfig::default())?;
    let start = Store::now_ts();
    working(&svc, &lanes, start)?;
    svc.with_store(|s| s.lane_watch_forget(LANE))?;
    observe(&svc, &lanes, start + 7 * HOUR)?;
    assert_clear(&svc.needs_you_at(start + 9 * HOUR)?);
    Ok(())
}

#[test]
fn a_drive_records_progress_even_with_the_stall_watch_off() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        stall_timeout_secs: 0,
        ..RepoConfig::default()
    })?;
    let issue = {
        use crate::host::RepoHost;
        host.create_issue("Quiet", "AC: done", &[])?
    };
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_clear(&svc.needs_you()?);
    svc.with_store(|s| s.lane_progress_backdate(LANE, 9 * HOUR))?;
    assert_eq!(ids(&svc.needs_you()?), [format!("stuck-lane:{LANE}")]);
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(ids(&svc.needs_you()?).len(), 1);
    edit(&svc, |r| r.paused = true)?;
    svc.drive_now(None, "test")?;
    assert_eq!(ids(&svc.needs_you()?).len(), 1, "a paused repo's lane still counts");
    say(&lanes, "moving")?;
    svc.drive_now(None, "test")?;
    assert_clear(&svc.needs_you()?);
    Ok(())
}

#[test]
fn a_mirror_is_listed_after_three_failures_in_a_row_or_one_leak_refusal() -> Result<()> {
    let (svc, _) = mirrored()?;
    let listed = || -> Result<Vec<String>> { Ok(ids(&svc.needs_you()?).into_iter().map(String::from).collect()) };
    let staging = "mirror:demo:staging:git.example.com/acme/demo".to_string();
    let main = "mirror:demo:main:git.example.com/acme/demo".to_string();
    for _ in 0..2 {
        failed(&svc, "staging", REMOTE, "no route")?;
        failed(&svc, "main", REMOTE, "no route")?;
        failed(&svc, "staging", "git@old.example.com:acme/demo.git", "no route")?;
        assert_eq!(listed()?, Vec::<String>::new());
    }
    failed(&svc, "staging", REMOTE, "no route")?;
    assert_eq!(listed()?, std::slice::from_ref(&staging));
    let first = svc.needs_you()?;
    failed(&svc, "staging", REMOTE, TIMEOUT)?;
    assert_eq!(svc.needs_you()?, first, "the item does not change");
    let text = serde_json::to_string(&first)?;
    assert!(!text.contains("hunter2"), "{text}");
    pushed(&svc, "main", REMOTE)?;
    failed(&svc, "main", REMOTE, "no route")?;
    assert_eq!(listed()?, [staging], "a push starts the count again");
    pushed(&svc, "staging", REMOTE)?;
    assert_clear(&svc.needs_you()?);
    failed(&svc, "main", REMOTE, LEAK)?;
    assert_eq!(listed()?, [main]);
    Ok(())
}

#[test]
fn pushes_that_only_timed_out_are_unknown_not_failing() -> Result<()> {
    let (svc, _) = mirrored()?;
    for _ in 0..2 {
        failed(&svc, "main", REMOTE, TIMEOUT)?;
        assert_clear(&svc.needs_you()?);
    }
    failed(&svc, "main", REMOTE, TIMEOUT)?;
    let answer = svc.needs_you()?;
    assert_eq!(ids(&answer), Vec::<&str>::new());
    assert_eq!(sources(&answer), [NeedSource::Mirrors]);
    pushed(&svc, "main", REMOTE)?;
    assert_clear(&svc.needs_you()?);
    Ok(())
}

#[test]
fn mirror_entries_for_the_same_place_are_one_item() -> Result<()> {
    let (svc, _) = mirrored()?;
    let ssh = "git@git.example.com:acme/demo.git";
    edit(&svc, |r| r.mirror = vec![mirror(REMOTE), mirror(ssh), mirror(REMOTE)])?;
    for _ in 0..3 {
        failed(&svc, "main", REMOTE, TIMEOUT)?;
    }
    let unknown = svc.needs_you()?;
    assert_eq!(ids(&unknown), Vec::<&str>::new());
    assert_eq!(sources(&unknown), [NeedSource::Mirrors]);
    pushed(&svc, "main", REMOTE)?;
    failed(&svc, "main", ssh, LEAK)?;
    svc.with_store(|s| s.shift_event_timestamps_for_test(-HOUR))?;
    let began = svc.needs_you()?.items.first().map(|i| i.since);
    failed(&svc, "main", REMOTE, LEAK)?;
    let answer = svc.needs_you()?;
    assert_eq!(ids(&answer), ["mirror:demo:main:git.example.com/acme/demo"]);
    assert_eq!(
        answer.items.first().map(|i| i.since),
        began,
        "the earliest start counts"
    );
    pushed(&svc, "main", REMOTE)?;
    assert_eq!(svc.needs_you()?, answer, "the other address still fails");
    pushed(&svc, "main", ssh)?;
    assert_clear(&svc.needs_you()?);
    Ok(())
}

#[test]
fn a_mirror_ask_is_not_counted_next_to_its_mirror() -> Result<()> {
    let (svc, _) = mirrored()?;
    let open = ask(&svc, None, MIRROR_ASK_KIND, "The mirror fails")?;
    assert_eq!(ids(&svc.needs_you()?), [format!("ask:{}", open.id)]);
    failed(&svc, "main", REMOTE, LEAK)?;
    assert_eq!(ids(&svc.needs_you()?), ["mirror:demo:main:git.example.com/acme/demo"]);
    Ok(())
}

#[test]
fn doctor_fails_for_a_failing_mirror_until_a_push_succeeds() -> Result<()> {
    let (svc, _) = mirrored()?;
    edit(&svc, |r| r.api_url = Some("http://127.0.0.1:1".into()))?;
    let rows = || -> Result<Vec<(String, Status)>> {
        let mut rows = svc.doctor()?.checks;
        rows.retain(|c| c.name.starts_with("mirror"));
        for part in ["hunter2", "ghp_", "git push"] {
            assert!(rows.iter().all(|c| !c.detail.contains(part)), "{rows:?}");
        }
        Ok(rows.into_iter().map(|c| (c.name, c.status)).collect())
    };
    let row = |branch: &str, status| (format!("mirror demo {branch} git.example.com"), status);
    let fine = [("mirrors".to_string(), Status::Ok)];
    assert_eq!(rows()?, fine);
    failed(&svc, "staging", REMOTE, LEAK)?;
    failed(&svc, "main", REMOTE, &format!("git push {REMOTE} failed: no route"))?;
    assert_eq!(rows()?, [row("main", Status::Warn), row("staging", Status::Fail)]);
    pushed(&svc, "staging", REMOTE)?;
    pushed(&svc, "main", REMOTE)?;
    assert_eq!(rows()?, fine);
    Ok(())
}

#[test]
fn a_failed_mirror_push_records_its_cause() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("mirror-cause")?;
    let run = |args: &[&str]| -> Result<()> {
        let out = std::process::Command::new("git")
            .current_dir(&*tmp)
            .args(args)
            .output()?;
        anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    };
    run(&["init", "-q", "-b", "main"])?;
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "one",
    ])?;
    run(&["clone", "-q", "--bare", ".", "bare.git"])?;
    let (svc, _) = mirrored()?;
    edit(&svc, |r| {
        r.clone_url = Some(tmp.join("bare.git").to_string_lossy().into_owned());
        r.api_url = Some("http://127.0.0.1:1".into());
    })?;
    let results = svc.sync_mirrors(Some("demo"), "test")?;
    let detail = results.first().map_or("", |r| r.detail.as_str());
    assert_eq!(detail, "Anvil or the mirror could not be reached");
    Ok(())
}

#[test]
fn an_unreadable_source_is_named_and_never_ok() -> Result<()> {
    let (svc, lanes) = fixture(RepoConfig::default())?;
    let start = Store::now_ts();
    working(&svc, &lanes, start)?;
    assert_clear(&svc.needs_you_at(start)?);
    lanes.with_state(|s| s.fail_list = true)?;
    assert_eq!(sources(&svc.needs_you_at(start)?), [NeedSource::Lanes]);
    lanes.with_state(|s| {
        s.fail_list = false;
        s.fail_read = true;
    })?;
    assert_clear(&svc.needs_you_at(start + HOUR)?);
    assert_eq!(sources(&svc.needs_you_at(start + 8 * HOUR)?), [NeedSource::Lanes]);
    lanes.with_state(|s| s.fail_read = false)?;
    say(&lanes, "moved while no drive ran")?;
    assert_eq!(sources(&svc.needs_you_at(start + 8 * HOUR)?), [NeedSource::Lanes]);

    let (svc, lanes) = fixture(RepoConfig::default())?;
    lanes.with_state(|s| s.lanes.insert(LANE.into(), lane(LANE, 1, start)))?;
    assert_clear(&svc.needs_you_at(start + HOUR)?);
    assert_eq!(sources(&svc.needs_you_at(start + 8 * HOUR)?), [NeedSource::Lanes]);

    for (table, source) in [
        ("asks", NeedSource::Asks),
        ("queue_items", NeedSource::Queue),
        ("lane_progress", NeedSource::Lanes),
        ("events", NeedSource::Mirrors),
    ] {
        let (svc, _) = mirrored()?;
        svc.with_store(|s| s.drop_table_for_test(table))?;
        let answer = svc.needs_you()?;
        assert!(sources(&answer).contains(&source), "{table}: {answer:?}");
    }
    Ok(())
}

#[test]
fn a_full_disk_counts_only_when_it_holds_back_a_lane() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("needs-disk")?;
    let (svc, _) = fixture(RepoConfig::default())?;
    let mut cfg = svc.config_snapshot()?;
    cfg.work_dir = tmp.to_path_buf();
    cfg.min_free_disk_gb = Some(u64::MAX);
    svc.replace_config(cfg.clone())?;
    let low = format!("{} 1 MiB free", crate::disk::LOW);
    let wait = |reason: String, at: i64| {
        svc.queue_upsert(&QueueEntry {
            waiting: Some(reason),
            updated_at: at,
            ..sample_entry(1, IssueStage::Queued)
        })?;
        svc.note_progress_at(&svc.config_snapshot()?, None, at)
    };
    wait(low.clone(), 50)?;
    assert_clear(&svc.needs_you()?);
    wait(crate::disk::hold_lane(&low), 100)?;
    wait(crate::disk::hold_lane(&format!("{low}; less")), 200)?;
    let answer = svc.needs_you()?;
    assert_eq!(ids(&answer), ["stuck-lane:disk"]);
    let item = answer.items.first().ok_or_else(|| anyhow!("no item"))?;
    assert_eq!((item.repo.as_str(), item.since), (FLEET_SCOPE, 100));
    edit(&svc, |r| r.paused = true)?;
    assert_clear(&svc.needs_you()?);
    edit(&svc, |r| r.paused = false)?;
    cfg.min_free_disk_gb = Some(0);
    svc.replace_config(cfg)?;
    assert_clear(&svc.needs_you()?);
    Ok(())
}
