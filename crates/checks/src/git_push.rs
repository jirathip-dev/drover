use crate::config::RepoConfig;
use crate::git::{git_with_auth, real_git};
use crate::host::RepoHost;
use crate::model::{is_forbidden_head_branch, HostPr};
use crate::worktree::FETCH_BRANCHES;
use anyhow::{bail, ensure, Context, Result};
use drover_leakscan::{scan_commits, scan_labeled_texts, ScanReport};
use std::path::Path;
use std::process::Command;

pub mod fix;
pub mod fix_git;
mod outgoing;
pub mod run_folder;

pub use outgoing::Frozen;

#[derive(Debug)]
pub enum PushOutcome {
    NothingToPush,
    LeakBlocked { report: ScanReport, published: bool },
    Pushed { head_sha: String, pr: Option<Box<HostPr>> },
}

pub enum PrStep<'a> {
    Open,
    Keep,
    Publish(&'a mut dyn FnMut()),
}

pub(crate) fn scan_pr_text(cfg: &RepoConfig, title: Option<&str>, body: Option<&str>) -> Result<ScanReport> {
    let parts = [("PR title", title), ("PR body", body)];
    let given = parts.into_iter().filter_map(|(at, text)| text.map(|text| (at, text)));
    Ok(scan_labeled_texts(given, &cfg.all_private_names()?))
}

