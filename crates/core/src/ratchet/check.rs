use super::invariants::LawListChange;
use super::link;
use super::measure::NetworkAb;
use super::recipe::{Guard, Metric, Network, Resolved};
use super::share::RATCHET_JOBS;
use super::store::{self, LawApproval, RowAt};
use super::verdict::{judge, Refusal};
#[cfg(test)]
use crate::db::Store;
use crate::db::StoreAccess;
use crate::har::{self, HarFinding};
use crate::model::notes::short_digest;
use crate::model::{AloneCode, ChecksAlone};
use anyhow::Result;
use std::cell::Cell;

/// A PR's base and head trees: what the part measures with. Tests use a fake.
pub trait Lab {
    fn base_sha(&mut self) -> Result<String>;
    fn host(&self) -> String;
    fn resolve(&mut self, job: &str) -> Result<Resolved>;
    fn changed_files(&mut self) -> Result<Vec<String>>;
    fn ab(&mut self, metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)>;
    fn ab_network(&mut self, job: &str, net: &Network) -> Result<NetworkAb> {
        let _ = (job, net);
        anyhow::bail!("network capture is not configured on this lab")
    }
    fn hold_lease(&mut self, lease: std::fs::File) {
        drop(lease);
    }
    fn finish_by(&mut self, _end: std::time::Instant) {}
    fn compare_with(&mut self, _base: &str) -> Result<()> {
        anyhow::bail!("a fixed base is not supported on this lab")
    }
    fn law_list_change(&mut self) -> Result<Option<LawListChange>> {
        Ok(None)
    }
}

pub(crate) struct Pr<'a> {
    pub repo: &'a str,
    pub issue: u64,
    pub head_sha: &'a str,
    pub body: &'a str,
}

#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// Whether the part applied to this PR at all.
    pub ran: bool,
    pub rows: Vec<RowAt>,
    pub refusals: Vec<Refusal>,
    /// Measurements or network budgets that failed: they fail the part too.
    pub errors: Vec<String>,
    /// Unsafe or pathological HAR findings from base and head captures, paired with the capture command.
    pub network_findings: Vec<(HarFinding, Option<String>)>,
    /// Merge-base SHA used for `[network]` measurement/cache lookup (for delivery persistence).
    pub network_base_sha: Option<String>,
    /// `[law]` gate list change at this head, when any `[law]` gate was added or reworded.
    pub law_change: Option<LawListChange>,
    /// True when `law_change` has neither an approval/rejection nor an already-open owner ask for its digest.
    pub needs_law_ask: bool,
}

impl Outcome {
    pub(crate) fn ok(&self) -> bool {
        self.refusals.is_empty() && self.errors.is_empty()
    }

