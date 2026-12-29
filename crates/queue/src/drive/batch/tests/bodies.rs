use super::{Result, Rig};
use crate::host::RepoHost;

impl Rig {
    fn batch_body(&self) -> Result<String> {
        Ok(self.host.get_pr(self.batch_pr)?.body)
    }

    fn issue_states(&self) -> Result<[String; 2]> {
        Ok([self.host.get_issue(1)?.state, self.host.get_issue(2)?.state])
    }
}

#[test]
fn a_member_body_edited_during_the_check_is_what_the_batch_publishes_and_follows() -> Result<()> {
    for (before, after, line, state) in [
        ("Fixes #1", "Refs #1\n\nHalf of it.", "Refs #1", "open"),
        ("Refs #1", "Fixes #1\n\nAll of it.", "Closes #1", "closed"),
    ] {
        let rig = Rig::asked_after(
            |rig| rig.host.edit_pr(10, None, Some(before)),
            |host| host.edit_pr(10, None, Some(after)),
        )?;
        rig.assert_landed_once()?;
        let body = rig.batch_body()?;
        assert!(body.contains(&format!("\n{line}\nCloses #2\n")), "{body}");
        assert!(body.contains(after) && body.matches("#1\n").count() == 2, "{body}");
        assert_eq!(rig.issue_states()?, [state, "closed"]);
    }
    Ok(())
}

#[test]
fn a_member_body_edited_while_the_host_is_busy_reaches_the_batch_pr_before_the_next_request() -> Result<()> {
    let rig = Rig::busy()?;
    assert!(rig.batch_body()?.contains("Closes #1\nCloses #2\n"));
    rig.host.edit_pr(10, None, Some("Refs #1"))?;
    rig.edit(|b| b.retry_at = 0)?;
    rig.host.with_state(|s| {
        s.defer_merge = None;
        s.fail_update_pr.insert(rig.batch_pr);
    })?;
    rig.drive()?;
    assert_eq!(rig.merges_sent()?, 1, "it asked again with the old closing line");
    rig.assert_held()?;

    rig.host.with_state(|s| s.fail_update_pr.clear())?;
    rig.edit(|b| b.retry_at = 0)?;
    rig.drive()?;
    rig.assert_landed_once()?;
    assert!(rig.batch_body()?.contains("Refs #1\nCloses #2\n"));
    assert_eq!(rig.issue_states()?, ["open", "closed"]);
    Ok(())
}

#[test]
fn a_private_name_added_to_a_member_body_during_the_check_is_never_published() -> Result<()> {
    let body = "Fixes #1\n\nFor globex.";
    let mut rig = Rig::busy()?;
    rig.cfg.private_names = vec!["globex".into()];
    rig.edit(|b| (b.merge_sent, b.retry_at) = (None, 0))?;
    rig.host.edit_pr(10, None, Some(body))?;
    rig.drive()?;
    assert!(!rig.batch_body()?.contains("globex"));
    assert_eq!(rig.merges_sent()?, 1);
    let why = rig.dissolved_because()?;
    assert!(
        why.contains("its PR text is unsafe") && !why.contains("globex"),
        "{why}"
    );
    Ok(())
}

#[test]
fn a_busy_host_gets_no_edit_when_no_member_body_changed() -> Result<()> {
    let rig = Rig::busy()?;
    let edits = || {
        rig.host
            .with_state(|s| s.pr_edits.iter().filter(|e| e.0 == rig.batch_pr).count())
    };
    let first = edits()?;
    rig.edit(|b| b.retry_at = 0)?;
    rig.drive()?;
    assert_eq!((rig.merges_sent()?, edits()?), (2, first));
    assert!(rig.waiting(1)?.contains("is busy"));
    Ok(())
}

#[test]
fn the_comment_on_a_partly_done_member_does_not_name_the_local_repo_key() -> Result<()> {
    let rig = Rig::asked(|host| host.edit_pr(10, None, Some("Refs #1")))?;
    let told: Vec<String> = rig.host.with_state(|s| {
        s.comments
            .iter()
            .filter(|(n, _)| *n == 1)
            .map(|(_, c)| c.clone())
            .collect()
    })?;
    assert!(
        told.iter().any(|c| c.contains("`drover queue add <repo> 1`")),
        "{told:?}"
    );
    assert!(told.iter().all(|c| !c.contains("demo")), "{told:?}");
    Ok(())
}
