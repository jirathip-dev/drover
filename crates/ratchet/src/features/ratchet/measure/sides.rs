use super::{budget, command, shown_value, Limits, Runner};
use crate::process::{is_host_fault, unless_stopped};
use crate::ratchet::recipe::Metric;
use anyhow::{anyhow, bail, Context, Error, Result};
use std::path::Path;

#[derive(Clone, Copy)]
pub(crate) struct Side<'a> {
    pub at: &'static str,
    pub dir: &'a Path,
    pub sha: &'a str,
}

impl std::fmt::Display for Side<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.at, self.sha.get(..7).unwrap_or(self.sha))
    }
}

/// Marks a measurement that failed at the base, while every run at the head gave a value.
#[derive(Debug)]
pub struct BaseOnly;

impl std::fmt::Display for BaseOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nothing to compare with, it fails before this change and works with it")
    }
}

fn base_failed(err: Error, at_head: impl FnOnce() -> Result<()>) -> Error {
    if is_host_fault(&err) {
        return err;
    }
    let both = |err: Error| match at_head().map_err(unless_stopped) {
        Ok(()) => err.context(BaseOnly),
        Err(Ok(head)) if is_host_fault(&head) => head,
        Err(Ok(head)) => anyhow!("{err:#}; {head:#}"),
        Err(Err(stopped)) => stopped,
    };
    unless_stopped(err).map_or_else(|stopped| stopped, both)
}

pub(crate) fn interleaved(
    runner: &dyn Runner,
    base: Side<'_>,
    head: Side<'_>,
    m: &Metric,
    drover: &str,
    limits: Limits<'_>,
) -> Result<(Vec<f64>, Vec<f64>)> {
    let cmd = command(m, drover);
    let secs = budget(m, limits.max_secs);
    let one = |side: Side<'_>| -> Result<f64> {
        let left = (limits.left_secs)();
        if left == 0 {
            bail!(
                "{} at {side}: the ratchet part ran out of time (`ratchet_check_max_minutes` caps all its runs)",
                m.name
            );
        }
        let ran = runner.run(side.dir, &cmd, secs.min(left));
        ran.and_then(|out| shown_value(runner, &out))
            .with_context(|| format!("{} at {side}", m.name))
    };
    let mut b = Vec::new();
    let mut h = Vec::new();
    for run in 0..m.runs {
        let rest = || (run..m.runs).try_for_each(|_| one(head).map(drop));
        b.push(one(base).map_err(|e| base_failed(e, rest))?);
        h.push(one(head)?);
    }
    Ok((b, h))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{limits, metric, sides};
    use super::*;
    use crate::process::Stopped;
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

    #[test]
    fn runs_interleave_base_and_head_and_substitute_drover() -> Result<()> {
        let script = Script {
            calls: RefCell::new(vec![]),
            budgets: RefCell::new(vec![]),
        };
        let (base, head) = sides();
        let (b, h) = interleaved(&script, base, head, &metric(3), "/bin/drover", limits(30, &|| 3600))?;
        let calls = script.calls.borrow();
        let dirs: Vec<_> = calls.iter().map(|(d, _)| d.display().to_string()).collect();
        assert_eq!(dirs, ["/x/base", "/x/head", "/x/base", "/x/head", "/x/base", "/x/head"]);
        assert!(calls.iter().all(|(_, c)| c == "/bin/drover bench status"));
        assert_eq!((b, h), (vec![10.0, 12.0, 14.0], vec![21.0, 23.0, 25.0]));
        Ok(())
    }

    #[test]
    fn the_total_deadline_caps_each_run_and_stops_the_rest() {
        let script = Script {
            calls: RefCell::new(vec![]),
            budgets: RefCell::new(vec![]),
        };
        let (base, head) = sides();
        let clock = std::cell::Cell::new(20);
        let left = || clock.replace(0);
        let spent = interleaved(&script, base, head, &metric(3), "d", limits(60, &left));
        assert!(spent.is_err_and(|e| e
            .to_string()
            .contains("status-ms at head (bbbbbbb): the ratchet part ran out of time")));
        assert_eq!(*script.budgets.borrow(), [20]);
    }

    struct Broken {
        side: &'static str,
        stopped: bool,
    }

    impl Runner for Broken {
        fn run(&self, cwd: &Path, _cmd: &str, _budget_secs: u64) -> Result<String> {
            if self.side != "both" && !cwd.ends_with(self.side) {
                return Ok("7".into());
            }
            if self.stopped {
                return Err(Stopped.into());
            }
            bail!("measure `cargo test` failed (exit status: 1)")
        }
    }

    #[test]
    fn bug_210_a_failed_measure_names_its_side_and_commit() -> Result<()> {
        let (base, head) = sides();
        for (side, named) in [("base", "base (aaaaaaa)"), ("head", "head (bbbbbbb)")] {
            let broken = Broken { side, stopped: false };
            let err = interleaved(&broken, base, head, &metric(1), "d", limits(60, &|| 600)).err();
            let err = err.context("a measure that fails")?;
            assert_eq!(err.is::<BaseOnly>(), side == "base");
            let failed = format!("status-ms at {named}: measure `cargo test` failed (exit status: 1)");
            assert!(format!("{err:#}").ends_with(&failed), "{err:#}");
        }
        let broken = Broken {
            side: "both",
            stopped: false,
        };
        let err = interleaved(&broken, base, head, &metric(1), "d", limits(60, &|| 600)).err();
        let err = err.context("a measure that fails")?;
        let said = format!("{err:#}");
        assert!(!err.is::<BaseOnly>() && said.contains("at base (aaaaaaa)") && said.contains("at head (bbbbbbb)"));
        Ok(())
    }

    struct FailsFirstBaseAndLastHead(RefCell<u32>);

    impl Runner for FailsFirstBaseAndLastHead {
        fn run(&self, cwd: &Path, _cmd: &str, _budget_secs: u64) -> Result<String> {
            if cwd.ends_with("base") {
                bail!("the base is broken");
            }
            *self.0.borrow_mut() += 1;
            if *self.0.borrow() == 3 {
                bail!("the head broke on its last run");
            }
            Ok("7".into())
        }
    }

    #[test]
    fn bug_210_the_head_must_work_in_every_run_to_blame_only_the_base() -> Result<()> {
        let (base, head) = sides();
        for (runs, only_base) in [(2, true), (3, false)] {
            let flaky = FailsFirstBaseAndLastHead(RefCell::new(0));
            let err = interleaved(&flaky, base, head, &metric(runs), "d", limits(60, &|| 600)).err();
            let err = err.context("a measure that fails")?;
            assert_eq!((err.is::<BaseOnly>(), flaky.0.take()), (only_base, runs), "{err:#}");
        }
        Ok(())
    }

    #[test]
    fn a_stopped_measure_is_still_seen_as_stopped() -> Result<()> {
        let (base, head) = sides();
        let broken = Broken {
            side: "base",
            stopped: true,
        };
        let err = interleaved(&broken, base, head, &metric(1), "d", limits(60, &|| 600)).err();
        assert!(err.context("a measure that was stopped")?.is::<Stopped>());
        Ok(())
    }
}
