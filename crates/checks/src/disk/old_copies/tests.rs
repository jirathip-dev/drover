use super::*;
use crate::scratch::ScratchDir;
use crate::shed::FakeLaneRunner;
use crate::test_support::disk::{fake_now, managed_worktree, set_mtime, set_tree_mtime};
use crate::test_support::git;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use anyhow::{anyhow, ensure, Result};
use std::fs::{self, File};
use std::process::{Command, Stdio};
use std::time::Duration;

mod contents;
mod foreign;
mod reuse;

const HOUR: Duration = Duration::from_hours(1);
const DEBUG: &str = "target/debug";
const OBJECT: &str = "0abfxjwi9qq9dnt6mbegukcun.1mio20j.rcgu.o";

struct Fixture {
    tmp: ScratchDir,
    wt: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Result<Self> {
        let tmp = ScratchDir::new(name)?;
        let wt = managed_worktree(&tmp, "demo", "issue-7")?;
        Ok(Self { tmp, wt })
    }

    fn locked(name: &str, packages: &[&str]) -> Result<Self> {
        let f = Self::new(name)?;
        let entry = |name: &&str| format!("[[package]]\nname = \"{name}\"\nversion = \"2.0.0\"\n");
        fs::write(f.wt.join("Cargo.lock"), packages.iter().map(entry).collect::<String>())?;
        fs::create_dir_all(f.wt.join("src"))?;
        fs::write(f.wt.join("src/lib.rs"), "")?;
        set_mtime(&f.wt.join("src/lib.rs"), fake_now() - HOUR * 5)?;
        publish(&f)?;
        Ok(f)
    }

    fn clear(&self, now: SystemTime) -> Option<OldCopies> {
        clear(&self.tmp, &self.wt, || Some(vec![]), now)
    }

    fn unit(&self, profile: &str, unit: &Made) -> Result<()> {
        let (dir, id) = (self.wt.join(profile), format!("{}-{}", unit.package, unit.hash));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(".cargo-lock"), "")?;
        let files = [
            (format!("deps/lib{id}.rlib"), "library".into()),
            (format!("deps/lib{id}.rmeta"), "metadata".into()),
            (format!("deps/{id}.d"), unit.info(&format!("deps/{id}.d"))),
            (format!("deps/{id}.{OBJECT}"), "object".into()),
        ];
        unit.write(&dir, &format!(".fingerprint/{id}"), &files)?;
        compiled_in(&self.wt, &dir.join(format!("deps/lib{id}.rmeta")), unit)
    }

    fn nested(&self, profile: &str, unit: &Made) -> Result<PathBuf> {
        let (dir, id) = (self.wt.join(profile), format!("{}-{}", unit.package, unit.hash));
        let home = format!("build/{}/{}", unit.package, unit.hash);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(".cargo-lock"), "")?;
        let files = [
            (format!("{home}/out/lib{id}.rlib"), "library".into()),
            (format!("{home}/out/{id}.d"), unit.info(&format!("{home}/out/{id}.d"))),
        ];
        unit.write(&dir, &format!("{home}/fingerprint"), &files)?;
        Ok(dir.join(home))
    }

    fn has(&self, profile: &str, unit: &Made) -> Result<bool> {
        let (dir, id) = (self.wt.join(profile), format!("{}-{}", unit.package, unit.hash));
        let mut places = vec![format!(".fingerprint/{id}")];
        places.extend(["d", OBJECT].map(|end| format!("deps/{id}.{end}")));
        places.extend(["rlib", "rmeta"].map(|end| format!("deps/lib{id}.{end}")));
        let left = places.iter().filter(|place| dir.join(place).exists()).count();
        ensure!(left == 0 || left == 5, "{} was partly removed: {left}", unit.hash);
        Ok(left == 5)
    }
}

#[derive(Clone)]
struct Made {
    package: &'static str,
    hash: &'static str,
    result: u64,
    deps: Vec<u64>,
    source: String,
    times: bool,
    at: SystemTime,
}

impl Made {
    fn info(&self, own: &str) -> String {
        format!(
            "/t/{own}: {0}\n\n/t/out.rlib: {0}\n\n{0}:\n\n# env-dep:HOME=/registry/src/a/b-1:\n",
            self.source
        )
    }

