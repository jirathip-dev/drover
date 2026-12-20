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

/// drover's built-in recipes (`roles/ratchet/<job>/<lang>.toml`).
pub(crate) const BUILTINS: &[Builtin] = &[
    Builtin {
        job: "speed-build",
        lang: Lang::Rust,
        text: include_str!("../../../../roles/ratchet/speed-build/rust.toml"),
    },
    Builtin {
        job: "speed-build",
        lang: Lang::Ts,
        text: include_str!("../../../../roles/ratchet/speed-build/ts.toml"),
    },
    Builtin {
        job: "speed-build",
        lang: Lang::Swift,
        text: include_str!("../../../../roles/ratchet/speed-build/swift.toml"),
    },
    Builtin {
        job: "shrink",
        lang: Lang::Rust,
        text: include_str!("../../../../roles/ratchet/shrink/rust.toml"),
    },
    Builtin {
        job: "shrink",
        lang: Lang::Ts,
        text: include_str!("../../../../roles/ratchet/shrink/ts.toml"),
    },
    Builtin {
        job: "shrink",
        lang: Lang::Swift,
        text: include_str!("../../../../roles/ratchet/shrink/swift.toml"),
    },
    Builtin {
        job: "shrink",
        lang: Lang::Python,
        text: include_str!("../../../../roles/ratchet/shrink/python.toml"),
    },
    Builtin {
        job: "shrink",
        lang: Lang::Go,
        text: include_str!("../../../../roles/ratchet/shrink/go.toml"),
    },
    Builtin {
        job: "bug-tests",
        lang: Lang::Rust,
        text: include_str!("../../../../roles/ratchet/bug-tests/rust.toml"),
    },
    Builtin {
        job: "bug-tests",
        lang: Lang::Ts,
        text: include_str!("../../../../roles/ratchet/bug-tests/ts.toml"),
    },
    Builtin {
        job: "invariants",
        lang: Lang::Any,
        text: include_str!("../../../../roles/ratchet/invariants/any.toml"),
    },
    Builtin {
        job: "invariants",
        lang: Lang::Rust,
        text: include_str!("../../../../roles/ratchet/invariants/rust.toml"),
    },
    Builtin {
        job: "invariants",
        lang: Lang::Ts,
        text: include_str!("../../../../roles/ratchet/invariants/ts.toml"),
    },
];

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

/// Extract the script name from a built-in measure command using `--pm-script <name>` or `--pm-script=<name>`.
fn pm_script_arg(measure: &str) -> Option<&str> {
    let mut parts = measure.split_whitespace();
    while let Some(tok) = parts.next() {
        if tok == "--pm-script" {
            return parts.next().map(|s| s.trim_matches(['"', '\'']));
        }
        if let Some(val) = tok.strip_prefix("--pm-script=") {
            return Some(val.trim_matches(['"', '\'']));
        }
    }
    None
}

