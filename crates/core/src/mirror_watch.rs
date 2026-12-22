//! GitHub mirror watch (#9): read GitHub Actions runs on watched mirrors, file an Anvil `nightly` bug when a
//! watched workflow goes red on the integration branch or `main`, and publish GitHub Releases for local tags.

use crate::config::{Config, MirrorConfig, RepoConfig};
use crate::model::EventRecord;
use crate::ops::{bare_branch_sha, resolve_mirror_branches};
use crate::service::DroverService;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Runs of each workflow read per branch and watch.
const RUNS_PER_READ: &str = "30";
/// GitHub run conclusions that count as a red run.
const RED: [&str; 3] = ["failure", "timed_out", "startup_failure"];
/// Conclusions that say nothing about the code (a cancelled run is usually superseded): they never hide an older
/// red or green run.
const NO_VERDICT: [&str; 2] = ["cancelled", "skipped"];
/// Event kinds that hold the watch's durable state (handled red runs, release baselines, attempts, outcomes and
/// failures).
const STATE_KINDS: [&str; 5] = [
    "mirror-ci-red",
    "release-baseline",
    "release-create-attempt",
    "release-published",
    "release-publish-failed",
];

/// Calls the GitHub CLI; swapped for a scripted fake in tests.
pub trait GhRunner: Send + Sync {
    fn gh(&self, args: &[String]) -> Result<String>;

    /// A call that sends release assets (`gh release upload`), which can take far longer.
    fn gh_upload(&self, args: &[String]) -> Result<String> {
        self.gh(args)
    }
}

/// How often a running `gh` or `git` call is polled for exit.
const POLL: Duration = Duration::from_millis(50);

/// Run `cmd` with captured output, killing it if it hasn't finished within `timeout`.
pub(crate) fn run_capture(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let start = Instant::now();
    let mut stdout_bytes: Option<Vec<u8>> = None;
    let mut poll = Duration::from_millis(1);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            drop(child.kill());
            drop(child.wait());
            return Err(anyhow!("timed out after {}s", timeout.as_secs()));
        }
        let wait = poll.min(timeout.saturating_sub(elapsed));
        if stdout_bytes.is_none() {
            if let Ok(bytes) = stdout.recv_timeout(wait) {
                stdout_bytes = Some(bytes);
                continue;
            }
        } else {
            std::thread::sleep(wait);
        }
        poll = (poll * 2).min(POLL);
    };
    // A leftover grandchild can hold a pipe open after the child exits; never wait past the deadline for it.
    let collect = |rx: &mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(timeout.saturating_sub(start.elapsed()).max(POLL))
            .map_err(|_| anyhow!("output not closed within {}s", timeout.as_secs()))
    };
    let out_bytes = match stdout_bytes {
        Some(bytes) => bytes,
        None => collect(&stdout)?,
    };
    Ok(Output {
        status,
        stdout: out_bytes,
        stderr: collect(&stderr)?,
    })
}

/// Read a child pipe to the end on its own thread.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            if p.read_to_end(&mut buf).is_err() {
                buf.clear();
            }
        }
        drop(tx.send(buf));
    });
    rx
}

/// The real `gh` binary on `PATH`; each call is killed after `timeout`, asset transfers after `upload_timeout`.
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
    let out = run_capture(Command::new("gh").args(args), timeout)
        .with_context(|| format!("running gh {}", args.first().map_or("", String::as_str)))?;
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