    fn tracked(&self) -> Vec<u8> {
        let own = !self.source.starts_with('/');
        encoded(own.then_some((0, self.source.as_str())).as_slice())
    }

    fn write(&self, profile: &Path, fingerprint: &str, files: &[(String, String)]) -> Result<()> {
        let deps: Vec<_> = self.deps.iter().map(|n| (1, "dep", false, n)).collect();
        let print = serde_json::json!({
            "rustc": 1, "features": "[]", "declared_features": "[]", "target": 1, "profile": 1, "path": 1,
            "deps": deps, "local": [{"CheckDepInfo": {"dep_info": "x", "checksum": !self.times}}], "rustflags": [],
            "config": 1, "compile_kind": 0,
        });
        let name = format!("lib-{}", self.package);
        let own = [
            (
                format!("{fingerprint}/{name}"),
                format!("{:016x}", self.result.swap_bytes()),
            ),
            (format!("{fingerprint}/{name}.json"), print.to_string()),
            (format!("{fingerprint}/dep-{name}"), String::new()),
        ];
        for (file, text) in own.iter().chain(files) {
            let path = profile.join(file);
            let folder = path.parent().ok_or_else(|| anyhow!("parent"))?;
            fs::create_dir_all(folder)?;
            fs::write(&path, text)?;
            if file.ends_with(&format!("/dep-{name}")) {
                fs::write(&path, self.tracked())?;
            }
            set_mtime(&path, self.at)?;
        }
        for (file, _) in own.iter().chain(files) {
            for folder in profile.join(file).ancestors().skip(1).take_while(|dir| *dir != profile) {
                set_mtime(folder, self.at)?;
            }
        }
        Ok(())
    }
}

fn encoded(files: &[(u8, &str)]) -> Vec<u8> {
    let number = |len: usize| u32::try_from(len).unwrap_or(u32::MAX).to_le_bytes();
    let mut info = vec![1, 0, 0, 0, 0xff, 1];
    info.extend(number(files.len()));
    for (kind, path) in files {
        info.push(*kind);
        info.extend(number(path.len()));
        info.extend(path.as_bytes());
        info.push(0);
    }
    info.extend(number(0));
    info
}

fn made(package: &'static str, hash: &'static str, result: u64, deps: &[u64], version: &str) -> Made {
    Made {
        package,
        hash,
        result,
        deps: deps.to_vec(),
        source: format!("/home/me/.cargo/registry/src/index/{package}-{version}/src/lib.rs"),
        times: true,
        at: fake_now() - HOUR * 3,
    }
}

fn compiled_in(root: &Path, metadata: &Path, unit: &Made) -> Result<()> {
    let source = root.canonicalize()?.join(&unit.source);
    let source = source.to_str().and_then(owners::recorded);
    let source = source.ok_or_else(|| anyhow!("the path is not text"))?;
    fs::write(metadata, [&b"metadata"[..], &source, &[owners::STRING_END]].concat())?;
    set_mtime(metadata, unit.at)
}

fn cargo(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO"));
    command.arg("build").args(args).current_dir(dir);
    command.env("RUSTC_WRAPPER", "").env("CARGO_TERM_COLOR", "never");
    command
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env_remove("CARGO_PROFILE_DEV_DEBUG");
    command
}

fn finish(command: &mut Command) -> Result<String> {
    let out = command.output()?;
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    ensure!(out.status.success(), "{text}");
    Ok(text)
}

fn cargo_build(dir: &Path, args: &[&str]) -> Result<String> {
    finish(cargo(dir, args).arg("--offline"))
}

fn package(dir: &Path, name: &str, version: &str, deps: &str) -> Result<()> {
    fs::create_dir_all(dir.join("src"))?;
    let manifest =
        format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n[dependencies]\n{deps}");
    fs::write(dir.join("Cargo.toml"), manifest)?;
    Ok(())
}

fn publish(f: &Fixture) -> Result<()> {
    git(&f.wt, &["add", "-A"])?;
    git(&f.wt, &["commit", "-q", "-m", "change"])?;
    git(&f.wt, &["update-ref", "refs/remotes/origin/issue-7", "HEAD"])?;
    Ok(())
}

