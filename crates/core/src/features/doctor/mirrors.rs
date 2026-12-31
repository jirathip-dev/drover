use super::{Check, Status};
use crate::config::Config;
use crate::db::Store;
use anyhow::Result;
use drover_mirrors::mirror_sync::{mirror_health, MirrorState};
use std::collections::BTreeMap;

pub(crate) fn checks(store: &Store, cfg: &Config) -> Result<Vec<Check>> {
    let mut rows: BTreeMap<String, Check> = BTreeMap::new();
    let mut mirrored = false;
    for (repo, rcfg) in &cfg.repo {
        for line in mirror_health(store, repo, rcfg)? {
            mirrored = true;
            let (status, what) = match line.state {
                MirrorState::Fine => continue,
                MirrorState::Retrying => (Status::Warn, "the last push failed, and Drover tries again".to_string()),
                MirrorState::Unknown { pushes } => (
                    Status::Warn,
                    format!("{pushes} pushes got no answer, and the mirror could not be read"),
                ),
                MirrorState::Failing { since, leak } => {
                    let how = if leak { "refused" } else { "failing" };
                    let since = crate::host::format_utc_timestamp(since);
                    (Status::Fail, format!("{how} since {since}"))
                }
            };
            let why = line.reason.map_or_default(|reason| format!(": {reason}"));
            let row = Check::new(
                format!("mirror {repo} {} {}", line.branch, line.host),
                status,
                format!("{what}{why}"),
                Some(format!("fix the cause, then drover mirror-sync --repo {repo}")),
            );
            if rows.get(&line.id).is_none_or(|known| known.status < status) {
                rows.insert(line.id, row);
            }
        }
    }
    if mirrored && rows.is_empty() {
        return Ok(vec![Check::ok("mirrors", "no push fails")]);
    }
    Ok(rows.into_values().collect())
}
