use super::*;

fn compiles_nothing(dir: &Path, home: &Path) -> Result<()> {
    let next = finish(cargo(dir, &[]).env("CARGO_HOME", home))?;
    ensure!(!next.contains("Compiling") && next.contains("Finished"), "{next}");
    Ok(())
}

#[test]
fn bug_462_a_git_dependency_stays_when_only_the_times_of_its_sources_changed() -> Result<()> {
    let f = Fixture::new("old-copies-git")?;
    let (source, home) = (f.tmp.join("source"), f.tmp.join("home"));
    package(&source, "remote", "0.1.0", "")?;
    fs::write(source.join("src/lib.rs"), "pub fn run() {}\n")?;
    git(&source, &["init", "-q", "."])?;
    git(&source, &["add", "-A"])?;
    let author = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    git(&source, &[&author[..], &["commit", "-q", "-m", "first"]].concat())?;
    let dependency = format!("remote = {{ git = \"file://{}\" }}\n", source.display());
    package(&f.wt, "top", "0.1.0", &dependency)?;
    fs::write(f.wt.join("src/lib.rs"), "pub fn run() { remote::run() }\n")?;
    let now = f.wt.join(".git").metadata()?.modified()?;
    set_tree_mtime(&f.wt.join("src"), now - HOUR * 5)?;
    finish(cargo(&f.wt, &[]).env("CARGO_HOME", &home))?;
    publish(&f)?;
    set_tree_mtime(&f.wt.join("target"), now - HOUR * 4)?;
    set_tree_mtime(&home.join("git/checkouts"), now - HOUR)?;

    compiles_nothing(&f.wt, &home)?;
    assert_eq!(f.clear(now), None);
    compiles_nothing(&f.wt, &home)?;

    set_mtime(&f.wt.join("src/lib.rs"), now - HOUR)?;
    assert_eq!(f.clear(now).map(|done| done.copies), Some(1), "Cargo tracks this one");
    assert_eq!((library_folders(&f, "top")?, library_folders(&f, "remote")?), (0, 1));
    Ok(())
}

#[test]
fn bug_462_a_vendored_dependency_stays_when_only_the_times_of_its_sources_changed() -> Result<()> {
    let f = Fixture::new("old-copies-vendored")?;
    vendored(&f, "foo", "1.0.0", "", "pub fn run() {}\n")?;
    vendored(&f, "bar", "1.0.0", "foo = \"1\"\n", "pub fn run() { foo::run() }\n")?;
    package(&f.wt.join("own"), "own", "0.1.0", "")?;
    fs::write(f.wt.join("own/src/lib.rs"), "pub fn run() {}\n")?;
    package(&f.wt, "top", "0.1.0", "bar = \"1\"\nown = { path = \"own\" }\n")?;
    fs::write(f.wt.join("src/lib.rs"), "pub fn run() { bar::run(); own::run() }\n")?;
    let now = f.wt.join(".git").metadata()?.modified()?;
    for sources in ["src", "own", "vendor"] {
        set_tree_mtime(&f.wt.join(sources), now - HOUR * 5)?;
    }
    cargo_build(&f.wt, &[])?;
    publish(&f)?;
    set_tree_mtime(&f.wt.join("target"), now - HOUR * 4)?;
    set_tree_mtime(&f.wt.join("vendor"), now - HOUR)?;

    let fresh = |next: String| !next.contains("Compiling") && next.contains("Finished");
    assert!(fresh(cargo_build(&f.wt, &[])?), "Cargo does not track vendored sources");
    assert_eq!(f.clear(now), None);
    assert!(fresh(cargo_build(&f.wt, &[])?), "nothing it needs is gone");

    set_mtime(&f.wt.join("own/src/lib.rs"), now - HOUR)?;
    assert_eq!(f.clear(now).map(|done| done.copies), Some(2), "own and top go");
    let left = ["foo", "bar", "own", "top"].map(|name| library_folders(&f, name).ok());
    assert_eq!(left, [Some(1), Some(1), Some(0), Some(0)]);
    let next = cargo_build(&f.wt, &[])?;
    assert!(next.contains("Compiling own"), "{next}");
    assert!(
        !next.contains("Compiling foo") && !next.contains("Compiling bar"),
        "{next}"
    );
    Ok(())
}

#[test]
fn bug_462_another_workspace_that_builds_into_target_keeps_its_copies() -> Result<()> {
    for (place, lock_stays) in [("target/inner", true), ("target/inner", false), ("../outside", true)] {
        let f = Fixture::locked("old-copies-shared", &["app"])?;
        let old = made("app", "00000000000000a1", 1, &[], "1.0.0");
        f.unit(DEBUG, &old)?;
        registry(&f, "used", "1.0.0", "", "pub fn run() {}\n")?;
        let inner = f.wt.join(place);
        package(&inner, "inner", "0.1.0", "used = \"1\"\n")?;
        fs::write(inner.join("src/lib.rs"), "pub fn run() { used::run() }\n")?;
        let target = f.wt.join("target");
        let build = ["--target-dir", &target.to_string_lossy()];
        cargo_build(&inner, &build)?;
        let now = f.wt.join(DEBUG).metadata()?.modified()? + HOUR;
        set_mtime(&f.wt.join("src/lib.rs"), now - HOUR / 2)?;
        if !lock_stays {
            fs::remove_file(inner.join("Cargo.lock"))?;
        }

        assert_eq!(f.clear(now).map(|done| done.copies), Some(1), "{place} {lock_stays}");
        assert!(!f.has(DEBUG, &old)?);
        let next = cargo_build(&inner, &build)?;
        assert!(!next.contains("Compiling") && next.contains("Finished"), "{next}");
    }
    Ok(())
}

