use crate::config::RepoConfig;
use crate::git::{git_command, git_with_auth};
use crate::host::{build_host, RepoHost};
use crate::model::{HistoryBundle, HistoryComment, HistoryIssue, HistoryPr, ImportSummary, ProviderKind};
use crate::service::DroverService;
use crate::worktree::ensure_bare;
use anyhow::{bail, ensure, Context, Result};
use drover_leakscan::{scan_commits, scan_labeled_texts, ScanReport};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct MoveOptions {
    pub repo: String,
    pub target_provider: ProviderKind,
    pub target_slug: String,
    pub target_api_url: Option<String>,
    pub target_web_url: Option<String>,
    pub target_token_file: Option<std::path::PathBuf>,
    pub target_clone_url: Option<String>,
    pub apply: bool,
    pub skip_existing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveReport {
    pub repo: String,
    pub source_provider: String,
    pub source_slug: String,
    pub target_provider: String,
    pub target_slug: String,
    pub issues_exported: usize,
    pub prs_exported: usize,
    pub comments_exported: usize,
    pub collisions: Vec<u64>,
    pub leak_report: ScanReport,
    pub applied: bool,
    pub import_summary: Option<ImportSummary>,
    /// What this move leaves behind on the source.
    #[serde(default)]
    pub not_moved: Vec<String>,
    pub config_snippet: String,
}

const PUSH_CHUNK: usize = 100;

fn map_comments(mut comments: Vec<crate::model::HostComment>) -> Vec<HistoryComment> {
    comments.sort_by_key(|c| (c.created_at, c.id));
    comments
        .into_iter()
        .map(|c| HistoryComment {
            author: c.author,
            body: c.body,
            created_at: c.created_at,
        })
        .collect()
}

#[derive(Default)]
struct GuessedTimes {
    closed: usize,
    created: usize,
    merged: usize,
}

impl GuessedTimes {
    fn notes(&self) -> Vec<String> {
        let counts = [
            (self.closed, "close time of", "issues"),
            (self.created, "creation time of", "pull requests"),
            (self.merged, "merge time of", "pull requests"),
        ];
        let missing = counts.into_iter().filter(|(count, ..)| *count > 0);
        missing
            .map(|(count, what, kind)| {
                format!("the {what} {count} {kind}: the source does not give it, so their last update time is used")
            })
            .collect()
    }
}

fn export_issues(host: &dyn RepoHost, guessed: &mut GuessedTimes) -> Result<Vec<HistoryIssue>> {
    let issues = host.list_all_issues()?;
    let mut out = Vec::with_capacity(issues.len());
    for issue in issues {
        let comments = host
            .list_issue_comments(issue.number)
            .with_context(|| format!("exporting the comments of issue #{}", issue.number))?;
        let comments = map_comments(comments);
        let is_closed = issue.state.eq_ignore_ascii_case("closed");
        let updated_at = issue.updated_at.max(issue.created_at);
        if is_closed && issue.closed_at.is_none() {
            guessed.closed += 1;
        }
        out.push(HistoryIssue {
            number: issue.number,
            title: issue.title,
            body: issue.body,
            state: issue.state,
            labels: issue.labels,
            created_at: issue.created_at,
            updated_at,
            closed_at: is_closed.then(|| issue.closed_at.unwrap_or(updated_at)),
            author: issue.author,
            comments,
        });
    }
    Ok(out)
}

fn export_prs(host: &dyn RepoHost, guessed: &mut GuessedTimes) -> Result<Vec<HistoryPr>> {
    let prs = host.list_all_prs()?;
    let mut out = Vec::with_capacity(prs.len());
    for pr in prs {
        let comments = host
            .list_pr_comments(pr.number)
            .with_context(|| format!("exporting the comments of PR #{}", pr.number))?;
        let comments = map_comments(comments);
        let merged = pr.state.eq_ignore_ascii_case("merged");
        let merge_sha = if merged {
            host.merge_commit(pr.number)
                .with_context(|| format!("exporting the merge commit of PR #{}", pr.number))?
        } else {
            None
        };
        let created_at = Some(pr.created_at).filter(|at| *at > 0);
        guessed.created += usize::from(created_at.is_none());
        guessed.merged += usize::from(merged && pr.merged_at.is_none());
        out.push(HistoryPr {
            number: pr.number,
            issue: pr.issue,
            head_branch: pr.head_branch,
            base_branch: pr.base_branch,
            title: pr.title,
            body: pr.body,
            head_sha: pr.head_sha,
            state: pr.state,
            draft: pr.draft,
            labels: pr.labels,
            merge_sha,
            created_at: created_at.unwrap_or(pr.updated_at),
            updated_at: pr.updated_at,
            merged_at: merged.then(|| pr.merged_at.unwrap_or(pr.updated_at)),
            author: pr.author,
            comments,
        });
    }
    Ok(out)
}

fn export_history(host: &dyn RepoHost, slug: &str) -> Result<(HistoryBundle, Vec<String>)> {
    let mut guessed = GuessedTimes::default();
    let bundle = HistoryBundle {
        source_provider: host.provider_name().into(),
        source_slug: slug.into(),
        issues: export_issues(host, &mut guessed)?,
        prs: export_prs(host, &mut guessed)?,
    };
    let mut gaps = guessed.notes();
    if !bundle.prs.is_empty() {
        gaps.extend(host.unread_history().iter().map(ToString::to_string));
    }
    Ok((bundle, gaps))
}

#[must_use]
pub(crate) fn scan_history_bundle(bundle: &HistoryBundle, private_names: &[String]) -> ScanReport {
    let mut pairs: Vec<(String, &str)> = Vec::new();
    for i in &bundle.issues {
        pairs.push((format!("issue#{}:title", i.number), i.title.as_str()));
        pairs.push((format!("issue#{}:body", i.number), i.body.as_str()));
        pairs.extend(
            i.labels
                .iter()
                .map(|l| (format!("issue#{}:label", i.number), l.as_str())),
        );
        for (idx, c) in i.comments.iter().enumerate() {
            pairs.push((format!("issue#{}:comment#{}", i.number, idx + 1), c.body.as_str()));
        }
    }
    for p in &bundle.prs {
        pairs.push((format!("pr#{}:title", p.number), p.title.as_str()));
        pairs.push((format!("pr#{}:body", p.number), p.body.as_str()));
        pairs.push((format!("pr#{}:branch", p.number), p.head_branch.as_str()));
        pairs.extend(p.labels.iter().map(|l| (format!("pr#{}:label", p.number), l.as_str())));
        for (idx, c) in p.comments.iter().enumerate() {
            pairs.push((format!("pr#{}:comment#{}", p.number, idx + 1), c.body.as_str()));
        }
    }
    scan_labeled_texts(pairs.iter().map(|(loc, text)| (loc.as_str(), *text)), private_names)
}

pub(crate) fn detect_number_collisions(bundle: &HistoryBundle, target: &dyn RepoHost) -> Result<Vec<u64>> {
    let mut existing = BTreeSet::new();
    for i in target.list_all_issues().context("listing the target's issues")? {
        existing.insert(i.number);
    }
    for p in target.list_all_prs().context("listing the target's PRs")? {
        existing.insert(p.number);
    }
    let mut hits = BTreeSet::new();
    for i in &bundle.issues {
        if existing.contains(&i.number) {
            hits.insert(i.number);
        }
    }
    for p in &bundle.prs {
        if existing.contains(&p.number) {
            hits.insert(p.number);
        }
    }
    Ok(hits.into_iter().collect())
}

fn moved_key(body: &str) -> Option<&str> {
    let (before, rest) = body.split_once("Moved from `")?;
    let (key, _) = rest.split_once('`')?;
    (before.len() <= 300).then_some(key)
}

fn import_comments(
    issue: &HistoryIssue,
    key: &str,
    number: u64,
    resumed: bool,
    target: &dyn RepoHost,
) -> Result<usize> {
    let there = if resumed {
        target.list_issue_comments(number)?
    } else {
        Vec::new()
    };
    let mut imported = 0;
    for (index, c) in issue.comments.iter().enumerate() {
        let mark = format!("Moved comment {} from `{key}`", index + 1);
        if there.iter().any(|t| t.body.contains(&mark)) {
            continue;
        }
        target.comment_issue(number, &format!("> {mark}\n\n**{}**:\n\n{}", c.author, c.body))?;
        imported += 1;
    }
    Ok(imported)
}

pub(crate) fn import_history_into(
    bundle: &HistoryBundle,
    target: &dyn RepoHost,
    skip_existing: bool,
) -> Result<ImportSummary> {
    if let Some(summary) = target.import_history(bundle, skip_existing)? {
        return Ok(summary);
    }
    let mut summary = ImportSummary {
        prs_skipped: bundle.prs.len(),
        ..ImportSummary::default()
    };
    let there = target.list_all_issues().context("listing the target's issues")?;
    let moved: HashMap<&str, _> = there.iter().filter_map(|i| Some((moved_key(&i.body)?, i))).collect();
    let mut sorted_issues: Vec<&HistoryIssue> = bundle.issues.iter().collect();
    sorted_issues.sort_by_key(|i| i.number);
    for issue in sorted_issues {
        let key = format!("{}#{}", bundle.source_slug, issue.number);
        let earlier = moved.get(key.as_str());
        let (number, open) = if let Some(found) = earlier {
            summary.issues_skipped += 1;
            (found.number, !found.state.eq_ignore_ascii_case("closed"))
        } else {
            let source = &bundle.source_provider;
            let body = format!(
                "<!-- drover-moved: {source}:{key} -->\n> Moved from `{key}`\n\n{}",
                issue.body
            );
            let created = target.create_issue(&issue.title, &body, &issue.labels)?;
            summary.issues_imported += 1;
            (created.number, true)
        };
        summary.comments_imported += import_comments(issue, &key, number, earlier.is_some(), target)?;
        if open && issue.state.eq_ignore_ascii_case("closed") {
            target.close_issue(number)?;
        }
    }
    Ok(summary)
}

struct MovedRef {
    sha: String,
    name: String,
}

fn moved_refs(bare: &Path) -> Result<Vec<MovedRef>> {
    let cfg = RepoConfig::default();
    let format = "--format=%(objectname) %(refname)";
    let listed = git_with_auth(
        &cfg,
        &["for-each-ref", format, "refs/remotes/origin", "refs/tags"],
        Some(bare),
    )?;
    let refs = listed.lines().filter_map(|line| line.split_once(' '));
    Ok(refs
        .filter(|(_, name)| *name != "refs/remotes/origin/HEAD")
        .map(|(sha, name)| MovedRef {
            sha: sha.to_string(),
            name: name.replacen("refs/remotes/origin/", "refs/heads/", 1),
        })
        .collect())
}

fn scan_refs(bare: &Path, refs: &[MovedRef], private_names: &[String]) -> Result<ScanReport> {
    let tags = git_with_auth(
        &RepoConfig::default(),
        &["for-each-ref", "--format=%(contents)", "refs/tags"],
        Some(bare),
    )?;
    let names: Vec<&str> = refs.iter().map(|r| r.name.as_str()).collect();
    let texts = [("branch and tag names", names.join("\n")), ("tag-message", tags)];
    let mut report = scan_labeled_texts(texts.iter().map(|(at, text)| (*at, text.as_str())), private_names);
    let tips: BTreeSet<&str> = refs.iter().map(|r| r.sha.as_str()).collect();
    if !tips.is_empty() {
        let tips: Vec<&str> = tips.into_iter().collect();
        report.extend(scan_commits(bare, &tips, private_names)?);
    }
    Ok(report)
}

fn push_refs(bare: &Path, target: &RepoConfig, target_url: &str, refs: &[MovedRef]) -> Result<()> {
    for chunk in refs.chunks(PUSH_CHUNK) {
        let out = git_command(target)?
            .current_dir(bare)
            .args(["push", target_url])
            .args(chunk.iter().map(|r| format!("{}:{}", r.sha, r.name)))
            .output()
            .context("pushing branches and tags to the target")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("pushing branches and tags failed ({}): {}", out.status, stderr.trim());
        }
    }
    Ok(())
}

