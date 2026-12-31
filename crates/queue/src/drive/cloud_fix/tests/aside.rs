use super::rig::{whole, Rig};
use super::{DONE, NEW_TEXT};
use crate::host::fake::FakeState;
use crate::model::cloud::run::{CloudEnd, CloudRun};
use anyhow::{anyhow, ensure, Context, Result};
use drover_checks::test_support::{commit_in, git, git_hook, push_change};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Then {
    AllHere,
    OneHere,
    Afresh,
    Nothing,
}
use Then::{Afresh, AllHere, Nothing, OneHere};

fn shows_another_pr(s: &mut FakeState, case: &str) -> Result<()> {
    let pr = s.prs.values_mut().next().context("no PR")?;
    match case {
        "missing" => {
            s.prs.clear();
            s.on_get_pr = Some(|_, n| Err(anyhow!("fake HTTP 404 on GET /prs/{n}: no such PR")));
        }
        "other_base" => pr.base_branch = "main".into(),
        "another_number" => pr.number = 7,
        "two_heads" => (s.origin, pr.head_sha) = (None, "b".repeat(40)),
        state => pr.state = state.into(),
    }
    Ok(())
}

fn go_wrong(rig: &mut Rig, case: &str, made: &str) -> Result<()> {
    let (run, head, end) = (rig.run()?, rig.published()?, whole(made));
    let (seed, origin) = (rig.tmp.join("seed"), rig.tmp.join("origin.git"));
    let (host, vms) = (&rig.host, &rig.vms);
    match case {
        "no_head" => rig.shed_says(CloudEnd { head: None, ..end }),
        "not_landed" => rig.shed_says(CloudEnd { landed: false, ..end }),
        "other_tip" => rig.shed_says(whole(&head)),
        "still_copies" => {
            rig.time_is_over()?;
            rig.shed_says(CloudEnd { gone: false, ..end })
        }
        "gone" => vms.with_state(|s| s.lanes.clear()),
        "cut_off" => rig.is_cut_off(),
        "silent" => {
            let cut = Some("it was silent".into());
            rig.store.save_cloud_run(&CloudRun { cut, ..run })
        }
        "rewritten" => {
            git(&run.folder, &["reset", "-q", "--soft", &run.upstream])?;
            rig.commit("file", "again").map(drop)
        }
        "nothing" => {
            git(&run.folder, &["reset", "-q", "--hard", &head])?;
            rig.ends("DROVER PR BODY START\nFixes #1\nDROVER PR BODY END")
        }
        "kept_elsewhere" | "kept_nowhere" => {
            git(&rig.clone, &["update-ref", "refs/shed-cloud/kept_elsewhere", &head])?;
            let kept = Some(format!("refs/shed-cloud/{case}"));
            rig.shed_says(CloudEnd { kept, ..end })
        }
        "changed_report" => vms.with_state(|s| s.runs.last_end = Some(whole(&head))),
        "killed" => rig.killed(),
        "leak" => rig.commit("name", "for SecretClient").map(drop),
        "published_leak" => {
            rig.each_repo(|demo| demo.private_names = vec!["ours".into()]);
            Ok(())
        }
        "failed_scan" => {
            let upstream = "1".repeat(40);
            rig.store.save_cloud_run(&CloudRun { upstream, ..run })
        }
        "refused_text" => host.with_state(|s| s.refuse_update_pr = true),
        "good" => Ok(()),
        "refused_push" => git_hook(&origin, "pre-receive", "exit 1"),
        "pushed_thrice" => rig.store.save_cloud_run(&CloudRun { pushes: 3, ..run }),
        "raced" => {
            let theirs = push_change(&seed, "side", &head, "other", "theirs")?;
            let moves = format!("unset GIT_QUARANTINE_PATH\ngit update-ref refs/heads/issue-1 {theirs}");
            git_hook(&origin, "pre-receive", &moves)
        }
        "other_commits" => push_change(&seed, "issue-1", &head, "other", "theirs").map(drop),
        "no_branch" => git(&origin, &["update-ref", "-d", "refs/heads/issue-1"]).map(drop),
        _ => host.with_state(|s| shows_another_pr(s, case))?,
    }
}

