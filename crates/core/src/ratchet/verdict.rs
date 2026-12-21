//! The one place a "worse" is decided (ADR §2–3). Pure: merge, the check part and the weekly run share it.

use super::recipe::Better;
use serde::{Deserialize, Serialize};
use std::fmt;

/// One metric of the `ratchet` check part at a PR head: medians of interleaved runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub job: String,
    pub metric: String,
    pub unit: String,
    pub better: Better,
    pub base: f64,
    pub head: f64,
    /// `max(noise_pct, base IQR / median × 100)`.
    pub band_pct: f64,
    pub runs: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Verdict {
    Better,
    Flat,
    Worse,
}

/// `head` against `base` with a band of `band_pct` percent of `|base|`, for a metric improving `better`.
pub(crate) fn compare(base: f64, head: f64, band_pct: f64, better: Better) -> Verdict {
    let dir = match better {
        Better::Lower => drover_laws::ratchet::Better::Lower,
        Better::Higher => drover_laws::ratchet::Better::Higher,
    };
    match drover_laws::ratchet::compare_metric(base, head, band_pct, dir) {
        drover_laws::ratchet::MetricVerdict::Better => Verdict::Better,
        drover_laws::ratchet::MetricVerdict::Flat => Verdict::Flat,
        drover_laws::ratchet::MetricVerdict::Worse => Verdict::Worse,
    }
}

/// The verdict of one row.
pub(crate) fn verdict(row: &Row) -> Verdict {
    compare(row.base, row.head, row.band_pct, row.better)
}

/// Why an `Idea: #N` link does not count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum BadLink {
    /// `#N` was never filed by `drover ratchet file --kind idea` on this repo.
    NotAnIdea(u64),
    /// `#N` is an idea of another repo.
    OtherFleet(u64),
}

impl fmt::Display for BadLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnIdea(n) => write!(f, "#{n} is not an idea `drover ratchet file` filed on this repo"),
            Self::OtherFleet(n) => write!(f, "#{n} is an idea of another repo"),
        }
    }
}

/// A red `ratchet` check part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Refusal {
    /// `RATCHET_WORSE`: a metric past its band in the wrong direction.
    Worse(Row),
    /// `RATCHET_FLAT`: a ratchet job's PR moved no metric past its band and names no idea.
    Flat {
        job: String,
        rows: Vec<Row>,
        link: Option<BadLink>,
    },
    /// `RATCHET_AIM`: the PR body's `Whole goal:` line is missing or does not reach the job's goal.
    Aim(String),
    /// `NO_BASELINE`: a `playbook = perf` issue's PR has no ratchet row at its head.
    NoBaseline(String),
    /// `OWNER_APPROVE`: a PR's `[law]` gate list change was rejected or lacks owner approval.
    OwnerApprove(String),
}

impl Refusal {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Worse(_) => "RATCHET_WORSE",
            Self::Flat { .. } => "RATCHET_FLAT",
            Self::Aim(_) => "RATCHET_AIM",
            Self::NoBaseline(_) => "NO_BASELINE",
            Self::OwnerApprove(_) => "OWNER_APPROVE",
        }
    }
}

fn num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

fn change(r: &Row) -> String {
    if r.base == 0.0 {
        return "from 0".into();
    }
    format!(
        "{:+.1}%, band {}%",
        (r.head - r.base) / r.base.abs() * 100.0,
        num(r.band_pct)
    )
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "REFUSED {}: ", self.code())?;
        match self {
            Self::Worse(r) => write!(
                f,
                "{} {} → {} {} ({})",
                r.metric,
                num(r.base),
                num(r.head),
                r.unit,
                change(r)
            ),
            Self::Flat { job, rows, link } => {
                let moved: Vec<String> = rows
                    .iter()
                    .map(|r| format!("{} {} → {}", r.metric, num(r.base), num(r.head)))
                    .collect();
                let moved = if moved.is_empty() {
                    "no metric measured".into()
                } else {
                    moved.join(", ")
                };
                write!(f, "{job}'s PR moved no metric past its band ({moved})")?;
                match link {
                    Some(bad) => write!(f, " and its `Idea:` link does not count: {bad}"),
                    None => write!(
                        f,
                        " and names no idea: a slice or spike of a filed idea says `Idea: #N` under `## Biggest idea`"
                    ),
                }
            }
            Self::Aim(why) | Self::NoBaseline(why) | Self::OwnerApprove(why) => f.write_str(why),
        }
    }
}