fn left_behind(opts: &MoveOptions, bundle: &HistoryBundle, gaps: Vec<String>) -> Vec<String> {
    let mut left = gaps;
    if opts.target_provider != ProviderKind::Anvil && !bundle.issues.is_empty() {
        left.push(format!(
            "the numbers, dates and authors of {} issues: only Anvil can import them",
            bundle.issues.len()
        ));
    }
    if opts.target_provider != ProviderKind::Anvil && !bundle.prs.is_empty() {
        let comments: usize = bundle.prs.iter().map(|p| p.comments.len()).sum();
        left.push(format!(
            "{} pull requests and their {comments} comments: only Anvil can import pull requests",
            bundle.prs.len()
        ));
    }
    if opts.target_clone_url.is_none() {
        left.push("branches and tags: no --clone-url was given".into());
    }
    left
}

fn render_config_snippet(repo: &str, target_cfg: &RepoConfig) -> String {
    let mut lines = vec![
        format!("[repo.{repo}]"),
        format!("provider = \"{}\"", target_cfg.provider.as_str()),
        format!("slug = \"{}\"", target_cfg.slug),
        format!("integration = \"{}\"", target_cfg.integration),
    ];
    if let Some(api) = &target_cfg.api_url {
        lines.push(format!("api_url = \"{api}\""));
    }
    if let Some(web) = &target_cfg.web_url {
        lines.push(format!("web_url = \"{web}\""));
    }
    if let Some(tok) = &target_cfg.token_file {
        lines.push(format!("token_file = \"{}\"", tok.display()));
    }
    if let Some(clone) = &target_cfg.clone_url {
        lines.push(format!("clone_url = \"{clone}\""));
    }
    lines.join("\n")
}

