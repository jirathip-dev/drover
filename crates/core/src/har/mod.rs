//! Speed-app network leg (ADR `docs/architecture/ratchet-jobs`, S9 / `#3214`): HAR directory resolution for
//! `verify` lanes and reproducible bug filing for unsafe or pathological requests.
//!
//! Parsing, scrubbing, and analysis live in the leaf crate `drover-har` (re-exported here), which Cargo caches
//! independently of `drover-core`. Invariant: nothing reads, counts, or attaches a HAR except through [`Scrubbed`].

mod file;

pub use drover_har::analyze::{
    analyze, AnalysisConfig, BudgetBreach, DuplicateGroup, EndpointTiming, HarFinding, HarReport, NPlusOneGroup,
    NetworkNumber, ScreenReport, SecurityClass, Unsafe,
};
pub(crate) use drover_har::analyze::{
    analyze_ab_runs, analyze_runs, findings, numbers, DEFAULT_N_PLUS_ONE_THRESHOLD, DEFAULT_UNBOUNDED_BYTES,
};
pub(crate) use drover_har::scrub::scrub_dir_with_errors;
#[cfg(test)]
pub(crate) use drover_har::scrub::scrub_json;
pub use drover_har::scrub::{scrub_dir, Scrubbed};
pub(crate) use file::file_findings_best_effort_detailed;
pub use file::{file_findings, FiledFinding};
#[cfg(test)]
pub(crate) use file::{file_findings_best_effort, EVENT_HAR_FINDING};

use crate::needs::{self, Need};
use std::path::{Component, Path, PathBuf};

/// Environment variable passed to `[network] capture` commands and `verify` lanes naming the HAR directory.
pub(crate) const HAR_DIR_ENV: &str = "DROVER_HAR_DIR";

/// True when `dir` exists as a real directory and is not a symlink.
pub(crate) fn is_non_symlink_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

/// True when `dir` contains a `.git` file, directory, or symlink (identifying a git repository/worktree).
pub(crate) fn has_git_metadata(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok()
}

/// Parse the issue number `<N>` from a drover issue worktree name (`issue-<N>`).
pub(crate) fn is_issue_worktree_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.strip_prefix("issue-"))
        .and_then(|num| num.parse::<u64>().ok())
        .is_some()
}

/// Parse the issue number `<N>` from a sibling issue HAR capture directory name (`issue-<N>-har`).
pub(crate) fn issue_har_owner_number(name: &str) -> Option<u64> {
    name.strip_prefix("issue-")
        .and_then(|rest| rest.strip_suffix("-har"))
        .and_then(|num| num.parse::<u64>().ok())
}

/// True when `dir` is a verified drover sibling issue HAR capture directory (`issue-<N>-har`, real non-symlink
/// directory, and not a git worktree). Scheduled job worktrees such as `job-audit-har` always return `false`.
pub(crate) fn is_verified_issue_har_dir(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    issue_har_owner_number(name).is_some() && is_non_symlink_dir(dir) && !has_git_metadata(dir)
}

fn is_job_worktree_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|s| s.starts_with("job-"))
}

/// Resolve a lexically safe relative path `rel` inside `worktree`, rejecting any symlink along `rel`
/// and verifying canonical containment inside `worktree`.
fn resolve_contained_dir(worktree: &Path, rel: &Path) -> Option<PathBuf> {
    let mut cur = worktree.to_path_buf();
    let mut deepest_existing = worktree.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return None;
        };
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
                deepest_existing.clone_from(&cur);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return None,
        }
    }
    if worktree.exists() {
        let canon_wt = std::fs::canonicalize(worktree).ok()?;
        let canon_existing = std::fs::canonicalize(&deepest_existing).ok()?;
        if !canon_existing.starts_with(&canon_wt) {
            return None;
        }
    }
    Some(worktree.join(rel))
}

/// Resolve the HAR folder for a `verify` lane on `worktree`: an explicit `HAR dir:` / `har_dir:` /
/// `DROVER_HAR_DIR=` declaration in `.drover/verify.md` (outside `## Explore`), else `<worktree>-har`.
#[must_use]
pub(crate) fn resolve_verify_har_dir(worktree: &Path) -> PathBuf {
    if let Some(dir) = read_verify_recipe_har_dir(worktree, false).and_then(|rel| resolve_contained_dir(worktree, &rel))
    {
        return dir;
    }
    default_har_dir(worktree)
}

/// Resolve an optional `## Explore` HAR folder declared inside `.drover/verify.md`.
#[must_use]
fn resolve_explore_har_dir(worktree: &Path) -> Option<PathBuf> {
    read_verify_recipe_har_dir(worktree, true).and_then(|rel| resolve_contained_dir(worktree, &rel))
}

/// All distinct HAR directories (`verify` + optional `## Explore`) to scan after a verify/explore run.
#[must_use]
pub(crate) fn har_dirs_for_worktree(worktree: &Path) -> Vec<PathBuf> {
    let verify_dir = resolve_verify_har_dir(worktree);
    let mut dirs = vec![verify_dir.clone()];
    if let Some(explore_dir) = resolve_explore_har_dir(worktree) {
        if explore_dir != verify_dir {
            dirs.push(explore_dir);
        }
    }
    dirs
}

