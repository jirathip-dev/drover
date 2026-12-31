use super::{read_json, Judged, Plan, REPORT};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Why a failed check runs again. An empty `gates` list means the whole check.
pub struct Repeat<'a> {
    pub failed: &'a [String],
    pub gates: &'a [String],
    pub tail: &'a str,
}

/// The gates to run again after a failed check in `cwd`, or `None` when only the whole check will do.
pub fn gates_to_repeat(cwd: &Path, plan: &Plan) -> Result<Option<Vec<String>>> {
    let report = read_json(&cwd.join(REPORT), "Gatekeeper report")?;
    let judged = plan.judge(&report, 1)?;
    Ok(judged.elsewhere.is_empty().then(|| judged.repeat(plan)).flatten())
}

impl Plan {
    fn legs(&self, gate: &str) -> impl Iterator<Item = &String> {
        let shards = self.gates.get(gate).into_iter().flat_map(|planned| &planned.shards);
        shards.map(|(leg, _)| leg)
    }

    /// Whether `gate` is in a leg that runs after another one, or in a leg that another one runs after.
    pub fn is_chained(&self, gate: &str) -> bool {
        self.legs(gate)
            .any(|leg| self.after.iter().any(|(late, first)| leg == late || leg == first))
    }

    /// Whether `gate` is in a leg that runs after the leg of one of the `failed` gates.
    pub fn is_blocked(&self, gate: &str, failed: &[String]) -> bool {
        let first: Vec<_> = self.legs(gate).filter_map(|leg| self.after.get(leg)).collect();
        failed.iter().any(|f| self.legs(f).any(|leg| first.contains(&leg)))
    }
}

impl Judged {
    pub(super) fn repeat(&self, plan: &Plan) -> Option<Vec<String>> {
        let alone = self.after.is_empty() && !self.failed.iter().any(|gate| plan.is_chained(gate));
        (alone && !self.failed.is_empty()).then(|| self.failed.clone())
    }

    pub(super) fn then(mut self, next: Self) -> Self {
        self.passed.extend(next.passed);
        self.elsewhere.extend(next.elsewhere);
        self.passed.sort();
        Self {
            failed: next.failed,
            after: next.after,
            tests: next.tests,
            ..self
        }
    }
}

/// Whether every shard of `gate`, just run alone in `cwd`, passed. An error means its report and exit code prove nothing.
pub fn gate_passed(cwd: &Path, plan: &Plan, gate: &str, ok: bool) -> Result<bool> {
    let report = read_json(&cwd.join(REPORT), "Gatekeeper report")?;
    let judged = judge_one(plan, gate, &report, i64::from(!ok))?;
    Ok(!judged.passed.is_empty())
}

fn judge_one(plan: &Plan, gate: &str, report: &Value, exit: i64) -> Result<Judged> {
    let planned = plan.gates.get(gate).with_context(|| format!("{gate} is not planned"))?;
    let only = Plan {
        version: plan.version.clone(),
        gates: [(gate.to_string(), planned.alone())].into(),
        after: BTreeMap::new(),
    };
    let judged = only.judge(report, exit)?;
    let seen = [&judged.failed, &judged.passed, &judged.elsewhere];
    ensure!(seen.iter().any(|gates| !gates.is_empty()), "{gate} did not run");
    Ok(judged)
}

