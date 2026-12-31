use super::{drive_turn, HeadWatch, Seen, Settled};
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::drive::checks::repeat::tests::Rig as Gates;
use crate::drive::checks::{Check, Held, Ran, Watch};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{Failed, HostPr, IssueStage};
use crate::test_support::sample_entry;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use crate::worktree::{Bounds, Checkout};
use anyhow::{Context, Result};
use drover_store::test_support::test_git;
use serde_json::json;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

type Change = fn(&FakeHost, u64) -> Result<()>;

const LOOK: Duration = Duration::from_millis(20);

struct Rig {
    dir: crate::scratch::ScratchDir,
    host: FakeHost,
    pr: HostPr,
}

impl Rig {
    fn new(tag: &str) -> Result<Self> {
        let dir = crate::scratch::ScratchDir::new(&format!("outdated-{tag}"))?;
        let host = FakeHost::new();
        let pr = host.create_pr("PR", "Fixes #7", "drover/issue-7", "staging")?;
        let mut rig = Self { dir, host, pr };
        git(&rig, &["init", "-q", "-b", "drover/issue-7"])?;
        git(&rig, &["commit", "-q", "--allow-empty", "-m", "base"])?;
        git(&rig, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
        std::fs::write(
            rig.dir.join(".git/info/exclude"),
            "ready\nonce\nruns\ngo\ncleaned\nfinished\n",
        )?;
        let head = git(&rig, &["rev-parse", "HEAD"])?;
        edit(&rig.host, rig.pr.number, |pr| pr.head_sha.clone_from(&head))?;
        rig.pr.head_sha = head;
        Ok(rig)
    }

    fn check(&self, command: &str) -> Check {
        Check {
            entry: sample_entry(7, IssueStage::Checking),
            pr: self.pr.number,
            head: self.pr.head_sha.clone(),
            branch: self.pr.head_branch.clone(),
            cwd: self.dir.to_path_buf(),
            body: self.pr.body.clone(),
            refused: Vec::new(),
            command: command.into(),
            overflow: false,
            retry: false,
            runner: crate::check_runner::Runner::default(),
            kept: crate::drive::checks::note::Kept::default(),
        }
    }

    fn run(&self, command: &str, during: Change) -> Result<Ran> {
        let (cfg, store) = (RepoConfig::default(), Store::open_memory()?);
        self.run_check(&self.check(command), &cfg, &store, &self.dir.join("ready"), during)
    }

    fn run_check(&self, check: &Check, cfg: &RepoConfig, store: &Store, ready: &Path, during: Change) -> Result<Ran> {
        self.run_looking(LOOK, check, (cfg, store), ready, during)
    }

    fn run_looking(
        &self,
        every: Duration,
        check: &Check,
        (cfg, store): (&RepoConfig, &Store),
        ready: &Path,
        during: Change,
    ) -> Result<Ran> {
        store.queue_upsert(&check.entry)?;
        let head = HeadWatch::start(Arc::new(self.host.clone()), check, every)?;
        let watch = Watch {
            slot: None,
            stop: &|| false,
            outdated: Some(&head),
        };
        let trees = GitWorktreeManager {
            work_dir: self.dir.to_path_buf(),
        };
        std::thread::scope(|scope| {
            let change = scope.spawn(move || {
                let seen = || Ok::<_, anyhow::Error>(ready.exists().then_some(()));
                crate::lockfile::wait_within(Duration::from_secs(30), seen)?.context("the command never started")?;
                during(&self.host, self.pr.number)
            });
            let wait = Duration::ZERO;
            let ran = check.run(cfg, StoreAccess::Direct(store), &trees, "test", wait, &watch);
            change.join().map_err(|_| anyhow::anyhow!("the change panicked"))??;
            ran
        })
    }

    fn has(&self, file: &str) -> bool {
        self.dir.join(file).exists()
    }
}

const UNTIL_TERM: &str =
    "sh -c 'trap \"echo >cleaned; exit 130\" TERM; echo >ready; while :; do sleep 0.1; done' && echo";
const A_WHILE: &str = "echo >ready; sleep 1; echo >finished";

fn edit(host: &FakeHost, number: u64, change: impl FnOnce(&mut HostPr)) -> Result<()> {
    host.with_state(|s| s.prs.get_mut(&number).map(change))?
        .context("no PR")
}

#[test]
fn a_new_head_or_text_a_close_or_a_merge_ends_the_command_with_term() -> Result<()> {
    let changes: [(&str, &str, Change); 4] = [
        ("head", "new head", |host, n| {
            edit(host, n, |pr| pr.head_sha = "b".repeat(40))
        }),
        ("closed", "PR closed", |host, n| {
            edit(host, n, |pr| pr.state = "closed".into())
        }),
        ("merged", "PR closed", |host, n| {
            edit(host, n, |pr| pr.state = "merged".into())
        }),
        ("text", "text changed", |host, n| {
            edit(host, n, |pr| pr.body.push_str(", reworded"))
        }),
    ];
    for (tag, reason, change) in changes {
        let rig = Rig::new(tag)?;
        let Ran::Held(Held::Outdated(why)) = rig.run(UNTIL_TERM, change)? else {
            anyhow::bail!("{tag}: the check went on");
        };
        assert!(rig.has("cleaned"), "{tag}: no TERM");
        let seen = rig.host.get_pr(rig.pr.number)?;
        let stale = json!({
            "pr": rig.pr.number, "head_sha": rig.pr.head_sha, "new_head_sha": seen.head_sha, "pr_state": seen.state,
            "reason": reason,
        });
        assert_eq!(rig.check("").stale(&why), stale, "{tag}");
    }
    Ok(())
}

#[test]
fn issue_440_a_new_head_ends_a_repeat_and_the_planning_of_one() -> Result<()> {
    let push: Change = |host, n| edit(host, n, |pr| pr.head_sha = "b".repeat(40));
    let rig = Rig::new("repeat")?;
    let repeat = format!("[ -f once ] || {{ echo >once; exit 1; }}; {UNTIL_TERM}");
    let ran = rig.run(&repeat, push)?;
    assert!(matches!(ran, Ran::Held(Held::Outdated(_))) && rig.has("cleaned"));

    let gates = Gates::new(&[("rust/test", "red")])?;
    let planning = gates.block_the_plan()?;
    let rig = Rig::new("plan")?;
    let mut check = rig.check(&gates.command());
    check.cwd.clone_from(&gates.cwd);
    let ran = rig.run_check(&check, &gates.cfg, &gates.store, &planning, push)?;
    assert!(matches!(ran, Ran::Held(Held::Outdated(_))));
    assert_eq!(gates.log()?, ["here all"]);
    assert_eq!(gates.events("checks-repeat")?.len(), 0);
    Ok(())
}

#[test]
fn issue_512_an_outdated_check_that_a_signal_ends_is_not_repeated() -> Result<()> {
    let killed = "echo x >>runs; echo >ready; while [ ! -e go ]; do sleep 0.02; done; kill -TERM $$";
    let go: Change = |host, n| edit(host, n, |pr| pr.title = "go".into());
    let reworded: Change = |host, n| edit(host, n, |pr| pr.body.push_str(", reworded"));
    for (tag, change, runs) in [("same", go, 2), ("reworded", reworded, 1)] {
        let rig = Rig::new(&format!("signal-{tag}"))?;
        let (cfg, store) = (RepoConfig::default(), Store::open_memory()?);
        let (ready, check) = (rig.dir.join("ready"), rig.check(killed));
        let ran = std::thread::scope(|scope| {
            let freed = scope.spawn(|| {
                let host = &rig.host;
                let seen = || {
                    let now = host.get_pr(rig.pr.number)?;
                    Ok::<_, anyhow::Error>((now.title == "go" || now.body != rig.pr.body).then_some(()))
                };
                crate::lockfile::wait_within(Duration::from_secs(30), seen)?.context("no change")?;
                std::fs::write(rig.dir.join("go"), "").map_err(anyhow::Error::from)
            });
            let ran = rig.run_looking(NEVER, &check, (&cfg, &store), &ready, change);
            freed.join().map_err(|_| anyhow::anyhow!("the change panicked"))??;
            ran
        })?;
        let outdated = matches!(&ran, Ran::Held(Held::Outdated(why)) if why.reason == "text changed");
        assert_eq!(outdated, runs == 1, "{tag}");
        assert_eq!(
            std::fs::read_to_string(rig.dir.join("runs"))?.lines().count(),
            runs,
            "{tag}"
        );
        let repeats = store.recent_events(None, 50)?;
        assert_eq!(
            repeats.iter().filter(|e| e.kind == "checks-repeat").count(),
            runs - 1,
            "{tag}"
        );
    }
    Ok(())
}

#[test]
fn issue_512_a_text_that_only_the_cache_still_has_does_not_end_the_check() -> Result<()> {
    let rig = Rig::new("old-text")?;
    let cached: Change = |host, n| {
        let mut old = host.get_pr(n)?;
        old.body = "the text before Drover changed it".into();
        host.with_state(|s| s.cached_prs.insert(n, old)).map(drop)
    };
    assert!(matches!(rig.run(A_WHILE, cached)?, Ran::Done(_)));
    Ok(())
}

#[test]
fn issue_512_a_text_that_the_cache_does_not_have_yet_ends_the_check() -> Result<()> {
    let rig = Rig::new("hidden-text")?;
    let hidden: Change = |host, n| {
        let old = host.get_pr(n)?;
        host.with_state(|s| {
            s.cached_prs.insert(n, old);
            s.prs.get_mut(&n).map(|pr| pr.body.push_str(", reworded"))
        })?
        .context("no PR")
    };
    let ran = rig.run("echo >ready; sleep 10; echo >finished", hidden)?;
    assert!(matches!(ran, Ran::Held(Held::Outdated(why)) if why.reason == "text changed"));
    assert!(!rig.has("finished"));
    Ok(())
}

#[test]
fn issue_512_a_failed_check_with_a_changed_checkout_or_queue_is_not_repeated_also_with_the_host_down() -> Result<()> {
    let moved = "git switch -qc other";
    for (tag, down, then, asked, runs, reason) in [
        ("up-same", false, "true", false, 2, None),
        ("up-edited", false, "echo >formatted", false, 1, None),
        ("up-moved", false, moved, false, 1, Some("checkout changed")),
        ("down-same", true, "true", false, 2, None),
        ("down-edited", true, "echo >formatted", false, 1, None),
        ("down-moved", true, moved, false, 1, Some("checkout changed")),
        ("down-queue", true, "true", true, 1, Some("queue entry changed")),
    ] {
        let rig = Rig::new(tag)?;
        if down {
            rig.host.with_state(|s| s.fail_get_pr.insert(rig.pr.number))?;
        }
        let (cfg, store) = (RepoConfig::default(), Store::open_memory()?);
        let check = rig.check(&format!("echo x >>runs; echo >ready; {then}; exit 1"));
        if asked {
            store.create_ask(
                &check.entry.repo,
                Some(7),
                "escalate",
                "Go on?",
                &["yes".into()],
                "drover",
            )?;
        }
        let ran = rig.run_check(&check, &cfg, &store, &rig.dir.join("ready"), |_, _| Ok(()))?;
        let stale = match &ran {
            Ran::Held(Held::Outdated(why)) => Some(check.stale(why)),
            _ => None,
        };
        let (head, open) = (!down).then_some((&check.head, "open")).unzip();
        let expected = reason.map(|reason| json!({"pr": check.pr, "head_sha": check.head, "new_head_sha": head, "pr_state": open, "reason": reason}));
        assert_eq!(stale, expected, "{tag}");
        let failed = matches!(&ran, Ran::Done(result) if !result.ok);
        assert_eq!(failed, reason.is_none(), "{tag}");
        let ran = std::fs::read_to_string(rig.dir.join("runs"))?.lines().count();
        assert_eq!(ran, runs, "{tag}");
    }
    Ok(())
}

#[test]
fn a_failing_host_another_pr_or_a_new_title_lets_the_check_finish() -> Result<()> {
    let changes: [(&str, Change); 3] = [
        ("host", |host, n| host.with_state(|s| s.fail_get_pr.insert(n)).map(drop)),
        ("title", |host, n| edit(host, n, |pr| pr.title = "Reworded".into())),
        ("number", |host, n| {
            edit(host, n, |pr| (pr.number, pr.head_sha) = (n + 1, "b".repeat(40)))
        }),
    ];
    for (tag, change) in changes {
        let rig = Rig::new(tag)?;
        assert!(matches!(rig.run(A_WHILE, change)?, Ran::Done(_)), "{tag}: no verdict");
        assert!(rig.has("finished"), "{tag}: ended early");
    }
    Ok(())
}

fn git(rig: &Rig, args: &[&str]) -> Result<String> {
    test_git(&rig.dir, args)
}

#[test]
fn a_verdict_needs_the_checked_commit_and_branch_without_edits_within_the_limit() -> Result<()> {
    let rig = Rig::new("checkout")?;
    std::fs::write(rig.dir.join(".gitattributes"), "a filter=slow\n")?;
    std::fs::write(rig.dir.join("a"), "one\n")?;
    git(&rig, &["init", "-q", "-b", "drover/issue-7"])?;
    git(&rig, &["add", "."])?;
    git(&rig, &["commit", "-qm", "init"])?;
    let mut check = rig.check("");
    check.head = git(&rig, &["rev-parse", "HEAD"])?;
    let trees = GitWorktreeManager {
        work_dir: rig.dir.to_path_buf(),
    };
    let look = |check: &Check, limit: u64| {
        let newer = HeadWatch::start(Arc::new(rig.host.clone()), check, Duration::from_hours(1))?;
        let stop = || newer.changed().is_some();
        check.checked_out(&RepoConfig::default(), &trees, &stop, Duration::from_secs(limit))
    };
    assert_eq!(look(&check, 60)?, Seen::Intact);
    git(&rig, &["checkout", "-q", "-b", "other"])?;
    assert_eq!(look(&check, 60)?, Seen::Moved, "another branch");
    git(&rig, &["checkout", "-q", "drover/issue-7"])?;
    std::fs::write(rig.dir.join("a"), "two\n")?;
    assert_eq!(look(&check, 60)?, Seen::Edited(vec!["a".into()]), "an edit");
    git(
        &rig,
        &["config", "filter.slow.clean", "sleep 15; echo >.git/filtered; cat"],
    )?;
    std::fs::write(rig.dir.join("a"), "six\n")?;
    let err = look(&check, 1).err().context("the look went on")?;
    assert!(crate::process::is_timeout(&err), "{err:#}");
    assert!(!rig.has(".git/filtered"), "the filter went on");
    git(&rig, &["config", "--unset", "filter.slow.clean"])?;
    git(&rig, &["commit", "-qam", "more"])?;
    assert_eq!(look(&check, 60)?, Seen::Moved, "another commit");
    Ok(())
}

struct Trees<F> {
    git: GitWorktreeManager,
    looks: AtomicUsize,
    after_look: F,
}

impl<F: Fn(usize) -> Result<()> + Send + Sync> WorktreeManager for Trees<F> {
    fn prepare(&self, repo: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        self.git.prepare(repo, cfg, issue, branch)
    }
    fn run_checks(&self, cwd: &Path, cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.git.run_checks(cwd, cmd, env)
    }
    fn prepare_job(&self, repo: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        self.git.prepare_job(repo, cfg, job)
    }
    fn checkout_within(&self, cfg: &RepoConfig, cwd: &Path, bounds: &Bounds<'_>) -> Result<Checkout> {
        let seen = self.git.checkout_within(cfg, cwd, bounds)?;
        (self.after_look)(self.looks.fetch_add(1, Ordering::SeqCst) + 1)?;
        Ok(seen)
    }
}

impl Rig {
    fn push(&self) -> Result<()> {
        edit(&self.host, self.pr.number, |pr| pr.head_sha = "b".repeat(40))
    }
}

struct Finished {
    rig: Rig,
    check: Check,
    store: Store,
    lock: PathBuf,
}

impl Finished {
    fn new(tag: &str) -> Result<Self> {
        let rig = Rig::new(tag)?;
        git(&rig, &["init", "-q", "-b", "drover/issue-7"])?;
        git(&rig, &["commit", "-q", "--allow-empty", "-m", "init"])?;
        let head = git(&rig, &["rev-parse", "HEAD"])?;
        edit(&rig.host, rig.pr.number, |pr| pr.head_sha.clone_from(&head))?;
        let (mut check, store) = (rig.check(""), Store::open_memory()?);
        check.head = head;
        store.queue_upsert(&check.entry)?;
        let lock = rig.dir.with_extension("lock");
        Ok(Self {
            rig,
            check,
            store,
            lock,
        })
    }

