mod capacity;
pub mod intake;
pub(crate) mod nightly;

use crate::config::{Config, MirrorConfig, RepoConfig};
use crate::model::EventRecord;
use crate::ops::{bare_branch_sha, resolve_mirror_branches};
use crate::process::run_capture;
use crate::service::DroverService;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const RUNS_PER_READ: &str = "30";
const RED: [&str; 3] = ["failure", "timed_out", "startup_failure"];
const NO_VERDICT: [&str; 2] = ["cancelled", "skipped"];
const STATE_KINDS: [&str; 7] = [
    "mirror-ci-capacity",
    "mirror-ci-red",
    nightly::RUN,
    "release-baseline",
    "release-create-attempt",
    "release-published",
    "release-publish-failed",
];

/// Calls the GitHub CLI; swapped for a scripted fake in tests.
pub trait GhRunner: Send + Sync {
    fn gh(&self, args: &[String]) -> Result<String>;

    fn gh_upload(&self, args: &[String]) -> Result<String> {
        self.gh(args)
    }
}

pub(crate) struct GhCli {
    pub(crate) timeout: Duration,
    pub(crate) upload_timeout: Duration,
}

impl GhRunner for GhCli {
    fn gh(&self, args: &[String]) -> Result<String> {
        gh_with_timeout(args, self.timeout)
    }

    fn gh_upload(&self, args: &[String]) -> Result<String> {
        gh_with_timeout(args, self.upload_timeout)
    }
}

fn gh_with_timeout(args: &[String], timeout: Duration) -> Result<String> {
    let what = format!("gh {}", args.first().map_or("", String::as_str));
    crate::process::run_ok(Command::new("gh").args(args), timeout, &what)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MirrorWatchReport {
    pub repo: String,
    /// GitHub `owner/repo` of the mirror.
    pub mirror: String,
    /// `push`, `nightly`, `release` or `intake`.
    pub kind: String,
    /// `<workflow>@<branch>` for CI watches, the tag for releases, `#<number>` of the GitHub issue for intake.
    pub target: String,
    /// `green`, `capacity`, `filed`, `open`, `seen`, `published`, `skipped`, `pending`, `untrusted`, `asked`, `copied`, `commented` or `error`.
    pub status: String,
    pub detail: String,
}

/// `owner/repo` for a GitHub remote URL (`https://`, `ssh://` or scp-style), else `None`.
#[must_use]
pub fn github_slug(url: &str) -> Option<String> {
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
    attempt: u64,
    #[serde(default)]
    workflow_name: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: String,
    #[serde(default)]
    head_sha: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    updated_at: String,
}

fn has_verdict(run: &GhRun) -> bool {
    run.status == "completed" && !NO_VERDICT.contains(&run.conclusion.as_str())
}

fn latest_completed(mut runs: Vec<GhRun>) -> BTreeMap<String, GhRun> {
    runs.sort_by_key(|r| std::cmp::Reverse(r.database_id));
    let mut out = BTreeMap::new();
    for r in runs {
        if has_verdict(&r) && !out.contains_key(&r.workflow_name) {
            out.insert(r.workflow_name.clone(), r);
        }
    }
    out
}

fn strs(args: &[&str]) -> Vec<String> {
    args.iter().map(ToString::to_string).collect()
}

#[derive(Debug, Clone)]
struct WatchedBranch {
    listed: String,
    tested: String,
    scheduled_only: bool,
}

impl WatchedBranch {
    fn nightly_events(&self) -> &'static [&'static str] {
        if self.scheduled_only {
            &["schedule"]
        } else {
            &["schedule", "workflow_dispatch"]
        }
    }

    fn sha_key(&self) -> &'static str {
        if self.listed == self.tested {
            "sha"
        } else {
            "listed_sha"
        }
    }

    fn commit_line(&self, sha: &str) -> String {
        if self.listed == self.tested {
            return format!("- Commit: `{sha}`");
        }
        format!(
            "- Tested branch: `{}`. The run log's checkout step has the tested commit.\n\
             - Listed under: `{}` at `{sha}`, which is not the tested commit",
            self.tested, self.listed
        )
    }
}

