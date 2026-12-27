use super::{not_saved, reviewed_at};
use crate::db::StoreAccess;
use crate::drive::{harvest_kind, DriveReport, HarvestKind, PrSnapshot};
use crate::model::{HostPr, QueueEntry};
use anyhow::Result;
use serde_json::json;

pub(in crate::drive) struct Superseded {
    note: &'static str,
    new_head: Option<String>,
}

impl Superseded {
    fn find(pr: HostPr, reviewed: &str) -> Option<Self> {
        if pr.state.eq_ignore_ascii_case("closed") {
            return Some(Self {
                note: "the PR was closed",
                new_head: None,
            });
        }
        (!pr.head_sha.eq_ignore_ascii_case(reviewed)).then_some(Self {
            note: "the PR got a new head",
            new_head: Some(pr.head_sha),
        })
    }
}

impl PrSnapshot<'_> {
    fn reread(&mut self, number: u64) -> Result<HostPr, String> {
        self.prs.retain(|p| p.number != number);
        self.failed_lookups.remove(&number);
        self.host.invalidate_cache();
        self.lookup_tracked_pr(number)
    }

    pub(in crate::drive) fn superseded(
        &mut self,
        entry: &QueueEntry,
        lane_name: &str,
        report: &mut DriveReport,
    ) -> Result<Option<Superseded>, ()> {
        if harvest_kind(entry.stage, entry.workflow.spike.is_some()) != HarvestKind::Verdict {
            return Ok(None);
        }
        let (Some(number), Some(reviewed)) = (entry.pr_number, entry.head_sha.as_deref()) else {
            return Ok(Some(Superseded {
                note: "the reviewed PR was replaced or its reviewed head is not known",
                new_head: None,
            }));
        };
        match self.reread(number) {
            Ok(pr) => Ok(Superseded::find(pr, reviewed)),
            Err(err) => {
                report.actions.push(format!(
                    "{}#{}: the {} result of lane {lane_name} is kept for the next tick, because the lookup of PR #{number} failed: {err}",
                    entry.repo,
                    entry.issue,
                    entry.stage.as_str()
                ));
                Err(())
            }
        }
    }
}

pub(in crate::drive) fn drop_result(
    store: StoreAccess<'_>,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    superseded: Superseded,
    report: &mut DriveReport,
) -> Result<()> {
    let stage = entry.stage.as_str();
    let Superseded { note, new_head } = superseded;
    let at = reviewed_at(entry);
    let now = new_head.as_ref().map_or_default(|head| format!(" (now `{head}`)"));
    let data = json!({"lane": lane_name, "stage": stage, "note": note, "pr": entry.pr_number, "head_sha": entry.head_sha, "new_head_sha": new_head});
    let saved = store.with(|s| {
        s.queue_end_lane(entry, lane_name, |s, entry| {
            s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[("lane-ended", data)], actor)
        })
    })?;
    report.actions.push(if saved.is_some() {
        format!(
            "{}#{}: dropped the {stage} of lane {lane_name}{at}, because {note}{now}",
            entry.repo, entry.issue
        )
    } else {
        not_saved(entry, stage, lane_name)
    });
    Ok(())
}
