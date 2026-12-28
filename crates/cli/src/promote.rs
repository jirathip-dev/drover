use super::{print_json, Config, ProviderKind};
use anyhow::{ensure, Context, Result};
use drover_core::mirror_watch::{capacity::only_lacked_machines, GhCli};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(clap::Args)]
pub struct Args {
    repo: String,
    #[arg(help = "Dispatch missing nightly workflows on an already mirrored commit")]
    #[arg(long, conflicts_with = "prepare")]
    request: Option<String>,
    #[arg(help = "Refresh the short-lived local receipt for this full SHA")]
    #[arg(long)]
    prepare: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    github: String,
    ci: Vec<String>,
    nightly: Vec<String>,
}

impl Policy {
    fn workflows(&self) -> impl Iterator<Item = (&str, bool)> {
        self.ci
            .iter()
            .map(|s| (s.as_str(), false))
            .chain(self.nightly.iter().map(|s| (s.as_str(), true)))
    }

    fn validate(&self) -> Result<()> {
        ensure!(!self.ci.is_empty(), "CI required");
        let mut names = std::collections::BTreeSet::new();
        for (name, _) in self.workflows() {
            ensure!(
                name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                    && matches!(
                        Path::new(name).extension().and_then(|x| x.to_str()),
                        Some("yml" | "yaml")
                    )
                    && names.insert(name),
                "invalid or duplicate workflow"
            );
        }
        Ok(())
    }
}

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    ensure!(
        out.status.success(),
        "{} failed ({})",
        cmd.get_program().to_string_lossy(),
        out.status
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    output(Command::new("git").current_dir(dir).args(args))
}

fn api(path: &str, args: &[&str]) -> Result<String> {
    output(
        Command::new("gh")
            .args(["api", "--hostname", "github.com", path])
            .args(args),
    )
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    #[serde(rename = "run_attempt")]
    attempt: u64,
    status: String,
    conclusion: Option<String>,
    head_sha: String,
    head_branch: Option<String>,
    path: String,
    event: String,
    repository: Repo,
    head_repository: Option<Repo>,
}
#[derive(Deserialize)]
struct Repo {
    full_name: String,
}

impl Run {
    fn matches(&self, slug: &str, file: &str, nightly: bool) -> bool {
        let branch = self.head_branch.as_deref();
        self.id > 0
            && self.repository.full_name == slug
            && self.head_repository.as_ref().is_some_and(|r| r.full_name == slug)
            && self.path == format!(".github/workflows/{file}")
            && if nightly {
                (branch == Some("staging") && matches!(self.event.as_str(), "schedule" | "workflow_dispatch"))
                    || (self.event == "workflow_dispatch" && branch == Some(&format!("promotion/{}", self.head_sha)))
            } else {
                branch == Some("staging") && self.event == "push"
            }
    }

    fn failure_reason(&self, slug: &str) -> Option<&'static str> {
        let gh = GhCli {
            timeout: Duration::from_secs(30),
            upload_timeout: Duration::from_secs(30),
        };
        (self.state() == "failed"
            && self.conclusion.as_deref() == Some("failure")
            && only_lacked_machines(&gh, slug, self.id, self.attempt, &self.head_sha))
        .then_some("GitHub had no machine for a job, and no check failed: rerun the failed jobs")
    }

    fn state(&self) -> &str {
        if self.status != "completed" {
            return "pending";
        }
        match self.conclusion.as_deref() {
            Some("success") => "green",
            Some("startup_failure" | "timed_out") if self.attempt == 1 => "retryable",
            _ => "failed",
        }
    }
}

#[derive(Deserialize)]
struct Page {
    workflow_runs: Vec<Run>,
}
type History = BTreeMap<String, BTreeMap<String, Run>>;

