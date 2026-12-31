/// The whole speed goal: 100x.
pub const WHOLE_TIMES: f64 = 100.0;
pub(crate) const AHEAD_TIMES: f64 = 10.0;
/// The whole shrink goal: half the code (50%).
pub const WHOLE_PERCENT: f64 = 50.0;

/// Direction in which a ratchet metric improves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum Better {
    Lower,
    Higher,
}

/// Comparison verdict for a single metric against its base value and noise band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum MetricVerdict {
    Better,
    Flat,
    Worse,
}

/// Compare `head` against `base` with a band of `band_pct` percent of `|base|`, for a metric improving `better`.  Non-finite inputs or overflowed tolerance/delta fail closed to [`MetricVerdict::Worse`].
#[must_use]
pub fn compare_metric(base: f64, head: f64, band_pct: f64, better: Better) -> MetricVerdict {
    if ![base, head, band_pct].into_iter().all(f64::is_finite) {
        return MetricVerdict::Worse;
    }
    let tol = base.abs() * band_pct.max(0.0) / 100.0;
    let up = head - base;
    if !tol.is_finite() || !up.is_finite() {
        return MetricVerdict::Worse;
    }
    let (worse, improved) = match better {
        Better::Lower => (up > tol, up < -tol),
        Better::Higher => (up < -tol, up > tol),
    };
    if worse {
        MetricVerdict::Worse
    } else if improved {
        MetricVerdict::Better
    } else {
        MetricVerdict::Flat
    }
}

/// Aggregate refusal flags for a PR's ratchet check rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JudgeOutcome {
    pub refuse_worse: bool,
    pub refuse_flat: bool,
}

impl JudgeOutcome {
    /// Whether the PR passes the ratchet verdict check (neither worse nor unlinked flat).
    #[must_use]
    pub fn accepted(self) -> bool {
        !self.refuse_worse && !self.refuse_flat
    }
}

/// Inputs to the ratchet PR refusal summary decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct JudgeInput {
    /// A metric got worse, and the owner has not approved that for this PR.
    pub unapproved_worse: bool,
    pub any_better: bool,
    pub is_job_pr: bool,
    pub valid_idea_link: bool,
}

/// Decide whether a PR triggers `RATCHET_WORSE` and/or `RATCHET_FLAT`.
#[must_use]
pub fn judge_summary(input: JudgeInput) -> JudgeOutcome {
    JudgeOutcome {
        refuse_worse: input.unapproved_worse,
        refuse_flat: input.is_job_pr && !input.any_better && !input.valid_idea_link,
    }
}

/// A count before and after a PR.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CountDrop {
    pub base: f64,
    pub head: f64,
}

impl CountDrop {
    /// How many the PR takes away.
    #[must_use]
    pub fn lost(self) -> f64 {
        self.base - self.head
    }
}

/// Whether the owner's approval of `approved` also holds for `now`: not below the approved number, and not more lost.
#[must_use]
pub fn approval_covers(approved: CountDrop, now: CountDrop) -> bool {
    approved.lost().is_finite() && now.head >= approved.head && now.lost() <= approved.lost()
}

/// What a ratchet job's whole goal is measured in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum GoalKind {
    Times,
    Percent,
    All,
}

/// An idea's estimated share of its job's goal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShareKind {
    Times(f64),
    Percent(f64),
    All,
}

/// Whether `share` is in `goal`'s unit.
#[must_use]
pub fn share_fits(share: ShareKind, goal: GoalKind) -> bool {
    matches!(
        (share, goal),
        (ShareKind::Times(_), GoalKind::Times)
            | (ShareKind::Percent(_), GoalKind::Percent)
            | (ShareKind::All, GoalKind::All)
    )
}

/// Whether an idea of `share` is queued ahead of every other idea: 10x or more, half the code, or all.
#[must_use]
pub fn share_ahead(share: ShareKind) -> bool {
    match share {
        ShareKind::Times(x) => x >= AHEAD_TIMES,
        ShareKind::Percent(p) => p >= WHOLE_PERCENT,
        ShareKind::All => true,
    }
}

