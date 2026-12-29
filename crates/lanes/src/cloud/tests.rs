use super::{howto, may_leave, pr_body, BODY_END, BODY_FILE, BODY_START};
use crate::config::cloud::{validate, CloudConfig};
use crate::config::{Config, RepoConfig};
use crate::git::out;
use crate::scratch::ScratchDir;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn cloud_is_off_by_default_and_allows_only_listed_repos() -> Result<()> {
    let mut cfg = Config {
        repo: BTreeMap::from([("demo".to_string(), RepoConfig::default())]),
        ..Config::default()
    };
    assert!(!cfg.cloud.allows("demo"));
    assert!(!toml::to_string(&cfg)?.contains("[cloud]"));
    cfg.cloud = toml::from_str("repos = ['demo']")?;
    assert!(!cfg.cloud.allows("demo"), "a list alone turns nothing on");
    cfg.cloud = toml::from_str("enabled = true\nrepos = ['demo']")?;
    validate(&cfg)?;
    assert!(cfg.cloud.allows("demo") && !cfg.cloud.allows("other"));
    cfg.cloud.repos.push("gone".into());
    assert!(validate(&cfg).is_err());
    assert!(toml::from_str::<CloudConfig>("enable = true").is_err());
    Ok(())
}

fn commit(work: &Path, author: &str, file: &str, text: &str, message: &str) -> Result<()> {
    std::fs::write(work.join(file), text)?;
    out(work, &["add", "-A"])?;
    let author = format!("--author={author} <alice@example.com>");
    out(work, &["commit", "-q", "-m", message, &author]).map(drop)
}

fn checkout() -> Result<ScratchDir> {
    let dir = ScratchDir::new("cloud-scan")?;
    out(&dir, &["init", "-q", "-b", "staging"])?;
    out(&dir, &["config", "user.name", "alice"])?;
    out(&dir, &["config", "user.email", "alice@example.com"])?;
    commit(&dir, "alice", "old.md", "for Acme Corp\n", "start")?;
    out(&dir, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
    Ok(dir)
}

#[test]
fn a_private_name_in_the_prompt_or_an_unmerged_commit_keeps_the_lane_here() -> Result<()> {
    let names = ScratchDir::new("cloud-names")?;
    let file = names.join("names.txt");
    std::fs::write(&file, "Acme Corp\n")?;
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    for (listed, files) in [(vec!["Acme Corp".into()], vec![]), (vec![], vec![file.clone()])] {
        let cfg = RepoConfig {
            integration: "staging".into(),
            private_names: listed,
            private_names_files: files,
            ..RepoConfig::default()
        };
        private_names_stay_here(&cfg)?;
    }
    let cfg = RepoConfig {
        integration: "staging".into(),
        private_names_files: vec![file.with_extension("gone")],
        ..RepoConfig::default()
    };
    let said = may_leave(&cfg, &checkout()?, "Fix the widget").err();
    let said = said.map_or_default(|e| format!("{e:#}"));
    assert!(said.contains("names.gone"), "nothing leaves without the names: {said}");
    Ok(())
}

fn private_names_stay_here(cfg: &RepoConfig) -> Result<()> {
    let clean = checkout()?;
    may_leave(cfg, &clean, "Fix the widget")?;
    commit(&clean, "alice", "new.md", "text\n", "widget")?;
    may_leave(cfg, &clean, "Fix the widget")?;
    assert!(may_leave(cfg, &clean, "Fix it for acme corp").is_err());

    for (author, file, text, message) in [
        ("alice", "new.md", "for Acme Corp\n", "widget"),
        ("alice", "Acme Corp.md", "text\n", "widget"),
        ("alice", "new.md", "text\n", "widget for ACME CORP"),
        ("Acme Corp", "new.md", "text\n", "widget"),
    ] {
        let dir = checkout()?;
        commit(&dir, author, file, text, message)?;
        assert!(may_leave(cfg, &dir, "Fix").is_err(), "{author} {file} {text} {message}");
        commit(&dir, "alice", "new.md", "other\n", "later")?;
        assert!(
            may_leave(cfg, &dir, "Fix").is_err(),
            "a later commit does not hide it: {message}"
        );
    }

    out(&clean, &["update-ref", "-d", "refs/remotes/origin/staging"])?;
    assert!(
        may_leave(cfg, &clean, "Fix").is_err(),
        "without the integration branch nothing is known to be clean"
    );
    Ok(())
}

#[test]
fn the_pr_body_is_read_from_the_final_message_only() {
    let told = howto(None, "drover/issue-7", "staging", 7);
    assert!(told.contains("Do NOT run `git push`") && told.contains("Fixes #7"));
    assert_eq!(pr_body(&told), None, "an echoed prompt is no body");
    let file = crate::needs::path(crate::needs::Need::PrBody);
    let gated = howto(Some(&format!("Write it to `{file}`.")), "drover/issue-7", "staging", 7);
    assert!(gated.contains(&format!("`{BODY_FILE}`")) && !gated.contains(file));
    let said = |body: &str| format!("{told}\nDone.\n  {BODY_START}\n{body}\n{BODY_END}\nbye");
    assert_eq!(
        pr_body(&said("Fixes #7\n\nText.")).as_deref(),
        Some("Fixes #7\n\nText.")
    );
    assert_eq!(pr_body(&said(" ")), None);
    assert_eq!(pr_body(&said("[REPLACE: words]")), None);
    assert_eq!(pr_body(&format!("{BODY_START}\ncut off")), None);
    let joined = format!("All tests pass.{BODY_START}\nFixes #7\n\nText.\n{BODY_END}Bye.");
    assert_eq!(pr_body(&joined).as_deref(), Some("Fixes #7\n\nText."));
}