    fn settle(
        &self,
        every: Duration,
        after_look: impl Fn(usize) -> Result<()> + Send + Sync,
        live: impl FnOnce(&HeadWatch) -> Result<()>,
    ) -> Result<(Option<&'static str>, usize)> {
        self.settle_as(true, every, after_look, live)
    }

    fn settle_as(
        &self,
        ok: bool,
        every: Duration,
        after_look: impl Fn(usize) -> Result<()> + Send + Sync,
        live: impl FnOnce(&HeadWatch) -> Result<()>,
    ) -> Result<(Option<&'static str>, usize)> {
        let Ran::Done(result) = Check::done(&RepoConfig::default(), ok, "", Failed::default(), None, None) else {
            anyhow::bail!("no result");
        };
        let host: Arc<dyn RepoHost> = Arc::new(self.rig.host.clone());
        let newer = HeadWatch::start(Arc::clone(&host), &self.check, every)?;
        let trees = Trees {
            git: GitWorktreeManager {
                work_dir: self.rig.dir.to_path_buf(),
            },
            looks: AtomicUsize::new(0),
            after_look,
        };
        let (cfg, store) = (RepoConfig::default(), StoreAccess::Direct(&self.store));
        let live = || live(&newer).map(|()| (true, host));
        let stale = match self
            .check
            .settle(&result, &cfg, store, &trees, &newer, Some(&self.lock), live)?
        {
            Settled::Fits(..) => None,
            Settled::Stale(why) => Some(why.reason),
        };
        Ok((stale, trees.looks.into_inner()))
    }
}

impl Drop for Finished {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.lock));
    }
}

