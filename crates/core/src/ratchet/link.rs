//! `Idea: #N` and `Whole goal:` under a PR body's `## Biggest idea` (ADR §3 and §5), and their checks against
//! the ideas `drover ratchet file` recorded.

use super::share::{reaches_goal, Goal, Share};
use super::verdict::BadLink;
use std::collections::BTreeMap;

/// The `Whole goal:` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WholeGoal {
    /// `Whole goal: #N …`: the idea, and any companion ideas `#M` the line names after it.
    Idea { issue: u64, with: Vec<u64> },
    /// `Whole goal: not possible: …` with the measured reason: a fenced command and a fenced output.
    NotPossible { command: String, output: String },
}

/// What a PR body's `## Biggest idea` section says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Section {
    /// `Idea: #N`: this PR is a slice or measured spike of idea `#N`.
    pub idea: Option<u64>,
    /// `None`: no `Whole goal:` line. `Some(Err)`: one that does not parse, and why.
    pub whole_goal: Option<Result<WholeGoal, String>>,
}

/// The issue numbers `#N` in `text`, in order.
fn refs(text: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find('#') {
        let after = rest.get(i + 1..).unwrap_or_default();
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(n) = digits.parse::<u64>() {
            out.push(n);
        }
        rest = after;
    }
    out
}

/// The lines of the `## Biggest idea` section of `body`, or `None` when it has none.
fn section_lines(body: &str) -> Option<Vec<&str>> {
    let mut lines = body.lines();
    lines.find(|l| {
        let t = l.trim();
        t.starts_with("## ") && t.trim_start_matches('#').trim().eq_ignore_ascii_case("biggest idea")
    })?;
    Some(lines.take_while(|l| !l.trim_start().starts_with("## ")).collect())
}

/// The fenced blocks in `lines`, each block's text.
fn fenced(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<Vec<&str>> = None;
    for l in lines {
        if l.trim_start().starts_with("```") {
            match cur.take() {
                Some(block) => out.push(block.join("\n")),
                None => cur = Some(Vec::new()),
            }
        } else if let Some(block) = cur.as_mut() {
            block.push(l);
        }
    }
    out
}

fn after_label<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    let t = line.trim().trim_start_matches(['-', '*', ' ']);
    let head = t.get(..label.len())?;
    head.eq_ignore_ascii_case(label)
        .then(|| t.get(label.len()..).unwrap_or_default().trim())
}

/// Parse the `## Biggest idea` section of a PR body.
pub(crate) fn parse(body: &str) -> Section {
    let Some(lines) = section_lines(body) else {
        return Section::default();
    };
    let mut out = Section::default();
    for (i, line) in lines.iter().enumerate() {
        if let Some(rest) = after_label(line, "Idea:") {
            if out.idea.is_none() {
                out.idea = refs(rest).first().copied().filter(|_| rest.starts_with('#'));
            }
        } else if let Some(rest) = after_label(line, "Whole goal:") {
            if out.whole_goal.is_some() {
                continue;
            }
            let lower = rest.to_ascii_lowercase();
            out.whole_goal = Some(if lower.starts_with("not possible") {
                let blocks = fenced(lines.get(i + 1..).unwrap_or_default());
                match (blocks.first(), blocks.get(1)) {
                    (Some(c), Some(o)) if !c.trim().is_empty() && !o.trim().is_empty() => Ok(WholeGoal::NotPossible {
                        command: c.trim().to_string(),
                        output: o.trim().to_string(),
                    }),
                    _ => Err(
                        "`Whole goal: not possible:` needs the measured reason: a fenced command, then its \
                              fenced output"
                            .into(),
                    ),
                }
            } else if rest.starts_with('#') {
                let all = refs(rest);
                match all.split_first() {
                    Some((issue, with)) => Ok(WholeGoal::Idea {
                        issue: *issue,
                        with: with.to_vec(),
                    }),
                    None => Err(format!("`Whole goal: {rest}` names no idea issue")),
                }
            } else {
                Err(format!(
                    "`Whole goal: {rest}` must be `#N` (a filed idea) or `not possible:` with a measured reason"
                ))
            });
        }
    }
    out
}

