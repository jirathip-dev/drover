use super::*;
use std::os::unix::fs::symlink;

fn far(wt: &Path) -> Live {
    Live {
        here: vec![],
        elsewhere: vec![wt.to_path_buf()],
    }
}

fn evict(f: &Fixture, wt: &Path, live: Option<Live>) -> Result<Verdict> {
    let candidate = Candidate {
        base: wt.with_file_name("repo.git"),
        path: wt.to_path_buf(),
        kind: Eviction::Elsewhere,
    };
    let mut trash = Trash::new(&f.cfg.work_dir);
    recheck::evict(&f.cfg, StoreAccess::Direct(&f.store), || live, &candidate, &mut trash)
}

#[test]
fn only_the_debug_output_of_an_idle_published_checkout_that_is_checked_elsewhere_goes() -> Result<()> {
    let f = Fixture::new("elsewhere-one")?;
    let nested = "target/debug/wasm/release";
    let wt = f.built(1, IssueStage::Checking, &[nested, DEBUG, "target/release"])?;
    let debug = wt.join(DEBUG);
    let kept = |live: Option<Live>, why: &str| -> Result<()> {
        let said = match evict(&f, &wt, live)? {
            Verdict::Held(said) => said,
            verdict => format!("{verdict:?}"),
        };
        assert!(said.starts_with(why), "{said}, not {why}");
        assert!(is_built(&debug), "{why}");
        Ok(())
    };
    kept(None, "live lanes or checks could not be listed")?;
    kept(Some(vec![wt.clone()].into()), "InUse")?;
    kept(Some(Live::default()), "InUse")?;
    for dir in ["issue-1/src", "issue-1-ratchet-base"] {
        let here = vec![wt.with_file_name(dir)];
        kept(Some(Live { here, ..far(&wt) }), "InUse")?;
    }

    fs::write(wt.join("new"), "x")?;
    kept(Some(far(&wt)), "uncommitted changes")?;
    fs::remove_file(wt.join("new"))?;
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "local"])?;
    kept(Some(far(&wt)), "1 commit(s) not on origin")?;
    git(&wt, &["reset", "-q", "--hard", "HEAD~1"])?;

    let mut process = Command::new("sleep").arg("60").current_dir(&debug).spawn()?;
    let used = kept(Some(far(&wt)), "a process uses it");
    process.kill()?;
    process.wait()?;
    used?;
    let build = fs::File::open(debug.join(".cargo-lock"))?;
    build.try_lock()?;
    kept(Some(far(&wt)), "a process uses it")?;
    drop(build);
    fs::write(debug.join("deps/fresh"), "x")?;
    kept(Some(far(&wt)), "recent or unverified")?;
    fs::remove_file(debug.join("deps/fresh"))?;
    set_tree_mtime(&wt.join("target"), fake_now())?;

    let away = f.cfg.work_dir.with_file_name("away");
    fs::rename(&debug, &away)?;
    symlink(&away, &debug)?;
    kept(Some(far(&wt)), "a Cargo build or an unreadable")?;
    fs::remove_file(&debug)?;
    fs::rename(&away, &debug)?;

    let mut row = f.store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("row"))?;
    row.lane = Some("drv-demo-1-fix".into());
    f.store.queue_upsert(&row)?;
    kept(Some(far(&wt)), "InUse")?;
    row.lane = None;
    f.store.queue_upsert(&row)?;

    set_tree_mtime(&wt.join("target"), fake_now())?;
    assert_eq!(evict(&f, &wt, Some(far(&wt)))?, Verdict::Removed);
    let mut left: Vec<_> = fs::read_dir(&debug)?.flatten().map(|entry| entry.file_name()).collect();
    left.sort();
    assert_eq!(left, [".cargo-lock", "wasm"]);
    assert!(is_built(&wt.join(nested)) && is_built(&wt.join("target/release")));
    Ok(())
}

#[test]
fn an_output_directory_with_a_file_that_git_tracks_stays() -> Result<()> {
    let f = Fixture::new("elsewhere-tracked")?;
    let wt = f.built(1, IssueStage::Checking, &[DEBUG])?;
    git(&wt, &["add", "-f", "target/debug/notes.txt"])?;
    git(&wt, &["commit", "-q", "-m", "keep the notes"])?;
    git(&wt, &["update-ref", "refs/remotes/origin/notes", "HEAD"])?;
    let verdict = evict(&f, &wt, Some(far(&wt)))?;
    assert_eq!(verdict, Verdict::held("recent or unverified build output"));
    assert!(is_built(&wt.join(DEBUG)));
    git(&wt, &["rm", "-q", "--cached", "target/debug/notes.txt"])?;
    git(&wt, &["commit", "-q", "-m", "drop the notes"])?;
    git(&wt, &["update-ref", "refs/remotes/origin/notes", "HEAD"])?;
    assert_eq!(evict(&f, &wt, Some(far(&wt)))?, Verdict::Removed);
    Ok(())
}

