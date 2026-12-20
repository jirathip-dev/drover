//! The ratchet role prompt: `roles/ratchet.md` (the shared head) plus `roles/<job>.md`, and the suite test of
//! the hedging rule that keeps both aimed at the whole goal (ADR §5, q6849).

/// The shared head of every ratchet job's prompt.
pub(crate) const HEAD: &str = include_str!("../../../../roles/ratchet.md");

/// The hedging rule, checked by the suite test below: a hedging word only beside the biggest idea, and no target
/// smaller than the whole goal.
#[cfg(test)]
mod tests {
    use super::*;

    /// Words that shrink an aim. A line may use one only beside the biggest idea.
    const HEDGES: [&str; 8] = [
        "small",
        "modest",
        "incremental",
        "minor",
        "slight",
        "marginal",
        "a bit",
        "a little",
    ];

    fn words(line: &str) -> Vec<String> {
        line.to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '%')
            .filter(|w| !w.is_empty())
            .map(|w| w.trim_end_matches('.').to_string())
            .collect()
    }

    /// A target smaller than the whole goal in `line`: a speedup under 100x or a share of the code under 50%, on a line
    /// that talks about a target, an aim or a goal.
    fn smaller_target(line: &str) -> Option<String> {
        let lower = line.to_ascii_lowercase();
        if !["target", "aim", "goal"].iter().any(|k| lower.contains(k)) {
            return None;
        }
        words(line).into_iter().find(|w| {
            let num = |s: &str| s.parse::<f64>().ok();
            w.strip_suffix('x').and_then(num).is_some_and(|x| x < 100.0)
                || w.strip_suffix('%').and_then(num).is_some_and(|p| p < 50.0)
        })
    }

    /// Each line of `text` that hedges (a hedging word, not beside the biggest idea) or sets a target smaller than the
    /// whole goal, with why.
    fn hedges(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let n = i + 1;
            let lower = line.to_ascii_lowercase();
            if !lower.contains("biggest idea") {
                let ws = words(line);
                let padded = format!(" {} ", ws.join(" "));
                for h in HEDGES {
                    if padded.contains(&format!(" {h} ")) {
                        out.push(format!(
                            "line {n}: hedging word `{h}` without the biggest idea beside it: {line}"
                        ));
                    }
                }
            }
            if let Some(t) = smaller_target(line) {
                out.push(format!("line {n}: target `{t}` is smaller than the whole goal: {line}"));
            }
        }
        out
    }

    use crate::ratchet::share::RATCHET_JOBS;

    fn roles_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../roles")
    }

    /// The suite rule: `roles/ratchet.md` and every `roles/<ratchet job>.md` aim at the whole goal.
    #[test]
    fn ratchet_role_prompts_never_hedge_or_aim_low() {
        assert_eq!(hedges(HEAD), Vec::<String>::new());
        for job in RATCHET_JOBS {
            let path = roles_dir().join(format!("{job}.md"));
            if let Ok(text) = std::fs::read_to_string(&path) {
                assert_eq!(hedges(&text), Vec::<String>::new(), "{}", path.display());
            }
        }
        for builtin in crate::ratchet::job::BUILTIN_JOBS {
            let path = roles_dir().join(format!("{}.md", builtin.name));
            assert!(path.is_file(), "missing built-in role prompt {}", path.display());
            assert!(!builtin.prompt.trim().is_empty(), "empty prompt for {}", builtin.name);
            assert_eq!(hedges(builtin.prompt), Vec::<String>::new(), "{}", builtin.name);
        }
        // The head says the whole goal, in order.
        let goal = HEAD.find("whole goal").unwrap_or(usize::MAX);
        let idea = HEAD.find("reach the whole goal on its own").unwrap_or(0);
        assert!(goal < idea, "the whole goal comes first");
        assert!(HEAD.contains("100x") && HEAD.contains("half the code"));
    }

    #[test]
    fn hedging_is_caught_unless_beside_the_biggest_idea() {
        assert_eq!(hedges("Make a modest improvement to status.").len(), 1);
        assert_eq!(hedges("An incremental step.\nTry a small, safe tweak.").len(), 2);
        assert_eq!(
            hedges("A small win after the biggest idea (#12) is started."),
            Vec::<String>::new()
        );
        assert_eq!(hedges("Smaller files are fine. Minority report."), Vec::<String>::new());
        assert_eq!(hedges("Aim for 10x this week.").len(), 1);
        assert_eq!(hedges("Target: cut 20% of the code.").len(), 1);
        assert_eq!(hedges("The goal is 100x; half the code (50%)."), Vec::<String>::new());
        // A number on a line that sets no target is no target.
        assert_eq!(hedges("Ideas of 10x or more queue ahead."), Vec::<String>::new());
    }
}
