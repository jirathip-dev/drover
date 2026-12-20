//! How a ratchet job finds its recipe in a repo (ADR `docs/architecture/ratchet-jobs`, §4).
//!
//! Resolution at one tree: `.drover/ratchet/<job>.toml` whole, else drover's built-ins for each detected language
//! plus `<job>/any`, else a quiet [`Resolved::Skip`].

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// A repo language, detected by a marker file at the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Rust,
    Ts,
    Swift,
    Python,
    Go,
    /// A built-in that applies whatever the language (`<job>/any.toml`); never detected.
    Any,
}

impl Lang {
    /// The detectable languages and their root marker files, in display order.
    pub(crate) const MARKERS: [(Self, &'static str); 5] = [
        (Self::Rust, "Cargo.toml"),
        (Self::Ts, "package.json"),
        (Self::Swift, "Package.swift"),
        (Self::Python, "pyproject.toml"),
        (Self::Go, "go.mod"),
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Ts => "ts",
            Self::Swift => "swift",
            Self::Python => "python",
            Self::Go => "go",
            Self::Any => "any",
        }
    }
}

/// Which way a metric improves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Better {
    Lower,
    Higher,
}

/// When a metric is checked: `run` only on the job's own (and idea-linked) PRs, `pr` on every PR touching `paths`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Guard {
    #[default]
    Run,
    Pr,
}

fn one() -> u32 {
    1
}

/// One measured number of a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    /// `[a-z0-9-]`, unique in the job.
    pub name: String,
    /// `MB`, `ms`, `lines`, `bugs`, `laws`.
    pub unit: String,
    pub better: Better,
    /// `sh` in the checkout; its last stdout line is one number. `{drover}` is this drover binary.
    pub measure: String,
    /// 1 for a count; at least 5 for a timing (one with `noise_pct > 0`).
    #[serde(default = "one")]
    pub runs: u32,
    /// The noise floor of the band, in percent; 0 for a count.
    #[serde(default)]
    pub noise_pct: f64,
    #[serde(default)]
    pub guard: Guard,
    /// Globs: a `guard = "pr"` metric runs when a PR touches one.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Gatekeeper setup names the measure needs (`rust`, `node`).
    #[serde(default)]
    pub setup: Vec<String>,
    /// Per-run budget, capped by the repo's `ratchet_measure_max_minutes`.
    #[serde(default)]
    pub budget_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecipeFile {
    #[serde(default)]
    metric: Vec<Metric>,
}

/// Where a resolved recipe came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Source {
    Repo,
    Builtin(Vec<Lang>),
}

/// A job's recipe after resolution.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Resolved {
    Recipe {
        from: Source,
        metrics: Vec<Metric>,
    },
    /// Why the job skips quietly: no issue, no lane, one `job-skipped` line.
    Skip(String),
}

/// One built-in recipe drover ships: `roles/ratchet/<job>/<lang>.toml`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Builtin {
    pub job: &'static str,
    pub lang: Lang,
    pub text: &'static str,
}

/// drover's built-in recipes. S1 ships the loader only; each job's slice adds its files here (ADR §4).
pub(crate) const BUILTINS: &[Builtin] = &[];

/// Read access to one tree of a repo: a checkout on disk, or a commit read through git.
pub(crate) trait Tree {
    /// The text of `path` (relative to the repo root), or `None` when the tree has no such file.
    fn read(&self, path: &str) -> Option<String>;
}

/// A checkout on disk.
pub(crate) struct Dir<'a>(pub &'a Path);

impl Tree for Dir<'_> {
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.0.join(path)).ok()
    }
}

/// The repo's own recipe file for `job`.
pub(crate) fn repo_recipe_path(job: &str) -> String {
    format!("{}/{job}.toml", crate::needs::path(crate::needs::Need::RatchetDir))
}

/// The languages whose marker file is at the tree's root, in [`Lang::MARKERS`] order.
pub(crate) fn detect(tree: &dyn Tree) -> Vec<Lang> {
    Lang::MARKERS
        .iter()
        .filter(|(_, marker)| tree.read(marker).is_some())
        .map(|(lang, _)| *lang)
        .collect()
}

/// Parse and check one recipe file. `origin` names it in errors.
pub(crate) fn parse(text: &str, origin: &str) -> Result<Vec<Metric>> {
    let file: RecipeFile = toml::from_str(text).with_context(|| format!("{origin}: not a ratchet recipe"))?;
    check_metrics(&file.metric, origin)?;
    Ok(file.metric)
}

fn check_metrics(metrics: &[Metric], origin: &str) -> Result<()> {
    let mut seen = BTreeSet::new();
    for m in metrics {
        let name = &m.name;
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            bail!("{origin}: metric name `{name}` must be [a-z0-9-]");
        }
        if !seen.insert(name.clone()) {
            bail!("{origin}: metric `{name}` is declared twice");
        }
        if m.runs == 0 {
            bail!("{origin}: metric `{name}`: runs must be at least 1");
        }
        if !m.noise_pct.is_finite() || m.noise_pct < 0.0 {
            bail!("{origin}: metric `{name}`: noise_pct must be a number >= 0");
        }
        if m.noise_pct > 0.0 && m.runs < 5 {
            bail!("{origin}: metric `{name}` is a timing (noise_pct > 0): runs must be at least 5");
        }
        if m.guard == Guard::Pr && m.paths.is_empty() {
            bail!("{origin}: metric `{name}` has guard = \"pr\" but no paths");
        }
        if m.measure.replace("{drover}", "").contains('{') {
            bail!("{origin}: metric `{name}`: measure may use only the `{{drover}}` placeholder");
        }
    }
    Ok(())
}

