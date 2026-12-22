//! A runner shortage is only proven by the complete attempt and GitHub's own check annotations.
use super::{GhRun, GhRunner};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::BTreeSet;

const NOT_ACQUIRED: &str = "The job was not acquired by Runner of type hosted even after multiple attempts";

#[derive(Deserialize)]
struct Jobs {
    total_count: usize,
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    run_id: u64,
    run_attempt: u64,
    head_sha: String,
    status: String,
    conclusion: String,
    steps: Vec<Step>,
    labels: Vec<String>,
    runner_id: Option<u64>,
    runner_name: Option<String>,
}

#[derive(Deserialize)]
struct Step {
    conclusion: String,
}

#[derive(Deserialize)]
struct Annotation {
    path: String,
    #[serde(rename = "annotation_level")]
    level: String,
    message: String,
}

fn read<T: DeserializeOwned>(gh: &dyn GhRunner, path: String) -> Option<T> {
    serde_json::from_str(&gh.gh(&["api".into(), path]).ok()?).ok()
}

fn acquisition_error(gh: &dyn GhRunner, slug: &str, job: &Job) -> Option<bool> {
    let path = format!("repos/{slug}/check-runs/{}", job.id);
    let check: serde_json::Value = read(gh, path.clone())?;
    if check.get("id")?.as_u64()? != job.id
        || check.get("head_sha")?.as_str()? != job.head_sha
        || check.get("status")? != "completed"
        || check.get("conclusion")? != "cancelled"
        || check.pointer("/app/slug")? != "github-actions"
    {
        return None;
    }
    let count = usize::try_from(check.pointer("/output/annotations_count")?.as_u64()?).ok()?;
    let notes: Vec<Annotation> = read(gh, format!("{path}/annotations?per_page=100"))?;
    let mut found = false;
    for note in &notes {
        match note.level.as_str() {
            "notice" => {}
            "failure" if note.path == ".github" && note.message == NOT_ACQUIRED => found = true,
            _ => return None,
        }
    }
    Some(found && count == notes.len())
}

/// Limit lookups to a single jobs page and four cancelled jobs. More evidence than we can verify
/// in a bounded watch pass, like an API error, keeps the normal red-run path.
pub(super) fn confirmed(gh: &dyn GhRunner, slug: &str, run: &GhRun) -> bool {
    if run.conclusion != "failure"
        || run.database_id == 0
        || run.attempt == 0
        || run.head_sha.len() != 40
        || !run.head_sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    let path = format!(
        "repos/{slug}/actions/runs/{}/attempts/{}/jobs?per_page=100",
        run.database_id, run.attempt
    );
    let Some(page) = read::<Jobs>(gh, path) else {
        return false;
    };
    if page.total_count != page.jobs.len() || page.total_count > 100 {
        return false;
    }
    let mut ids = BTreeSet::new();
    let mut cancelled = Vec::new();
    for job in &page.jobs {
        if job.id == 0
            || !ids.insert(job.id)
            || job.run_id != run.database_id
            || job.run_attempt != run.attempt
            || job.head_sha != run.head_sha
            || job.status != "completed"
        {
            return false;
        }
        match job.conclusion.as_str() {
            "success"
                if job
                    .steps
                    .iter()
                    .all(|s| matches!(s.conclusion.as_str(), "success" | "skipped")) => {}
            "skipped" if job.steps.is_empty() => {}
            "cancelled"
                if job.steps.is_empty()
                    && job.runner_id == Some(0)
                    && job.runner_name.as_deref() == Some("")
                    && !job.labels.is_empty()
                    && !job.labels.iter().any(|label| label.eq_ignore_ascii_case("self-hosted")) =>
            {
                cancelled.push(job);
            }
            _ => return false,
        }
    }
    (1..=4).contains(&cancelled.len())
        && cancelled
            .iter()
            .all(|job| acquisition_error(gh, slug, job) == Some(true))
}