fn vendor(sources: &Path, config: &Path, name: &str, version: &str, deps: &str, code: &str) -> Result<()> {
    let dir = sources.join(format!("{name}-{version}"));
    package(&dir, name, version, deps)?;
    fs::write(dir.join("src/lib.rs"), code)?;
    let sum = serde_json::json!({"files": {}, "package": "0".repeat(64)});
    fs::write(dir.join(".cargo-checksum.json"), sum.to_string())?;
    fs::create_dir_all(config)?;
    let replaced = "[source.crates-io]\nreplace-with = \"local\"\n[source.local]\ndirectory = ";
    let sources = serde_json::to_string(sources)?;
    fs::write(config.join("config.toml"), format!("{replaced}{sources}\n"))?;
    Ok(())
}

fn registry(f: &Fixture, name: &str, version: &str, deps: &str, code: &str) -> Result<()> {
    let (sources, config) = (f.tmp.join("registry/src/local"), f.tmp.join(".cargo"));
    vendor(&sources, &config, name, version, deps, code)
}

fn vendored(f: &Fixture, name: &str, version: &str, deps: &str, code: &str) -> Result<()> {
    vendor(&f.wt.join("vendor"), &f.wt.join(".cargo"), name, version, deps, code)
}

fn library_folders(f: &Fixture, package: &str) -> Result<usize> {
    let prefix = format!("lib{package}-");
    let mut dirs = vec![f.wt.join(DEBUG)];
    let mut found = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            found += usize::from(name.starts_with(&prefix) && name.ends_with(".rlib"));
            if path.is_dir() {
                dirs.push(path);
            }
        }
    }
    Ok(found)
}

#[test]
fn bug_462_the_replaced_copy_of_a_crate_goes_and_the_next_build_compiles_nothing() -> Result<()> {
    let f = Fixture::new("old-copies-cargo")?;
    for version in ["0.1.0", "0.2.0"] {
        registry(
            &f,
            "changed",
            version,
            "same = \"0.1\"\n",
            "pub fn run() { same::run() }\n",
        )?;
    }
    registry(&f, "same", "0.1.0", "", "pub fn run() {}\n")?;
    package(&f.wt, "top", "0.1.0", "changed = \"=0.1.0\"\n")?;
    fs::write(f.wt.join("src/main.rs"), "fn main() { changed::run() }\n")?;
    let now = f.wt.join(".git").metadata()?.modified()?;
    set_tree_mtime(&f.wt.join("src"), now - HOUR * 5)?;
    cargo_build(&f.wt, &[])?;
    set_tree_mtime(&f.wt.join("target"), now - HOUR * 4)?;

    package(&f.wt, "top", "0.1.0", "changed = \"=0.2.0\"\n")?;
    let second = cargo_build(&f.wt, &[])?;
    assert!(
        second.contains("Compiling changed v0.2.0") && !second.contains("Compiling same"),
        "{second}"
    );
    publish(&f)?;
    assert_eq!((library_folders(&f, "changed")?, library_folders(&f, "same")?), (2, 1));

    let trees = GitWorktreeManager {
        work_dir: f.tmp.to_path_buf(),
    };
    let lanes = FakeLaneRunner::new();
    let done = trees
        .clear_old_copies("demo", 7, &lanes)
        .ok_or_else(|| anyhow!("nothing was removed"))?;
    assert_eq!(
        (done.copies, done.profiles.as_slice()),
        (2, &["demo/issue-7/target/debug".to_owned()][..])
    );
    assert!(done.bytes > 0);
    assert_eq!((library_folders(&f, "changed")?, library_folders(&f, "same")?), (1, 1));

    let next = cargo_build(&f.wt, &[])?;
    assert!(!next.contains("Compiling") && next.contains("Finished"), "{next}");
    assert_eq!(trees.clear_old_copies("demo", 7, &lanes), None);
    Ok(())
}

