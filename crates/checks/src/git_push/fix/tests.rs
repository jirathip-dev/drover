use super::*;
use crate::config::RepoConfig;
use crate::scratch::ScratchDir;
use crate::test_support::{git, git_hook, init_git_fixture, push_change};
use crate::worktree::ensure_bare;
use anyhow::Context;
use std::path::PathBuf;

struct Rig {
    tmp: ScratchDir,
    seed: PathBuf,
    clone: PathBuf,
    cfg: RepoConfig,
    upstream: String,
    from: String,
    tip: String,
}

impl Rig {
    fn new(tag: &str) -> Result<Self> {
        let (tmp, seed, work, mut cfg) = init_git_fixture(&format!("fix-push-{tag}"))?;
        cfg.private_names = vec!["SecretClient".into()];
        let upstream = push_change(&seed, "staging", "", "file", "base")?;
        let from = push_change(&seed, "issue-1", &upstream, "file", "ours")?;
        let tip = push_change(&seed, "fixed", &from, "fixed", "fixed")?;
        let clone = ensure_bare(&work, "demo", &cfg)?;
        Ok(Self {
            tmp,
            seed,
            clone,
            cfg,
            upstream,
            from,
            tip,
        })
    }

    fn fix(&self) -> FixCommit<'_> {
        FixCommit {
            git: FixGit {
                cfg: &self.cfg,
                clone: &self.clone,
            },
            branch: "issue-1",
            from: &self.from,
            tip: &self.tip,
            upstream: &self.upstream,
        }
    }

    fn on_host(&self) -> Result<String> {
        git(&self.tmp.join("origin.git"), &["rev-parse", "issue-1"])
    }
}

#[test]
fn every_added_commit_is_scanned_also_a_merged_one_and_a_failed_scan_is_not_clean() -> Result<()> {
    let mut rig = Rig::new("scan")?;
    assert_eq!(rig.fix().leak(Some("Fixes #1"))?, None);
    let said = rig.fix().leak(Some("for SecretClient"))?.context("the text")?;
    assert!(!said.published && !said.found.contains("SecretClient"), "{said:?}");

    let clean = rig.tip.clone();
    push_change(&rig.seed, "side", &rig.upstream, "side", "for SecretClient")?;
    git(&rig.seed, &["push", "-q", "origin", "HEAD:refs/heads/staging"])?;
    git(&rig.seed, &["rm", "-q", "side"])?;
    git(&rig.seed, &["commit", "-q", "-m", "gone"])?;
    git(&rig.seed, &["checkout", "-q", "--detach", &clean])?;
    git(&rig.seed, &["merge", "-q", "--no-edit", "side"])?;
    rig.tip = git(&rig.seed, &["rev-parse", "HEAD"])?;
    rig.fix()
        .git
        .run(&["fetch", "-q", &rig.seed.to_string_lossy(), &rig.tip])?;
    let merged = rig.fix().leak(None)?.context("the merged commit")?;
    assert!(!merged.published, "{merged:?}");

    rig.tip = "1".repeat(40);
    assert!(rig.fix().leak(None).is_err() && rig.fix().only_adds().is_err());

    rig.tip = clean;
    rig.cfg.private_names = vec!["ours".into()];
    assert!(rig.fix().leak(None)?.context("the PR's own commit")?.published);
    Ok(())
}

#[test]
fn the_scan_works_with_a_git_that_uses_only_a_bare_repository_that_is_named() -> Result<()> {
    let scan = "every_added_commit_is_scanned_also_a_merged_one_and_a_failed_scan_is_not_clean";
    let strict = [
        ("COUNT", "1"),
        ("KEY_0", "safe.bareRepository"),
        ("VALUE_0", "explicit"),
    ];
    let ran = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", &format!("git_push::fix::tests::{scan}")])
        .envs(strict.map(|(key, value)| (format!("GIT_CONFIG_{key}"), value)))
        .output()?;
    let said = String::from_utf8_lossy(&[ran.stdout, ran.stderr].concat()).into_owned();
    assert!(said.contains("1 passed"), "{said}");
    Ok(())
}

#[test]
fn a_result_without_the_start_is_seen_without_the_host() -> Result<()> {
    let mut rig = Rig::new("adds")?;
    std::fs::rename(rig.tmp.join("origin.git"), rig.tmp.join("away"))?;
    assert!(rig.fix().only_adds()?);
    rig.tip.clone_from(&rig.upstream);
    assert!(!rig.fix().only_adds()?);
    assert!(rig.fix().on_host().is_err() && rig.fix().push().is_err());
    Ok(())
}

