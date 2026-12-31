use super::*;
use crate::config::Config;
use crate::db::{Store, StoreAccess};
use crate::disk::merged::{reclaim, Cleared, Room};
use crate::disk::recheck;
use crate::disk::report::HousekeepReport;
use crate::model::IssueStage;
use crate::scratch::ScratchDir;
use crate::test_support::disk::{disk_fixture, fake_now, managed_worktree, set_tree_mtime};
use crate::test_support::git as run_git;
use anyhow::anyhow;
use drover_lanes::test_support::lane_spec;
use std::fs::File;
use std::process::{Command, Stdio};

mod work;

const DIR: &str = "demo/scratch-issue-7";

struct Fixture {
    _tmp: ScratchDir,
    cfg: Config,
    store: Store,
    dir: PathBuf,
}

impl Fixture {
    fn new(name: &str, stage: IssueStage) -> Result<Self> {
        let tmp = ScratchDir::new(name)?;
        let cfg = disk_fixture(&tmp);
        let store = Store::open_memory()?;
        store.queue_add("demo", 7, None, None, "test")?;
        let mut row = store.queue_get("demo", 7)?.ok_or_else(|| anyhow!("row"))?;
        row.stage = stage;
        store.queue_upsert(&row)?;
        let mut spec = lane_spec("drv-demo-7-impl", "impl", "claude");
        spec.cwd = managed_worktree(&cfg.work_dir, "demo", "issue-7")?;
        give(&mut spec)?;
        let dir = PathBuf::from(spec.env.get(ENV).ok_or_else(|| anyhow!("no scratch folder"))?);
        Ok(Self {
            _tmp: tmp,
            cfg,
            store,
            dir,
        })
    }

    fn checkout(&self, name: &str) -> Result<PathBuf> {
        let path = self.dir.join(name);
        let add = format!("worktree add --detach {} origin/staging", path.display());
        sh(&self.dir.with_file_name("repo.git"), &add)?;
        Ok(path)
    }

    fn clone(&self, name: &str) -> Result<PathBuf> {
        sh(&self.dir, &format!("clone -q -b staging ../repo.git {name}"))?;
        Ok(self.dir.join(name))
    }

    fn built(&self, name: &str, bytes: usize) -> Result<PathBuf> {
        let target = self.dir.join(name);
        fs::create_dir_all(target.join("debug/deps"))?;
        fs::write(target.join(TAG), SIGNATURE)?;
        fs::write(target.join("debug/.cargo-lock"), "")?;
        fs::write(target.join("debug/deps/libapp.rlib"), vec![0_u8; bytes])?;
        Ok(target)
    }

    fn age(&self) -> Result<()> {
        set_tree_mtime(&self.dir, fake_now())
    }

    fn pass(&self, live: &[PathBuf], low: bool) -> Result<Vec<Cleared>> {
        let db = StoreAccess::Direct(&self.store);
        let lanes = || Some(live.to_vec());
        let wanted = |room| low || room == Room::Merged;
        let evict = |c: &Candidate, trash: &mut Trash| recheck::evict(&self.cfg, db, lanes, c, trash).map(Some);
        reclaim(&self.cfg, db, lanes, wanted, evict, |_| Ok(()))
    }

    fn removed(&self, live: &[PathBuf], low: bool) -> Result<Vec<String>> {
        let done = self.pass(live, low)?.into_iter();
        Ok(done.flat_map(|done| done.removed).collect())
    }

    fn evict(&self, output: Option<PathBuf>) -> Result<Verdict> {
        let db = StoreAccess::Direct(&self.store);
        let mut trash = Trash::new(&self.cfg.work_dir);
        let candidate = candidate(&self.dir, output);
        recheck::evict(&self.cfg, db, || Some(vec![]), &candidate, &mut trash)
    }

    fn scan(&self) -> Result<(Vec<Candidate>, HousekeepReport)> {
        let inventory = Inventory::load(&self.cfg, StoreAccess::Direct(&self.store), vec![])?;
        let mut rep = HousekeepReport::default();
        let mut sweep = Sweep {
            root: &self.cfg.work_dir,
            budget: 1,
            now: fake_now(),
            evict: &mut |_, _| Vec::new(),
            rep: &mut rep,
        };
        let found = scan(&inventory, &mut sweep);
        Ok((found.finished, rep))
    }
}

