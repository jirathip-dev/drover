use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::tests::StubWt;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckRunInfo, CheckState, InFlight, IssueStage, ProviderKind, QueueEntry};
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, sample_entry};
use crate::waiting::{explain, RepoFacts, WaitKind};
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use anyhow::{Context, Result};
use drover_checks::test_support::{git, init_git_fixture, push_change};
use std::collections::HashMap;

struct Rig {
    cfg: RepoConfig,
    store: Store,
    host: FakeHost,
    lanes: FakeLaneRunner,
}

impl Rig {
    fn new(provider: ProviderKind) -> Result<Self> {
        let slug = match provider {
            ProviderKind::Azure => "example-org/project/demo",
            _ => "example-org/demo",
        };
        let rig = Self {
            cfg: RepoConfig {
                provider,
                slug: slug.into(),
                ..RepoConfig::default()
            },
            store: Store::open_memory()?,
            host: FakeHost::new(),
            lanes: FakeLaneRunner::new(),
        };
        rig.host.create_issue("Add a gadget", "", &[])?;
        Ok(rig)
    }

    fn reviewed(provider: ProviderKind, required: &[&str]) -> Result<Self> {
        let mut rig = Self::new(provider)?;
        rig.cfg.remote.required_checks = required.iter().map(ToString::to_string).collect();
        let pr = rig
            .host
            .create_pr("Add a gadget", "Fixes #1", "drover/issue-1", "staging")?;
        let mut entry = sample_entry(1, IssueStage::Review);
        entry.pr_number = Some(pr.number);
        entry.head_sha = Some(pr.head_sha);
        entry.last_verdict = Some("PASS".into());
        entry.workflow.pr_head_branch = Some(pr.head_branch);
        rig.store.queue_upsert(&entry)?;
        Ok(rig)
    }

    fn report(&self, runs: &[(&str, CheckState, &str)]) -> Result<()> {
        let head = self.entry()?.head_sha.context("no head")?;
        let run = |(name, state, said): &(&str, CheckState, &str)| CheckRunInfo {
            name: (*name).into(),
            state: *state,
            conclusion: Some((*said).into()),
            details_url: None,
        };
        let runs = runs.iter().map(run).collect();
        self.host.with_state(|s| s.check_runs.insert(head, runs))?;
        Ok(())
    }

    fn drive(&self) -> Result<Vec<String>> {
        self.drive_in(&StubWt(HashMap::new()))
    }

    fn drive_in(&self, trees: &dyn WorktreeManager) -> Result<Vec<String>> {
        Ok(drive_demo(&self.cfg, &self.store, &self.host, &self.lanes, trees)?.actions)
    }

    fn entry(&self) -> Result<QueueEntry> {
        self.store.queue_get("demo", 1)?.context("not queued")
    }

    fn waiting(&self) -> Result<String> {
        Ok(self.entry()?.waiting.unwrap_or_default())
    }

    fn merged(&self) -> Result<usize> {
        self.host.with_state(|s| s.merged_prs.len())
    }

    fn holds(&self) -> Result<usize> {
        Ok(self.store.events_of_kinds("demo", &["pr-held"])?.len())
    }
}

const DONE: &str = "SUCCESS";
const HOST_CI: [ProviderKind; 2] = [ProviderKind::Github, ProviderKind::Azure];

#[test]
fn bug_358_a_green_check_alone_never_merges_and_the_owner_reads_why() -> Result<()> {
    for provider in HOST_CI {
        for runs in [
            [("license/cla", CheckState::Pass, DONE)],
            [("lint", CheckState::Pass, DONE)],
        ] {
            let rig = Rig::reviewed(provider, &[])?;
            rig.report(&runs)?;
            let told = rig.drive()?;
            rig.drive()?;
            assert_eq!(rig.merged()?, 0, "{provider:?} {runs:?}");
            let waiting = rig.waiting()?;
            for part in ["`required_checks` is not set", "`[repo.demo]`", runs[0].0] {
                assert!(waiting.contains(part), "no {part} in {waiting}");
            }
            assert!(told.iter().any(|a| a.contains(&waiting)), "{told:?}");
            assert_eq!(rig.holds()?, 1, "said once, not at every drive");
            let facts = RepoFacts {
                repo: "demo",
                limit: InFlight::new(0, 1, 1, None),
                ..RepoFacts::default()
            };
            let row = explain(&rig.entry()?, &facts).context("no row")?;
            assert_eq!(
                (row.kind, row.who.as_str(), row.why),
                (WaitKind::Other, "owner", waiting)
            );
        }
    }
    Ok(())
}