#[test]
fn a_lockfile_inside_target_alone_does_not_say_what_the_checkout_uses() -> Result<()> {
    let f = Fixture::locked("old-copies-only-inner", &["app"])?;
    let old = made("app", "00000000000000a1", 1, &[], "1.0.0");
    f.unit(DEBUG, &old)?;
    fs::create_dir_all(f.wt.join("target/inner"))?;
    fs::copy(f.wt.join("Cargo.lock"), f.wt.join("target/inner/Cargo.lock"))?;
    git(&f.wt, &["rm", "-q", "Cargo.lock"])?;
    publish(&f)?;
    assert_eq!(f.clear(fake_now()), None);
    assert!(f.has(DEBUG, &old)?);
    Ok(())
}

#[test]
fn bug_462_an_incomplete_source_list_keeps_every_copy() -> Result<()> {
    let f = Fixture::locked("old-copies-lists", &["app"])?;
    let old = made("app", "00000000000000a1", 1, &[], "1.0.0");
    let current = made("app", "00000000000000a2", 2, &[], "2.0.0");
    f.unit(DEBUG, &old)?;
    f.unit(DEBUG, &current)?;
    let nested = f.nested(DEBUG, &made("app", "00000000000000a3", 3, &[], "2.0.0"))?;
    let gone = "/home/me/.cargo/registry/src/index/app-1.0.0/src";
    for info in [
        f.wt.join(DEBUG).join("deps/app-00000000000000a2.d"),
        nested.join("out/app-00000000000000a3.d"),
    ] {
        let whole = fs::read_to_string(&info)?;
        let own = info.display();
        for broken in [
            String::new(),
            "# env-dep:HOME=/home/me\n".into(),
            "not a source list\n".into(),
            format!("{gone}/lib.rs:\n"),
            format!("{own}: {gone}/lib.rs\n"),
            format!("{own}: {gone}/lib.rs {gone}/a.rs\n\n{gone}/lib.rs:\n"),
            format!("{own}: {gone}/lib.rs {gone}/a.rs\n\n{gone}/lib.rs:\n{gone}/a.r"),
            format!("{own}: \n"),
            format!("/t/deps/other-00000000000000a9.d: {gone}/lib.rs\n\n{gone}/lib.rs:\n"),
            format!("{own}: {gone}/lib.rs\n\n/t/out.rlib: {gone}/a.rs\n\n{gone}/lib.rs:\n"),
        ] {
            fs::write(&info, &broken)?;
            assert_eq!(f.clear(fake_now()), None, "{broken:?}");
            assert!(f.has(DEBUG, &old)? && f.has(DEBUG, &current)?, "{broken:?}");
        }
        fs::write(&info, whole)?;
    }
    assert_eq!(f.clear(fake_now()).map(|done| done.copies), Some(1));
    assert!(!f.has(DEBUG, &old)? && f.has(DEBUG, &current)?);
    Ok(())
}

#[test]
fn bug_462_a_changed_source_counts_only_when_cargo_lists_it() -> Result<()> {
    let f = Fixture::locked("old-copies-tracked", &["own"])?;
    let own = Made {
        source: "src/lib.rs".into(),
        at: fake_now() - HOUR * 9,
        ..made("own", "00000000000000a1", 1, &[], "")
    };
    f.unit(DEBUG, &own)?;
    let info = f.wt.join(DEBUG).join(".fingerprint/own-00000000000000a1/dep-lib-own");
    let absolute = f.wt.join("src/lib.rs");
    let whole = encoded(&[(0, "src/lib.rs")]);
    let (cut_short, _) = whole.split_at(whole.len() - 8);
    let mut newer_format = whole.clone();
    newer_format.splice(5..6, [2]);
    let unproven = [
        Vec::new(),
        encoded(&[]),
        encoded(&[(1, "debug/build/own/out/lib.rs")]),
        encoded(&[(2, "src/lib.rs")]),
        cut_short.to_vec(),
        newer_format,
    ];
    let write = |bytes: &[u8]| -> Result<()> {
        fs::write(&info, bytes)?;
        set_mtime(&info, own.at)?;
        Ok(())
    };
    for bytes in unproven {
        write(&bytes)?;
        assert_eq!(f.clear(fake_now()), None, "{bytes:?}");
        assert!(f.has(DEBUG, &own)?, "{bytes:?}");
    }
    for bytes in [whole, encoded(&[(1, &absolute.to_string_lossy())])] {
        f.unit(DEBUG, &own)?;
        write(&bytes)?;
        assert_eq!(f.clear(fake_now()).map(|done| done.copies), Some(1), "{bytes:?}");
        assert!(!f.has(DEBUG, &own)?, "{bytes:?}");
    }
    Ok(())
}

#[test]
fn a_source_list_is_read_as_rustc_writes_it() {
    let own = Path::new("deps/app-1.d");
    let info = "/my\\ t/deps/app-1.d: src/a\\ b.rs src/c.rs\n\n/my\\ t/deps/libapp-1.rlib: src/a\\ b.rs src/c.rs\n\nsrc/a\\ b.rs:\nsrc/c.rs:\n\n# env-dep:X=1:\n";
    let sources = ["src/a b.rs", "src/c.rs"].map(PathBuf::from).to_vec();
    assert_eq!(super::super::sources::parse(info, own), Some(sources));
    for (path, expected) in [
        ("/h/registry/src/index/serde-1.0.0/src/lib.rs", true),
        ("/h/git/checkouts/remote-0123/abc/src/lib.rs", true),
        ("/w/crates/registry/src/feature/one/mod.rs", false),
        ("crates/registry/src/x/v-1/mod.rs", false),
        ("git/checkouts/mod.rs", false),
        ("/w/src/lib.rs", false),
    ] {
        assert_eq!(super::super::sources::downloaded(Path::new(path)), expected, "{path}");
    }
}
