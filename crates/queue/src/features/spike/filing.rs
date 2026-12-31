use super::mask::Mask;
use super::{
    fallback_findings, promote_plan, proposed_issues, read_findings, tail_chars, LaneFindings, Planned, Proposed,
    SpikeCtx, SECRET_PART,
};
use crate::config::RepoConfig;
use crate::drive::DriveReport;
use crate::host::RepoHost;
use crate::model::{QueueEntry, SpikeState, SpikeTarget};
use crate::tracker_text::{clean_finding, is_public, without_secrets, Cleaned, Held, Origin};
use anyhow::{anyhow, Result};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) const FINDINGS: &str = "spike findings";
const NAMES_HOME: &str = "it names the spike's repo, which is not public";
const SHORT_COMMIT_CHARS: usize = 7;
const OUTPUT_MAX_CHARS: usize = 1500;

#[derive(Clone, Copy)]
pub struct Fleet<'a> {
    pub repos: Option<&'a BTreeMap<String, RepoConfig>>,
    pub open: &'a dyn Fn(&str) -> Result<Arc<dyn RepoHost>>,
}

impl Default for Fleet<'_> {
    fn default() -> Self {
        Self {
            repos: None,
            open: &|repo| Err(anyhow!("no host for `{repo}`: this drive knows one repo")),
        }
    }
}

pub(super) fn findings_action(posted: &Result<()>, held: bool, by: &str, cut_off: bool) -> String {
    match posted {
        Ok(()) if held => format!("spike findings kept off the tracker (written by {by})"),
        Ok(()) => {
            let cut = if cut_off { ", but they were cut off" } else { "" };
            format!("spike findings posted (written by {by}){cut}")
        }
        Err(e) => format!("spike findings kept, but posting them on the issue failed: {e:#}"),
    }
}

pub(super) fn drovers_part(prototype: String, left_out: &[String], problem: Option<String>) -> String {
    let images = (!left_out.is_empty()).then(|| {
        let names = left_out.join("`, `");
        format!("**Images not attached to the ask (too large or unreadable):** `{names}`")
    });
    let parts: Vec<String> = [Some(prototype), images, problem].into_iter().flatten().collect();
    parts.join("\n\n")
}

pub(super) struct Written {
    pub note: String,
    pub whole: String,
    pub by: &'static str,
    pub cut_off: bool,
}

impl Written {
    pub(super) fn by_lane(note: String, cut_off: bool) -> Self {
        Self {
            whole: note.clone(),
            note,
            by: "lane",
            cut_off,
        }
    }

    pub(super) fn by_drover(question: &str, why: &str, output: Option<&str>, home: &Home<'_>) -> Self {
        let end = output.map(|text| tail_chars(&home.own_words(text), OUTPUT_MAX_CHARS));
        Self {
            note: fallback_findings(question, why, end.as_deref()),
            whole: fallback_findings(question, why, output.map(str::trim)),
            by: "drover",
            cut_off: false,
        }
    }
}

pub(super) struct Home<'a> {
    repo: &'a str,
    cfg: &'a RepoConfig,
    issue: u64,
    branch: &'a str,
    head: Option<&'a str>,
    said: &'a str,
    mask: Mask,
}

impl Home<'_> {
    fn prototype(&self) -> String {
        let at = self.head.map_or_default(|h| format!(" (at `{h}`)"));
        format!("`{}`{at}", self.branch)
    }

    fn is_named_in(&self, text: &str) -> bool {
        let slug = &self.cfg.slug;
        let names = [
            self.repo,
            slug,
            slug.rsplit('/').next().unwrap_or_default(),
            self.branch,
        ];
        let home = RepoConfig {
            private_names: names.map(ToString::to_string).to_vec(),
            ..RepoConfig::default()
        };
        home.holds_private_name(text).unwrap_or(true) || self.head.is_some_and(|head| names_commit(text, head))
    }

    fn holds(&self, proposed: &Proposed) -> bool {
        let cleaned = clean_finding(self.cfg, &whole_text(proposed, &proposed.title));
        cleaned.map_or(true, |safe| safe.redacted)
    }

    fn may_name(&self, cfg: &RepoConfig) -> bool {
        is_public(cfg) || !is_public(self.cfg)
    }

    pub(super) fn own_words(&self, text: &str) -> String {
        self.mask.apply(&safe_part(text))
    }

    pub(super) fn checked(&self, whole: &str, note: &str) -> std::result::Result<Cleaned, Held> {
        let unmasked = RepoConfig {
            private_names: Vec::new(),
            private_names_files: Vec::new(),
            ..self.cfg.clone()
        };
        let redacted = clean_finding(&unmasked, whole)?.redacted;
        let shown = clean_finding(&unmasked, note)?;
        Ok(Cleaned {
            text: self.mask.apply(&shown.text),
            redacted: redacted || shown.redacted,
        })
    }
}

