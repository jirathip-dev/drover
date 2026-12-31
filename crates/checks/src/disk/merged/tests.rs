use super::*;
use crate::db::Store;
use crate::disk::evict::BUILDING;
use crate::disk::recheck;
use crate::disk::usage::{dir_size_bytes, DiskUsage};
use crate::model::{EventRecord, IssueStage};
use crate::scratch::ScratchDir;
use crate::test_support::disk::{disk_fixture, fake_now, managed_worktree, set_tree_mtime};
use crate::test_support::git;
use anyhow::anyhow;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

mod elsewhere;
mod others;

const LIB: u64 = 4096;
const DEBUG: &str = "target/debug";

struct Fixture {
    _tmp: ScratchDir,
    cfg: Config,
    store: Store,
}

impl Fixture {
    fn new(name: &str) -> Result<Self> {
        let tmp = ScratchDir::new(name)?;
        let mut cfg = disk_fixture(&tmp);
        cfg.min_free_disk_gb = Some(0);
        Ok(Self {
            cfg,
            store: Store::open_memory()?,
            _tmp: tmp,
        })
    }

    fn built(&self, issue: u64, stage: IssueStage, profiles: &[&str]) -> Result<PathBuf> {
        let wt = managed_worktree(&self.cfg.work_dir, "demo", &format!("issue-{issue}"))?;
        self.store.queue_add("demo", issue, None, None, "test")?;
        let mut row = self.store.queue_get("demo", issue)?.ok_or_else(|| anyhow!("row"))?;
        row.stage = stage;
        self.store.queue_upsert(&row)?;
        for profile in profiles {
            build(&wt.join(profile))?;
        }
        set_tree_mtime(&wt.join("target"), fake_now())?;
        Ok(wt)
    }

    fn pass(&self, lanes: Option<&[PathBuf]>, before_delete: &mut dyn FnMut(&Path)) -> Result<Vec<Cleared>> {
        let db = StoreAccess::Direct(&self.store);
        let evict = |candidate: &Candidate, trash: &mut Trash| {
            let verdict = recheck::evict(&self.cfg, db, || lanes.map(<[PathBuf]>::to_vec), candidate, trash)?;
            before_delete(&candidate.path);
            Ok(Some(verdict))
        };
        reclaim(
            &self.cfg,
            db,
            || lanes.map(<[PathBuf]>::to_vec),
            |_| true,
            evict,
            |done| {
                self.store
                    .append_event(&done.repo, done.issue, "disk-reclaimed", "test", &done.event())
                    .map(drop)
            },
        )
    }

    fn issues(&self, lanes: Option<&[PathBuf]>) -> Result<Vec<u64>> {
        Ok(self
            .pass(lanes, &mut |_| {})?
            .iter()
            .filter_map(|done| done.issue)
            .collect())
    }

    fn evict(&self, path: &Path, kind: Eviction) -> Result<Verdict> {
        let candidate = Candidate {
            base: path.with_file_name("repo.git"),
            path: path.to_path_buf(),
            kind,
        };
        let mut trash = Trash::new(&self.cfg.work_dir);
        let db = StoreAccess::Direct(&self.store);
        recheck::evict(&self.cfg, db, || Some(vec![]), &candidate, &mut trash)
    }

    fn refuses(&self, wt: &Path, merged: bool, why: &'static str) -> Result<()> {
        let output = Eviction::Output(wt.join(DEBUG));
        for kind in [Eviction::Orphan(1), Eviction::Budget, output] {
            assert_eq!(self.evict(wt, kind.clone())?, Verdict::held(why), "{kind:?}");
        }
        let removed = recheck::remove_checkout(&wt.with_file_name("repo.git"), wt, merged);
        assert_eq!(removed, Err(why));
        assert!(is_built(&wt.join(DEBUG)));
        Ok(())
    }

    fn events(&self) -> Result<Vec<EventRecord>> {
        self.store
            .list_events(Some("demo"), None, &["disk-reclaimed".into()], 50)
    }
}

fn build(profile: &Path) -> Result<()> {
    for dir in super::super::evict::CARGO_DIRS {
        fs::create_dir_all(profile.join(dir))?;
    }
    fs::write(profile.join(".cargo-lock"), "")?;
    fs::write(profile.join("deps/libapp.rlib"), vec![0_u8; usize::try_from(LIB)?])?;
    fs::write(profile.join("notes.txt"), "unknown")?;
    set_tree_mtime(profile, fake_now())
}

