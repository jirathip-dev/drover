//! Interleaved runs, medians and the noise band (ADR §2). Processes go through a [`Runner`].

use super::recipe::{Better, Metric, Network};
use super::verdict::Row;
use crate::har::{self, Scrubbed, HAR_DIR_ENV};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The process door: run `cmd` under `sh` in `cwd` within `budget_secs`; its stdout.
pub(crate) trait Runner {
    fn run(&self, cwd: &Path, cmd: &str, budget_secs: u64) -> Result<String>;

    fn run_with_env(&self, cwd: &Path, cmd: &str, budget_secs: u64, env: &[(&str, &str)]) -> Result<String> {
        let _ = env;
        self.run(cwd, cmd, budget_secs)
    }
}

/// The last non-empty stdout line as one finite number (`_` and `,` digit separators allowed).
pub(crate) fn parse_value(stdout: &str) -> Result<f64> {
    let line = stdout
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .ok_or_else(|| anyhow!("measure printed nothing; its last stdout line must be one number"))?;
    let clean: String = line.chars().filter(|c| *c != '_' && *c != ',').collect();
    match clean.parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(v),
        _ => bail!("measure's last stdout line `{line}` is not one number"),
    }
}

fn sorted(values: &[f64]) -> Vec<f64> {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    v
}

/// The median of sorted `v` (NaN when empty).
fn median_sorted(v: &[f64]) -> f64 {
    let n = v.len();
    let mid = n / 2;
    match (v.get(mid), mid.checked_sub(1).and_then(|i| v.get(i))) {
        (Some(hi), Some(lo)) if n.is_multiple_of(2) => (hi + lo) / 2.0,
        (Some(m), _) => *m,
        _ => f64::NAN,
    }
}

pub(crate) fn median(values: &[f64]) -> f64 {
    median_sorted(&sorted(values))
}

/// The interquartile range (Tukey's hinges: the medians of the lower and upper halves) over the median, in
/// percent; 0 for fewer than two runs or a zero median.
pub(crate) fn iqr_pct(values: &[f64]) -> f64 {
    let v = sorted(values);
    let med = median_sorted(&v);
    if v.len() < 2 || med == 0.0 {
        return 0.0;
    }
    let half = v.len() / 2;
    let lower = v.get(..half).unwrap_or_default();
    let upper = v.get(v.len() - half..).unwrap_or_default();
    (median_sorted(upper) - median_sorted(lower)) / med.abs() * 100.0
}

/// `max(noise_pct, observed)`, where observed is the base runs' IQR over their median.
pub(crate) fn band_pct(noise_pct: f64, base_runs: &[f64]) -> f64 {
    noise_pct.max(iqr_pct(base_runs))
}

/// The per-run budget of `m`: its own `budget_secs`, capped by `max_secs`.
pub(crate) fn budget(m: &Metric, max_secs: u64) -> u64 {
    m.budget_secs.map_or(max_secs, |b| b.min(max_secs))
}

/// The per-capture budget of `net`: its own `budget_secs`, capped by `max_secs`.
pub(crate) fn network_budget(net: &Network, max_secs: u64) -> u64 {
    net.budget_secs.map_or(max_secs, |b| b.min(max_secs))
}

