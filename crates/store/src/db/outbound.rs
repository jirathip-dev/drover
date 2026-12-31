use super::Store;
use crate::records::mirror::{mirror_address, MirrorPush, OpenPush, StartedPush, FAILED, PUSHED, STARTED};
use crate::records::outbound::SameTree;
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};
use serde_json::json;

pub const MIRROR_RECEIPT_TTL_SECS: i64 = 86_400;

pub struct MirrorTip<'a> {
    pub repo: &'a str,
    pub remote: &'a str,
    pub branch: &'a str,
    pub require_scan: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub seq: i64,
    pub passed: bool,
    pub head: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub repo: String,
    pub destination: String,
    pub sha: String,
    pub check: Option<Check>,
}

impl Delivery {
    fn seq(&self) -> i64 {
        self.check.as_ref().map_or(0, |c| c.seq)
    }

    fn event(&self, db: &Store, phase: &str, id: Option<u64>, passed: Option<bool>, url: Option<&str>) -> Result<()> {
        db.append_event(
            &self.repo,
            None,
            "outbound-ci",
            "daemon",
            &json!({
                "operation":if self.check.is_some(){"drover/checks"}else{"linux-compat"},
                "sha":self.sha,"phase":phase,"source_seq":self.seq(),
                "checked_sha":self.check.as_ref().map(|c| &c.head),"run_id":id,"passed":passed,"log_url":url
            }),
        )?;
        Ok(())
    }
}