fn is_built(profile: &Path) -> bool {
    cargo_dirs(profile).count() == super::super::evict::CARGO_DIRS.len() && profile.join("deps/libapp.rlib").is_file()
}

#[test]
fn a_merged_idle_folder_loses_its_build_output_once_and_keeps_everything_else() -> Result<()> {
    let f = Fixture::new("merged-clear")?;
    let profiles = [
        DEBUG,
        "target/linux/x86_64-unknown-linux-gnu/debug",
        "target/linux/x86_64-unknown-linux-gnu/debug/wasm32-wasip2/release",
        "target/wasm32-wasip2/release",
    ];
    let wt = f.built(7, IssueStage::Merged, &profiles)?;
    let kept = [
        "target/gatekeeper/debug",
        "target/nextest/debug",
        "target/tmp/app/debug",
    ];
    for profile in kept {
        build(&wt.join(profile))?;
    }
    fs::write(wt.join("target/gate.log"), "log")?;
    fs::write(wt.join("target/gatekeeper/report.json"), "report")?;
    set_tree_mtime(&wt.join("target"), fake_now())?;
    let mut deletions = 0;
    let before = dir_size_bytes(&f.cfg.work_dir);
    let done = f.pass(Some(&[]), &mut |path| {
        deletions += 1;
        assert_eq!(path, wt);
        assert!(dir_size_bytes(&f.cfg.work_dir) >= before, "nothing is deleted yet");
        let cargo = fs::File::open(wt.join("target/debug/.cargo-lock"));
        assert!(cargo.is_ok_and(|file| file.try_lock().is_err()), "Cargo's lock is held");
    })?;
    assert_eq!((deletions, done.len()), (1, 1));
    for profile in profiles {
        assert_eq!(cargo_dirs(&wt.join(profile)).count(), 0, "{profile}");
        assert_eq!(fs::read_to_string(wt.join(profile).join("notes.txt"))?, "unknown");
    }
    for profile in kept {
        assert!(is_built(&wt.join(profile)), "{profile}");
    }
    assert!(wt.join("target/gate.log").is_file() && wt.join("target/gatekeeper/report.json").is_file());
    assert!(dir_size_bytes(&f.cfg.work_dir) <= before - 4 * LIB);
    fs::File::open(wt.join("target/debug/.cargo-lock"))?.try_lock()?;

    assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new());
    let events = f.events()?;
    let event = events.first().ok_or_else(|| anyhow!("no event"))?;
    assert_eq!((events.len(), event.issue), (1, Some(7)));
    assert_eq!(event.data["bytes"], 4 * LIB);
    assert_eq!(
        event.data["removed"],
        serde_json::json!(profiles.map(|profile| format!("demo/issue-7/{profile}")))
    );
    Ok(())
}

#[test]
fn a_merged_folder_that_is_busy_or_holds_work_keeps_everything() -> Result<()> {
    let f = Fixture::new("merged-keep")?;
    let merged = |issue| f.built(issue, IssueStage::Merged, &[DEBUG]);
    let idle = merged(1)?;
    let lane = merged(2)?;
    let locked = merged(4)?;
    let nested = locked.join("target/linux/aarch64-unknown-linux-gnu/release");
    build(&nested)?;
    let cargo = fs::File::open(nested.join(".cargo-lock"))?;
    cargo.try_lock()?;
    let dirty = merged(5)?;
    fs::write(dirty.join("README.md"), "local")?;
    let unpushed = merged(6)?;
    git(&unpushed, &["commit", "--allow-empty", "-m", "local"])?;
    let unreadable = merged(7)?;
    fs::write(unreadable.join(".git"), "gitdir: /nowhere\n")?;
    let recent = merged(8)?;
    fs::write(recent.join("target/debug/deps/libapp.rlib"), "new")?;
    let closed = f.built(9, IssueStage::Closed, &[DEBUG])?;
    let active = f.built(10, IssueStage::Checking, &[DEBUG])?;
    let shell = merged(11)?;
    let mut process = Command::new("sleep").arg("60").current_dir(&shell).spawn()?;

    let done = f.issues(Some(&[lane.join("src")]));
    process.kill()?;
    process.wait()?;
    assert_eq!(done?, [1]);
    assert_eq!(cargo_dirs(&idle.join(DEBUG)).count(), 0);
    for wt in [lane, locked, dirty, unpushed, unreadable, recent, closed, active, shell] {
        assert!(is_built(&wt.join(DEBUG)), "{}", wt.display());
    }
    assert!(is_built(&nested));
    assert_eq!(f.events()?.len(), 1);
    Ok(())
}

