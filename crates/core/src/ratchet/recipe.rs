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

fn three() -> u32 {
    3
}

fn default_unbounded_bytes() -> u64 {
    crate::har::DEFAULT_UNBOUNDED_BYTES
}

fn default_n_plus_one_threshold() -> usize {
    crate::har::DEFAULT_N_PLUS_ONE_THRESHOLD
}

/// `[network]` table in a `speed-app` recipe (ADR `docs/architecture/ratchet-jobs`, S9 / `#3214`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// `sh` command in the checkout; writes `$DROVER_HAR_DIR/<screen>.har`. `{drover}` is this drover binary.
    pub capture: String,
    /// Threshold in milliseconds above which a request counts as slow (`net-slow`).
    pub slow_ms: u64,
    /// Allowed hosts (exact match or `*.domain` wildcard). When non-empty, every host outside this list is an
    /// `UnknownHost` finding (including the inferred origin); when empty, only the inferred app origin is allowed.
    #[serde(default)]
    pub allow_hosts: Vec<String>,
    /// Number of capture runs per measurement (default 3).
    #[serde(default = "three")]
    pub runs: u32,
    /// Noise floor of the band, in percent (default 0).
    #[serde(default)]
    pub noise_pct: f64,
    /// Optional per-capture timeout in seconds, capped by `ratchet_measure_max_minutes`.
    #[serde(default)]
    pub budget_secs: Option<u64>,
    /// Optional hard budget: maximum total requests across captured screens.
    #[serde(default)]
    pub max_requests: Option<u64>,
    /// Optional hard budget: maximum total bytes transferred across captured screens.
    #[serde(default)]
    pub max_bytes: Option<u64>,
    /// Optional hard budget: maximum duplicate requests across captured screens.
    #[serde(default)]
    pub max_dupes: Option<u64>,
    /// Optional hard budget: maximum slow requests across captured screens.
    #[serde(default)]
    pub max_slow: Option<u64>,
    /// Optional hard budget: maximum waterfall wall span (ms) on any screen.
    #[serde(default)]
    pub max_waterfall_ms: Option<u64>,
    /// Single-response payload threshold above which a request flags `UnboundedResponse` (default 2 MiB).
    #[serde(default = "default_unbounded_bytes")]
    pub unbounded_bytes: u64,
    /// Distinct parameterized calls to one endpoint template within a screen that flag `NPlusOne` (default 5).
    #[serde(default = "default_n_plus_one_threshold")]
    pub n_plus_one_threshold: usize,
}

impl Network {
    /// Build a [`crate::har::AnalysisConfig`] from this `[network]` table.
    #[must_use]
    pub(crate) fn analysis_config(&self) -> crate::har::AnalysisConfig {
        crate::har::AnalysisConfig {
            slow_ms: self.slow_ms,
            allow_hosts: self.allow_hosts.clone(),
            unbounded_bytes: self.unbounded_bytes,
            n_plus_one_threshold: self.n_plus_one_threshold,
            max_requests: self.max_requests,
            max_bytes: self.max_bytes,
            max_dupes: self.max_dupes,
            max_slow: self.max_slow,
            max_waterfall_ms: self.max_waterfall_ms,
        }
    }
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
    #[serde(default)]
    network: Option<Network>,
}

/// Parsed contents of one recipe file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedRecipe {
    pub metrics: Vec<Metric>,
    pub network: Option<Network>,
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
        network: Option<Box<Network>>,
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
    /// Whether `path` (relative to the repo root) exists as a regular file in the tree (following symlinks).
    fn exists(&self, path: &str) -> bool {
        self.read(path).ok().flatten().is_some()
    }

    /// The text of `path` (relative to the repo root), or `Ok(None)` when the tree has no such file.
    ///
    /// Used for repo files such as `package.json`; follows symlinks and does not impose the tight config size cap.
    fn read(&self, path: &str) -> Result<Option<String>>;

    /// The text of the repo's own recipe file (`.drover/ratchet/<job>.toml`), or `Ok(None)` when absent.
    ///
    /// Applies hardened config checks (refusing symlinks, non-regular files, and oversized files) and propagates
    /// errors so rejected custom recipes never silently fall back to built-ins.
    fn read_recipe(&self, path: &str) -> Result<Option<String>> {
        self.read(path)
    }
}