pub fn ensure_clean_pr_text(cfg: &RepoConfig, title: Option<&str>, body: Option<&str>) -> Result<()> {
    let report = scan_pr_text(cfg, title, body)?;
    ensure!(report.is_clean(), "the leak scan found {}", report.summary());
    Ok(())
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = real_git()
        .env("LC_ALL", "C")
        .current_dir(cwd)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed ({}): {}", args.join(" "), out.status, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn ref_exists(cwd: &Path, git_ref: &str) -> bool {
    Command::new("git")
        .current_dir(cwd)
        .args(["rev-parse", "--verify", "--quiet", git_ref])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn commits_past(cwd: &Path, base: &str, head: &str) -> Result<u64> {
    let count = git_stdout(cwd, &["rev-list", "--count", &format!("{base}..{head}")])?;
    count
        .parse()
        .with_context(|| format!("reading the commit count past {base}"))
}

/// The scan of a push, for the commits that `revs` names: a private name counts anywhere in a new line.
pub fn scan_new_commits(cwd: &Path, cfg: &RepoConfig, revs: &[&str]) -> Result<ScanReport> {
    scan_commits(cwd, revs, &cfg.all_private_names()?)
}

fn scan_past_integration(cwd: &Path, cfg: &RepoConfig, branch: &str, tip: &str) -> Result<ScanReport> {
    let integration = format!("refs/remotes/origin/{}", cfg.integration);
    let own = format!("--exclude=origin/{branch}");
    let revs = if ref_exists(cwd, &integration) {
        vec![tip, "--not", &integration]
    } else {
        vec![tip, "--not", &own, "--remotes=origin"]
    };
    scan_new_commits(cwd, cfg, &revs)
}

pub fn scan_branch(cwd: &Path, cfg: &RepoConfig, branch: &str) -> Result<ScanReport> {
    drop(git_with_auth(cfg, &["fetch", "origin", FETCH_BRANCHES], Some(cwd)));
    let here = scan_past_integration(cwd, cfg, branch, "HEAD")?;
    let published = format!("refs/remotes/origin/{branch}");
    if here.is_clean() && ref_exists(cwd, &published) {
        return scan_past_integration(cwd, cfg, branch, &published);
    }
    Ok(here)
}

fn lease_for_rewrite(cwd: &Path, branch: &str, head_sha: &str) -> Result<Option<String>> {
    let remote_branch = format!("refs/remotes/origin/{branch}");
    if !ref_exists(cwd, &remote_branch) || commits_past(cwd, head_sha, &remote_branch)? == 0 {
        return Ok(None);
    }
    let tip = git_stdout(cwd, &["rev-parse", &remote_branch])?;
    let held = git_stdout(cwd, &["rev-list", "-g", "HEAD"])?;
    ensure!(
        held.lines().any(|sha| sha == tip),
        "`{branch}` is at {tip} on the host, which this checkout never had, so replacing it could lose someone's commits"
    );
    Ok(Some(format!("--force-with-lease={branch}:{tip}")))
}

fn push_commit(cwd: &Path, cfg: &RepoConfig, branch: &str, head_sha: &str, lease: Option<&str>) -> Result<()> {
    let refspec = format!("{head_sha}:refs/heads/{branch}");
    let mut args = vec!["push"];
    args.extend(lease);
    args.extend(["origin", &refspec]);
    git_with_auth(cfg, &args, Some(cwd))?;
    Ok(())
}

fn known_pr(host: &dyn RepoHost, branch: &str, head_sha: &str) -> Result<Option<HostPr>> {
    host.invalidate_cache();
    let mut known: Vec<HostPr> = host
        .list_prs(false)?
        .into_iter()
        .filter(|p| p.same_repo && p.head_branch == branch)
        .filter(|p| p.state.eq_ignore_ascii_case("open") || p.head_sha == head_sha)
        .collect();
    known.sort_by_key(|p| p.state.eq_ignore_ascii_case("open"));
    Ok(known.pop())
}

pub fn scan_and_push_branch(
    cwd: &Path,
    cfg: &RepoConfig,
    host: &dyn RepoHost,
    issue_number: u64,
    issue_title: Option<&str>,
    branch: &str,
    pr_step: PrStep<'_>,
) -> Result<PushOutcome> {
    if is_forbidden_head_branch(branch, &cfg.integration) {
        bail!("refused to push forbidden head branch `{branch}`");
    }
    drop(git_with_auth(cfg, &["fetch", "origin", FETCH_BRANCHES], Some(cwd)));
    let head_sha = git_stdout(cwd, &["rev-parse", "HEAD"])?;
    let remote_branch = format!("refs/remotes/origin/{branch}");
    let remote_integration = format!("refs/remotes/origin/{}", cfg.integration);
    let base_ref = if ref_exists(cwd, &remote_branch) {
        remote_branch.as_str()
    } else if ref_exists(cwd, &remote_integration) {
        remote_integration.as_str()
    } else {
        return Ok(PushOutcome::NothingToPush);
    };
    if ref_exists(cwd, &remote_integration) && commits_past(cwd, &remote_integration, &head_sha)? == 0 {
        return Ok(PushOutcome::NothingToPush);
    }
    let unpushed = commits_past(cwd, base_ref, &head_sha)? > 0;
    let wants_pr = matches!(pr_step, PrStep::Open);

    let title = pr_title(issue_title, issue_number);
    let body = build_pr_body(cwd, issue_number);
    let mut report = ScanReport::default();
    if wants_pr {
        report.extend(scan_pr_text(cfg, Some(&title), Some(&body))?);
    }
    report.extend(scan_past_integration(cwd, cfg, branch, &head_sha)?);
    if !report.is_clean() {
        let published =
            ref_exists(cwd, &remote_branch) && !scan_past_integration(cwd, cfg, branch, &remote_branch)?.is_clean();
        return Ok(PushOutcome::LeakBlocked { report, published });
    }
    let lease = unpushed.then(|| lease_for_rewrite(cwd, branch, &head_sha));
    let lease = lease.transpose()?.flatten();
    if let PrStep::Publish(publish) = pr_step {
        publish();
    }
    if !unpushed && !wants_pr {
        return Ok(PushOutcome::NothingToPush);
    }

    if unpushed {
        push_commit(cwd, cfg, branch, &head_sha, lease.as_deref())?;
        host.invalidate_cache();
    }
    if !wants_pr {
        return Ok(PushOutcome::Pushed { head_sha, pr: None });
    }
    let pr = match known_pr(host, branch, &head_sha)? {
        Some(pr) if pr.state.eq_ignore_ascii_case("open") => pr,
        Some(_) if !unpushed => return Ok(PushOutcome::NothingToPush),
        _ => host.create_pr(&title, &body, branch, &cfg.integration)?,
    };
    host.invalidate_cache();
    Ok(PushOutcome::Pushed {
        head_sha,
        pr: Some(Box::new(pr)),
    })
}

fn pr_title(issue_title: Option<&str>, issue_number: u64) -> String {
    let given = issue_title.map(str::trim).filter(|s| !s.is_empty());
    given.map_or_else(|| format!("Issue #{issue_number}"), ToString::to_string)
}

pub fn folder_stays_inside(cwd: &Path, file: &Path) -> bool {
    let nearest = file.ancestors().skip(1).find(|p| p.symlink_metadata().is_ok());
    let folder = nearest.and_then(|p| p.canonicalize().ok());
    let root = cwd.canonicalize().ok();
    folder.zip(root).is_some_and(|(folder, root)| folder.starts_with(root))
}

pub fn is_plain_inside(cwd: &Path, file: &Path) -> bool {
    folder_stays_inside(cwd, file) && !file.is_symlink()
}

pub fn bare_pr_body(issue_number: u64) -> String {
    format!("Fixes #{issue_number}")
}

fn build_pr_body(cwd: &Path, issue_number: u64) -> String {
    let candidate = cwd.join(crate::needs::path(crate::needs::Need::PrBody));
    if let Some(raw) = is_plain_inside(cwd, &candidate)
        .then(|| std::fs::read_to_string(&candidate).ok())
        .flatten()
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if trimmed.contains(&format!("#{issue_number}")) {
                return trimmed.to_string();
            }
            return format!("{}\n\n{trimmed}", bare_pr_body(issue_number));
        }
    }
    bare_pr_body(issue_number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::FakeHost;
    use crate::model::ProviderKind;
    use crate::scratch::ScratchDir;
    use std::fs;

    fn setup_pair() -> Result<(ScratchDir, std::path::PathBuf)> {
        let root = ScratchDir::new("push-test")?;
        let bare = root.join("origin.git");
        let work = root.join("work");
        fs::create_dir_all(&bare)?;
        fs::create_dir_all(&work)?;
        git_stdout(&bare, &["init", "--bare", "-b", "staging"])?;
        git_stdout(&work, &["init", "-b", "staging"])?;
        git_stdout(&work, &["config", "user.name", "Test"])?;
        git_stdout(&work, &["config", "user.email", "test@example.com"])?;
        git_stdout(&work, &["remote", "add", "origin", &bare.to_string_lossy()])?;
        fs::write(work.join("README.md"), "base\n")?;
        git_stdout(&work, &["add", "."])?;
        git_stdout(&work, &["commit", "-m", "base"])?;
        git_stdout(&work, &["push", "-u", "origin", "staging"])?;
        git_stdout(&work, &["checkout", "-b", "drover/issue-5"])?;
        Ok((root, work))
    }

    #[test]
    fn forbidden_head_branch_blocks_main_master_integration_and_promote() {
        assert!(is_forbidden_head_branch("main", "staging"));
        assert!(is_forbidden_head_branch("master", "staging"));
        assert!(is_forbidden_head_branch("staging", "staging"));
        assert!(is_forbidden_head_branch("promote/abc123", "staging"));
        assert!(!is_forbidden_head_branch("drover/issue-1", "staging"));
    }

    #[test]
    fn bug_357_a_private_author_stops_a_push_only_until_it_is_on_the_integration_branch() -> Result<()> {
        let (root, work) = setup_pair()?;
        let cfg = RepoConfig {
            provider: ProviderKind::Github,
            slug: "o/r".into(),
            private_names: vec!["SecretClient".into()],
            ..RepoConfig::default()
        };
        let host = FakeHost::new();
        let commit = |email: &str, file: &str| -> Result<String> {
            git_stdout(&work, &["config", "user.email", email])?;
            fs::write(work.join(file), "x\n")?;
            git_stdout(&work, &["add", "."])?;
            git_stdout(&work, &["commit", "-m", file])
        };
        let push = || scan_and_push_branch(&work, &cfg, &host, 5, Some("Fix"), "drover/issue-5", PrStep::Open);

        commit("jane@secretclient.example", "one.txt")?;
        assert!(matches!(push()?, PushOutcome::LeakBlocked { published: false, .. }));
        git_stdout(&work, &["push", "origin", "HEAD:staging"])?;
        git_stdout(&work, &["fetch", "origin"])?;
        commit("test@example.com", "two.txt")?;
        assert!(matches!(push()?, PushOutcome::Pushed { .. }));
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn scan_and_push_blocks_leaks_and_pushes_clean_commits() -> Result<()> {
        let (_root, work) = setup_pair()?;
        let cfg = RepoConfig {
            provider: ProviderKind::Github,
            slug: "o/r".into(),
            private_names: vec!["SecretClient".into()],
            ..RepoConfig::default()
        };
        let host = FakeHost::new();

        fs::write(work.join("leak.txt"), "Built for SecretClient\n")?;
        git_stdout(&work, &["add", "."])?;
        git_stdout(&work, &["commit", "-m", "add leak"])?;

        let blocked = scan_and_push_branch(&work, &cfg, &host, 5, Some("Fix"), "drover/issue-5", PrStep::Open)?;
        assert!(matches!(blocked, PushOutcome::LeakBlocked { published: false, .. }));
        assert_eq!(host.list_open_prs()?.len(), 0);

        git_stdout(&work, &["reset", "--hard", "origin/staging"])?;
        fs::write(work.join("clean.txt"), "public code\n")?;
        git_stdout(&work, &["add", "."])?;
        git_stdout(&work, &["commit", "-m", "clean change"])?;

        let pushed = scan_and_push_branch(&work, &cfg, &host, 5, Some("Clean fix"), "drover/issue-5", PrStep::Open)?;
        assert!(matches!(pushed, PushOutcome::Pushed { pr: Some(_), .. }));
        assert_eq!(host.list_open_prs()?.len(), 1);
        Ok(())
    }

    #[test]
    fn nothing_is_pushed_without_the_names_of_a_file() -> Result<()> {
        let (root, work) = setup_pair()?;
        let file = root.join("names.txt");
        let cfg = RepoConfig {
            provider: ProviderKind::Github,
            slug: "o/r".into(),
            private_names_files: vec![file.clone()],
            ..RepoConfig::default()
        };
        let host = FakeHost::new();
        let mode = |mode| fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(mode));
        let push = |title| scan_and_push_branch(&work, &cfg, &host, 5, Some(title), "drover/issue-5", PrStep::Open);
        commit(&work, "work.txt", "for Globex\n")?;
        let refused = |said: Option<anyhow::Error>, wanted: &str| {
            let said = said.map_or_default(|e| format!("{e:#}"));
            assert!(said.contains(wanted) && !said.contains("SecretClient"), "{said}");
        };
        refused(push("Fix").err(), "No such file");
        fs::write(&file, "SecretClient\n")?;
        mode(0o644)?;
        refused(push("Fix").err(), "chmod 600");
        refused(scan_branch(&work, &cfg, "drover/issue-5").err(), "chmod 600");
        refused(ensure_clean_pr_text(&cfg, Some("Fix"), None).err(), "chmod 600");
        assert_eq!(
            git_stdout(&work, &["ls-remote", "origin", "refs/heads/drover/issue-5"])?,
            ""
        );

        mode(0o600)?;
        assert!(matches!(push("For SecretClient")?, PushOutcome::LeakBlocked { .. }));
        assert_eq!(host.list_open_prs()?.len(), 0);
        assert!(matches!(push("Fix")?, PushOutcome::Pushed { pr: Some(_), .. }));
        commit(&work, "later.txt", "for secretclient\n")?;
        assert!(matches!(push("Fix")?, PushOutcome::LeakBlocked { .. }));
        Ok(())
    }

    fn commit(work: &Path, file: &str, text: &str) -> Result<()> {
        fs::write(work.join(file), text)?;
        git_stdout(work, &["add", "-A"])?;
        git_stdout(work, &["commit", "-m", file])?;
        Ok(())
    }

    #[test]
    fn the_scanned_commit_is_pushed_with_the_forgejo_token() -> Result<()> {
        let (root, work) = setup_pair()?;
        commit(&work, "work.txt", "done\n")?;
        let head = git_stdout(&work, &["rev-parse", "HEAD"])?;
        let (hooks, seen) = (root.join("hooks"), root.join("seen"));
        fs::create_dir_all(&hooks)?;
        let hook = hooks.join("pre-push");
        let key = "http.https://git.example.com.extraHeader";
        let script = format!(
            "#!/bin/sh\n{{ git config --get '{key}'; cat; }} > '{}'\n",
            seen.display()
        );
        fs::write(&hook, script)?;
        fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        git_stdout(&work, &["config", "core.hooksPath", &hooks.to_string_lossy()])?;
        let token_file = root.join("token");
        fs::write(&token_file, "test-token\n")?;
        fs::set_permissions(&token_file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let cfg = RepoConfig {
            provider: ProviderKind::Forgejo,
            api_url: Some("https://git.example.com".into()),
            token_file: Some(token_file),
            ..RepoConfig::default()
        };
        scan_and_push_branch(&work, &cfg, &FakeHost::new(), 5, None, "drover/issue-5", PrStep::Open)?;
        let push = fs::read_to_string(&seen)?;
        let mut lines = push.lines();
        assert_eq!(lines.next(), Some("Authorization: token test-token"));
        let pushed = lines.next().unwrap_or_default();
        let wanted = format!("{head} {head} refs/heads/drover/issue-5 ");
        assert!(pushed.starts_with(&wanted), "{pushed}");
        assert_eq!(lines.next(), None);
        Ok(())
    }

    #[test]
    fn a_secret_in_an_earlier_commit_or_the_pr_body_is_never_published() -> Result<()> {
        let (_root, work) = setup_pair()?;
        let cfg = RepoConfig::default();
        let host = FakeHost::new();
        let secret = format!("{}{}", concat!("gh", "p_"), "1234567890abcdefghij1234");
        let push = || scan_and_push_branch(&work, &cfg, &host, 5, Some("Fix"), "drover/issue-5", PrStep::Open);

        let body = work.join(crate::needs::path(crate::needs::Need::PrBody));
        commit(&work, ".gitignore", ".drover\n")?;
        fs::create_dir_all(body.parent().context("no body dir")?)?;
        fs::write(&body, format!("Fixes #5\n{secret}\n"))?;
        assert!(matches!(push()?, PushOutcome::LeakBlocked { published: false, .. }));

        fs::write(&body, "Fixes #5\n")?;
        commit(&work, "key.txt", &secret)?;
        commit(&work, "key.txt", "gone\n")?;
        assert!(matches!(push()?, PushOutcome::LeakBlocked { published: false, .. }));
        assert_eq!(git_stdout(&work, &["ls-remote", "origin", "drover/issue-5"])?, "");
        assert_eq!(host.list_prs(false)?.len(), 0);
        Ok(())
    }

    #[test]
    fn a_local_replacement_of_a_commit_changes_nothing_about_a_push() -> Result<()> {
        let (root, work) = setup_pair()?;
        let cfg = RepoConfig::default();
        let host = FakeHost::new();
        let push = || scan_and_push_branch(&work, &cfg, &host, 5, None, "drover/issue-5", PrStep::Keep);
        let base = git_stdout(&work, &["rev-parse", "HEAD"])?;
        let secret = format!("{}{}", concat!("gh", "p_"), "1234567890abcdefghij1234");
        commit(&work, "key.txt", &secret)?;
        let clean = git_stdout(&work, &["commit-tree", "HEAD~1^{tree}", "-p", "HEAD~1", "-m", "clean"])?;
        git_stdout(&work, &["replace", "HEAD", &clean])?;
        assert!(matches!(push()?, PushOutcome::LeakBlocked { published: false, .. }));
        assert_eq!(git_stdout(&work, &["ls-remote", "origin", "drover/issue-5"])?, "");

        git_stdout(&work, &["reset", "-q", "--hard", &base])?;
        commit(&work, "clean.txt", "public\n")?;
        let head = git_stdout(&work, &["rev-parse", "HEAD"])?;
        let around = git_stdout(&work, &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "around"])?;
        git_stdout(&work, &["replace", &base, &around])?;
        let PushOutcome::Pushed { head_sha, .. } = push()? else {
            bail!("the replacement made the branch look merged");
        };
        assert_eq!(head_sha, head);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_leak_the_lane_pushed_itself_is_reported() -> Result<()> {
        let (_root, work) = setup_pair()?;
        let cfg = RepoConfig::default();
        let host = FakeHost::new();
        let secret = format!("{}{}", concat!("gh", "p_"), "1234567890abcdefghij1234");
        let push = || scan_and_push_branch(&work, &cfg, &host, 5, None, "drover/issue-5", PrStep::Keep);
        commit(&work, "key.txt", &secret)?;
        commit(&work, "key.txt", "gone\n")?;
        for branch in ["drover/issue-5", "side"] {
            git_stdout(&work, &["push", "origin", &format!("HEAD:refs/heads/{branch}")])?;
        }
        for _ in 0..2 {
            assert!(matches!(push()?, PushOutcome::LeakBlocked { published: true, .. }));
        }
        git_stdout(&work, &["reset", "--soft", "origin/staging"])?;
        git_stdout(&work, &["commit", "-m", "clean"])?;
        assert!(matches!(push()?, PushOutcome::Pushed { .. }));
        assert!(matches!(push()?, PushOutcome::NothingToPush));
        Ok(())
    }

    #[test]
    fn a_rebased_branch_replaces_only_commits_the_checkout_had() -> Result<()> {
        let (root, work) = setup_pair()?;
        let cfg = RepoConfig::default();
        let host = FakeHost::new();
        let push = || scan_and_push_branch(&work, &cfg, &host, 5, None, "drover/issue-5", PrStep::Keep);
        let on_host = || -> Result<String> {
            let line = git_stdout(&work, &["ls-remote", "origin", "refs/heads/drover/issue-5"])?;
            Ok(line.split_whitespace().next().unwrap_or_default().to_string())
        };
        commit(&work, "work.txt", "done\n")?;
        assert!(matches!(push()?, PushOutcome::Pushed { .. }));
        assert_eq!(host.with_state(|s| s.cache_invalidations)?, 1, "the old head is cached");

        let other = root.join("other");
        git_stdout(
            &root,
            &["clone", "-q", &root.join("origin.git").to_string_lossy(), "other"],
        )?;
        git_stdout(&other, &["config", "user.name", "Other"])?;
        git_stdout(&other, &["config", "user.email", "other@example.com"])?;
        commit(&other, "base.txt", "moved on\n")?;
        git_stdout(&other, &["push", "-q", "origin", "HEAD:refs/heads/staging"])?;
        git_stdout(&work, &["fetch", "-q", "origin"])?;
        git_stdout(&work, &["rebase", "-q", "origin/staging"])?;
        assert!(matches!(push()?, PushOutcome::Pushed { .. }));
        assert_eq!(on_host()?, git_stdout(&work, &["rev-parse", "HEAD"])?);

        git_stdout(&other, &["fetch", "-q", "origin"])?;
        git_stdout(&other, &["checkout", "-q", "-B", "theirs", "origin/drover/issue-5"])?;
        commit(&other, "review.txt", "a person's fix\n")?;
        git_stdout(&other, &["push", "-q", "origin", "HEAD:refs/heads/drover/issue-5"])?;
        let theirs = on_host()?;
        git_stdout(&work, &["commit", "-q", "--amend", "-m", "rewritten"])?;
        let refused = push().err().context("a person's commit was replaced")?;
        assert!(refused.to_string().contains("this checkout never had"), "{refused:#}");
        assert_eq!(on_host()?, theirs);
        Ok(())
    }

    #[test]
    fn a_pr_the_host_failed_to_create_is_opened_once_by_a_later_call() -> Result<()> {
        let (_root, work) = setup_pair()?;
        let cfg = RepoConfig::default();
        let host = FakeHost::new();
        let push = || scan_and_push_branch(&work, &cfg, &host, 5, Some("Fix"), "drover/issue-5", PrStep::Open);
        assert!(matches!(push()?, PushOutcome::NothingToPush));
        commit(&work, "work.txt", "done\n")?;
        host.with_state(|s| s.fail_create_pr = true)?;
        assert!(push().is_err());
        host.with_state(|s| s.fail_create_pr = false)?;
        for _ in 0..2 {
            assert!(matches!(push()?, PushOutcome::Pushed { pr: Some(_), .. }));
        }
        assert_eq!(host.list_open_prs()?.len(), 1);

        let head = git_stdout(&work, &["rev-parse", "HEAD"])?;
        host.with_state(|s| {
            for pr in s.prs.values_mut() {
                pr.state = "closed".into();
                pr.head_sha.clone_from(&head);
            }
        })?;
        assert!(
            matches!(push()?, PushOutcome::NothingToPush),
            "a closed PR stays closed"
        );
        Ok(())
    }
}
