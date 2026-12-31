use super::ShellRunner;
use crate::config::RepoConfig;
use crate::ratchet::measure::{sample, Runner};
use crate::ratchet::recipe::{parse, Metric};
use anyhow::{Context, Result};
use drover_base::scratch::ScratchDir;
use std::os::unix::fs::PermissionsExt;

const TOKEN: &str = "tok-0123456789";

fn repo(env: &[(&str, &str)]) -> RepoConfig {
    RepoConfig {
        env: env.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
        private_names: vec!["SecretCo".into()],
        ..RepoConfig::default()
    }
}

fn failure(cfg: &RepoConfig, cmd: &str) -> Result<String> {
    let dir = ScratchDir::new("ratchet-said")?;
    let ran = ShellRunner::default().for_repo(cfg).run(&dir, cmd, 30);
    Ok(ran.err().context("the measure did not fail")?.to_string())
}

fn metric(measure: &str) -> Result<Metric> {
    let text = format!(
        "[[metric]]\nname = \"n\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = '{measure}'\nruns = 1\nnoise_pct = 0\n"
    );
    let recipe = parse(&text, "speed-app")?;
    recipe.metrics.into_iter().next().context("no metric")
}

#[test]
fn bug_150_a_failed_measure_says_the_end_of_both_streams() -> Result<()> {
    let said = failure(&repo(&[]), "echo test a ... FAILED; echo error: 1 failed >&2; exit 3")?;
    assert!(
        said.ends_with("failed (exit status: 3):\nerror: 1 failed\ntest a ... FAILED"),
        "{said}"
    );
    assert!(failure(&repo(&[]), "exit 3")?.ends_with("failed (exit status: 3)"));

    let loud = failure(&repo(&[]), "seq 1 90000; seq 1 90000 >&2; exit 3")?;
    assert!(loud.ends_with("\n90000") && loud.len() < 8_000, "{} bytes", loud.len());
    let wide = failure(&repo(&[]), "echo; head -c 60000 /dev/zero | tr '\\0' x; exit 3")?;
    assert!(wide.len() < 8_000, "{} bytes", wide.len());
    Ok(())
}

#[test]
fn bug_150_a_failed_measure_shows_no_private_name_and_no_environment_value() -> Result<()> {
    let two_lines = format!("first-{TOKEN}\nsecond-{TOKEN}");
    let cfg = repo(&[("API_TOKEN", TOKEN), ("PEM", &two_lines), ("PIN", "7")]);
    let said = failure(
        &cfg,
        &format!("echo at secretco; echo {TOKEN}; echo \"$PEM\" >&2; env | grep ^PIN= >&2; exit 7"),
    )?;
    for hidden in [TOKEN, "first-", "second-", "PIN=7", "secretco", "SecretCo"] {
        assert!(!said.contains(hidden), "{hidden} is in: {said}");
    }
    assert!(said.contains("(exit status: 7):\n***\n***\nat "), "{said}");
    assert!(said.ends_with("at ***\n***"), "{said}");

    let cut = failure(&cfg, "printf 'x%.0s' $(seq 1 3490); echo $API_TOKEN; exit 1")?;
    assert!(!cut.contains("0123") && !cut.contains("6789"), "{cut}");
    Ok(())
}

#[test]
fn bug_150_a_value_inside_a_name_and_a_name_inside_a_value_leave_nothing_of_either() {
    let mut cfg = repo(&[
        ("STAGE", "staging"),
        ("HOST", "staging.example.com"),
        ("LINK", "at-northwind-0123"),
        ("PIN", "42"),
        ("KEY", "7\nlonger-line"),
    ]);
    cfg.private_names = vec!["Northwind".into(), "Northwind PIN".into(), "Northwind-Staging".into()];
    let runner = ShellRunner::default().for_repo(&cfg);
    for (text, shown) in [
        ("on northwind-staging", "on ***"),
        ("on staging", "on ***"),
        ("at Northwind-Staging.example.com now", "at *** now"),
        ("staging, staging", "***, ***"),
        ("see at-northwind-0123", "see ***"),
        ("STAGE=staging PIN=42 42", "STAGE=*** *** 42"),
        ("Northwind PIN=42", "***"),
        ("KEY=7\nlonger-line", "***"),
        ("at 7\nlonger-line.", "at ***."),
    ] {
        assert_eq!(runner.mask(text), shown);
    }
}

#[test]
fn bug_150_a_value_that_is_no_number_is_not_shown_either() -> Result<()> {
    let dir = ScratchDir::new("ratchet-no-number")?;
    let runner = ShellRunner::default().for_repo(&repo(&[("API_TOKEN", TOKEN)]));
    let err = sample(&runner, &dir, &metric("echo at $API_TOKEN")?, "drover", 30).err();
    let said = err.context("it is no number")?.to_string();
    assert_eq!(said, "n: measure's last stdout line `at ***` is not one number");
    let err = sample(&runner, &dir, &metric("seq -s, 1 9000 | tr , x")?, "drover", 30).err();
    assert!(err.context("it is no number")?.to_string().len() < 400);
    Ok(())
}

#[test]
fn bug_150_a_measure_runs_in_the_login_shell_path_and_environment_of_the_check() -> Result<()> {
    let dir = ScratchDir::new("ratchet-login")?;
    let bin = dir.join("bin");
    std::fs::create_dir(&bin)?;
    std::fs::write(bin.join("sized"), "#!/bin/sh\necho \"$BASE_SIZE$FROM_PROFILE\"\n")?;
    std::fs::set_permissions(bin.join("sized"), std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(
        dir.join(".profile"),
        "PATH=/usr/bin:/bin\nFROM_PROFILE=5\nexport PATH FROM_PROFILE\n",
    )?;
    let (home, path) = (dir.display().to_string(), format!("{}:/usr/bin:/bin", bin.display()));
    let cfg = repo(&[("HOME", &home), ("PATH", &path), ("BASE_SIZE", "4")]);
    let runner = ShellRunner::default().for_repo(&cfg);
    assert_eq!(runner.run(&dir, "sized", 30)?, "45\n");
    let saved = "echo $CARGO_CACHE_RUSTC_INFO";
    assert_eq!(runner.run(&dir, saved, 30)?, "0\n");
    let own = repo(&[("HOME", &home), ("CARGO_CACHE_RUSTC_INFO", "1")]);
    let runner = ShellRunner::default().for_repo(&own);
    assert_eq!(runner.run(&dir, saved, 30)?, "1\n");
    Ok(())
}

#[test]
fn bug_538_a_measure_reads_the_names_file_and_does_not_run_without_it() -> Result<()> {
    let dir = ScratchDir::new("ratchet-names-file")?;
    let file = dir.join("names");
    std::fs::write(&file, "OtherCo\n")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    let mut cfg = repo(&[]);
    cfg.private_names_files.push(file.clone());
    let said = failure(
        &cfg,
        "echo at otherco; echo \"$DROVER_PRIVATE_NAMES\" | grep -c .; exit 1",
    )?;
    assert!(said.ends_with("at ***\n2"), "{said}");

    std::fs::remove_file(&file)?;
    let runner = ShellRunner::default().for_repo(&cfg);
    let err = runner.run(&dir, "touch ran", 30).err().context("it ran")?;
    assert!(format!("{err:#}").contains("reading private_names_files"), "{err:#}");
    assert!(!dir.join("ran").exists());
    assert!(!runner.mask("at OtherCo").contains("OtherCo"));
    Ok(())
}