/// The newest completed run of each workflow that has a verdict (not cancelled or skipped), by workflow name.
fn latest_completed(mut runs: Vec<GhRun>) -> BTreeMap<String, GhRun> {
    runs.sort_by_key(|r| std::cmp::Reverse(r.database_id));
    let mut out = BTreeMap::new();
    for r in runs {
        if r.status == "completed"
            && !NO_VERDICT.contains(&r.conclusion.as_str())
            && !out.contains_key(&r.workflow_name)
        {
            out.insert(r.workflow_name.clone(), r);
        }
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

#[derive(Deserialize)]
struct GhWorkflow {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
}

/// Whether the mirror has a workflow `wf` (a file name like `nightly.yml`, or a workflow name), enabled or not.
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

/// Ids of the releases drover itself created for `tag` on `slug` (as GitHub returned them to its create call).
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

/// `gh api repos/<slug>/commits/<sha>` failed because GitHub doesn't have the commit (yet). A 404 is ambiguous: a
/// wrong repo name or a token without access also gives one, so it is checked by [`Pass::repo_reachable`] first.
fn commit_not_found(err: &str) -> bool {
    err.contains("HTTP 422") || err.contains("No commit found")
}

/// The name GitHub gives an uploaded asset: it swaps characters outside `[A-Za-z0-9._+-]` (spaces, for one) for
/// dots. Used only as a fallback when an asset has no label to match on.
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

/// `true` when `local` (a file name under the releases dir) is already among `assets`, however GitHub renamed it.
fn asset_present(assets: &[GhAsset], local: &str) -> bool {
    let renamed = github_asset_name(local);
    assets
        .iter()
        .any(|a| a.label == local || a.name == local || a.name == renamed)
}

/// `gh release upload` argument for `path`: `path#<file name>`, so the asset's label keeps the local name even when
/// GitHub renames the asset. gh splits at the first `#`, so a path holding one is passed bare.
fn upload_arg(path: &str) -> String {
    match Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()) {
        Some(name) if !path.contains('#') => format!("{path}#{name}"),
        _ => path.to_string(),
    }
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
    paused: bool,
    actor: &'a str,
    events: Vec<EventRecord>,
    /// Limit for each `git` call.
    timeout: Duration,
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

    fn file_red_issue(
        &mut self,
        slug: &str,
        kind: &str,
        branch: &str,
        run: &GhRun,
        title: &str,
    ) -> Result<(u64, bool)> {
        let body = format!(
            "GitHub Actions workflow `{}` on mirror `{slug}` concluded `{}` on `{branch}` (`{kind}` watch).\n\n\
             - Run: {}\n- Commit: `{}`\n\nFiled automatically by the drover mirror watch.",
            run.workflow_name, run.conclusion, run.url, run.head_sha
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

    fn red_run(&mut self, slug: &str, kind: &str, branch: &str, run: &GhRun) -> Result<()> {
        let target = format!("{}@{branch}", run.workflow_name);
        if run_seen(&self.events, slug, run.database_id) {
            self.report(slug, kind, &target, "seen", run.url.clone());
            return Ok(());
        }
        let title = issue_title(self.repo, &run.workflow_name, branch);
        let (number, status, queued) = if let Some(n) = self.open_issue(&title)? {
            (n, "open", false)
        } else {
            let (n, queued) = self.file_red_issue(slug, kind, branch, run, &title)?;
            (n, "filed", queued)
        };
        let data = json!({
            "mirror": slug, "watch": kind, "workflow": run.workflow_name, "branch": branch,
            "run_id": run.database_id, "conclusion": run.conclusion, "url": run.url, "sha": run.head_sha,
            "filed": status == "filed", "queued": queued,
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

    /// `false` when the default-on `nightly` watch has no workflow to read on this mirror (reported as skipped).
    fn nightly_present(&mut self, m: &MirrorConfig, slug: &str) -> bool {
        if !m.nightly_is_implicit() {
            // Named explicitly: a missing workflow is a config error and is reported as one.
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

    fn watch_ci(&mut self, rcfg: &RepoConfig, m: &MirrorConfig, slug: &str) {
        for kind in m.active_watches(rcfg.local_nightly) {
            if kind == "nightly" && !self.nightly_present(m, slug) {
                continue;
            }
            // Only the branches this mirror pushes have runs on GitHub.
            for branch in resolve_mirror_branches(rcfg, &m.branch) {
                let runs = match read_runs(self.gh, slug, &branch, kind, m) {
                    Ok(runs) => runs,
                    Err(e) => {
                        self.report(slug, kind, &branch, "error", format!("{e:#}"));
                        continue;
                    }
                };
                // Each workflow is handled on its own: one failing filing must not hide the others.
                for (wf, run) in latest_completed(runs) {
                    let target = format!("{wf}@{branch}");
                    if !RED.contains(&run.conclusion.as_str()) {
                        self.report(slug, kind, &target, "green", run.conclusion.clone());
                    } else if let Err(e) = self.red_run(slug, kind, &branch, &run) {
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
            let view = match self.view_release(slug, tag) {
                Ok(v) => v,
                Err(e) => return self.release_failed(slug, tag, sha, &e),
            };
            if !drover_release_ids(&self.events, slug, tag).contains(view.id.as_str()) {
                // Made by someone else (e.g. a maintainer's draft): never touched.
                return self.record_release(slug, tag, sha, None, "release already on GitHub, not made by drover");
            }
            // Our draft whose asset upload or publish failed on an earlier pass.
            return match self.complete_release(m, slug, tag, &view) {
                Ok(true) => self.record_release(slug, tag, sha, Some(view.url), "completed"),
                Ok(false) => self.record_release(slug, tag, sha, None, "release already complete on GitHub"),
                Err(e) => self.release_failed(slug, tag, sha, &e),
            };
        }
        // `target_commitish` needs the commit on GitHub; until the mirror push lands, wait for a later pass.
        if let Err(e) = self
            .gh
            .gh(&strs(&["api", &format!("repos/{slug}/commits/{sha}"), "--jq", ".sha"]))
        {
            let msg = format!("{e:#}");
            // Only GitHub saying it lacks the commit means "wait"; an auth, rate-limit or network failure is an error,
            // and so is a 404 for a repo GitHub won't show us (wrong name, lost token).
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

    /// GitHub shows `slug` to this token, so a 404 for one of its commits means the commit isn't there yet.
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

    /// Retried every pass, but logged once per tag and commit so the event log doesn't fill up.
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

    /// Finish drover's release `view`, already on GitHub: upload local assets it lacks and publish it if still a
    /// draft. `true` when something was completed, `false` when there was nothing to do.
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

    /// Mark `tag` done: `published` with its `url`, else `skipped` for `reason`.
    fn record_release(&mut self, slug: &str, tag: &str, sha: &str, url: Option<String>, reason: &str) -> Result<()> {
        let status = if url.is_some() { "published" } else { "skipped" };
        self.append_state(
            "release-published",
            json!({ "mirror": slug, "tag": tag, "sha": sha, "status": status, "url": url, "reason": reason }),
        )?;
        self.report(slug, "release", tag, status, url.unwrap_or_else(|| reason.to_string()));
        Ok(())
    }

    /// Create the release as an empty draft, remember the id GitHub returns for it, then upload its assets and
    /// publish it. Ownership comes only from this create call's own response, never from looking the tag up after
    /// a failure, so a release someone else makes for the tag is never taken for drover's. A draft whose upload or
    /// publish fails is finished by a later pass.
    fn create_release(&mut self, bare: &str, m: &MirrorConfig, slug: &str, (tag, sha): (&str, &str)) -> Result<String> {
        // Subject and body only: `%(contents)` would also carry a signed tag's PGP signature block.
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

/// `POST repos/<slug>/releases` response; `node_id` is what `gh release view --json id` reports.
#[derive(Deserialize)]
struct GhCreatedRelease {
    #[serde(default)]
    node_id: String,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    /// Set by drover's uploads to the local file name, which GitHub may have changed in `name`.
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

/// Lock file that serialises watch passes across processes (daemon, CLI, HTTP and MCP), next to the state db.
#[must_use]
pub(crate) fn lock_path(cfg: &Config) -> PathBuf {
    cfg.state_db.with_extension("mirror-watch.lock")
}

/// Block until no other watch pass holds `path`; the lock is released when the returned guard is dropped.
/// Held for the whole pass so a second pass reads the first one's state and never files the same bug twice.
pub(crate) fn pass_lock(path: &Path) -> Result<crate::lockfile::LockGuard> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    f.lock().with_context(|| format!("locking {}", path.display()))?;
    Ok(crate::lockfile::LockGuard::new(f))
}

/// One watch pass over every GitHub mirror of one or all repos: CI watches, then release publishing.
/// Callers outside tests hold [`pass_lock`] for the duration.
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
            // Config edited in memory (not via `Config::load`) is checked here too.
            if let Err(e) = m.validate(&name) {
                pass.report(&slug, "config", "", "error", format!("{e:#}"));
                continue;
            }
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
            prerelease_prefixes: Vec::new(),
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
        assert!(mirror(None).nightly_is_implicit());
        assert!(!mirror(Some(&["nightly"])).nightly_is_implicit());
        let mut m = mirror(None);
        m.prerelease_prefixes = strs(&["build-staging-"]);
        assert!(m.is_prerelease("build-staging-42") && !m.is_prerelease("v1.0"));
        assert!(!mirror(None).is_prerelease("build-staging-42"));
    }

    #[test]
    fn run_capture_kills_a_hung_command() {
        // `tail -f` never exits on its own, so this returns only if the timeout kills it.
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
            // A newer cancelled or skipped run doesn't hide the red one before it.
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
        // Labelled by drover's upload, or (no label) matched by GitHub's renaming of spaces to dots.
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