/// Omit built-in TS `--pm-script <name>` metrics whose script is absent or npm's default placeholder in `package.json`.
fn filter_ts_pm_scripts(tree: &dyn Tree, metrics: Vec<Metric>) -> Vec<Metric> {
    let pkg = tree.read("package.json");
    metrics
        .into_iter()
        .filter(|m| {
            let Some(script) = pm_script_arg(&m.measure) else {
                return true;
            };
            pkg.as_deref()
                .is_some_and(|json| super::bench::package_has_script(json, script).unwrap_or(false))
        })
        .collect()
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
    let has_any_anchor = !langs.is_empty()
        || tree
            .read(crate::needs::path(crate::needs::Need::GatekeeperConfig))
            .is_some();
    let mut used = Vec::new();
    let mut metrics: Vec<Metric> = Vec::new();
    for lang in langs.iter().copied().chain(has_any_anchor.then_some(Lang::Any)) {
        for b in builtins.iter().filter(|b| b.job == job && b.lang == lang) {
            let mut parsed = parse(b.text, &format!("roles/ratchet/{job}/{}.toml", lang.as_str()))?;
            if lang == Lang::Ts {
                parsed = filter_ts_pm_scripts(tree, parsed);
            }
            if !parsed.is_empty() {
                metrics.extend(parsed);
                used.push(lang);
            }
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

    #[test]
    fn every_builtin_recipe_file_is_registered_and_parses_cleanly() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let ratchet_dir = root.join("roles/ratchet");
        let mut on_disk = BTreeSet::new();
        for job_entry in std::fs::read_dir(&ratchet_dir)? {
            let job_entry = job_entry?;
            if !job_entry.file_type()?.is_dir() {
                continue;
            }
            let job = job_entry.file_name().to_string_lossy().into_owned();
            for file_entry in std::fs::read_dir(job_entry.path())? {
                let file_entry = file_entry?;
                let name = file_entry.file_name().to_string_lossy().into_owned();
                if let Some(stem) = name.strip_suffix(".toml") {
                    on_disk.insert((job.clone(), stem.to_string()));
                }
            }
        }
        let mut registered = BTreeSet::new();
        for b in BUILTINS {
            let origin = format!("roles/ratchet/{}/{}.toml", b.job, b.lang.as_str());
            let metrics = parse(b.text, &origin)?;
            assert!(!metrics.is_empty(), "{origin} has no metrics");
            registered.insert((b.job.to_string(), b.lang.as_str().to_string()));
        }
        assert_eq!(registered, on_disk, "BUILTINS and roles/ratchet/ must stay in sync");
        Ok(())
    }

    #[test]
    fn bug_tests_and_invariants_builtins_resolve_override_and_skip() -> Result<()> {
        // Rust repo resolves bug-tests (bugs-covered-rust + mutant-survivors-rust) and invariants (kani + proptest + laws).
        let rust = files(&[("Cargo.toml", "")]);
        let Resolved::Recipe { from, metrics } = resolve(&rust, "bug-tests")? else {
            bail!("expected rust bug-tests recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Rust]));
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["bugs-covered-rust", "mutant-survivors-rust"]
        );
        assert!(metrics.iter().all(|m| m.guard == Guard::Pr && !m.paths.is_empty()));

        let Resolved::Recipe { from, metrics } = resolve(&rust, "invariants")? else {
            bail!("expected rust invariants recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Rust, Lang::Any]));
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["kani-proofs", "property-tests-rust", "laws"]
        );
        assert!(metrics
            .iter()
            .all(|m| m.guard == Guard::Pr && m.better == Better::Higher));

        // Multi-language Rust+TS repo resolves both languages cleanly without duplicate metric names.
        let both = files(&[("Cargo.toml", ""), ("package.json", "{}")]);
        let Resolved::Recipe { metrics, .. } = resolve(&both, "bug-tests")? else {
            bail!("expected multi-lang bug-tests");
        };
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["bugs-covered-rust", "mutant-survivors-rust", "bugs-covered-ts"]
        );
        let Resolved::Recipe { metrics, .. } = resolve(&both, "invariants")? else {
            bail!("expected multi-lang invariants");
        };
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["kani-proofs", "property-tests-rust", "property-tests-ts", "laws"]
        );
        Ok(())
    }

    #[test]
    fn bug_tests_and_invariants_override_and_skip() -> Result<()> {
        // Gatekeeper-only repo resolves invariants/any.toml, while bug-tests skips quietly.
        let gk_only = files(&[(".gatekeeper/config.toml", "packs = [\"core\"]\n")]);
        let Resolved::Recipe { from, metrics } = resolve(&gk_only, "invariants")? else {
            bail!("expected gatekeeper-only invariants recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Any]));
        assert_eq!(metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["laws"]);
        assert!(matches!(resolve(&gk_only, "bug-tests")?, Resolved::Skip(_)));

        // Repo-owned `.drover/ratchet/<job>.toml` overrides built-ins whole.
        let custom = files(&[
            ("Cargo.toml", ""),
            (
                ".drover/ratchet/bug-tests.toml",
                "[[metric]]\nname = \"custom-bugs\"\nunit = \"bugs\"\nbetter = \"higher\"\nmeasure = \"echo 1\"\n",
            ),
            (
                ".drover/ratchet/invariants.toml",
                "[[metric]]\nname = \"custom-laws\"\nunit = \"laws\"\nbetter = \"higher\"\nmeasure = \"echo 2\"\n",
            ),
        ]);
        let Resolved::Recipe { from, metrics } = resolve(&custom, "bug-tests")? else {
            bail!("expected repo override for bug-tests");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["custom-bugs"]
        );
        let Resolved::Recipe { from, metrics } = resolve(&custom, "invariants")? else {
            bail!("expected repo override for invariants");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["custom-laws"]
        );

        // Empty repo skips both quietly.
        assert!(matches!(resolve(&files(&[]), "bug-tests")?, Resolved::Skip(_)));
        assert!(matches!(resolve(&files(&[]), "invariants")?, Resolved::Skip(_)));
        Ok(())
    }

    #[test]
    fn shrink_builtins_resolve_for_all_five_languages_override_and_skip() -> Result<()> {
        for (marker, lang, expected_metric) in [
            ("Cargo.toml", Lang::Rust, "src-lines-rust"),
            ("package.json", Lang::Ts, "src-lines-ts"),
            ("Package.swift", Lang::Swift, "src-lines-swift"),
            ("pyproject.toml", Lang::Python, "src-lines-python"),
            ("go.mod", Lang::Go, "src-lines-go"),
        ] {
            let tree = files(&[(marker, "")]);
            let Resolved::Recipe { from, metrics } = resolve(&tree, "shrink")? else {
                bail!("expected built-in shrink recipe for {marker}");
            };
            assert_eq!(from, Source::Builtin(vec![lang]));
            assert_eq!(metrics.len(), 1);
            let m = metrics.first().ok_or_else(|| anyhow::anyhow!("missing metric"))?;
            assert_eq!(m.name, expected_metric);
            assert_eq!(m.unit, "lines");
            assert_eq!(m.better, Better::Lower);
            assert_eq!(m.runs, 1);
            assert!(m.noise_pct.abs() < f64::EPSILON);
            assert_eq!(m.guard, Guard::Run);
        }

        // Multi-language repo resolves one metric per detected language.
        let multi = files(&[("Cargo.toml", ""), ("package.json", "{}"), ("go.mod", "")]);
        let Resolved::Recipe { from, metrics } = resolve(&multi, "shrink")? else {
            bail!("expected multi-language shrink recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Rust, Lang::Ts, Lang::Go]));
        let names: Vec<_> = metrics.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["src-lines-rust", "src-lines-ts", "src-lines-go"]);

        // Repo-owned `.drover/ratchet/shrink.toml` overrides language built-ins whole.
        let custom = files(&[
            ("Cargo.toml", ""),
            (
                ".drover/ratchet/shrink.toml",
                "[[metric]]\nname = \"custom-lines\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"echo 10\"\n",
            ),
        ]);
        let Resolved::Recipe { from, metrics } = resolve(&custom, "shrink")? else {
            bail!("expected repo override for shrink");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["custom-lines"]
        );

        // No detected language skips quietly.
        assert_eq!(
            resolve(&files(&[]), "shrink")?,
            Resolved::Skip("no recipe for no detected language (add .drover/ratchet/shrink.toml)".into())
        );
        Ok(())
    }

    #[test]
    fn drover_speed_app_and_speed_build_resolve_and_skip_as_specified() -> Result<()> {
        // Drover's own checkout resolves `.drover/ratchet/speed-app.toml` and built-in Rust `speed-build`.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let Resolved::Recipe { from, metrics } = resolve(&Dir(&root), "speed-app")? else {
            bail!("expected drover's own speed-app recipe");
        };
        assert_eq!(from, Source::Repo);
        let names: Vec<_> = metrics.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["idle-pass-mem", "status-ms"]);

        // `speed-app` skips quietly on any repo without `.drover/ratchet/speed-app.toml`.
        let rust_only = files(&[("Cargo.toml", "")]);
        assert_eq!(
            resolve(&rust_only, "speed-app")?,
            Resolved::Skip("no recipe for rust (add .drover/ratchet/speed-app.toml)".into())
        );

        // `speed-build` resolves Rust, TS, Swift, and multi-language built-ins.
        let Resolved::Recipe { from, metrics } = resolve(&rust_only, "speed-build")? else {
            bail!("expected rust speed-build recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Rust]));
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["build-rust-ms", "test-rust-ms"]
        );

        let ts_and_swift = files(&[
            ("package.json", r#"{"scripts":{"build":"tsc","test":"vitest run"}}"#),
            ("Package.swift", ""),
        ]);
        let Resolved::Recipe { from, metrics } = resolve(&ts_and_swift, "speed-build")? else {
            bail!("expected ts+swift speed-build recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Ts, Lang::Swift]));
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["build-ts-ms", "test-ts-ms", "build-swift-ms", "test-swift-ms"]
        );

        // Repo-owned `.drover/ratchet/speed-build.toml` overrides language built-ins whole.
        let custom_build = files(&[
            ("Cargo.toml", ""),
            (
                ".drover/ratchet/speed-build.toml",
                "[[metric]]\nname = \"custom-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n",
            ),
        ]);
        let Resolved::Recipe { from, metrics } = resolve(&custom_build, "speed-build")? else {
            bail!("expected repo override for speed-build");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["custom-ms"]
        );

        // Languages without a built-in speed-build recipe skip quietly.
        let py_only = files(&[("pyproject.toml", "")]);
        assert_eq!(
            resolve(&py_only, "speed-build")?,
            Resolved::Skip("no recipe for python (add .drover/ratchet/speed-build.toml)".into())
        );
        assert_eq!(
            resolve(&files(&[]), "speed-build")?,
            Resolved::Skip("no recipe for no detected language (add .drover/ratchet/speed-build.toml)".into())
        );
        Ok(())
    }

    #[test]
    fn ts_speed_build_filters_missing_and_npm_placeholder_scripts() -> Result<()> {
        let ts_build_only = files(&[(
            "package.json",
            r#"{"scripts":{"build":"vite build","test":"echo \"Error: no test specified\" && exit 1"}}"#,
        )]);
        let Resolved::Recipe { from, metrics } = resolve(&ts_build_only, "speed-build")? else {
            bail!("expected ts build-only recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Ts]));
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["build-ts-ms"]
        );

        let ts_no_scripts = files(&[("package.json", "{}")]);
        assert_eq!(
            resolve(&ts_no_scripts, "speed-build")?,
            Resolved::Skip("no recipe for ts (add .drover/ratchet/speed-build.toml)".into())
        );
        Ok(())
    }

    #[test]
    fn parse_accepts_quoted_drover_placeholder() -> Result<()> {
        for measure in [
            r#"\"{drover}\" bench status"#,
            "'{drover}' bench status",
            r#"sh -c \"exec '{drover}' bench status\""#,
        ] {
            let text = format!(
                "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"{measure}\"\n"
            );
            let parsed = parse(&text, "test.toml")?;
            assert_eq!(parsed.len(), 1, "expected quoted {{drover}} to parse: {measure}");
        }
        Ok(())
    }
}
