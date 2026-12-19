/// Where an issue stands for the fold: still open, merged, or closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Open,
    Merged,
    Closed,
}

/// What an event may do to an ended issue: nothing (`Passive`), start it again (`Spawn`), undo its landing (`Unland`), or anything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum Class {
    Passive,
    Spawn,
    Unland,
    Other,
}

/// Whether the fold applies an event of `event`'s class to an issue in `phase`.
#[must_use]
pub fn admits(phase: Phase, event: Class) -> bool {
    matches!(
        (phase, event),
        (Phase::Open, Class::Spawn | Class::Unland | Class::Other)
            | (Phase::Merged, Class::Unland)
            | (Phase::Closed, Class::Spawn)
    )
}

#[cfg(test)]
mod tests;
