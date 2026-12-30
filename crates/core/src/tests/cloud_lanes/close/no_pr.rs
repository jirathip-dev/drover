use super::{commit, git, Vm, LANE, UNSAVED};
use crate::host::RepoHost;
use crate::model::{PARK_OPTION, RETRY_IMPL_OPTION};
use anyhow::{Context, Result};
use drover_lanes::test_support::end_turn;

#[test]
fn issue_438_a_no_pr_report_keeps_the_commits_of_a_cloud_lane_here_unless_a_pr_is_open() -> Result<()> {
    for (tag, answer) in [
        ("retry", Some(RETRY_IMPL_OPTION)),
        ("words", Some("Use the other call")),
        ("unparked", Some(PARK_OPTION)),
        ("open-pr", None),
    ] {
        let vm = Vm::start_with(tag, |repo| repo.remote.drover_push = Some(true))?;
        let (svc, host, has_pr) = (&vm.rig.svc, &vm.rig.host, answer.is_none());
        commit(&vm.cwd, "half\n")?;
        let head = git(&vm.cwd, &["rev-parse", "HEAD"])?;
        vm.turn_stops("auth_error")?;
        vm.answers(UNSAVED)?;
        vm.rig.tick()?;
        vm.goes_on_here()?;
        if has_pr {
            host.create_pr("Add notes", "Fixes #1", "drover/issue-1", "staging")?;
        }
        end_turn(&vm.server, LANE, "NO PR: blocked - waiting for a decision", "end_turn")?;
        vm.world(|w| w.exit(LANE, 0).map(drop))?;
        vm.rig.tick()?;
        let ended = vm.rig.events("lane-ended")?;
        let ended = &ended.iter().max_by_key(|e| e.seq).context("no event")?.data;
        assert_eq!(
            (&ended["no_pr"], &ended["has_open_pr"]),
            (&"blocked".into(), &has_pr.into())
        );
        assert_eq!((vm.prs()?.len(), vm.pushed()), (usize::from(has_pr), has_pr), "{tag}");
        let asks = svc.list_asks(Some("demo"), true)?;
        let Some(answer) = answer else {
            assert_eq!(asks.len(), 0);
            continue;
        };
        assert!(asks.iter().any(|a| a.question.contains("waiting for a decision")));
        vm.rig.answer(answer)?;
        if answer == PARK_OPTION {
            svc.queue_set_parked("demo", 1, false, "owner")?;
        }
        vm.rig.tick()?;
        assert_eq!(vm.runs()?.len(), 3, "{tag}: the next lane starts");
        assert!(vm.prs()?.is_empty() && !vm.pushed(), "{tag}");
        assert_eq!(git(&vm.cwd, &["rev-parse", "HEAD"])?, head, "{tag}");
    }
    Ok(())
}
