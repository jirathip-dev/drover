use super::LaneCtx;
use crate::flow::{find_overlap_unless, Overlap};
use crate::model::{IssueStage, QueueEntry};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const PASSED: &str = "passed-over";

pub(super) struct Passed {
    peer: u64,
    round: u32,
    files: Vec<String>,
}

pub(super) struct Ahead<'a>(
    pub(super) &'a [QueueEntry],
    pub(super) &'a HashMap<u64, Vec<String>>,
    pub(super) &'a HashSet<u64>,
);

impl Ahead<'_> {
    pub(super) fn hold(
        &self,
        me: &QueueEntry,
        mut merges: impl FnMut(&QueueEntry) -> bool,
    ) -> (Option<Overlap>, Vec<Passed>) {
        let mut passed = Vec::new();
        let Self(entries, files, asked) = self;
        let hold = find_overlap_unless(me, entries, files, asked, |peer, files| {
            if merges(peer) {
                return true;
            }
            let in_repair = peer.stage == IssueStage::Fix;
            if in_repair {
                passed.push(Passed {
                    peer: peer.issue,
                    round: peer.round,
                    files: files.to_vec(),
                });
            }
            in_repair
        });
        (hold, passed)
    }
}

impl LaneCtx<'_> {
    pub(super) fn tell_passed(
        &self,
        issue: u64,
        (pr, head): (u64, &str),
        passed: &[Passed],
        actor: &str,
    ) -> Result<()> {
        if passed.is_empty() {
            return Ok(());
        }
        self.store.with(|s| {
            let told = s.events_of_kinds(self.repo_name, &[PASSED])?;
            for Passed { peer, round, files } in passed {
                let same = |old: &Value| old.get("head_sha") == Some(&json!(head)) && old.get("peer") == Some(&json!(peer));
                if told.iter().any(|e| e.issue == Some(issue) && same(&e.data)) {
                    continue;
                }
                let data = json!({"pr": pr, "head_sha": head, "peer": peer, "stage": IssueStage::Fix, "round": round, "files": files});
                s.append_event(self.repo_name, Some(issue), PASSED, actor, &data)?;
            }
            Ok(())
        })
    }
}