#[test]
fn an_unreadable_lane_list_or_a_busy_drive_keeps_the_output_for_a_later_pass() -> Result<()> {
    let f = Fixture::new("merged-later")?;
    let wt = f.built(1, IssueStage::Merged, &[DEBUG])?;
    let base = managed_worktree(&f.cfg.work_dir, "demo", "issue-1-ratchet-base")?;
    build(&base.join(DEBUG))?;
    assert_eq!(f.issues(None)?, Vec::<u64>::new());
    let mut turns = 0;
    let busy = |_: &Candidate, _: &mut Trash| {
        turns += 1;
        Ok(None)
    };
    let db = StoreAccess::Direct(&f.store);
    assert_eq!(reclaim(&f.cfg, db, || Some(vec![]), |_| true, busy, |_| Ok(()))?, []);
    assert_eq!(turns, 1, "a busy drive ends the pass");
    assert!(is_built(&wt.join(DEBUG)) && is_built(&base.join(DEBUG)));
    assert_eq!(f.issues(Some(&[]))?, [1, 1], "the checkout and its measurement base");
    assert!(!wt.join("target/debug/deps").exists() && !base.join("target/debug/deps").exists());
    Ok(())
}

#[test]
fn a_folder_that_a_lane_enters_after_the_scan_is_kept() -> Result<()> {
    let f = Fixture::new("merged-recheck")?;
    let wt = f.built(1, IssueStage::Merged, &[DEBUG])?;
    let db = StoreAccess::Direct(&f.store);
    let evict = |candidate: &Candidate, trash: &mut Trash| {
        let verdict = recheck::evict(&f.cfg, db, || Some(vec![wt.clone()]), candidate, trash)?;
        assert_eq!(verdict, Verdict::InUse);
        Ok(Some(verdict))
    };
    assert_eq!(reclaim(&f.cfg, db, || Some(vec![]), |_| true, evict, |_| Ok(()))?, []);
    assert!(is_built(&wt.join(DEBUG)));
    Ok(())
}

#[test]
fn a_merged_head_with_a_pruned_branch_counts_as_published() -> Result<()> {
    let f = Fixture::new("merged-squash")?;
    let wt = f.built(1, IssueStage::Merged, &[DEBUG])?;
    git(&wt, &["commit", "--allow-empty", "-m", "the fix"])?;
    assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new());
    let mut row = f.store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("queue row"))?;
    row.head_sha = Some(git(&wt, &["rev-parse", "HEAD"])?);
    f.store.queue_upsert(&row)?;
    assert_eq!(f.issues(Some(&[]))?, [1]);
    Ok(())
}

#[test]
fn a_library_or_binary_written_after_the_scan_is_kept() -> Result<()> {
    let f = Fixture::new("merged-rewritten")?;
    let wt = f.built(1, IssueStage::Merged, &[DEBUG])?;
    let db = StoreAccess::Direct(&f.store);
    for file in ["target/debug/deps/libapp.rlib", "target/debug/app"] {
        set_tree_mtime(&wt.join("target"), fake_now())?;
        let mut verdicts = Vec::new();
        let evict = |candidate: &Candidate, trash: &mut Trash| {
            fs::write(wt.join(file), "rebuilt")?;
            let verdict = recheck::evict(&f.cfg, db, || Some(vec![]), candidate, trash)?;
            verdicts.push(verdict.clone());
            Ok(Some(verdict))
        };
        assert_eq!(reclaim(&f.cfg, db, || Some(vec![]), |_| true, evict, |_| Ok(()))?, []);
        assert_eq!(verdicts, [Verdict::held(UNVERIFIED)], "{file}");
        assert_eq!(fs::read_to_string(wt.join(file))?, "rebuilt");
        assert!(is_built(&wt.join(DEBUG)), "{file}");
    }
    Ok(())
}

