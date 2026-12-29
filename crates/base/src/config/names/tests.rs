use super::*;
use crate::config::parse_without_values;
use crate::scratch::ScratchDir;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

fn write(file: &Path, text: &[u8], mode: u32) -> Result<()> {
    fs::write(file, text)?;
    Ok(fs::set_permissions(file, fs::Permissions::from_mode(mode))?)
}

fn repo(files: Vec<PathBuf>) -> RepoConfig {
    RepoConfig {
        private_names: vec!["Initech".into()],
        private_names_files: files,
        ..RepoConfig::default()
    }
}

#[test]
fn names_in_a_file_count_like_those_in_the_config() -> Result<()> {
    let dir = ScratchDir::new("names-file")?;
    let (first, second) = (dir.join("first.txt"), dir.join("second.txt"));
    let text = "\u{feff}Acme\r\n\n  # Globex is public\n? Apple\n  Acme Corp  \r\n";
    write(&first, text.as_bytes(), 0o600)?;
    write(&second, b"Umbrella", 0o400)?;
    let repo = repo(vec![first.clone(), second]);

    assert_eq!(repo.all_private_names()?, ["Initech", "Acme", "Acme Corp", "Umbrella"]);
    let env = repo.lane_env()?;
    assert_eq!(
        env.get(PRIVATE_NAMES_ENV).map(String::as_str),
        Some("Initech\nAcme\nAcme Corp\nUmbrella")
    );
    let said = "ACME CORP, initech and umbrella like an apple from Globex";
    let clean = "***, *** and *** like an apple from Globex";
    assert_eq!(repo.scrub(said), clean);
    assert_eq!(repo.scrub_outgoing(said)?, clean);
    assert!(repo.holds_private_name("for umbrella.")?);
    assert!(!repo.holds_private_name("an apple from Globex")?);

    let mut cfg = Config::default();
    cfg.repo.insert("demo".into(), repo);
    cfg.repo.insert("other".into(), RepoConfig::default());
    assert_eq!(cfg.scrub_all(said), clean);
    let saved = toml::to_string_pretty(&cfg)?;
    assert!(saved.contains("first.txt") && !saved.contains("Acme"), "{saved}");
    let back: Config = parse_without_values(&saved)?;
    assert_eq!(back.repo("demo")?.all_private_names()?.len(), 4);

    write(&first, b"Hooli\n", 0o600)?;
    let repo = cfg.repo("demo")?;
    assert_eq!(
        repo.all_private_names()?,
        ["Initech", "Hooli", "Umbrella"],
        "read each time"
    );
    assert!(!repo.holds_private_name("for Acme")?);
    let said = "Hooli and Acme";
    let shown = [repo.scrub(said), repo.scrub_outgoing(said)?, cfg.scrub_all(said)];
    assert_eq!(
        shown, ["*** and ***"; 3],
        "a running lane can still say a name that was taken out"
    );
    assert_eq!(
        cfg.repo("other")?.scrub(said),
        said,
        "another repo has names of its own"
    );
    Ok(())
}

#[test]
fn a_name_is_masked_in_any_case_also_outside_ascii() -> Result<()> {
    let dir = ScratchDir::new("names-file-case")?;
    let file = dir.join("names.txt");
    write(
        &file,
        "Étoile\nÉtoile Rouge\nЖук\nΣίσυφος\nStraße\nHooli\n".as_bytes(),
        0o600,
    )?;
    let repo = repo(vec![file]);
    for (said, clean) in [
        ("chez étoile, ÉTOILE et Étoile.", "chez ***, *** et ***."),
        ("été: étoile rouge, HOOLI", "été: ***, ***"),
        ("ЖУК и жук, ΣΊΣΥΦΟΣ", "*** и ***, ***"),
        ("İ ÉTOILEÉtoile ß STRASSE!", "İ ****** ß ***!"),
        ("etoile", "etoile"),
    ] {
        assert_eq!(repo.scrub(said), clean);
        assert_eq!(repo.scrub_outgoing(said)?, clean);
        assert_eq!(repo.holds_private_name(said)?, clean != said, "{said}");
    }
    Ok(())
}