/// Whether `shares` together reach `goal`'s whole goal: speedups multiply to 100x, shrink percentages add to 50%, and any `all` reaches all. Shares in another unit count for nothing.
#[must_use]
pub fn reaches_goal(goal: GoalKind, shares: &[ShareKind]) -> bool {
    match goal {
        GoalKind::Times => {
            let mut product = 1.0_f64;
            for s in shares {
                if let ShareKind::Times(x) = *s {
                    product *= x;
                }
            }
            product >= WHOLE_TIMES
        }
        GoalKind::Percent => {
            let mut sum = 0.0_f64;
            for s in shares {
                if let ShareKind::Percent(p) = *s {
                    sum += p;
                }
            }
            sum >= WHOLE_PERCENT
        }
        GoalKind::All => {
            for s in shares {
                if matches!(s, ShareKind::All) {
                    return true;
                }
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_metric_handles_bounds_symmetry_and_non_finite_fail_closed() {
        assert_eq!(compare_metric(100.0, 100.0, 5.0, Better::Lower), MetricVerdict::Flat);
        assert_eq!(compare_metric(100.0, 105.0, 5.0, Better::Lower), MetricVerdict::Flat);
        assert_eq!(compare_metric(100.0, 95.0, 5.0, Better::Lower), MetricVerdict::Flat);
        assert_eq!(compare_metric(100.0, 105.1, 5.0, Better::Lower), MetricVerdict::Worse);
        assert_eq!(compare_metric(100.0, 94.9, 5.0, Better::Lower), MetricVerdict::Better);
        assert_eq!(compare_metric(100.0, 100.0, 5.0, Better::Higher), MetricVerdict::Flat);
        assert_eq!(compare_metric(100.0, 105.0, 5.0, Better::Higher), MetricVerdict::Flat);
        assert_eq!(compare_metric(100.0, 95.0, 5.0, Better::Higher), MetricVerdict::Flat);
        assert_eq!(compare_metric(100.0, 105.1, 5.0, Better::Higher), MetricVerdict::Better);
        assert_eq!(compare_metric(100.0, 94.9, 5.0, Better::Higher), MetricVerdict::Worse);
        assert_eq!(compare_metric(10.0, 10.1, -5.0, Better::Lower), MetricVerdict::Worse);
        assert_eq!(compare_metric(10.0, 10.0, -5.0, Better::Lower), MetricVerdict::Flat);
        assert_eq!(compare_metric(f64::NAN, 10.0, 0.0, Better::Lower), MetricVerdict::Worse);
        assert_eq!(compare_metric(10.0, f64::NAN, 0.0, Better::Lower), MetricVerdict::Worse);
        assert_eq!(compare_metric(0.0, 0.0, f64::NAN, Better::Lower), MetricVerdict::Worse);
        assert_eq!(
            compare_metric(0.0, 100.0, f64::INFINITY, Better::Lower),
            MetricVerdict::Worse
        );
        assert_eq!(
            compare_metric(10.0, f64::INFINITY, 5.0, Better::Higher),
            MetricVerdict::Worse
        );
        assert_eq!(
            compare_metric(f64::MAX, -f64::MAX, 0.0, Better::Lower),
            MetricVerdict::Worse
        );
        assert_eq!(
            compare_metric(f64::MAX, f64::MAX, 1000.0, Better::Lower),
            MetricVerdict::Worse
        );
    }

    #[test]
    fn judge_summary_enforces_worse_and_flat_refusals() {
        let mk = |unapproved_worse, any_better, is_job_pr, valid_idea_link| {
            judge_summary(JudgeInput {
                unapproved_worse,
                any_better,
                is_job_pr,
                valid_idea_link,
            })
        };
        let ok_non_job = mk(false, false, false, false);
        assert!(ok_non_job.accepted());
        assert!(!ok_non_job.refuse_worse && !ok_non_job.refuse_flat);

        let flat_job = mk(false, false, true, false);
        assert!(!flat_job.accepted());
        assert!(!flat_job.refuse_worse && flat_job.refuse_flat);

        assert!(mk(false, true, true, false).accepted());
        assert!(mk(false, false, true, true).accepted());

        let worse_linked = mk(true, true, true, true);
        assert!(!worse_linked.accepted());
        assert!(worse_linked.refuse_worse && !worse_linked.refuse_flat);

        let worse_and_flat = mk(true, false, true, false);
        assert!(!worse_and_flat.accepted());
        assert!(worse_and_flat.refuse_worse && worse_and_flat.refuse_flat);
    }

    #[test]
    fn an_approval_covers_its_number_and_nothing_below_it() {
        let drop = |base, head| CountDrop { base, head };
        let approved = drop(30.0, 8.0);
        for (now, covered) in [
            (drop(30.0, 8.0), true),
            (drop(30.0, 9.0), true),
            (drop(33.0, 11.0), true),
            (drop(30.0, 7.0), false),
            (drop(33.0, 8.0), false),
            (drop(f64::NAN, 8.0), false),
            (drop(30.0, f64::NAN), false),
        ] {
            assert_eq!(approval_covers(approved, now), covered, "{now:?}");
        }
        assert!(!approval_covers(drop(f64::INFINITY, 8.0), drop(30.0, 8.0)));
    }

    #[test]
    fn share_fits_ahead_and_reaches_goal_laws() {
        assert!(share_fits(ShareKind::Times(10.0), GoalKind::Times));
        assert!(!share_fits(ShareKind::Times(10.0), GoalKind::Percent));
        assert!(share_fits(ShareKind::Percent(50.0), GoalKind::Percent));
        assert!(!share_fits(ShareKind::Percent(50.0), GoalKind::All));
        assert!(share_fits(ShareKind::All, GoalKind::All));
        assert!(!share_fits(ShareKind::All, GoalKind::Times));

        assert!(share_ahead(ShareKind::Times(10.0)));
        assert!(!share_ahead(ShareKind::Times(9.9)));
        assert!(share_ahead(ShareKind::Percent(50.0)));
        assert!(!share_ahead(ShareKind::Percent(49.9)));
        assert!(share_ahead(ShareKind::All));

        assert!(!reaches_goal(GoalKind::Times, &[ShareKind::Times(40.0)]));
        assert!(reaches_goal(
            GoalKind::Times,
            &[ShareKind::Times(40.0), ShareKind::Times(2.5)]
        ));
        assert!(!reaches_goal(
            GoalKind::Times,
            &[ShareKind::Percent(100.0), ShareKind::All]
        ));

        assert!(!reaches_goal(GoalKind::Percent, &[ShareKind::Percent(49.9)]));
        assert!(reaches_goal(
            GoalKind::Percent,
            &[ShareKind::Percent(30.0), ShareKind::Percent(20.0)]
        ));
        assert!(!reaches_goal(
            GoalKind::Percent,
            &[ShareKind::Times(200.0), ShareKind::All]
        ));

        assert!(!reaches_goal(GoalKind::All, &[]));
        assert!(!reaches_goal(
            GoalKind::All,
            &[ShareKind::Times(200.0), ShareKind::Percent(100.0)]
        ));
        assert!(reaches_goal(GoalKind::All, &[ShareKind::All]));
    }
}