const NEVER: Duration = Duration::from_hours(1);

#[test]
fn an_edit_while_the_result_waits_for_the_drive_lock_gets_no_verdict() -> Result<()> {
    for (tag, edited) in [("wait-clean", false), ("wait-edit", true)] {
        let done = Finished::new(tag)?;
        let newer = HeadWatch::start(Arc::new(done.rig.host.clone()), &done.check, NEVER)?;
        let trees = GitWorktreeManager {
            work_dir: done.rig.dir.to_path_buf(),
        };
        let held = crate::lockfile::acquire(&done.lock, crate::lockfile::Mode::Exclusive)?;
        let (held, looks) = (Cell::new(Some(held)), Cell::new(0));
        let look = || {
            looks.set(looks.get() + 1);
            let stop = || newer.changed().is_some();
            let seen = done.check.checked_out(&RepoConfig::default(), &trees, &stop, NEVER)?;
            Ok(seen.blocks(false))
        };
        let edit_and_free_the_lock = || {
            if edited {
                drop(std::fs::write(done.rig.dir.join("edit"), "x"));
            }
            drop(held.take());
            false
        };
        let (blocked, turn) = drive_turn(Some(&done.lock), &edit_and_free_the_lock, look)?;
        let edits = edited.then(|| vec!["edit".to_string()]);
        assert_eq!((blocked, turn.is_some(), looks.get()), (edits, !edited, 2), "{tag}");
    }
    let done = Finished::new("edit")?;
    std::fs::write(done.rig.dir.join("edit"), "x")?;
    let ended = done.settle(NEVER, |_| Ok(()), |_| Ok(()))?;
    assert_eq!(ended, (Some("checkout changed"), 1));
    Ok(())
}