/// The refusals for one PR's rows. `job_pr`: a ratchet job's own PR, which must move a metric unless it is
/// linked to an idea (`link`: `Ok(true)` a good `Idea: #N` link, `Ok(false)` none, `Err` a bad one).
pub(crate) fn judge(rows: &[Row], job: Option<&str>, link: &Result<bool, BadLink>) -> Vec<Refusal> {
    let worse_rows: Vec<Refusal> = rows
        .iter()
        .filter(|r| verdict(r) == Verdict::Worse)
        .cloned()
        .map(Refusal::Worse)
        .collect();
    let any_better = rows.iter().any(|r| verdict(r) == Verdict::Better);
    let outcome = drover_laws::ratchet::judge_summary(drover_laws::ratchet::JudgeInput {
        has_worse: !worse_rows.is_empty(),
        any_better,
        is_job_pr: job.is_some(),
        valid_idea_link: link == &Ok(true),
    });
    if outcome.accepted() {
        return Vec::new();
    }
    let mut out = if outcome.refuse_worse { worse_rows } else { Vec::new() };
    if outcome.refuse_flat {
        if let Some(job) = job {
            out.push(Refusal::Flat {
                job: job.to_string(),
                rows: rows.iter().filter(|r| r.job == job).cloned().collect(),
                link: link.clone().err(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(base: f64, head: f64, band: f64, better: Better) -> Row {
        Row {
            job: "speed-app".into(),
            metric: "idle-pass-mem".into(),
            unit: "MB".into(),
            better,
            base,
            head,
            band_pct: band,
            runs: 5,
        }
    }

    fn flip(v: Verdict) -> Verdict {
        match v {
            Verdict::Better => Verdict::Worse,
            Verdict::Worse => Verdict::Better,
            Verdict::Flat => Verdict::Flat,
        }
    }

    /// Laws: the verdict is monotone in the head and symmetric in `Better`, over a grid of bases, heads and bands.
    #[test]
    fn verdict_is_monotone_in_head_and_symmetric_in_better() {
        let values: Vec<f64> = (-40..=40).map(|i| f64::from(i) * 0.5).collect();
        for &base in &values {
            for band in [0.0, 1.0, 3.0, 25.0] {
                let mut last = Verdict::Better;
                for &head in &values {
                    let lower = compare(base, head, band, Better::Lower);
                    assert!(lower >= last, "not monotone: base {base} band {band} head {head}");
                    last = lower;
                    assert_eq!(
                        flip(lower),
                        compare(base, head, band, Better::Higher),
                        "{base} {head} {band}"
                    );
                }
                assert_eq!(compare(base, base, band, Better::Lower), Verdict::Flat);
            }
        }
    }

    #[test]
    fn a_worse_metric_is_refused_ratchet_worse() {
        let worse = row(9.8, 11.2, 3.0, Better::Lower);
        let refusals = judge(std::slice::from_ref(&worse), None, &Ok(false));
        assert_eq!(refusals, vec![Refusal::Worse(worse)]);
        let text = refusals.first().map_or_default(ToString::to_string);
        assert_eq!(
            text,
            "REFUSED RATCHET_WORSE: idle-pass-mem 9.80 → 11.20 MB (+14.3%, band 3%)"
        );
        // Within the band is flat, not worse.
        assert_eq!(judge(&[row(9.8, 10.0, 3.0, Better::Lower)], None, &Ok(false)), vec![]);
    }

    #[test]
    fn a_flat_job_pr_is_refused_unless_linked_to_an_idea() {
        let flat = row(96_412.0, 96_410.0, 0.5, Better::Lower);
        let rows = std::slice::from_ref(&flat);
        let refused = judge(rows, Some("speed-app"), &Ok(false));
        assert_eq!(refused.first().map(Refusal::code), Some("RATCHET_FLAT"), "{refused:?}");
        assert_eq!(judge(rows, Some("speed-app"), &Ok(true)), vec![]);
        let bad = judge(rows, Some("speed-app"), &Err(BadLink::NotAnIdea(7)));
        assert!(
            bad.first()
                .map_or_default(ToString::to_string)
                .contains("#7 is not an idea"),
            "{bad:?}"
        );
        // A better metric needs no link.
        assert_eq!(
            judge(&[row(100.0, 50.0, 3.0, Better::Lower)], Some("speed-app"), &Ok(false)),
            vec![]
        );
        // A linked PR is still never allowed worse.
        let worse = judge(&[row(100.0, 150.0, 3.0, Better::Lower)], Some("speed-app"), &Ok(true));
        assert_eq!(worse.iter().map(Refusal::code).collect::<Vec<_>>(), ["RATCHET_WORSE"]);
    }
}