fn low(f: &Fixture, wt: &Path) -> Result<Vec<Cleared>> {
    let db = StoreAccess::Direct(&f.store);
    let evict = |c: &Candidate, trash: &mut Trash| recheck::evict(&f.cfg, db, || Some(far(wt)), c, trash).map(Some);
    reclaim(&f.cfg, db, || Some(far(wt)), |_| true, evict, |_| Ok(()))
}

fn named(entries: &[&str]) -> Vec<String> {
    let name = |entry| format!("demo/issue-1/target/debug/{entry}");
    entries.iter().map(name).collect()
}

#[test]
fn a_profile_at_any_depth_keeps_the_output_directory_it_is_in() -> Result<()> {
    let nested = [
        "build/crate/out/target/debug",
        "deps/a/b/c/d/e/release",
        "examples/app/out/target/debug",
    ];
    for (case, lock) in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock", ""]
        .into_iter()
        .enumerate()
    {
        let f = Fixture::new(&format!("elsewhere-deep-{case}"))?;
        let wt = f.built(1, IssueStage::Checking, &[DEBUG])?;
        let debug = wt.join(DEBUG);
        for profile in nested {
            build(&debug.join(profile))?;
            fs::remove_file(debug.join(profile).join(".cargo-lock"))?;
            if !lock.is_empty() {
                fs::write(debug.join(profile).join(lock), "")?;
                fs::remove_dir_all(debug.join(profile).join(".fingerprint"))?;
            }
        }
        set_tree_mtime(&wt.join("target"), fake_now())?;
        let done = low(&f, &wt)?;
        let [cleared] = done.as_slice() else {
            return Err(anyhow!("one folder: {done:?}"));
        };
        assert_eq!(
            cleared.removed,
            named(&[".fingerprint", "incremental", "notes.txt"]),
            "{lock:?}"
        );
        assert_eq!(cleared.kept, named(&["build", "deps", "examples"]), "{lock:?}");
        for profile in nested {
            assert!(
                debug.join(profile).join("deps/libapp.rlib").is_file(),
                "{lock:?} in {profile}"
            );
            assert!(debug.join(profile).join(lock).exists(), "{lock:?} in {profile}");
        }
    }
    Ok(())
}

#[test]
fn a_repository_at_any_depth_keeps_the_output_directory_it_is_in() -> Result<()> {
    let f = Fixture::new("elsewhere-repository")?;
    let wt = f.built(1, IssueStage::Checking, &[DEBUG])?;
    let debug = wt.join(DEBUG);
    let base = f.cfg.work_dir.join("demo/repo.git");
    let [clone, linked, mirror] = [
        "build/example/out/subproject",
        "deps/a/b/linked",
        "examples/c/mirror.git",
    ]
    .map(|dir| debug.join(dir));
    let make = |args: &[&str], dir: &Path| git(&base, &[args, &[&dir.display().to_string()]].concat());
    make(&["clone", "-q", "."], &clone)?;
    make(&["worktree", "add", "-q", "--detach"], &linked)?;
    make(&["clone", "-q", "--bare", "."], &mirror)?;
    let work = [clone.join("new"), linked.join("new"), mirror.join("HEAD")];
    for file in work.iter().take(2) {
        fs::write(file, "unpublished")?;
    }
    let profile = debug.join("incremental/app/out/target/debug");
    build(&profile)?;
    fs::create_dir_all(debug.join("odb/ab"))?;
    fs::write(debug.join("odb/ab").join("0f".repeat(19)), "a loose object")?;
    let age = || set_tree_mtime(&wt.join("target"), fake_now());
    for around in ["target/.git", "target/debug/.git"] {
        fs::create_dir(wt.join(around))?;
        age()?;
        let verdict = evict(&f, &wt, Some(far(&wt)))?;
        assert_eq!(verdict, Verdict::held("recent or unverified build output"), "{around}");
        fs::remove_dir(wt.join(around))?;
    }
    age()?;
    let done = low(&f, &wt)?;
    let [cleared] = done.as_slice() else {
        return Err(anyhow!("one folder: {done:?}"));
    };
    assert_eq!(cleared.removed, named(&[".fingerprint", "notes.txt"]));
    assert_eq!(
        cleared.kept,
        named(&["build", "deps", "examples", "incremental", "odb"])
    );
    assert!(work.iter().all(|file| file.is_file()) && is_built(&profile));
    Ok(())
}

