use core::fmt;
use core::str::FromStr;

/// A commit id, parsed once from 40 hex digits in either case.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(all(kani, feature = "deep"), derive(kani::Arbitrary))]
pub struct Sha {
    hi: u128,
    lo: u32,
}

#[cfg(all(kani, not(feature = "deep")))]
impl kani::Arbitrary for Sha {
    fn any() -> Self {
        Sha {
            hi: 0,
            lo: kani::any_where(|lo: &u32| *lo < 8),
        }
    }
}

impl FromStr for Sha {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        if s.len() != 40 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(());
        }
        let (hi, lo) = s.split_at_checked(32).ok_or(())?;
        Ok(Sha {
            hi: u128::from_str_radix(hi, 16).map_err(|_| ())?,
            lo: u32::from_str_radix(lo, 16).map_err(|_| ())?,
        })
    }
}

impl fmt::Display for Sha {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:032x}{:08x}", self.hi, self.lo)
    }
}

/// One verdict: the head it was given at, its check stage's index, and whether it is a PASS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Verdict {
    pub at: Sha,
    pub stage: u8,
    pub pass: bool,
}

/// Why a merge may happen: an issue's reviewed PR, or drover's own revert of a fast-first landing.
#[derive(Clone, Copy, Debug)]
pub enum Evidence<'a> {
    Reviewed {
        updates: &'a [Sha],
        verdicts: &'a [Verdict],
        stages: u8,
        ci_green: bool,
    },
    Revert {
        ours: bool,
        fast_green: bool,
    },
}

/// Everything the merge decision reads, filled at the edge.
#[derive(Clone, Copy, Debug)]
pub struct Facts<'a> {
    pub base: &'a [u8],
    pub integration: &'a [u8],
    pub head: Sha,
    pub evidence: Evidence<'a>,
}

/// Why a merge is refused, in the order `grant` checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    MainTarget,
    BaseMismatch,
    NoVerdict,
    StaleVerdict { stage: Option<u8> },
    VerdictFail { stage: Option<u8> },
    CiNotGreen,
    NotOurRevert,
    RevertNotGreen,
}

/// The grant to merge one head; only `grant` makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MayMerge {
    head: Sha,
}

impl MayMerge {
    /// The head the merge must pin.
    #[must_use]
    pub fn head(&self) -> Sha {
        self.head
    }
}

/// `main` or `master`: a branch drover never merges into.
#[must_use]
pub fn is_main(branch: &[u8]) -> bool {
    branch == b"main" || branch == b"master"
}

/// The whole merge decision: the grant for `facts.head`, or the first reason it is refused.
pub fn grant(facts: &Facts) -> Result<MayMerge, Refused> {
    if is_main(facts.integration) || is_main(facts.base) {
        return Err(Refused::MainTarget);
    }
    if facts.base != facts.integration {
        return Err(Refused::BaseMismatch);
    }
    match facts.evidence {
        Evidence::Revert { ours: false, .. } => return Err(Refused::NotOurRevert),
        Evidence::Revert { fast_green: false, .. } => return Err(Refused::RevertNotGreen),
        Evidence::Revert { .. } => {}
        Evidence::Reviewed {
            updates,
            verdicts,
            stages,
            ci_green,
        } => {
            reviewed(facts.head, updates, verdicts, stages)?;
            if !ci_green {
                return Err(Refused::CiNotGreen);
            }
        }
    }
    Ok(MayMerge { head: facts.head })
}

fn reviewed(head: Sha, updates: &[Sha], verdicts: &[Verdict], stages: u8) -> Result<(), Refused> {
    if verdicts.is_empty() {
        return Err(Refused::NoVerdict);
    }
    let mut at_head = None;
    for v in verdicts {
        if v.at == head {
            at_head = Some(v.pass);
        }
    }
    let updates = if at_head.is_some() {
        updates.get(..0).unwrap_or(updates)
    } else {
        updates
    };
    let mut latest = at_head.map(|pass| (0, pass));
    let mut first_bad = None;
    for stage in 0..stages {
        let near = nearest(head, updates, verdicts, stage);
        if let (None, Some((i, pass))) = (at_head, near) {
            if latest.is_none_or(|(best, _)| i >= best) {
                latest = Some((i, pass));
            }
        }
        if first_bad.is_none() {
            first_bad = match near {
                None => Some(Refused::StaleVerdict { stage: Some(stage) }),
                Some((_, false)) => Some(Refused::VerdictFail { stage: Some(stage) }),
                Some((_, true)) => None,
            };
        }
    }
    match latest {
        None => Err(Refused::StaleVerdict { stage: None }),
        Some((_, false)) => Err(Refused::VerdictFail { stage: None }),
        Some((_, true)) => first_bad.map_or(Ok(()), Err),
    }
}

fn latest_at(verdicts: &[Verdict], at: Sha, stage: u8) -> Option<bool> {
    let mut pass = None;
    for v in verdicts {
        if v.at == at && v.stage == stage {
            pass = Some(v.pass);
        }
    }
    pass
}

fn nearest(head: Sha, updates: &[Sha], verdicts: &[Verdict], stage: u8) -> Option<(usize, bool)> {
    if let Some(pass) = latest_at(verdicts, head, stage) {
        return Some((0, pass));
    }
    let mut i = 0;
    for at in updates {
        i += 1;
        if let Some(pass) = latest_at(verdicts, *at, stage) {
            return Some((i, pass));
        }
    }
    None
}

#[cfg(test)]
mod tests;
