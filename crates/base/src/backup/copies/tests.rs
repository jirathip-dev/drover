use super::{folder_in, implied_by, Replicator, Uses};
use crate::scratch::ScratchDir;
use anyhow::{anyhow, Result};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

const CONFIG: &str = "/data/alice/.config/drover/backup/litestream.yml";

fn uses(config: &str, line: &str) -> Option<Uses> {
    let config = Path::new(config);
    Replicator::parse(line).map(|r| r.uses(config))
}

#[test]
fn only_a_litestream_with_nothing_but_this_settings_file_is_surely_a_copy() {
    for ours in [
        format!("  71 litestream       litestream replicate -config {CONFIG}"),
        format!("71 litestream /opt/my tools/litestream replicate --config={CONFIG}"),
    ] {
        assert_eq!(uses(CONFIG, &ours), Some(Uses::Surely), "{ours}");
    }
    for unclear in [
        format!("71 litestream litestream replicate -config {CONFIG} -log-level debug"),
        format!("71 litestream litestream replicate -once -config {CONFIG}"),
        format!("71 litestream litestream replicate -exec run -config {CONFIG} --once"),
        format!("71 litestream litestream replicate -config {CONFIG} --"),
        format!("71 litestream litestream replicate --config={CONFIG} --"),
        format!("71 litestream litestream replicate -once -config {CONFIG} -- "),
    ] {
        assert_eq!(uses(CONFIG, &unclear), Some(Uses::Likely), "{unclear}");
    }
    for other in [
        format!("71 litestream litestream replicate -config {CONFIG}.bak"),
        format!("71 litestream litestream replicate -config {CONFIG} old"),
        format!("71 litestream litestream replicate -config {CONFIG} -old"),
        format!("71 litestream litestream replicate -config {CONFIG} old -once"),
        format!("71 litestream litestream replicate -config {CONFIG} old --"),
        format!("71 litestream litestream replicate -config {CONFIG} --old"),
        format!("71 litestream litestream replicate -config {CONFIG} "),
        format!("71 litestream litestream replicate -config /mnt{CONFIG}"),
        "71 litestream litestream replicate -config /data/alice/other.yml".to_string(),
        "71 litestream litestream replicate /data/alice/a.db s3://bucket/a".to_string(),
    ] {
        assert_eq!(uses(CONFIG, &other), Some(Uses::No), "{other}");
    }
    for unrelated in [
        format!("71 litestream litestream restore -config {CONFIG} /data/alice/replicate"),
        format!("71 zsh /bin/zsh -c litestream replicate -config {CONFIG}"),
        format!("71 vim vim litestream replicate -config {CONFIG}"),
        "71 litestream (litestream)".to_string(),
    ] {
        assert_eq!(uses(CONFIG, &unrelated), None, "{unrelated}");
    }
}

#[test]
fn a_settings_path_with_spaces_is_matched_whole() {
    let spaced = "/data/alice/my files/l.yml";
    let line = |path: &str| format!("71 litestream litestream replicate -config {path}");
    assert_eq!(uses(spaced, &line(spaced)), Some(Uses::Surely));
    assert_eq!(uses(spaced, &line("/data/alice/my")), Some(Uses::No));
    assert_eq!(uses("/data/alice/my", &line(spaced)), Some(Uses::No));
}

#[test]
fn a_copy_is_known_by_its_file_and_not_by_its_path() -> Result<()> {
    let dir = ScratchDir::new("backup-copy-names")?;
    let config = dir.join("litestream.yml");
    let (sub, closed) = (dir.join("sub"), dir.join("closed"));
    std::fs::create_dir(&sub)?;
    std::fs::create_dir(&closed)?;
    std::fs::write(&config, "")?;
    std::fs::write(sub.join("litestream.yml"), "")?;
    std::fs::hard_link(&config, dir.join("hard.yml"))?;
    symlink(&config, dir.join("linked.yml"))?;
    symlink("round.yml", dir.join("round.yml"))?;
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000))?;
    let uses = |arguments: &str, works_in: Option<&Path>| -> Result<Uses> {
        let line = format!("71 litestream litestream replicate {arguments}");
        let mut copy = Replicator::parse(&line).ok_or_else(|| anyhow!("no litestream: {line}"))?;
        copy.works_in = works_in.map(Path::to_path_buf);
        Ok(copy.uses(&config))
    };
    let full = |name: &str| format!("-config {}", dir.join(name).display());
    let here: Option<&Path> = Some(&dir);
    let there: Option<&Path> = Some(&sub);
    for (arguments, works_in, want) in [
        (full("hard.yml"), None, Uses::Surely),
        (full("linked.yml"), None, Uses::Surely),
        (full("hard.yml -once"), None, Uses::Likely),
        (full("sub/litestream.yml"), None, Uses::No),
        (full("round.yml"), None, Uses::Unknown),
        (full("closed/litestream.yml"), None, Uses::Unknown),
        ("-config litestream.yml".to_string(), here, Uses::Surely),
        ("-config=../hard.yml".to_string(), there, Uses::Surely),
        ("-config litestream.yml -once".to_string(), here, Uses::Likely),
        ("-config litestream.yml".to_string(), there, Uses::No),
        ("-config litestream.yml".to_string(), None, Uses::Unknown),
    ] {
        assert_eq!(uses(&arguments, works_in)?, want, "{arguments} in {works_in:?}");
    }
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
fn a_home_folder_that_litestream_expands_is_found_but_not_sure() {
    let config = crate::backup::config_path();
    let line = "71 litestream litestream replicate -config=~/.config/drover/backup/litestream.yml";
    let copy = Replicator::parse(line);
    assert_eq!(copy.map(|r| r.uses(&config)), Some(Uses::Likely));
}