fn is_set_aside(case: &str, told: &str, then: Then) -> Result<()> {
    let mut rig = Rig::started(&format!("aside-{case}"))?;
    let (folder, made) = (rig.run()?.folder, rig.commit("file", "from the VM")?);
    rig.vms
        .with_state(|s| s.runs.told = Some("commits at refs/shed-cloud/abc".into()))?;
    rig.ends(NEW_TEXT)?;
    go_wrong(&mut rig, case, &made)?;
    let (head, tip) = (rig.published().ok(), git(&folder, &["rev-parse", "HEAD"])?);
    rig.git_answers(case != "closed")?;
    for _ in 0..3 {
        if rig.is_out()? {
            assert_eq!(rig.ran()?, [true], "nothing replaces it");
            drop(rig.drive());
        }
    }
    rig.git_answers(true)?;

    let ended = rig.event("cloud-fix-ended")?.data;
    let why = ended["reason"].as_str().context("no reason")?;
    assert!(why.contains(told) && !why.contains("SecretClient"), "{why}");
    assert_eq!(ended["published"].as_bool(), Some(false));
    if case == "killed" {
        let text = ended["text"].as_str().context("no text")?;
        assert_eq!(git(&rig.clone, &["cat-file", "blob", text])?, DONE);
    }
    assert_eq!(rig.published().ok() == head, case != "raced", "nothing is pushed");
    let is_new = rig.host.with_state(|s| s.prs.values().any(|pr| pr.body == DONE))?;
    assert_eq!(is_new, matches!(case, "raced" | "refused_push"), "the text goes first");
    assert_eq!(folder.exists(), matches!(case, "still_copies" | "gone"));
    assert_eq!(rig.store.cloud_fix_went_wrong("demo", rig.pr)?, then == AllHere);
    let asks = usize::from(case == "published_leak");
    assert_eq!((rig.is_out()?, rig.asks()?), (false, asks));
    rig.has_ref(&tip)?;
    if then == Nothing {
        assert_eq!(rig.ran()?, [true]);
        return Ok(());
    }
    if then == Afresh && rig.ran()? == [true] {
        rig.failed("checks", "one more")?;
        rig.drive()?;
    }
    let round = if then == Afresh { 2 } else { 1 };
    assert_eq!((rig.ran()?, rig.entry()?.round), (vec![true, false], round));
    if case != "nothing" {
        rig.kept(&tip)?;
        let is_told = rig.last()?.prompt.contains("refs/shed-cloud/abc");
        assert_eq!(is_told, case != "gone");
    }
    if matches!(case, "killed" | "leak" | "cut_off") {
        rig.goes_on(then == OneHere)?;
    }
    Ok(())
}

fn leaves_the_normal_checkout_alone(case: &str) -> Result<()> {
    let mut rig = Rig::new(&format!("untouched-{case}"), "checks")?;
    rig.checkout()?;
    rig.tick("spawned fix round 1 (checks failed)")?;
    commit_in(&rig.wt, "mine", "a commit by hand")?;
    std::fs::write(rig.wt.join("file"), "mine")?;
    let before = rig.checkout_now()?;
    let made = rig.commit("file", "from the VM")?;
    rig.ends(NEW_TEXT)?;
    go_wrong(&mut rig, case, &made)?;
    for _ in 0..3 {
        drop(rig.drive());
        assert_eq!(rig.checkout_now()?, before, "{case}");
    }
    ensure!(!rig.is_out()?, "{case} did not end");
    Ok(())
}

macro_rules! set_aside {
    ($($case:ident => $then:ident: $told:literal;)*) => {$(
        #[test]
        fn $case() -> Result<()> {
            is_set_aside(stringify!($case), $told, $then)
        }
    )*};
}

set_aside! {
    no_head => AllHere: "does not know the machine's last commit";
    not_landed => AllHere: "did not arrive on the lane's branch";
    other_tip => AllHere: "is not at the machine's last commit";
    still_copies => AllHere: "did not confirm within the machine's lifetime";
    gone => AllHere: "the lane is gone from Shed";
    cut_off => AllHere: "did not end by itself";
    silent => AllHere: "Drover ended the lane: it was silent";
    rewritten => AllHere: "replaced commits that the PR already has";
    nothing => AllHere: "brought nothing back";
    kept_elsewhere => AllHere: "does not hold the machine's last commit";
    kept_nowhere => AllHere: "does not hold the machine's last commit";
    changed_report => AllHere: "changed its report";
    killed => OneHere: "the owner stopped the lane or parked the issue";
    leak => OneHere: "the leak scan found";
    failed_scan => OneHere: "the leak scan failed";
    refused_text => OneHere: "the host refused the new text";
    refused_push => OneHere: "the push did not arrive";
    pushed_thrice => OneHere: "the push did not arrive in 3 tries";
    raced => Afresh: "the PR got other commits";
    other_commits => Afresh: "the PR got other commits";
    other_base => Afresh: "has other branches now";
    two_heads => Nothing: "the host shows the PR at bbbb";
    published_leak => Nothing: "the leak scan found";
    closed => Nothing: "is closed";
    merged => Nothing: "is merged";
    another_number => Nothing: "shows PR #7";
    missing => Nothing: "does not show PR #2";
    no_branch => Nothing: "has no branch";
}

macro_rules! untouched {
    ($($case:ident)*) => {mod untouched {$(
        #[test]
        fn $case() -> anyhow::Result<()> {
            super::leaves_the_normal_checkout_alone(stringify!($case))
        }
    )*}};
}

untouched! { still_copies not_landed gone cut_off nothing rewritten killed leak refused_text refused_push other_commits closed good }