/// Resolve `job`'s recipe at `tree` with drover's [`BUILTINS`].
pub(crate) fn resolve(tree: &dyn Tree, job: &str) -> Result<Resolved> {
    resolve_with(tree, job, BUILTINS)
}

/// [`resolve`] against an explicit built-in table.
pub(crate) fn resolve_with(tree: &dyn Tree, job: &str, builtins: &[Builtin]) -> Result<Resolved> {
    let own = repo_recipe_path(job);
    if let Some(text) = tree.read(&own) {
        return Ok(Resolved::Recipe {
            from: Source::Repo,
            metrics: parse(&text, &own)?,
        });
    }
    let langs = detect(tree);
    let mut used = Vec::new();
    let mut metrics: Vec<Metric> = Vec::new();
    for lang in langs.iter().copied().chain([Lang::Any]) {
        for b in builtins.iter().filter(|b| b.job == job && b.lang == lang) {
            metrics.extend(parse(b.text, &format!("roles/ratchet/{job}/{}.toml", lang.as_str()))?);
            used.push(lang);
        }
    }
    if metrics.is_empty() {
        let langs = if langs.is_empty() {
            "no detected language".to_string()
        } else {
            langs.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(", ")
        };
        return Ok(Resolved::Skip(format!("no recipe for {langs} (add {own})")));
    }
    check_metrics(&metrics, &format!("built-in {job} recipes"))?;
    Ok(Resolved::Recipe {
        from: Source::Builtin(used),
        metrics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Files(BTreeMap<&'static str, &'static str>);

    impl Tree for Files {
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).map(|s| (*s).to_string())
        }
    }

    fn files(list: &[(&'static str, &'static str)]) -> Files {
        Files(list.iter().copied().collect())
    }

    const SPEED: &str = r#"
[[metric]]
name = "idle-pass-mem"
unit = "MB"
better = "lower"
measure = "{drover} bench idle-pass"
runs = 5
noise_pct = 3
"#;

    #[test]
    fn the_repo_file_wins_whole_over_builtins() -> Result<()> {
        let tree = files(&[("Cargo.toml", ""), (".drover/ratchet/speed-app.toml", SPEED)]);
        let builtin = [Builtin {
            job: "speed-app",
            lang: Lang::Rust,
            text: "[[metric]]\nname = \"other\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"true\"\n",
        }];
        let Resolved::Recipe { from, metrics } = resolve_with(&tree, "speed-app", &builtin)? else {
            bail!("expected a recipe");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["idle-pass-mem"]
        );
        Ok(())
    }

    #[test]
    fn builtins_apply_per_detected_language_plus_any() -> Result<()> {
        const RUST: &str =
            "[[metric]]\nname = \"src-lines-rust\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"true\"\n";
        const TS: &str =
            "[[metric]]\nname = \"src-lines-ts\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"true\"\n";
        const GO: &str =
            "[[metric]]\nname = \"src-lines-go\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"true\"\n";
        const ANY: &str = "[[metric]]\nname = \"total\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"true\"\n";
        let tree = files(&[("Cargo.toml", ""), ("package.json", "{}")]);
        let b = |lang, text| Builtin {
            job: "shrink",
            lang,
            text,
        };
        let builtins = [b(Lang::Rust, RUST), b(Lang::Ts, TS), b(Lang::Go, GO), b(Lang::Any, ANY)];
        let Resolved::Recipe { from, metrics } = resolve_with(&tree, "shrink", &builtins)? else {
            bail!("expected a recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Rust, Lang::Ts, Lang::Any]));
        let names: Vec<_> = metrics.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["src-lines-rust", "src-lines-ts", "total"]);
        Ok(())
    }

    #[test]
    fn no_recipe_is_a_quiet_skip_naming_the_languages() -> Result<()> {
        let rust = files(&[("Cargo.toml", "")]);
        assert_eq!(
            resolve_with(&rust, "speed-app", &[])?,
            Resolved::Skip("no recipe for rust (add .drover/ratchet/speed-app.toml)".into())
        );
        assert_eq!(
            resolve_with(&files(&[]), "shrink", &[])?,
            Resolved::Skip("no recipe for no detected language (add .drover/ratchet/shrink.toml)".into())
        );
        Ok(())
    }

    #[test]
    fn bad_recipes_fail_at_load_naming_the_file_and_metric() {
        let cases = [
            ("runs = 2\nnoise_pct = 3", "runs must be at least 5"),
            ("guard = \"pr\"", "no paths"),
            ("measure2 = \"x\"", "not a ratchet recipe"),
        ];
        for (extra, want) in cases {
            let text =
                format!("[[metric]]\nname = \"t\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"true\"\n{extra}\n");
            let err = parse(&text, ".drover/ratchet/x.toml")
                .err()
                .map_or_default(|e| format!("{e:#}"));
            assert!(
                err.contains(want) && err.contains(".drover/ratchet/x.toml"),
                "{extra}: {err}"
            );
        }
        let dup = format!("{SPEED}{SPEED}");
        assert!(parse(&dup, "f").is_err());
        let brace = "[[metric]]\nname = \"t\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"echo {head}\"\n";
        assert!(parse(brace, "f").is_err());
        let upper = "[[metric]]\nname = \"T\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"true\"\n";
        assert!(parse(upper, "f").is_err());
    }
}
