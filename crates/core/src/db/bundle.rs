use super::Store;
use crate::model::events::{BUNDLE_CLOSED_EVENT, BUNDLE_FILED_EVENT, BUNDLE_IN_EVENT, BUNDLE_RETURNED_EVENT};
use crate::model::{BundleLink, BundledIssue, HostIssue, IssueStage, QueueEntry, WorkflowState, PARK_OPTION};
use crate::records::bundle::{busy, started, waits_on_itself, waits_through, Member};
use anyhow::{bail, Result};
use rusqlite::{params, OptionalExtension};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS bundle_issues (
        seq INTEGER PRIMARY KEY,
        repo TEXT NOT NULL,
        bundle INTEGER NOT NULL,
        issue INTEGER NOT NULL,
        state TEXT NOT NULL CHECK (state IN ('in', 'returned', 'closed')),
        data TEXT NOT NULL,
        UNIQUE (repo, bundle, issue)
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_bundle_issues_in ON bundle_issues (repo, issue) WHERE state = 'in';";

pub(crate) struct NewBundle<'a> {
    pub(crate) repo: &'a str,
    pub(crate) filed: &'a HostIssue,
    pub(crate) issues: &'a [HostIssue],
    pub(crate) keep_open: bool,
    pub(crate) undo: &'a str,
    pub(crate) actor: &'a str,
}

pub(crate) struct TakeOut<'a> {
    pub(crate) repo: &'a str,
    pub(crate) bundle: u64,
    pub(crate) issues: &'a [u64],
    pub(crate) seen: Option<&'a QueueEntry>,
    pub(crate) open_prs: &'a [u64],
    pub(crate) by_builder: bool,
    pub(crate) why: &'a str,
    pub(crate) actor: &'a str,
}

fn pr_of(entry: &QueueEntry) -> (Option<u64>, Option<&str>) {
    (entry.pr_number, entry.head_sha.as_deref())
}

fn owner_notes(entries: &[&QueueEntry]) -> WorkflowState {
    let key = crate::model::notes::OWNER_NOTES_KEY;
    let lines: Vec<String> = entries
        .iter()
        .filter_map(|e| e.workflow.notes.get(key).map(|notes| (e.issue, notes)))
        .flat_map(|(n, notes)| notes.lines().map(move |l| format!("{l} (from #{n})")))
        .collect();
    let mut workflow = WorkflowState::default();
    if !lines.is_empty() {
        workflow.notes.insert(key.to_string(), lines.join("\n"));
    }
    workflow
}