/// One idea `drover ratchet file` filed: its job and share.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Idea {
    pub job: String,
    pub share: Share,
}

/// The ideas filed on one repo, by issue, from its `ratchet-filed` events.
pub(crate) type Ideas = BTreeMap<u64, Idea>;

/// How a PR is linked to an idea: `Ok(Some(job))` a good link (a slice or spike of an idea of `job`, or the idea
/// issue's own PR), `Ok(None)` no link, `Err` a link that does not count.
pub(crate) fn link(
    section: &Section,
    issue: u64,
    ideas: &Ideas,
    elsewhere: impl Fn(u64) -> bool,
) -> Result<Option<(u64, String)>, BadLink> {
    if let Some(own) = ideas.get(&issue) {
        return Ok(Some((issue, own.job.clone())));
    }
    let Some(n) = section.idea else {
        return Ok(None);
    };
    match ideas.get(&n) {
        Some(idea) => Ok(Some((n, idea.job.clone()))),
        None if elsewhere(n) => Err(BadLink::OtherFleet(n)),
        None => Err(BadLink::NotAnIdea(n)),
    }
}

/// `RATCHET_AIM` for a ratchet job `job`'s PR: `Err(why)` unless its `Whole goal:` line names a filed idea of `job`
/// that, alone or with the companions it names, reaches the whole goal, and that idea is started (`started`) or
/// this PR is a slice of it; or says `not possible:` with a fenced command and output.
pub(crate) fn aim(job: &str, section: &Section, ideas: &Ideas, started: impl Fn(u64) -> bool) -> Result<(), String> {
    let Some(goal) = Goal::of(job) else {
        return Ok(());
    };
    let line = match &section.whole_goal {
        None => {
            return Err(format!(
                "{job}'s PR has no `Whole goal:` line under `## Biggest idea`: name a filed idea that reaches the \
                 whole goal ({}), or `not possible:` with a fenced command and its output",
                goal.whole()
            ))
        }
        Some(Err(why)) => return Err(why.clone()),
        Some(Ok(line)) => line,
    };
    let WholeGoal::Idea { issue, with } = line else {
        return Ok(());
    };
    let mut shares = Vec::new();
    for n in std::iter::once(issue).chain(with) {
        match ideas.get(n) {
            Some(idea) if idea.job == job => shares.push(idea.share),
            Some(idea) => return Err(format!("`Whole goal: #{n}` is an idea of {}, not {job}", idea.job)),
            None => {
                return Err(format!(
                    "`Whole goal: #{n}` is not an idea filed with `drover ratchet file --kind idea` for {job}"
                ))
            }
        }
    }
    if !reaches_goal(goal, &shares) {
        let list = shares.iter().map(ToString::to_string).collect::<Vec<_>>().join(" × ");
        return Err(format!(
            "`Whole goal: #{issue}` is a {list} idea; {job}'s goal is {} (name companion ideas on the line that reach it)",
            goal.whole()
        ));
    }
    if section.idea != Some(*issue) && !started(*issue) {
        return Err(format!(
            "`Whole goal: #{issue}` is not started: land its first slice or a measured spike (`Idea: #{issue}`) before \
             a small win"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ideas() -> Ideas {
        let idea = |job: &str, share| Idea { job: job.into(), share };
        [
            (3321, idea("speed-app", Share::Times(40.0))),
            (3322, idea("speed-app", Share::Times(3.0))),
            (3323, idea("speed-app", Share::Times(120.0))),
            (3330, idea("shrink", Share::Percent(60.0))),
        ]
        .into_iter()
        .collect()
    }

    const README_BODY: &str = "Fixes #3320\n\n## Biggest idea\nWhole goal: #3321 (drive: projections in state.db, \
        est. 40x on drive-pass-ms; with #3322 the 100x)\nIdea: #3321. This PR: slice 1, the projection table.\n\n\
        ## For humans\nx\n";

    #[test]
    fn the_readme_body_parses_and_reaches_the_goal_with_its_companion() {
        let s = parse(README_BODY);
        assert_eq!(s.idea, Some(3321));
        assert_eq!(
            s.whole_goal,
            Some(Ok(WholeGoal::Idea {
                issue: 3321,
                with: vec![3322]
            }))
        );
        assert_eq!(aim("speed-app", &s, &ideas(), |_| false), Ok(()));
    }

    #[test]
    fn a_pr_without_a_valid_whole_goal_line_is_refused_ratchet_aim() {
        let none = parse("## Biggest idea\nIdea: #3321\n");
        assert!(aim("speed-app", &none, &ideas(), |_| true).is_err_and(|e| e.contains("no `Whole goal:` line")));
        let no_section = parse("Fixes #1");
        assert!(aim("speed-app", &no_section, &ideas(), |_| true).is_err());
        // 40x alone is not 100x.
        let alone = parse("## Biggest idea\nWhole goal: #3321\nIdea: #3321\n");
        let err = aim("speed-app", &alone, &ideas(), |_| true).err().unwrap_or_default();
        assert!(err.contains("is a 40x idea; speed-app's goal is 100x"), "{err}");
        // An unfiled or other job's idea.
        let unfiled = parse("## Biggest idea\nWhole goal: #9\n");
        assert!(aim("speed-app", &unfiled, &ideas(), |_| true).is_err());
        let other = parse("## Biggest idea\nWhole goal: #3330\n");
        assert!(aim("speed-app", &other, &ideas(), |_| true).is_err_and(|e| e.contains("idea of shrink")));
        // A small win needs the big idea started first.
        let small = parse("## Biggest idea\nWhole goal: #3323\n");
        assert!(aim("speed-app", &small, &ideas(), |_| false).is_err_and(|e| e.contains("not started")));
        assert_eq!(aim("speed-app", &small, &ideas(), |n| n == 3323), Ok(()));
        // Not possible needs the command and its output, fenced.
        let bare = parse("## Biggest idea\nWhole goal: not possible: it is already instant\n");
        assert!(aim("speed-app", &bare, &ideas(), |_| true).is_err());
        let measured =
            parse("## Biggest idea\nWhole goal: not possible:\n```\ndrover bench status\n```\n```\n0.2 ms\n```\n");
        assert_eq!(aim("speed-app", &measured, &ideas(), |_| false), Ok(()));
        let junk = parse("## Biggest idea\nWhole goal: make it faster\n");
        assert!(aim("speed-app", &junk, &ideas(), |_| true).is_err());
    }

    #[test]
    fn idea_links_count_only_for_filed_ideas_of_this_repo() {
        let linked = parse("## Biggest idea\nIdea: #3321\n");
        assert_eq!(
            link(&linked, 50, &ideas(), |_| false),
            Ok(Some((3321, "speed-app".into())))
        );
        // The idea issue's own PR is linked by construction.
        assert_eq!(
            link(&Section::default(), 3330, &ideas(), |_| false),
            Ok(Some((3330, "shrink".into())))
        );
        assert_eq!(link(&Section::default(), 50, &ideas(), |_| false), Ok(None));
        let bad = parse("## Biggest idea\nIdea: #77\n");
        assert_eq!(link(&bad, 50, &ideas(), |_| false), Err(BadLink::NotAnIdea(77)));
        assert_eq!(link(&bad, 50, &ideas(), |n| n == 77), Err(BadLink::OtherFleet(77)));
        // `Idea:` outside the section does not count.
        assert_eq!(parse("Idea: #3321\n## Biggest idea\n").idea, None);
    }
}