pub(super) fn judge_each(plan: &Plan, gates: &[String], runs: &Value, exit: i64) -> Result<Judged> {
    let runs = runs.as_array().context("no list of reports")?;
    ensure!(runs.len() == gates.len(), "not one report for each repeated gate");
    let (mut all, mut red) = (Judged::default(), false);
    for (gate, run) in gates.iter().zip(runs) {
        ensure!(run.get("gate") == Some(&json!(gate)), "no report for {gate}");
        let code = run.get("exit").and_then(Value::as_i64).context("no exit code")?;
        let one = judge_one(plan, gate, run.get("report").context("no report")?, code)?;
        red |= code != 0;
        all.failed.extend(one.failed);
        all.passed.extend(one.passed);
        all.elsewhere.extend(one.elsewhere);
    }
    ensure!(red == (exit != 0), "the gates and exit code {exit} disagree");
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(jobs: &[(&str, &[&str])]) -> Result<Plan> {
        let jobs = jobs.iter().map(|(shard, gates)| {
            let gates: Vec<_> = gates
                .iter()
                .map(|g| json!({"gate": {"id": g}, "decision": "run"}))
                .collect();
            json!({"leg": "all", "shard": shard, "gates": gates})
        });
        Plan::parse("1".into(), &json!({"jobs": jobs.collect::<Vec<_>>()}))
    }

    fn plan() -> Result<Plan> {
        planned(&[("1/1", &["core/pin", "rust/test", "swift/test"])])
    }

    fn sharded(jobs: &[(&str, &[(&str, &Value)])]) -> Value {
        let jobs = jobs.iter().map(|(shard, rows)| {
            let rows: Vec<_> = rows.iter().map(|(id, o)| json!({"id": id, "outcome": o})).collect();
            json!({"leg": "all", "shard": shard, "gates": rows})
        });
        json!({"version": "1", "jobs": jobs.collect::<Vec<_>>()})
    }

    fn report(rows: &[(&str, &Value)]) -> Value {
        sharded(&[("1/1", rows)])
    }

    fn first(pin: &Value, rust: &Value, swift: &Value) -> Result<Option<Vec<String>>> {
        let rows = [("core/pin", pin), ("rust/test", rust), ("swift/test", swift)];
        let plan = plan()?;
        Ok(plan.judge(&report(&rows), 1)?.repeat(&plan))
    }

    #[test]
    fn a_repeat_holds_the_failed_gates_unless_one_blocked_another() -> Result<()> {
        let (red, pass) = (json!({"failed": {"exit": 1}}), json!({"passed": {"slow": false}}));
        let after = json!({"skipped": "after-failed"});
        let mac = json!({"failed": {"cannot-run-here": "macos"}});
        let names = |gates: &[&str]| Some(gates.iter().map(|g| (*g).to_string()).collect::<Vec<_>>());
        assert_eq!(first(&red, &pass, &pass)?, names(&["core/pin"]));
        assert_eq!(first(&red, &red, &pass)?, names(&["core/pin", "rust/test"]));
        assert_eq!(first(&red, &after, &pass)?, None);
        assert_eq!(first(&red, &pass, &mac)?, names(&["core/pin"]));
        assert_eq!(first(&red, &after, &mac)?, None);
        assert_eq!(first(&pass, &pass, &mac)?, None);
        Ok(())
    }

    #[test]
    fn a_repeat_counts_only_with_a_verdict_for_each_of_its_gates() -> Result<()> {
        let gates = ["core/pin".to_string(), "rust/test".to_string()];
        let (pass, red) = (json!({"passed": {"slow": false}}), json!({"failed": {"exit": 1}}));
        let run = |gate: &str, exit: i64, rows: &[(&str, &Value)]| json!({"gate": gate, "exit": exit, "report": report(rows)});
        let plan = plan()?;
        let judge = |runs: &[&Value], exit| judge_each(&plan, &gates, &json!(runs), exit);
        let pin = run("core/pin", 0, &[("core/pin", &pass)]);
        let rust = run("rust/test", 0, &[("rust/test", &pass)]);
        let rust_red = run("rust/test", 1, &[("rust/test", &red)]);
        let all = judge(&[&pin, &rust], 0)?;
        assert_eq!((all.passed.len(), all.failed.len()), (2, 0));
        let one = judge(&[&pin, &rust_red], 1)?;
        assert_eq!((one.passed.len(), one.failed), (1, vec!["rust/test".to_string()]));

        let after = json!({"skipped": "after-failed"});
        let both = json!({"passed": {"slow": false}, "skipped": "after-failed"});
        let mixed = json!({"failed": {"exit": 1}, "passed": {"slow": false}});
        let twice = run("core/pin", 0, &[("core/pin", &pass), ("core/pin", &pass)]);
        let skipped = run("rust/test", 0, &[("rust/test", &after)]);
        let old = json!({"gate": "rust/test", "exit": 0, "report": {"version": "0", "jobs": rust["report"]["jobs"]}});
        for (runs, exit) in [
            (vec![&pin], 0),
            (vec![&pin, &pin], 0),
            (vec![&rust, &pin], 0),
            (vec![&twice, &rust], 0),
            (vec![&twice, &skipped], 0),
            (vec![&pin, &skipped], 0),
            (vec![&pin, &run("rust/test", 0, &[("rust/test", &both)])], 0),
            (vec![&pin, &run("rust/test", 1, &[("rust/test", &mixed)])], 1),
            (vec![&pin, &run("rust/test", 0, &[("rust/test", &json!({}))])], 0),
            (
                vec![&pin, &run("rust/test", 0, &[("rust/test", &json!({"passed": false}))])],
                0,
            ),
            (
                vec![&pin, &run("rust/test", 0, &[("rust/test", &json!({"cached": true}))])],
                0,
            ),
            (vec![&pin, &old], 0),
            (vec![&pin, &run("rust/test", 0, &[])], 0),
            (vec![&pin, &run("rust/test", 0, &[("core/pin", &pass)])], 0),
            (vec![&pin, &run("rust/test", 0, &[("rust/test", &red)])], 0),
            (vec![&run("core/pin", 1, &[("core/pin", &pass)]), &rust_red], 1),
            (vec![&pin, &rust], 1),
            (vec![&pin, &rust_red], 0),
        ] {
            assert!(judge(&runs, exit).is_err(), "{runs:?} {exit}");
        }
        Ok(())
    }

    #[test]
    fn issue_440_a_sharded_gate_needs_a_report_from_each_planned_shard() -> Result<()> {
        let plan = planned(&[
            ("1/3", &["core/pin", "rust/test"]),
            ("2/3", &["rust/test"]),
            ("3/3", &["rust/test"]),
        ])?;
        let (pass, red) = (json!({"passed": {"slow": false}}), json!({"failed": {"exit": 1}}));
        let (empty, unaffected) = (json!({"skipped": "empty-shard"}), json!({"skipped": "ignored-only"}));
        let first = |second: &Value, third: &Value| {
            sharded(&[
                ("1/3", &[("core/pin", &pass), ("rust/test", &pass)]),
                ("2/3", &[("rust/test", second)]),
                ("3/3", &[("rust/test", third)]),
            ])
        };
        let test = vec!["rust/test".to_string()];
        for (second, third) in [(&red, &pass), (&red, &red), (&red, &empty)] {
            let judged = plan.judge(&first(second, third), 1)?;
            assert_eq!(judged.repeat(&plan), Some(test.clone()));
            assert_eq!(judged.passed, ["core/pin"]);
        }
        assert_eq!(plan.judge(&first(&pass, &empty), 0)?.passed, ["core/pin", "rust/test"]);

        let one = |shard, outcome| (shard, vec![("rust/test", outcome)]);
        let alone = |jobs: &[(&str, Vec<(&str, &Value)>)], exit| {
            let jobs: Vec<_> = jobs.iter().map(|(shard, rows)| (*shard, &rows[..])).collect();
            let run = json!({"gate": "rust/test", "exit": exit, "report": sharded(&jobs)});
            judge_each(&plan, &test, &json!([run]), exit)
        };
        let two = [one("1/3", &pass), one("2/3", &pass)];
        let all = |third| [&two[..], &[one("3/3", third)]].concat();
        assert_eq!(alone(&all(&pass), 0)?.passed, test);
        assert_eq!(alone(&all(&empty), 0)?.passed, test);
        let still = alone(&all(&red), 1)?;
        assert_eq!((still.failed, still.passed.len()), (test.clone(), 0));
        for third in [one("2/3", &pass), one("3/4", &pass), one("3/3", &unaffected)] {
            assert!(alone(&[&two[..], &[third]].concat(), 0).is_err());
        }
        assert!(alone(&two, 0).is_err() && alone(&[one("1/1", &pass)], 0).is_err());

        let cut = sharded(&[
            ("1/3", &[("core/pin", &red), ("rust/test", &pass)]),
            ("2/3", &[("rust/test", &pass)]),
        ]);
        assert!(plan.judge(&cut, 1).is_err());
        let pin = json!({"gate": "core/pin", "exit": 0, "report": report(&[("core/pin", &pass)])});
        assert_eq!(
            judge_each(&plan, &["core/pin".into()], &json!([pin]), 0)?.passed,
            ["core/pin"]
        );
        Ok(())
    }

    #[test]
    fn issue_440_a_gate_of_a_chained_leg_is_not_repeated_alone() -> Result<()> {
        let job = |leg: &str, after: Option<&str>, gate: &str| {
            let gates =
                json!([{"gate": {"id": gate}, "decision": "run", "id": gate, "outcome": {"passed": {"slow": false}}}]);
            json!({"leg": leg, "shard": "1/1", "after": after, "gates": gates})
        };
        let jobs = [
            job("build", None, "local/build"),
            job("core", None, "core/pin"),
            job("probe", Some("build"), "local/probe"),
        ];
        let plan = Plan::parse("1".into(), &json!({"jobs": jobs}))?;
        for (at, gate, alone) in [
            (0, "local/build", false),
            (1, "core/pin", true),
            (2, "local/probe", false),
        ] {
            let mut report = json!({"version": "1", "jobs": jobs});
            report["jobs"][at]["gates"][0]["outcome"] = json!("over-budget");
            let judged = plan.judge(&report, 1)?;
            assert_eq!(judged.failed, [gate]);
            assert_eq!((judged.repeat(&plan).is_some(), plan.is_chained(gate)), (alone, !alone));
        }
        let failed = |gate: &str| [gate.to_string()];
        assert!(plan.is_blocked("local/probe", &failed("local/build")));
        assert!(!plan.is_blocked("local/probe", &failed("core/pin")));
        assert!(!plan.is_blocked("local/build", &failed("local/probe")));
        Ok(())
    }

    #[test]
    fn issue_440_a_report_counts_only_for_the_planned_leg_and_shard() -> Result<()> {
        let pass = json!({"passed": {"slow": false}});
        let report = |leg: &str, shard: &str| {
            let gates = json!([{"id": "core/pin", "outcome": pass}]);
            json!({"version": "1", "jobs": [{"leg": leg, "shard": shard, "gates": gates}]})
        };
        for (planned_as, full, alone) in [("1/1", "1/1", "1/1"), ("1/3", "1/3", "1/1")] {
            let plan = planned(&[(planned_as, &["core/pin"])])?;
            for leg in ["all", "other"] {
                for shard in ["1/1", "1/2", "1/3", "2/2", "2/3", "3/3"] {
                    let report = report(leg, shard);
                    let known = leg == "all";
                    assert_eq!(plan.judge(&report, 0).is_ok(), known && shard == full, "{leg} {shard}");
                    let one = judge_one(&plan, "core/pin", &report, 0);
                    assert_eq!(one.is_ok(), known && shard == alone, "{leg} {shard}");
                }
            }
        }
        let odd = planned(&[("2/3", &["core/pin"])])?;
        assert!(judge_one(&odd, "core/pin", &report("all", "1/1"), 0).is_err());
        Ok(())
    }
}