fn target_repo_config(src: &RepoConfig, opts: &MoveOptions) -> RepoConfig {
    let mut dst = src.clone();
    dst.provider = opts.target_provider;
    dst.slug.clone_from(&opts.target_slug);
    dst.api_url.clone_from(&opts.target_api_url);
    dst.web_url.clone_from(&opts.target_web_url);
    dst.token_file.clone_from(&opts.target_token_file);
    dst.clone_url.clone_from(&opts.target_clone_url);
    dst
}

struct Move<'a> {
    opts: &'a MoveOptions,
    source: &'a RepoConfig,
    target: RepoConfig,
    source_host: &'a dyn RepoHost,
    target_host: &'a dyn RepoHost,
    bare: &'a Path,
}

impl Move<'_> {
    fn apply(
        &self,
        bundle: &HistoryBundle,
        refs: &[MovedRef],
        leaks: &ScanReport,
        taken: &[u64],
    ) -> Result<ImportSummary> {
        ensure!(
            leaks.is_clean(),
            "drover move refused — leak scan found potential secrets/private names: {}",
            leaks.summary()
        );
        ensure!(
            taken.is_empty() || self.opts.skip_existing || self.opts.target_provider != ProviderKind::Anvil,
            "drover move refused — target Anvil repo already has conflicting numbers: {taken:?} (pass --skip-existing to skip)"
        );
        if let Some(url) = self.target.clone_url.as_deref() {
            push_refs(self.bare, &self.target, url, refs)?;
        }
        import_history_into(bundle, self.target_host, self.opts.skip_existing)
    }

    fn run(self) -> Result<MoveReport> {
        let (bundle, gaps) = export_history(self.source_host, &self.source.slug)?;
        let refs = moved_refs(self.bare)?;
        let private_names = &self.source.private_names;
        let mut leak_report = scan_history_bundle(&bundle, private_names);
        leak_report.extend(scan_refs(self.bare, &refs, private_names).context("the leak scan did not finish")?);
        let collisions = detect_number_collisions(&bundle, self.target_host)?;
        let import_summary = if self.opts.apply {
            Some(self.apply(&bundle, &refs, &leak_report, &collisions)?)
        } else {
            None
        };
        let issue_comments = bundle.issues.iter().map(|i| i.comments.len());
        let pr_comments = bundle.prs.iter().map(|p| p.comments.len());
        Ok(MoveReport {
            repo: self.opts.repo.clone(),
            source_provider: self.source.provider.as_str().into(),
            source_slug: self.source.slug.clone(),
            target_provider: self.target.provider.as_str().into(),
            config_snippet: render_config_snippet(&self.opts.repo, &self.target),
            target_slug: self.target.slug,
            issues_exported: bundle.issues.len(),
            prs_exported: bundle.prs.len(),
            comments_exported: issue_comments.chain(pr_comments).sum(),
            collisions,
            leak_report,
            applied: import_summary.is_some(),
            import_summary,
            not_moved: left_behind(self.opts, &bundle, gaps),
        })
    }
}