#[test]
fn a_copy_that_names_no_settings_is_judged_by_its_environment() {
    let uses = |arguments: &str, environment: &str| {
        let copy = Replicator::parse(&format!("71 litestream litestream replicate{arguments}"));
        copy.map(|mut r| {
            r.implied = implied_by(environment);
            r.uses(Path::new(CONFIG))
        })
    };
    let ps = |set: &str| format!("litestream replicate HOME=/data/alice{set} PATH=/bin:/my tools TERM=dumb\n");
    for arguments in ["", " -once"] {
        for (environment, want) in [
            (ps(""), Uses::No),
            (ps(&format!(" LITESTREAM_CONFIG={CONFIG}")), Uses::Likely),
            (ps(&format!(" LITESTREAM_CONFIG={CONFIG}.bak")), Uses::No),
            (ps(" LITESTREAM_CONFIG=litestream.yml"), Uses::Unknown),
            (format!("\0PATH=/bin\0LITESTREAM_CONFIG={CONFIG}\0A=b\0"), Uses::Likely),
            (format!("\0PATH=/bin\0LITESTREAM_CONFIG={CONFIG} old\0"), Uses::Likely),
            ("\0PATH=/bin\0".to_string(), Uses::No),
            ("litestream replicate".to_string(), Uses::Unknown),
        ] {
            assert_eq!(uses(arguments, &environment), Some(want), "{arguments} {environment:?}");
        }
    }
    assert_eq!(uses(" /data/alice/a.db s3://bucket/a", ""), Some(Uses::No));
}

#[test]
fn a_path_through_a_link_and_back_is_read_as_litestream_reads_it() -> Result<()> {
    let dir = ScratchDir::new("backup-copy-climbs")?;
    let (ours, other) = (dir.join("ours"), dir.join("other"));
    for folder in [&ours, &other] {
        std::fs::create_dir_all(folder.join("sub"))?;
        std::fs::write(folder.join("litestream.yml"), "")?;
    }
    symlink(ours.join("sub"), other.join("link"))?;
    symlink(other.join("sub"), ours.join("link"))?;
    let config = ours.join("litestream.yml");
    let copy = |path: &str| {
        let line = format!("71 litestream litestream replicate -config {path}");
        Replicator::parse(&line).ok_or_else(|| anyhow!("no litestream: {line}"))
    };
    for (folder, want) in [(&ours, Uses::Surely), (&other, Uses::No)] {
        let link = folder.join("link");
        let path = format!("{}/../litestream.yml", link.display());
        assert_eq!(copy(&path)?.uses(&config), want, "{path}");
        for environment in [
            format!("litestream replicate PWD={} PATH=/bin TERM=dumb\n", link.display()),
            format!("litestream replicate A=b PWD=/bin PATH=/bin PWD={}\n", link.display()),
            format!("\0PATH=/bin\0PWD={}\0A=b\0", link.display()),
        ] {
            let mut copy = copy("../litestream.yml")?;
            copy.works_in = copy.starts_from(std::fs::canonicalize(&link)?, Some(environment.clone()));
            assert_eq!(copy.uses(&config), want, "{environment:?}");
        }
    }
    Ok(())
}

#[test]
fn the_folder_of_a_litestream_is_the_one_its_environment_names_when_that_is_true() -> Result<()> {
    let dir = ScratchDir::new("backup-copy-folder")?;
    let real = std::fs::canonicalize(&*dir)?.join("my sub");
    std::fs::create_dir(&real)?;
    let (one, two) = (dir.join("one"), dir.join("two"));
    symlink(&real, &one)?;
    symlink(&real, &two)?;
    let folder = |set: &str| folder_in(&format!("litestream replicate{set} PATH=/bin\n"), &real);
    assert_eq!(folder(""), Some(real.clone()));
    assert_eq!(folder(" PWD=/usr"), Some(real.clone()), "left over from another folder");
    assert_eq!(folder(&format!(" PWD={}", real.display())), Some(real.clone()));
    assert_eq!(folder(&format!(" PWD={}", one.display())), Some(one.clone()));
    assert_eq!(folder(&format!(" PWD={} PWD={}", one.display(), two.display())), None);
    assert_eq!(folder_in("litestream replicate", &real), None, "a hidden environment");

    for (path, want) in [("a.yml", Some(real.clone())), ("../a.yml", None), ("b/../a.yml", None)] {
        let copy = Replicator::parse(&format!("71 litestream litestream replicate -config {path}"));
        let from = copy.and_then(|r| r.starts_from(real.clone(), None));
        assert_eq!(from, want, "{path} with a hidden environment");
    }
    Ok(())
}
