//! `drover lessons check`: the repo's `.drover/rules.md` and `.drover/lessons/*.md` stay short and enforced.
//!
//! Each rule is one dash-led list line that names its enforcer, `(enforced by: <check>)` or `(enforced by: none)`; a file
//! is at most [`MAX_LINES`] lines. A rule may carry a runnable check:
//! `- don't X (enforced by: <name> 'cmd', shadow since YYYY-MM-DD)` (or `active since`), with the command
//! between backticks where the quotes are here. With `run`, each
//! check runs with `sh -c` at the repo root: a failing `active` check fails the report, a failing `shadow` one
//! is only reported as would-fail. Those commands come from the repo itself and run as the caller, so `run` is only
//! for a checkout whose `.drover/` you trust.
//!
//! Lane prompts get the lesson text too, at most [`MAX_PROMPT_BYTES`] of it in all.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Lines a rules or lesson file may have: past it, delete the rules a check now enforces.
pub(crate) const MAX_LINES: usize = 30;
/// The lessons folder, relative to the repo root.
pub(crate) const LESSONS_DIR: &str = crate::needs::path(crate::needs::Need::LessonsDir);
/// The rules file, relative to the repo root.
pub(crate) const RULES_FILE: &str = crate::needs::path(crate::needs::Need::RulesMd);
/// Lesson text, in bytes across all files, that goes into one lane prompt; past it the text is cut with a note.
pub(crate) const MAX_PROMPT_BYTES: usize = 8 * 1024;
/// Output kept of a failing check.
const OUTPUT_TAIL: usize = 2000;

/// A runnable check a rule line carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonCheck {
    /// 1-based line in its file.
    pub line: usize,
    pub name: String,
    pub cmd: String,
    /// `active since` (fails the report) vs `shadow since` (reported only).
    pub active: bool,
    pub since: String,
}

/// How one check ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Pass,
    Fail,
    WouldFail,
    NotRun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub check: LessonCheck,
    pub outcome: Outcome,
    /// The tail of a failing check's output.
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReport {
    pub path: PathBuf,
    pub problems: Vec<String>,
    pub checks: Vec<CheckResult>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonReport {
    pub files: Vec<FileReport>,
    /// No format problem and no failing active check.
    pub ok: bool,
}

/// The checks named on rule lines of `text`.
#[must_use]
pub fn checks(text: &str) -> Vec<LessonCheck> {
    text.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            // Everything comes from the enforcer clause only, so backticks in the rule's prose don't count.
            let clause = l.split_once("enforced by: ")?.1;
            let (active, rest) = clause
                .split_once("shadow since ")
                .map(|x| (false, x.1))
                .or_else(|| clause.split_once("active since ").map(|x| (true, x.1)))?;
            let name = clause.split([' ', '`', ',', ')']).next()?;
            let cmd = clause.split('`').nth(1).filter(|c| !c.trim().is_empty())?;
            let since = rest.get(..10)?;
            (!name.is_empty()).then(|| LessonCheck {
                line: i + 1,
                name: name.to_string(),
                cmd: cmd.to_string(),
                active,
                since: since.to_string(),
            })
        })
        .collect()
}

/// Format problems of one rules or lesson file; `lesson` adds the lesson-only rule that it has a rule line.
#[must_use]
pub(crate) fn lint(text: &str, lesson: bool) -> Vec<String> {
    let unenforced = |l: &str| {
        let named = l.split_once("(enforced by: ").map(|x| x.1.trim_start());
        !named.is_some_and(|n| !n.is_empty() && !n.starts_with(')'))
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut bad: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with("- ") && unenforced(l))
        .map(|(i, _)| {
            format!(
                "line {} names no enforcer: end it `(enforced by: <check>)` or `(enforced by: none)`",
                i + 1
            )
        })
        .collect();
    if lines.len() > MAX_LINES {
        bad.push(format!(
            "{} lines, over {MAX_LINES}: delete the rules a check now enforces",
            lines.len()
        ));
    }
    if lesson && !lines.iter().any(|l| l.starts_with("- ")) {
        bad.push("no rule line: a lesson is `- <rule> (enforced by: <check>)`".into());
    }
    for c in checks(text) {
        if crate::host::parse_rfc3339(&c.since).is_none() {
            bad.push(format!("line {}: `since {}` is not a YYYY-MM-DD date", c.line, c.since));
        }
    }
    bad
}

/// Whether `name` is a lesson file name: `[a-z0-9-]+.md`.
fn lesson_name_ok(name: &str) -> bool {
    name.strip_suffix(".md").is_some_and(|stem| {
        !stem.is_empty()
            && stem
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    })
}