pub(crate) fn run_move(svc: &DroverService, opts: &MoveOptions) -> Result<MoveReport> {
    let cfg_all = svc.config_snapshot()?;
    let source = cfg_all.repo(&opts.repo)?;
    let target = target_repo_config(source, opts);
    let bare = ensure_bare(&cfg_all.work_dir, &opts.repo, source)?;
    git_with_auth(
        source,
        &[
            "fetch",
            "--prune",
            "--tags",
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
        Some(&bare),
    )
    .context("refreshing the source branches before the move")?;
    let (source_host, target_host) = (svc.host(&opts.repo)?, build_host(&target)?);
    Move {
        opts,
        source,
        source_host: source_host.as_ref(),
        target_host: target_host.as_ref(),
        target,
        bare: &bare,
    }
    .run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::FakeHost;
    use crate::scratch::ScratchDir;
    use crate::tests::test_git as git;

    fn secret() -> String {
        format!("{}{}", concat!("gh", "p_"), "1234567890abcdefghij1234")
    }

    struct Rig {
        dir: ScratchDir,
        source: FakeHost,
        target: FakeHost,
    }

    impl Rig {
        fn new() -> Result<Self> {
            let dir = ScratchDir::new("move")?;
            git(&dir, &["init", "-q", "-b", "staging", "src"])?;
            git(&dir, &["init", "-q", "--bare", "-b", "staging", "dst.git"])?;
            let rig = Self {
                dir,
                source: FakeHost::new(),
                target: FakeHost::new(),
            };
            rig.target.with_state(|s| s.no_import = true)?;
            rig.commit("README.md", "hello\n")?;
            let first = rig.source.create_issue("One", "first", &[])?.number;
            rig.source.comment_issue(first, "Sounds good")?;
            rig.source.comment_issue(first, "Done")?;
            rig.source.close_issue(first)?;
            rig.source.create_issue("Two", "second", &[])?;
            Ok(rig)
        }

        fn commit(&self, file: &str, text: &str) -> Result<()> {
            let src = self.dir.join("src");
            std::fs::write(src.join(file), text)?;
            git(&src, &["add", "-A"])?;
            git(&src, &["commit", "-q", "-m", "edit"])?;
            Ok(())
        }

        fn bare(&self) -> Result<std::path::PathBuf> {
            let source = RepoConfig {
                clone_url: Some(self.dir.join("src").to_string_lossy().into_owned()),
                ..RepoConfig::default()
            };
            ensure_bare(&self.dir.join("work"), "demo", &source)
        }

        fn run(&self) -> Result<MoveReport> {
            let opts = MoveOptions {
                repo: "demo".into(),
                target_provider: ProviderKind::Github,
                target_slug: "o/new".into(),
                target_api_url: None,
                target_web_url: None,
                target_token_file: None,
                target_clone_url: Some(self.dir.join("dst.git").to_string_lossy().into_owned()),
                apply: true,
                skip_existing: false,
            };
            let source = RepoConfig {
                slug: "o/r".into(),
                private_names: vec!["SecretCo".into()],
                ..RepoConfig::default()
            };
            Move {
                opts: &opts,
                source: &source,
                target: target_repo_config(&source, &opts),
                source_host: &self.source,
                target_host: &self.target,
                bare: &self.bare()?,
            }
            .run()
        }

        fn target_branches(&self) -> Result<String> {
            git(&self.dir.join("dst.git"), &["branch", "--format=%(refname:short)"])
        }

        fn refused(&self, why: &str) -> Result<()> {
            let error = self.run().err().map_or_default(|e| format!("{e:#}"));
            assert!(error.contains(why), "{error}");
            assert_eq!(self.target_branches()?, "", "nothing was pushed");
            assert!(self.target.list_issues(false)?.is_empty(), "nothing was imported");
            Ok(())
        }
    }

    #[test]
    fn a_rerun_after_a_partial_failure_finishes_the_move_without_duplicates() -> Result<()> {
        let rig = Rig::new()?;
        rig.source.create_pr("Work", "Fixes #2", "drover/issue-2", "staging")?;
        git(
            &rig.dir.join("dst.git"),
            &["fetch", "-q", "../src", "staging:only-on-target"],
        )?;
        rig.target.with_state(|s| s.fail_create_issue.insert("Two".into()))?;
        assert!(rig.run().is_err());
        rig.target.with_state(|s| {
            s.fail_create_issue.clear();
            s.issue_comments.values_mut().for_each(|c| c.truncate(1));
        })?;
        let report = rig.run()?;
        let summary = report.import_summary.context("no summary")?;
        assert_eq!((summary.issues_imported, summary.issues_skipped), (1, 1));
        assert_eq!((summary.comments_imported, summary.prs_skipped), (1, 1));
        assert!(report.not_moved.iter().any(|n| n.starts_with("1 pull requests")));
        let issues = rig.target.list_issues(false)?;
        let states: Vec<_> = issues.iter().map(|i| (i.title.as_str(), i.state.as_str())).collect();
        assert_eq!(states, [("One", "closed"), ("Two", "open")]);
        assert_eq!(rig.target.list_issue_comments(1)?.len(), 2);
        assert_eq!(
            rig.target_branches()?,
            "only-on-target\nstaging",
            "target branches are kept"
        );
        Ok(())
    }

    #[test]
    fn the_export_keeps_real_dates_and_labels_and_names_every_gap() -> Result<()> {
        let rig = Rig::new()?;
        let numbers = [
            rig.source.create_pr("Known", "", "a", "staging")?.number,
            rig.source.create_pr("Unknown", "", "b", "staging")?.number,
        ];
        rig.source.with_state(|s| {
            if let Some(issue) = s.issues.get_mut(&1) {
                (issue.created_at, issue.updated_at, issue.closed_at) = (10, 40, Some(30));
            }
            for (pr, number) in s.prs.values_mut().zip(numbers) {
                let is_known = numbers.first() == Some(&number);
                pr.state = "merged".into();
                pr.updated_at = 90;
                pr.created_at = if is_known { 50 } else { 0 };
                pr.merged_at = is_known.then_some(80);
                pr.labels = vec!["feat".into()];
            }
        })?;
        let (bundle, gaps) = export_history(&rig.source, "o/r")?;
        let issue = bundle.issues.first().context("no issue")?;
        assert_eq!(
            (issue.created_at, issue.updated_at, issue.closed_at),
            (10, 40, Some(30))
        );
        let prs: Vec<_> = bundle
            .prs
            .iter()
            .map(|p| (p.created_at, p.merged_at, p.updated_at))
            .collect();
        assert_eq!(prs, [(50, Some(80), 90), (90, Some(90), 90)]);
        assert!(bundle.prs.iter().all(|p| p.labels == ["feat"]));
        let gap = |what: &str| gaps.iter().any(|g| g.starts_with(what));
        assert_eq!(gaps.len(), 2, "{gaps:?}");
        assert!(gap("the creation time of 1 pull requests") && gap("the merge time of 1 pull requests"));

        rig.source
            .with_state(|s| s.issues.values_mut().for_each(|i| i.closed_at = None))?;
        let (_, gaps) = export_history(&rig.source, "o/r")?;
        assert!(
            gaps.iter().any(|g| g.starts_with("the close time of 1 issues")),
            "{gaps:?}"
        );
        let report = rig.run()?;
        for what in [
            "the numbers, dates and authors of 2 issues",
            "2 pull requests",
            "the close time",
        ] {
            assert!(
                report.not_moved.iter().any(|n| n.starts_with(what)),
                "{:?}",
                report.not_moved
            );
        }
        Ok(())
    }

    #[test]
    fn a_leak_in_any_pushed_commit_or_issue_stops_the_move() -> Result<()> {
        let rig = Rig::new()?;
        git(&rig.dir.join("src"), &["checkout", "-q", "-b", "side"])?;
        rig.commit("config.txt", &secret())?;
        rig.commit("config.txt", "clean\n")?;
        git(&rig.dir.join("src"), &["checkout", "-q", "staging"])?;
        rig.refused("github-classic-token")?;

        let rig = Rig::new()?;
        rig.source.create_issue("Bad", "Mentions SecretCo internally", &[])?;
        rig.refused("private-name in issue#3:body")?;

        let rig = Rig::new()?;
        let pr = rig.source.create_pr("Work", "", "work", "staging")?.number;
        rig.source.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&pr) {
                pr.labels = vec!["SecretCo".into()];
            }
        })?;
        rig.refused("private-name in pr#3:label")
    }

    #[test]
    fn a_failed_scan_or_export_stops_the_move() -> Result<()> {
        let rig = Rig::new()?;
        let blob = git(&rig.dir.join("src"), &["rev-parse", "HEAD:README.md"])?;
        let (fan, rest) = blob.split_at(2);
        let object = rig.bare()?.join("objects").join(fan).join(rest);
        std::fs::remove_file(object)?;
        rig.refused("the leak scan did not finish")?;

        let rig = Rig::new()?;
        rig.source.with_state(|s| s.fail_comment_lists = true)?;
        rig.refused("exporting the comments of issue #1")
    }
}