fn history(policy: &Policy, pending: &[String], target: &str) -> Result<History> {
    let mut history = History::new();
    let mut active: Vec<_> = policy.workflows().collect();
    for page in 1.. {
        let mut next = Vec::new();
        for (file, nightly) in active {
            let url = format!(
                "repos/{}/actions/workflows/{file}/runs?per_page=100&page={page}",
                policy.github
            );
            let batch: Page = serde_json::from_str(&api(&url, &[])?)?;
            let full = batch.workflow_runs.len() == 100;
            let runs = history.entry(file.into()).or_default();
            for run in batch.workflow_runs {
                if run.matches(&policy.github, file, nightly)
                    && pending.contains(&run.head_sha)
                    && runs.get(&run.head_sha).is_none_or(|old| old.id < run.id)
                {
                    runs.insert(run.head_sha.clone(), run);
                }
            }
            if full && runs.len() < pending.len() {
                next.push((file, nightly));
            }
        }
        let known = |sha: &str| {
            next.iter()
                .all(|(file, _)| history.get(*file).is_some_and(|runs| runs.contains_key(sha)))
        };
        if next.is_empty()
            || (known(target)
                && pending
                    .iter()
                    .take_while(|sha| known(sha))
                    .any(|sha| evidence(policy, &history, sha).is_some()))
        {
            break;
        }
        active = next;
    }
    Ok(history)
}

fn evidence(policy: &Policy, history: &History, sha: &str) -> Option<BTreeMap<String, u64>> {
    policy
        .workflows()
        .map(|(file, _)| {
            let run = history.get(file)?.get(sha)?;
            (run.state() == "green").then(|| (file.to_owned(), run.id))
        })
        .collect()
}

fn pin(slug: &str, sha: &str) -> Result<()> {
    let base = format!("repos/{slug}");
    let comparison: Value = serde_json::from_str(&api(&format!("{base}/compare/{sha}...staging"), &[])?)?;
    ensure!(
        comparison.pointer("/merge_base_commit/sha").and_then(Value::as_str) == Some(sha),
        "wait for the staging mirror"
    );
    let branch = format!("refs/heads/promotion/{sha}");
    let refs = api(&format!("{base}/git/matching-refs/heads/promotion/{sha}"), &[])?;
    let existing: Vec<Value> = serde_json::from_str(&refs)?;
    if let Some(found) = existing
        .iter()
        .find(|v| v.get("ref").and_then(Value::as_str) == Some(branch.as_str()))
    {
        ensure!(
            found.pointer("/object/sha").and_then(Value::as_str) == Some(sha),
            "remote pin moved"
        );
    } else {
        let created: Value = serde_json::from_str(&api(
            &format!("{base}/git/refs"),
            &["-f", &format!("ref={branch}"), "-f", &format!("sha={sha}")],
        )?)?;
        ensure!(
            created.pointer("/object/sha").and_then(Value::as_str) == Some(sha),
            "unexpected remote pin"
        );
    }
    Ok(())
}