fn watched_branches(rcfg: &RepoConfig, m: &MirrorConfig, kind: &str) -> Vec<WatchedBranch> {
    if let (Some(tested), "nightly") = (&m.nightly_tested_branch, kind) {
        let listed = if m.branch == "*" { "main" } else { &m.branch };
        return vec![WatchedBranch {
            listed: listed.to_string(),
            tested: tested.clone(),
            scheduled_only: true,
        }];
    }
    resolve_mirror_branches(rcfg, &m.branch)
        .into_iter()
        .map(|branch| WatchedBranch {
            listed: branch.clone(),
            tested: branch,
            scheduled_only: false,
        })
        .collect()
}

fn read_runs(gh: &dyn GhRunner, slug: &str, branch: &str, filter: &[&str]) -> Result<Vec<GhRun>> {
    let mut args = strs(&["run", "list", "-R", slug, "--branch", branch, "--limit", RUNS_PER_READ]);
    args.extend(strs(filter));
    args.extend(strs(&[
        "--json",
        "databaseId,attempt,workflowName,event,status,conclusion,headSha,url,updatedAt",
    ]));
    let raw = gh.gh(&args)?;
    serde_json::from_str(&raw).with_context(|| format!("parsing `gh run list` for {slug}@{branch}"))
}

fn read_nightly_runs(gh: &dyn GhRunner, slug: &str, watched: &WatchedBranch, workflow: &str) -> Result<Vec<GhRun>> {
    let mut runs = Vec::new();
    for event in watched.nightly_events() {
        let listed = read_runs(gh, slug, &watched.listed, &["--workflow", workflow, "--event", event])?;
        runs.extend(listed.into_iter().filter(|r| r.event == *event).map(|r| GhRun {
            workflow_name: workflow.to_string(),
            ..r
        }));
    }
    Ok(runs)
}

#[derive(Deserialize)]
struct GhWorkflow {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
}

fn has_workflow(gh: &dyn GhRunner, slug: &str, wf: &str) -> Result<bool> {
    let raw = gh.gh(&strs(&[
        "workflow",
        "list",
        "-R",
        slug,
        "--all",
        "--limit",
        "1000",
        "--json",
        "name,path",
    ]))?;
    let flows: Vec<GhWorkflow> =
        serde_json::from_str(&raw).with_context(|| format!("parsing `gh workflow list` for {slug}"))?;
    Ok(flows
        .iter()
        .any(|f| f.name == wf || Path::new(&f.path).file_name().is_some_and(|n| n == wf)))
}

fn issue_title(repo: &str, workflow: &str, branch: &str) -> String {
    format!("nightly: {repo} `{workflow}` failed on {branch}")
}

fn run_seen(events: &[EventRecord], slug: &str, run: &GhRun) -> bool {
    events.iter().any(|e| {
        e.kind == "mirror-ci-red"
            && e.data.get("mirror").and_then(|v| v.as_str()) == Some(slug)
            && e.data.get("run_id").and_then(serde_json::Value::as_u64) == Some(run.database_id)
            && e.data
                .get("attempt")
                .map_or(Some(1), serde_json::Value::as_u64)
                .map(|a| a.max(1))
                == Some(run.attempt.max(1))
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

fn drover_release_ids<'e>(events: &'e [EventRecord], slug: &str, tag: &str) -> BTreeSet<&'e str> {
    events
        .iter()
        .filter(|e| {
            e.kind == "release-create-attempt"
                && e.data.get("mirror").and_then(|v| v.as_str()) == Some(slug)
                && e.data.get("tag").and_then(|v| v.as_str()) == Some(tag)
        })
        .filter_map(|e| e.data.get("release_id").and_then(|v| v.as_str()))
        .filter(|id| !id.is_empty())
        .collect()
}

fn commit_not_found(err: &str) -> bool {
    err.contains("HTTP 422") || err.contains("No commit found")
}

fn github_asset_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._+-".contains(c) {
                c
            } else {
                '.'
            }
        })
        .collect()
}

