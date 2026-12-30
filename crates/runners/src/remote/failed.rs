use super::{is_gate_id, rows, REPORT};
use crate::config::RepoConfig;
use crate::model::Failed;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The most failed tests that are kept for one gate.
pub const MOST_TESTS: usize = 50;

pub(super) const NAMES: &str = "target/gatekeeper/drover-failed.txt";

/// The gates that failed in `report`, and the failed tests that `log` names for those that run the whole suite.
pub fn failed_in(cfg: &RepoConfig, report: &Value, log: &dyn Fn(&str) -> String) -> Failed {
    let Ok(rows) = rows(report) else {
        return Failed::default();
    };
    let (mut gates, mut tests) = (BTreeSet::new(), BTreeMap::<String, BTreeSet<String>>::new());
    for row in rows.filter(|row| {
        row.get("outcome")
            .is_some_and(|o| o == "over-budget" || o.get("failed").is_some())
    }) {
        let id = row.get("id").and_then(Value::as_str);
        let Some(id) = id.filter(|id| is_gate_id(id) && cfg.scrub(id) == *id) else {
            continue;
        };
        gates.insert(id.to_string());
        if cfg.rounds.heavy_gates().iter().any(|g| g == id) {
            let log = log(row.get("log").and_then(Value::as_str).unwrap_or_default());
            let named = log.lines().filter_map(failed_test).map(|test| cfg.scrub(test));
            tests.entry(id.into()).or_default().extend(named);
        }
    }
    tests.retain(|_, named| !named.is_empty());
    let most = |named: BTreeSet<String>| named.into_iter().take(MOST_TESTS).collect();
    Failed {
        gates: gates.into_iter().collect(),
        tests: tests.into_iter().map(|(gate, named)| (gate, most(named))).collect(),
    }
}

fn failed_test(line: &str) -> Option<&str> {
    let named = |test: &'_ str, runs: &str| test.ends_with(" runs").then(|| test.rfind(runs)).flatten();
    if let Some(test) = line.strip_prefix("failed: ") {
        return test.get(..named(test, " in all ").unwrap_or(test.len()));
    }
    let test = line.strip_prefix("flaky: ")?;
    test.get(..named(test, " passed ")?)
}

pub(super) fn outs(cfg: &RepoConfig) -> &'static [&'static str] {
    if cfg.rounds.heavy_gates().is_empty() {
        &["--out", REPORT, "--out", super::RECEIPT]
    } else {
        &["--out", REPORT, "--out", super::RECEIPT, "--out", NAMES]
    }
}

pub(super) fn sent_back(cfg: &RepoConfig, report: &Value, names: &str) -> BTreeMap<String, Vec<String>> {
    let of = |log: &str| {
        let own = |line: &str| Some(line.strip_prefix(log)?.strip_prefix(':')?.to_string() + "\n");
        names.lines().filter_map(own).collect()
    };
    let runs = report
        .as_array()
        .map(|runs| runs.iter().filter_map(|run| run.get("report")));
    match runs {
        Some(runs) => runs.flat_map(|run| failed_in(cfg, run, &of).tests).collect(),
        None => failed_in(cfg, report, &of).tests,
    }
}