#[test]
fn bug_358_required_checks_merge_once_all_of_them_passed() -> Result<()> {
    for provider in HOST_CI {
        let rig = Rig::reviewed(provider, &["lint", "test"])?;
        rig.report(&[("lint", CheckState::Pass, DONE)])?;
        rig.drive()?;
        assert_eq!((rig.merged()?, rig.holds()?), (0, 0), "`test` is not reported yet");
        assert!(rig.waiting()?.ends_with("checks pending"), "{}", rig.waiting()?);
        rig.report(&[("lint", CheckState::Pass, DONE), ("test", CheckState::Pass, DONE)])?;
        rig.drive()?;
        assert_eq!(rig.merged()?, 1, "{provider:?}: {}", rig.waiting()?);
    }
    Ok(())
}

#[test]
fn bug_358_a_skipped_required_check_counts_only_where_the_owner_allows_it() -> Result<()> {
    let mut rig = Rig::reviewed(ProviderKind::Github, &["test"])?;
    rig.report(&[("test", CheckState::Pass, "SKIPPED")])?;
    rig.drive()?;
    assert_eq!(rig.merged()?, 0);
    assert!(
        rig.waiting()?.contains("allow_skipped_checks = true"),
        "{}",
        rig.waiting()?
    );
    rig.cfg.remote.allow_skipped_checks = true;
    rig.drive()?;
    assert_eq!(rig.merged()?, 1, "{}", rig.waiting()?);
    Ok(())
}

#[test]
fn bug_358_checks_still_running_or_failed_are_not_a_hold() -> Result<()> {
    let rig = Rig::reviewed(ProviderKind::Github, &[])?;
    rig.report(&[("lint", CheckState::Pass, DONE), ("test", CheckState::Pending, "")])?;
    rig.drive()?;
    assert!(rig.waiting()?.ends_with("checks pending"), "{}", rig.waiting()?);
    rig.report(&[("test", CheckState::Fail, "FAILURE")])?;
    rig.drive()?;
    assert_eq!((rig.entry()?.stage, rig.holds()?), (IssueStage::Fix, 0));
    Ok(())
}

const REMOTE: [ProviderKind; 3] = [ProviderKind::Github, ProviderKind::Azure, ProviderKind::Forgejo];

impl Rig {
    fn queued(provider: ProviderKind) -> Result<Self> {
        let mut rig = Self::new(provider)?;
        rig.cfg.remote.trusted_authors = vec!["example-maintainer".into()];
        rig.cfg.remote.required_checks = vec!["test".into()];
        rig.store.queue_upsert(&sample_entry(1, IssueStage::Queued))?;
        Ok(rig)
    }

    fn pr_by(&self, author: Option<&str>, own_login: bool) -> Result<u64> {
        let pr = self
            .host
            .create_pr("Add a gadget", "Fixes #1", "drover/issue-1", "staging")?;
        self.host.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&pr.number) {
                pr.author = author.map(Into::into);
                pr.own_login = own_login;
            }
        })?;
        Ok(pr.number)
    }

    fn lanes(&self) -> Result<Vec<String>> {
        self.lanes.with_state(|s| s.lanes.keys().cloned().collect())
    }
}

#[test]
fn bug_359_a_strangers_pr_on_the_issue_branch_is_not_adopted_and_the_owner_reads_why() -> Result<()> {
    for provider in REMOTE {
        let mut rig = Rig::queued(provider)?;
        let pr = rig.pr_by(Some("example-stranger"), false)?;
        rig.drive()?;
        rig.drive()?;
        let entry = rig.entry()?;
        assert_eq!(
            (entry.pr_number, entry.stage),
            (None, IssueStage::Queued),
            "{provider:?}"
        );
        assert!(rig.lanes()?.is_empty(), "{:?}", rig.lanes()?);
        let waiting = rig.waiting()?;
        for part in ["`drover/issue-1`", "`example-stranger`", "drover trust add demo"] {
            assert!(waiting.contains(part), "no {part} in {waiting}");
        }
        assert_eq!(rig.holds()?, 1, "said once, not at every drive");

        rig.cfg.remote.trusted_authors.push("example-stranger".into());
        rig.drive()?;
        assert_eq!(rig.entry()?.pr_number, Some(pr), "{provider:?}");
    }
    Ok(())
}

