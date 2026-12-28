use super::*;
use std::os::unix::fs::symlink;
use std::sync::mpsc;
use std::thread;

const GENERATES: &str = r#"fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("build_script_build"), "generated").unwrap();
    std::fs::write(out.join("build_script_build.d"), "/registry/src/index/top-9.9.9/build.rs:\n").unwrap();
}
"#;

fn named(dir: &Path, name: &str) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![dir.to_path_buf()];
    let mut found = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().is_some_and(|file| file == name) {
                found.push(path);
            }
        }
    }
    Ok(found)
}

#[test]
fn bug_462_files_a_build_script_generated_stay_whatever_their_names() -> Result<()> {
    for (name, script, copies) in [("generates", GENERATES, 2), ("silent", "fn main() {}\n", 3)] {
        let f = Fixture::new(&format!("old-copies-{name}"))?;
        package(&f.wt, "top", "0.1.0", "")?;
        fs::write(f.wt.join("src/lib.rs"), "pub fn run() {}\n")?;
        fs::write(f.wt.join("build.rs"), script)?;
        let now = f.wt.join(".git").metadata()?.modified()?;
        for source in ["src/lib.rs", "build.rs", "Cargo.toml"] {
            set_mtime(&f.wt.join(source), now - HOUR * 5)?;
        }
        cargo_build(&f.wt, &[])?;
        publish(&f)?;
        let build = f.wt.join(DEBUG).join("build");
        set_tree_mtime(&f.wt.join("target"), now - HOUR * 4)?;
        let mut generated = named(&build, "build_script_build")?;
        generated.retain(|file| fs::read(file).is_ok_and(|text| text == b"generated"));
        assert_eq!(f.clear(now), None, "{name}: every copy is current");

        set_mtime(&f.wt.join("build.rs"), now - HOUR * 3)?;
        assert_eq!(f.clear(now).map(|done| done.copies), Some(copies), "{name}");
        assert_eq!(generated.len(), usize::from(name == "generates"));
        for file in generated {
            assert!(file.is_file(), "{}", file.display());
        }
        assert_eq!(named(&build, "root-output")?.len(), usize::from(name == "generates"));
    }
    Ok(())
}

#[test]
fn bug_462_a_workspace_at_the_root_of_target_keeps_its_copies() -> Result<()> {
    let f = Fixture::locked("old-copies-target-root", &["app"])?;
    let old = made("app", "00000000000000a1", 1, &[], "1.0.0");
    f.unit(DEBUG, &old)?;
    registry(&f, "inner", "1.0.0", "", "pub fn run() {}\n")?;
    let own = f.wt.join("target");
    package(&own, "own", "0.1.0", "inner = \"1\"\n")?;
    fs::write(own.join("src/lib.rs"), "pub fn run() { inner::run() }\n")?;
    cargo_build(&own, &[])?;
    let now = own.join(DEBUG).metadata()?.modified()? + HOUR;

    assert_eq!(f.clear(now), None);
    let next = cargo_build(&own, &[])?;
    assert!(!next.contains("Compiling") && next.contains("Finished"), "{next}");

    fs::remove_file(own.join("Cargo.lock"))?;
    assert_eq!(f.clear(now).map(|done| done.copies), Some(1), "only the old copy goes");
    assert!(!f.has(DEBUG, &old)?);
    let next = cargo_build(&own, &[])?;
    assert!(!next.contains("Compiling") && next.contains("Finished"), "{next}");
    Ok(())
}

#[test]
fn bug_462_a_pipe_or_link_in_place_of_a_file_is_never_read() -> Result<()> {
    let f = Fixture::locked("old-copies-special", &["app"])?;
    let old = made("app", "00000000000000a1", 1, &[], "1.0.0");
    f.unit(DEBUG, &old)?;
    f.unit(DEBUG, &made("app", "00000000000000a2", 2, &[], "2.0.0"))?;
    let nested = f.nested(DEBUG, &made("app", "00000000000000a3", 3, &[], "2.0.0"))?;
    let finishes = || -> Result<Option<OldCopies>> {
        let (tmp, wt, now) = (f.tmp.to_path_buf(), f.wt.clone(), fake_now());
        let (send, done) = mpsc::channel();
        thread::spawn(move || send.send(clear(&tmp, &wt, || Some(vec![]), now)));
        Ok(done.recv_timeout(Duration::from_secs(60))?)
    };

    let aside = f.tmp.join("aside");
    let flat = f.wt.join(DEBUG);
    for path in [
        f.wt.join("Cargo.lock"),
        flat.join(".fingerprint/app-00000000000000a2/lib-app"),
        flat.join(".fingerprint/app-00000000000000a2/lib-app.json"),
        flat.join("deps/app-00000000000000a2.d"),
        nested.join("fingerprint/lib-app"),
        nested.join("fingerprint/lib-app.json"),
        nested.join("out/app-00000000000000a3.d"),
    ] {
        fs::rename(&path, &aside)?;
        ensure!(Command::new("mkfifo").arg(&path).status()?.success(), "mkfifo");
        assert_eq!(finishes()?, None, "{} is a pipe", path.display());
        fs::remove_file(&path)?;
        symlink(&aside, &path)?;
        assert_eq!(finishes()?, None, "{} is a link", path.display());
        fs::remove_file(&path)?;
        fs::rename(&aside, &path)?;
        assert!(f.has(DEBUG, &old)?, "{}", path.display());
    }

    assert_eq!(finishes()?.map(|done| done.copies), Some(1));
    assert!(!f.has(DEBUG, &old)?);
    Ok(())
}

#[test]
fn bug_462_a_workspace_with_the_same_package_name_keeps_its_copies() -> Result<()> {
    for (source, code) in [("src/lib.rs", "pub fn run() {}\n"), ("src/main.rs", "fn main() {}\n")] {
        let f = Fixture::new("old-copies-namesake")?;
        let outside = f.tmp.join("outside");
        for (dir, version) in [(&outside, "1.0.0"), (&f.wt, "2.0.0")] {
            package(dir, "app", version, "")?;
            fs::write(dir.join(source), code)?;
        }
        let target = f.wt.join("target");
        let build = ["--target-dir", &target.to_string_lossy()];
        cargo_build(&outside, &build)?;
        cargo_build(&f.wt, &[])?;
        publish(&f)?;
        let now = f.wt.join(DEBUG).metadata()?.modified()? + HOUR;
        set_mtime(&f.wt.join(source), now - HOUR / 2)?;

        assert_eq!(f.clear(now).map(|done| done.copies), Some(1), "only the checkout's own");
        let next = cargo_build(&outside, &build)?;
        assert!(!next.contains("Compiling") && next.contains("Finished"), "{next}");
        let next = cargo_build(&f.wt, &[])?;
        assert!(next.contains("Compiling app v2.0.0"), "{next}");
    }
    Ok(())
}
