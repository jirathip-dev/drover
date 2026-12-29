use super::recipe::Metric;
use super::verdict::Row;
use anyhow::{anyhow, bail, Result};
use std::path::Path;

mod sides;
pub use sides::BaseOnly;
pub(crate) use sides::{interleaved, Side};

const SHOWN_CHARS: usize = 300;

pub trait Runner {
    fn run(&self, cwd: &Path, cmd: &str, budget_secs: u64) -> Result<String>;

    fn mask(&self, text: &str) -> String {
        text.to_owned()
    }
}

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

fn shown_value(runner: &dyn Runner, stdout: &str) -> Result<f64> {
    parse_value(stdout).map_err(|e| {
        let why = runner.mask(&e.to_string());
        anyhow!("{}", why.chars().take(SHOWN_CHARS).collect::<String>())
    })
}

fn sorted(values: &[f64]) -> Vec<f64> {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    v
}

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

pub(crate) fn band_pct(noise_pct: f64, base_runs: &[f64]) -> f64 {
    noise_pct.max(iqr_pct(base_runs))
}

pub(crate) fn budget(m: &Metric, max_secs: u64) -> u64 {
    m.budget_secs.map_or(max_secs, |b| b.min(max_secs))
}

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

fn escape_single_quoted(s: &str) -> String {
    s.replace('\'', "'\\''")
}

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

pub fn command(m: &Metric, drover: &str) -> String {
    substitute_drover(&m.measure, drover)
}

pub(crate) fn sample(runner: &dyn Runner, cwd: &Path, m: &Metric, drover: &str, max_secs: u64) -> Result<Vec<f64>> {
    let cmd = command(m, drover);
    (0..m.runs)
        .map(|_| {
            shown_value(runner, &runner.run(cwd, &cmd, budget(m, max_secs))?).map_err(|e| anyhow!("{}: {e}", m.name))
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) struct Limits<'a> {
    /// One run's cap (`ratchet_measure_max_minutes`).
    pub max_secs: u64,
    /// Seconds left for all the runs (`ratchet_check_max_minutes` from the part's start). Tests use a fake.
    pub left_secs: &'a dyn Fn() -> u64,
}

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

    pub(super) fn metric(runs: u32) -> Metric {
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

    pub(super) fn limits(max_secs: u64, left_secs: &dyn Fn() -> u64) -> Limits<'_> {
        Limits { max_secs, left_secs }
    }

    #[test]
    fn medians_bands_and_values() -> Result<()> {
        assert!((median(&[5.0, 1.0, 3.0]) - 3.0).abs() < f64::EPSILON);
        assert!((median(&[1.0, 2.0, 3.0, 4.0]) - 2.5).abs() < f64::EPSILON);
        assert!(band_pct(0.0, &[42.0]).abs() < f64::EPSILON);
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

        m.measure = "\"{drover}\" bench status".into();
        assert_eq!(
            command(&m, "/tmp/my $dir/drover"),
            "\"/tmp/my \\$dir/drover\" bench status"
        );
        assert_eq!(
            command(&m, "/tmp/it's a dir/drover"),
            "\"/tmp/it's a dir/drover\" bench status"
        );

        m.measure = "'{drover}' bench status".into();
        assert_eq!(
            command(&m, "/tmp/it's a dir/drover"),
            "'/tmp/it'\\''s a dir/drover' bench status"
        );

        m.measure = "echo \"bin={drover}\" && sh -c \"exec \\\"{drover}\\\" bench\"".into();
        assert_eq!(
            command(&m, "/tmp/my dir/drover"),
            "echo \"bin=/tmp/my dir/drover\" && sh -c \"exec \\\"/tmp/my dir/drover\\\" bench\""
        );
    }

    pub(super) fn sides() -> (Side<'static>, Side<'static>) {
        let side = |at, dir, sha| Side {
            at,
            dir: Path::new(dir),
            sha,
        };
        (
            side("base", "/x/base", "aaaaaaaaaaaa"),
            side("head", "/x/head", "bbbbbbbbbbbb"),
        )
    }
}