/// Remove stale or raw `*.har` files from `worktree`'s verify/explore HAR directories (before spawning a fresh
/// verify lane or after manually stopping/killing a lane).
///
/// Never follows directory or file symlinks, never touches git worktrees or `job-*-har` siblings, and never cleans
/// directories outside `worktree` (except a non-git `<worktree>-har` capture dir).
pub(crate) fn clear_har_files(worktree: &Path) {
    let default_dir = default_har_dir(worktree);
    let canon_wt = std::fs::canonicalize(worktree).ok();
    let mut dirs = har_dirs_for_worktree(worktree);
    if !dirs.contains(&default_dir) {
        dirs.push(default_dir.clone());
    }
    for dir in dirs {
        if !is_non_symlink_dir(&dir) {
            continue;
        }
        if dir == default_dir {
            if is_job_worktree_dir(worktree) || has_git_metadata(&dir) {
                continue;
            }
        } else {
            let contained = canon_wt
                .as_ref()
                .zip(std::fs::canonicalize(&dir).ok())
                .is_some_and(|(wt, d)| d.starts_with(wt));
            if !contained {
                continue;
            }
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            let is_har = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("har"));
            if is_har {
                drop(std::fs::remove_file(&path));
            }
        }
    }
}

/// Default sibling HAR directory beside `worktree` (`<worktree>-har`) so captures never dirty `git status`.
pub(crate) fn default_har_dir(worktree: &Path) -> PathBuf {
    let name = worktree
        .file_name()
        .map_or_else(|| "worktree".to_string(), |n| n.to_string_lossy().into_owned());
    worktree.with_file_name(format!("{name}-har"))
}

fn read_verify_recipe_har_dir(worktree: &Path, in_explore: bool) -> Option<PathBuf> {
    let recipe_path = worktree.join(needs::path(Need::VerifyRecipe));
    let text = std::fs::read_to_string(recipe_path).ok()?;
    parse_har_dir_from_markdown(&text, in_explore)
}

pub(crate) fn parse_har_dir_from_markdown(text: &str, want_explore: bool) -> Option<PathBuf> {
    let mut inside_explore = false;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if let Some(heading) = trimmed.strip_prefix("## ") {
            inside_explore = heading.trim().eq_ignore_ascii_case("explore");
            continue;
        }
        if trimmed.starts_with("# ") {
            inside_explore = false;
            continue;
        }
        if inside_explore != want_explore {
            continue;
        }
        if let Some(path) = extract_har_dir_value(trimmed) {
            return safe_relative_dir(&path);
        }
    }
    None
}

fn extract_har_dir_value(line: &str) -> Option<String> {
    let stripped = line.trim_start_matches(['-', '*', '>']).trim();
    let lower = stripped.to_ascii_lowercase();
    for prefix in [
        "har directory:",
        "har dir:",
        "har_dir:",
        "drover_har_dir=",
        "drover_har_dir:",
    ] {
        if lower.starts_with(prefix) {
            let val = stripped
                .get(prefix.len()..)?
                .trim()
                .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ' '));
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Ensure a recipe-declared HAR path stays inside the worktree (no absolute paths or `..` escapes).
fn safe_relative_dir(raw: &str) -> Option<PathBuf> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return None;
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verify_and_explore_har_dirs_safely() {
        let md = "\
# Verify recipe
- HAR dir: `tmp/verify-hars`

## Explore
- DROVER_HAR_DIR=tmp/explore-hars
";
        assert_eq!(
            parse_har_dir_from_markdown(md, false),
            Some(PathBuf::from("tmp/verify-hars"))
        );
        assert_eq!(
            parse_har_dir_from_markdown(md, true),
            Some(PathBuf::from("tmp/explore-hars"))
        );

        let escape = "HAR dir: ../../etc/passwd\n";
        assert_eq!(parse_har_dir_from_markdown(escape, false), None);
    }

    #[cfg(unix)]
    #[test]
    fn clear_har_files_and_resolve_never_follow_symlinks_outside_worktree() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("drv-har-symlink-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let wt = root.join("wt");
        let outside = root.join("outside");
        let outside_sub = outside.join("sub");
        std::fs::create_dir_all(wt.join(".drover"))?;
        std::fs::create_dir_all(wt.join("tmp"))?;
        std::fs::create_dir_all(&outside_sub)?;

        let outside_har = outside.join("keep.har");
        let outside_sub_har = outside_sub.join("keep-sub.har");
        std::fs::write(&outside_har, "{}")?;
        std::fs::write(&outside_sub_har, "{}")?;

        // Direct symlinked verify dir + intermediate symlinked explore dir.
        symlink(&outside, wt.join("tmp/escape"))?;
        symlink(&outside, wt.join("link-parent"))?;
        std::fs::write(
            wt.join(".drover/verify.md"),
            "# Verify\nHAR dir: tmp/escape\n\n## Explore\nHAR dir: link-parent/sub\n",
        )?;

        assert_eq!(resolve_verify_har_dir(&wt), default_har_dir(&wt));
        assert_eq!(resolve_explore_har_dir(&wt), None);

        // Also symlink <worktree>-har -> outside and verify clear_har_files refuses it.
        symlink(&outside, default_har_dir(&wt))?;
        clear_har_files(&wt);
        assert!(outside_har.exists(), "outside HAR must never be deleted via symlink");
        assert!(outside_sub_har.exists(), "nested outside HAR must never be deleted");

        // Replace <worktree>-har with a real dir containing one real HAR and one symlinked HAR.
        std::fs::remove_file(default_har_dir(&wt))?;
        std::fs::create_dir_all(default_har_dir(&wt))?;
        let real_har = default_har_dir(&wt).join("stale.har");
        let linked_har = default_har_dir(&wt).join("linked.har");
        std::fs::write(&real_har, "{}")?;
        symlink(&outside_har, &linked_har)?;

        clear_har_files(&wt);
        assert!(!real_har.exists(), "real stale HAR inside worktree dir must be cleared");
        assert!(outside_har.exists(), "symlink target must remain intact");
        assert!(
            linked_har.symlink_metadata().is_ok(),
            "symlink entry should not be followed"
        );

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
