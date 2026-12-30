use super::AtLimit;
use crate::shed::tests::test_spec;
use crate::shed::{Closed, LaneRunner, ShedRunner};
use crate::test_support::*;
use anyhow::{Context, Result};
use shed_client::fake::Server;
use shed_client::proto::{ErrorCode, Method, Reported, RpcError};

const LANE: &str = "drv-plush-50-impl";
fn started() -> Result<(Server, ShedRunner, Said)> {
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    runner.spawn_cloud_lane(&test_spec(LANE), "refs/remotes/origin/staging")?;
    end_turn(&server, LANE, "", "end_turn")?;
    let said = said(&server);
    Ok((server, runner, said))
}

fn removals(server: &Server) -> usize {
    server.seen().iter().filter(|(m, _)| *m == Method::Rm).count()
}

#[test]
fn a_lane_whose_commits_were_not_copied_is_kept_and_closes_on_a_later_try() -> Result<()> {
    let (server, runner, said) = started()?;
    let now = u64::try_from(crate::db::Store::now_ts())?;
    let unclear = "cloud: cloud ledger: Permission denied";
    let acp = format!("acp: agent ended; {NOT_COPIED}");
    let kept_before = format!("{NOT_COPIED}; cloud sync: the cloud lane's commits are kept at refs/shed-cloud/abc");
    for note in [NOT_COPIED, unclear, &acp, &kept_before] {
        say(&said, note, now);
        let err = runner.close_lane(LANE).err().context("closed")?;
        let from = note.find("cloud: ").and_then(|at| note.get(at..)).context("no mark")?;
        assert!(format!("{err:#}").contains(from), "{err:#}");
        assert!(runner.kill_lane(LANE).is_err(), "{note}");
    }
    assert_eq!((removals(&server), runner.list_lanes(None)?.len()), (0, 1));

    say(&said, "end_turn", now);
    assert_eq!(runner.close_lane(LANE)?, Closed::default());
    assert_eq!((removals(&server), runner.list_lanes(None)?.len()), (1, 0));
    Ok(())
}

#[test]
fn a_final_note_closes_the_lane_and_tells_whether_commits_are_missing() -> Result<()> {
    for (note, partial) in [
        (KEPT, true),
        (
            "end_turn; cloud sync: the cloud lane's commits are kept at refs/shed-cloud/abc, not on the branch: x",
            true,
        ),
        (
            "cloud: vm-1 vanished before its last copy: any work after commit abc did not come back",
            true,
        ),
        ("cloud: vm-1 reached its TTL and its work is lost: network", true),
        ("cloud: its VM reached ttl_mins and was deleted", true),
        (UNSAVED, false),
        ("cloud: boat still lists vm-1 after deletion", false),
    ] {
        let (_server, runner, said) = started()?;
        say(&said, note, 1);
        let closed = runner.close_lane(LANE)?;
        assert_eq!((closed.partial, closed.unfinished), (partial, false), "{note}");
        let told = closed.note.context("no note")?;
        assert!(note.ends_with(&told) && told.starts_with("cloud"), "{told}");
        assert_eq!(runner.list_lanes(None)?.len(), 0, "{note}");
    }
    Ok(())
}

#[test]
fn only_a_last_turn_that_ended_by_itself_makes_a_lane_finished() -> Result<()> {
    let ended = |stop: &str| reply("text", stop);
    for (events, unfinished) in [
        (vec![turn(), ended("end_turn")], false),
        (vec![turn(), ended("rate_limited"), turn(), ended("end_turn")], false),
        (vec![turn(), ended("end_turn"), turn()], true),
        (vec![turn(), ended("cancelled")], true),
        (vec![turn(), ended("rate_limited")], true),
        (vec![turn(), ended("auth_error")], true),
        (vec![turn(), ended("max_tokens")], true),
        (vec![turn(), ended("a reason Drover does not know")], true),
        (vec![turn(), reply(LIMIT_TEXT, "end_turn")], true),
        (Vec::new(), true),
    ] {
        for note in [UNSAVED, "end_turn"] {
            let (server, runner, said) = started()?;
            logs(&server, events.clone());
            say(&said, note, 1);
            let closed = runner.close_lane(LANE)?;
            assert_eq!((closed.unfinished, closed.partial), (unfinished, false), "{events:?}");
        }
    }
    Ok(())
}

#[test]
fn a_lane_stays_until_its_last_turn_could_be_read() -> Result<()> {
    let (server, runner, said) = started()?;
    say(&said, UNSAVED, 1);
    for method in [Method::Read, Method::AgentsMatch] {
        end_turn(&server, LANE, "", "end_turn")?;
        server.fail(method, RpcError::new(ErrorCode::Io, "disk"));
        assert!(runner.close_lane(LANE).is_err(), "{method:?}");
        assert_eq!((removals(&server), runner.list_lanes(None)?.len()), (0, 1));
    }
    Ok(())
}

#[test]
fn a_lane_at_its_limit_before_the_kill_is_unfinished_whatever_shed_says_after_it() -> Result<()> {
    for note in [UNSAVED, NOT_COPIED] {
        let (server, runner, said) = started()?;
        at_limit(&server, LANE)?;
        say(&said, note, u64::try_from(crate::db::Store::now_ts())?);
        match runner.close_lane(LANE) {
            Ok(closed) => assert!(closed.unfinished && note == UNSAVED, "{closed:?}"),
            Err(err) => assert!(err.downcast_ref::<AtLimit>().is_some() && note == NOT_COPIED, "{err:#}"),
        }
    }
    Ok(())
}

#[test]
fn a_note_that_outlives_the_vm_ends_the_wait_as_unconfirmed() -> Result<()> {
    let (_server, runner, said) = started()?;
    let now = u64::try_from(crate::db::Store::now_ts())?;
    say(&said, NOT_COPIED, now.saturating_sub(120 * 60));
    assert!(runner.close_lane(LANE).is_err(), "the sweep may still be at work");
    say(&said, NOT_COPIED, now.saturating_sub(126 * 60));
    let closed = runner.close_lane(LANE)?;
    assert!(closed.partial && closed.note.context("no note")?.contains("not confirmed within"));
    Ok(())
}

#[test]
fn a_lane_on_this_host_closes_whatever_its_report_says() -> Result<()> {
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    runner.spawn_lane(&test_spec(LANE))?;
    say(&said(&server), NOT_COPIED, 0);
    let closed = runner.close_lane(LANE)?;
    let left = closed.left.clone();
    assert!(left.folder_until.is_some() && left.running.is_empty());
    let plain = Closed {
        left,
        ..Closed::default()
    };
    assert_eq!(closed, plain);
    assert_eq!(runner.list_lanes(None)?.len(), 0);
    Ok(())
}

#[test]
fn a_respawn_does_not_replace_a_cloud_lane_that_left_commits() -> Result<()> {
    let (server, runner, said) = started()?;
    server
        .with(|w| {
            w.report(
                LANE,
                Reported {
                    state: "done".into(),
                    ..Reported::default()
                },
            )
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    say(&said, KEPT, 1);
    let err = runner.spawn_lane(&test_spec(LANE)).err().context("spawned")?;
    assert!(format!("{err:#}").contains("refs/shed-cloud/abc"), "{err:#}");
    Ok(())
}