#[test]
fn a_name_has_three_characters_however_many_bytes_they_take() -> Result<()> {
    let dir = ScratchDir::new("names-file-length")?;
    let file = dir.join("names.txt");
    let repo = repo(vec![file.clone()]);
    for (name, fits) in [
        ("\u{4e2d}", false),
        ("\u{e9}\u{e9}", false),
        ("\u{4e2d}\u{6587}\u{540d}", true),
    ] {
        write(&file, name.as_bytes(), 0o600)?;
        assert_eq!(repo.all_private_names().is_ok(), fits, "{name}");
    }
    Ok(())
}

#[test]
fn a_pipe_in_place_of_the_file_is_refused_and_not_waited_for() -> Result<()> {
    let dir = ScratchDir::new("names-file-pipe")?;
    let file = dir.join("names.txt");
    let made = std::process::Command::new("mkfifo")
        .args(["-m", "600"])
        .arg(&file)
        .status()?;
    let why = repo(vec![file])
        .all_private_names()
        .err()
        .map_or_default(|e| format!("{e:#}"));
    assert!(made.success() && why.contains("not a file"), "{why}");
    Ok(())
}

#[test]
fn a_file_that_cannot_be_used_never_means_no_names() -> Result<()> {
    let dir = ScratchDir::new("names-file-bad")?;
    let (good, bad) = (dir.join("good.txt"), dir.join("bad.txt"));
    write(&good, b"Umbrella\n", 0o600)?;
    let cases: [(&[u8], u32, &str); 8] = [
        (b"", 0o600, "holds no names"),
        (b"# Hooli\n\n? Hooli\n", 0o600, "holds no names"),
        (b"Hooli\n\nHo\n", 0o600, "line 3: a name needs at least 3 characters"),
        (b"Hoo\x07li\n", 0o600, "line 1: a name holds a control character"),
        (b"Hooli\n\xff\xfe\n", 0o600, "valid UTF-8"),
        (b"Hooli\n", 0o644, "open to other users"),
        (b"Hooli\n", 0o640, "open to other users"),
        (b"Hooli\n", 0o602, "open to other users"),
    ];
    let repo = repo(vec![good, bad.clone()]);
    let mut cfg = Config::default();
    cfg.repo.insert("demo".into(), repo.clone());
    let refused = |wanted: &str| {
        let withheld = [repo.scrub("Hooli and Initech"), cfg.scrub_all("Hooli and Initech")];
        let errors = [
            repo.all_private_names().err(),
            repo.lane_env().err(),
            repo.scrub_outgoing("Hooli").err(),
            repo.holds_private_name("Hooli").err(),
        ];
        let errors = errors.map(|err| err.map_or_default(|e| format!("{e:#}")));
        for said in errors.iter().chain(&withheld) {
            assert!(said.contains(wanted) && said.contains("bad.txt"), "{wanted}: {said}");
            for name in ["Hooli", "Initech", "Umbrella"] {
                assert!(!said.contains(name), "{said}");
            }
        }
    };
    refused("No such file");
    for (text, mode, wanted) in cases {
        write(&bad, text, mode)?;
        refused(wanted);
    }
    fs::remove_file(&bad)?;
    fs::create_dir(&bad)?;
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o700))?;
    refused("this is not a file");
    Ok(())
}

#[test]
fn a_names_file_needs_an_absolute_path() {
    for (file, fits) in [("~/names.txt", true), ("/etc/names.txt", true), ("names.txt", false)] {
        let mut cfg = Config::default();
        cfg.repo.insert("demo".into(), repo(vec![file.into()]));
        let said = cfg.validate().err().map_or_default(|e| e.to_string());
        assert_eq!(said.is_empty(), fits, "{said}");
        assert!(fits || said.contains("repo.demo.private_names_files"), "{said}");
    }
}

#[test]
fn bug_150_names_that_overlap_leave_nothing_of_each_other() {
    let names = |names: &[&str]| names.iter().map(|n| (*n).to_string()).collect::<Vec<_>>();
    for (list, text, shown) in [
        (&["acme-corp", "corp-eu"][..], "at Acme-Corp-EU.", "at ***."),
        (&["corp-eu", "acme-corp"], "acme-corp-eu", "***"),
        (&["abab"], "xababab", "x***"),
        (&["Étoile Rouge", "rouge-1"], "ÉTOILE ROUGE-1 é", "*** é"),
        (&["straße", "asse"], "in STRASSE, Straße", "in ***, ***"),
        (&["WEISS"], "for Weiß", "for ***"),
        (&["one", "two"], "onetwo", "******"),
    ] {
        assert_eq!(scrub_names(text, &names(list)), shown, "{list:?}");
    }
}