#[test]
fn the_host_shows_where_the_branch_is_and_whether_it_has_the_result() -> Result<()> {
    let mut rig = Rig::new("host")?;
    let (tip, from) = (rig.tip.clone(), rig.from.clone());
    let sees = |rig: &Rig, at: &str, has_result: bool| -> Result<()> {
        let at = at.to_string();
        assert_eq!(rig.fix().on_host()?, Some(Branch { at, has_result }));
        Ok(())
    };
    let same_end = format!("{from}:refs/heads/a/refs/heads/issue-1");
    git(&rig.seed, &["push", "-q", "origin", &same_end])?;
    sees(&rig, &from, false)?;
    let spec = format!("{tip}:refs/heads/issue-1");
    git(&rig.seed, &["push", "-qf", "origin", &spec])?;
    sees(&rig, &tip, true)?;
    let more = push_change(&rig.seed, "issue-1", &tip, "more", "on top of it")?;
    sees(&rig, &more, true)?;
    let theirs = push_change(&rig.seed, "issue-1", &from, "other", "theirs")?;
    sees(&rig, &theirs, false)?;
    rig.tip = from;
    sees(&rig, &theirs, false).context("text alone needs the start")?;
    git(&rig.seed, &["push", "-q", "origin", ":refs/heads/issue-1"])?;
    assert_eq!(rig.fix().on_host()?, None);
    Ok(())
}

#[test]
fn a_push_sends_the_result_only_onto_the_start() -> Result<()> {
    let rig = Rig::new("push")?;
    rig.fix().push()?;
    assert_eq!(rig.on_host()?, rig.tip);

    let late = Rig::new("push-late")?;
    let theirs = push_change(&late.seed, "issue-1", &late.upstream, "other", "theirs")?;
    assert!(late.fix().push().is_err());
    assert_eq!(late.on_host()?, theirs);

    let back = Rig::new("push-back")?;
    let older = format!("{}:refs/heads/issue-1", back.upstream);
    git(&back.seed, &["push", "-qf", "origin", &older])?;
    assert!(back.fix().push().is_err());
    assert_eq!(back.on_host()?, back.upstream, "Git alone would take the push");
    Ok(())
}

#[test]
fn the_git_settings_of_this_host_change_neither_where_a_push_goes_nor_what_goes_along() -> Result<()> {
    let rig = Rig::new("settings")?;
    let (origin, other) = (rig.tmp.join("origin.git"), rig.tmp.join("other.git"));
    let (to, wrong) = (origin.to_string_lossy(), other.to_string_lossy());
    git(&rig.tmp, &["clone", "-q", "--bare", &to, &wrong])?;
    let elsewhere = rig.tmp.join("other").display().to_string();
    let start = rig.tmp.join("origin").display().to_string();
    git(&rig.clone, &["tag", "-a", "review", "-m", "SecretClient", &rig.from])?;
    for name in ["pre-push", "reference-transaction"] {
        git_hook(&rig.clone, name, "exit 1")?;
    }
    for (key, value) in [
        ("remote.origin.url", &*wrong),
        ("remote.origin.pushurl", &*wrong),
        (&format!("url.{elsewhere}.insteadOf"), &*start),
        (&format!("url.{elsewhere}.pushInsteadOf"), &*start),
        ("push.followTags", "true"),
        ("push.gpgSign", "true"),
        ("push.pushOption", "for SecretClient"),
    ] {
        git(&rig.clone, &["config", key, value])?;
    }
    rig.fix().push()?;
    let sent = (rig.on_host()?, git(&other, &["rev-parse", "issue-1"])?);
    assert_eq!(sent, (rig.tip.clone(), rig.from.clone()));
    assert_eq!(rig.fix().on_host()?.map(|branch| branch.has_result), Some(true));
    assert_eq!(git(&origin, &["tag"])?, "");
    Ok(())
}

#[test]
fn a_git_command_that_hangs_is_no_answer() -> Result<()> {
    let rig = Rig::new("hangs")?;
    let hangs = ["-c", "alias.hangs=!sleep 60", "hangs"];
    let limit = std::time::Duration::from_millis(100);
    let ran = rig.fix().git.run_within(limit, &rig.clone, &hangs);
    let why = format!("{:#}", ran.err().context("it ended")?);
    assert!(why.contains("timed out") && !why.contains("hooksPath"), "{why}");
    Ok(())
}

#[test]
fn a_git_setting_that_replaces_the_address_of_the_repo_stops_the_push() -> Result<()> {
    for key in ["insteadOf", "pushInsteadOf"] {
        let rig = Rig::new(&format!("moved-{key}"))?;
        let origin = rig.tmp.join("origin.git").display().to_string();
        let elsewhere = rig.tmp.join("elsewhere").display().to_string();
        git(&rig.clone, &["config", &format!("url.{elsewhere}.{key}"), &origin])?;
        let why = rig.fix().push().err().context("it pushed")?;
        assert!(why.to_string().contains("replaces the address"), "{why:#}");
        assert_eq!(rig.on_host()?, rig.from);
    }
    Ok(())
}