#[test]
fn issue_589_only_a_failure_counts_with_edits_and_neither_does_on_another_branch_or_commit() -> Result<()> {
    let settled = |done: &Finished, ok| Ok::<_, anyhow::Error>(done.settle_as(ok, NEVER, |_| Ok(()), |_| Ok(()))?.0);
    let changed = Some("checkout changed");
    for (tag, args, failed) in [
        ("edit", None, None),
        ("branch", Some(["switch", "-qc", "other"].as_slice()), changed),
        (
            "commit",
            Some(["commit", "-qm", "by hand", "--allow-empty"].as_slice()),
            changed,
        ),
    ] {
        let done = Finished::new(&format!("failed-{tag}"))?;
        std::fs::write(done.rig.dir.join("edit"), "x")?;
        args.map(|args| git(&done.rig, args)).transpose()?;
        assert_eq!(
            (settled(&done, true)?, settled(&done, false)?),
            (changed, failed),
            "{tag}"
        );
    }
    let pushed = Finished::new("failed-push")?;
    std::fs::write(pushed.rig.dir.join("edit"), "x")?;
    pushed.rig.push()?;
    assert_eq!(settled(&pushed, false)?, Some("new head"));
    Ok(())
}

#[test]
fn a_change_seen_while_the_result_waits_for_the_drive_lock_ends_the_wait() -> Result<()> {
    let done = Finished::new("wait-push")?;
    let held = crate::lockfile::acquire(&done.lock, crate::lockfile::Mode::Exclusive)?;
    let no_lookup = |_: &HeadWatch| anyhow::bail!("the host was asked after the change was seen");
    let rig = &done.rig;
    let ended = done.settle(LOOK, |_| rig.push(), no_lookup)?;
    assert_eq!(ended, (Some("new head"), 1));
    drop(held);
    Ok(())
}