#[test]
fn a_profile_that_appears_or_becomes_unreadable_after_the_scan_keeps_the_whole_folder() -> Result<()> {
    const NESTED: &str = "target/linux/x86_64-unknown-linux-gnu/release";
    type Change = fn(&Path) -> Result<()>;
    let started: Change = |new| {
        fs::create_dir_all(new)?;
        Ok(fs::write(new.join(".cargo-lock"), "")?)
    };
    let built: Change = |new| {
        build(new)?;
        Ok(fs::write(new.join("deps/libapp.rlib"), "new")?)
    };
    let hidden: Change = |new| {
        build(new)?;
        Ok(fs::set_permissions(new, fs::Permissions::from_mode(0o000))?)
    };
    let cases = [
        ("target/release", built),
        (NESTED, built),
        (NESTED, started),
        (NESTED, hidden),
    ];
    for (case, (profile, change)) in cases.into_iter().enumerate() {
        let f = Fixture::new(&format!("merged-appears-{case}"))?;
        let wt = f.built(1, IssueStage::Merged, &[DEBUG])?;
        let new = wt.join(profile);
        let db = StoreAccess::Direct(&f.store);
        let mut verdicts = Vec::new();
        let evict = |candidate: &Candidate, trash: &mut Trash| {
            change(&new)?;
            let verdict = recheck::evict(&f.cfg, db, || Some(vec![]), candidate, trash)?;
            verdicts.push(verdict.clone());
            Ok(Some(verdict))
        };
        let done = reclaim(&f.cfg, db, || Some(vec![]), |_| true, evict, |_| Ok(()));
        fs::set_permissions(&new, fs::Permissions::from_mode(0o755))?;
        assert_eq!(done?, [], "{case}");
        assert_eq!(verdicts, [Verdict::held(UNVERIFIED)], "{case}");
        assert!(is_built(&wt.join(DEBUG)), "{case}");
    }
    Ok(())
}

#[test]
fn a_profile_that_cannot_be_read_keeps_the_whole_folder() -> Result<()> {
    let f = Fixture::new("merged-hidden")?;
    let nested = "target/linux/x86_64-unknown-linux-gnu/release";
    let wt = f.built(1, IssueStage::Merged, &[DEBUG, nested])?;
    for hidden in [
        nested,
        "target/linux/x86_64-unknown-linux-gnu",
        "target/linux",
        "target",
    ] {
        let set = |mode| fs::set_permissions(wt.join(hidden), fs::Permissions::from_mode(mode));
        set(0o000)?;
        let found = profiles(&wt.join("target"));
        let done = f.issues(Some(&[]));
        set(0o755)?;
        assert!(found.is_err(), "{hidden}");
        assert_eq!(done?, Vec::<u64>::new(), "{hidden}");
        assert!(is_built(&wt.join(DEBUG)) && is_built(&wt.join(nested)), "{hidden}");
    }
    let lock = wt.join(nested).join(".cargo-lock");
    fs::remove_file(&lock)?;
    fs::create_dir(&lock)?;
    assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new(), "a lock that is not a file");
    fs::remove_dir(&lock)?;
    fs::write(&lock, "")?;
    set_tree_mtime(&wt.join("target"), fake_now())?;
    assert_eq!(f.issues(Some(&[]))?, [1]);
    Ok(())
}

#[test]
fn output_that_cannot_be_moved_is_reported_as_kept_and_not_as_removed() -> Result<()> {
    let f = Fixture::new("merged-partial")?;
    let wt = f.built(
        1,
        IssueStage::Merged,
        &[DEBUG, "target/release", "target/wasm32-wasip2/release"],
    )?;
    let stuck = [wt.join(DEBUG), wt.join("target/release/build")];
    let mode = |mode| {
        let set = |dir: &PathBuf| fs::set_permissions(dir, fs::Permissions::from_mode(mode));
        stuck.iter().try_for_each(set)
    };
    mode(0o555)?;
    let done = f.pass(Some(&[]), &mut |_| {});
    let again = f.issues(Some(&[]));
    mode(0o755)?;
    let done = done?;
    let [cleared] = done.as_slice() else {
        return Err(anyhow!("one folder: {done:?}"));
    };
    let named =
        |dirs: &[&str]| -> Vec<String> { dirs.iter().map(|dir| format!("demo/issue-1/target/{dir}")).collect() };
    assert_eq!(
        cleared.removed,
        named(&[
            "release/.fingerprint",
            "release/incremental",
            "release/deps",
            "release/examples",
            "wasm32-wasip2/release"
        ])
    );
    assert_eq!(
        cleared.kept,
        named(&[
            "debug/.fingerprint",
            "debug/incremental",
            "debug/deps",
            "debug/build",
            "debug/examples",
            "release/build"
        ])
    );
    assert_eq!(cleared.bytes, 2 * LIB);
    assert!(is_built(&wt.join(DEBUG)));
    assert_eq!(
        again?,
        Vec::<u64>::new(),
        "nothing could be moved, so nothing is reported"
    );
    assert_eq!(f.events()?.len(), 1);
    Ok(())
}