/// Quote `s` for POSIX `sh -c` when it is empty or contains spaces or shell metacharacters.
pub(crate) fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b':' | b'@'));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Escape `s` for placement inside a POSIX single-quoted string (`'...'`).
fn escape_single_quoted(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// Escape `s` for placement inside a POSIX double-quoted string (`"..."`).
fn escape_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Replace `{drover}` in `template` safely for its POSIX shell quote context:
/// unquoted occurrences are shell-quoted, while occurrences inside `'...'` or `"..."` are escaped for that quote
/// context so recipes using `"{drover}"`, `'{drover}'`, or double-quoted strings keep working on paths with spaces
/// or shell metacharacters.
pub(crate) fn substitute_drover(template: &str, drover: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    const PLACEHOLDER: &str = "{drover}";
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    let mut quote = Quote::None;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(PLACEHOLDER) {
            match quote {
                Quote::None => out.push_str(&shell_quote(drover)),
                Quote::Single => out.push_str(&escape_single_quoted(drover)),
                Quote::Double => out.push_str(&escape_double_quoted(drover)),
            }
            rest = after;
            continue;
        }
        let mut chars = rest.chars();
        let Some(ch) = chars.next() else {
            break;
        };
        rest = chars.as_str();
        out.push(ch);
        match (quote, ch) {
            (Quote::None | Quote::Double, '\\') => {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                    rest = chars.as_str();
                }
            }
            (Quote::None, '\'') => quote = Quote::Single,
            (Quote::None, '"') => quote = Quote::Double,
            (Quote::Single, '\'') | (Quote::Double, '"') => quote = Quote::None,
            _ => {}
        }
    }
    out
}

/// `m.measure` with `{drover}` replaced safely for its POSIX shell quote context.
pub(crate) fn command(m: &Metric, drover: &str) -> String {
    substitute_drover(&m.measure, drover)
}

/// Run `m` `runs` times in `cwd`; the values.
pub(crate) fn sample(runner: &dyn Runner, cwd: &Path, m: &Metric, drover: &str, max_secs: u64) -> Result<Vec<f64>> {
    let cmd = command(m, drover);
    (0..m.runs)
        .map(|_| parse_value(&runner.run(cwd, &cmd, budget(m, max_secs))?).map_err(|e| anyhow!("{}: {e}", m.name)))
        .collect()
}

/// How long the check part's runs may take: each one, and all of them together.
#[derive(Clone, Copy)]
pub(crate) struct Limits<'a> {
    /// One run's cap (`ratchet_measure_max_minutes`).
    pub max_secs: u64,
    /// Seconds left for all the runs (`ratchet_check_max_minutes` from the part's start). Tests use a fake.
    pub left_secs: &'a dyn Fn() -> u64,
}

/// Base and head values of `m`, run interleaved (base, head, base, head…) so drift hits both alike. Each run gets
/// its budget or what `limits.left_secs` says is left, whichever is less.
pub(crate) fn interleaved(
    runner: &dyn Runner,
    base: &Path,
    head: &Path,
    m: &Metric,
    drover: &str,
    limits: Limits<'_>,
) -> Result<(Vec<f64>, Vec<f64>)> {
    let cmd = command(m, drover);
    let secs = budget(m, limits.max_secs);
    let one = |dir: &Path, at: &str| -> Result<f64> {
        let left = (limits.left_secs)();
        if left == 0 {
            bail!(
                "{} at {at}: the ratchet part ran out of time (`ratchet_check_max_minutes` caps all its runs)",
                m.name
            );
        }
        parse_value(&runner.run(dir, &cmd, secs.min(left))?).map_err(|e| anyhow!("{} at {at}: {e}", m.name))
    };
    let mut b = Vec::new();
    let mut h = Vec::new();
    for _ in 0..m.runs {
        b.push(one(base, "base")?);
        h.push(one(head, "head")?);
    }
    Ok((b, h))
}

/// The check part's row for `m` of `job` from its base and head values.
pub(crate) fn row(job: &str, m: &Metric, base: &[f64], head: &[f64]) -> Row {
    Row {
        job: job.to_string(),
        metric: m.name.clone(),
        unit: m.unit.clone(),
        better: m.better,
        base: median(base),
        head: median(head),
        band_pct: band_pct(m.noise_pct, base),
        runs: m.runs,
    }
}

/// One network metric's sampled values across runs.
#[derive(Debug, Clone)]
pub(crate) struct NetworkSeries {
    pub metric: String,
    pub unit: String,
    pub values: Vec<f64>,
}

/// Result of sampling `[network]` in one checkout (weekly run or `drover ratchet measure`).
#[derive(Debug, Clone)]
pub(crate) struct NetworkSample {
    pub series: Vec<NetworkSeries>,
    /// Every run's scrubbed HAR archives (in capture order) so budgets use cross-run medians and no run's findings are lost.
    pub runs: Vec<Vec<Scrubbed>>,
}