fn safe_part(text: &str) -> String {
    without_secrets(text).map_or_else(|| SECRET_PART.into(), |safe| safe.text)
}

fn names_commit(text: &str, head: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.len() >= SHORT_COMMIT_CHARS && head.starts_with(&word.to_ascii_lowercase()))
}

struct There<'a> {
    repo: &'a str,
    cfg: &'a RepoConfig,
    title: String,
    body: String,
}

struct Stays<'a> {
    repo: &'a str,
    why: &'static str,
    may_name: bool,
}

struct Placed<'a> {
    title: &'a str,
    other: Option<There<'a>>,
    unattached: Option<&'a str>,
    stays: Option<Stays<'a>>,
}

pub(super) fn named_repo(title: &str) -> Option<(&str, &str)> {
    let (name, rest) = title.split_once(':')?;
    let mark = |c: char| c == '`' || c == '*' || c.is_whitespace();
    let (name, rest) = (name.trim_matches(mark), rest.trim_start_matches(mark));
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/');
    (!name.is_empty() && name.chars().all(plain) && !rest.is_empty()).then_some((name, rest))
}

fn place<'a>(planned: &'a Planned, home: &Home<'_>, fleet: Fleet<'a>) -> Placed<'a> {
    let here = |title| Placed {
        title,
        other: None,
        unattached: None,
        stays: None,
    };
    let title = planned.proposed().title.as_str();
    let named = match planned {
        Planned::Adr(_) => None,
        Planned::Lane(_) => named_repo(title),
    };
    let Some((name, rest)) = named else {
        return here(title);
    };
    let is = |repo: &str, cfg: &RepoConfig| name.eq_ignore_ascii_case(repo) || name.eq_ignore_ascii_case(&cfg.slug);
    if is(home.repo, home.cfg) {
        return here(rest);
    }
    let other = fleet
        .repos
        .and_then(|repos| repos.iter().find(|(repo, cfg)| is(repo, cfg)));
    let Some((repo, cfg)) = other else {
        return Placed {
            unattached: Some(name),
            ..here(title)
        };
    };
    match for_other_repo(planned.proposed(), rest, home, (repo, cfg), fleet) {
        Ok((title, body)) => Placed {
            other: Some(There { repo, cfg, title, body }),
            ..here(rest)
        },
        Err(why) => Placed {
            stays: Some(Stays {
                repo,
                why,
                may_name: home.may_name(cfg),
            }),
            ..here(title)
        },
    }
}

fn whole_text(proposed: &Proposed, title: &str) -> String {
    [title, &proposed.spec, proposed.group.as_deref().unwrap_or_default()]
        .join("\n\n")
        .trim_end()
        .to_string()
}

fn for_other_repo(
    proposed: &Proposed,
    title: &str,
    home: &Home<'_>,
    (repo, cfg): (&str, &RepoConfig),
    fleet: Fleet<'_>,
) -> std::result::Result<(String, String), &'static str> {
    let both = RepoConfig {
        private_names: [home.cfg.private_names.as_slice(), &cfg.private_names].concat(),
        private_names_files: [home.cfg.private_names_files.as_slice(), &cfg.private_names_files].concat(),
        ..cfg.clone()
    };
    let safe = clean_finding(&both, &whole_text(proposed, title)).map_err(Held::why)?;
    if safe.redacted {
        return Err(Held::Secret.why());
    }
    if is_public(cfg) && !is_public(home.cfg) && home.is_named_in(&safe.text) {
        return Err(NAMES_HOME);
    }
    let seed = (!is_public(cfg)).then(|| {
        (
            format!("{}#{}", home.repo, home.issue),
            format!("{} in {}", home.prototype(), home.repo),
        )
    });
    let body = promoted_body(proposed, seed.as_ref(), &cfg.integration);
    let there = Mask::new((repo, cfg), fleet, home.said).map_err(|_| Held::Names.why())?;
    let clean = |text: &str| match both.scrub_outgoing(text) {
        Ok(safe) => Ok(there.apply(&safe)),
        Err(_) => Err(Held::Names.why()),
    };
    Ok((clean(title)?, clean(&body)?))
}