impl Store {
    pub fn last_mirror_tip(&self, tip: &MirrorTip<'_>, now: i64) -> Result<Option<String>> {
        let row = self
            .conn
            .query_row(
                "SELECT kind='mirror-pushed',json_extract(data,'$.sha'),coalesce(json_extract(data,'$.leak_check'),0),ts
             FROM events WHERE repo=?1 AND kind IN ('mirror-pushed','mirror-drift')
             AND json_extract(data,'$.remote_url') IN (?2,?4) AND json_extract(data,'$.branch')=?3
             ORDER BY seq DESC LIMIT 1",
                params![tip.repo, tip.remote, tip.branch, mirror_address(tip.remote)],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get::<_, i64>(3)?)),
            )
            .optional()?;
        let fresh = now.saturating_sub(MIRROR_RECEIPT_TTL_SECS);
        Ok(row.and_then(|(pushed, sha, scanned, ts)| {
            (pushed && ts >= fresh && (scanned || !tip.require_scan)).then_some(sha)
        }))
    }

    /// The last push of `branch` to `remote` when no answer to it is known.
    pub fn open_mirror_push(&self, repo: &str, remote: &str, branch: &str) -> Result<Option<OpenPush>> {
        self.unanswered_push(repo, remote, branch, "")
    }

    fn unanswered_push(&self, repo: &str, remote: &str, branch: &str, again: &str) -> Result<Option<OpenPush>> {
        let open = self
            .conn
            .prepare_cached(
                "WITH pushes AS (
                   SELECT seq, ts, kind, json_extract(data, '$.sha') AS sha, json_extract(data, '$.landed') AS landed,
                     coalesce(json_extract(data, '$.seen_on_remote'), 0) AS seen,
                     json_extract(data, '$.started') AS started
                   FROM events
                   WHERE repo = ?1 AND kind IN (?4, ?5, ?6)
                     AND json_extract(data, '$.remote_url') IN (?2, ?7) AND json_extract(data, '$.branch') = ?3),
                 last AS (SELECT seq, sha, ts FROM pushes WHERE kind = ?4 ORDER BY seq DESC LIMIT 1)
                 SELECT seq, coalesce(sha, ''), ts,
                   EXISTS (SELECT 1 FROM pushes given WHERE given.started = last.seq AND given.landed IS NOT NULL)
                 FROM last WHERE NOT EXISTS (
                   SELECT 1 FROM pushes answer WHERE answer.started = last.seq AND answer.landed IS NULL
                     AND NOT (answer.seen AND answer.sha = ?8))",
            )?
            .query_row(
                params![
                    repo,
                    remote,
                    branch,
                    STARTED,
                    PUSHED,
                    FAILED,
                    mirror_address(remote),
                    again
                ],
                |r| {
                    Ok(OpenPush {
                        seq: r.get(0)?,
                        sha: r.get(1)?,
                        at: r.get(2)?,
                        given_up: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(open)
    }

    /// Records the start of `push`. Returns `None` and records nothing while an earlier one of that branch may still run. Seeing the same commit on the mirror does not end that wait, because it may have been there before.
    pub fn begin_mirror_push<'a>(
        &self,
        push: &MirrorPush<'a>,
        actor: &str,
        now: i64,
    ) -> Result<Option<StartedPush<'a>>> {
        self.in_immediate_tx(|s| {
            let open = s.unanswered_push(push.repo, push.remote, push.branch, push.sha)?;
            if open.is_some_and(|open| open.may_run(now)) {
                return Ok(None);
            }
            let started = s.append_event(push.repo, None, STARTED, actor, &push.unsent())?;
            Ok(Some(StartedPush {
                push: *push,
                seq: started.seq,
            }))
        })
    }

    /// Records that the commit of the `open` push is on the mirror. Returns `false` when another push was answered or began since.
    pub fn mirror_push_seen(&self, push: &MirrorPush<'_>, open: &OpenPush, actor: &str) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let last = s.open_mirror_push(push.repo, push.remote, push.branch)?;
            if last.is_none_or(|last| last.seq != open.seq) {
                return Ok(false);
            }
            let started = StartedPush {
                push: *push,
                seq: open.seq,
            };
            s.append_event(push.repo, None, PUSHED, actor, &started.seen())?;
            Ok(true)
        })
    }

    pub fn outbound_deferred(&self, repo: &str, now: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE repo=?1 AND kind='outbound-ci-deferred' AND ts>?2)",
            params![repo, now.saturating_sub(300)],
            |row| row.get(0),
        )?)
    }

    pub fn checked_event(&self, repo: &str, sha: &str) -> Result<Option<Check>> {
        let own = self.own_check(repo, sha)?;
        if own.is_some() {
            return Ok(own);
        }
        let source = self
            .conn
            .query_row(
                "SELECT json_extract(data,'$.pr'),json_extract(data,'$.checked_sha')
                 FROM events WHERE repo=?1 AND kind='outbound-same-tree' AND json_extract(data,'$.merge_sha')=?2
                 ORDER BY seq DESC LIMIT 1",
                params![repo, sha],
                |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        match source {
            Some((pr, head)) => self.pr_check(repo, pr, &head),
            None => Ok(None),
        }
    }

    fn pr_check(&self, repo: &str, pr: u64, head: &str) -> Result<Option<Check>> {
        Ok(self
            .conn
            .query_row(
                "SELECT seq,kind IN ('checks-pass','batch-checks-pass') FROM events
                 WHERE repo=?1 AND kind IN ('checks-pass','checks-fail','batch-checks-pass','batch-checks-fail')
                 AND json_extract(data,'$.head_sha')=?2 AND (
                    (kind IN ('checks-pass','checks-fail') AND issue IS NOT NULL AND json_extract(data,'$.pr')=?3)
                    OR (kind IN ('batch-checks-pass','batch-checks-fail') AND issue IS NULL))
                 ORDER BY seq DESC LIMIT 1",
                params![repo, head, pr],
                |r| {
                    Ok(Check {
                        seq: r.get(0)?,
                        passed: r.get(1)?,
                        head: head.into(),
                    })
                },
            )
            .optional()?)
    }

    pub fn record_same_tree(&self, repo: &str, issue: Option<u64>, actor: &str, same: &SameTree) -> Result<()> {
        let Some(check) = self.pr_check(repo, same.pr, &same.checked)?.filter(|c| c.passed) else {
            return Ok(());
        };
        self.append_event(
            repo,
            issue,
            "outbound-same-tree",
            actor,
            &json!({"pr":same.pr,"checked_sha":same.checked,"merge_sha":same.merge,"tree":same.tree,
                "passed":check.passed,"source_seq":check.seq}),
        )?;
        Ok(())
    }

    fn own_check(&self, repo: &str, sha: &str) -> Result<Option<Check>> {
        Ok(self
            .conn
            .query_row(
                "SELECT seq,CASE kind WHEN 'outbound-snapshot' THEN json_extract(data,'$.passed')
                          ELSE kind='checks-pass' END
             FROM events WHERE repo=?1 AND kind IN ('checks-pass','checks-fail','outbound-snapshot')
             AND json_extract(data,'$.head_sha')=?2 AND (
                (kind IN ('checks-pass','checks-fail') AND issue IS NOT NULL AND json_extract(data,'$.pr')>0)
                OR (kind='outbound-snapshot' AND issue IS NULL AND actor='cli'
                    AND json_type(data,'$.passed') IN ('true','false')
                    AND length(json_extract(data,'$.base_sha'))=40
                    AND json_extract(data,'$.base_sha')<>?2))
             ORDER BY seq DESC LIMIT 1",
                params![repo, sha],
                |r| {
                    Ok(Check {
                        seq: r.get(0)?,
                        passed: r.get(1)?,
                        head: sha.into(),
                    })
                },
            )
            .optional()?)
    }

    pub fn active_linux(&self, repo: &str) -> Result<Option<(Delivery, Option<u64>)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT destination,sha,remote_id FROM outbound_ci
            WHERE repo=?1 AND source_seq=0 AND state!='done' LIMIT 1",
                [repo],
                |r| {
                    Ok((
                        Delivery {
                            repo: repo.into(),
                            destination: r.get(0)?,
                            sha: r.get(1)?,
                            check: None,
                        },
                        r.get(2)?,
                    ))
                },
            )
            .optional()?)
    }

    pub fn can_send(&self, d: &Delivery, now: i64, limit: u8) -> Result<bool> {
        if let Some(check) = &d.check {
            if check.seq <= 0 || self.checked_event(&d.repo, &d.sha)? != d.check {
                return Ok(false);
            }
            let last = self
                .conn
                .query_row(
                    "SELECT source_seq,state,passed FROM outbound_ci WHERE repo=?1 AND destination=?2
                 AND sha=?3 AND source_seq>0 ORDER BY source_seq DESC LIMIT 1",
                    params![d.repo, d.destination, d.sha],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
                )
                .optional()?;
            return Ok(
                last.is_none_or(|(prev, state, result)| prev < check.seq && state == "done" && check.passed != result)
            );
        }
        if limit == 0 || self.active_linux(&d.repo)?.is_some() {
            return Ok(false);
        }
        let seen: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM outbound_ci
            WHERE repo=?1 AND destination=?2 AND sha=?3 AND source_seq=0)",
            params![d.repo, d.destination, d.sha],
            |r| r.get(0),
        )?;
        let count: u64 = self.conn.query_row(
            "SELECT count(*) FROM outbound_ci WHERE repo=?1 AND source_seq=0 AND started>=?2",
            params![d.repo, now - now.rem_euclid(86400)],
            |r| r.get(0),
        )?;
        Ok(!seen && count < u64::from(limit))
    }

    pub fn reserve_delivery(&self, d: &Delivery, now: i64, limit: u8) -> Result<bool> {
        self.in_immediate_tx(|db| {
            if !db.can_send(d, now, limit)? {
                return Ok(false);
            }
            db.conn.execute(
                "INSERT INTO outbound_ci(repo,destination,sha,source_seq,started,state,passed)
                VALUES(?1,?2,?3,?4,?5,'reserved',?6)",
                params![
                    d.repo,
                    d.destination,
                    d.sha,
                    d.seq(),
                    now,
                    d.check.as_ref().map(|c| c.passed)
                ],
            )?;
            d.event(db, "reserved", None, None, None)?;
            Ok(true)
        })
    }

    pub fn acknowledge_delivery(&self, d: &Delivery, id: u64, log_url: Option<&str>) -> Result<()> {
        ensure!(id > 0, "invalid delivery ID");
        let phase = if d.check.is_some() { "done" } else { "accepted" };
        self.in_immediate_tx(|db| {
            let n = db.conn.execute(
                "UPDATE outbound_ci SET state=?1,remote_id=?2
                WHERE repo=?3 AND destination=?4 AND sha=?5 AND source_seq=?6 AND state='reserved'",
                params![phase, id, d.repo, d.destination, d.sha, d.seq()],
            )?;
            ensure!(n == 1, "unexpected delivery acknowledgement");
            d.event(db, phase, Some(id), d.check.as_ref().map(|c| c.passed), log_url)
        })
    }

    pub fn finish_linux(&self, d: &Delivery, id: u64, passed: bool, url: &str) -> Result<()> {
        ensure!(d.check.is_none(), "invalid Linux delivery");
        self.in_immediate_tx(|db| {
            let n = db.conn.execute(
                "UPDATE outbound_ci SET state='done',passed=?1
                WHERE repo=?2 AND destination=?3 AND sha=?4 AND source_seq=0 AND state='accepted' AND remote_id=?5",
                params![passed, d.repo, d.destination, d.sha, id],
            )?;
            ensure!(n == 1, "unrecognized Linux run");
            d.event(db, "done", Some(id), Some(passed), Some(url))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::mirror::PushReason;

    const REMOTE: &str = "https://bot:hunter2@git.example.com/o/r.git?token=hunter2";
    const SSH: &str = "git@git.example.com:o/r.git";

    fn old_event(db: &Store, kind: &str, more: &str) -> Result<()> {
        let data = format!(r#"{{"remote_url":"{REMOTE}","branch":"main","sha":"abc"{more}}}"#);
        db.conn.execute(
            "INSERT INTO events (ts, repo, kind, actor, data) VALUES (1000, 'demo', ?1, 'daemon', ?2)",
            params![kind, data],
        )?;
        Ok(())
    }

    #[test]
    fn events_from_before_the_reasons_show_no_text_and_still_match_their_address_only() -> Result<()> {
        let db = Store::open_memory()?;
        let failures = |remote| db.mirror_failures("demo", remote, "main").map(|f| f.len());
        let open = |remote| Ok::<_, anyhow::Error>(db.open_mirror_push("demo", remote, "main")?.is_some());
        let tip = |remote| {
            let tip = MirrorTip {
                repo: "demo",
                remote,
                branch: "main",
                require_scan: false,
            };
            db.last_mirror_tip(&tip, 1000)
        };
        old_event(&db, STARTED, "")?;
        assert!(open(REMOTE)? && !open(SSH)?);
        old_event(
            &db,
            FAILED,
            r#","error":"git push -- https://bot:hunter2'x@git.example.com/o/r.git/info/refs?t=hunter2 failed: Authentication failed""#,
        )?;
        assert_eq!((failures(REMOTE)?, failures(SSH)?), (1, 0));
        old_event(&db, PUSHED, "")?;
        assert_eq!(
            (failures(REMOTE)?, tip(REMOTE)?, tip(SSH)?),
            (0, Some("abc".into()), None)
        );
        let drift = json!({ "remote_url": REMOTE, "branch": "main", "sha": "abc" });
        let new = db.append_event("demo", None, "mirror-drift", "daemon", &drift)?;
        assert_eq!(tip(REMOTE)?, None);

        let mut shown = db.events_of_kinds("demo", &[STARTED, FAILED, PUSHED])?;
        shown.extend(db.recent_events(None, 9)?);
        shown.push(new);
        assert_eq!(shown.len(), 8);
        for event in shown {
            assert!(!event.data.to_string().contains("hunter2"), "{}", event.data);
            assert_eq!(
                event.data.get("remote_url"),
                Some(&json!("https://git.example.com/o/r.git"))
            );
            assert_eq!(event.data.get("error"), None);
            let reason = (event.kind == FAILED).then(|| json!(PushReason::LoginRefused));
            assert_eq!(event.data.get("reason"), reason.as_ref());
        }
        let kept: String = db
            .conn
            .query_row("SELECT data FROM events WHERE kind = ?1", [FAILED], |r| r.get(0))?;
        assert!(kept.contains("Authentication failed"), "a stored event does not change");
        let stored: String = db
            .conn
            .query_row("SELECT data FROM events ORDER BY seq DESC LIMIT 1", [], |r| r.get(0))?;
        assert!(!stored.contains("hunter2"), "{stored}");
        Ok(())
    }
}
