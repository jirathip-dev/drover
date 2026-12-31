use crate::test_support::{git, init_git_fixture, push_change, sha, strings};
use crate::worktree::manager::WorktreeManager;
use crate::worktree::{BranchFacts, UpdateOutcome};
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn bare_overlap_probe_checks_each_exact_head_without_touching_a_checkout_or_refs() -> Result<()> {
    let (tmp, seed, work, cfg) = init_git_fixture("overlap")?;
    let contents = "one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n";
    push_change(&seed, "staging", "", "shared", contents)?;
    let earlier = push_change(&seed, "first", "staging", "shared", &contents.replace("one", "first"))?;
    let later = push_change(&seed, "second", "staging", "shared", &contents.replace("ten", "second"))?;
    let moved = push_change(&seed, "second", "", "shared", &contents.replace("one", "collision"))?;
    let wt = crate::worktree::manager::GitWorktreeManager { work_dir: work.clone() };
    assert!(!wt.heads_merge_cleanly("demo", &cfg, &earlier, &later));
    let bare = crate::worktree::ensure_bare(&work, "demo", &cfg)?;
    let refs = git(&bare, &["show-ref"])?;
    let head = git(&seed, &["rev-parse", "HEAD"])?;
    std::fs::write(seed.join("shared"), "staged edit")?;
    git(&seed, &["add", "shared"])?;
    std::fs::write(seed.join("shared"), "unstaged edit")?;
    let index = git(&seed, &["write-tree"])?;
    assert!(wt.heads_merge_cleanly("demo", &cfg, &earlier, &later));
    for unknown_or_conflict in [&moved[..], &sha('f'), "second", "HEAD", "--help"] {
        assert!(!wt.heads_merge_cleanly("demo", &cfg, &earlier, unknown_or_conflict));
    }
    assert_eq!(git(&bare, &["show-ref"])?, refs);
    assert!(!bare.join("index").exists());
    assert_eq!(git(&seed, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(&seed, &["write-tree"])?, index);
    assert_eq!(std::fs::read_to_string(seed.join("shared"))?, "unstaged edit");
    drop(std::fs::remove_dir_all(tmp));
    Ok(())
}

#[test]
fn a_conflict_is_seen_when_a_later_directory_merges_cleanly() -> Result<()> {
    let (tmp, seed, work, cfg) = init_git_fixture("masked-conflict")?;
    let list = "one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n";
    push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let base = push_change(&seed, "staging", "", "b/list.txt", list)?;
    push_change(&seed, "first", &base, "b/list.txt", &list.replace("one", "first"))?;
    let clean = push_change(&seed, "second", &base, "b/list.txt", &list.replace("ten", "second"))?;
    let earlier = push_change(&seed, "first", "first", "a.txt", "ours\n")?;
    let later = push_change(&seed, "second", "second", "a.txt", "theirs\n")?;
    push_change(&seed, "staging", &earlier, "c.txt", "landed\n")?;
    crate::worktree::ensure_bare(&work, "demo", &cfg)?;
    let wm = crate::worktree::manager::GitWorktreeManager { work_dir: work };

    assert!(!wm.heads_merge_cleanly("demo", &cfg, &earlier, &later));
    assert!(!wm.heads_merge_cleanly("demo", &cfg, &later, &earlier));
    assert!(wm.conflicts_with_integration("demo", &cfg, &later)?);
    assert!(wm.heads_merge_cleanly("demo", &cfg, &earlier, &clean));
    assert!(!wm.conflicts_with_integration("demo", &cfg, &clean)?);
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn issue_508_only_a_conflict_in_rebuilt_files_alone_does_not_count() -> Result<()> {
    let (tmp, seed, work, mut cfg) = init_git_fixture("rebuilt-files")?;
    push_change(&seed, "staging", "", "gen/a b.txt", "base\n")?;
    let base = push_change(&seed, "staging", "", "code.txt", "base\n")?;
    let list = push_change(&seed, "first", &base, "gen/a b.txt", "ours\n")?;
    let both = push_change(&seed, "first", "", "code.txt", "ours\n")?;
    let later = push_change(&seed, "second", &base, "gen/a b.txt", "theirs\n")?;
    let later_both = push_change(&seed, "second", "", "code.txt", "theirs\n")?;
    crate::worktree::ensure_bare(&work, "demo", &cfg)?;
    let wm = crate::worktree::manager::GitWorktreeManager { work_dir: work };

    assert!(!wm.heads_merge_cleanly("demo", &cfg, &list, &later));
    cfg.resolve_cmd = Some("true".into());
    assert!(!wm.heads_merge_cleanly("demo", &cfg, &list, &later));
    cfg.rebuild.resolve_files = strings(&["gen/a b.txt"]);
    assert!(wm.heads_merge_cleanly("demo", &cfg, &list, &later));
    assert!(!wm.heads_merge_cleanly("demo", &cfg, &both, &later_both));
    assert!(!wm.heads_merge_cleanly("demo", &cfg, &list, &sha('f')));
    cfg.rebuild.resolve_files = strings(&["gen"]);
    assert!(!wm.heads_merge_cleanly("demo", &cfg, &list, &later));
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn issue_486_changelog_entries_of_two_branches_merge_and_other_conflicts_stay() -> Result<()> {
    use crate::worktree::{ensure_issue_worktree, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("changelog-union")?;
    let changelog = |entries: &str| format!("# Changelog\n\n## [Unreleased]\n\n### Added\n\n{entries}- Old (#1).\n");
    let (one, two) = ("- First,\n  on two lines (#2).\n", "- Second (#3).\n");
    let attributes = include_str!("../../../../../.gitattributes");
    push_change(&seed, "staging", "", ".gitattributes", attributes)?;
    push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let base = push_change(&seed, "staging", "", "CHANGELOG.md", &changelog(""))?;
    let entry = push_change(&seed, "drover/issue-3", &base, "CHANGELOG.md", &changelog(two))?;
    let clash = push_change(&seed, "drover/issue-4", &entry, "a.txt", "ours\n")?;
    push_change(&seed, "staging", &base, "a.txt", "theirs\n")?;
    let landed = push_change(&seed, "staging", "", "CHANGELOG.md", &changelog(one))?;
    let wm = crate::worktree::manager::GitWorktreeManager { work_dir: work.clone() };

    assert!(!wm.conflicts_with_integration("demo", &cfg, &entry)?);
    assert!(wm.conflicts_with_integration("demo", &cfg, &clash)?);
    assert!(wm.heads_merge_cleanly("demo", &cfg, &landed, &entry));
    assert!(!wm.heads_merge_cleanly("demo", &cfg, &landed, &clash));

    let wt = ensure_issue_worktree(&work, "demo", &cfg, 3, "drover/issue-3")?.worktree;
    let updated = update_branch(&cfg, &wt, "drover/issue-3", &entry)?;
    assert!(matches!(updated, UpdateOutcome::Updated { .. }), "{updated:?}");
    let merged = std::fs::read_to_string(wt.join("CHANGELOG.md"))?;
    assert_eq!(merged, changelog(&format!("{two}{one}")));

    let wt = ensure_issue_worktree(&work, "demo", &cfg, 4, "drover/issue-4")?.worktree;
    assert_eq!(
        update_branch(&cfg, &wt, "drover/issue-4", &clash)?,
        UpdateOutcome::Conflict {
            files: strings(&["a.txt"]),
            refused: None,
        }
    );
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_branch_facts_and_update_merge_against_a_real_repo() -> Result<()> {
    use crate::worktree::{branch_facts, ensure_issue_worktree, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("git")?;
    let origin = tmp.join("origin.git");
    let base = push_change(&seed, "staging", "", "a.txt", "one\n")?;
    let clean = push_change(&seed, "drover/issue-1", &base, "b.txt", "pr one\n")?;
    let clash = push_change(&seed, "drover/issue-2", &base, "a.txt", "pr two\n")?;
    push_change(&seed, "staging", &base, "a.txt", "staging moved\n")?;

    let unknown = sha('d');
    let facts = branch_facts(&work, "demo", &cfg, &[clean.clone(), clash.clone(), unknown.clone()])?;
    let expect = |behind, files: &[&str]| {
        Some(BranchFacts {
            behind,
            files: strings(files),
        })
    };
    assert_eq!(facts.get(&clean).cloned(), expect(true, &["b.txt"]));
    assert_eq!(facts.get(&clash).cloned(), expect(true, &["a.txt"]));
    assert!(!facts.contains_key(&unknown));

    let wt1 = ensure_issue_worktree(&work, "demo", &cfg, 1, "drover/issue-1")?.worktree;
    let UpdateOutcome::Updated { head, files, .. } = update_branch(&cfg, &wt1, "drover/issue-1", &clean)? else {
        return Err(anyhow!("expected a pushed merge"));
    };
    assert!(files.is_empty(), "{files:?}");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/drover/issue-1"])?, head);
    git(&wt1, &["merge-base", "--is-ancestor", &clean, &head])?;
    let after = branch_facts(&work, "demo", &cfg, std::slice::from_ref(&head))?;
    assert_eq!(after.get(&head).cloned(), expect(false, &["b.txt"]));
    assert_eq!(
        update_branch(&cfg, &wt1, "drover/issue-1", &head)?,
        UpdateOutcome::UpToDate
    );

    let wt2 = ensure_issue_worktree(&work, "demo", &cfg, 2, "drover/issue-2")?.worktree;
    let got = update_branch(&cfg, &wt2, "drover/issue-2", &clash)?;
    assert_eq!(
        got,
        UpdateOutcome::Conflict {
            files: strings(&["a.txt"]),
            refused: None,
        }
    );
    assert_eq!(git(&wt2, &["status", "--porcelain"])?, "");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/drover/issue-2"])?, clash);
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_update_merge_reports_shared_files_on_clean_three_way_merge() -> Result<()> {
    use crate::worktree::{ensure_issue_worktree, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("shared")?;
    let base = push_change(&seed, "staging", "", "a.txt", "line1\nline2\nline3\nline4\nline5\n")?;
    let pr_head = push_change(
        &seed,
        "drover/issue-3",
        &base,
        "a.txt",
        "line1\nline2\nline3\nline4\npr three\n",
    )?;
    push_change(
        &seed,
        "staging",
        &base,
        "a.txt",
        "staging moved\nline2\nline3\nline4\nline5\n",
    )?;
    let wt = ensure_issue_worktree(&work, "demo", &cfg, 3, "drover/issue-3")?.worktree;
    let UpdateOutcome::Updated { files, .. } = update_branch(&cfg, &wt, "drover/issue-3", &pr_head)? else {
        return Err(anyhow!("expected a clean 3-way merge"));
    };
    assert_eq!(files, strings(&["a.txt"]));
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

fn isolate_global_excludes(tmp: &Path, repo: &Path) -> Result<()> {
    let empty = tmp.join("empty-global-ignore");
    std::fs::write(&empty, "")?;
    git(repo, &["config", "core.excludesFile", &empty.to_string_lossy()])?;
    Ok(())
}

#[test]
fn untracked_antigravity_skill_does_not_mark_worktree_dirty_or_block_update_branch() -> Result<()> {
    use crate::worktree::{ensure_issue_worktree, is_dirty, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("antigravity-untracked")?;
    let origin = tmp.join("origin.git");
    let base = push_change(&seed, "staging", "", "a.txt", "one\n")?;
    let pr_head = push_change(&seed, "drover/issue-102", &base, "b.txt", "pr\n")?;
    push_change(&seed, "staging", &base, "a.txt", "two\n")?;

    let paths = ensure_issue_worktree(&work, "demo", &cfg, 102, "drover/issue-102")?;
    isolate_global_excludes(&tmp, &paths.worktree)?;

    let skill = paths.worktree.join("skills/system/run-workflow/SKILL.md");
    if let Some(parent) = skill.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&skill, "# run-workflow\n")?;

    assert!(
        !is_dirty(&cfg, &paths.worktree)?,
        "untracked skill file must be ignored"
    );
    let UpdateOutcome::Updated { head, files, .. } =
        update_branch(&cfg, &paths.worktree, "drover/issue-102", &pr_head)?
    else {
        return Err(anyhow!("expected clean update_branch with untracked skill file"));
    };
    assert!(files.is_empty(), "{files:?}");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/drover/issue-102"])?, head);

    std::fs::write(paths.bare.join("info/exclude"), "")?;
    assert!(
        is_dirty(&cfg, &paths.worktree)?,
        "without info/exclude the untracked skill file would mark the worktree dirty"
    );
    git(&seed, &["fetch", "-q", "origin"])?;
    let next_head = push_change(&seed, "drover/issue-102", &head, "c.txt", "more\n")?;
    let refreshed = ensure_issue_worktree(&work, "demo", &cfg, 102, "drover/issue-102")?;
    assert!(!is_dirty(&cfg, &refreshed.worktree)?);
    assert_eq!(git(&refreshed.worktree, &["rev-parse", "HEAD"])?, next_head);

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn tracked_antigravity_skill_path_remains_affected_by_dirty_check_and_update_branch() -> Result<()> {
    use crate::worktree::{ensure_issue_worktree, is_dirty, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("antigravity-tracked")?;
    isolate_global_excludes(&tmp, &seed)?;

    let skill_rel = "skills/system/run-workflow/SKILL.md";
    let base = push_change(&seed, "staging", "", skill_rel, "tracked v1\n")?;
    let pr_head = push_change(&seed, "drover/issue-103", &base, "feature.txt", "feat\n")?;
    push_change(&seed, "staging", &base, "other.txt", "upstream\n")?;

    let paths = ensure_issue_worktree(&work, "demo", &cfg, 103, "drover/issue-103")?;
    isolate_global_excludes(&tmp, &paths.worktree)?;

    assert!(!is_dirty(&cfg, &paths.worktree)?);

    std::fs::write(paths.worktree.join(skill_rel), "tracked local edit\n")?;
    assert!(is_dirty(&cfg, &paths.worktree)?);
    let err = update_branch(&cfg, &paths.worktree, "drover/issue-103", &pr_head)
        .err()
        .ok_or_else(|| anyhow!("expected update_branch to reject dirty tracked skill file"))?;
    assert!(err.to_string().contains("uncommitted changes"), "{err}");

    git(&paths.worktree, &["checkout", "--", skill_rel])?;
    assert!(!is_dirty(&cfg, &paths.worktree)?);
    let UpdateOutcome::Updated { files, .. } = update_branch(&cfg, &paths.worktree, "drover/issue-103", &pr_head)?
    else {
        return Err(anyhow!(
            "expected update_branch to succeed after reverting tracked edit"
        ));
    };
    assert!(files.is_empty(), "{files:?}");

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_worktree_manager_prepare_job_branch_facts_and_run_checks() -> Result<()> {
    use crate::worktree::manager::GitWorktreeManager;
    let (tmp, seed, work, cfg) = init_git_fixture("gwm-methods")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "drover/issue-7", &base, "feat.txt", "feat\n")?;
    push_change(&seed, "staging", &base, "upstream.txt", "ahead\n")?;

    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 7, "drover/issue-7")?;
    assert_eq!(wt, work.join("demo/issue-7"));
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);

    let job_wt = wm.prepare_job("demo", &cfg, "audit")?;
    assert_eq!(job_wt, work.join("demo/job-audit"));
    assert!(job_wt.join("upstream.txt").exists());

    let facts = wm.branch_facts("demo", &cfg, std::slice::from_ref(&head))?;
    let f = facts
        .get(&head)
        .ok_or_else(|| anyhow!("missing branch facts for {head}"))?;
    assert!(f.behind, "branch must be behind updated staging: {f:?}");
    assert_eq!(f.files, vec!["feat.txt".to_string()]);

    let env = BTreeMap::new();
    let (ok, out) = wm.run_checks(&wt, "printf 'gwm-pass-token'", &env)?;
    assert!(ok, "{out}");
    assert!(out.contains("gwm-pass-token"), "{out}");
    let (ok_fail, out_fail) = wm.run_checks(&wt, "printf 'gwm-fail-token' >&2; exit 1", &env)?;
    assert!(!ok_fail, "{out_fail}");
    assert!(out_fail.contains("gwm-fail-token"), "{out_fail}");

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_worktree_manager_paths_lab_remote_head_and_delete_branch() -> Result<()> {
    use crate::worktree::manager::GitWorktreeManager;
    use std::collections::BTreeSet;

    let (tmp, seed, work, cfg) = init_git_fixture("gwm-extra")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "drover/issue-9", &base, "b.txt", "feat\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;

    assert_eq!(wm.issue_worktree("demo", &cfg, 9), Some(work.join("demo/issue-9")));
    assert!(wm.ratchet_lab(&cfg, &wt, BTreeSet::new()).is_some());
    assert_eq!(wm.remote_head("demo", &cfg, "drover/issue-9")?, Some(head));
    assert_eq!(wm.remote_head("demo", &cfg, "drover/missing-branch")?, None);

    wm.delete_branch("demo", &cfg, "drover/issue-9")?;
    assert_eq!(wm.remote_head("demo", &cfg, "drover/issue-9")?, None);

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn protected_branches_are_never_updated_or_deleted() -> Result<()> {
    use crate::worktree::manager::GitWorktreeManager;
    use crate::worktree::update_branch;

    let (tmp, seed, work, cfg) = init_git_fixture("protected")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    for branch in ["main", "master", "promote/abc"] {
        push_change(&seed, branch, &base, "old.txt", branch)?;
    }
    push_change(&seed, "staging", &base, "new.txt", "unreviewed\n")?;
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    for branch in ["main", "master", "promote/abc", "staging"] {
        let before = wm
            .remote_head("demo", &cfg, branch)?
            .ok_or_else(|| anyhow!("missing {branch}"))?;
        let updated = update_branch(&cfg, &wt, branch, &before).err();
        assert!(updated.is_some_and(|e| e.to_string().contains("refused")), "{branch}");
        let deleted = wm.delete_branch("demo", &cfg, branch).err();
        assert!(deleted.is_some_and(|e| e.to_string().contains("refused")), "{branch}");
        assert_eq!(wm.remote_head("demo", &cfg, branch)?, Some(before), "{branch}");
    }
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_worktree_manager_reads_the_real_checkout_and_compares_heads_with_integration() -> Result<()> {
    use crate::worktree::manager::GitWorktreeManager;
    let (tmp, seed, work, cfg) = init_git_fixture("gwm-reads")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "drover/issue-4", &base, "a.txt", "ours\n")?;
    let gates = crate::ratchet::invariants::gates_dir();
    let law = push_change(
        &seed,
        "law",
        &base,
        &format!("{gates}/new.toml"),
        "about = \"L1\"\n[law]\n",
    )?;
    push_change(&seed, "staging", &base, "a.txt", "theirs\n")?;
    let wm = GitWorktreeManager { work_dir: work };
    let wt = wm.prepare("demo", &cfg, 4, "drover/issue-4")?;

    assert_eq!(wm.checked_out_head(&cfg, &wt)?.as_ref(), Some(&head));
    assert_eq!(wm.checked_out_branch(&cfg, &wt)?.as_deref(), Some("drover/issue-4"));
    assert_eq!(wm.is_dirty(&cfg, &wt)?, Some(false));
    std::fs::write(wt.join("a.txt"), "edited\n")?;
    assert_eq!(wm.is_dirty(&cfg, &wt)?, Some(true));
    let checkout = wm.checkout_within(&cfg, &wt, &crate::worktree::Bounds::default())?;
    assert_eq!((checkout.head.as_ref(), checkout.dirty), (Some(&head), Some(true)));
    assert_eq!(checkout.branch.as_deref(), Some("drover/issue-4"));

    assert!(wm.conflicts_with_integration("demo", &cfg, &head)?);
    assert!(!wm.conflicts_with_integration("demo", &cfg, &law)?);
    assert_eq!(wm.changed_lines("demo", &cfg, &head)?, Some(2));
    assert_eq!(wm.law_list_change("demo", &cfg, &head)?, None);
    let added = wm.law_list_change("demo", &cfg, &law)?.map(|change| change.added);
    assert_eq!(added, Some(strings(&["L1"])));
    let private = crate::config::RepoConfig {
        private_names: strings(&["L1"]),
        ..cfg.clone()
    };
    let shown = wm.law_list_change("demo", &private, &law)?.map(|change| change.diff);
    assert_eq!(
        shown,
        Some(private.scrub("+ L1")),
        "the owner's question holds no private name"
    );
    let secret = crate::config::RepoConfig {
        env: [("LINK".to_string(), "about-L1".to_string())].into(),
        ..cfg.clone()
    };
    let link = format!("{gates}/link.toml");
    let named = push_change(&seed, "law-link", &base, &link, "about = \"see about-L1\"\n[law]\n")?;
    let shown = wm.law_list_change("demo", &secret, &named)?.map(|change| change.diff);
    assert_eq!(
        shown.as_deref(),
        Some("+ see ***"),
        "and no value of the repo's environment"
    );

    assert!(wm.batch_tree().is_some());
    let limit = crate::worktree::Bounds::within(Some(std::time::Duration::from_secs(60)));
    for (cmd, passed) in [("printf limited", true), ("printf limited; exit 1", false)] {
        let (ok, out) = wm.run_checks_limited(&wt, cmd, &BTreeMap::new(), None, &limit)?;
        assert_eq!((ok, out.trim()), (passed, "limited"));
    }
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}
