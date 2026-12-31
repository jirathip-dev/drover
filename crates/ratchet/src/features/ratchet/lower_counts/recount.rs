use super::{lowered, Of, Standing};
use crate::db::Store;
use crate::ratchet::store::{held, rows_at, RowAt, RECOUNT};
use crate::ratchet::verdict::{verdict, Row, Verdict};
use anyhow::Result;
use serde_json::{json, Value};

pub(crate) fn rows_to_move(
    s: &Store,
    repo: &str,
    (issue, pr): (u64, u64),
    head_sha: &str,
    actor: &str,
) -> Result<Vec<RowAt>> {
    let of = Of { repo, issue, pr };
    let counts = of.at_head(s, head_sha)?.unwrap_or_default();
    let approved = !counts.is_empty() && of.standing(s, &counts)? == Standing::Approved;
    let mut better = Vec::new();
    for at in rows_at(s, repo, issue, head_sha, None)? {
        let r = &at.row;
        let improved = verdict(r) == Verdict::Better;
        let count_again = if improved && was_recounted(s, repo, r)? {
            match held(s, repo, &r.job, &r.metric)? {
                None => continue,
                Some(h) => r.base > h.value,
            }
        } else {
            approved && lowered(r)
        };
        if count_again {
            let data =
                json!({"job": r.job, "metric": r.metric, "base": r.base, "head": r.head, "sha": head_sha, "pr": pr});
            s.append_event(repo, Some(issue), RECOUNT, actor, &data)?;
        } else if improved {
            better.push(at);
        }
    }
    Ok(better)
}

fn was_recounted(s: &Store, repo: &str, row: &Row) -> Result<bool> {
    let is = |data: &Value, key: &str, value: &str| data.get(key).and_then(Value::as_str) == Some(value);
    let events = s.events_of_kinds(repo, &[RECOUNT])?;
    Ok(events
        .iter()
        .any(|e| is(&e.data, "job", &row.job) && is(&e.data, "metric", &row.metric)))
}