#[must_use]
pub(super) fn promoted_body(proposed: &Proposed, seed: Option<&(String, String)>, integration: &str) -> String {
    let spec = match proposed.spec.trim() {
        "" => "See the spike's findings note.",
        spec => spec,
    };
    let group = proposed
        .group
        .as_ref()
        .map_or_default(|g| format!("\n\nListed under \"{g}\" in the spike's findings."));
    let Some((spike, prototype)) = seed else {
        return format!("{spec}{group}\n\nSeeded by a spike in another repo. Start fresh from `{integration}`.");
    };
    format!(
        "{spec}{group}\n\nSeeded by spike {spike}. The prototype branch {prototype} is for reference only: start \
fresh from `{integration}`; the spike's code is never merged."
    )
}

#[derive(Default)]
struct Filed<'a> {
    issues: Vec<String>,
    unattached: Vec<(String, &'a str)>,
    stayed: Vec<(String, Stays<'a>)>,
}

fn promoted_comment(filed: &Filed<'_>, branch: &str) -> String {
    let mut comment = String::from("**Spike promoted.**");
    if filed.issues.is_empty() {
        comment.push_str(" The findings proposed no issues, so none were filed.");
    } else {
        comment.push_str(&format!(
            " Filed fresh, not queued (queue the ones you want): {}.",
            filed.issues.join(", ")
        ));
    }
    if !filed.unattached.is_empty() {
        comment.push_str("\n\nFiled here, because the name in front is not a repo attached to drover:");
        for (issue, name) in &filed.unattached {
            comment.push_str(&format!("\n- {issue} (`{name}`)"));
        }
    }
    if !filed.stayed.is_empty() {
        comment.push_str("\n\nFiled here and not in the repo it names:");
        for (issue, Stays { repo, why, may_name }) in &filed.stayed {
            let name = if *may_name {
                format!(" (`{repo}`)")
            } else {
                String::new()
            };
            comment.push_str(&format!("\n- {issue}{name}: {why}"));
        }
    }
    comment.push_str(&format!(
        "\n\n`{branch}` is kept for reference only; it is never merged, and `drover clean` prunes it after `wip_days`."
    ));
    comment
}

fn target(planned: &Planned, home: &Home<'_>, fleet: Fleet<'_>) -> SpikeTarget {
    let placed = place(planned, home, fleet);
    let (repo, cfg, shown) = match (placed.other, placed.stays) {
        (Some(there), _) => {
            let public = if is_public(there.cfg) { " (public tracker)" } else { "" };
            let what = if home.holds(planned.proposed()) {
                "one issue, which this repo's tracker does not get".into()
            } else {
                there.title
            };
            let shown = format!("- `{}`{public}: {what}", there.repo);
            (there.repo, there.cfg, Some(shown))
        }
        (None, stays) => {
            let shown = stays.map(|Stays { repo, why, .. }| {
                format!("- One issue for `{repo}` would be filed in this repo instead: {why}.")
            });
            (home.repo, home.cfg, shown)
        }
    };
    SpikeTarget {
        repo: repo.into(),
        slug: cfg.slug.clone(),
        public: is_public(cfg),
        shown,
    }
}

pub(super) fn targets_part(spike: &SpikeState) -> Option<String> {
    let list: Vec<&str> = spike.targets.iter().filter_map(|t| t.shown.as_deref()).collect();
    let list = match list.is_empty() {
        true if spike.moved => "All proposed issues would be filed in this repo.".into(),
        true => return None,
        false => format!("**Proposed for other repos:**\n{}", list.join("\n")),
    };
    let again = "**Where the proposed issues go is not what an earlier ask said, so Drover did not file them there.** \
                 Please answer again.\n\n";
    Some(format!("{}{list}", if spike.moved { again } else { "" }))
}

fn spike_title(entry: &QueueEntry) -> String {
    entry.title.clone().unwrap_or_else(|| format!("spike #{}", entry.issue))
}

impl SpikeCtx<'_, '_> {
    pub(super) fn home<'a>(
        &'a self,
        issue: u64,
        branch: &'a str,
        head: Option<&'a str>,
        said: &'a str,
    ) -> Result<Home<'a>> {
        Ok(Home {
            mask: Mask::new((self.lane.repo_name, self.lane.cfg), self.fleet, said)?,
            repo: self.lane.repo_name,
            cfg: self.lane.cfg,
            issue,
            branch,
            head,
            said,
        })
    }

    pub(crate) fn names_are_known(&self, entry: &QueueEntry) -> Result<()> {
        if entry.workflow.spike.is_some() {
            Mask::new((self.lane.repo_name, self.lane.cfg), self.fleet, "")?;
        }
        self.lane.cfg.all_private_names().map(drop)
    }

    pub(super) fn findings_of(&self, entry: &QueueEntry, lane: &str) -> Result<Option<LaneFindings>> {
        self.names_are_known(entry)?;
        Ok(read_findings(self.lane.lanes, lane).ok())
    }

    pub(super) fn targets(&self, entry: &QueueEntry, home: Home<'_>, note: &str) -> Vec<SpikeTarget> {
        let home = Home { said: note, ..home };
        let plan = promote_plan(note, &spike_title(entry));
        plan.iter().map(|planned| target(planned, &home, self.fleet)).collect()
    }

    pub(super) fn without_secrets_or_names(&self, text: &str) -> String {
        self.lane.cfg.scrub(&safe_part(text))
    }

    pub(super) fn said(&self, spike: &SpikeState) -> Result<String> {
        let whole = match spike.kept {
            Some(id) => self.lane.store.with(|s| s.held_text(id))?,
            None => None,
        };
        Ok(whole.or_else(|| spike.findings.clone()).unwrap_or_default())
    }

    pub(super) fn kept_for_promote(&self, issue: u64, whole: &str, kept: Option<i64>) -> Result<Option<i64>> {
        let (repo, cfg, store) = (self.lane.repo_name, self.lane.cfg, self.lane.store);
        if kept.is_some() || proposed_issues(whole).is_empty() || cfg.scrub(whole) == whole {
            return Ok(kept);
        }
        let (id, _) = store.with(|s| s.hold_text(repo, Some(issue), FINDINGS, whole))?;
        Ok(Some(id))
    }

    fn ask_again(&self, entry: &mut QueueEntry, targets: Vec<SpikeTarget>, report: &mut DriveReport) -> Result<()> {
        if let Some(sp) = entry.workflow.spike.as_mut() {
            sp.decision = None;
            sp.moved = true;
            sp.targets = targets;
        }
        entry.waiting = None;
        self.save(entry)?;
        report.actions.push(format!(
            "{}#{}: spike not promoted, because its issues would go to other repos than the ask said",
            self.lane.repo_name, entry.issue
        ));
        Ok(())
    }

    fn targets_now(&self, spike: &SpikeState, plan: &[Planned], home: &Home<'_>, done: usize) -> Vec<SpikeTarget> {
        let filed = spike.targets.iter().take(done).cloned();
        let rest = plan
            .iter()
            .skip(filed.len())
            .map(|planned| target(planned, home, self.fleet));
        filed.chain(rest).collect()
    }

    fn filed<'a>(
        &'a self,
        plan: &'a [Planned],
        targets: &[SpikeTarget],
        home: &Home<'_>,
        (here, elsewhere): (&[u64], &[String]),
    ) -> Filed<'a> {
        let (mut own, mut others) = (here.iter(), elsewhere.iter());
        let mut filed = Filed::default();
        for (planned, target) in plan.iter().zip(targets) {
            let is_here = target.repo == home.repo;
            let issue = if is_here {
                own.next().map(|n| format!("#{n}"))
            } else {
                others.next().cloned()
            };
            let Some(issue) = issue else {
                continue;
            };
            let placed = place(planned, home, self.fleet);
            if is_here && !home.holds(planned.proposed()) {
                let unattached = placed.unattached.map(|name| (issue.clone(), name));
                filed.unattached.extend(unattached);
            }
            if is_here {
                filed.stayed.extend(placed.stays.map(|stays| (issue.clone(), stays)));
            }
            let is_secret = !is_here && is_public(home.cfg) && !target.public;
            filed
                .issues
                .push(if is_secret { "one in another repo".into() } else { issue });
        }
        filed
    }

    pub(crate) fn promote(&self, entry: &mut QueueEntry, report: &mut DriveReport) -> Result<()> {
        let Some(spike) = entry.workflow.spike.clone() else {
            return Ok(());
        };
        let repo = self.lane.repo_name;
        let said = self.said(&spike)?;
        let plan = promote_plan(&said, &spike_title(entry));
        let home = self.home(entry.issue, &spike.branch, spike.head.as_deref(), &said)?;
        let done = spike.filed.len().saturating_add(spike.filed_elsewhere.len());
        let targets = self.targets_now(&spike, &plan, &home, done);
        let is_approved = if spike.targets.is_empty() {
            targets.iter().all(|t| t.shown.is_none())
        } else {
            spike.targets == targets
        };
        if !is_approved {
            return self.ask_again(entry, targets, report);
        }
        for (at, planned) in plan.iter().enumerate().skip(done) {
            if let Err(e) = self.file(entry, planned, &home) {
                let nth = at.saturating_add(1);
                entry.waiting = Some(format!(
                    "promote: filing proposed issue {nth} failed, retrying next tick: {e:#}"
                ));
                self.save(entry)?;
                report
                    .actions
                    .push(format!("{repo}#{}: spike promote paused: {e:#}", entry.issue));
                return Ok(());
            }
        }
        let SpikeState {
            filed: here,
            filed_elsewhere: elsewhere,
            ..
        } = entry.workflow.spike.clone().unwrap_or_default();
        let filed = self.filed(&plan, &targets, &home, (&here, &elsewhere));
        let comment = home.own_words(&promoted_comment(&filed, &spike.branch));
        drop(self.host.comment_issue(entry.issue, &comment));
        self.close(entry, "spike promoted", report)?;
        self.event(
            entry.issue,
            "spike-promoted",
            &json!({"filed": here, "filed_elsewhere": elsewhere, "branch": spike.branch}),
        )?;
        report.actions.push(format!(
            "{repo}#{}: spike promoted, filed {} issue(s)",
            entry.issue,
            filed.issues.len()
        ));
        Ok(())
    }

    fn for_this_repo(&self, planned: &Planned, title: &str, home: &Home<'_>) -> Result<(String, String)> {
        let proposed = planned.proposed();
        let text = whole_text(proposed, title);
        let origin = Origin {
            repo: home.repo,
            issue: Some(home.issue),
            what: "proposed issue",
            actor: self.actor,
        };
        let posted = origin.post(self.lane.store, &text, clean_finding(home.cfg, &text))?;
        let seed = Some((format!("#{}", home.issue), home.prototype()));
        let (title, body) = if posted.kept.is_none() {
            let body = promoted_body(proposed, seed.as_ref(), &home.cfg.integration);
            (title.to_string(), body)
        } else {
            let part = Proposed {
                title: format!("Proposed issue from spike #{}", home.issue),
                spec: posted.text,
                group: None,
            };
            let body = promoted_body(&part, seed.as_ref(), &home.cfg.integration);
            (part.title, body)
        };
        Ok((home.own_words(&title), home.own_words(&body)))
    }

    fn file(&self, entry: &mut QueueEntry, planned: &Planned, home: &Home<'_>) -> Result<()> {
        let labels = planned.labels();
        let placed = place(planned, home, self.fleet);
        let filed = if let Some(there) = placed.other {
            let host = (self.fleet.open)(there.repo)?;
            let issue = host.create_issue(&there.title, &there.body, &labels)?;
            Err(format!("{}#{}", there.repo, issue.number))
        } else {
            let (title, body) = self.for_this_repo(planned, placed.title, home)?;
            Ok(self.host.create_issue(&title, &body, &labels)?.number)
        };
        if let Some(sp) = entry.workflow.spike.as_mut() {
            match filed {
                Ok(number) => sp.filed.push(number),
                Err(elsewhere) => sp.filed_elsewhere.push(elsewhere),
            }
        }
        self.save(entry)
    }
}