#[test]
fn bug_462_commands_that_take_turns_keep_their_copies_until_the_source_changes() -> Result<()> {
    let f = Fixture::new("old-copies-turns")?;
    let manifest = "[workspace]\nresolver = \"2\"\nmembers = [\"app\", \"other\", \"dep\"]\n";
    fs::write(f.wt.join("Cargo.toml"), manifest)?;
    package(&f.wt.join("app"), "app", "0.1.0", "dep = { path = \"../dep\" }\n")?;
    let extra = "dep = { path = \"../dep\", features = [\"extra\"] }\n";
    package(&f.wt.join("other"), "other", "0.1.0", extra)?;
    package(&f.wt.join("dep"), "dep", "0.1.0", "[features]\nextra = []\n")?;
    let now = f.wt.join(".git").metadata()?.modified()?;
    for (name, code) in [
        ("app", "pub fn a() { dep::d() }"),
        ("other", ""),
        ("dep", "pub fn d() {}"),
    ] {
        fs::write(f.wt.join(name).join("src/lib.rs"), code)?;
        set_tree_mtime(&f.wt.join(name), now - HOUR * 5)?;
    }
    let app = ["-p", "app"];
    cargo_build(&f.wt, &app)?;
    set_tree_mtime(&f.wt.join("target"), now - HOUR * 4)?;
    cargo_build(&f.wt, &["--workspace"])?;
    let again = cargo_build(&f.wt, &app)?;
    assert!(!again.contains("Compiling"), "{again}");
    publish(&f)?;
    assert_eq!((library_folders(&f, "app")?, library_folders(&f, "dep")?), (2, 2));

    assert_eq!(f.clear(now + HOUR), None, "each command still uses its copy");
    for command in [&app[..], &["--workspace"]] {
        let next = cargo_build(&f.wt, command)?;
        assert!(!next.contains("Compiling"), "{next}");
    }

    set_tree_mtime(&f.wt.join("target"), now - HOUR * 4)?;
    set_mtime(&f.wt.join("app/src/lib.rs"), now - HOUR * 3)?;
    assert_eq!(f.clear(now).map(|done| done.copies), Some(2));
    assert_eq!((library_folders(&f, "app")?, library_folders(&f, "dep")?), (0, 2));
    let next = cargo_build(&f.wt, &app)?;
    assert!(
        next.contains("Compiling app") && !next.contains("Compiling dep"),
        "{next}"
    );
    Ok(())
}

#[test]
fn only_a_copy_that_cargo_cannot_use_again_goes() -> Result<()> {
    let f = Fixture::locked("old-copies-rules", &["app", "dep", "cross", "own"])?;
    let gone_version = made("dep", "00000000000000b1", 11, &[], "1.0.0");
    let built_with_it = made("app", "00000000000000a1", 1, &[11, 12], "2.0.0");
    let locked = made("dep", "00000000000000b2", 12, &[], "2.0.0");
    let other_features = made("dep", "00000000000000b3", 13, &[], "2.0.0");
    let newest = made("app", "00000000000000a2", 2, &[12], "2.0.0");
    let unknown_dep = made("app", "00000000000000a3", 3, &[99], "2.0.0");
    let own = |hash, result, times, hours_ago| Made {
        source: "src/lib.rs".into(),
        times,
        at: fake_now() - HOUR * hours_ago,
        ..made("own", hash, result, &[], "")
    };
    let edited = own("00000000000000c1", 21, true, 9);
    let current = own("00000000000000c2", 22, true, 3);
    let by_content = own("00000000000000c3", 23, false, 9);
    let nowhere = Made {
        source: "elsewhere/registry/src/deep/v-1.rs".into(),
        ..own("00000000000000c4", 24, true, 9)
    };
    let stays = [
        &locked,
        &other_features,
        &newest,
        &unknown_dep,
        &current,
        &by_content,
        &nowhere,
    ];
    for unit in stays.into_iter().chain([&gone_version, &built_with_it, &edited]) {
        f.unit(DEBUG, unit)?;
    }
    let (triple, tool) = ("target/wasm32-wasip2/debug", "target/tool/target/debug");
    let cross = made("cross", "00000000000000f1", 51, &[1], "2.0.0");
    f.unit(triple, &cross)?;
    f.unit(tool, &gone_version)?;
    fs::copy(f.wt.join("Cargo.lock"), f.wt.join("target/tool/Cargo.lock"))?;

    let done = f.clear(fake_now()).ok_or_else(|| anyhow!("nothing was removed"))?;
    assert_eq!((done.copies, done.profiles.len()), (4, 2));
    assert_eq!(done.event()["old_copies"], 4);
    assert!(done.bytes > 0 && done.event()["bytes"] == done.bytes);
    for unit in [&gone_version, &built_with_it, &edited] {
        assert!(!f.has(DEBUG, unit)?, "{}", unit.hash);
    }
    assert!(!f.has(triple, &cross)?);
    for unit in stays {
        assert!(f.has(DEBUG, unit)?, "{}", unit.hash);
    }
    assert!(f.has(tool, &gone_version)?, "it has a lockfile of its own");
    let evicted = fs::read_dir(&*f.tmp)?.flatten().count();
    assert_eq!(evicted, 1, "the private directory is gone");
    Ok(())
}

