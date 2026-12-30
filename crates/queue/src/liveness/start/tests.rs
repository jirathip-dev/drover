use super::{is_account_wait, LaneStart, Room, Spawned};
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::liveness::LaneAccounts;
use crate::model::{AccountInfo, QuotaWindow};
use anyhow::{anyhow, Result};
use drover_lanes::shed::ShedRunner;
use drover_lanes::test_support::{cloud_server, lane_spec, ShedWithLimits};
use std::sync::atomic::Ordering;

const LANE: &str = "drv-demo-1-impl";
const END: u64 = 4_102_444_800;

fn acct(name: &str, state: &str) -> AccountInfo {
    AccountInfo {
        name: name.into(),
        state: state.into(),
        limited_until: None,
        used_pct: None,
        resets_at: None,
        max_used_pct: None,
        left_pct: None,
        windows: Vec::new(),
        ending: false,
        runs: 0,
    }
}

fn limited(name: &str, until: u64) -> AccountInfo {
    AccountInfo {
        limited_until: Some(until),
        ..acct(name, "at_limit")
    }
}

fn used_up(name: &str, resets_at: u64) -> AccountInfo {
    AccountInfo {
        used_pct: Some(100),
        max_used_pct: Some(100),
        resets_at: Some(resets_at),
        windows: vec![QuotaWindow::new("5h", 100, Some(resets_at))],
        ..acct(name, "signed_in")
    }
}

struct Rig {
    store: Store,
    shed: ShedWithLimits,
    rotation: Vec<String>,
    cfg: RepoConfig,
}

impl Rig {
    fn new(active: &str, listed: Vec<AccountInfo>) -> Result<Self> {
        let store = Store::open_memory()?;
        store.set_active_account("claude", active)?;
        let shed = ShedWithLimits::default();
        shed.inner.with_state(|s| s.accounts.insert("claude".into(), listed))?;
        Ok(Self {
            store,
            shed,
            rotation: Vec::new(),
            cfg: RepoConfig::default(),
        })
    }

    fn start(&self) -> LaneStart<'_> {
        LaneStart {
            repo: "demo",
            issue: Some(1),
            cfg: &self.cfg,
            accounts: LaneAccounts {
                default: None,
                rotation: &self.rotation,
            },
            store: StoreAccess::Direct(&self.store),
            lanes: &self.shed,
            actor: "test",
        }
    }

    fn room(&self) -> Result<Room> {
        self.start().room("claude", LANE)
    }

    fn rotations(&self) -> Result<Vec<serde_json::Value>> {
        let events = self.store.recent_events(Some("demo"), 20)?;
        let rotated = events.into_iter().filter(|e| e.kind == "account-rotated");
        Ok(rotated.map(|e| e.data).collect())
    }
}

fn on(name: &str) -> Room {
    Room::On(Some(name.into()))
}

#[test]
fn an_account_at_its_limit_is_left_once_and_the_next_one_is_kept() -> Result<()> {
    let rig = Rig::new("work", vec![limited("work", END), acct("bob", "signed_in")])?;
    assert_eq!(rig.room()?, on("bob"));
    assert_eq!(rig.room()?, on("bob"));
    assert_eq!(rig.store.active_account("claude")?.as_deref(), Some("bob"));
    let rotated = rig.rotations()?;
    let expected = serde_json::json!({"new_lane": LANE, "provider": "claude", "from": "work", "to": "bob"});
    assert_eq!(rotated, vec![expected]);
    Ok(())
}

#[test]
fn an_account_that_may_still_run_lanes_is_kept_when_no_other_has_room() -> Result<()> {
    let ending = AccountInfo {
        ending: true,
        ..acct("work", "signed_in")
    };
    let past = used_up("work", 1);
    for only in [
        acct("other", "at_limit"),
        acct("work", "unknown"),
        acct("work", "signed_out"),
        ending,
        past,
    ] {
        let rig = Rig::new("work", vec![only.clone()])?;
        assert_eq!(rig.room()?, on("work"), "{only:?}");
        assert_eq!(rig.rotations()?.len(), 0, "{only:?}");
    }
    Ok(())
}

#[test]
fn the_wait_names_the_first_limit_that_ends() -> Result<()> {
    let later = END + 3600;
    for (listed, shown) in [
        (vec![limited("work", later), limited("bob", END)], "2100-01-01"),
        (vec![limited("work", later), used_up("bob", END)], "2100-01-01"),
        (vec![acct("work", "signed_out"), limited("bob", END)], "2100-01-01"),
        (vec![acct("work", "at_limit")], "does not say"),
    ] {
        let rig = Rig::new("work", listed.clone())?;
        let Room::Full(why) = rig.room()? else {
            return Err(anyhow!("a lane may start: {listed:?}"));
        };
        assert!(is_account_wait(&why) && why.contains(shown), "{why}");
        assert!(!why.contains("01:00"), "{why}");
        assert_eq!(rig.store.active_account("claude")?.as_deref(), Some("work"));
    }
    Ok(())
}