#[test]
fn a_change_already_seen_counts_more_than_a_host_that_fails_after_it() -> Result<()> {
    let done = Finished::new("seen-then-down")?;
    let down = |newer: &HeadWatch| {
        done.rig.push()?;
        let seen = || Ok::<_, anyhow::Error>(newer.changed().map(drop));
        crate::lockfile::wait_within(Duration::from_secs(20), seen)?.context("the push was not seen")?;
        anyhow::bail!("host unavailable")
    };
    let ended = done.settle(LOOK, |_| Ok(()), down)?;
    assert_eq!(ended, (Some("new head"), 1));
    let alone = Finished::new("down")?.settle(NEVER, |_| Ok(()), |_| anyhow::bail!("host unavailable"));
    assert!(alone.is_err(), "a failing host gave a verdict");
    Ok(())
}

#[test]
fn a_cached_pr_does_not_hide_a_push_from_the_last_comparison() -> Result<()> {
    let done = Finished::new("cached")?;
    let settle = || done.settle(NEVER, |_| Ok(()), |_| Ok(()));
    assert_eq!(settle()?, (None, 1));
    let number = done.rig.pr.number;
    let before = done.rig.host.get_pr(number)?;
    done.rig.host.with_state(|s| s.cached_prs.insert(number, before))?;
    done.rig.push()?;
    assert_eq!(done.rig.host.get_pr(number)?.head_sha, done.check.head);
    assert_eq!(settle()?, (Some("new head"), 1));
    Ok(())
}