#[test]
fn bug_462_one_file_cargo_did_not_write_keeps_the_whole_copy() -> Result<()> {
    let f = Fixture::locked("old-copies-strangers", &["app"])?;
    let old = made("app", "00000000000000a0", 1, &[], "1.0.0");
    f.unit(DEBUG, &old)?;
    let keep = |dir: &Path, name: &str| -> Result<PathBuf> {
        let path = dir.join(name);
        let folder = path.parent().ok_or_else(|| anyhow!("parent"))?;
        fs::create_dir_all(folder)?;
        fs::write(&path, "keep")?;
        set_mtime(&path, old.at)?;
        set_mtime(folder, old.at)?;
        Ok(path)
    };
    let finished = keep(&f.wt.join(DEBUG), "app")?;
    let mut kept = Vec::new();
    for (hash, name) in [
        ("00000000000000b1", "deps/notes-HASH.backup/keep.txt"),
        ("00000000000000b2", "deps/app-HASH.backup/keep.txt"),
        ("00000000000000b3", "deps/app-HASH.rlib/keep.txt"),
        ("00000000000000b4", "deps/app-HASH.txt"),
        ("00000000000000b5", "deps/libother-HASH.rlib"),
        ("00000000000000b6", "examples/notes-HASH"),
        ("00000000000000b7", "build/other-HASH/output"),
        ("00000000000000b8", "deps/app-HASH.backup.rcgu.o"),
        ("00000000000000b9", "deps/app-HASH"),
        ("00000000000000ba", "examples/libapp-HASH.rlib"),
        ("00000000000000bb", "build/app-HASH/output"),
        ("00000000000000bc", ".fingerprint/app-HASH/notes.txt"),
    ] {
        let unit = made("app", hash, 1, &[], "1.0.0");
        f.unit(DEBUG, &unit)?;
        kept.push((unit, keep(&f.wt.join(DEBUG), &name.replace("HASH", hash))?));
    }

    assert_eq!(f.clear(fake_now()).map(|done| done.copies), Some(1));
    assert!(!f.has(DEBUG, &old)? && finished.is_file());
    for (unit, stranger) in kept {
        assert!(stranger.is_file() && f.has(DEBUG, &unit)?, "{}", stranger.display());
    }
    Ok(())
}

#[test]
fn a_folder_in_use_or_one_that_cannot_be_read_keeps_every_copy() -> Result<()> {
    let f = Fixture::locked("old-copies-busy", &["app"])?;
    let old = made("app", "00000000000000a1", 1, &[], "1.0.0");
    f.unit(DEBUG, &old)?;
    f.unit(DEBUG, &made("app", "00000000000000a2", 2, &[], "2.0.0"))?;
    let now = fake_now();
    let kept = |lanes: Option<Vec<PathBuf>>| -> Result<bool> {
        Ok(clear(&f.tmp, &f.wt, || lanes, now).is_none() && f.has(DEBUG, &old)?)
    };

    assert!(kept(Some(vec![f.wt.join("crates")]))?, "a lane works in it");
    assert!(kept(None)?, "the lanes could not be listed");

    let mut process = Command::new("sleep")
        .arg("60")
        .current_dir(&f.wt)
        .stdout(Stdio::null())
        .spawn()?;
    let result = kept(Some(vec![]));
    process.kill()?;
    process.wait()?;
    assert!(result?, "a process works in it");

    let lock = File::options().write(true).open(f.wt.join(DEBUG).join(".cargo-lock"))?;
    lock.lock()?;
    assert!(kept(Some(vec![]))?, "cargo holds its lock");
    drop(lock);

    fs::write(f.wt.join("draft.rs"), "local")?;
    assert!(kept(Some(vec![]))?, "it has uncommitted work");
    fs::remove_file(f.wt.join("draft.rs"))?;

    let library = f.wt.join(DEBUG).join("deps/libapp-00000000000000a1.rlib");
    set_mtime(&library, now)?;
    assert!(kept(Some(vec![]))?, "a file of the copy just changed");
    set_mtime(&library, old.at)?;

    assert_eq!(f.clear(now).map(|done| done.copies), Some(1));
    assert!(!f.has(DEBUG, &old)?);
    Ok(())
}

