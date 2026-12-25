use serde_json::Value;

pub(crate) const RETHINK: &str = "rethink";
pub(crate) const HOTSPOTS: &str = "hotspots";
pub(crate) const SETUP: &str = "setup";
pub(crate) const NIGHTLY_JOB_NAME: &str = "nightly";

pub(crate) const RESERVED_EVENT_JOB_NAMES: &[&str] = &["skipped", "ratchet", "harvest-failed"];

#[must_use]
pub(crate) fn is_reserved_event_job_name(name: &str) -> bool {
    RESERVED_EVENT_JOB_NAMES.contains(&name)
}

pub(crate) fn is_builtin_non_ratchet_job(name: &str) -> bool {
    name == NIGHTLY_JOB_NAME || name == RETHINK || name == HOTSPOTS || name == SETUP
}

pub(crate) fn is_builtin_job(name: &str) -> bool {
    is_builtin_non_ratchet_job(name) || is_builtin(name)
}

pub(crate) fn builtin_job_names() -> Vec<&'static str> {
    let mut names = vec![NIGHTLY_JOB_NAME, RETHINK, HOTSPOTS, SETUP];
    names.extend(BUILTIN_NAMES);
    names
}

#[must_use]
pub(crate) fn is_ratchet_job_skipped_event(kind: &str, data: &Value) -> bool {
    kind == JOB_SKIPPED
        && data.get("status").is_none()
        && data.get("ok").is_none()
        && data.get("error").is_none()
        && data.get("job").and_then(Value::as_str).is_some()
}

#[must_use]
pub(crate) fn job_lane_name(repo: &str, job: &str) -> String {
    format!("drv-{repo}-job-{job}")
}

pub(crate) const SPEED_APP: &str = "speed-app";

pub(crate) const SPEED_BUILD: &str = "speed-build";

pub(crate) const SHRINK: &str = "shrink";

pub(crate) const BUG_TESTS: &str = "bug-tests";

pub(crate) const INVARIANTS: &str = "invariants";

pub(crate) const BUILTIN_NAMES: [&str; 5] = [SPEED_APP, SPEED_BUILD, SHRINK, BUG_TESTS, INVARIANTS];

#[must_use]
pub(crate) fn is_builtin(name: &str) -> bool {
    BUILTIN_NAMES.contains(&name)
}

#[must_use]
pub(crate) fn job_worktree_dir(job: &str) -> String {
    let safe: String = job
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("job-{safe}")
}

pub(crate) const JOB_SKIPPED: &str = "job-skipped";
