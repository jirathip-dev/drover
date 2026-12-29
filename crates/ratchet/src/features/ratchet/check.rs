use super::invariants::LawListChange;
use super::link;
use super::recipe::{Guard, Metric, Resolved};
use super::share::RATCHET_JOBS;
use super::store::{self, LawApproval, RowAt};
use super::verdict::{judge, Refusal};
#[cfg(any(test, feature = "test-support"))]
use crate::db::Store;
use crate::db::StoreAccess;
use crate::model::{notes::short_digest, AloneCode, ChecksAlone};
use crate::process::unless_stopped;
use anyhow::Result;
use std::cell::Cell;

/// A PR's base and head trees: what the part measures with. Tests use a fake.
pub trait Lab {
    fn base_sha(&mut self) -> Result<String>;
    fn host(&self) -> String;
    fn resolve(&mut self, job: &str) -> Result<Resolved>;
    fn changed_files(&mut self) -> Result<Vec<String>>;
    fn ab(&mut self, metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)>;
    fn hold_lease(&mut self, _lease: std::fs::File) {}
    fn finish_by(&mut self, _end: std::time::Instant) {}
    fn stop_when(&mut self, _stop: crate::process::Stop) {}
    fn compare_with(&mut self, _base: &str) -> Result<()> {
        anyhow::bail!("a fixed base is not supported on this lab")
    }
    fn law_list_change(&mut self) -> Result<Option<LawListChange>> {
        Ok(None)
    }
}

pub struct Pr<'a> {
    pub repo: &'a str,
    pub issue: u64,
    pub head_sha: &'a str,
    pub body: &'a str,
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// Whether the part applied to this PR at all.
    pub ran: bool,
    pub rows: Vec<RowAt>,
    pub refusals: Vec<Refusal>,
    /// Measurements that failed: they fail the part too.
    pub errors: Vec<String>,
    /// `[law]` gate list change at this head, when any `[law]` gate was added or reworded.
    pub law_change: Option<LawListChange>,
    /// True when `law_change` has neither an approval/rejection nor an already-open owner ask for its digest.
    pub needs_law_ask: bool,
}

impl Outcome {
    pub fn ok(&self) -> bool {
        self.refusals.is_empty() && self.errors.is_empty()
    }

    pub fn checks_alone(&self) -> Option<ChecksAlone> {
        if self.law_change.is_some() {
            return Some(ChecksAlone::new(AloneCode::Law, LAW_REASON));
        }
        if self.refusals.is_empty() {
            return self.failed_measurement();
        }
        let refused: Vec<String> = self.refusals.iter().map(ToString::to_string).collect();
        Some(ChecksAlone::new(AloneCode::Ratchet, refused.join("; ")))
    }

    fn failed_measurement(&self) -> Option<ChecksAlone> {
        (!self.errors.is_empty()).then(|| unmeasured(&self.errors))
    }

    pub fn report(&self) -> String {
        let mut lines: Vec<String> = self.refusals.iter().map(ToString::to_string).collect();
        lines.extend(self.errors.iter().map(|e| format!("ratchet: {e}")));
        lines.extend(self.rows.iter().map(|r| {
            let row = &r.row;
            format!(
                "ratchet row {} {}: base {} head {} {} (band {:.1}%, {} runs)",
                row.job, row.metric, row.base, row.head, row.unit, row.band_pct, row.runs
            )
        }));
        lines.join("\n")
    }
}

pub fn glob(pat: &str, path: &str) -> bool {
    fn go(p: &[u8], s: &[u8]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some((b'*', rest)) if rest.first() == Some(&b'*') => {
                let rest = rest.get(1..).unwrap_or_default();
                let rest = rest.strip_prefix(b"/").unwrap_or(rest);
                (0..=s.len()).any(|i| s.get(i..).is_some_and(|tail| go(rest, tail)))
            }
            Some((b'*', rest)) => {
                let part = s.iter().position(|c| *c == b'/').unwrap_or(s.len());
                (0..=part).any(|i| s.get(i..).is_some_and(|tail| go(rest, tail)))
            }
            Some((b'?', rest)) => s.split_first().is_some_and(|(c, tail)| *c != b'/' && go(rest, tail)),
            Some((c, rest)) => s.split_first().is_some_and(|(d, tail)| c == d && go(rest, tail)),
        }
    }
    go(pat.as_bytes(), path.as_bytes())
}

fn recipe_of(lab: &mut dyn Lab, job: &str, errors: &mut Vec<String>) -> Vec<Metric> {
    match lab.resolve(job) {
        Ok(Resolved::Recipe { metrics, .. }) => metrics,
        Ok(Resolved::Skip(_)) => Vec::new(),
        Err(e) => {
            errors.push(format!("{job}'s recipe at the base: {e:#}"));
            Vec::new()
        }
    }
}