/// The rules file and every lesson file of the repo at `root`, in order, with whether each is a lesson.
/// The rules and lesson files found (each with whether it is a lesson), and reports for misnamed lesson files.
type Found = (Vec<(PathBuf, bool)>, Vec<FileReport>);

fn lesson_files(root: &Path) -> Result<Found> {
    let mut files = Vec::new();
    let mut misnamed = Vec::new();
    let rules = root.join(RULES_FILE);
    if rules.is_file() {
        files.push((rules, false));
    }
    let dir = root.join(LESSONS_DIR);
    if dir.is_dir() {
        let mut found: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file())
            .collect();
        found.sort();
        for p in found {
            let name = p
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            if lesson_name_ok(&name) {
                files.push((p, true));
            } else {
                misnamed.push(FileReport {
                    path: p,
                    problems: vec!["a lesson file is named `<kebab-case>.md`".into()],
                    checks: vec![],
                });
            }
        }
    }
    Ok((files, misnamed))
}

fn run_check(root: &Path, check: &LessonCheck) -> (bool, String) {
    match Command::new("sh").arg("-c").arg(&check.cmd).current_dir(root).output() {
        Ok(out) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let skip = text.chars().count().saturating_sub(OUTPUT_TAIL);
            (out.status.success(), text.chars().skip(skip).collect())
        }
        Err(e) => (false, format!("could not run sh: {e}")),
    }
}

/// Check the repo at `root`; with `run`, run every rule's check command too.
pub fn check_repo(root: &Path, run: bool) -> Result<LessonReport> {
    let (files, misnamed) = lesson_files(root)?;
    let mut report = LessonReport {
        files: misnamed,
        ok: true,
    };
    for (path, lesson) in files {
        let text = std::fs::read_to_string(&path)?;
        let problems = lint(&text, lesson);
        let results = checks(&text)
            .into_iter()
            .map(|check| {
                if !run {
                    return CheckResult {
                        check,
                        outcome: Outcome::NotRun,
                        output: String::new(),
                    };
                }
                let (passed, output) = run_check(root, &check);
                let outcome = match (passed, check.active) {
                    (true, _) => Outcome::Pass,
                    (false, true) => Outcome::Fail,
                    (false, false) => Outcome::WouldFail,
                };
                CheckResult {
                    check,
                    outcome,
                    output: if passed { String::new() } else { output },
                }
            })
            .collect();
        report.files.push(FileReport {
            path,
            problems,
            checks: results,
        });
    }
    report.ok = report
        .files
        .iter()
        .all(|f| f.problems.is_empty() && f.checks.iter().all(|c| c.outcome != Outcome::Fail));
    Ok(report)
}

/// Every lesson file's text, by file stem, for lane prompts: at most [`MAX_PROMPT_BYTES`] in all, the file that
/// crosses it cut with a note and later files dropped (named in that note), so a repo can't bloat every prompt.
#[must_use]
pub fn load(root: &Path) -> Vec<(String, String)> {
    let Ok((files, _)) = lesson_files(root) else {
        return Vec::new();
    };
    let all: Vec<(String, String)> = files
        .into_iter()
        .filter(|(_, lesson)| *lesson)
        .filter_map(|(p, _)| {
            let stem = p.file_stem()?.to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&p).ok().filter(|t| !t.trim().is_empty())?;
            Some((stem, text))
        })
        .collect();
    cap_lessons(all, MAX_PROMPT_BYTES)
}

