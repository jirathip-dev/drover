//! GitHub mirror watch (#9): read GitHub Actions runs on watched mirrors, file an Anvil `nightly` bug when a
//! watched workflow goes red on the integration branch or `main`, and publish GitHub Releases for local tags.

use crate::config::{MirrorConfig, RepoConfig};
use crate::model::EventRecord;
use crate::ops::{bare_branch_sha, resolve_mirror_branches};
use crate::service::DroverService;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Runs of each workflow read per branch and watch.
const RUNS_PER_READ: &str = "30";
/// GitHub run conclusions that count as a red run (a cancelled run is usually superseded, so it is not red).
const RED: [&str; 3] = ["failure", "timed_out", "startup_failure"];
/// Event kinds that hold the watch's durable state (handled red runs, release baselines, outcomes and failures).
const STATE_KINDS: [&str; 4] = [
    "mirror-ci-red",
    "release-baseline",
    "release-published",
    "release-publish-failed",
];

/// Calls the GitHub CLI; swapped for a scripted fake in tests.
pub trait GhRunner: Send + Sync {
    fn gh(&self, args: &[String]) -> Result<String>;
}

/// The real `gh` binary on `PATH`.
pub struct GhCli;

impl GhRunner for GhCli {
    fn gh(&self, args: &[String]) -> Result<String> {
        let out = Command::new("gh").args(args).output().context("running gh CLI")?;
        if !out.status.success() {
            return Err(anyhow!(
                "gh {} failed ({}): {}",
                args.first().map_or("", String::as_str),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MirrorWatchReport {
    pub repo: String,
    /// GitHub `owner/repo` of the mirror.
    pub mirror: String,
    /// `push`, `nightly` or `release`.
    pub kind: String,
    /// `<workflow>@<branch>` for CI watches, the tag for releases.
    pub target: String,
    /// `green`, `filed`, `open`, `seen`, `published`, `skipped`, `pending` or `error`.
    pub status: String,
    pub detail: String,
}

/// `owner/repo` for a GitHub remote URL (`https://`, `ssh://` or scp-style), else `None`.
#[must_use]
pub(crate) fn github_slug(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| {
            let no_scheme = url.split_once("://").map_or(url, |(_, r)| r);
            let host_and_path = no_scheme.rsplit_once('@').map_or(no_scheme, |(_, r)| r);
            host_and_path
                .strip_prefix("github.com/")
                .or_else(|| host_and_path.strip_prefix("www.github.com/"))
        })?
        .trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhRun {
    database_id: u64,
    #[serde(default)]
    workflow_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: String,
    #[serde(default)]
    head_sha: String,
    #[serde(default)]
    url: String,
}

/// The newest completed run of each workflow, by workflow name.
fn latest_completed(mut runs: Vec<GhRun>) -> BTreeMap<String, GhRun> {
    runs.sort_by_key(|r| std::cmp::Reverse(r.database_id));
    let mut out = BTreeMap::new();
    for r in runs {
        if r.status == "completed" && !out.contains_key(&r.workflow_name) {
            out.insert(r.workflow_name.clone(), r);
        }
    }
    out
}

/// The branches watched on every mirror: the integration branch, then `main`.
fn watched_branches(rcfg: &RepoConfig) -> Vec<String> {
    let mut out = vec![rcfg.integration.clone()];
    if rcfg.integration != "main" {
        out.push("main".into());
    }
    out
}

fn strs(args: &[&str]) -> Vec<String> {
    args.iter().map(ToString::to_string).collect()
}

fn read_runs(gh: &dyn GhRunner, slug: &str, branch: &str, kind: &str, m: &MirrorConfig) -> Result<Vec<GhRun>> {
    let mut args = strs(&["run", "list", "-R", slug, "--branch", branch, "--limit", RUNS_PER_READ]);
    if kind == "nightly" {
        args.extend(strs(&["--workflow", m.nightly_workflow()]));
    } else {
        args.extend(strs(&["--event", "push"]));
    }
    args.extend(strs(&[
        "--json",
        "databaseId,workflowName,status,conclusion,headSha,url",
    ]));
    let raw = gh.gh(&args)?;
    serde_json::from_str(&raw).with_context(|| format!("parsing `gh run list` for {slug}@{branch}"))
}

fn issue_title(repo: &str, workflow: &str, branch: &str) -> String {
    format!("nightly: {repo} `{workflow}` failed on {branch}")
}

fn run_seen(events: &[EventRecord], slug: &str, run_id: u64) -> bool {
    events.iter().any(|e| {
        e.kind == "mirror-ci-red"
            && e.data.get("mirror").and_then(|v| v.as_str()) == Some(slug)
            && e.data.get("run_id").and_then(serde_json::Value::as_u64) == Some(run_id)
    })
}

fn release_event(events: &[EventRecord], kind: &str, slug: &str, tag: &str, sha: Option<&str>) -> bool {
    events.iter().any(|e| {
        e.kind == kind
            && e.data.get("mirror").and_then(|v| v.as_str()) == Some(slug)
            && e.data.get("tag").and_then(|v| v.as_str()) == Some(tag)
            && sha.is_none_or(|s| e.data.get("sha").and_then(|v| v.as_str()) == Some(s))
    })
}

/// Tags that existed when `publish_releases` was first seen on `slug`; those are never published.
fn release_baseline(events: &[EventRecord], slug: &str) -> Option<BTreeSet<String>> {
    events
        .iter()
        .find(|e| e.kind == "release-baseline" && e.data.get("mirror").and_then(|v| v.as_str()) == Some(slug))
        .map(|e| {
            e.data
                .get("tags")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
}

struct Pass<'a> {
    svc: &'a DroverService,
    gh: &'a dyn GhRunner,
    repo: &'a str,
    actor: &'a str,
    events: Vec<EventRecord>,
    /// Open issue titles on the repo's own host, read once per pass when a red run needs them.
    open_titles: Option<BTreeMap<String, u64>>,
    reports: Vec<MirrorWatchReport>,
}

impl Pass<'_> {
    fn report(&mut self, slug: &str, kind: &str, target: &str, status: &str, detail: String) {
        self.reports.push(MirrorWatchReport {
            repo: self.repo.to_string(),
            mirror: slug.to_string(),
            kind: kind.to_string(),
            target: target.to_string(),
            status: status.to_string(),
            detail,
        });
    }

    fn open_issue(&mut self, title: &str) -> Result<Option<u64>> {
        if self.open_titles.is_none() {
            let issues = self.svc.list_issues(self.repo, true)?;
            self.open_titles = Some(issues.into_iter().map(|i| (i.title, i.number)).collect());
        }
        Ok(self.open_titles.as_ref().and_then(|t| t.get(title).copied()))
    }

    fn red_run(&mut self, slug: &str, kind: &str, branch: &str, run: &GhRun) -> Result<()> {
        let target = format!("{}@{branch}", run.workflow_name);
        if run_seen(&self.events, slug, run.database_id) {
            self.report(slug, kind, &target, "seen", run.url.clone());
            return Ok(());
        }
        let title = issue_title(self.repo, &run.workflow_name, branch);
        let (number, status) = if let Some(n) = self.open_issue(&title)? {
            (n, "open")
        } else {
            let body = format!(
                "GitHub Actions workflow `{}` on mirror `{slug}` concluded `{}` on `{branch}` (`{kind}` watch).\n\n\
                 - Run: {}\n- Commit: `{}`\n\nFiled automatically by the drover mirror watch.",
                run.workflow_name, run.conclusion, run.url, run.head_sha
            );
            let issue = self.svc.create_issue(
                self.repo,
                &title,
                &body,
                &["nightly".into(), "bug".into()],
                false,
                self.actor,
            )?;
            if let Some(t) = self.open_titles.as_mut() {
                t.insert(title, issue.number);
            }
            (issue.number, "filed")
        };
        let data = json!({
            "mirror": slug, "watch": kind, "workflow": run.workflow_name, "branch": branch,
            "run_id": run.database_id, "conclusion": run.conclusion, "url": run.url, "sha": run.head_sha,
            "filed": status == "filed",
        });
        self.svc
            .append_event(self.repo, Some(number), "mirror-ci-red", self.actor, &data)?;
        // Later runs of the same pass must see this one as handled.
        self.events.push(EventRecord {
            seq: 0,
            ts: 0,
            repo: self.repo.to_string(),
            issue: Some(number),
            kind: "mirror-ci-red".into(),
            actor: self.actor.to_string(),
            data,
        });
        self.report(slug, kind, &target, status, format!("#{number}"));
        Ok(())
    }

    fn watch_ci(&mut self, rcfg: &RepoConfig, m: &MirrorConfig, slug: &str) {
        for kind in m.active_watches(rcfg.local_nightly) {
            for branch in watched_branches(rcfg) {
                let res = read_runs(self.gh, slug, &branch, kind, m).and_then(|runs| {
                    for (wf, run) in latest_completed(runs) {
                        if RED.contains(&run.conclusion.as_str()) {
                            self.red_run(slug, kind, &branch, &run)?;
                        } else {
                            self.report(slug, kind, &format!("{wf}@{branch}"), "green", run.conclusion.clone());
                        }
                    }
                    Ok(())
                });
                if let Err(e) = res {
                    self.report(slug, kind, &branch, "error", format!("{e:#}"));
                }
            }
        }
    }

    fn append_state(&mut self, kind: &str, data: serde_json::Value) -> Result<()> {
        self.svc.append_event(self.repo, None, kind, self.actor, &data)?;
        self.events.push(EventRecord {
            seq: 0,
            ts: 0,
            repo: self.repo.to_string(),
            issue: None,
            kind: kind.into(),
            actor: self.actor.to_string(),
            data,
        });
        Ok(())
    }

    fn publish_releases(&mut self, rcfg: &RepoConfig, m: &MirrorConfig, slug: &str) -> Result<()> {
        let bare = rcfg.resolved_clone_url();
        if !Path::new(&bare).exists() {
            return Ok(());
        }
        let heads: Vec<String> = resolve_mirror_branches(rcfg, &m.branch)
            .iter()
            .filter_map(|b| bare_branch_sha(rcfg, b))
            .collect();
        if heads.is_empty() {
            return Ok(());
        }
        let tags = local_tags(&bare)?;
        // First pass with publishing on: remember the tags that already exist so only later tags are published.
        let Some(baseline) = release_baseline(&self.events, slug) else {
            self.append_state("release-baseline", json!({ "mirror": slug, "tags": tags }))?;
            self.report(
                slug,
                "release",
                "",
                "skipped",
                format!("baseline: {} existing tag(s) not published", tags.len()),
            );
            return Ok(());
        };
        let mut candidates = Vec::new();
        for tag in tags {
            if baseline.contains(&tag) || release_event(&self.events, "release-published", slug, &tag, None) {
                continue;
            }
            let Some(sha) = git_out(
                &bare,
                &["rev-parse", "--verify", &format!("refs/tags/{tag}^{{commit}}")],
            ) else {
                continue;
            };
            if heads.iter().any(|h| is_ancestor(&bare, &sha, h)) {
                candidates.push((tag, sha));
            }
        }
        if candidates.is_empty() {
            return Ok(());
        }
        let raw = self.gh.gh(&strs(&[
            "release", "list", "-R", slug, "--limit", "1000", "--json", "tagName",
        ]))?;
        let existing: BTreeSet<String> = serde_json::from_str::<Vec<GhRelease>>(&raw)
            .with_context(|| format!("parsing `gh release list` for {slug}"))?
            .into_iter()
            .map(|r| r.tag_name)
            .collect();
        for (tag, sha) in candidates {
            self.publish_one(&bare, m, slug, &existing, (&tag, &sha))?;
        }
        Ok(())
    }

    /// Publish one candidate tag unless GitHub already has its release or doesn't have its commit yet.
    fn publish_one(
        &mut self,
        bare: &str,
        m: &MirrorConfig,
        slug: &str,
        existing: &BTreeSet<String>,
        (tag, sha): (&str, &str),
    ) -> Result<()> {
        if existing.contains(tag) {
            self.record_release(slug, tag, sha, "skipped", "release already on GitHub".into())?;
            return Ok(());
        }
        // `--target <sha>` needs the commit on GitHub; until the mirror push lands, wait for a later pass.
        if let Err(e) = self
            .gh
            .gh(&strs(&["api", &format!("repos/{slug}/commits/{sha}"), "--jq", ".sha"]))
        {
            self.report(
                slug,
                "release",
                tag,
                "pending",
                format!("commit {sha} not on mirror yet: {e:#}"),
            );
            return Ok(());
        }
        match self.create_release(bare, m, slug, (tag, sha)) {
            Ok(url) => self.record_release(slug, tag, sha, "published", url)?,
            Err(e) => {
                let msg = format!("{e:#}");
                // Retried every pass, but logged once per tag and commit so the event log doesn't fill up.
                if !release_event(&self.events, "release-publish-failed", slug, tag, Some(sha)) {
                    self.append_state(
                        "release-publish-failed",
                        json!({ "mirror": slug, "tag": tag, "sha": sha, "error": msg }),
                    )?;
                }
                self.report(slug, "release", tag, "error", msg);
            }
        }
        Ok(())
    }

    fn record_release(&mut self, slug: &str, tag: &str, sha: &str, status: &str, detail: String) -> Result<()> {
        self.append_state(
            "release-published",
            json!({ "mirror": slug, "tag": tag, "sha": sha, "status": status, "url": detail }),
        )?;
        self.report(slug, "release", tag, status, detail);
        Ok(())
    }

    fn create_release(&self, bare: &str, m: &MirrorConfig, slug: &str, (tag, sha): (&str, &str)) -> Result<String> {
        let notes = git_out(bare, &["tag", "-l", "--format=%(contents)", tag])
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Release {tag}"));
        let mut args = strs(&["release", "create", tag]);
        args.extend(release_assets(m.releases_dir.as_deref(), tag));
        args.extend(strs(&["-R", slug, "--title", tag, "--notes", &notes, "--target", sha]));
        if tag.starts_with("build-staging-") {
            args.push("--prerelease".into());
        }
        let out = self.gh.gh(&args)?;
        Ok(out
            .lines()
            .map(str::trim)
            .rfind(|l| l.starts_with("http"))
            .map_or_else(|| format!("https://github.com/{slug}/releases/tag/{tag}"), String::from))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhRelease {
    tag_name: String,
}

fn git_out(git_dir: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn is_ancestor(git_dir: &str, sha: &str, head: &str) -> bool {
    Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["merge-base", "--is-ancestor", sha, head])
        .status()
        .is_ok_and(|s| s.success())
}

fn local_tags(git_dir: &str) -> Result<Vec<String>> {
    let raw = git_out(
        git_dir,
        &[
            "for-each-ref",
            "--sort=creatordate",
            "--format=%(refname:short)",
            "refs/tags",
        ],
    )
    .ok_or_else(|| anyhow!("listing tags in {git_dir}"))?;
    Ok(raw.lines().filter(|l| !l.is_empty()).map(String::from).collect())
}

/// Files under `<dir>/<tag>/` (not hidden, sorted), uploaded as release assets.
fn release_assets(dir: Option<&Path>, tag: &str) -> Vec<String> {
    let Some(root) = dir else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(crate::config::expand_tilde(root).join(tag)) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .collect();
    files.sort();
    files.into_iter().map(|p| p.to_string_lossy().into_owned()).collect()
}

/// One watch pass over every GitHub mirror of one or all repos: CI watches, then release publishing.
pub fn watch_mirrors(
    svc: &DroverService,
    gh: &dyn GhRunner,
    repo: Option<&str>,
    actor: &str,
) -> Result<Vec<MirrorWatchReport>> {
    let cfg_all = svc.config_snapshot()?;
    let targets = cfg_all.target_repos(repo)?;
    let mut reports = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        if rcfg.mirror.is_empty() || (rcfg.paused && repo.is_none()) {
            continue;
        }
        let events = svc.with_store_ro(|s| s.events_of_kinds(&name, &STATE_KINDS))??;
        let mut pass = Pass {
            svc,
            gh,
            repo: &name,
            actor,
            events,
            open_titles: None,
            reports: Vec::new(),
        };
        for m in &rcfg.mirror {
            let Some(slug) = github_slug(&m.remote_url) else {
                continue;
            };
            pass.watch_ci(rcfg, m, &slug);
            if m.publish_releases {
                if let Err(e) = pass.publish_releases(rcfg, m, &slug) {
                    pass.report(&slug, "release", "", "error", format!("{e:#}"));
                }
            }
        }
        reports.append(&mut pass.reports);
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror(watch: Option<&[&str]>) -> MirrorConfig {
        MirrorConfig {
            remote_url: "https://github.com/o/r.git".into(),
            branch: "main".into(),
            leak_check: true,
            watch: watch.map(strs),
            nightly_workflow: None,
            publish_releases: false,
            releases_dir: None,
        }
    }

    #[test]
    fn github_slug_parses_common_remote_forms() {
        for url in [
            "https://github.com/o/r",
            "https://github.com/o/r.git",
            "https://x-access-token:abc@github.com/o/r.git",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r.git",
            "https://github.com/o/r/",
        ] {
            assert_eq!(github_slug(url).as_deref(), Some("o/r"), "{url}");
        }
        for url in [
            "https://gitlab.com/o/r.git",
            "https://github.com/o",
            "https://github.com/o/r/tree/x",
        ] {
            assert_eq!(github_slug(url), None, "{url}");
        }
    }

    #[test]
    fn active_watches_default_and_explicit() {
        assert_eq!(mirror(None).active_watches(false), vec!["push", "nightly"]);
        assert_eq!(mirror(None).active_watches(true), vec!["push"]);
        assert_eq!(mirror(Some(&["nightly"])).active_watches(true), vec!["nightly"]);
        assert_eq!(mirror(Some(&[])).active_watches(false), Vec::<&str>::new());
        assert_eq!(mirror(None).nightly_workflow(), "nightly.yml");
    }

    #[test]
    fn latest_completed_ignores_running_and_older_runs() {
        let run = |id, wf: &str, status: &str, conclusion: &str| GhRun {
            database_id: id,
            workflow_name: wf.into(),
            status: status.into(),
            conclusion: conclusion.into(),
            head_sha: String::new(),
            url: String::new(),
        };
        let got = latest_completed(vec![
            run(1, "ci", "completed", "failure"),
            run(3, "ci", "in_progress", ""),
            run(2, "ci", "completed", "success"),
            run(5, "nightly", "completed", "failure"),
        ]);
        assert_eq!(got.get("ci").map(|r| r.database_id), Some(2));
        assert_eq!(got.get("nightly").map(|r| r.conclusion.as_str()), Some("failure"));
    }
}