fn asset_present(assets: &[GhAsset], local: &str) -> bool {
    let renamed = github_asset_name(local);
    assets
        .iter()
        .any(|a| a.label == local || a.name == local || a.name == renamed)
}

fn upload_arg(path: &str) -> String {
    match Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()) {
        Some(name) if !path.contains('#') => format!("{path}#{name}"),
        _ => path.to_string(),
    }
}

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
    paused: bool,
    actor: &'a str,
    events: Vec<EventRecord>,
    timeout: Duration,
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

    fn file_red_issue(
        &mut self,
        slug: &str,
        kind: &str,
        watched: &WatchedBranch,
        run: &GhRun,
        title: &str,
    ) -> Result<(u64, bool)> {
        let body = format!(
            "GitHub Actions workflow `{}` on mirror `{slug}` concluded `{}` on `{}` (`{kind}` watch).\n\n\
             - Run: {}\n{}\n\nFiled automatically by the drover mirror watch.",
            run.workflow_name,
            run.conclusion,
            watched.tested,
            run.url,
            watched.commit_line(&run.head_sha)
        );
        let issue = self.svc.create_issue(
            self.repo,
            title,
            &body,
            &["nightly".into(), "bug".into()],
            false,
            self.actor,
        )?;
        if let Some(t) = self.open_titles.as_mut() {
            t.insert(title.to_string(), issue.number);
        }
        let queued = if self.paused {
            false
        } else {
            let _ = self.svc.queue_add_front_known(
                self.repo,
                issue.number,
                Some(&issue.title),
                Some(&issue.url),
                &issue.labels,
                self.actor,
            )?;
            true
        };
        Ok((issue.number, queued))
    }

    fn red_run(&mut self, slug: &str, kind: &str, watched: &WatchedBranch, run: &GhRun) -> Result<()> {
        let branch = watched.tested.as_str();
        let target = format!("{}@{branch}", run.workflow_name);
        if run_seen(&self.events, slug, run) {
            self.report(slug, kind, &target, "seen", run.url.clone());
            return Ok(());
        }
        let shortage = self.events.iter().any(|event| {
            event.kind == "mirror-ci-capacity"
                && event.data.get("mirror").and_then(serde_json::Value::as_str) == Some(slug)
                && event.data.get("run_id").and_then(serde_json::Value::as_u64) == Some(run.database_id)
                && event.data.get("attempt").and_then(serde_json::Value::as_u64) == Some(run.attempt)
                && ["sha", "listed_sha"]
                    .iter()
                    .any(|key| event.data.get(*key).and_then(serde_json::Value::as_str) == Some(run.head_sha.as_str()))
        });
        if shortage || capacity::confirmed(self.gh, slug, run) {
            if !shortage {
                self.append_state(
                    "mirror-ci-capacity",
                    json!({
                        "mirror": slug, "watch": kind, "workflow": run.workflow_name, "branch": branch,
                        "listed_branch": watched.listed, "run_id": run.database_id, "attempt": run.attempt,
                        "url": run.url, watched.sha_key(): run.head_sha,
                        "conclusion": run.conclusion, "queued": false,
                    }),
                )?;
            }
            self.report(slug, kind, &target, "capacity", run.url.clone());
            return Ok(());
        }
        let title = issue_title(self.repo, &run.workflow_name, branch);
        let (number, status, queued) = if let Some(n) = self.open_issue(&title)? {
            (n, "open", false)
        } else {
            let (n, queued) = self.file_red_issue(slug, kind, watched, run, &title)?;
            (n, "filed", queued)
        };
        let data = json!({
            "mirror": slug, "watch": kind, "workflow": run.workflow_name, "branch": branch,
            "listed_branch": watched.listed, "run_id": run.database_id, "attempt": run.attempt,
            "conclusion": run.conclusion, "url": run.url, watched.sha_key(): run.head_sha,
            "filed": status == "filed", "queued": queued,
        });
        self.svc
            .append_event(self.repo, Some(number), "mirror-ci-red", self.actor, &data)?;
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

    fn nightly_present(&mut self, m: &MirrorConfig, slug: &str) -> bool {
        if !m.nightly_is_implicit() {
            return true;
        }
        let wf = m.nightly_workflow();
        match has_workflow(self.gh, slug, wf) {
            Ok(true) => true,
            Ok(false) => {
                self.report(
                    slug,
                    "nightly",
                    "",
                    "skipped",
                    format!("no `{wf}` workflow on the mirror"),
                );
                false
            }
            Err(e) => {
                self.report(slug, "nightly", "", "error", format!("{e:#}"));
                false
            }
        }
    }

    fn nightly_runs(
        &mut self,
        rcfg: &RepoConfig,
        m: &MirrorConfig,
        slug: &str,
        watched: &WatchedBranch,
    ) -> Result<Vec<GhRun>> {
        let (workflow, branch) = (m.nightly_workflow(), watched.listed.as_str());
        let target = format!("{workflow}@{}", watched.tested);
        let mut runs = read_nightly_runs(self.gh, slug, watched, workflow)?;
        runs.retain(has_verdict);
        if runs.is_empty() {
            if watched.scheduled_only {
                let detail = format!("no finished scheduled run listed under `{branch}` yet");
                self.report(slug, "nightly", &target, "pending", detail);
            }
            return Ok(runs);
        }
        let bare = rcfg.resolved_clone_url();
        let head = bare_branch_sha(rcfg, branch)
            .ok_or_else(|| anyhow!("can't verify `{workflow}` runs: no local branch `{branch}` in {bare}"))?;
        runs.sort_by_key(|r| std::cmp::Reverse(r.database_id));
        let trusted = runs
            .iter()
            .position(|r| is_ancestor(&bare, &r.head_sha, &head, self.timeout));
        if trusted != Some(0) {
            if let Some(newest) = runs.first() {
                let detail = format!(
                    "commit `{}` is not on local `{branch}`: {}",
                    newest.head_sha, newest.url
                );
                self.report(slug, "nightly", &target, "untrusted", detail);
            }
        }
        Ok(trusted.map(|i| runs.swap_remove(i)).into_iter().collect())
    }

    fn watch_ci(&mut self, rcfg: &RepoConfig, m: &MirrorConfig, slug: &str) {
        for kind in m.active_watches(rcfg.local_nightly) {
            if kind == "nightly" && !self.nightly_present(m, slug) {
                continue;
            }
            for watched in watched_branches(rcfg, m, kind) {
                let branch = watched.tested.as_str();
                let read = if kind == "nightly" {
                    self.nightly_runs(rcfg, m, slug, &watched)
                } else {
                    read_runs(self.gh, slug, branch, &["--event", "push"])
                };
                let runs = match read {
                    Ok(runs) => runs,
                    Err(e) => {
                        self.report(slug, kind, branch, "error", format!("{e:#}"));
                        continue;
                    }
                };
                for (wf, run) in latest_completed(runs) {
                    let target = format!("{wf}@{branch}");
                    if kind == "nightly" && !nightly::recorded(&self.events, slug, branch, &run) {
                        if let Err(e) = self.append_state(nightly::RUN, nightly::event_data(slug, &watched, &run)) {
                            self.report(slug, kind, &target, "error", format!("recording the run: {e:#}"));
                        }
                    }
                    if !RED.contains(&run.conclusion.as_str()) {
                        self.report(slug, kind, &target, "green", run.conclusion.clone());
                    } else if let Err(e) = self.red_run(slug, kind, &watched, &run) {
                        self.report(slug, kind, &target, "error", format!("{e:#}"));
                    }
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
        let tags = local_tags(&bare, self.timeout)?;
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
                self.timeout,
            ) else {
                continue;
            };
            if heads.iter().any(|h| is_ancestor(&bare, &sha, h, self.timeout)) {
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

    fn publish_one(
        &mut self,
        bare: &str,
        m: &MirrorConfig,
        slug: &str,
        existing: &BTreeSet<String>,
        (tag, sha): (&str, &str),
    ) -> Result<()> {
        if existing.contains(tag) {
            let view = match self.view_release(slug, tag) {
                Ok(v) => v,
                Err(e) => return self.release_failed(slug, tag, sha, &e),
            };
            if !drover_release_ids(&self.events, slug, tag).contains(view.id.as_str()) {
                return self.record_release(slug, tag, sha, None, "release already on GitHub, not made by drover");
            }
            return match self.complete_release(m, slug, tag, &view) {
                Ok(true) => self.record_release(slug, tag, sha, Some(view.url), "completed"),
                Ok(false) => self.record_release(slug, tag, sha, None, "release already complete on GitHub"),
                Err(e) => self.release_failed(slug, tag, sha, &e),
            };
        }
        if let Err(e) = self
            .gh
            .gh(&strs(&["api", &format!("repos/{slug}/commits/{sha}"), "--jq", ".sha"]))
        {
            let msg = format!("{e:#}");
            let pending = commit_not_found(&msg) || (msg.contains("HTTP 404") && self.repo_reachable(slug));
            if !pending {
                let e = if msg.contains("HTTP 404") {
                    e.context(format!("repo {slug} not found on GitHub or the token can't read it"))
                } else {
                    e
                };
                return self.release_failed(slug, tag, sha, &e);
            }
            self.report(
                slug,
                "release",
                tag,
                "pending",
                format!("commit {sha} not on mirror yet: {msg}"),
            );
            return Ok(());
        }
        match self.create_release(bare, m, slug, (tag, sha)) {
            Ok(url) => self.record_release(slug, tag, sha, Some(url), "created"),
            Err(e) => self.release_failed(slug, tag, sha, &e),
        }
    }

    fn repo_reachable(&self, slug: &str) -> bool {
        self.gh
            .gh(&strs(&["api", &format!("repos/{slug}"), "--jq", ".full_name"]))
            .is_ok()
    }

    fn view_release(&self, slug: &str, tag: &str) -> Result<GhReleaseView> {
        let raw = self.gh.gh(&strs(&[
            "release",
            "view",
            tag,
            "-R",
            slug,
            "--json",
            "id,assets,isDraft,url",
        ]))?;
        serde_json::from_str(&raw).with_context(|| format!("parsing `gh release view {tag}` for {slug}"))
    }

    fn release_failed(&mut self, slug: &str, tag: &str, sha: &str, e: &anyhow::Error) -> Result<()> {
        let msg = format!("{e:#}");
        if !release_event(&self.events, "release-publish-failed", slug, tag, Some(sha)) {
            self.append_state(
                "release-publish-failed",
                json!({ "mirror": slug, "tag": tag, "sha": sha, "error": msg }),
            )?;
        }
        self.report(slug, "release", tag, "error", msg);
        Ok(())
    }

    fn complete_release(&self, m: &MirrorConfig, slug: &str, tag: &str, view: &GhReleaseView) -> Result<bool> {
        let assets = release_assets(m.releases_dir.as_deref(), tag);
        let missing: Vec<String> = assets
            .into_iter()
            .filter(|p| {
                Path::new(p)
                    .file_name()
                    .is_some_and(|n| !asset_present(&view.assets, n.to_string_lossy().as_ref()))
            })
            .collect();
        if missing.is_empty() && !view.is_draft {
            return Ok(false);
        }
        if !missing.is_empty() {
            let mut args = strs(&["release", "upload", tag]);
            args.extend(missing.iter().map(|p| upload_arg(p)));
            args.extend(strs(&["-R", slug]));
            self.gh.gh_upload(&args)?;
        }
        if view.is_draft {
            self.gh
                .gh(&strs(&["release", "edit", tag, "-R", slug, "--draft=false"]))?;
        }
        Ok(true)
    }

    fn record_release(&mut self, slug: &str, tag: &str, sha: &str, url: Option<String>, reason: &str) -> Result<()> {
        let status = if url.is_some() { "published" } else { "skipped" };
        self.append_state(
            "release-published",
            json!({ "mirror": slug, "tag": tag, "sha": sha, "status": status, "url": url, "reason": reason }),
        )?;
        self.report(slug, "release", tag, status, url.unwrap_or_else(|| reason.to_string()));
        Ok(())
    }

    fn create_release(&mut self, bare: &str, m: &MirrorConfig, slug: &str, (tag, sha): (&str, &str)) -> Result<String> {
        let notes = git_out(
            bare,
            &["tag", "-l", "--format=%(contents:subject)%0a%0a%(contents:body)", tag],
            self.timeout,
        )
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("Release {tag}"));
        let mut args = strs(&["api", "-X", "POST", &format!("repos/{slug}/releases")]);
        for (key, value) in [
            ("tag_name", tag),
            ("target_commitish", sha),
            ("name", tag),
            ("body", &notes),
        ] {
            args.extend(["-f".to_string(), format!("{key}={value}")]);
        }
        args.extend(strs(&["-F", "draft=true"]));
        if m.is_prerelease(tag) {
            args.extend(strs(&["-F", "prerelease=true"]));
        }
        let raw = self.gh.gh(&args)?;
        let created: GhCreatedRelease =
            serde_json::from_str(&raw).with_context(|| format!("parsing the created release {tag} for {slug}"))?;
        if created.node_id.is_empty() {
            bail!("GitHub returned no id for the created release {tag}");
        }
        self.append_state(
            "release-create-attempt",
            json!({ "mirror": slug, "tag": tag, "sha": sha, "release_id": created.node_id }),
        )?;
        let draft = GhReleaseView {
            id: created.node_id,
            assets: Vec::new(),
            is_draft: true,
            url: String::new(),
        };
        self.complete_release(m, slug, tag, &draft)?;
        Ok(format!("https://github.com/{slug}/releases/tag/{tag}"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhRelease {
    tag_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReleaseView {
    #[serde(default)]
    id: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    url: String,
}

#[derive(Deserialize)]
struct GhCreatedRelease {
    #[serde(default)]
    node_id: String,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    #[serde(default)]
    label: String,
}

fn git_out(git_dir: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let out = run_capture(Command::new("git").arg("--git-dir").arg(git_dir).args(args), timeout).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn is_ancestor(git_dir: &str, sha: &str, head: &str, timeout: Duration) -> bool {
    run_capture(
        Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(["merge-base", "--is-ancestor", sha, head]),
        timeout,
    )
    .is_ok_and(|o| o.status.success())
}

fn local_tags(git_dir: &str, timeout: Duration) -> Result<Vec<String>> {
    let raw = git_out(
        git_dir,
        &[
            "for-each-ref",
            "--sort=creatordate",
            "--format=%(refname:lstrip=2)",
            "refs/tags",
        ],
        timeout,
    )
    .ok_or_else(|| anyhow!("listing tags in {git_dir}"))?;
    Ok(raw.lines().filter(|l| !l.is_empty()).map(String::from).collect())
}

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

#[must_use]
pub(crate) fn lock_path(cfg: &Config) -> PathBuf {
    cfg.state_db.with_extension("mirror-watch.lock")
}

pub(crate) fn pass_lock(path: &Path) -> Result<crate::lockfile::LockGuard> {
    crate::lockfile::acquire(path, crate::lockfile::Mode::Exclusive)
}

/// One watch pass over every GitHub mirror of one or all repos: CI watches, release publishing, then issue intake. Callers outside tests hold [`pass_lock`] for the duration.
pub fn watch_mirrors(
    svc: &DroverService,
    gh: &dyn GhRunner,
    repo: Option<&str>,
    actor: &str,
) -> Result<Vec<MirrorWatchReport>> {
    let (cfg_all, schedule) = svc.scheduling_snapshot()?;
    let targets = schedule.mirror_watch.targets(&cfg_all, repo, |rcfg| {
        !rcfg.mirror.is_empty() && (!rcfg.paused || repo.is_some())
    })?;
    let mut reports = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        let events = svc.with_store_ro(|s| s.events_of_kinds(&name, &STATE_KINDS))??;
        let mut pass = Pass {
            svc,
            gh,
            repo: &name,
            paused: rcfg.paused,
            actor,
            events,
            timeout: cfg_all.mirror_watch_timeout(),
            open_titles: None,
            reports: Vec::new(),
        };
        for m in &rcfg.mirror {
            let Some(slug) = github_slug(&m.remote_url) else {
                continue;
            };
            if let Err(e) = m.validate(&name).and_then(|()| m.validate_intake(&name, rcfg)) {
                pass.report(&slug, "config", "", "error", format!("{e:#}"));
                continue;
            }
            pass.watch_ci(rcfg, m, &slug);
            if m.publish_releases {
                if let Err(e) = pass.publish_releases(rcfg, m, &slug) {
                    pass.report(&slug, "release", "", "error", format!("{e:#}"));
                }
            }
            if m.issue_intake {
                pass.intake(rcfg, m, &slug);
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
        serde_json::from_value(json!({"remote_url": "https://github.com/o/r.git", "watch": watch})).unwrap()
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
        assert!(mirror(None).nightly_is_implicit());
        assert!(!mirror(Some(&["nightly"])).nightly_is_implicit());
        let mut m = mirror(None);
        m.prerelease_prefixes = strs(&["build-staging-"]);
        assert!(m.is_prerelease("build-staging-42") && !m.is_prerelease("v1.0"));
        assert!(!mirror(None).is_prerelease("build-staging-42"));
    }

    #[test]
    fn run_capture_kills_a_hung_command() {
        let res = run_capture(
            Command::new("tail").args(["-f", "/dev/null"]),
            Duration::from_millis(30),
        );
        assert!(res.is_err_and(|e| e.to_string().contains("timed out")));
        let ok = run_capture(Command::new("git").arg("--version"), Duration::from_secs(30));
        assert!(ok.is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).starts_with("git")));
    }

    #[test]
    fn latest_completed_ignores_running_and_older_runs() {
        let run = |id, wf: &str, status: &str, conclusion: &str| GhRun {
            database_id: id,
            attempt: 1,
            workflow_name: wf.into(),
            event: "push".into(),
            status: status.into(),
            conclusion: conclusion.into(),
            head_sha: String::new(),
            url: String::new(),
            updated_at: String::new(),
        };
        let got = latest_completed(vec![
            run(1, "ci", "completed", "failure"),
            run(3, "ci", "in_progress", ""),
            run(2, "ci", "completed", "success"),
            run(5, "nightly", "completed", "failure"),
            run(6, "nightly", "completed", "cancelled"),
            run(7, "nightly", "completed", "skipped"),
        ]);
        assert_eq!(got.get("ci").map(|r| r.database_id), Some(2));
        assert_eq!(got.get("nightly").map(|r| r.database_id), Some(5));
    }

    #[test]
    fn asset_present_sees_assets_github_renamed() {
        let asset = |name: &str, label: &str| GhAsset {
            name: name.into(),
            label: label.into(),
        };
        assert!(asset_present(
            &[asset("my.app.tar.gz", "my app.tar.gz")],
            "my app.tar.gz"
        ));
        assert!(asset_present(&[asset("my.app.tar.gz", "")], "my app.tar.gz"));
        assert!(asset_present(&[asset("app.tar.gz", "")], "app.tar.gz"));
        assert!(!asset_present(&[asset("other.tar.gz", "")], "my app.tar.gz"));
        assert_eq!(upload_arg("/r/v1/my app.tar.gz"), "/r/v1/my app.tar.gz#my app.tar.gz");
        assert_eq!(upload_arg("/r/v1/a#b.zip"), "/r/v1/a#b.zip");
    }
}
