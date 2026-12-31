use super::*;

const STALE: Duration = Duration::from_secs(3_700);

fn miss_in_one_list(runner: &ShedRunner, tmp: &Path) -> Result<()> {
    age(tmp)?;
    runner.tmp.prune(now()?, &|_| true, || Ok(Vec::new()))?;
    end_before(tmp, STALE)
}

fn removed_on_low_disk(runner: &ShedRunner) -> Result<usize> {
    Ok(runner.prune_lane_tmp(&|_| true)?.removed.len())
}

#[test]
fn issue_488_a_lane_that_ends_after_a_missed_list_keeps_its_dir_from_then_on() -> Result<()> {
    for stopped in [true, false] {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let tmp = spawn(&server, &runner, LANE)?;
        miss_in_one_list(&runner, &tmp)?;
        if stopped {
            let until = runner
                .stop_lane(LANE)?
                .folder_until
                .ok_or_else(|| anyhow!("not told"))?;
            let day = i64::try_from(KEPT.as_secs())?;
            assert!((day - 60..=day).contains(&(until - crate::db::Store::now_ts())));
        }
        set_life(&server, LANE, Life::Exited)?;
        for _ in 0..3 {
            assert_eq!(removed_on_low_disk(&runner)?, 0, "stopped: {stopped}");
        }
        assert!(tmp.is_dir());
        end_before(&tmp, STALE)?;
        assert_eq!(removed_on_low_disk(&runner)?, 1, "an hour after the real end");
    }
    Ok(())
}

#[test]
fn issue_488_a_respawn_keeps_the_known_end_of_the_run_before() -> Result<()> {
    for ended in ["closed", "exited", "gone"] {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let old = spawn(&server, &runner, LANE)?;
        age(&old)?;
        match ended {
            "closed" => drop(runner.close_lane(LANE)?),
            "exited" => set_life(&server, LANE, Life::Exited)?,
            _ => drop(server.with(|w| w.terminals.remove(LANE))),
        }
        assert_eq!(removed_on_low_disk(&runner)?, 0);
        end_before(&old, STALE)?;
        let new = spawn(&server, &runner, LANE)?;
        assert_eq!(removed_on_low_disk(&runner)?, 1, "{ended}");
        assert!(!old.exists() && new.is_dir());
    }
    Ok(())
}

#[test]
fn issue_488_a_respawn_after_a_missed_list_starts_the_day_of_the_lane_it_replaces() -> Result<()> {
    for life in [Life::Asleep, Life::Exited] {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let old = spawn(&server, &runner, LANE)?;
        miss_in_one_list(&runner, &old)?;
        set_life(&server, LANE, life)?;
        spawn(&server, &runner, LANE)?;
        assert_eq!(removed_on_low_disk(&runner)?, 0);
        assert!(old.is_dir());
    }
    Ok(())
}

#[test]
fn issue_488_a_lane_without_a_dir_leaves_the_end_of_an_earlier_run_alone() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let old = spawn(&server, &runner, LANE)?;
    runner.close_lane(LANE)?;
    end_before(&old, STALE)?;
    let mut own = spec(LANE);
    own.env.insert("TMPDIR".into(), "/tmp".into());
    runner.spawn_lane(&own)?;
    runner.stop_lane(LANE)?;
    runner.close_lane(LANE)?;
    assert_eq!(removed_on_low_disk(&runner)?, 1);
    Ok(())
}