#[test]
fn an_account_outside_the_configured_rotation_is_not_used_or_waited_for() -> Result<()> {
    let mut rig = Rig::new("work", vec![limited("work", END), acct("private", "signed_in")])?;
    rig.rotation = vec!["work".into()];
    assert!(matches!(rig.room()?, Room::Full(why) if why.contains("2100-01-01")));
    Ok(())
}

#[test]
fn a_refused_start_goes_on_with_the_next_account_until_none_is_left() -> Result<()> {
    let listed = || ["work", "bob", "eve"].map(|n| acct(n, "signed_in")).to_vec();
    let rig = Rig::new("work", listed())?;
    rig.shed.refuse(&["work", "bob"]);
    let started = rig.start().spawn(lane_spec(LANE, "impl", "claude"))?;
    assert!(
        matches!(&started, Spawned::Lane(l) if l.account.as_deref() == Some("eve")),
        "{started:?}"
    );

    let rig = Rig::new("work", listed())?;
    rig.shed.refuse(&["work", "bob", "eve"]);
    let started = rig.start().spawn(lane_spec(LANE, "impl", "claude"))?;
    assert!(
        matches!(&started, Spawned::NoRoom(why) if is_account_wait(why)),
        "{started:?}"
    );
    Ok(())
}

#[test]
fn a_failed_listing_keeps_the_account_and_a_refusal_then_waits() -> Result<()> {
    let rig = Rig::new("work", vec![limited("work", END), acct("bob", "signed_in")])?;
    rig.shed.list_fails.store(true, Ordering::Relaxed);
    assert_eq!(rig.room()?, on("work"));
    rig.shed.refuse(&["work"]);
    let started = rig.start().spawn(lane_spec(LANE, "impl", "claude"))?;
    assert!(matches!(started, Spawned::NoRoom(_)), "{started:?}");
    assert_eq!(rig.rotations()?.len(), 0);
    Ok(())
}

#[test]
fn any_other_failed_start_stays_an_error() -> Result<()> {
    let rig = Rig::new("work", vec![acct("work", "signed_in"), acct("bob", "signed_in")])?;
    let fails = || Err(anyhow!("SPAWN_FAILED: no agent"));
    let shed = drover_lanes::test_support::AfterStart::new(rig.shed.inner.clone(), &fails);
    let start = LaneStart {
        lanes: &shed,
        ..rig.start()
    };
    assert!(start.spawn(lane_spec(LANE, "impl", "claude")).is_err());
    assert_eq!(rig.rotations()?.len(), 0);
    Ok(())
}

#[test]
fn issue_488_a_start_says_until_when_the_folder_of_the_run_before_stays() -> Result<()> {
    let rig = Rig::new("work", Vec::new())?;
    let server = cloud_server("host")?;
    let shed = ShedRunner::beside(&server);
    let start = LaneStart {
        lanes: &shed,
        ..rig.start()
    };
    start.spawn(lane_spec(LANE, "impl", "claude"))?;
    server.with(|w| w.exit(LANE, 0).map(drop)).map_err(|e| anyhow!("{e}"))?;
    start.spawn(lane_spec(LANE, "impl", "claude"))?;
    let events = rig.store.list_events(Some("demo"), None, &["lane-closed".into()], 9)?;
    let told: Vec<_> = events.iter().map(|e| (&*e.actor, &e.data["lane"])).collect();
    assert_eq!(told, [("test", &serde_json::json!(LANE))]);
    assert!(events.iter().all(|e| e.data["temp_folder_until"].is_i64()));
    Ok(())
}

#[test]
fn a_started_lane_gets_the_scratch_folder_of_its_issue() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("start-scratch")?;
    std::fs::create_dir_all(tmp.join("demo/repo.git"))?;
    let rig = Rig::new("one", vec![acct("one", "signed_in")])?;
    let mut spec = lane_spec(LANE, "impl", "claude");
    spec.cwd = tmp.join("demo/issue-1");
    rig.start().spawn(spec)?;
    let scratch = tmp.join("demo/scratch-issue-1");
    assert!(scratch.is_dir());
    let spawned = rig.shed.inner.with_state(|s| s.spawned.clone())?;
    let given = spawned.first().and_then(|spec| spec.env.get("DROVER_SCRATCH"));
    assert_eq!(given, Some(&scratch.display().to_string()));
    Ok(())
}