/// Result of interleaved A/B `[network]` capture in a PR's `ratchet` check part.
#[derive(Debug, Clone)]
pub struct NetworkAb {
    pub rows: Vec<Row>,
    /// Every base run's scrubbed HAR archives (in capture order) so unsafe requests at base still produce findings.
    pub base_runs: Vec<Vec<Scrubbed>>,
    /// Every head run's scrubbed HAR archives (in capture order) so budgets use cross-run medians and no run's findings are lost.
    pub head_runs: Vec<Vec<Scrubbed>>,
}

static HAR_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Temp directory for `$DROVER_HAR_DIR` that removes itself on drop so raw HAR artifacts never linger.
struct TempHarDir(PathBuf);

impl TempHarDir {
    fn create(tag: &str) -> Result<Self> {
        let seq = HAR_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("drover-har-{tag}-{}-{seq}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).with_context(|| format!("creating temp HAR dir {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHarDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// Run `net.capture` once in `cwd`, scrubbing and deleting all raw HAR files immediately.
fn capture_once(runner: &dyn Runner, cwd: &Path, cmd: &str, budget_secs: u64, tag: &str) -> Result<Vec<Scrubbed>> {
    let tmp = TempHarDir::create(tag)?;
    let dir_str = tmp.path().display().to_string();
    runner
        .run_with_env(cwd, cmd, budget_secs, &[(HAR_DIR_ENV, &dir_str)])
        .with_context(|| format!("network capture `{cmd}`"))?;
    let hars = har::scrub_dir(tmp.path(), false)?;
    if hars.is_empty() {
        bail!("network capture `{cmd}` wrote no `.har` files into ${HAR_DIR_ENV}");
    }
    for har in &hars {
        if har.entries().is_empty() {
            bail!(
                "network capture `{cmd}` recorded 0 requests for screen `{}`",
                har.screen()
            );
        }
    }
    Ok(hars)
}

/// Sorted screen names captured in one run, rejecting duplicate sanitized screen names within a run.
fn run_screens(hars: &[Scrubbed], context: &str) -> Result<Vec<String>> {
    let mut screens: Vec<String> = hars.iter().map(|h| h.screen().to_string()).collect();
    screens.sort();
    for pair in screens.windows(2) {
        if let [a, b] = pair {
            if a == b {
                bail!("{context}: duplicate sanitized screen name `{a}` in one capture");
            }
        }
    }
    Ok(screens)
}

/// Verify that `actual` captured the exact same set of screens as `expected`.
fn check_screen_coverage(
    expected: &[String],
    actual: &[String],
    expected_label: &str,
    actual_label: &str,
) -> Result<()> {
    if expected == actual {
        return Ok(());
    }
    let missing: Vec<&str> = expected
        .iter()
        .filter(|s| !actual.contains(s))
        .map(String::as_str)
        .collect();
    let extra: Vec<&str> = actual
        .iter()
        .filter(|s| !expected.contains(s))
        .map(String::as_str)
        .collect();
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("missing: {}", missing.join(", ")));
    }
    if !extra.is_empty() {
        parts.push(format!("unexpected: {}", extra.join(", ")));
    }
    bail!(
        "network capture screen mismatch between {expected_label} ([{}]) and {actual_label} ([{}]): {}",
        expected.join(", "),
        actual.join(", "),
        parts.join("; ")
    );
}

/// Run `[network]` capture `net.runs` times in `cwd`, returning every network metric's series plus every run's
/// scrubbed HAR archives.
pub(crate) fn sample_network(
    runner: &dyn Runner,
    cwd: &Path,
    net: &Network,
    drover: &str,
    max_secs: u64,
) -> Result<NetworkSample> {
    if net.runs == 0 {
        bail!("network capture requires at least 1 run");
    }
    let cmd = substitute_drover(&net.capture, drover);
    let secs = network_budget(net, max_secs);
    let want = usize::try_from(net.runs).unwrap_or(0);
    let mut expected_screens: Option<Vec<String>> = None;
    let mut order: Vec<(String, String)> = Vec::new();
    let mut by_metric: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut all_runs = Vec::with_capacity(want);

    for i in 0..net.runs {
        let hars = capture_once(runner, cwd, &cmd, secs, &format!("sample-{i}"))?;
        let run_label = format!("run {}", i + 1);
        let screens = run_screens(&hars, &format!("network capture {run_label}"))?;
        if let Some(expected) = &expected_screens {
            check_screen_coverage(expected, &screens, "run 1", &run_label)?;
        } else {
            expected_screens = Some(screens);
        }
        let nums = har::numbers(&hars, net.slow_ms);
        for n in nums {
            if !by_metric.contains_key(&n.metric) {
                order.push((n.metric.clone(), n.unit.clone()));
            }
            by_metric.entry(n.metric).or_default().push(n.value);
        }
        all_runs.push(hars);
    }

    let mut series = Vec::with_capacity(order.len());
    for (metric, unit) in order {
        let values = by_metric.remove(&metric).unwrap_or_default();
        if values.len() != want {
            bail!(
                "network metric `{metric}` sample count mismatch: expected {want} runs, got {}",
                values.len()
            );
        }
        series.push(NetworkSeries { metric, unit, values });
    }
    Ok(NetworkSample { series, runs: all_runs })
}

fn record_ab_numbers(
    hars: &[Scrubbed],
    slow_ms: u64,
    order: &mut Vec<(String, String)>,
    target: &mut BTreeMap<String, Vec<f64>>,
    other: &BTreeMap<String, Vec<f64>>,
) {
    for n in har::numbers(hars, slow_ms) {
        if !target.contains_key(&n.metric) && !other.contains_key(&n.metric) {
            order.push((n.metric.clone(), n.unit.clone()));
        }
        target.entry(n.metric).or_default().push(n.value);
    }
}

fn build_network_ab_rows(
    job: &str,
    net: &Network,
    want: usize,
    order: Vec<(String, String)>,
    base_vals: &BTreeMap<String, Vec<f64>>,
    head_vals: &BTreeMap<String, Vec<f64>>,
) -> Result<Vec<Row>> {
    let mut rows = Vec::with_capacity(order.len());
    for (metric, unit) in order {
        let (Some(b), Some(h)) = (base_vals.get(&metric), head_vals.get(&metric)) else {
            bail!("network metric `{metric}` missing from base or head capture");
        };
        if b.len() != want || h.len() != want {
            bail!(
                "network metric `{metric}` sample count mismatch: expected {want} runs, got base={} head={}",
                b.len(),
                h.len()
            );
        }
        rows.push(Row {
            job: job.to_string(),
            metric,
            unit,
            better: Better::Lower,
            base: median(b),
            head: median(h),
            band_pct: band_pct(net.noise_pct, b),
            runs: net.runs,
        });
    }
    Ok(rows)
}

/// Run `[network]` capture `net.runs` times interleaved (base, head, base, head…) for the `ratchet` check part.
pub(crate) fn interleaved_network(
    runner: &dyn Runner,
    base: &Path,
    head: &Path,
    job: &str,
    net: &Network,
    drover: &str,
    limits: Limits<'_>,
) -> Result<NetworkAb> {
    if net.runs == 0 {
        bail!("network capture requires at least 1 run");
    }
    let cmd = substitute_drover(&net.capture, drover);
    let secs = network_budget(net, limits.max_secs);
    let want = usize::try_from(net.runs).unwrap_or(0);
    let mut expected_screens: Option<Vec<String>> = None;
    let mut order: Vec<(String, String)> = Vec::new();
    let mut base_vals: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut head_vals: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut base_runs = Vec::with_capacity(want);
    let mut head_runs = Vec::with_capacity(want);

    let run_side = |dir: &Path, at: &str, idx: u32| -> Result<Vec<Scrubbed>> {
        let left = (limits.left_secs)();
        if left == 0 {
            bail!(
                "network capture at {at}: the ratchet part ran out of time (`ratchet_check_max_minutes` caps all its runs)"
            );
        }
        capture_once(runner, dir, &cmd, secs.min(left), &format!("ab-{at}-{idx}"))
    };

    for i in 0..net.runs {
        let b_hars = run_side(base, "base", i)?;
        let b_label = format!("base run {}", i + 1);
        let b_screens = run_screens(&b_hars, &b_label)?;
        if let Some(expected) = &expected_screens {
            check_screen_coverage(expected, &b_screens, "base run 1", &b_label)?;
        } else {
            expected_screens = Some(b_screens.clone());
        }
        record_ab_numbers(&b_hars, net.slow_ms, &mut order, &mut base_vals, &head_vals);
        base_runs.push(b_hars);

        let h_hars = run_side(head, "head", i)?;
        let h_label = format!("head run {}", i + 1);
        let h_screens = run_screens(&h_hars, &h_label)?;
        let expected = expected_screens.as_deref().unwrap_or(&b_screens);
        check_screen_coverage(expected, &h_screens, "base", &h_label)?;
        record_ab_numbers(&h_hars, net.slow_ms, &mut order, &mut head_vals, &base_vals);
        head_runs.push(h_hars);
    }

    let rows = build_network_ab_rows(job, net, want, order, &base_vals, &head_vals)?;
    Ok(NetworkAb {
        rows,
        base_runs,
        head_runs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ratchet::recipe::{Better, Guard};
    use std::cell::RefCell;
    use std::path::PathBuf;

    struct Script {
        calls: RefCell<Vec<(PathBuf, String)>>,
        budgets: RefCell<Vec<u64>>,
    }

    impl Runner for Script {
        fn run(&self, cwd: &Path, cmd: &str, budget_secs: u64) -> Result<String> {
            let n = self.calls.borrow().len();
            self.calls.borrow_mut().push((cwd.to_path_buf(), cmd.to_string()));
            self.budgets.borrow_mut().push(budget_secs);
            let v = if cwd.ends_with("base") { 10 + n } else { 20 + n };
            Ok(format!("building…\n{v}\n"))
        }
    }

    fn metric(runs: u32) -> Metric {
        Metric {
            name: "status-ms".into(),
            unit: "ms".into(),
            better: Better::Lower,
            measure: "{drover} bench status".into(),
            runs,
            noise_pct: 2.0,
            guard: Guard::Run,
            paths: vec![],
            setup: vec![],
            budget_secs: Some(60),
        }
    }

    #[test]
    fn runs_interleave_base_and_head_and_substitute_drover() -> Result<()> {
        let script = Script {
            calls: RefCell::new(vec![]),
            budgets: RefCell::new(vec![]),
        };
        let (b, h) = interleaved(
            &script,
            Path::new("/x/base"),
            Path::new("/x/head"),
            &metric(3),
            "/bin/drover",
            limits(30, &|| 3600),
        )?;
        let calls = script.calls.borrow();
        let dirs: Vec<_> = calls.iter().map(|(d, _)| d.display().to_string()).collect();
        assert_eq!(dirs, ["/x/base", "/x/head", "/x/base", "/x/head", "/x/base", "/x/head"]);
        assert!(calls.iter().all(|(_, c)| c == "/bin/drover bench status"));
        assert_eq!((b, h), (vec![10.0, 12.0, 14.0], vec![21.0, 23.0, 25.0]));
        Ok(())
    }

    fn limits(max_secs: u64, left_secs: &dyn Fn() -> u64) -> Limits<'_> {
        Limits { max_secs, left_secs }
    }

    #[test]
    fn the_total_deadline_caps_each_run_and_stops_the_rest() {
        let script = Script {
            calls: RefCell::new(vec![]),
            budgets: RefCell::new(vec![]),
        };
        let (base, head) = (Path::new("/x/base"), Path::new("/x/head"));
        // Less left than one run's budget: the run gets what is left, then nothing more starts.
        let clock = std::cell::Cell::new(20);
        let left = || clock.replace(0);
        let spent = interleaved(&script, base, head, &metric(3), "d", limits(60, &left));
        assert!(spent.is_err_and(|e| e
            .to_string()
            .contains("status-ms at head: the ratchet part ran out of time")));
        assert_eq!(*script.budgets.borrow(), [20]);
    }

    #[test]
    fn medians_bands_and_values() -> Result<()> {
        assert!((median(&[5.0, 1.0, 3.0]) - 3.0).abs() < f64::EPSILON);
        assert!((median(&[1.0, 2.0, 3.0, 4.0]) - 2.5).abs() < f64::EPSILON);
        // A count has no spread: the band is the noise floor.
        assert!(band_pct(0.0, &[42.0]).abs() < f64::EPSILON);
        // Noisy base runs widen the band past noise_pct.
        assert!(band_pct(3.0, &[90.0, 100.0, 100.0, 100.0, 110.0]) > 3.0);
        assert!((parse_value("warming up\n96,412\n\n")? - 96_412.0).abs() < f64::EPSILON);
        assert!(parse_value("").is_err());
        assert!(parse_value("12 MB").is_err());
        assert!(parse_value("NaN").is_err());
        assert_eq!(budget(&metric(1), 30), 30);
        assert_eq!(budget(&metric(1), 600), 60);
        Ok(())
    }

    #[test]
    fn command_shell_quotes_drover_paths_with_spaces_or_quotes() {
        let mut m = metric(1);
        assert_eq!(command(&m, "/bin/drover"), "/bin/drover bench status");
        assert_eq!(
            command(&m, "/Users/me/Library/Application Support/drover/drover"),
            "'/Users/me/Library/Application Support/drover/drover' bench status"
        );
        assert_eq!(
            command(&m, "/tmp/it's a dir/drover"),
            "'/tmp/it'\\''s a dir/drover' bench status"
        );
        assert_eq!(shell_quote(""), "''");

        // Double-quoted placeholder escapes `$`, `"`, `\`, `` ` `` without injecting literal single quotes.
        m.measure = "\"{drover}\" bench status".into();
        assert_eq!(
            command(&m, "/tmp/my $dir/drover"),
            "\"/tmp/my \\$dir/drover\" bench status"
        );
        assert_eq!(
            command(&m, "/tmp/it's a dir/drover"),
            "\"/tmp/it's a dir/drover\" bench status"
        );

        // Single-quoted placeholder escapes embedded single quotes without double-wrapping.
        m.measure = "'{drover}' bench status".into();
        assert_eq!(
            command(&m, "/tmp/it's a dir/drover"),
            "'/tmp/it'\\''s a dir/drover' bench status"
        );

        // Larger double-quoted string does not get literal single quotes injected.
        m.measure = "echo \"bin={drover}\" && sh -c \"exec \\\"{drover}\\\" bench\"".into();
        assert_eq!(
            command(&m, "/tmp/my dir/drover"),
            "echo \"bin=/tmp/my dir/drover\" && sh -c \"exec \\\"/tmp/my dir/drover\\\" bench\""
        );
    }

    const DEFAULT_HAR: &str = r#"{"log":{"version":"1.2","entries":[{"startedDateTime":"2026-12-20T10:00:00.000Z","time":10.0,"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200,"content":{"size":100},"_transferSize":100}}]}}"#;

    struct HarRunner {
        plan: RefCell<std::collections::VecDeque<Vec<(&'static str, &'static str)>>>,
    }

    impl HarRunner {
        fn screens<const N: usize>(runs: [Vec<&'static str>; N]) -> Self {
            Self {
                plan: RefCell::new(
                    runs.into_iter()
                        .map(|screens| screens.into_iter().map(|name| (name, DEFAULT_HAR)).collect())
                        .collect(),
                ),
            }
        }

        fn raw<const N: usize>(payloads: [(&'static str, &'static str); N]) -> Self {
            Self {
                plan: RefCell::new(payloads.into_iter().map(|entry| vec![entry]).collect()),
            }
        }
    }

    impl Runner for HarRunner {
        fn run(&self, _cwd: &Path, _cmd: &str, _budget_secs: u64) -> Result<String> {
            Ok(String::new())
        }

        fn run_with_env(&self, _cwd: &Path, _cmd: &str, _budget_secs: u64, env: &[(&str, &str)]) -> Result<String> {
            let har_dir = env
                .iter()
                .find_map(|(k, v)| (*k == HAR_DIR_ENV).then_some(*v))
                .ok_or_else(|| anyhow!("missing {HAR_DIR_ENV}"))?;
            let screens = self
                .plan
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| anyhow!("unexpected capture call"))?;
            for (name, body) in screens {
                std::fs::write(Path::new(har_dir).join(format!("{name}.har")), body)?;
            }
            Ok(String::new())
        }
    }

    fn test_network(runs: u32) -> Network {
        Network {
            capture: "./cap.sh".into(),
            runs,
            noise_pct: 5.0,
            budget_secs: Some(60),
            slow_ms: 800,
            allow_hosts: vec![],
            unbounded_bytes: 2 * 1024 * 1024,
            n_plus_one_threshold: 5,
            max_requests: None,
            max_bytes: None,
            max_dupes: None,
            max_slow: None,
            max_waterfall_ms: None,
        }
    }

    #[test]
    fn interleaved_network_rejects_missing_or_extra_screens_across_checkouts() {
        let missing_head = HarRunner::screens([vec!["home", "checkout"], vec!["home"]]);
        let err = interleaved_network(
            &missing_head,
            Path::new("/x/base"),
            Path::new("/x/head"),
            "speed-app",
            &test_network(1),
            "drover",
            limits(60, &|| 600),
        );
        assert!(
            err.is_err_and(|e| e.to_string().contains("screen mismatch") && e.to_string().contains("checkout")),
            "head dropping a screen must fail instead of looking like an improvement"
        );

        let extra_head = HarRunner::screens([vec!["home"], vec!["home", "extra"]]);
        let err = interleaved_network(
            &extra_head,
            Path::new("/x/base"),
            Path::new("/x/head"),
            "speed-app",
            &test_network(1),
            "drover",
            limits(60, &|| 600),
        );
        assert!(err.is_err_and(|e| e.to_string().contains("unexpected: extra")));
    }

    #[test]
    fn sample_network_rejects_screen_drift_and_duplicate_sanitized_screens() {
        let drift = HarRunner::screens([vec!["home", "checkout"], vec!["home"]]);
        let err = sample_network(&drift, Path::new("/x/head"), &test_network(2), "drover", 60);
        assert!(err.is_err_and(|e| e.to_string().contains("screen mismatch") && e.to_string().contains("checkout")));

        let dup_names = HarRunner::screens([vec!["home_page", "home-page"]]);
        let err = sample_network(&dup_names, Path::new("/x/head"), &test_network(1), "drover", 60);
        assert!(err.is_err_and(|e| e.to_string().contains("duplicate sanitized screen name `home-page`")));
    }

    #[test]
    fn network_capture_rejects_malformed_empty_log_and_zero_entry_hars() {
        const VALID: &str = r#"{"log":{"entries":[{"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200}}]}}"#;
        let malformed = HarRunner::raw([("home", r#"{"log":{}}"#)]);
        let err = sample_network(&malformed, Path::new("/x/head"), &test_network(1), "drover", 60);
        assert!(err.is_err_and(|e| e.to_string().contains("parsing HAR for `home` failed")));

        let empty_head = HarRunner::raw([("home", VALID), ("home", r#"{"log":{"entries":[]}}"#)]);
        let err = interleaved_network(
            &empty_head,
            Path::new("/x/base"),
            Path::new("/x/head"),
            "speed-app",
            &test_network(1),
            "drover",
            limits(60, &|| 600),
        );
        assert!(
            err.is_err_and(|e| e.to_string().contains("recorded 0 requests for screen `home`")),
            "0-request head capture must fail instead of looking like an improvement"
        );
    }
}