/// A checkout on disk.
pub(crate) struct Dir<'a>(pub &'a Path);

fn read_regular_following_symlinks(path: &Path) -> Result<Option<String>> {
    use std::io::Read;

    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if !meta.file_type().is_file() {
        bail!("refusing to read non-regular file {}", path.display());
    }
    let mut file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let fd_meta = file.metadata().with_context(|| format!("fstat {}", path.display()))?;
    if !fd_meta.file_type().is_file() {
        bail!("refusing to read non-regular file {}", path.display());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(Some(text))
}

impl Tree for Dir<'_> {
    fn exists(&self, path: &str) -> bool {
        self.0.join(path).is_file()
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        read_regular_following_symlinks(&self.0.join(path))
    }

    fn read_recipe(&self, path: &str) -> Result<Option<String>> {
        crate::setup_scan::read_checkout_config(self.0, path)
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
        .filter(|(_, marker)| tree.exists(marker))
        .map(|(lang, _)| *lang)
        .collect()
}

/// Parse and check one recipe file. `origin` names it in errors.
pub(crate) fn parse(text: &str, origin: &str) -> Result<ParsedRecipe> {
    let file: RecipeFile = toml::from_str(text).with_context(|| format!("{origin}: not a ratchet recipe"))?;
    check_metrics(&file.metric, origin)?;
    if let Some(net) = &file.network {
        check_network(net, origin)?;
        check_network_metric_conflicts(&file.metric, origin)?;
    }
    Ok(ParsedRecipe {
        metrics: file.metric,
        network: file.network,
    })
}

fn check_network_metric_conflicts(metrics: &[Metric], origin: &str) -> Result<()> {
    for m in metrics {
        if m.name.starts_with("net-") {
            bail!(
                "{origin}: metric `{}` conflicts with `[network]` (`net-*` metric names are reserved when `[network]` is configured)",
                m.name
            );
        }
    }
    Ok(())
}

fn check_network(net: &Network, origin: &str) -> Result<()> {
    if net.capture.trim().is_empty() {
        bail!("{origin}: [network].capture must not be empty");
    }
    if net.capture.replace("{drover}", "").contains('{') {
        bail!("{origin}: [network].capture may use only the `{{drover}}` placeholder");
    }
    if net.runs == 0 {
        bail!("{origin}: [network].runs must be at least 1");
    }
    if !net.noise_pct.is_finite() || net.noise_pct < 0.0 {
        bail!("{origin}: [network].noise_pct must be a number >= 0");
    }
    if net.n_plus_one_threshold < 2 {
        bail!("{origin}: [network].n_plus_one_threshold must be at least 2");
    }
    if net.unbounded_bytes == 0 {
        bail!("{origin}: [network].unbounded_bytes must be > 0");
    }
    Ok(())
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
fn filter_ts_pm_scripts(tree: &dyn Tree, metrics: Vec<Metric>) -> Result<Vec<Metric>> {
    if !metrics.iter().any(|m| pm_script_arg(&m.measure).is_some()) {
        return Ok(metrics);
    }
    let pkg = tree.read("package.json")?;
    Ok(metrics
        .into_iter()
        .filter(|m| {
            let Some(script) = pm_script_arg(&m.measure) else {
                return true;
            };
            pkg.as_deref()
                .is_some_and(|json| super::bench::package_has_script(json, script).unwrap_or(false))
        })
        .collect())
}

/// Look up `(unit, better)` for `metric` in drover's embedded built-in recipes for `job` (pure in-memory, no I/O).
pub(crate) fn builtin_metric_meta(job: &str, metric: &str) -> Option<(String, Better)> {
    for b in BUILTINS.iter().filter(|b| b.job == job) {
        if let Ok(parsed) = parse(b.text, b.job) {
            if let Some(m) = parsed.metrics.into_iter().find(|m| m.name == metric) {
                return Some((m.unit, m.better));
            }
        }
    }
    None
}

/// Resolve `job`'s recipe at `tree` with drover's [`BUILTINS`].
pub(crate) fn resolve(tree: &dyn Tree, job: &str) -> Result<Resolved> {
    resolve_with(tree, job, BUILTINS)
}

/// [`resolve`] against an explicit built-in table.
pub(crate) fn resolve_with(tree: &dyn Tree, job: &str, builtins: &[Builtin]) -> Result<Resolved> {
    let own = repo_recipe_path(job);
    if let Some(text) = tree.read_recipe(&own)? {
        let parsed = parse(&text, &own)?;
        if parsed.network.is_some() && job != "speed-app" {
            bail!("{own}: [network] is only allowed in speed-app recipes");
        }
        return Ok(Resolved::Recipe {
            from: Source::Repo,
            metrics: parsed.metrics,
            network: parsed.network.map(Box::new),
        });
    }
    let langs = detect(tree);
    let has_any_anchor = !langs.is_empty() || tree.exists(crate::needs::path(crate::needs::Need::GatekeeperConfig));
    let mut used = Vec::new();
    let mut metrics: Vec<Metric> = Vec::new();
    let mut network: Option<Network> = None;
    for lang in langs.iter().copied().chain(has_any_anchor.then_some(Lang::Any)) {
        for b in builtins.iter().filter(|b| b.job == job && b.lang == lang) {
            let origin = format!("roles/ratchet/{job}/{}.toml", lang.as_str());
            let mut parsed = parse(b.text, &origin)?;
            if parsed.network.is_some() && job != "speed-app" {
                bail!("{origin}: [network] is only allowed in speed-app recipes");
            }
            if lang == Lang::Ts {
                parsed.metrics = filter_ts_pm_scripts(tree, parsed.metrics)?;
            }
            if !parsed.metrics.is_empty() || parsed.network.is_some() {
                metrics.extend(parsed.metrics);
                if parsed.network.is_some() {
                    network = parsed.network;
                }
                used.push(lang);
            }
        }
    }
    if metrics.is_empty() && network.is_none() {
        let langs = if langs.is_empty() {
            "no detected language".to_string()
        } else {
            langs.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(", ")
        };
        return Ok(Resolved::Skip(format!("no recipe for {langs} (add {own})")));
    }
    let merged_origin = format!("built-in {job} recipes");
    check_metrics(&metrics, &merged_origin)?;
    if network.is_some() {
        check_network_metric_conflicts(&metrics, &merged_origin)?;
    }
    Ok(Resolved::Recipe {
        from: Source::Builtin(used),
        metrics,
        network: network.map(Box::new),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Files(BTreeMap<&'static str, &'static str>);

    impl Tree for Files {
        fn read(&self, path: &str) -> Result<Option<String>> {
            Ok(self.0.get(path).map(|s| (*s).to_string()))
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
        let Resolved::Recipe { from, metrics, network } = resolve_with(&tree, "speed-app", &builtin)? else {
            bail!("expected a recipe");
        };
        assert_eq!(from, Source::Repo);
        assert!(network.is_none());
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
        let Resolved::Recipe { from, metrics, network } = resolve_with(&tree, "shrink", &builtins)? else {
            bail!("expected a recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Rust, Lang::Ts, Lang::Any]));
        assert!(network.is_none());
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
    fn speed_app_network_recipe_parses_and_rejects_other_jobs() -> Result<()> {
        const NET: &str = r#"
[network]
capture = "pnpm exec playwright test e2e/screens --reporter=line"
slow_ms = 800
allow_hosts = ["api.example.dev", "cdn.example.dev"]
runs = 3
noise_pct = 2
max_requests = 40
max_bytes = 2000000
"#;
        let tree = files(&[("package.json", "{}"), (".drover/ratchet/speed-app.toml", NET)]);
        let Resolved::Recipe { from, metrics, network } = resolve_with(&tree, "speed-app", &[])? else {
            bail!("expected network recipe");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(metrics, Vec::<Metric>::new());
        let net = network.ok_or_else(|| anyhow::anyhow!("missing network table"))?;
        assert_eq!(net.slow_ms, 800);
        assert_eq!(net.runs, 3);
        assert_eq!(net.allow_hosts, ["api.example.dev", "cdn.example.dev"]);
        assert_eq!(net.max_requests, Some(40));
        assert_eq!(net.max_bytes, Some(2_000_000));

        // [network] is rejected on non-speed-app jobs.
        let bad_job = files(&[(".drover/ratchet/shrink.toml", NET)]);
        assert!(resolve_with(&bad_job, "shrink", &[])
            .err()
            .is_some_and(|e| e.to_string().contains("only allowed in speed-app")));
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
        let bad_net = "[network]\ncapture = \"\"\nslow_ms = 800\n";
        assert!(parse(bad_net, "f").is_err());
        let bad_net_runs = "[network]\ncapture = \"true\"\nslow_ms = 800\nruns = 0\n";
        assert!(parse(bad_net_runs, "f").is_err());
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
            let parsed = parse(b.text, &origin)?;
            assert!(
                !parsed.metrics.is_empty() || parsed.network.is_some(),
                "{origin} has no metrics or network"
            );
            registered.insert((b.job.to_string(), b.lang.as_str().to_string()));
        }
        assert_eq!(registered, on_disk, "BUILTINS and roles/ratchet/ must stay in sync");
        Ok(())
    }

    #[test]
    fn bug_tests_and_invariants_builtins_resolve_override_and_skip() -> Result<()> {
        // Rust repo resolves bug-tests (bugs-covered-rust + mutant-survivors-rust) and invariants (kani + proptest + laws).
        let rust = files(&[("Cargo.toml", "")]);
        let Resolved::Recipe { from, metrics, .. } = resolve(&rust, "bug-tests")? else {
            bail!("expected rust bug-tests recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Rust]));
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["bugs-covered-rust", "mutant-survivors-rust"]
        );
        assert!(metrics.iter().all(|m| m.guard == Guard::Pr && !m.paths.is_empty()));

        let Resolved::Recipe { from, metrics, .. } = resolve(&rust, "invariants")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&gk_only, "invariants")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&custom, "bug-tests")? else {
            bail!("expected repo override for bug-tests");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["custom-bugs"]
        );
        let Resolved::Recipe { from, metrics, .. } = resolve(&custom, "invariants")? else {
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
            let Resolved::Recipe { from, metrics, .. } = resolve(&tree, "shrink")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&multi, "shrink")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&custom, "shrink")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&Dir(&root), "speed-app")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&rust_only, "speed-build")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&ts_and_swift, "speed-build")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&custom_build, "speed-build")? else {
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
        let Resolved::Recipe { from, metrics, .. } = resolve(&ts_build_only, "speed-build")? else {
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
            assert_eq!(
                parsed.metrics.len(),
                1,
                "expected quoted {{drover}} to parse: {measure}"
            );
        }
        Ok(())
    }

    #[test]
    fn network_recipe_rejects_conflicting_net_metric_names() -> Result<()> {
        for bad_name in ["net-requests", "net-bytes", "net-dupes", "net-slow", "net-custom"] {
            let text = format!(
                "[[metric]]\nname = \"{bad_name}\"\nunit = \"req\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n\n\
                 [network]\ncapture = \"./cap.sh\"\nslow_ms = 500\n"
            );
            let err = parse(&text, ".drover/ratchet/speed-app.toml")
                .err()
                .ok_or_else(|| anyhow::anyhow!("expected `{bad_name}` alongside [network] to be rejected"))?;
            let msg = err.to_string();
            assert!(
                msg.contains(bad_name) && msg.contains("conflicts with `[network]`"),
                "unexpected error for `{bad_name}`: {msg}"
            );
        }

        // Merged built-in recipes with `[network]` + `net-*` metric across languages are also rejected.
        let builtins = [
            Builtin {
                job: "speed-app",
                lang: Lang::Rust,
                text: "[[metric]]\nname = \"net-requests\"\nunit = \"req\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n",
            },
            Builtin {
                job: "speed-app",
                lang: Lang::Ts,
                text: "[network]\ncapture = \"./cap.sh\"\nslow_ms = 500\n",
            },
        ];
        let tree = files(&[("Cargo.toml", ""), ("package.json", "{}")]);
        let merged_err = resolve_with(&tree, "speed-app", &builtins)
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected merged built-in conflict to fail"))?;
        assert!(
            merged_err.to_string().contains("conflicts with `[network]`"),
            "{merged_err:#}"
        );

        // Non-conflicting explicit metric alongside `[network]` is allowed.
        let mixed = "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n\n\
                     [network]\ncapture = \"./cap.sh\"\nslow_ms = 500\n";
        let parsed = parse(mixed, ".drover/ratchet/speed-app.toml")?;
        assert_eq!(parsed.metrics.len(), 1);
        assert!(parsed.network.is_some());

        // `net-*` explicit metric without `[network]` remains allowed.
        let plain_net =
            "[[metric]]\nname = \"net-requests\"\nunit = \"req\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n";
        let parsed_plain = parse(plain_net, ".drover/ratchet/speed-app.toml")?;
        assert_eq!(parsed_plain.metrics.len(), 1);
        assert!(parsed_plain.network.is_none());
        Ok(())
    }

    #[cfg(unix)]
    fn assert_symlink_recipes_fail(root: &Path, ratchet_dir: &Path, recipe_path: &Path) -> Result<()> {
        use std::os::unix::fs::symlink;

        let valid_custom =
            "[[metric]]\nname = \"custom\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n";
        let external = root.join("external-shrink.toml");
        std::fs::write(&external, valid_custom)?;
        std::fs::remove_file(recipe_path)?;
        symlink(&external, recipe_path)?;
        let link_err = resolve(&Dir(root), "shrink")
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected symlinked custom recipe to fail"))?;
        assert!(link_err.to_string().contains("non-regular"), "{link_err:#}");

        std::fs::remove_file(recipe_path)?;
        symlink("/dev/zero", recipe_path)?;
        assert!(resolve(&Dir(root), "shrink").is_err());

        let ext_dir = root.join("external-ratchet");
        std::fs::create_dir_all(&ext_dir)?;
        std::fs::write(ext_dir.join("shrink.toml"), valid_custom)?;
        std::fs::remove_dir_all(ratchet_dir)?;
        symlink(&ext_dir, ratchet_dir)?;
        let dir_link_err = resolve(&Dir(root), "shrink")
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected symlinked ratchet dir to fail"))?;
        assert!(dir_link_err.to_string().contains("symlink"), "{dir_link_err:#}");
        std::fs::remove_file(ratchet_dir)?;
        std::fs::create_dir_all(ratchet_dir)?;
        Ok(())
    }

    #[test]
    fn dir_resolve_propagates_read_errors_instead_of_falling_back_to_builtins() -> Result<()> {
        struct CleanDir(std::path::PathBuf);
        impl Drop for CleanDir {
            fn drop(&mut self) {
                drop(std::fs::remove_dir_all(&self.0));
            }
        }
        let dir = CleanDir(std::env::temp_dir().join(format!("drv-ratchet-recipe-err-{}", std::process::id())));
        drop(std::fs::remove_dir_all(&dir.0));
        std::fs::create_dir_all(&dir.0)?;
        let root = dir.0.as_path();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n")?;

        // Genuinely absent custom recipe falls back to built-in Rust `shrink` recipe.
        let Resolved::Recipe { from, .. } = resolve(&Dir(root), "shrink")? else {
            bail!("expected built-in fallback when custom recipe is absent");
        };
        assert!(matches!(from, Source::Builtin(ref langs) if langs.contains(&Lang::Rust)));

        // Oversized custom recipe (> 256 KiB) must fail instead of falling back to built-ins.
        let ratchet_dir = root.join(".drover/ratchet");
        std::fs::create_dir_all(&ratchet_dir)?;
        let recipe_path = ratchet_dir.join("shrink.toml");
        let valid_custom =
            "[[metric]]\nname = \"custom\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n";
        std::fs::write(&recipe_path, format!("{valid_custom}# {}\n", "x".repeat(300 * 1024)))?;
        let big_err = resolve(&Dir(root), "shrink")
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected oversized custom recipe to fail"))?;
        assert!(big_err.to_string().contains("exceeds max size"), "{big_err:#}");

        #[cfg(unix)]
        assert_symlink_recipes_fail(root, &ratchet_dir, &recipe_path)?;

        // Valid regular custom recipe wins over built-ins.
        std::fs::write(&recipe_path, valid_custom)?;
        let Resolved::Recipe { from, metrics, .. } = resolve(&Dir(root), "shrink")? else {
            bail!("expected repo recipe");
        };
        assert_eq!(from, Source::Repo);
        assert_eq!(metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["custom"]);
        Ok(())
    }

    struct TempGitRepo(std::path::PathBuf);

    impl Drop for TempGitRepo {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    impl TempGitRepo {
        fn new(label: &str) -> Result<Self> {
            let path = std::env::temp_dir().join(format!("drv-ratchet-{label}-{}", std::process::id()));
            drop(std::fs::remove_dir_all(&path));
            std::fs::create_dir_all(&path)?;
            let repo = Self(path);
            repo.git(&["init", "-q"])?;
            repo.git(&["config", "user.email", "test@example.com"])?;
            repo.git(&["config", "user.name", "Test"])?;
            Ok(repo)
        }

        fn git(&self, args: &[&str]) -> Result<String> {
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", crate::tests::test_git_config())
                .args(args)
                .current_dir(&self.0)
                .output()
                .with_context(|| format!("git {}", args.join(" ")))?;
            if !out.status.success() {
                bail!(
                    "git {} failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }

        fn commit_all(&self, msg: &str) -> Result<String> {
            self.git(&["add", "-A"])?;
            self.git(&["commit", "-q", "-m", msg])?;
            self.git(&["rev-parse", "HEAD"])
        }
    }

    #[test]
    fn dir_and_git_tree_agree_on_large_package_json_and_oversized_recipe() -> Result<()> {
        let repo = TempGitRepo::new("large-pkg-parity")?;
        let root = repo.0.as_path();

        // > 256 KiB package.json must still be detected and keep its `--pm-script` metrics in both readers.
        let padding = "x".repeat(300 * 1024);
        let big_pkg = format!(
            r#"{{"name":"monorepo","scripts":{{"build":"vite build","test":"vitest run"}},"pad":"{padding}"}}"#
        );
        std::fs::write(root.join("package.json"), &big_pkg)?;
        let sha = repo.commit_all("large package.json")?;

        let dir_tree = Dir(root);
        let git_tree = super::super::lab::GitTree { dir: root, sha: &sha };
        assert_eq!(detect(&dir_tree), vec![Lang::Ts]);
        assert_eq!(detect(&git_tree), vec![Lang::Ts]);

        let dir_res = resolve(&dir_tree, "speed-build")?;
        let git_res = resolve(&git_tree, "speed-build")?;
        assert_eq!(dir_res, git_res);
        let Resolved::Recipe { from, metrics, .. } = dir_res else {
            bail!("expected ts speed-build recipe for large package.json");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Ts]));
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["build-ts-ms", "test-ts-ms"]
        );

        // Oversized repo-owned `.drover/ratchet/shrink.toml` (> 256 KiB) must fail in both Dir and GitTree.
        let ratchet_dir = root.join(".drover/ratchet");
        std::fs::create_dir_all(&ratchet_dir)?;
        std::fs::write(
            ratchet_dir.join("shrink.toml"),
            format!(
                "[[metric]]\nname = \"custom\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n# {padding}\n"
            ),
        )?;
        let sha_big = repo.commit_all("oversized custom recipe")?;
        let git_big = super::super::lab::GitTree {
            dir: root,
            sha: &sha_big,
        };
        assert!(resolve(&Dir(root), "shrink").is_err());
        assert!(resolve(&git_big, "shrink").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dir_and_git_tree_agree_on_symlinked_markers() -> Result<()> {
        use std::os::unix::fs::symlink;

        let repo = TempGitRepo::new("symlink-marker-parity")?;
        let root = repo.0.as_path();

        // Monorepo layout: root Cargo.toml and package.json are relative symlinks into subpackages.
        std::fs::create_dir_all(root.join("crates/app"))?;
        std::fs::write(root.join("crates/app/Cargo.toml"), "[package]\nname = \"app\"\n")?;
        symlink("crates/app/Cargo.toml", root.join("Cargo.toml"))?;

        std::fs::create_dir_all(root.join("apps/web"))?;
        std::fs::write(
            root.join("apps/web/package.json"),
            r#"{"scripts":{"build":"vite build"}}"#,
        )?;
        symlink("apps/web/package.json", root.join("package.json"))?;

        let sha = repo.commit_all("symlinked markers")?;
        let dir_tree = Dir(root);
        let git_tree = super::super::lab::GitTree { dir: root, sha: &sha };
        assert_eq!(detect(&dir_tree), vec![Lang::Rust, Lang::Ts]);
        assert_eq!(detect(&git_tree), vec![Lang::Rust, Lang::Ts]);

        for job in ["shrink", "speed-build", "bug-tests", "invariants"] {
            let dir_res = resolve(&dir_tree, job)?;
            let git_res = resolve(&git_tree, job)?;
            assert_eq!(dir_res, git_res, "Dir and GitTree disagreed on `{job}`");
        }
        let Resolved::Recipe { metrics, .. } = resolve(&dir_tree, "speed-build")? else {
            bail!("expected speed-build recipe");
        };
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["build-rust-ms", "test-rust-ms", "build-ts-ms"]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dir_and_git_tree_agree_on_symlinked_gatekeeper_and_recipe() -> Result<()> {
        use std::os::unix::fs::symlink;

        let repo = TempGitRepo::new("symlink-gk-recipe-parity")?;
        let root = repo.0.as_path();

        // Symlinked `.gatekeeper/config.toml` alone anchors `invariants/any.toml` in both Dir and GitTree.
        std::fs::create_dir_all(root.join("shared"))?;
        std::fs::write(root.join("shared/gk.toml"), "packs = [\"core\"]\n")?;
        std::fs::create_dir_all(root.join(".gatekeeper"))?;
        symlink("../shared/gk.toml", root.join(".gatekeeper/config.toml"))?;

        let sha_gk = repo.commit_all("symlinked gatekeeper config")?;
        let git_gk = super::super::lab::GitTree {
            dir: root,
            sha: &sha_gk,
        };
        let dir_inv = resolve(&Dir(root), "invariants")?;
        let git_inv = resolve(&git_gk, "invariants")?;
        assert_eq!(dir_inv, git_inv);
        let Resolved::Recipe { from, metrics, .. } = dir_inv else {
            bail!("expected gatekeeper-anchored invariants recipe");
        };
        assert_eq!(from, Source::Builtin(vec![Lang::Any]));
        assert_eq!(metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["laws"]);

        // Symlinked `.drover/ratchet/shrink.toml` still fails in BOTH Dir and GitTree.
        std::fs::write(
            root.join("shared/shrink.toml"),
            "[[metric]]\nname = \"custom\"\nunit = \"lines\"\nbetter = \"lower\"\nmeasure = \"echo 1\"\n",
        )?;
        std::fs::create_dir_all(root.join(".drover/ratchet"))?;
        symlink("../../shared/shrink.toml", root.join(".drover/ratchet/shrink.toml"))?;
        let sha_bad = repo.commit_all("symlinked custom recipe")?;
        let git_bad = super::super::lab::GitTree {
            dir: root,
            sha: &sha_bad,
        };
        assert!(resolve(&Dir(root), "shrink").is_err());
        assert!(resolve(&git_bad, "shrink").is_err());
        Ok(())
    }
}