#[test]
fn clearing_stops_as_soon_as_it_is_no_longer_wanted() -> Result<()> {
    let f = Fixture::new("merged-enough")?;
    let first = f.built(1, IssueStage::Merged, &[DEBUG])?;
    let second = f.built(2, IssueStage::Merged, &[DEBUG])?;
    let db = StoreAccess::Direct(&f.store);
    let evict = |candidate: &Candidate, trash: &mut Trash| {
        recheck::evict(&f.cfg, db, || Some(vec![]), candidate, trash).map(Some)
    };
    let mut answers = [true, false].into_iter();
    let wanted = |_| answers.next().unwrap_or(false);
    let done = reclaim(&f.cfg, db, || Some(vec![]), wanted, evict, |_| Ok(()))?;
    assert_eq!(done.iter().map(|c| c.issue).collect::<Vec<_>>(), [Some(1)]);
    assert!(!first.join("target/debug/deps").exists() && is_built(&second.join(DEBUG)));
    Ok(())
}

#[test]
fn the_low_space_sweep_never_touches_a_merged_folder_that_a_process_uses() -> Result<()> {
    let mut f = Fixture::new("merged-sweep")?;
    f.cfg.min_free_disk_gb = Some(40);
    let used = f.built(1, IssueStage::Merged, &[DEBUG])?;
    let base = managed_worktree(&f.cfg.work_dir, "demo", "issue-1-ratchet-base")?;
    build(&base.join(DEBUG))?;
    let closed = f.built(2, IssueStage::Closed, &[DEBUG])?;
    let open = fs::File::open(used.join("target/debug/deps/libapp.rlib"))?;
    let elsewhere = fs::File::open(base.join("target/debug/deps/libapp.rlib"))?;
    assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new());
    let low = DiskUsage {
        available_bytes: 39 << 30,
        total_bytes: 500 << 30,
        used_pct: 90,
    };
    let access = StoreAccess::Direct(&f.store);
    let result = crate::disk::maintain_with(&f.cfg, access, "test", || Some(vec![]), || Some(low));
    drop((open, elsewhere));
    assert!(result.wait.is_some());
    assert_eq!(result.removed, ["demo/issue-2/target/debug/incremental"]);
    assert!(is_built(&used.join(DEBUG)) && is_built(&base.join(DEBUG)));
    assert!(!closed.join("target/debug/incremental").exists());
    Ok(())
}

#[test]
fn a_busy_profile_inside_an_idle_profile_keeps_the_whole_folder() -> Result<()> {
    for (case, nested) in [
        "target/debug/wasm32-wasip2/release",
        "target/linux/x86_64-unknown-linux-gnu/debug/wasm32-wasip2/release",
    ]
    .into_iter()
    .enumerate()
    {
        let f = Fixture::new(&format!("merged-nested-{case}"))?;
        let outer = nested.strip_suffix("/wasm32-wasip2/release").unwrap_or(nested);
        let wt = f.built(1, IssueStage::Merged, &[outer, nested])?;
        let library = wt.join(nested).join("deps/libapp.rlib");
        fs::write(&library, "new")?;
        assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new(), "{nested}");
        set_tree_mtime(&wt.join("target"), fake_now())?;
        let cargo = fs::File::open(wt.join(nested).join(".cargo-lock"))?;
        cargo.try_lock()?;
        assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new(), "{nested}");
        assert!(is_built(&wt.join(outer)) && library.is_file(), "{nested}");
        drop(cargo);
        assert_eq!(f.issues(Some(&[]))?, [1], "{nested}");
        assert!(!library.exists() && !wt.join(outer).join("deps").exists(), "{nested}");
    }
    Ok(())
}

