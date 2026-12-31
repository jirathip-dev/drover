use super::*;
use crate::scratch::ScratchDir;
use crate::test_support::{commit_in, git, init_pr_fixture, plant_marker, push_change};
use crate::worktree::ensure_bare;
use drover_store::test_support::cloud_run;

struct Rig {
    tmp: ScratchDir,
    seed: PathBuf,
    work: PathBuf,
    cfg: RepoConfig,
    head: String,
    checkout: PathBuf,
    run: CloudRun,
}

impl Rig {
    fn new(tag: &str) -> Result<Self> {
        let (tmp, seed, work, cfg) = init_pr_fixture(&format!("run-folder-{tag}"))?;
        let clone = clone_dir(&work, "demo");
        let [upstream, head] = ["staging", "issue-1"].map(|branch| git(&seed, &["rev-parse", branch]));
        let (upstream, head) = (upstream?, head?);
        let mut run = cloud_run("demo", 1);
        (run.folder, run.local_branch) = names(&clone, &run.id);
        (run.from, run.upstream) = (head.clone(), upstream);
        let checkout = clone.with_file_name("issue-1");
        Ok(Self {
            tmp,
            seed,
            work,
            cfg,
            head,
            checkout,
            run,
        })
    }

    fn clone(&self) -> PathBuf {
        clone_dir(&self.work, "demo")
    }

    fn check_out(&self, commit: &str) -> Result<()> {
        let at = self.checkout.to_string_lossy();
        git(&self.clone(), &["worktree", "add", "-q", "-B", "issue-1", &at, commit]).map(drop)
    }

    fn start(&self) -> Result<(PathBuf, String)> {
        let start = Start {
            issue: 1,
            branch: "issue-1",
            head: &self.head,
        };
        start.check(&self.work, "demo", &self.cfg)
    }