#[test]
fn bug_462_an_incomplete_fingerprint_or_no_lockfile_keeps_every_copy() -> Result<()> {
    let f = Fixture::locked("old-copies-incomplete", &["app"])?;
    let old = made("app", "00000000000000a1", 1, &[], "1.0.0");
    f.unit(DEBUG, &old)?;
    f.unit(DEBUG, &made("app", "00000000000000a2", 2, &[], "2.0.0"))?;
    let now = fake_now();
    let kept = || -> Result<bool> { Ok(f.clear(now).is_none() && f.has(DEBUG, &old)?) };

    let folder = f.wt.join(DEBUG).join(".fingerprint/app-00000000000000a2");
    for (file, broken) in [
        ("lib-app.json", Some("{}")),
        ("lib-app", Some("")),
        ("lib-app", Some("0123")),
        ("lib-app", Some("not a hash value")),
        ("lib-app", None),
        ("lib-app.json", None),
    ] {
        let path = folder.join(file);
        let text = fs::read_to_string(&path)?;
        match broken {
            Some(broken) => fs::write(&path, broken)?,
            None => fs::remove_file(&path)?,
        }
        assert!(kept()?, "{file} holds {broken:?}");
        fs::write(&path, text)?;
    }
    fs::copy(folder.join("lib-app.json"), folder.join("doc-lib-app.json"))?;
    assert!(kept()?, "two fingerprints share a folder");
    fs::remove_file(folder.join("doc-lib-app.json"))?;
    let lost = f.nested(DEBUG, &made("app", "00000000000000a4", 4, &[], "2.0.0"))?;
    fs::remove_dir_all(lost.join("fingerprint"))?;
    assert!(kept()?, "a library has no fingerprint");
    fs::remove_dir_all(lost.join("out"))?;
    fs::create_dir(lost.join("out"))?;

    let lock = f.wt.join("Cargo.lock");
    let text = fs::read_to_string(&lock)?;
    let dangling = format!("{text}dependencies = [\"dep 1.0.0\"]\n");
    for broken in ["package = 1", "", "version = 4", "package = []", &dangling] {
        fs::write(&lock, broken)?;
        publish(&f)?;
        assert!(kept()?, "the lockfile holds {broken:?}");
    }
    git(&f.wt, &["rm", "-q", "Cargo.lock"])?;
    publish(&f)?;
    assert!(kept()?, "there is no lockfile");
    fs::write(
        &lock,
        format!("{text}dependencies = [\"app 2.0.0 (registry)\", \"app\"]\n"),
    )?;
    publish(&f)?;
    fs::create_dir_all(f.wt.join(DEBUG).join(".fingerprint/app-00000000000000a3"))?;

    assert_eq!(f.clear(now).map(|done| done.copies), Some(1));
    assert!(!f.has(DEBUG, &old)?);
    Ok(())
}

#[test]
fn bug_462_a_crate_that_only_includes_a_registry_file_stays() -> Result<()> {
    let f = Fixture::new("old-copies-include")?;
    let input = f.tmp.join("registry/src/local/extra-1.2.3/data.txt");
    fs::create_dir_all(input.parent().ok_or_else(|| anyhow!("parent"))?)?;
    fs::write(&input, "data")?;
    package(&f.wt, "top", "0.1.0", "")?;
    let code = format!("pub const DATA: &str = include_str!({input:?});\n");
    fs::write(f.wt.join("src/lib.rs"), code)?;
    cargo_build(&f.wt, &[])?;
    let now = f.wt.join(DEBUG).metadata()?.modified()?;
    publish(&f)?;

    assert_eq!(f.clear(now + HOUR), None);
    let next = cargo_build(&f.wt, &[])?;
    assert!(!next.contains("Compiling") && next.contains("Finished"), "{next}");
    Ok(())
}