#[test]
fn the_shared_fixtures_of_a_local_test_run_do_not_keep_the_build_directory() -> Result<()> {
    let f = Fixture::new("elsewhere-fixtures")?;
    let wt = f.built(1, IssueStage::Checking, &[DEBUG])?;
    let program = wt.join(DEBUG).join("build/drover-store/1a/out/store-1");
    let shared = drover_store::test_support::fixture_folder(&program)?.join("bare/repo.git");
    crate::test_support::disk::init_bare_with_commit(&shared)?;
    fs::create_dir_all(program.with_file_name(""))?;
    fs::write(&program, "a test program")?;
    set_tree_mtime(&wt.join("target"), fake_now())?;
    let done = low(&f, &wt)?;
    let [cleared] = done.as_slice() else {
        return Err(anyhow!("one folder: {done:?}"));
    };
    assert_eq!(cleared.removed, ["demo/issue-1/target/debug"]);
    assert_eq!(cleared.kept, Vec::<String>::new());
    assert!(!wt.join(DEBUG).join("build").exists() && shared.join("HEAD").is_file());
    Ok(())
}

#[test]
fn an_entry_that_cannot_be_moved_is_reported_as_kept_beside_the_ones_that_went() -> Result<()> {
    let f = Fixture::new("elsewhere-partial")?;
    let wt = f.built(1, IssueStage::Checking, &[DEBUG])?;
    let stuck = wt.join(DEBUG).join("deps");
    fs::set_permissions(&stuck, fs::Permissions::from_mode(0o555))?;
    let done = low(&f, &wt);
    fs::set_permissions(&stuck, fs::Permissions::from_mode(0o755))?;
    let done = done?;
    let [cleared] = done.as_slice() else {
        return Err(anyhow!("one folder: {done:?}"));
    };
    let gone = named(&[".fingerprint", "build", "examples", "incremental", "notes.txt"]);
    assert_eq!(cleared.removed, gone);
    assert_eq!(cleared.kept, named(&["deps"]));
    assert_eq!(cleared.event()["kept"], serde_json::json!(named(&["deps"])));
    assert!(stuck.join("libapp.rlib").is_file());
    Ok(())
}

#[test]
fn low_space_clears_the_largest_first_looks_again_and_stops_when_there_is_enough() -> Result<()> {
    let f = Fixture::new("elsewhere-low")?;
    let mut far = Live::default();
    for (issue, extra) in [(1, 1), (2, 9), (3, 5), (4, 20)] {
        let wt = f.built(issue, IssueStage::Checking, &[DEBUG])?;
        fs::write(wt.join(DEBUG).join("app"), vec![0_u8; extra * 4096])?;
        set_tree_mtime(&wt.join("target"), fake_now())?;
        far.elsewhere.push(wt);
    }
    let mut now = far.clone();
    now.here.extend(now.elsewhere.pop());
    let db = StoreAccess::Direct(&f.store);
    let mut seen = Vec::new();
    let evict = |c: &Candidate, trash: &mut Trash| {
        seen.push(issue_number(&c.path.file_name().unwrap_or_default().to_string_lossy()));
        recheck::evict(&f.cfg, db, || Some(now.clone()), c, trash).map(Some)
    };
    let left = std::cell::Cell::new(4);
    let wanted = |room| room == Room::Spare && left.replace(left.get() - 1) > 0;
    let done = reclaim(&f.cfg, db, || Some(far.clone()), wanted, evict, |_| Ok(()))?;
    assert_eq!(seen, [Some(4), Some(2)]);
    let told: Vec<_> = done
        .iter()
        .filter_map(|c| Some((c.issue?, c.removed.clone())))
        .collect();
    assert_eq!(told, [(2, vec!["demo/issue-2/target/debug".to_string()])]);
    assert!(done.iter().all(|c| c.bytes >= 10 * LIB));
    for kept in [1, 3, 4] {
        assert!(
            is_built(&f.cfg.work_dir.join(format!("demo/issue-{kept}")).join(DEBUG)),
            "{kept}"
        );
    }
    Ok(())
}