/// `lessons` cut to `budget` bytes of text in all.
fn cap_lessons(lessons: Vec<(String, String)>, budget: usize) -> Vec<(String, String)> {
    let mut left = budget;
    let mut out = Vec::new();
    let mut iter = lessons.into_iter();
    for (name, text) in iter.by_ref() {
        if text.len() <= left {
            left = left.saturating_sub(text.len());
            out.push((name, text));
            continue;
        }
        let mut cut = left;
        while !text.is_char_boundary(cut) {
            cut = cut.saturating_sub(1);
        }
        let head = text.get(..cut).unwrap_or_default();
        out.push((name, format!("{head}\n(lessons cut here: over {budget} bytes in all)")));
        break;
    }
    let dropped: Vec<String> = iter.map(|(n, _)| n).collect();
    if let (false, Some((_, last))) = (dropped.is_empty(), out.last_mut()) {
        last.push_str(&format!("\n(not included: {})", dropped.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{cap_lessons, check_repo, checks, lint, load, Outcome};

    #[test]
    fn lesson_text_is_capped_in_all_and_names_what_it_dropped() {
        let l = |n: &str, t: &str| (n.to_string(), t.to_string());
        let all = vec![l("a", "aaaa"), l("b", "bbébbb"), l("c", "cc")];
        let kept = cap_lessons(all.clone(), 100);
        assert_eq!(kept, all, "under the cap nothing changes");
        let kept = cap_lessons(all, 7);
        assert_eq!(kept.len(), 2);
        let b = kept.get(1).map_or("", |(_, t)| t.as_str());
        assert!(b.starts_with("bb\n(lessons cut here"), "cut on a char boundary: {b}");
        assert!(b.ends_with("(not included: c)"), "{b}");
    }
    use anyhow::Result;

    #[test]
    fn lint_wants_an_enforcer_on_every_rule_and_a_short_file() {
        assert_eq!(
            lint(
                "# rules\n- never X (enforced by: rust/clippy).\n- y (enforced by: none)\n",
                false
            ),
            Vec::<String>::new()
        );
        let bad = lint("- no enforcer here\n- empty (enforced by: )\n", false);
        assert_eq!(bad.len(), 2);
        assert!(bad.first().is_some_and(|b| b.starts_with("line 1 names no enforcer")));
        let long: String = (0..31).map(|i| format!("line {i}\n")).collect();
        assert!(lint(&long, false).iter().any(|b| b.contains("31 lines, over 30")));
        assert!(lint("# just a heading\n", true)
            .iter()
            .any(|b| b.contains("no rule line")));
        assert!(lint("- x (enforced by: c `true`, active since 2026-13-45)\n", false)
            .iter()
            .any(|b| b.contains("not a YYYY-MM-DD")));
    }

    #[test]
    fn checks_parse_name_cmd_mode_and_date() {
        let text = "- a (enforced by: no-dbg `! grep -r dbg src`, shadow since 2026-12-01)\n- b (enforced by: none)\n- c (enforced by: fmt `cargo fmt --check`, active since 2026-11-30)\n";
        let cs = checks(text);
        assert_eq!(cs.len(), 2);
        assert!(cs
            .first()
            .is_some_and(|c| c.name == "no-dbg" && !c.active && c.line == 1 && c.since == "2026-12-01"));
        assert!(cs
            .get(1)
            .is_some_and(|c| c.cmd == "cargo fmt --check" && c.active && c.line == 3));
    }

    #[test]
    fn checks_ignore_backticks_in_rule_prose() {
        let text = "- Never use `unwrap` or `as` (enforced by: no-unwrap `! grep -rq unwrap src`, active since 2026-12-01)\n- Keep `rustfmt.toml` (enforced by: rust/fmt).\n";
        let cs = checks(text);
        assert_eq!(cs.len(), 1);
        assert!(cs
            .first()
            .is_some_and(|c| c.name == "no-unwrap" && c.cmd == "! grep -rq unwrap src" && c.active));
    }

    #[test]
    fn check_repo_runs_lesson_checks_and_flags_misnamed_files() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drv-lessons-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(root.join(".drover/lessons"))?;
        std::fs::write(root.join(".drover/rules.md"), "- keep it lean (enforced by: none)\n")?;
        std::fs::write(
            root.join(".drover/lessons/no-todo.md"),
            "# No TODO\n- no TODO marker (enforced by: no-todo `! grep -rq TODO src`, shadow since 2026-12-01)\n",
        )?;
        std::fs::write(root.join(".drover/lessons/Bad Name.txt"), "- x (enforced by: none)\n")?;
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::write(root.join("src/a.rs"), "// TODO later\n")?;

        let dry = check_repo(&root, false)?;
        assert!(!dry.ok, "the misnamed file is a problem");
        assert_eq!(dry.files.len(), 3);
        let ran = check_repo(&root, true)?;
        let outcome = ran.files.iter().flat_map(|f| f.checks.iter()).map(|c| c.outcome).next();
        assert_eq!(
            outcome,
            Some(Outcome::WouldFail),
            "a failing shadow check is reported, not fatal"
        );

        std::fs::remove_file(root.join(".drover/lessons/Bad Name.txt"))?;
        std::fs::write(
            root.join(".drover/lessons/no-todo.md"),
            "# No TODO\n- no TODO marker (enforced by: no-todo `! grep -rq TODO src`, active since 2026-12-01)\n",
        )?;
        assert!(!check_repo(&root, true)?.ok, "a failing active check fails the report");
        assert!(check_repo(&root, false)?.ok, "unrun checks never fail it");
        std::fs::write(root.join("src/a.rs"), "// later\n")?;
        assert!(check_repo(&root, true)?.ok);
        assert_eq!(load(&root).first().map(|(n, _)| n.as_str()), Some("no-todo"));
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
