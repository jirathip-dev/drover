use super::*;

const LOST: &str = "on other branches, on tags or in the stash";
const COMMIT: &str = "commit -q --allow-empty -m local";
const SIDE: [&str; 3] = ["checkout -q -b side", COMMIT, "checkout -q -"];
const PART_SIDE: [&str; 3] = [
    "-C deps/part checkout -q -b side",
    "-C deps/part commit -q --allow-empty -m local",
    "-C deps/part checkout -q -",
];

type Made = fn(&Fixture) -> Result<PathBuf>;

fn worktree(f: &Fixture) -> Result<PathBuf> {
    f.checkout("a/loom")
}

fn plush(f: &Fixture) -> Result<PathBuf> {
    f.clone("plush")
}

fn with_part(f: &Fixture, wt: PathBuf) -> Result<PathBuf> {
    let repo = f.dir.with_file_name("");
    sh(&repo, "init -q --bare -b main part.git")?;
    sh(&repo, "clone -q part.git part")?;
    fs::write(repo.join("part/lib"), "part")?;
    for git in ["add lib", "commit -q -m part", "push -q origin HEAD:main"] {
        sh(&repo.join("part"), git)?;
    }
    let from = repo.join("part.git");
    let add = format!(
        "-c protocol.file.allow=always submodule --quiet add {} deps/part",
        from.display()
    );
    for git in [
        &add,
        "commit -q -m part",
        "update-ref refs/remotes/origin/with-part HEAD",
    ] {
        sh(&wt, git)?;
    }
    Ok(wt)
}

fn keeps(why: &str, made: Made, work: &[&str]) -> Result<()> {
    let f = Fixture::new("scratch-work", IssueStage::Merged)?;
    let kept = made(&f)?;
    work.iter().try_for_each(|git| sh(&kept, git).map(drop))?;
    let target = f.built("target", 4096)?;
    f.age()?;
    assert_eq!(f.removed(&[], false)?, Vec::<String>::new(), "{why}");
    let (finished, rep) = f.scan()?;
    let held: Vec<_> = rep.held.iter().map(|held| held.target.clone()).collect();
    assert_eq!(held, [relative(&f.cfg.work_dir, &kept)]);
    assert!(rep.held.iter().all(|held| held.why.contains(why)), "{:?}", rep.held);
    let said = f.evict(None)?;
    assert!(matches!(&said, Verdict::Held(said) if said.contains(why)), "{said:?}");
    let outputs: Vec<_> = finished.into_iter().map(|c| c.kind).collect();
    assert_eq!(outputs, [Eviction::Scratch(Some(target.clone()))]);
    assert_eq!(f.evict(Some(target.clone()))?, Verdict::Removed);
    assert!(kept.exists() && !target.exists(), "{why}");
    Ok(())
}

#[test]
fn work_in_a_linked_worktree_keeps_a_finished_folder_and_is_reported() -> Result<()> {
    keeps("uncommitted changes", worktree, &["rm -q README.md"])?;
    keeps("1 commit(s) not on origin", worktree, &[COMMIT])
}

#[test]
fn work_anywhere_in_a_clone_keeps_a_finished_folder_and_is_reported() -> Result<()> {
    keeps(LOST, plush, &SIDE)?;
    keeps(LOST, plush, &["rm -q README.md", "stash"])?;
    let tag = ["tag checkpoint side", "branch -q -D side"];
    keeps(
        "1 commit(s) on other branches, on tags",
        plush,
        &[&SIDE[..], &tag].concat(),
    )
}

#[test]
fn a_repository_without_an_origin_keeps_a_finished_folder_and_is_reported() -> Result<()> {
    let made: Made = |f| sh(&f.dir, "init -q new").map(|_| f.dir.join("new"));
    keeps("no `origin` remote", made, &[COMMIT])?;
    let bare: Made = |f| sh(&f.dir, "init -q --bare mirror.git").map(|_| f.dir.join("mirror.git"));
    keeps("a bare repository", bare, &[])
}

#[test]
fn work_in_a_submodule_keeps_a_finished_folder_and_is_reported() -> Result<()> {
    let clone: Made = |f| with_part(f, plush(f)?);
    keeps(LOST, clone, &["-C deps/part rm -q lib", "-C deps/part stash"])?;
    keeps(LOST, clone, &PART_SIDE)?;
    let gone = ["rm -q -f deps/part", "reset -q --hard HEAD~1"];
    keeps(LOST, clone, &[&PART_SIDE[..], &gone].concat())
}

#[test]
fn a_linked_worktree_with_work_in_a_submodule_or_no_sure_registration_stays() -> Result<()> {
    keeps(LOST, |f| with_part(f, worktree(f)?), &PART_SIDE)?;
    keeps("worktree locked or unreadable", worktree, &["worktree lock ."])?;
    let moved: Made = |f| {
        let to = f.dir.join("moved");
        fs::rename(worktree(f)?, &to)?;
        Ok(to)
    };
    keeps("unverified worktree registration", moved, &[])
}

#[test]
fn published_checkouts_go_and_their_own_repositories_forget_them() -> Result<()> {
    let f = Fixture::new("scratch-published", IssueStage::Merged)?;
    let bare = f.dir.with_file_name("repo.git");
    let loose = sh(&bare, "commit-tree origin/staging^{tree} -m loose")?;
    sh(&bare, &format!("tag kept {loose}"))?;
    with_part(&f, plush(&f)?)?;
    managed_worktree(&f.cfg.work_dir, "other", "issue-1")?;
    let other = f.cfg.work_dir.join("other/repo.git");
    let add = format!("worktree add -q --detach {}/other origin/staging", f.dir.display());
    sh(&other, &add)?;
    f.age()?;
    assert_eq!(f.evict(None)?, Verdict::Removed);
    fs::create_dir(&f.dir)?;
    sh(&other, &add).map(drop)
}

#[test]
fn build_output_with_a_checkout_in_it_goes_only_without_work() -> Result<()> {
    for (stage, name) in [(IssueStage::Fix, "target/try"), (IssueStage::Merged, "target/tmp/try")] {
        let f = Fixture::new("scratch-nested", stage)?;
        let target = f.built("target", 4096)?;
        fs::create_dir(target.join("tmp"))?;
        let wt = f.clone(name)?;
        for work in ["rm -q README.md", COMMIT] {
            sh(&wt, work)?;
            f.age()?;
            assert_eq!(f.removed(&[], true)?, Vec::<String>::new());
            assert!(matches!(f.evict(Some(target.clone()))?, Verdict::Held(why) if why.ends_with(name)));
            sh(&wt, "reset -q --hard origin/staging")?;
        }
        f.age()?;
        assert_eq!(f.evict(Some(target))?, Verdict::Removed);
    }
    Ok(())
}

#[test]
fn repositories_of_tests_are_not_work_in_cargos_own_folder_only() -> Result<()> {
    let f = Fixture::new("scratch-fixtures", IssueStage::Fix)?;
    let target = f.built("target", 4096)?;
    for (dir, goes) in [("try", false), ("tmp", true)] {
        let dir = target.join(dir);
        fs::create_dir(&dir)?;
        sh(&dir, "init -q --bare origin.git")?;
        sh(&dir, "clone -q origin.git seed")?;
        sh(&dir.join("seed"), COMMIT)?;
        f.age()?;
        assert_eq!(f.evict(Some(target.clone()))? == Verdict::Removed, goes);
        if !goes {
            fs::remove_dir_all(&dir)?;
        }
    }
    Ok(())
}