#[test]
fn issue_529_a_result_that_can_not_be_saved_leaves_an_event_with_the_reason() -> Result<()> {
    let rig = Rig::new("unsaved")?;
    let (cfg, store) = (RepoConfig::default(), Store::open_memory()?);
    let mut check = rig.check("echo >ready");
    check.entry.pr_number = Some(rig.pr.number);
    store.queue_upsert(&check.entry)?;
    let Ran::Done(result) = rig.run_check(&check, &cfg, &store, &rig.dir.join("ready"), |_, _| Ok(()))? else {
        anyhow::bail!("no result");
    };
    let mut parked = check.entry.clone();
    parked.stage = IssueStage::Parked;
    store.queue_upsert(&parked)?;
    let expected = crate::db::ExpectedPrState::from_entry(&check.entry);
    let mut report = crate::drive::DriveReport::default();
    let access = StoreAccess::Direct(&store);
    check.publish(
        *result,
        &cfg,
        access,
        &rig.host,
        &expected,
        "test",
        &mut Vec::new(),
        &mut report,
    )?;
    let told = |kind: &str| -> Result<Vec<_>> {
        let all = store.recent_events(None, 50)?.into_iter();
        Ok(all.filter(|e| e.kind == kind).map(|e| e.data).collect())
    };
    let unsaved = json!({"pr": rig.pr.number, "head_sha": rig.pr.head_sha, "reason": "issue is parked"});
    assert_eq!(told("checks-unsaved")?, [unsaved]);
    assert_eq!(told("checks-pass")?.len(), 0);
    assert!(report.actions.iter().any(|a| a.contains("not saved")), "{report:?}");
    Ok(())
}