#[test]
fn a_cargo_lock_at_any_depth_protects_the_checkout_from_every_cleanup() -> Result<()> {
    for (case, stage) in [IssueStage::Merged, IssueStage::Closed].into_iter().enumerate() {
        let f = Fixture::new(&format!("merged-deep-lock-{case}"))?;
        let merged = stage == IssueStage::Merged;
        let wt = f.built(1, stage, &[DEBUG])?;
        let last = "target/linux/wasm32-wasip2/release";
        let mode = |lock: &Path, mode| fs::set_permissions(lock, fs::Permissions::from_mode(mode));
        for profile in ["crates/app/target/linux/debug", "target/a/b/c/d/release", last] {
            let lock = wt.join(profile).join(".cargo-lock");
            build(&wt.join(profile))?;
            set_tree_mtime(&wt, fake_now())?;
            let cargo = fs::File::open(&lock)?;
            cargo.try_lock()?;
            assert_eq!(claim(&wt, merged).err(), Some(BUILDING), "{profile}");
            cargo.unlock()?;
            assert!(claim(&wt, merged).is_ok(), "{profile}");
            mode(&lock, 0o000)?;
            assert_eq!(claim(&wt, merged).err(), Some(BUILDING), "{profile}");
            mode(&lock, 0o644)?;
        }
        mode(&wt.join(last).join(".cargo-lock"), 0o000)?;
        assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new());
        f.refuses(&wt, merged, BUILDING)?;
    }
    Ok(())
}

#[test]
fn a_nested_cargo_lock_inside_any_output_directory_protects_the_checkout() -> Result<()> {
    for (case, stage) in [IssueStage::Merged, IssueStage::Closed].into_iter().enumerate() {
        let f = Fixture::new(&format!("merged-output-lock-{case}"))?;
        let merged = stage == IssueStage::Merged;
        let wt = f.built(1, stage, &[DEBUG])?;
        let remove = || recheck::remove_checkout(&wt.with_file_name("repo.git"), &wt, merged);
        let mode = |lock: &Path, mode| fs::set_permissions(lock, fs::Permissions::from_mode(mode));
        for output in super::super::evict::CARGO_DIRS {
            let nested = wt.join(DEBUG).join(output).join("example-123/out/target/debug");
            build(&nested)?;
            set_tree_mtime(&wt, fake_now())?;
            let lock = nested.join(".cargo-lock");
            let cargo = fs::File::open(&lock)?;
            cargo.try_lock()?;
            assert_eq!(claim(&wt, merged).err(), Some(BUILDING), "{output}");
            if output == "build" {
                assert_eq!(remove(), Err(if merged { IN_USE } else { BUILDING }));
            }
            drop(cargo);
            mode(&lock, 0o000)?;
            assert_eq!(claim(&wt, merged).err(), Some(BUILDING), "{output}");
            if output == "build" {
                assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new());
                f.refuses(&wt, merged, BUILDING)?;
            }
            mode(&lock, 0o644)?;
            assert!(claim(&wt, merged).is_ok(), "{output}");
        }
        assert_eq!(remove(), Ok(()));
    }
    Ok(())
}

#[test]
fn anything_fresh_under_a_target_directory_keeps_a_merged_folder() -> Result<()> {
    let f = Fixture::new("merged-fresh")?;
    let wt = f.built(1, IssueStage::Merged, &[DEBUG])?;
    let nested = ["target/wasm32-wasip2/nextest", "target/debug/gatekeeper"];
    for profile in nested.into_iter().chain(["target/nextest"]) {
        build(&wt.join(profile))?;
    }
    for file in [
        "target/debug/app",
        "target/debug/App.app/Contents/MacOS/app",
        "target/app",
        "target/wasm32-wasip2/nextest/deps/libapp.rlib",
        "target/debug/gatekeeper/deps/libapp.rlib",
        "target/nextest/deps/libapp.rlib",
        "crates/app/target/debug/app",
    ] {
        fs::create_dir_all(wt.join(file).parent().unwrap_or(&wt))?;
        set_tree_mtime(&wt, fake_now())?;
        assert!(claim(&wt, true).is_ok(), "{file}");
        fs::write(wt.join(file), "new")?;
        assert_eq!(claim(&wt, true).err(), Some(UNVERIFIED), "{file}");
        assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new(), "{file}");
        f.refuses(&wt, true, UNVERIFIED)?;
    }
    set_tree_mtime(&wt, fake_now())?;
    assert_eq!(f.issues(Some(&[]))?, [1]);
    for profile in nested.into_iter().chain([DEBUG]) {
        assert_eq!(cargo_dirs(&wt.join(profile)).count(), 0, "{profile}");
    }
    assert!(is_built(&wt.join("target/nextest")) && wt.join("target/debug/app").is_file());
    let removed = recheck::remove_checkout(&wt.with_file_name("repo.git"), &wt, true);
    assert_eq!(removed, Ok(()), "clearing does not count as a build");
    assert!(!wt.exists());
    Ok(())
}