    pub(crate) fn checks_alone(&self) -> Option<ChecksAlone> {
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

    pub(crate) fn report(&self) -> String {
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

pub(crate) fn glob(pat: &str, path: &str) -> bool {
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

fn recipe_of(lab: &mut dyn Lab, job: &str, errors: &mut Vec<String>) -> (Vec<Metric>, Option<Network>) {
    match lab.resolve(job) {
        Ok(Resolved::Recipe { metrics, network, .. }) => (metrics, network.map(|n| *n)),
        Ok(Resolved::Skip(_)) => (Vec::new(), None),
        Err(e) => {
            errors.push(format!("{job}'s recipe at the base: {e:#}"));
            (Vec::new(), None)
        }
    }
}

struct Wanted {
    metrics: Vec<(String, Metric)>,
    networks: Vec<(String, Network)>,
}

impl Wanted {
    fn is_empty(&self) -> bool {
        self.metrics.is_empty() && self.networks.is_empty()
    }
}

fn wanted(lab: &mut dyn Lab, job: Option<&str>, linked_job: Option<&str>, errors: &mut Vec<String>) -> Wanted {
    let mut jobs: Vec<String> = job.into_iter().map(String::from).collect();
    if let Some(j) = linked_job.filter(|j| !jobs.iter().any(|k| k == j)) {
        jobs.push(j.to_string());
    }
    let mut out = Wanted {
        metrics: Vec::new(),
        networks: Vec::new(),
    };
    for j in &jobs {
        let (metrics, network) = recipe_of(lab, j, errors);
        out.metrics.extend(metrics.into_iter().map(|m| (j.clone(), m)));
        if let Some(net) = network {
            out.networks.push((j.clone(), net));
        }
    }
    let guarded: Vec<(String, Metric)> = RATCHET_JOBS
        .iter()
        .filter(|j| !jobs.iter().any(|k| k == *j))
        .flat_map(|j| {
            let (metrics, _) = recipe_of(lab, j, &mut Vec::new());
            metrics
                .into_iter()
                .filter(|m| m.guard == Guard::Pr)
                .map(|m| ((*j).to_string(), m))
        })
        .collect();
    if guarded.is_empty() {
        return out;
    }
    match lab.changed_files() {
        Ok(changed) => out.metrics.extend(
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
    wanted: &Wanted,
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
    for (j, m) in &wanted.metrics {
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
            Err(e) => out.errors.push(format!("{j} {}: {e:#}", m.name)),
        }
    }
    for (j, net) in &wanted.networks {
        measure_network_rows(store, pr, lab, j, net, &base_sha, &known, out, actor)?;
    }
    Ok(())
}

fn restore_undelivered_findings(
    findings: &[HarFinding],
    delivered: &std::collections::BTreeSet<String>,
    capture_cmd: &str,
    out: &mut Outcome,
) {
    let pending: Vec<&HarFinding> = findings
        .iter()
        .filter(|f| !delivered.contains(&f.dedupe_key()))
        .collect();
    if pending.is_empty() {
        return;
    }
    let needs_hold_context = |candidate: &HarFinding| -> bool {
        matches!(candidate.kind, har::Unsafe::UnknownHost | har::Unsafe::MixedContent)
            && pending
                .iter()
                .any(|p| !p.class().is_security() && p.screen == candidate.screen && p.host == candidate.host)
    };
    for finding in findings {
        if !delivered.contains(&finding.dedupe_key()) || needs_hold_context(finding) {
            out.network_findings
                .push((finding.clone(), Some(capture_cmd.to_string())));
        }
    }
}

fn try_cached_network_rows(
    store: StoreAccess<'_>,
    key: &store::NetworkBreachKey<'_>,
    capture_cmd: &str,
    known: &[RowAt],
    out: &mut Outcome,
) -> Result<bool> {
    let Some(cache) = store.with(|s| store::network_breaches_at(s, key))? else {
        return Ok(false);
    };
    let cached: Vec<RowAt> = cache
        .metrics
        .iter()
        .filter_map(|metric| {
            known
                .iter()
                .find(|r| r.row.job == key.job && r.row.metric == *metric)
                .cloned()
        })
        .collect();
    if cache.metrics.is_empty() || cached.len() != cache.metrics.len() {
        return Ok(false);
    }
    let delivered =
        store.with(|s| store::delivered_network_findings_at(s, key.repo, key.issue, key.head_sha, key.base_sha))?;
    for detail in cache.breaches {
        out.errors
            .push(format!("{} network budget exceeded: {detail}", key.job));
    }
    out.rows.extend(cached);
    restore_undelivered_findings(&cache.findings, &delivered, capture_cmd, out);
    Ok(true)
}

fn measure_network_rows(
    store: StoreAccess<'_>,
    pr: &Pr<'_>,
    lab: &mut dyn Lab,
    job: &str,
    net: &Network,
    base_sha: &str,
    known: &[RowAt],
    out: &mut Outcome,
    actor: &str,
) -> Result<()> {
    out.network_base_sha = Some(base_sha.to_string());
    let key = store::NetworkBreachKey {
        repo: pr.repo,
        issue: pr.issue,
        job,
        head_sha: pr.head_sha,
        base_sha,
    };
    if try_cached_network_rows(store, &key, &net.capture, known, out)? {
        return Ok(());
    }
    match lab.ab_network(job, net) {
        Ok(ab) => {
            let host = lab.host();
            let rows: Vec<RowAt> = ab
                .rows
                .into_iter()
                .map(|row| RowAt {
                    row,
                    head_sha: pr.head_sha.to_string(),
                    base_sha: base_sha.to_string(),
                    host: host.clone(),
                })
                .collect();
            if let Some(conflict) = rows.iter().find(|nr| {
                out.rows
                    .iter()
                    .any(|r| r.row.job == nr.row.job && r.row.metric == nr.row.metric)
            }) {
                out.errors.push(format!(
                    "{job} [network]: metric `{}` conflicts with an explicit recipe metric",
                    conflict.row.metric
                ));
                return Ok(());
            }
            let (budget_breaches, findings) =
                har::analyze_ab_runs(&ab.base_runs, &ab.head_runs, &net.analysis_config());
            let details: Vec<String> = budget_breaches.iter().map(|b| b.detail.clone()).collect();
            store.with(|s| store::record_network_measurement(s, &key, &rows, &details, &findings, actor))?;
            out.rows.extend(rows);
            for detail in details {
                out.errors.push(format!("{job} network budget exceeded: {detail}"));
            }
            for finding in findings {
                out.network_findings.push((finding, Some(net.capture.clone())));
            }
        }
        Err(e) => out.errors.push(format!("{job} [network]: {e:#}")),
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

#[cfg(test)]
pub(crate) fn run(store: &Store, pr: &Pr<'_>, lab: Option<&mut (dyn Lab + 'static)>, actor: &str) -> Result<Outcome> {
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

pub(crate) enum Involvement {
    Free,
    Guarded,
    Alone(ChecksAlone),
}

pub(crate) fn involvement(
    store: StoreAccess<'_>,
    pr: &Pr<'_>,
    lab: Option<&mut (dyn Lab + 'static)>,
) -> Result<Involvement> {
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

pub(crate) fn run_guards(lab: &mut (dyn Lab + 'static), base: &str, head: &str) -> Outcome {
    let mut out = Outcome::default();
    if let Err(e) = lab.compare_with(base) {
        out.errors.push(format!("the batch base: {e:#}"));
        return out;
    }
    let wanted = wanted(lab, None, None, &mut out.errors);
    for (job, metric) in &wanted.metrics {
        match lab.ab(metric) {
            Ok((before, after)) => out.rows.push(RowAt {
                row: super::measure::row(job, metric, &before, &after),
                head_sha: head.to_string(),
                base_sha: base.to_string(),
                host: lab.host(),
            }),
            Err(e) => out.errors.push(format!("{job} {}: {e:#}", metric.name)),
        }
    }
    let rows: Vec<_> = out.rows.iter().map(|r| r.row.clone()).collect();
    out.refusals = judge(&rows, None, &Ok(false));
    out.ran = true;
    out
}

pub(crate) fn run_with_access(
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
        None => Wanted {
            metrics: Vec::new(),
            networks: Vec::new(),
        },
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
pub(crate) mod tests {
    use super::*;
    use crate::ratchet::recipe::parse;
    use crate::ratchet::share::Share;
    use std::collections::BTreeMap;

    pub(crate) struct FakeLab {
        pub recipes: BTreeMap<String, String>,
        pub values: BTreeMap<String, (f64, f64)>,
        pub changed: Vec<String>,
        pub measured: Vec<String>,
        /// Doors that fail: `"base"`, `"changed"`, `"network"`.
        pub broken: Vec<&'static str>,
        /// Optional pre-baked `[network]` A/B outcome for tests.
        pub network_ab: Option<NetworkAb>,
        pub law_change: Option<LawListChange>,
    }

    impl FakeLab {
        fn door(&self, name: &str) -> Result<()> {
            if self.broken.contains(&name) {
                anyhow::bail!("{name} is broken");
            }
            Ok(())
        }
    }

    impl Lab for FakeLab {
        fn base_sha(&mut self) -> Result<String> {
            self.door("base")?;
            Ok("base1".into())
        }
        fn host(&self) -> String {
            "mini".into()
        }
        fn resolve(&mut self, job: &str) -> Result<Resolved> {
            Ok(match self.recipes.get(job) {
                Some(text) => {
                    let parsed = parse(text, job)?;
                    Resolved::Recipe {
                        from: crate::ratchet::recipe::Source::Repo,
                        metrics: parsed.metrics,
                        network: parsed.network.map(Box::new),
                    }
                }
                None => Resolved::Skip("no recipe".into()),
            })
        }
        fn changed_files(&mut self) -> Result<Vec<String>> {
            self.door("changed")?;
            Ok(self.changed.clone())
        }
        fn ab(&mut self, metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)> {
            self.measured.push(metric.name.clone());
            let (b, h) = self.values.get(&metric.name).copied().unwrap_or((1.0, 1.0));
            Ok((vec![b], vec![h]))
        }
        fn ab_network(&mut self, job: &str, _net: &Network) -> Result<NetworkAb> {
            self.measured.push(format!("{job}[network]"));
            self.door("network")?;
            self.network_ab
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no network_ab configured"))
        }
        fn law_list_change(&mut self) -> Result<Option<LawListChange>> {
            Ok(self.law_change.clone())
        }
    }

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
            network_ab: None,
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

    const NET_TEST_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "startedDateTime": "2026-12-20T00:00:00.000Z",
                    "time": 120.0,
                    "request": { "method": "GET", "url": "https://app.example/api?token=abc", "headers": [], "queryString": [] },
                    "response": { "status": 200, "headers": [], "content": { "size": 100 }, "bodySize": 100 }
                },
                {
                    "startedDateTime": "2026-12-20T00:00:00.200Z",
                    "time": 80.0,
                    "request": { "method": "GET", "url": "https://app.example/items", "headers": [], "queryString": [] },
                    "response": { "status": 200, "headers": [], "content": { "size": 100 }, "bodySize": 100 }
                }
            ]
        }
    }"#;

    fn net_lab(recipe: &str) -> Result<FakeLab> {
        let mut l = lab(10.0, 5.0);
        l.recipes.insert("speed-app".into(), recipe.into());
        l.network_ab = Some(NetworkAb {
            rows: vec![crate::ratchet::verdict::Row {
                job: "speed-app".into(),
                metric: "net-requests".into(),
                unit: "reqs".into(),
                better: crate::ratchet::recipe::Better::Lower,
                base: 4.0,
                head: 2.0,
                band_pct: 5.0,
                runs: 1,
            }],
            base_runs: Vec::new(),
            head_runs: vec![vec![har::scrub_json("home", NET_TEST_HAR)?]],
        });
        Ok(l)
    }

    fn broken_net_lab(recipe: &str) -> FakeLab {
        let mut l = lab(10.0, 5.0);
        l.recipes.insert("speed-app".into(), recipe.into());
        l.broken = vec!["network"];
        l
    }

    #[test]
    fn network_leg_records_rows_enforces_budgets_and_emits_findings() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let recipe =
            "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_requests = 1\nallow_hosts = [\"app.example\"]\n";
        let mut l = net_lab(recipe)?;
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hnet1",
            body: AIMED,
        };
        let out = run(&store, &pr, Some(&mut l), "t")?;
        assert!(out.ran && !out.ok(), "budget breach should make check red: {out:?}");
        assert!(out.errors.iter().any(|e| e.contains("network budget exceeded")));
        assert!(out.network_findings.iter().any(|(f, cmd)| {
            matches!(f.kind, har::Unsafe::SecretInUrl { .. }) && cmd.as_deref() == Some("./cap.sh")
        }));

        let mut again = broken_net_lab(recipe);
        let rerun = run(&store, &pr, Some(&mut again), "t")?;
        assert!(
            !rerun.ok() && again.measured.is_empty(),
            "cached rerun at breached head must stay red without re-measuring: {rerun:?}"
        );
        assert!(rerun.errors.iter().any(|e| e.contains("network budget exceeded")));
        Ok(())
    }

    #[test]
    fn network_leg_preserves_waterfall_breach_and_green_cache_on_rerun() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let wf_recipe =
            "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_waterfall_ms = 100\nallow_hosts = [\"app.example\"]\n";
        let pr_wf = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hnet-wf",
            body: AIMED,
        };
        let wf_first = run(&store, &pr_wf, Some(&mut net_lab(wf_recipe)?), "t")?;
        assert!(!wf_first.ok() && wf_first.errors.iter().any(|e| e.contains("net-waterfall-ms")));

        let mut wf_again = broken_net_lab(wf_recipe);
        let wf_rerun = run(&store, &pr_wf, Some(&mut wf_again), "t")?;
        assert!(!wf_rerun.ok() && wf_again.measured.is_empty(), "{wf_rerun:?}");
        assert!(wf_rerun.errors.iter().any(|e| e.contains("net-waterfall-ms")));

        let ok_recipe =
            "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_requests = 5\nallow_hosts = [\"app.example\"]\n";
        let pr_ok = Pr {
            head_sha: "hnet-ok",
            ..pr_wf
        };
        assert!(run(&store, &pr_ok, Some(&mut net_lab(ok_recipe)?), "t")?.ok());
        let mut ok_again = broken_net_lab(ok_recipe);
        let ok_rerun = run(&store, &pr_ok, Some(&mut ok_again), "t")?;
        assert!(ok_rerun.ok() && ok_again.measured.is_empty(), "{ok_rerun:?}");
        Ok(())
    }

    fn make_run_har(count: usize, with_cors: bool) -> Result<har::Scrubbed> {
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let hdrs = if with_cors && i == 0 {
                r#"[{"name":"Access-Control-Allow-Origin","value":"*"},{"name":"Access-Control-Allow-Credentials","value":"true"}]"#
            } else {
                "[]"
            };
            entries.push(format!(
                r#"{{"startedDateTime":"2026-12-20T00:00:00.000Z","time":20.0,"request":{{"method":"GET","url":"https://app.example/r/{i}"}},"response":{{"status":200,"headers":{hdrs},"content":{{"size":50}},"bodySize":50}}}}"#
            ));
        }
        let raw = format!(r#"{{"log":{{"version":"1.2","entries":[{}]}}}}"#, entries.join(","));
        har::scrub_json("home", &raw)
    }

    fn multi_run_lab(recipe: &str, head_median: f64, runs: Vec<Vec<har::Scrubbed>>) -> FakeLab {
        let mut l = lab(10.0, 5.0);
        l.recipes.insert("speed-app".into(), recipe.into());
        l.network_ab = Some(NetworkAb {
            rows: vec![crate::ratchet::verdict::Row {
                job: "speed-app".into(),
                metric: "net-requests".into(),
                unit: "req".into(),
                better: crate::ratchet::recipe::Better::Lower,
                base: 10.0,
                head: head_median,
                band_pct: 5.0,
                runs: 3,
            }],
            base_runs: Vec::new(),
            head_runs: runs,
        });
        l
    }

    #[test]
    fn network_leg_multi_run_budgets_match_cache_and_keep_earlier_findings() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let recipe =
            "[network]\ncapture = \"./cap.sh\"\nruns = 3\nslow_ms = 500\nmax_requests = 5\nallow_hosts = [\"app.example\"]\n";

        let mut l_fail = multi_run_lab(
            recipe,
            6.0,
            vec![
                vec![make_run_har(6, true)?],
                vec![make_run_har(6, false)?],
                vec![make_run_har(4, false)?],
            ],
        );
        let pr_fail = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hmulti-fail",
            body: AIMED,
        };
        let first_fail = run(&store, &pr_fail, Some(&mut l_fail), "t")?;
        assert!(!first_fail.ok(), "median 6 > 5 must fail initially: {first_fail:?}");
        assert!(
            first_fail
                .network_findings
                .iter()
                .any(|(f, _)| matches!(f.kind, har::Unsafe::WildcardCorsWithCredentials)),
            "earlier run security finding must not be discarded: {:?}",
            first_fail.network_findings
        );
        let mut cached_fail_lab = broken_net_lab(recipe);
        let cached_fail = run(&store, &pr_fail, Some(&mut cached_fail_lab), "t")?;
        assert_eq!(first_fail.ok(), cached_fail.ok());
        assert_eq!(first_fail.errors, cached_fail.errors);

        let mut l_pass = multi_run_lab(
            recipe,
            4.0,
            vec![
                vec![make_run_har(4, true)?],
                vec![make_run_har(4, false)?],
                vec![make_run_har(6, false)?],
            ],
        );
        let pr_pass = Pr {
            head_sha: "hmulti-pass",
            ..pr_fail
        };
        let first_pass = run(&store, &pr_pass, Some(&mut l_pass), "t")?;
        assert!(first_pass.ok(), "median 4 <= 5 must pass initially: {first_pass:?}");
        assert!(first_pass
            .network_findings
            .iter()
            .any(|(f, _)| matches!(f.kind, har::Unsafe::WildcardCorsWithCredentials)));
        let mut cached_pass_lab = broken_net_lab(recipe);
        let cached_pass = run(&store, &pr_pass, Some(&mut cached_pass_lab), "t")?;
        assert_eq!(first_pass.ok(), cached_pass.ok());
        assert_eq!(first_pass.errors, cached_pass.errors);
        Ok(())
    }

    fn partial_net_row_at(head_sha: &str) -> RowAt {
        RowAt {
            row: crate::ratchet::verdict::Row {
                job: "speed-app".into(),
                metric: "net-requests".into(),
                unit: "reqs".into(),
                better: crate::ratchet::recipe::Better::Lower,
                base: 4.0,
                head: 2.0,
                band_pct: 5.0,
                runs: 1,
            },
            head_sha: head_sha.into(),
            base_sha: "base1".into(),
            host: "mini".into(),
        }
    }

    #[test]
    fn network_leg_reruns_when_rows_exist_without_breach_record() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let wf_recipe =
            "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_waterfall_ms = 100\nallow_hosts = [\"app.example\"]\n";
        store::record_row(&store, "demo", 5, &partial_net_row_at("hpartial"), "t")?;
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hpartial",
            body: AIMED,
        };
        let mut fresh = net_lab(wf_recipe)?;
        let out = run(&store, &pr, Some(&mut fresh), "t")?;
        assert_eq!(fresh.measured, ["speed-app[network]"], "must rerun incomplete cache");
        assert!(!out.ok() && out.errors.iter().any(|e| e.contains("net-waterfall-ms")));