#[test]
fn bug_359_a_pr_from_drovers_own_login_is_picked_up_after_a_restart() -> Result<()> {
    for provider in REMOTE {
        let rig = Rig::queued(provider)?;
        let pr = rig.pr_by(Some("example-bot"), true)?;
        rig.drive()?;
        assert_eq!((rig.entry()?.pr_number, rig.holds()?), (Some(pr), 0), "{provider:?}");
    }
    Ok(())
}

#[test]
fn bug_359_a_finished_lane_pushes_nothing_to_a_strangers_pr() -> Result<()> {
    let rig = Rig::queued(ProviderKind::Github)?;
    rig.drive()?;
    let lane = rig.entry()?.lane.context("no lane started")?;
    let pr = rig.pr_by(Some("example-stranger"), false)?;
    rig.lanes.finish_lane(&lane, 0, "done")?;
    let told = rig.drive()?;
    let refused = format!("nothing pushed: PR #{pr} by an untrusted author");
    assert!(told.iter().any(|a| a.contains(&refused)), "{told:?}");
    assert!(!told.iter().any(|a| a.contains("Drover push")), "{told:?}");
    assert_eq!(rig.entry()?.pr_number, None);
    Ok(())
}

#[test]
fn bug_359_an_unlisted_or_unnamed_author_is_a_stranger_without_any_allowlist() -> Result<()> {
    for provider in REMOTE {
        for author in [Some("example-stranger"), None] {
            for listed in [false, true] {
                let mut rig = Rig::queued(provider)?;
                if !listed {
                    rig.cfg.remote.trusted_authors.clear();
                }
                rig.pr_by(author, false)?;
                rig.drive()?;
                let case = format!("{provider:?} {author:?} listed: {listed}");
                assert_eq!((rig.entry()?.pr_number, rig.holds()?), (None, 1), "{case}");
                assert!(rig.lanes()?.is_empty(), "{case}");
            }
        }
    }
    Ok(())
}

#[test]
fn bug_359_a_strangers_pr_elsewhere_does_not_stop_a_push_to_the_adopted_branch() -> Result<()> {
    const BRANCH: &str = "feature/trusted";
    let (tmp, seed, work_dir, fixture) = init_git_fixture("adopted-push")?;
    push_change(&seed, "staging", "", "a.txt", "one")?;
    let head = push_change(&seed, BRANCH, "staging", "b.txt", "pr")?;
    let mut rig = Rig::new(ProviderKind::Github)?;
    rig.cfg.clone_url = fixture.clone_url;
    let pr = rig.host.create_pr("Add a gadget", "Fixes #1", BRANCH, "staging")?;
    let strangers = rig.pr_by(Some("example-stranger"), false)?;
    let same_branch = rig.host.create_pr("Mine now", "", BRANCH, "release")?;
    rig.host.with_state(|s| {
        if let Some(pr) = s.prs.get_mut(&same_branch.number) {
            pr.author = Some("example-stranger".into());
        }
        if let Some(pr) = s.prs.get_mut(&pr.number) {
            pr.head_sha.clone_from(&head);
        }
    })?;
    let mut entry = sample_entry(1, IssueStage::Checking);
    entry.pr_number = Some(pr.number);
    entry.head_sha = Some(head);
    entry.workflow.pr_head_branch = Some(BRANCH.into());
    rig.store.queue_upsert(&entry)?;
    rig.report(&[("test", CheckState::Fail, "FAILURE")])?;

    let trees = GitWorktreeManager { work_dir };
    let mut told = rig.drive_in(&trees)?;
    told.extend(rig.drive_in(&trees)?);
    let lane = rig.entry()?.lane.with_context(|| format!("no fix lane: {told:?}"))?;
    let cwd = trees
        .issue_worktree("demo", &rig.cfg, 1)
        .context("the lane has no worktree")?;
    std::fs::write(cwd.join("b.txt"), "fixed")?;
    git(&cwd, &["commit", "-qam", "fix"])?;
    let fixed = git(&cwd, &["rev-parse", "HEAD"])?;
    rig.lanes.finish_lane(&lane, 0, "done")?;
    let told = rig.drive_in(&trees)?;
    assert!(
        !told.iter().any(|a| a.contains("nothing pushed")),
        "{strangers}: {told:?}"
    );
    assert_eq!(git(&tmp.join("origin.git"), &["rev-parse", BRANCH])?, fixed, "{told:?}");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}