impl Store {
    fn bundle_rows(&self, repo: &str, bundle: Option<u64>) -> Result<Vec<Member>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT data FROM bundle_issues
             WHERE repo = ?1 AND state = 'in' AND (?2 IS NULL OR bundle = ?2) ORDER BY seq",
        )?;
        let bundle = bundle.map(i64::try_from).transpose()?;
        let rows = stmt.query_map(params![repo, bundle], |r| r.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(crate) fn bundles_open(&self, repo: &str) -> Result<Vec<Member>> {
        self.bundle_rows(repo, None)
    }

    pub(crate) fn bundle_members(&self, repo: &str, bundle: u64) -> Result<Vec<Member>> {
        self.bundle_rows(repo, Some(bundle))
    }

    pub(crate) fn bundle_holding(&self, repo: &str, issue: u64) -> Result<Option<u64>> {
        let bundle: Option<i64> = self
            .conn
            .prepare_cached("SELECT bundle FROM bundle_issues WHERE repo = ?1 AND issue = ?2 AND state = 'in'")?
            .query_row(params![repo, i64::try_from(issue)?], |r| r.get(0))
            .optional()?;
        Ok(bundle.map(u64::try_from).transpose()?)
    }

    pub(crate) fn bundled_before(&self, repo: &str, issue: u64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM bundle_issues WHERE repo = ?1 AND (issue = ?2 OR bundle = ?2))",
            params![repo, i64::try_from(issue)?],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn bundle_done(&self, repo: &str) -> Result<HashSet<u64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT issue FROM (SELECT issue, state, MAX(seq) FROM bundle_issues WHERE repo = ?1 GROUP BY issue)
             WHERE state = 'closed' AND issue NOT IN (SELECT issue FROM queue_items WHERE repo = ?1)",
        )?;
        let rows = stmt.query_map(params![repo], |r| r.get::<_, u64>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn bundle_blockers(&self, repo: &str, issue: u64, blockers: &[u64]) -> Result<Vec<u64>> {
        let mut out = blockers.to_vec();
        let open = self.bundles_open(repo)?;
        let known: BTreeSet<u64> = open
            .iter()
            .filter(|m| m.waiters.contains(&issue))
            .map(|m| m.bundle)
            .collect();
        for mut m in open {
            let named = blockers.contains(&m.issue);
            if m.bundle == issue {
                if named {
                    bail!(
                        "{repo}#{issue} is a bundle and #{} is in it, so it can't wait on it",
                        m.issue
                    );
                }
                continue;
            }
            let waited = m.waiters.contains(&issue);
            let waits = named || (blockers.contains(&m.bundle) && (waited || !known.contains(&m.bundle)));
            if named {
                out.retain(|b| *b != m.issue);
                out.push(m.bundle);
            }
            if waits != waited {
                m.waiters.retain(|w| *w != issue);
                if waits {
                    m.waiters.push(issue);
                }
                self.conn.execute(
                    "UPDATE bundle_issues SET data = ?4 WHERE repo = ?1 AND bundle = ?2 AND issue = ?3",
                    params![
                        repo,
                        i64::try_from(m.bundle)?,
                        i64::try_from(m.issue)?,
                        serde_json::to_string(&m)?
                    ],
                )?;
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    fn bundle_real_blockers(&self, repo: &str, issue: u64, blockers: &[u64]) -> Result<Vec<u64>> {
        let mut open = self.bundles_open(repo)?;
        open.retain(|m| m.waiters.contains(&issue) && blockers.contains(&m.bundle));
        let mut real = blockers.to_vec();
        real.retain(|b| !open.iter().any(|m| m.bundle == *b));
        real.extend(open.iter().map(|m| m.issue));
        real.sort_unstable();
        real.dedup();
        Ok(real)
    }

    pub(super) fn ensure_no_bundle_loop(&self, repo: &str, issue: u64) -> Result<()> {
        let bundles: BTreeSet<u64> = self.bundles_open(repo)?.iter().map(|m| m.bundle).collect();
        if bundles.is_empty() {
            return Ok(());
        }
        match waits_through(&self.queue_list(Some(repo), false)?, issue, &bundles) {
            Some(bundle) => bail!(
                "{repo}#{issue} would wait on itself through bundle #{bundle}, so neither would ever start: `drover triage unbundle {repo} {bundle}` undoes the bundle first"
            ),
            None => Ok(()),
        }
    }

    pub(super) fn ensure_not_bundled(&self, repo: &str, issue: u64) -> Result<()> {
        match self.bundle_holding(repo, issue)? {
            Some(bundle) => bail!(
                "{repo}#{issue} is in bundle #{bundle}: `drover triage unbundle {repo} {bundle} {issue}` takes it out first"
            ),
            None => Ok(()),
        }
    }

    pub(crate) fn bundle_links(&self, repo: Option<&str>) -> Result<BTreeMap<(String, u64), BundleLink>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, bundle, issue, state = 'in', json_extract(data, '$.title') FROM bundle_issues
             WHERE state != 'returned' AND (?1 IS NULL OR repo = ?1) ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![repo], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut links = BTreeMap::new();
        for row in rows {
            let (repo, bundle, issue, open, title) = row?;
            links.insert((repo.clone(), issue), BundleLink::In { bundle, open });
            let of = links
                .entry((repo, bundle))
                .or_insert_with(|| BundleLink::Of { issues: Vec::new() });
            if let BundleLink::Of { issues } = of {
                issues.push(BundledIssue { issue, title, open });
            }
        }
        Ok(links)
    }

    pub(crate) fn show_bundles<'e>(
        &self,
        repo: Option<&str>,
        entries: impl IntoIterator<Item = &'e mut QueueEntry>,
    ) -> Result<()> {
        let links = self.bundle_links(repo)?;
        if links.is_empty() {
            return Ok(());
        }
        for entry in entries {
            entry.bundle = links.get(&(entry.repo.clone(), entry.issue)).cloned();
        }
        Ok(())
    }

    pub(crate) fn bundle_form(&self, new: &NewBundle<'_>) -> Result<Vec<u64>> {
        let (repo, bundle, actor) = (new.repo, new.filed.number, new.actor);
        let numbers: Vec<u64> = new.issues.iter().map(|i| i.number).collect();
        self.in_immediate_tx(|s| {
            let queue = s.queue_list(Some(repo), false)?;
            let members = s.bundle_recheck(new, &queue, &numbers)?;
            if let Some(through) = waits_on_itself(&queue, &numbers) {
                bail!("the bundle would wait on itself through {repo}#{through}, which waits on one of its issues");
            }
            for m in &members {
                s.conn.execute(
                    "INSERT INTO bundle_issues (repo, bundle, issue, state, data) VALUES (?1, ?2, ?3, 'in', ?4)",
                    params![
                        repo,
                        i64::try_from(bundle)?,
                        i64::try_from(m.issue)?,
                        serde_json::to_string(m)?
                    ],
                )?;
                s.append_event(repo, Some(m.issue), BUNDLE_IN_EVENT, actor, &json!({"bundle": bundle}))?;
            }
            let queued = s.bundle_take_place(new, &members)?;
            s.bundle_take_waiters(repo, bundle, &queue, &numbers, actor)?;
            s.append_event(
                repo,
                Some(bundle),
                BUNDLE_FILED_EVENT,
                actor,
                &json!({"issues": numbers, "keep_open": new.keep_open, "dequeued": queued, "undo": new.undo}),
            )?;
            Ok(queued)
        })
    }

    fn bundle_recheck(&self, new: &NewBundle<'_>, queue: &[QueueEntry], numbers: &[u64]) -> Result<Vec<Member>> {
        let repo = new.repo;
        let mut members = Vec::new();
        for hi in new.issues {
            let n = hi.number;
            self.ensure_not_bundled(repo, n)?;
            if self.has_open_ask(repo, n)? {
                bail!("{repo}#{n} waits on an open ask");
            }
            let mut entry = self.queue_get(repo, n)?;
            if let Some(why) = entry.as_ref().and_then(started) {
                bail!("{repo}#{n} {why}");
            }
            if let Some(e) = &mut entry {
                e.blocked_by = self.bundle_real_blockers(repo, n, &e.blocked_by)?;
            }
            members.push(Member {
                bundle: new.filed.number,
                issue: n,
                title: hi.title.clone(),
                keep_open: new.keep_open,
                waiters: queue
                    .iter()
                    .filter(|e| !numbers.contains(&e.issue) && e.blocked_by.contains(&n))
                    .map(|e| e.issue)
                    .collect(),
                entry,
            });
        }
        Ok(members)
    }

    fn bundle_take_waiters(
        &self,
        repo: &str,
        bundle: u64,
        queue: &[QueueEntry],
        numbers: &[u64],
        actor: &str,
    ) -> Result<()> {
        for e in queue {
            if numbers.contains(&e.issue) || !e.blocked_by.iter().any(|b| numbers.contains(b)) {
                continue;
            }
            let mut blockers = e.blocked_by.clone();
            blockers.retain(|b| !numbers.contains(b));
            blockers.push(bundle);
            self.queue_write_blockers(repo, e.issue, &blockers, actor)?;
        }
        Ok(())
    }

    fn bundle_take_place(&self, new: &NewBundle<'_>, members: &[Member]) -> Result<Vec<u64>> {
        let (repo, filed, actor) = (new.repo, new.filed, new.actor);
        let mut entries: Vec<&QueueEntry> = members.iter().filter_map(|m| m.entry.as_ref()).collect();
        entries.sort_by_key(|e| (e.position, e.issue));
        let Some(first) = entries.first() else {
            return Ok(Vec::new());
        };
        let mut blocked_by: Vec<u64> = entries.iter().flat_map(|e| e.blocked_by.iter().copied()).collect();
        blocked_by.retain(|b| !members.iter().any(|m| m.issue == *b));
        let mut place = (*first).clone();
        place.issue = filed.number;
        place.title = Some(filed.title.clone());
        place.issue_url = Some(filed.url.clone());
        place.waiting = None;
        place.workflow = owner_notes(&entries);
        place.updated_at = Self::now_ts();
        let queued: Vec<u64> = entries.iter().map(|e| e.issue).collect();
        for n in &queued {
            self.queue_remove(repo, *n, actor)?;
        }
        place.blocked_by = self.bundle_blockers(repo, filed.number, &blocked_by)?;
        self.queue_upsert(&place)?;
        self.append_event(
            repo,
            Some(filed.number),
            "queued",
            actor,
            &json!({"position": place.position, "title": filed.title, "labels": filed.labels, "bundle": true}),
        )?;
        Ok(queued)
    }

    fn bundle_leave(&self, repo: &str, bundle: u64, issues: &[u64], state: &str) -> Result<Vec<Member>> {
        let mut leaving = self.bundle_members(repo, bundle)?;
        leaving.retain(|m| issues.contains(&m.issue));
        for m in &leaving {
            self.conn.execute(
                "UPDATE bundle_issues SET state = ?4 WHERE repo = ?1 AND bundle = ?2 AND issue = ?3",
                params![repo, i64::try_from(bundle)?, i64::try_from(m.issue)?, state],
            )?;
        }
        Ok(leaving)
    }

    fn bundle_not_landing(&self, entry: &QueueEntry, seen: Option<&QueueEntry>, merging: bool) -> Result<()> {
        let (repo, bundle) = (&entry.repo, entry.issue);
        if entry.stage == IssueStage::Merged || merging || self.batches(repo)?.iter().any(|b| b.lands(bundle)) {
            bail!("the PR of {repo}#{bundle} is being merged, so nothing can leave the bundle now");
        }
        if seen.map(pr_of) != Some(pr_of(entry)) {
            bail!("the PR of {repo}#{bundle} changed just now: run this again");
        }
        Ok(())
    }

    pub(crate) fn bundle_take_out(&self, out: &TakeOut<'_>) -> Result<Vec<u64>> {
        let (repo, bundle) = (out.repo, out.bundle);
        self.in_immediate_tx(|s| {
            if let Some(mut entry) = s.queue_get(repo, bundle)? {
                s.bundle_not_landing(&entry, out.seen, entry.workflow.pending_merge.is_some())?;
                if !out.open_prs.is_empty() || !entry.stage.is_terminal() && started(&entry).is_some() {
                    if !out.by_builder {
                        entry.workflow.take_out(out.issues, out.why);
                    }
                    entry.last_verdict = None;
                    entry.workflow.verify = None;
                    entry.updated_at = Self::now_ts();
                    s.queue_upsert(&entry)?;
                }
            }
            s.bundle_return(repo, bundle, out.issues, out.why, out.actor)
        })
    }

    pub(crate) fn bundle_settle_closed(
        &self,
        repo: &str,
        bundle: u64,
        closed: &[u64],
        open: &[u64],
        why: &str,
        actor: &str,
    ) -> Result<()> {
        self.in_immediate_tx(|s| {
            for m in s.bundle_leave(repo, bundle, closed, "closed")? {
                s.append_event(
                    repo,
                    Some(m.issue),
                    BUNDLE_RETURNED_EVENT,
                    actor,
                    &json!({"bundle": bundle, "why": why, "requeued": false}),
                )?;
            }
            s.bundle_return(repo, bundle, open, why, actor).map(drop)
        })
    }

    pub(crate) fn bundle_return(
        &self,
        repo: &str,
        bundle: u64,
        issues: &[u64],
        why: &str,
        actor: &str,
    ) -> Result<Vec<u64>> {
        self.in_immediate_tx(|s| {
            let leaving = s.bundle_leave(repo, bundle, issues, "returned")?;
            let rest = s.bundle_members(repo, bundle)?;
            for m in &leaving {
                if let Some(entry) = &m.entry {
                    s.bundle_requeue(entry)?;
                }
                s.append_event(
                    repo,
                    Some(m.issue),
                    BUNDLE_RETURNED_EVENT,
                    actor,
                    &json!({"bundle": bundle, "why": why, "requeued": m.entry.is_some()}),
                )?;
            }
            s.bundle_drop_blockers(repo, bundle, &leaving, &rest, actor)?;
            s.bundle_give_back_waiters(repo, bundle, &leaving, &rest, actor)?;
            Ok(leaving.iter().map(|m| m.issue).collect())
        })
    }

    fn bundle_requeue(&self, was: &QueueEntry) -> Result<()> {
        let mut entry = was.clone();
        entry.blocked_by = self.bundle_blockers(&was.repo, was.issue, &was.blocked_by)?;
        entry.waiting = None;
        entry.updated_at = Self::now_ts();
        self.queue_upsert(&entry)
    }

    fn bundle_drop_blockers(
        &self,
        repo: &str,
        bundle: u64,
        leaving: &[Member],
        rest: &[Member],
        actor: &str,
    ) -> Result<()> {
        let Some(held) = self.queue_get(repo, bundle)?.filter(|e| !e.stage.is_terminal()) else {
            return Ok(());
        };
        let blocks = |members: &[Member], b: u64| {
            members
                .iter()
                .filter_map(|m| m.entry.as_ref())
                .any(|e| e.blocked_by.contains(&b))
        };
        let all = self.bundle_real_blockers(repo, bundle, &held.blocked_by)?;
        let mut left = all.clone();
        left.retain(|b| !blocks(leaving, *b) || blocks(rest, *b));
        if left != all {
            self.queue_write_blockers(repo, bundle, &left, actor)?;
        }
        Ok(())
    }

    fn bundle_give_back_waiters(
        &self,
        repo: &str,
        bundle: u64,
        leaving: &[Member],
        rest: &[Member],
        actor: &str,
    ) -> Result<()> {
        let waiters: BTreeSet<u64> = leaving.iter().flat_map(|m| m.waiters.iter().copied()).collect();
        for waiter in waiters {
            let Some(e) = self
                .queue_get(repo, waiter)?
                .filter(|e| !e.stage.is_terminal() && e.blocked_by.contains(&bundle))
            else {
                continue;
            };
            let mut blockers = e.blocked_by;
            if !rest.iter().any(|m| m.waiters.contains(&waiter)) {
                blockers.retain(|b| *b != bundle);
            }
            blockers.extend(leaving.iter().filter(|m| m.waiters.contains(&waiter)).map(|m| m.issue));
            self.queue_write_blockers(repo, waiter, &blockers, actor)?;
        }
        Ok(())
    }

    pub(crate) fn bundle_dissolve(&self, undo: &TakeOut<'_>) -> Result<Vec<u64>> {
        let (repo, bundle, actor) = (undo.repo, undo.bundle, undo.actor);
        self.in_immediate_tx(|s| {
            if let Some(entry) = s.queue_get(repo, bundle)? {
                let merging = entry.workflow.pending_merge.is_some() && !undo.open_prs.is_empty();
                s.bundle_not_landing(&entry, undo.seen, merging)?;
                if let Some(why) = busy(&entry) {
                    bail!("{repo}#{bundle} {why}");
                }
            }
            let all: Vec<u64> = s.bundle_members(repo, bundle)?.iter().map(|m| m.issue).collect();
            let returned = s.bundle_return(repo, bundle, &all, undo.why, actor)?;
            s.bundle_decline(repo, &returned, undo.open_prs)?;
            for e in s.queue_list(Some(repo), false)? {
                if e.blocked_by.contains(&bundle) {
                    let left: Vec<u64> = e.blocked_by.iter().copied().filter(|b| *b != bundle).collect();
                    s.queue_write_blockers(repo, e.issue, &left, actor)?;
                }
            }
            s.queue_remove(repo, bundle, actor)?;
            s.bundle_answer_asks(repo, bundle, actor)?;
            Ok(returned)
        })
    }

    pub(crate) fn bundle_decline(&self, repo: &str, issues: &[u64], prs: &[u64]) -> Result<()> {
        if prs.is_empty() {
            return Ok(());
        }
        for n in issues {
            if let Some(mut entry) = self.queue_get(repo, *n)? {
                let declined = &mut entry.workflow.declined_prs;
                declined.extend(prs);
                declined.sort_unstable();
                declined.dedup();
                self.queue_upsert(&entry)?;
            }
        }
        Ok(())
    }

    fn bundle_answer_asks(&self, repo: &str, bundle: u64, actor: &str) -> Result<()> {
        for ask in self.list_asks(Some(repo), true)? {
            if ask.issue == Some(bundle) {
                self.answer_ask(&ask.id, PARK_OPTION, actor)?;
            }
        }
        Ok(())
    }

    pub(crate) fn bundle_end(&self, seen: &QueueEntry, actor: &str) -> Result<bool> {
        let (repo, bundle) = (&seen.repo, seen.issue);
        self.in_immediate_tx(|s| {
            let Some(mut entry) = s.queue_get(repo, bundle)? else {
                return Ok(false);
            };
            if entry.stage != seen.stage || pr_of(&entry) != pr_of(seen) || busy(&entry).is_some() {
                return Ok(false);
            }
            entry.stage = IssueStage::Closed;
            entry.waiting = Some("issue closed on the host".into());
            entry.updated_at = Self::now_ts();
            s.queue_upsert(&entry)?;
            s.bundle_answer_asks(repo, bundle, actor)?;
            Ok(true)
        })
    }

    pub(crate) fn bundle_wait(&self, repo: &str, bundle: u64, why: &str) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let Some(mut entry) = s.queue_get(repo, bundle)? else {
                return Ok(false);
            };
            if entry.waiting.as_deref() == Some(why) {
                return Ok(false);
            }
            entry.waiting = Some(why.to_string());
            s.queue_upsert(&entry)?;
            Ok(true)
        })
    }

    pub(crate) fn bundle_close(
        &self,
        repo: &str,
        bundle: u64,
        done: &HostIssue,
        pr: u64,
        was_open: bool,
        actor: &str,
    ) -> Result<()> {
        self.in_immediate_tx(|s| {
            if !s.bundle_leave(repo, bundle, &[done.number], "closed")?.is_empty() {
                s.append_event(
                    repo,
                    Some(done.number),
                    BUNDLE_CLOSED_EVENT,
                    actor,
                    &json!({"bundle": bundle, "pr": pr, "closed": was_open, "labels": done.labels}),
                )?;
            }
            Ok(())
        })
    }
}