        let mut cached_lab = broken_net_lab(wf_recipe);
        let cached = run(&store, &pr, Some(&mut cached_lab), "t")?;
        assert!(!cached.ok() && cached_lab.measured.is_empty());
        assert!(cached.errors.iter().any(|e| e.contains("net-waterfall-ms")));
        Ok(())
    }

    #[test]
    fn network_leg_reruns_when_breach_record_references_missing_metric_row() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let wf_recipe =
            "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_waterfall_ms = 100\nallow_hosts = [\"app.example\"]\n";
        store::record_row(&store, "demo", 5, &partial_net_row_at("hmissing"), "t")?;
        store.append_event(
            "demo",
            Some(5),
            store::NETWORK_BREACH,
            "t",
            &serde_json::json!({
                "job": "speed-app",
                "head_sha": "hmissing",
                "base_sha": "base1",
                "breaches": [],
                "metrics": ["net-requests", "net-bytes"],
            }),
        )?;
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hmissing",
            body: AIMED,
        };
        let mut fresh = net_lab(wf_recipe)?;
        let out = run(&store, &pr, Some(&mut fresh), "t")?;
        assert_eq!(fresh.measured, ["speed-app[network]"], "missing metric row must rerun");
        assert!(!out.ok() && out.errors.iter().any(|e| e.contains("net-waterfall-ms")));
        Ok(())
    }

    #[test]
    fn cached_network_measurement_restores_undelivered_findings_and_skips_delivered() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let recipe = "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nallow_hosts = [\"app.example\"]\n";
        let raw = r#"{"log":{"version":"1.2","entries":[{"startedDateTime":"2026-12-20T00:00:00.000Z","time":40.0,"request":{"method":"GET","url":"https://app.example/api?token=abc"},"response":{"status":200,"headers":[{"name":"Access-Control-Allow-Origin","value":"*"},{"name":"Access-Control-Allow-Credentials","value":"true"}],"content":{"size":100}}}]}}"#;
        let mut l = multi_run_lab(recipe, 1.0, vec![vec![har::scrub_json("home", raw)?]]);
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hretry1",
            body: AIMED,
        };
        let first = run(&store, &pr, Some(&mut l), "t")?;
        assert_eq!(first.network_base_sha.as_deref(), Some("base1"));
        assert_eq!(first.network_findings.len(), 2);

        let mut again = broken_net_lab(recipe);
        let cached_all = run(&store, &pr, Some(&mut again), "t")?;
        assert_eq!(again.measured, Vec::<String>::new());
        assert_eq!(cached_all.network_findings.len(), 2);

        let keys: Vec<String> = first.network_findings.iter().map(|(f, _)| f.dedupe_key()).collect();
        let first_key = keys.first().cloned().ok_or_else(|| anyhow::anyhow!("missing key 0"))?;
        let second_key = keys.get(1).cloned().ok_or_else(|| anyhow::anyhow!("missing key 1"))?;
        store::record_network_findings_delivered(&store, "demo", 5, "hretry1", "base1", &[first_key], "t")?;
        let cached_one = run(&store, &pr, Some(&mut broken_net_lab(recipe)), "t")?;
        assert_eq!(cached_one.network_findings.len(), 1);
        assert_eq!(
            cached_one.network_findings.first().map(|(f, _)| f.dedupe_key()),
            Some(second_key.clone())
        );

        store::record_network_findings_delivered(&store, "demo", 5, "hretry1", "base1", &[second_key], "t")?;
        let after_all_delivered = run(&store, &pr, Some(&mut broken_net_lab(recipe)), "t")?;
        assert_eq!(after_all_delivered.network_findings, Vec::new());
        Ok(())
    }

    #[test]
    fn cached_partial_retry_preserves_unknown_host_context_for_public_hold() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let recipe = "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nallow_hosts = [\"app.example\"]\n";
        let raw = r#"{"log":{"version":"1.2","entries":[{"startedDateTime":"2026-12-20T00:00:00.000Z","time":40.0,"request":{"method":"GET","url":"https://evil.example/blob"},"response":{"status":200,"content":{"size":3000000}}}]}}"#;
        let mut l = multi_run_lab(recipe, 1.0, vec![vec![har::scrub_json("home", raw)?]]);
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hretry-hold",
            body: AIMED,
        };
        let first = run(&store, &pr, Some(&mut l), "t")?;
        let unknown_key = first
            .network_findings
            .iter()
            .find(|(f, _)| matches!(f.kind, har::Unsafe::UnknownHost))
            .map(|(f, _)| f.dedupe_key())
            .ok_or_else(|| anyhow::anyhow!("missing UnknownHost"))?;
        let unbounded_key = first
            .network_findings
            .iter()
            .find(|(f, _)| matches!(f.kind, har::Unsafe::UnboundedResponse { .. }))
            .map(|(f, _)| f.dedupe_key())
            .ok_or_else(|| anyhow::anyhow!("missing UnboundedResponse"))?;

        store::record_network_findings_delivered(&store, "demo", 5, "hretry-hold", "base1", &[unknown_key], "t")?;
        let partial = run(&store, &pr, Some(&mut broken_net_lab(recipe)), "t")?;
        assert!(partial
            .network_findings
            .iter()
            .any(|(f, _)| matches!(f.kind, har::Unsafe::UnknownHost)));
        assert!(partial
            .network_findings
            .iter()
            .any(|(f, _)| matches!(f.kind, har::Unsafe::UnboundedResponse { .. })));

        store::record_network_findings_delivered(&store, "demo", 5, "hretry-hold", "base1", &[unbounded_key], "t")?;
        let done = run(&store, &pr, Some(&mut broken_net_lab(recipe)), "t")?;
        assert_eq!(done.network_findings, Vec::new());
        Ok(())
    }

    #[test]
    fn network_leg_preserves_base_only_security_findings_while_scoping_budgets_to_head() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;
        let recipe =
            "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nmax_requests = 1\nallow_hosts = [\"app.example\"]\n";
        let base_har = r#"{"log":{"version":"1.2","entries":[
            {"startedDateTime":"2026-12-20T00:00:00.000Z","time":20.0,"request":{"method":"GET","url":"https://app.example/login?token=base_only_tok"},"response":{"status":200,"content":{"size":50}}},
            {"startedDateTime":"2026-12-20T00:00:00.100Z","time":20.0,"request":{"method":"GET","url":"https://app.example/extra"},"response":{"status":200,"content":{"size":50}}}
        ]}}"#;
        let head_har = r#"{"log":{"version":"1.2","entries":[
            {"startedDateTime":"2026-12-20T00:00:00.000Z","time":20.0,"request":{"method":"GET","url":"https://app.example/login"},"response":{"status":200,"content":{"size":50}}}
        ]}}"#;
        let mut l = lab(10.0, 5.0);
        l.recipes.insert("speed-app".into(), recipe.into());
        l.network_ab = Some(NetworkAb {
            rows: vec![crate::ratchet::verdict::Row {
                job: "speed-app".into(),
                metric: "net-requests".into(),
                unit: "req".into(),
                better: crate::ratchet::recipe::Better::Lower,
                base: 2.0,
                head: 1.0,
                band_pct: 5.0,
                runs: 1,
            }],
            base_runs: vec![vec![har::scrub_json("home", base_har)?]],
            head_runs: vec![vec![har::scrub_json("home", head_har)?]],
        });
        let pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hbase-only-sec",
            body: AIMED,
        };
        let out = run(&store, &pr, Some(&mut l), "t")?;
        assert!(out.ok(), "base-only budget overrun must not fail check: {out:?}");
        assert!(out
            .network_findings
            .iter()
            .any(|(f, _)| matches!(&f.kind, har::Unsafe::SecretInUrl { param } if param == "token")));

        let rerun = run(&store, &pr, Some(&mut broken_net_lab(recipe)), "t")?;
        assert!(rerun.ok(), "{rerun:?}");
        assert!(rerun
            .network_findings
            .iter()
            .any(|(f, _)| matches!(&f.kind, har::Unsafe::SecretInUrl { param } if param == "token")));
        Ok(())
    }

    struct CollidingLab {
        net_ab: NetworkAb,
    }

    impl Lab for CollidingLab {
        fn base_sha(&mut self) -> Result<String> {
            Ok("base1".into())
        }
        fn host(&self) -> String {
            "mini".into()
        }
        fn resolve(&mut self, job: &str) -> Result<Resolved> {
            if job != "speed-app" {
                return Ok(Resolved::Skip("none".into()));
            }
            let metric = parse(
                "[[metric]]\nname = \"net-requests\"\nunit = \"req\"\nbetter = \"lower\"\nmeasure = \"true\"\n",
                job,
            )?
            .metrics;
            let network = parse("[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\n", job)?.network;
            Ok(Resolved::Recipe {
                from: crate::ratchet::recipe::Source::Repo,
                metrics: metric,
                network: network.map(Box::new),
            })
        }
        fn changed_files(&mut self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn ab(&mut self, _metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)> {
            Ok((vec![10.0], vec![25.0]))
        }
        fn ab_network(&mut self, _job: &str, _net: &Network) -> Result<NetworkAb> {
            Ok(self.net_ab.clone())
        }
    }

    fn ok_network_ab(base: f64, head: f64) -> Result<NetworkAb> {
        const OK_HAR: &str = r#"{"log":{"version":"1.2","entries":[{"startedDateTime":"2026-12-20T00:00:00.000Z","time":20.0,"request":{"method":"GET","url":"https://app.example/home"},"response":{"status":200,"content":{"size":50}}}]}}"#;
        Ok(NetworkAb {
            rows: vec![crate::ratchet::verdict::Row {
                job: "speed-app".into(),
                metric: "net-requests".into(),
                unit: "req".into(),
                better: crate::ratchet::recipe::Better::Lower,
                base,
                head,
                band_pct: 5.0,
                runs: 1,
            }],
            base_runs: vec![vec![har::scrub_json("home", OK_HAR)?]],
            head_runs: vec![vec![har::scrub_json("home", OK_HAR)?]],
        })
    }

    #[test]
    fn conflicting_network_metric_recipe_is_rejected() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;

        let bad_recipe =
            "[[metric]]\nname = \"net-requests\"\nunit = \"req\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n\n\
                          [network]\ncapture = \"./cap.sh\"\nslow_ms = 500\n";
        let mut bad_lab = lab(10.0, 20.0);
        bad_lab.recipes.insert("speed-app".into(), bad_recipe.into());
        let bad_pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hconflict",
            body: AIMED,
        };
        let bad_out = run(&store, &bad_pr, Some(&mut bad_lab), "t")?;
        assert!(!bad_out.ok(), "{bad_out:?}");
        assert!(
            bad_out
                .errors
                .iter()
                .any(|e| e.contains("net-requests") && e.contains("conflicts with `[network]`")),
            "{bad_out:?}"
        );
        assert!(bad_lab.measured.is_empty(), "conflicting recipe must not measure");
        Ok(())
    }

    #[test]
    fn mixed_recipe_cache_verdict_stays_consistent() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;

        let mixed_recipe =
            "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"true\"\n\n\
                            [network]\ncapture = \"./cap.sh\"\nslow_ms = 500\nallow_hosts = [\"app.example\"]\n";
        let mut mixed_lab = lab(10.0, 20.0);
        mixed_lab.recipes.insert("speed-app".into(), mixed_recipe.into());
        mixed_lab.network_ab = Some(ok_network_ab(5.0, 2.0)?);
        let mixed_pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hmixed-cache",
            body: AIMED,
        };
        let first = run(&store, &mixed_pr, Some(&mut mixed_lab), "t")?;
        assert!(!first.ok(), "status-ms regression must refuse PR: {first:?}");
        assert_eq!(first.rows.len(), 2, "{first:?}");
        assert!(
            first
                .refusals
                .iter()
                .any(|r| matches!(r, Refusal::Worse(row) if row.metric == "status-ms")),
            "{first:?}"
        );

        let mut cached_lab = broken_net_lab(mixed_recipe);
        cached_lab.values.insert("status-ms".into(), (10.0, 1.0));
        let rerun = run(&store, &mixed_pr, Some(&mut cached_lab), "t")?;
        assert!(cached_lab.measured.is_empty(), "rerun must use cached rows only");
        assert_eq!(rerun.rows, first.rows);
        assert_eq!(rerun.refusals, first.refusals);
        assert_eq!(rerun.errors, first.errors);
        assert!(!rerun.ok(), "cached rerun must preserve regression verdict: {rerun:?}");
        Ok(())
    }

    #[test]
    fn colliding_lab_network_metric_does_not_overwrite_cached_ordinary_metric() -> Result<()> {
        let store = Store::open_memory()?;
        setup(&store)?;

        let mut colliding = CollidingLab {
            net_ab: ok_network_ab(10.0, 5.0)?,
        };
        let col_pr = Pr {
            repo: "demo",
            issue: 5,
            head_sha: "hcollide-guard",
            body: AIMED,
        };
        let col_first = run(&store, &col_pr, Some(&mut colliding), "t")?;
        assert!(!col_first.ok(), "{col_first:?}");
        assert!(
            col_first
                .errors
                .iter()
                .any(|e| e.contains("conflicts with an explicit recipe metric")),
            "{col_first:?}"
        );
        let col_rerun = run(&store, &col_pr, Some(&mut colliding), "t")?;
        assert!(!col_rerun.ok(), "{col_rerun:?}");
        assert!(
            col_rerun
                .refusals
                .iter()
                .any(|r| matches!(r, Refusal::Worse(row) if row.metric == "net-requests")),
            "ordinary metric regression must not be overwritten in cache: {col_rerun:?}"
        );
        Ok(())
    }
}