#[test]
fn a_lane_in_a_managed_checkout_gets_one_folder_and_is_told_to_use_it() -> Result<()> {
    let f = Fixture::new("scratch-give", IssueStage::Impl)?;
    assert_eq!(f.dir, f.cfg.work_dir.join(DIR));
    fs::write(f.dir.join("kept"), "from an earlier lane")?;
    let mut spec = lane_spec("drv-demo-7-fix", "fix", "claude");
    spec.cwd = f.dir.with_file_name("issue-7");
    give(&mut spec)?;
    assert_eq!(spec.env.get(ENV).map(PathBuf::from), Some(f.dir.clone()));
    assert!(spec.prompt.starts_with("go\n"), "{}", spec.prompt);
    assert!(spec.prompt.contains("CARGO_TARGET_DIR=\"$DROVER_SCRATCH/target\""));
    assert!(!spec.prompt.contains("TMPDIR"), "a folder Drover does not count");
    assert!(f.dir.join("kept").is_file());

    spec.cwd = managed_worktree(&f.cfg.work_dir, "demo", "job-nightly")?;
    give(&mut spec)?;
    assert_eq!(
        spec.env.get(ENV).map(PathBuf::from),
        Some(f.dir.with_file_name("scratch-job-nightly"))
    );

    let mut elsewhere = lane_spec("other", "impl", "claude");
    elsewhere.cwd = f.dir.with_file_name("notes");
    give(&mut elsewhere)?;
    assert!(elsewhere.env.is_empty());
    assert_eq!(elsewhere.prompt, "go", "a lane without the folder is not told about it");

    fs::remove_dir_all(&f.dir)?;
    std::os::unix::fs::symlink(&f.cfg.work_dir, &f.dir)?;
    spec.cwd = f.dir.with_file_name("issue-7");
    assert!(give(&mut spec).is_err(), "a link is not used");
    Ok(())
}

#[test]
fn the_folder_goes_once_its_issue_has_ended_and_only_then() -> Result<()> {
    for stage in [IssueStage::Merged, IssueStage::Closed, IssueStage::Fix] {
        let f = Fixture::new("scratch-ended", stage)?;
        let checkout = f.checkout("loom")?;
        f.clone("plush")?;
        f.built("target", 4096)?;
        f.built("loom/target", 4096)?;
        fs::write(f.dir.join("notes.txt"), "loose")?;
        f.age()?;
        let removed = f.removed(&[], false)?;
        if stage.is_terminal() {
            assert_eq!(removed, [DIR], "{stage:?}");
            assert!(!f.dir.exists());
            let left = run_git(&f.dir.with_file_name("repo.git"), &["worktree", "list"])?;
            assert!(!left.contains("loom"), "{left}");
        } else {
            assert_eq!(removed, Vec::<String>::new());
            assert!(checkout.exists());
        }
    }
    Ok(())
}

#[test]
fn an_empty_folder_goes_without_an_event() -> Result<()> {
    let f = Fixture::new("scratch-empty", IssueStage::Merged)?;
    f.age()?;
    assert_eq!(f.pass(&[], false)?, []);
    assert!(!f.dir.exists());
    Ok(())
}

fn sh(dir: &Path, git: &str) -> Result<String> {
    run_git(dir, &git.split(' ').collect::<Vec<_>>())
}

#[test]
fn the_merged_head_counts_as_published() -> Result<()> {
    let f = Fixture::new("scratch-merged-head", IssueStage::Merged)?;
    let wt = f.clone("plush")?;
    run_git(&wt, &["commit", "--allow-empty", "-m", "the fix"])?;
    f.age()?;
    assert_eq!(f.removed(&[], false)?, Vec::<String>::new());
    let mut row = f.store.queue_get("demo", 7)?.ok_or_else(|| anyhow!("row"))?;
    row.head_sha = Some(run_git(&wt, &["rev-parse", "HEAD"])?.trim().to_owned());
    f.store.queue_upsert(&row)?;
    assert_eq!(f.removed(&[], false)?, [DIR]);
    Ok(())
}

