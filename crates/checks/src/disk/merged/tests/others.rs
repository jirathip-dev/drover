use super::*;
use crate::disk::evict::{outputs, Sweep};
use crate::disk::report::HousekeepReport;
use std::time::Duration;

fn over_budget(f: &Fixture, checkouts: &[&PathBuf], claimed: &mut dyn FnMut(&Path)) -> Result<Vec<String>> {
    let db = StoreAccess::Direct(&f.store);
    let inventory = Inventory::load(&f.cfg, db, vec![])?;
    let found = checkouts
        .iter()
        .flat_map(|wt| outputs(&wt.with_file_name("repo.git"), wt))
        .collect();
    let mut rep = HousekeepReport {
        bytes_after: dir_size_bytes(&f.cfg.work_dir),
        ..HousekeepReport::default()
    };
    let mut evict = |batch: &[Candidate], trash: &mut Trash| {
        let mut verdict = |candidate: &Candidate| {
            claimed(&candidate.path);
            recheck::evict(&f.cfg, db, || Some(vec![]), candidate, trash)
                .unwrap_or_else(|e| Verdict::Held(format!("{e:#}")))
        };
        batch.iter().map(&mut verdict).collect()
    };
    Sweep {
        root: &f.cfg.work_dir,
        budget: 1,
        now: fake_now() + Duration::from_hours(1),
        evict: &mut evict,
        rep: &mut rep,
    }
    .trim(found, &inventory);
    Ok(rep.removed_build_output)
}

fn with_local_work(f: &Fixture, stage: IssueStage) -> Result<[PathBuf; 2]> {
    let dirty = f.built(1, stage, &[DEBUG])?;
    let unpushed = f.built(2, stage, &[DEBUG])?;
    fs::write(dirty.join("README.md"), "local")?;
    git(&unpushed, &["commit", "--allow-empty", "-m", "local"])?;
    Ok([dirty, unpushed])
}

#[test]
fn an_over_budget_pass_keeps_the_output_of_merged_checkouts_that_hold_local_work() -> Result<()> {
    let f = Fixture::new("merged-budget-work")?;
    let [dirty, unpushed] = with_local_work(&f, IssueStage::Merged)?;
    let base = managed_worktree(&f.cfg.work_dir, "demo", "issue-1-ratchet-base")?;
    build(&base.join(DEBUG))?;
    let active = f.built(3, IssueStage::Checking, &[DEBUG])?;
    for wt in [&base, &active] {
        fs::write(wt.join("README.md"), "local")?;
    }
    assert_eq!(f.issues(Some(&[]))?, Vec::<u64>::new());
    let mut claimed = Vec::new();
    let removed = over_budget(&f, &[&dirty, &unpushed, &base, &active], &mut |wt| {
        claimed.push(wt.to_path_buf());
    })?;
    assert_eq!(removed, ["demo/issue-3/target/debug"]);
    assert_eq!(claimed, [active], "a held folder is not even tried");
    for wt in [&dirty, &unpushed, &base] {
        assert!(is_built(&wt.join(DEBUG)), "{}", wt.display());
    }
    git(&dirty, &["checkout", "--", "README.md"])?;
    assert_eq!(
        over_budget(&f, &[&dirty], &mut |_| {})?,
        ["demo/issue-1/target/debug"],
        "clean again"
    );
    Ok(())
}

#[test]
fn output_with_local_work_is_kept_when_its_issue_merges_after_the_scan() -> Result<()> {
    let f = Fixture::new("merged-budget-midpass")?;
    let [dirty, unpushed] = with_local_work(&f, IssueStage::Checking)?;
    let mut landed = 0;
    let removed = over_budget(&f, &[&dirty, &unpushed], &mut |wt| {
        let issue = if *wt == dirty { 1 } else { 2 };
        let row = f.store.queue_get("demo", issue).ok().flatten();
        let saved = row.map(|mut row| {
            row.stage = IssueStage::Merged;
            f.store.queue_upsert(&row).is_ok()
        });
        landed += u32::from(saved == Some(true));
    })?;
    assert_eq!(landed, 2, "both were planned while their issues were open");
    assert_eq!(removed, Vec::<String>::new());
    assert!(is_built(&dirty.join(DEBUG)) && is_built(&unpushed.join(DEBUG)));
    Ok(())
}

#[test]
fn no_other_cleanup_takes_a_merged_folder_that_is_in_use_or_freshly_built() -> Result<()> {
    let f = Fixture::new("merged-other-kinds")?;
    let nested = "target/debug/wasm32-wasip2/release";
    let wt = f.built(1, IssueStage::Merged, &[DEBUG, nested])?;
    let base = managed_worktree(&f.cfg.work_dir, "demo", "issue-1-ratchet-base")?;
    build(&base.join(DEBUG))?;
    let open = (
        fs::File::open(wt.join("target/debug/deps/libapp.rlib"))?,
        fs::File::open(base.join("README.md"))?,
    );
    for path in [&wt, &base] {
        f.refuses(path, true, IN_USE)?;
    }
    drop(open);
    fs::write(wt.join(nested).join("deps/libapp.rlib"), "new")?;
    fs::write(base.join("target/debug/deps/libapp.rlib"), "new")?;
    for path in [&wt, &base] {
        f.refuses(path, true, UNVERIFIED)?;
        set_tree_mtime(&path.join("target"), fake_now())?;
        assert_eq!(f.evict(path, Eviction::Orphan(1))?, Verdict::Removed);
        assert!(!path.exists());
    }
    Ok(())
}
