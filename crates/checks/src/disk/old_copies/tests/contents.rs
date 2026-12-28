use super::*;

const RELEASE: &str = "target/release";

fn old(hash: &'static str) -> Made {
    made("app", hash, 1, &[], "1.0.0")
}

fn bundle(id: &str, made: &str) -> [String; 3] {
    [
        format!("{id}/Contents/Info.plist"),
        format!("{id}/Contents/Resources/DWARF/{made}"),
        format!("{id}/Contents/Resources/Relocations/aarch64/{made}.yml"),
    ]
}

fn fill(home: &Path, files: &[String]) -> Result<()> {
    for path in files.iter().map(|file| home.join(file)) {
        fs::create_dir_all(path.parent().ok_or_else(|| anyhow!("parent"))?)?;
        fs::write(path, "text")?;
    }
    set_tree_mtime(home, fake_now() - HOUR * 3)
}

#[test]
fn bug_462_a_directory_goes_only_when_cargo_wrote_everything_in_it() -> Result<()> {
    let f = Fixture::locked("old-copies-contents", &["app"])?;
    let clean = f.nested(DEBUG, &old("00000000000000a0"))?;
    fill(&clean, &bundle("out/libapp.dylib.dSYM", "libapp.dylib"))?;
    let object = |middle: &str| format!("out/app.{middle}.rcgu.o");
    let written = ["0abfxjwi9qq9dnt6mbegukcun.1mio20j", "app.ba449abe66c667f-cgu.11"].map(object);
    fill(&clean, &written)?;
    fill(&clean, &["out/app.d".into(), "out/libapp.dylib".into()])?;

    let mut kept = Vec::new();
    for (hash, note) in [
        ("00000000000000a1", "out/notes.txt"),
        ("00000000000000a2", "out/libapp.dylib.dSYM/Contents/notes.txt"),
        ("00000000000000a3", "out/libapp.rlib/notes.txt"),
        ("00000000000000a4", "run/notes.txt"),
        ("00000000000000a5", "fingerprint/dep-lib-app/notes.txt"),
        ("00000000000000a6", "out/mine/notes.txt"),
        ("00000000000000a7", "out/app.backup.rcgu.o"),
        ("00000000000000a8", "run/stdout"),
        ("00000000000000a9", "out/app.my.backup.rcgu.o"),
        ("00000000000000aa", "out/app.other.ba449abe66c6676f-cgu.0.rcgu.o"),
        ("00000000000000ab", "out/app.app.notes-cgu.0.rcgu.o"),
        ("00000000000000ac", "out/app.app.ba449abe66c6676f-cgu.x.rcgu.o"),
        ("00000000000000ad", "out/app"),
        ("00000000000000ae", "out/app.rlib"),
        ("00000000000000af", "out/app.dSYM/Contents/Info.plist"),
    ] {
        let home = f.nested(DEBUG, &old(hash))?;
        if note.starts_with("fingerprint") {
            fs::remove_file(home.join("fingerprint/dep-lib-app"))?;
        }
        fill(&home, &[note.into()])?;
        kept.push(home.join(note));
    }

    assert_eq!(f.clear(fake_now()).map(|done| done.copies), Some(1));
    assert!(!clean.exists());
    for path in kept {
        assert!(path.is_file(), "{}", path.display());
    }
    Ok(())
}

#[test]
fn bug_462_a_directory_in_the_older_layout_also_needs_every_file_to_be_known() -> Result<()> {
    let f = Fixture::locked("old-copies-contents-flat", &["app"])?;
    let clean = old("00000000000000b0");
    f.unit(RELEASE, &clean)?;
    let id = "libapp-00000000000000b0.dylib";
    fill(&f.wt.join(RELEASE).join("deps"), &bundle(&format!("{id}.dSYM"), id))?;

    let mut kept = Vec::new();
    for (hash, note) in [
        ("00000000000000b1", "build/app-00000000000000b1/out/notes.txt"),
        ("00000000000000b2", "deps/libapp-00000000000000b2.dylib.dSYM/notes.txt"),
    ] {
        let unit = old(hash);
        f.unit(RELEASE, &unit)?;
        fill(&f.wt.join(RELEASE), &[note.into()])?;
        kept.push((unit, f.wt.join(RELEASE).join(note)));
    }

    assert_eq!(f.clear(fake_now()).map(|done| done.copies), Some(1));
    assert!(!f.has(RELEASE, &clean)?);
    for (unit, note) in kept {
        assert!(note.is_file() && f.has(RELEASE, &unit)?, "{}", note.display());
    }
    Ok(())
}