#[test]
fn a_folder_in_use_is_refused() -> Result<()> {
    let f = Fixture::new("scratch-busy", IssueStage::Closed)?;
    let target = f.built("loom", 4096)?;
    f.age()?;
    for live in [f.dir.with_file_name("issue-7"), f.dir.join("loom")] {
        assert_eq!(f.removed(&[live], true)?, Vec::<String>::new());
    }
    let refused = |why: &str| -> Result<()> {
        for part in [None, Some(target.clone())] {
            assert_eq!(f.evict(part.clone())?, Verdict::held(why), "{part:?}");
        }
        Ok(())
    };
    let library = target.join("debug/deps/libapp.rlib");
    let open = File::open(&library)?;
    refused("a process uses it, or the processes could not be read")?;
    drop(open);

    let mut child = Command::new("cat").current_dir(&target).stdin(Stdio::piped()).spawn()?;
    let busy = refused("a process uses it, or the processes could not be read");
    drop(child.stdin.take());
    child.wait()?;
    busy?;

    fs::write(&library, "built again")?;
    refused(UNVERIFIED)?;
    f.age()?;
    assert_eq!(f.removed(&[], true)?, [DIR]);
    Ok(())
}

#[test]
fn a_held_cargo_lock_at_any_depth_keeps_the_folder() -> Result<()> {
    let f = Fixture::new("scratch-locked", IssueStage::Merged)?;
    let target = f.built("checks/pin", 4096)?;
    f.age()?;
    let lock = File::open(target.join("debug/.cargo-lock"))?;
    lock.lock()?;
    assert!(all_locks(&f.dir).is_none());
    assert!(all_locks(&target).is_none());
    lock.unlock()?;
    assert!(all_locks(&f.dir).is_some());
    Ok(())
}

#[test]
fn low_space_clears_only_build_output_of_an_open_issue_largest_first() -> Result<()> {
    let f = Fixture::new("scratch-low", IssueStage::Fix)?;
    let checkout = f.checkout("loom")?;
    fs::write(checkout.join("README.md"), "edit")?;
    f.built("loom/target", 8192)?;
    f.built("small", 4096)?;
    let made_first = f.built("pin", 16384)?;
    fs::remove_file(made_first.join(TAG))?;
    let other = f.dir.join("plain");
    fs::create_dir(&other)?;
    fs::write(other.join(TAG), "Signature: something else")?;
    f.age()?;
    assert_eq!(f.removed(&[], false)?, Vec::<String>::new(), "enough space");
    let expected = ["pin/debug", "loom/target", "small"].map(|dir| format!("{DIR}/{dir}"));
    assert_eq!(f.removed(&[], true)?, expected);
    assert!(checkout.join("README.md").is_file() && other.is_dir());
    Ok(())
}

#[test]
fn build_output_with_tracked_files_stays() -> Result<()> {
    let f = Fixture::new("scratch-tracked", IssueStage::Fix)?;
    let wt = f.clone("plush")?;
    let output = f.built("plush/Out[1]", 4096)?;
    run_git(&wt, &["add", "-f", "Out[1]/debug/deps/libapp.rlib"])?;
    f.age()?;
    assert_eq!(f.evict(Some(output.clone()))?, Verdict::held(UNVERIFIED));
    run_git(&wt, &["rm", "-r", "-q", "--cached", "Out[1]"])?;
    f.age()?;
    assert_eq!(f.evict(Some(output))?, Verdict::Removed);
    Ok(())
}

#[test]
fn only_a_real_part_of_a_scratch_folder_can_go() -> Result<()> {
    let f = Fixture::new("scratch-parts", IssueStage::Merged)?;
    f.age()?;
    let outside = f.dir.with_file_name("issue-7");
    std::os::unix::fs::symlink(&outside, f.dir.join("link"))?;
    for part in [outside.clone(), f.dir.join("link"), f.dir.join("missing")] {
        assert!(matches!(f.evict(Some(part))?, Verdict::Held(_)));
    }
    assert!(outside.join("README.md").is_file());
    Ok(())
}

#[test]
fn the_largest_entries_are_named_first() -> Result<()> {
    let f = Fixture::new("scratch-largest", IssueStage::Impl)?;
    for (name, bytes) in [("a", 1), ("b", 6000), ("c", 3000), ("d", 3000), ("e", 500), ("f", 9000)] {
        fs::create_dir(f.dir.join(name))?;
        fs::write(f.dir.join(name).join("lib"), vec![0_u8; bytes])?;
    }
    fs::create_dir(f.dir.join("empty"))?;
    let named: Vec<_> = largest(&f.cfg.work_dir).into_iter().map(|e| (e.dir, e.bytes)).collect();
    let expected = [("f", 9000), ("b", 6000), ("c", 3000), ("d", 3000), ("e", 500)];
    assert_eq!(named, expected.map(|(name, bytes)| (format!("{DIR}/{name}"), bytes)));
    Ok(())
}