type Wanted = Vec<(String, Metric)>;

fn wanted(lab: &mut dyn Lab, job: Option<&str>, linked_job: Option<&str>, errors: &mut Vec<String>) -> Wanted {
    let mut jobs: Vec<String> = job.into_iter().map(String::from).collect();
    if let Some(j) = linked_job.filter(|j| !jobs.iter().any(|k| k == j)) {
        jobs.push(j.to_string());
    }
    let mut out = Wanted::new();
    for j in &jobs {
        out.extend(recipe_of(lab, j, errors).into_iter().map(|m| (j.clone(), m)));
    }
    let guarded: Wanted = RATCHET_JOBS
        .iter()
        .filter(|j| !jobs.iter().any(|k| k == *j))
        .flat_map(|j| {
            recipe_of(lab, j, &mut Vec::new())
                .into_iter()
                .filter(|m| m.guard == Guard::Pr)
                .map(|m| ((*j).to_string(), m))
        })
        .collect();
    if guarded.is_empty() {
        return out;
    }
    match lab.changed_files() {
        Ok(changed) => out.extend(
            guarded
                .into_iter()
                .filter(|(_, m)| changed.iter().any(|f| m.paths.iter().any(|p| glob(p, f)))),
        ),
        Err(e) => errors.push(format!(
            "the PR's changed files, for the `guard = \"pr\"` metrics: {e:#}"
        )),
    }
    out
}

fn keep_error<'a>(
    slot: &'a Cell<Option<anyhow::Error>>,
    f: impl Fn(u64) -> Result<bool> + 'a,
) -> impl Fn(u64) -> bool + 'a {
    move |n| match f(n) {
        Ok(v) => v,
        Err(e) => {
            let first = slot.take().unwrap_or(e);
            slot.set(Some(first));
            false
        }
    }
}

fn kept(slot: &Cell<Option<anyhow::Error>>) -> Result<()> {
    slot.take().map_or(Ok(()), Err)
}

fn measure_rows(
    store: StoreAccess<'_>,
    pr: &Pr<'_>,
    lab: &mut dyn Lab,
    wanted: &[(String, Metric)],
    out: &mut Outcome,
    actor: &str,
) -> Result<()> {
    if wanted.is_empty() {
        return Ok(());
    }
    let base_sha = match lab.base_sha() {
        Ok(sha) => sha,
        Err(e) => {
            out.errors.push(format!("the PR's base: {e:#}"));
            return Ok(());
        }
    };
    let known = store.with(|s| store::rows_at(s, pr.repo, pr.issue, pr.head_sha, Some(&base_sha)))?;
    for (j, m) in wanted {
        if let Some(at) = known.iter().find(|r| r.row.job == *j && r.row.metric == m.name) {
            out.rows.push(at.clone());
            continue;
        }
        match lab.ab(m) {
            Ok((base, head)) => {
                let at = RowAt {
                    row: super::measure::row(j, m, &base, &head),
                    head_sha: pr.head_sha.to_string(),
                    base_sha: base_sha.clone(),
                    host: lab.host(),
                };
                store.with(|s| store::record_row(s, pr.repo, pr.issue, &at, actor))?;
                out.rows.push(at);
            }
            Err(e) => out.errors.push(format!("{j} {}: {:#}", m.name, unless_stopped(e)?)),
        }
    }
    Ok(())
}

