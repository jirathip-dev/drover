//! Interleaved runs, medians and the noise band (ADR §2). Processes go through a [`Runner`].

use super::recipe::Metric;
use super::verdict::Row;
use anyhow::{anyhow, bail, Result};
use std::path::Path;

/// The process door: run `cmd` under `sh` in `cwd` within `budget_secs`; its stdout.
pub(crate) trait Runner {
    fn run(&self, cwd: &Path, cmd: &str, budget_secs: u64) -> Result<String>;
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

/// `m.measure` with `{drover}` replaced safely for its POSIX shell quote context:
/// unquoted occurrences are shell-quoted, while occurrences inside `'...'` or `"..."` are escaped for that quote
/// context so recipes using `"{drover}"`, `'{drover}'`, or double-quoted strings keep working on paths with spaces
/// or shell metacharacters.
pub(crate) fn command(m: &Metric, drover: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    const PLACEHOLDER: &str = "{drover}";
    let mut out = String::with_capacity(m.measure.len());
    let mut rest = m.measure.as_str();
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
}