fn once(dir: &Path, key: &str, send: impl FnOnce() -> Result<String>) -> Result<()> {
    let path = dir.join(format!("promotion-request-{key}"));
    match fs::File::create_new(path) {
        Ok(_) => {
            send().context("uncertain request outcome, reconcile GitHub before clearing marker")?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn request(dir: &Path, policy: &Policy, history: &History, sha: &str) -> Result<()> {
    let slug = &policy.github;
    let mut missing = Vec::new();
    for (file, nightly) in policy.workflows() {
        match history.get(file).and_then(|h| h.get(sha)) {
            Some(run) if run.state() == "retryable" => {
                let id = run.id;
                once(
                    dir,
                    &format!("{slug_id}-{id}", slug_id = slug.replace('/', "_")),
                    || api(&format!("repos/{slug}/actions/runs/{id}/rerun"), &["-X", "POST"]),
                )?;
            }
            Some(run) if run.state() == "green" => {}
            Some(run) if nightly && run.state() == "pending" => {}
            None if nightly => missing.push(file),
            _ => return Ok(()),
        }
    }
    if !missing.is_empty() {
        pin(slug, sha)?;
    }
    for file in missing {
        once(dir, &format!("{sha}-{file}"), || {
            api(
                &format!("repos/{slug}/actions/workflows/{file}/dispatches"),
                &["-f", &format!("ref=promotion/{sha}")],
            )
        })?;
    }
    Ok(())
}

fn main_sha(dir: &Path) -> Result<String> {
    git(dir, &["rev-parse", "refs/heads/main"])
}

fn pending_shas(dir: &Path, base: &str) -> Result<Vec<String>> {
    Ok(git(
        dir,
        &["rev-list", "--first-parent", "refs/heads/staging", "--not", base],
    )?
    .lines()
    .map(str::to_owned)
    .collect())
}

fn prepare(dir: &Path, repo: &str, policy: &Value, base: &str, sha: &str, runs: &BTreeMap<String, u64>) -> Result<()> {
    let branch = format!("refs/heads/promotion/{sha}");
    let absent = "0".repeat(sha.len());
    if git(dir, &["update-ref", &branch, sha, &absent]).is_err() {
        ensure!(git(dir, &["rev-parse", &branch])? == sha, "local snapshot changed");
    }
    ensure!(
        base == main_sha(dir)? && pending_shas(dir, base)?.iter().any(|s| s == sha),
        "refresh candidate"
    );
    let receipt = json!({"repo":repo,"head":sha,"base":base,"runs":runs,"policy":policy,
        "validated_at":SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()});
    let temp = dir.join("promotion-ready.tmp");
    fs::write(&temp, serde_json::to_vec(&receipt)?)?;
    fs::rename(temp, dir.join("promotion-ready.json"))?;
    Ok(())
}

fn mutation_lock(dir: &Path, args: &Args) -> Result<Option<fs::File>> {
    let lock = if args.request.is_some() || args.prepare.is_some() {
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("promotion.lock"))?;
        lock.try_lock()?;
        Some(lock)
    } else {
        None
    };
    Ok(lock)
}

pub fn run(cfg: &Config, args: &Args) -> Result<()> {
    let repo = cfg.repo(&args.repo)?;
    ensure!(
        matches!(repo.provider, ProviderKind::Anvil) && repo.integration == "staging",
        "requires Anvil staging"
    );
    let path = repo.resolved_clone_url();
    let dir = Path::new(&path);
    let name = repo.slug.rsplit('/').next().context("missing slug")?;
    ensure!(
        dir.file_name()
            .is_some_and(|s| s == std::ffi::OsStr::new(&format!("{name}.git")))
            && git(dir, &["rev-parse", "--is-bare-repository"])? == "true",
        "requires local forge"
    );
    let raw: Value = serde_json::from_slice(&fs::read(dir.join("promotion.json"))?)?;
    let policy: Policy = serde_json::from_value(raw.clone())?;
    policy.validate()?;
    ensure!(
        repo.mirror.iter().any(|m| m.leak_check
            && (m.branch == repo.integration || m.branch == "*")
            && drover_core::mirror_watch::github_slug(&m.remote_url).as_ref() == Some(&policy.github)),
        "expected a scanned staging mirror"
    );
    let _lock = mutation_lock(dir, args)?;
    let base = main_sha(dir)?;
    let pending = pending_shas(dir, &base)?;
    let Some(target) = args.prepare.as_ref().or(args.request.as_ref()).or(pending.first()) else {
        return print_json(&json!({"candidate":null,"pending":0}));
    };
    ensure!(pending.contains(target), "expected a pending full staging SHA");
    let history = history(&policy, &pending, target)?;
    let best = pending
        .iter()
        .enumerate()
        .find(|(_, sha)| evidence(&policy, &history, sha).is_some());
    let checks: BTreeMap<_, _> = policy
        .workflows()
        .map(|(file, _)| {
            let run = history.get(file).and_then(|h| h.get(target));
            (
                file,
                json!({"state":run.map_or("missing",Run::state),"run":run.map(|r|r.id),"reason":run.and_then(|r|r.failure_reason(&policy.github))}),
            )
        })
        .collect();
    let report = json!({"main":base,"candidate":best.map(|(_,s)|s),"newer_waiting":best.map(|(n,_)|n),"target":target,"checks":checks,"prepared":args.prepare,"requested":args.request});
    ensure!(main_sha(dir)? == base, "main changed during verification");
    if args.request.is_some() {
        request(dir, &policy, &history, target)?;
    }
    if args.prepare.is_some() {
        let runs = evidence(&policy, &history, target).context("required checks are not green")?;
        prepare(dir, name, &raw, &base, target, &runs)?;
    }
    print_json(&report)
}