    fn with<T>(&self, act: impl FnOnce(RunFolder<'_>) -> Result<T>) -> Result<T> {
        let clone = self.clone();
        act(RunFolder {
            git: FixGit {
                cfg: &self.cfg,
                clone: &clone,
            },
            run: &self.run,
        })
    }

    fn made(tag: &str) -> Result<Self> {
        let rig = Self::new(tag)?;
        rig.with(|folder| folder.unused().and_then(|()| folder.make()))?;
        Ok(rig)
    }

    fn commit(&self, file: &str) -> Result<String> {
        commit_in(&self.run.folder, file, file)
    }

    fn done(tag: &str) -> Result<(Self, String)> {
        let rig = Self::made(tag)?;
        let tip = rig.commit("done")?;
        rig.pin(&[])?;
        Ok((rig, tip))
    }

    fn pin(&self, named: &[&str]) -> Result<Vec<String>> {
        Ok(self.with(|folder| folder.pin(named))?.1)
    }

    fn tip(&self) -> Result<Option<String>> {
        Ok(self.with(|folder| folder.pin(&[]))?.0)
    }

    fn left(&self) -> Result<String> {
        let all = "for-each-ref --format=%(refname) refs/heads/drover-cloud refs/drover";
        git(&self.clone(), &all.split(' ').collect::<Vec<_>>())
    }

    fn tidy(&self, tip: &str, lanes: &[LaneInfo]) -> String {
        let kept = self.with(|folder| folder.tidy(Some(tip), lanes));
        kept.err().map_or_default(|why| format!("{why:#}"))
    }
}

fn spoil(at: &Path, case: &str) -> Result<()> {
    match case {
        "commit" => drop(git(at, &["commit", "-q", "--allow-empty", "-m", "mine"])?),
        "detached" => drop(git(at, &["checkout", "-q", "--detach"])?),
        "edits" => std::fs::write(at.join("file"), "half")?,
        "operation" => {
            let admin = PathBuf::from(git(at, &["rev-parse", "--absolute-git-dir"])?);
            plant_marker(&admin, "sequencer", &git(at, &["rev-parse", "HEAD"])?)?;
        }
        "broken" => std::fs::remove_file(at.join(".git"))?,
        "hidden" => {
            git(at, &["config", "status.showUntrackedFiles", "no"])?;
            std::fs::write(at.join("draft"), "mine")?;
        }
        flag => {
            git(at, &["update-index", flag, "file"])?;
            spoil(at, "edits")?;
        }
    }
    Ok(())
}

#[test]
fn a_start_is_exact_only_if_nothing_here_is_newer_than_the_pr() -> Result<()> {
    let clean = Rig::new("exact")?;
    assert_eq!(clean.start()?.1, clean.run.upstream, "without a checkout");
    clean.check_out(&clean.run.upstream)?;
    clean.start().context("an older checkout is no reason to stay")?;
    let clone = clean.clone();
    git(&clone, &["worktree", "remove", &clean.checkout.to_string_lossy()])?;
    git(&clone, &["branch", "-q", "-D", "issue-1"])?;
    git(&clone, &["branch", "-q", "issue-1/more", &clean.run.upstream])?;
    clean.start().context("a longer name is another branch")?;
    Ok(())
}

fn a_start_with_something_newer_here_is_refused(case: &str, told: &str) -> Result<()> {
    let mut rig = Rig::new(&format!("exact-{}", case.replace(' ', "-")))?;
    rig.check_out(&rig.head)?;
    let (at, away) = (rig.checkout.clone(), rig.tmp.join("away"));
    match case {
        "fetch" => std::fs::rename(rig.tmp.join("origin.git"), away)?,
        "no clone" => std::fs::rename(rig.clone(), away)?,
        "moved" => drop(push_change(&rig.seed, "issue-1", &rig.head, "other", "theirs")?),
        "forbidden" => rig.cfg.integration = "issue-1".into(),
        "branch alone" => {
            spoil(&at, "commit")?;
            git(&rig.clone(), &["worktree", "remove", &at.to_string_lossy()])?;
        }
        "detached" => spoil(&at, case).and_then(|()| spoil(&at, "commit"))?,
        "ignored" => {
            std::fs::write(&away, "draft")?;
            git(&at, &["config", "core.excludesFile", &away.to_string_lossy()])?;
            spoil(&at, "hidden")?;
        }
        _ => spoil(&at, case)?,
    }
    let why = rig.start().err().with_context(|| format!("{case} started"))?;
    assert!(format!("{why:#}").contains(told), "{case}: {why:#}");
    Ok(())
}

#[test]
fn a_name_that_is_in_use_is_never_used_again() -> Result<()> {
    for case in ["folder", "branch", "ref"] {
        let rig = Rig::new(&format!("taken-{case}"))?;
        rig.with(|folder| folder.unused())?;
        let (clone, head) = (rig.clone(), &rig.head);
        match case {
            "folder" => std::fs::create_dir(&rig.run.folder)?,
            "branch" => drop(git(&clone, &["branch", &rig.run.local_branch, head])?),
            _ => drop(git(&clone, &["update-ref", &upstream_ref(&rig.run.id), head])?),
        }
        let why = rig.with(|folder| folder.unused()).err().context(case)?;
        assert!(why.to_string().contains("exists already"), "{why:#}");
        assert!(rig.with(|folder| folder.make()).is_err() || case == "folder", "{case}");
    }
    Ok(())
}

#[test]
fn the_folder_is_at_the_pr_on_its_own_branch_and_holds_what_is_sent() -> Result<()> {
    let mut rig = Rig::made("made")?;
    rig.run.seen = true;
    let why = rig.tidy(&rig.head, &[]);
    assert!(why.contains("no ref that keeps it"), "a lane used it: {why}");
    rig.run.seen = false;
    assert_eq!(rig.tip()?.as_ref(), Some(&rig.head));
    let branch = git(&rig.run.folder, &["branch", "--show-current"])?;
    assert_eq!(branch, rig.run.local_branch);
    push_change(&rig.seed, "staging", "staging", "file", "newer")?;
    ensure_bare(&rig.work, "demo", &rig.cfg)?;
    let upstream = git(&rig.clone(), &["rev-parse", &upstream_ref(&rig.run.id)])?;
    assert_eq!(upstream, rig.run.upstream);
    assert!(!rig.checkout.exists());
    assert_eq!(rig.tidy(&rig.head, &[]), "");
    let pin = format!("refs/drover/cloud/{}/pin/{}", rig.run.id, rig.head);
    assert_eq!((rig.left()?, rig.run.folder.exists()), (pin, false));
    assert_eq!(rig.tip()?, None);
    assert_eq!(rig.tidy(&rig.head, &[]), "", "a second time has nothing to do");
    Ok(())
}

#[test]
fn every_known_tip_is_pinned_and_a_pin_never_moves_or_goes() -> Result<()> {
    let mut rig = Rig::made("pins")?;
    let head = rig.commit("done")?;
    let later = rig.commit("later")?;
    let kept = push_change(&rig.seed, "side", "staging", "kept", "kept")?;
    git(&rig.clone(), &["fetch", "-q", "origin", "side:refs/shed-cloud/kept"])?;
    let nowhere = "1".repeat(40);
    let named = [&*head, "refs/shed-cloud/kept", &*nowhere, "refs/shed-cloud/none"];
    rig.run.pins = rig.pin(&named)?;
    let name = |commit: &str| format!("refs/drover/cloud/{}/pin/{commit}", rig.run.id);
    let mut all = [name(&head), name(&kept), name(&later)];
    all.sort();
    assert_eq!(rig.run.pins, all);
    assert_eq!(rig.pin(&named)?, rig.run.pins, "again");
    let known = std::mem::take(&mut rig.run.pins);
    assert_eq!(rig.pin(&[])?, known, "neither silence nor a missing save drops one");
    rig.run.pins = known;

    git(&rig.clone(), &["update-ref", &name(&later), &head])?;
    assert!(rig.pin(&[]).is_err(), "it holds another commit");
    git(&rig.clone(), &["update-ref", &name(&later), &later])?;
    assert_eq!(rig.tidy(&later, &[]), "");
    let left = rig.left()?;
    assert!(rig.run.pins.iter().all(|pin| left.contains(pin)), "{left}");
    assert!(!left.contains("refs/heads/") && !left.contains("/from"), "{left}");
    Ok(())
}

fn a_folder_that_is_not_as_noted_stays(case: &str, told: &str) -> Result<()> {
    let (rig, mut tip) = Rig::done(&format!("stays-{}", case.replace(' ', "-")))?;
    let at = rig.run.folder.clone();
    let mut lanes = Vec::new();
    match case {
        "no pin" => tip = rig.commit("later")?,
        "lane" => lanes.push(LaneInfo {
            name: "editor".into(),
            state: "running".into(),
            cwd: at.join("sub").display().to_string(),
            ..LaneInfo::default()
        }),
        _ => spoil(&at, case)?,
    }
    let why = rig.tidy(&tip, &lanes);
    assert!(why.contains(told), "{case}: {why}");
    let has_branch = rig.left()?.contains(&rig.run.local_branch);
    assert!(at.join("done").exists() && has_branch, "{case}");
    Ok(())
}

#[test]
fn a_folder_that_is_gone_or_broken_holds_up_no_pin() -> Result<()> {
    for gone in [true, false] {
        let rig = Rig::made(&format!("no-tip-{gone}"))?;
        let tip = rig.commit("done")?;
        if gone {
            std::fs::remove_dir_all(&rig.run.folder)?;
        } else {
            std::fs::remove_file(rig.run.folder.join(".git"))?;
        }
        assert_eq!((rig.tip()?, rig.pin(&[&tip])?.len()), (None, 1), "{gone}");
        let told = rig.with(|folder| folder.tidy(None, &[])).err().context("tidied")?;
        assert!(told.to_string().contains("nothing tells"), "{told:#}");
    }
    Ok(())
}

fn a_branch_that_moved_or_is_checked_out_somewhere_else_stays(case: &str) -> Result<()> {
    let (rig, tip) = Rig::done(&format!("elsewhere-{}", case.replace(' ', "-")))?;
    let (clone, name, other) = (rig.clone(), &*rig.run.local_branch, rig.tmp.join("other"));
    let (from, to) = (rig.run.folder.to_string_lossy(), other.to_string_lossy());
    if case == "folder moved" {
        git(&clone, &["worktree", "move", &from, &to])?;
    } else {
        git(&clone, &["worktree", "remove", &from])?;
    }
    match case {
        "moved" => drop(git(&clone, &["branch", "-f", name, &rig.head])?),
        "checked out" => drop(git(&clone, &["worktree", "add", "-q", &to, name])?),
        _ => {}
    }
    let (why, moved) = (rig.tidy(&tip, &[]), case == "moved");
    let told = ["is checked out in", "can not be removed at"][usize::from(moved)];
    assert!(why.contains(told), "{case}: {why}");
    let stays = if moved { &rig.head } else { &tip };
    assert_eq!(&git(&clone, &["rev-parse", name])?, stays);
    if moved {
        git(&clone, &["branch", "-f", name, &tip])?;
    } else {
        assert_eq!(git(&other, &["rev-parse", "HEAD"])?, tip);
        git(&clone, &["worktree", "remove", &to])?;
    }
    assert_eq!(rig.tidy(&tip, &[]), "", "{case}");
    assert_eq!(rig.left()?, rig.pin(&[&tip])?.concat());
    Ok(())
}

#[test]
fn a_proposed_text_is_kept_word_for_word() -> Result<()> {
    let rig = Rig::made("text")?;
    let text = "Fixes #1\n\n  two spaces, no last line";
    let name = rig.with(|folder| folder.keep_text(text))?;
    let shown = crate::git::raw(&rig.clone(), &["cat-file", "blob", &name])?;
    assert_eq!(shown, text);
    assert_eq!(rig.with(|folder| folder.keep_text(text))?, name);
    assert!(rig.with(|folder| folder.keep_text("other")).is_err());
    assert_eq!(rig.tidy(&rig.head, &[]), "", "no lane used it, so it needs no pin");
    Ok(())
}

crate::cases! {
    a_start_with_something_newer_here_is_refused {
        fetch: "fetch", "fetch"; moved: "moved", "and not at"; commit: "commit", "commits that the PR lacks";
        branch_alone: "branch alone", "commits that the PR lacks"; detached: "detached", "commits that the PR lacks";
        edits: "edits", "edits that are not committed"; operation: "operation", "not finished";
        broken: "broken", "is broken"; forbidden: "forbidden", "not a branch";
        hidden: "hidden", "edits that are not committed"; ignored: "ignored", "edits that are not committed";
        assume_unchanged: "--assume-unchanged", "told to overlook edits";
        skip_worktree: "--skip-worktree", "told to overlook edits"; no_clone: "no clone", "no clone";
    }
    a_folder_that_is_not_as_noted_stays {
        no_pin: "no pin", "no ref that keeps it"; commit: "commit", "is not at";
        edits: "edits", "edits that are not committed"; detached: "detached", "another branch";
        operation: "operation", "not finished"; lane: "lane", "lane editor works in the folder";
        broken: "broken", "is broken"; hidden: "hidden", "edits that are not committed";
    }
    a_branch_that_moved_or_is_checked_out_somewhere_else_stays {
        moved: "moved"; folder_moved: "folder moved"; checked_out: "checked out";
    }
}
