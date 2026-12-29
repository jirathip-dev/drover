use serde_json::Value;

pub const RETHINK: &str = "rethink";
pub const HOTSPOTS: &str = "hotspots";
pub const SETUP: &str = "setup";
pub const NIGHTLY_JOB_NAME: &str = "nightly";

pub(crate) const RESERVED_EVENT_JOB_NAMES: &[&str] = &["skipped", "ratchet", "harvest-failed"];

#[must_use]
pub(crate) fn is_reserved_event_job_name(name: &str) -> bool {
    RESERVED_EVENT_JOB_NAMES.contains(&name)
}

pub(crate) fn is_builtin_non_ratchet_job(name: &str) -> bool {
    name == NIGHTLY_JOB_NAME || name == RETHINK || name == HOTSPOTS || name == SETUP
}

pub fn is_builtin_job(name: &str) -> bool {
    is_builtin_non_ratchet_job(name) || is_builtin(name)
}

pub(crate) fn builtin_job_names() -> Vec<&'static str> {
    let mut names = vec![NIGHTLY_JOB_NAME, RETHINK, HOTSPOTS, SETUP];
    names.extend(BUILTIN_NAMES);
    names
}

#[must_use]
pub fn is_ratchet_job_skipped_event(kind: &str, data: &Value) -> bool {
    kind == JOB_SKIPPED
        && data.get("status").is_none()
        && data.get("ok").is_none()
        && data.get("error").is_none()
        && data.get("job").and_then(Value::as_str).is_some()
}

pub const LANE_NAME_PREFIX: &str = "drv-";

#[must_use]
pub fn default_lane_name(repo: &str, issue: u64, role: &str) -> String {
    let clean: String = repo
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("{LANE_NAME_PREFIX}{clean}-{issue}-{role}")
}

#[must_use]
pub fn job_lane_name(repo: &str, job: &str) -> String {
    format!("drv-{repo}-job-{job}")
}

pub const SPEED_APP: &str = "speed-app";

pub const SPEED_BUILD: &str = "speed-build";

pub const SHRINK: &str = "shrink";

pub const BUG_TESTS: &str = "bug-tests";

pub const INVARIANTS: &str = "invariants";

pub const BUILTIN_NAMES: [&str; 5] = [SPEED_APP, SPEED_BUILD, SHRINK, BUG_TESTS, INVARIANTS];

#[must_use]
pub fn is_builtin(name: &str) -> bool {
    BUILTIN_NAMES.contains(&name)
}

#[must_use]
pub fn job_worktree_dir(job: &str) -> String {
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

pub const JOB_SKIPPED: &str = "job-skipped";