fn no_baseline(job: &str, playbook: Option<&str>, out: &Outcome, head_sha: &str) -> Option<Refusal> {
    (playbook == Some("perf") && !out.rows.iter().any(|r| r.row.job == job)).then(|| {
        Refusal::NoBaseline(format!(
            "{job}'s PR (playbook perf) has no ratchet row at head {head_sha}: its baseline and before/after are the \
             ratchet part's row, measured by drover"
        ))
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn run(store: &Store, pr: &Pr<'_>, lab: Option<&mut (dyn Lab + 'static)>, actor: &str) -> Result<Outcome> {
    run_with_access(StoreAccess::Direct(store), pr, lab, actor)
}

fn assess_law_change(store: StoreAccess<'_>, pr: &Pr<'_>, lab: &mut dyn Lab, out: &mut Outcome) -> Result<()> {
    let change = match lab.law_list_change() {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(()),
        Err(e) => {
            out.errors.push(format!("the PR's `[law]` gate list: {e:#}"));
            return Ok(());
        }
    };
    let (approval, open_ask) = store.with(|s| {
        Ok((
            store::law_approval(s, pr.repo, pr.issue, &change.head_digest)?,
            store::has_open_law_ask(s, pr.repo, pr.issue, &change.head_digest)?,
        ))
    })?;
    match approval {
        LawApproval::Approved => {}
        LawApproval::Rejected(note) => out.refusals.push(Refusal::OwnerApprove(format!(
            "owner rejected the `[law]` gate list change (digest {}): {note}",
            short_digest(&change.head_digest)
        ))),
        LawApproval::None => out.needs_law_ask = open_ask.is_none(),
    }
    out.law_change = Some(change);
    Ok(())
}

struct Scope {
    job: Option<(String, Option<String>)>,
    ideas: link::Ideas,
    section: link::Section,
    linked: Result<Option<(u64, String)>, super::verdict::BadLink>,
}

fn scope(store: StoreAccess<'_>, pr: &Pr<'_>) -> Result<Scope> {
    let (job, ideas) = store.with(|s| Ok((store::job_of_issue(s, pr.repo, pr.issue)?, store::ideas(s, pr.repo)?)))?;
    let section = link::parse(pr.body);
    let failed = Cell::new(None);
    let linked = store.with(|s| {
        Ok(link::link(
            &section,
            pr.issue,
            &ideas,
            keep_error(&failed, |n| store::idea_elsewhere(s, pr.repo, n)),
        ))
    })?;
    kept(&failed)?;
    Ok(Scope {
        job,
        ideas,
        section,
        linked,
    })
}

const LAW_REASON: &str = "it changes the `[law]` gate list";

fn unmeasured(errors: &[String]) -> ChecksAlone {
    let why = format!("its ratchet part could not be measured: {}", errors.join("; "));
    ChecksAlone::new(AloneCode::Error, why)
}

pub enum Involvement {
    Free,
    Guarded,
    Alone(ChecksAlone),
}

pub fn involvement(store: StoreAccess<'_>, pr: &Pr<'_>, lab: Option<&mut (dyn Lab + 'static)>) -> Result<Involvement> {
    let ratchet = |why: String| Ok(Involvement::Alone(ChecksAlone::new(AloneCode::Ratchet, why)));
    let scope = scope(store, pr)?;
    if let Some((job, _)) = scope.job {
        return ratchet(format!("it is a PR of the ratchet job `{job}`"));
    }
    match scope.linked {
        Ok(None) => {}
        Ok(Some((idea, job))) => return ratchet(format!("it is linked to idea #{idea} of the ratchet job `{job}`")),
        Err(bad) => return ratchet(format!("its `Idea:` link does not count: {bad}")),
    }
    let Some(lab) = lab else { return Ok(Involvement::Free) };
    let mut errors = Vec::new();
    match lab.law_list_change() {
        Ok(None) => {}
        Ok(Some(_)) => return Ok(Involvement::Alone(ChecksAlone::new(AloneCode::Law, LAW_REASON))),
        Err(e) => errors.push(format!("the PR's `[law]` gate list: {e:#}")),
    }
    let wanted = wanted(lab, None, None, &mut errors);
    Ok(if !errors.is_empty() {
        Involvement::Alone(unmeasured(&errors))
    } else if wanted.is_empty() {
        Involvement::Free
    } else {
        Involvement::Guarded
    })
}

pub fn run_guards(lab: &mut (dyn Lab + 'static), base: &str, head: &str) -> Result<Outcome> {
    let mut out = Outcome::default();
    if let Err(e) = lab.compare_with(base) {
        out.errors.push(format!("the batch base: {e:#}"));
        return Ok(out);
    }
    let wanted = wanted(lab, None, None, &mut out.errors);
    for (j, m) in &wanted {
        match lab.ab(m) {
            Ok((before, after)) => out.rows.push(RowAt {
                row: super::measure::row(j, m, &before, &after),
                head_sha: head.to_string(),
                base_sha: base.to_string(),
                host: lab.host(),
            }),
            Err(e) => out.errors.push(format!("{j} {}: {:#}", m.name, unless_stopped(e)?)),
        }
    }
    let rows: Vec<_> = out.rows.iter().map(|r| r.row.clone()).collect();
    out.refusals = judge(&rows, None, &Ok(false));
    out.ran = true;
    Ok(out)
}

pub fn run_with_access(
    store: StoreAccess<'_>,
    pr: &Pr<'_>,
    lab: Option<&mut (dyn Lab + 'static)>,
    actor: &str,
) -> Result<Outcome> {
    let mut out = Outcome::default();
    let Scope {
        job,
        ideas,
        section,
        linked,
    } = scope(store, pr)?;
    let job_name = job.as_ref().map(|(j, _)| j.as_str());
    let linked_job = linked.as_ref().ok().and_then(|l| l.as_ref().map(|(_, j)| j.as_str()));

    let mut lab = lab;
    let wanted = match lab.as_deref_mut() {
        Some(lab) => {
            assess_law_change(store, pr, lab, &mut out)?;
            wanted(lab, job_name, linked_job, &mut out.errors)
        }
        None => Wanted::new(),
    };
    if job.is_none() && linked_job.is_none() && wanted.is_empty() && out.law_change.is_none() && out.errors.is_empty() {
        return Ok(out);
    }
    out.ran = true;
    if let Some(j) = job_name {
        let failed = Cell::new(None);
        let aimed = store.with(|s| {
            Ok(link::aim(
                j,
                &section,
                &ideas,
                keep_error(&failed, |n| store::started(s, pr.repo, n)),
            ))
        })?;
        kept(&failed)?;
        if let Err(why) = aimed {
            out.refusals.push(Refusal::Aim(why));
        }
    }
    if let Some(lab) = lab {
        measure_rows(store, pr, lab, &wanted, &mut out, actor)?;
    }
    let rows: Vec<_> = out.rows.iter().map(|r| r.row.clone()).collect();
    out.refusals
        .extend(judge(&rows, job_name, &linked.map(|l| l.is_some())));
    if let Some((j, playbook)) = &job {
        out.refusals
            .extend(no_baseline(j, playbook.as_deref(), &out, pr.head_sha));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ratchet::share::Share;
    use crate::test_support::FakeLab;

    const SPEED: &str = "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"true\"\n";
    const BUGS: &str =
        "[[metric]]\nname = \"bugs-covered\"\nunit = \"bugs\"\nbetter = \"higher\"\nmeasure = \"true\"\n\
                        guard = \"pr\"\npaths = [\"crates/**/tests/*.rs\"]\n";

    fn lab(base: f64, head: f64) -> FakeLab {
        FakeLab {
            recipes: [
                ("speed-app".to_string(), SPEED.to_string()),
                ("bug-tests".into(), BUGS.into()),
            ]
            .into_iter()
            .collect(),
            values: [
                ("status-ms".to_string(), (base, head)),
                ("bugs-covered".into(), (10.0, 9.0)),
            ]
            .into_iter()
            .collect(),
            changed: vec!["crates/core/src/drive.rs".into()],
            measured: vec![],
            broken: vec![],
            law_change: None,
        }
    }

    fn codes(o: &Outcome) -> Vec<&'static str> {
        o.refusals.iter().map(Refusal::code).collect()
    }

    const AIMED: &str = "## Biggest idea\nWhole goal: #9\nIdea: #9\n";

    fn setup(store: &Store) -> Result<()> {
        store::record_job_issue(store, "demo", "speed-app", 5, Some("perf"), "t")?;
        store::record_idea(
            store,
            "demo",
            "speed-app",
            5,
            9,
            "projections",
            Share::Times(120.0),
            "t",
        )?;
        Ok(())
    }

    #[test]
    fn an_unrelated_pr_runs_no_part() -> Result<()> {
        let store = Store::open_memory()?;
        let pr = Pr {
            repo: "demo",
            issue: 1,
            head_sha: "h",
            body: "Fixes #1",
        };
        let mut l = lab(10.0, 20.0);
        l.recipes.insert("shrink".into(), "[[metric]]\nname = 1\n".into());
        let out = run(&store, &pr, Some(&mut l), "t")?;
        assert!(!out.ran && out.ok(), "{out:?}");
        assert_eq!(l.measured, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn a_job_pr_is_measured_and_refused_worse_or_flat() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let small_win = "## Biggest idea\nWhole goal: #9\n";
        store.append_event("demo", Some(9), "spawn-impl", "t", &serde_json::json!({}))?;
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "h1",
            body: small_win,
        };
        let worse = run(&store, &pr, Some(&mut lab(10.0, 20.0)), "t")?;
        assert_eq!(codes(&worse), ["RATCHET_WORSE", "RATCHET_FLAT"], "{worse:?}");
        let mut again = lab(10.0, 1.0);
        let rerun = run(&store, &pr, Some(&mut again), "t")?;
        assert!(again.measured.is_empty() && rerun.rows == worse.rows, "{rerun:?}");
        assert_eq!(codes(&rerun), codes(&worse), "a saved regression stays refused");
        let pr2 = Pr { head_sha: "h2", ..pr };
        let flat = run(&store, &pr2, Some(&mut lab(10.0, 10.0)), "t")?;
        assert_eq!(codes(&flat), ["RATCHET_FLAT"], "{flat:?}");
        let pr3 = Pr { head_sha: "h3", ..pr2 };
        let better = run(&store, &pr3, Some(&mut lab(10.0, 5.0)), "t")?;
        assert!(better.ok(), "{better:?}");
        let mut again = lab(10.0, 50.0);
        let rerun = run(&store, &pr3, Some(&mut again), "t")?;
        assert!(rerun.ok() && again.measured.is_empty(), "{rerun:?}");
        Ok(())
    }

    #[test]
    fn an_idea_linked_flat_pr_passes_but_never_worse() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "h1",
            body: AIMED,
        };
        assert!(run(&store, &pr, Some(&mut lab(10.0, 10.0)), "t")?.ok());
        let other = Pr {
            repo: "demo",
            issue: 30,
            head_sha: "h2",
            body: AIMED,
        };
        assert_eq!(
            codes(&run(&store, &other, Some(&mut lab(10.0, 20.0)), "t")?),
            ["RATCHET_WORSE"]
        );
        let bad = Pr {
            body: "## Biggest idea\nWhole goal: #9\nIdea: #77\n",
            head_sha: "h3",
            ..pr
        };
        let out = run(&store, &bad, Some(&mut lab(10.0, 10.0)), "t")?;
        assert!(out.report().contains("#77 is not an idea"), "{}", out.report());
        Ok(())
    }

    #[test]
    fn a_job_pr_without_whole_goal_is_refused_aim_and_perf_needs_a_row() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "h1",
            body: "Fixes #5",
        };
        let out = run(&store, &pr, Some(&mut lab(10.0, 5.0)), "t")?;
        assert_eq!(codes(&out), ["RATCHET_AIM"]);
        let none = run(&store, &Pr { body: AIMED, ..pr }, None, "t")?;
        assert_eq!(codes(&none), ["NO_BASELINE"], "{none:?}");
        Ok(())
    }

    #[test]
    fn guard_pr_metrics_run_on_any_pr_touching_their_paths() -> Result<()> {
        let store = Store::open_memory()?;
        let mut l = lab(1.0, 1.0);
        l.changed = vec!["crates/core/src/tests/ops.rs".into()];
        let pr = Pr {
            repo: "demo",
            issue: 1,
            head_sha: "h",
            body: "",
        };
        let out = run(&store, &pr, Some(&mut l), "t")?;
        assert_eq!(codes(&out), ["RATCHET_WORSE"], "{out:?}");
        assert_eq!(l.measured, ["bugs-covered"]);
        Ok(())
    }

    #[test]
    fn unknown_changed_files_fail_the_guard_instead_of_skipping_it() -> Result<()> {
        let store = Store::open_memory()?;
        let mut l = lab(1.0, 1.0);
        l.broken = vec!["changed"];
        let pr = Pr {
            repo: "demo",
            issue: 1,
            head_sha: "h",
            body: "",
        };
        let out = run(&store, &pr, Some(&mut l), "t")?;
        assert!(out.ran && !out.ok(), "{out:?}");
        assert!(out.report().contains("changed files"), "{}", out.report());
        Ok(())
    }

    #[test]
    fn a_missing_base_is_a_red_part_naming_it_not_an_error() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let mut l = lab(10.0, 5.0);
        l.broken = vec!["base"];
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "h1",
            body: AIMED,
        };
        let out = run(&store, &pr, Some(&mut l), "t")?;
        assert!(
            !out.ok() && out.report().contains("the PR's base: base is broken"),
            "{out:?}"
        );
        assert_eq!(l.measured, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn a_store_error_in_the_link_rules_is_an_error_not_false() {
        let failed = Cell::new(None);
        let started = keep_error(&failed, |n| {
            if n == 1 {
                Ok(true)
            } else {
                Err(anyhow::anyhow!("db {n}"))
            }
        });
        assert!(started(1) && !started(2) && !started(3));
        assert!(kept(&failed).is_err_and(|e| e.to_string() == "db 2"));
        assert!(kept(&failed).is_ok());
    }

    #[test]
    fn globs() {
        assert!(glob("crates/**/tests/*.rs", "crates/core/src/tests/ops.rs"));
        assert!(glob("crates/**", "crates/a/b.rs"));
        assert!(glob("**/*.rs", "main.rs"));
        assert!(!glob("crates/*.rs", "crates/core/a.rs"));
        assert!(glob("src/?.rs", "src/a.rs") && !glob("src/?.rs", "src/ab.rs"));
    }
}
