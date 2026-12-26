use super::*;
use crate::ratchet::invariants::{InvariantHit, LawGate};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn inventory(names: &[&str]) -> InvariantReport {
    let laws = vec![LawGate {
        name: "a".into(),
        path: format!("{}/a.toml", crate::ratchet::invariants::gates_dir()),
        about: String::new(),
        holds: vec![],
    }];
    let kani_proofs = names
        .iter()
        .enumerate()
        .map(|(index, name)| InvariantHit {
            kind: "kani".into(),
            file: format!("{index}.rs"),
            name: (*name).into(),
        })
        .collect();
    InvariantReport {
        root: ".".into(),
        law_digest: String::new(),
        laws_count: laws.len(),
        laws,
        kani_proofs,
        kani_count: names.len(),
        property_tests: vec![],
        proptest_count: 0,
        total: 1 + names.len(),
    }
}

fn gate(status: &str, outcome: &Value, names: &[&str]) -> Value {
    json!({
        "id":"local/a", "outcome":outcome,
        "proof":{"law":true,"kani":status != "passed","nightly":false,"status":status,"harnesses":names},
    })
}

fn verified(names: &[&str]) -> Value {
    gate("verified", &json!({"passed":{"slow":false}}), names)
}

fn decode(jobs: &Value) -> Result<Vec<Observation>> {
    let raw = json!({"proofs":{"schema":1, "head":SHA}, "jobs":jobs});
    let data = report::decode(&serde_json::to_vec(&raw)?).map_err(|e| anyhow!(e))?;
    Ok(data.gates)
}

fn audit(declared: &[&str], row: &Value) -> Result<Audit> {
    let gates = decode(&json!([{"shard":"1/1","gates":[row]}]))?;
    Ok(reconcile(
        &inventory(declared),
        Some(SHA.into()),
        Some(SHA.into()),
        "current",
        gates,
    ))
}

#[test]
fn matches_only_unique_declarations_and_unique_reported_names() -> Result<()> {
    let full = audit(&["first", "second"], &verified(&["a::first", "b::second"]))?;
    assert_eq!((full.laws_observed, full.kani_verified), (1, 2));
    assert_eq!(full.unverified_harnesses, Vec::<String>::new());
    let duplicate = audit(&["first", "first"], &verified(&["a::first"]))?;
    assert!(duplicate.ambiguous_names.contains("first"));
    assert_eq!(duplicate.kani_verified, 0);
    assert_eq!(duplicate.unverified_harnesses.len(), 2);
    let ambiguous = audit(&["first"], &verified(&["a::first", "b::first"]))?;
    assert_eq!(ambiguous.kani_verified, 0);
    assert!(ambiguous.ambiguous_names.contains("first"));
    let command = audit(&["first"], &gate("passed", &json!({"passed":{"slow":true}}), &[]))?;
    assert_eq!((command.laws_observed, command.kani_verified), (1, 0));
    Ok(())
}

#[test]
fn missing_failed_or_cached_results_give_no_credit() -> Result<()> {
    for (status, outcome, names) in [
        ("skipped", json!({"skipped":"out-of-scope"}), vec![]),
        ("disabled", json!({"off":"retired"}), vec![]),
        ("cached", json!({"cached":{"proof":{"commit":SHA}}}), vec![]),
        ("failed", json!({"failed":{"exit":1}}), vec!["a::first"]),
        ("failed", json!("over-budget"), vec!["a::first"]),
        ("incomplete", json!({"passed":{"slow":false}}), vec!["a::first"]),
        ("empty", json!({"passed":{"slow":false}}), vec![]),
    ] {
        let report = audit(&["first"], &gate(status, &outcome, &names))?;
        assert_eq!((report.laws_observed, report.kani_verified), (0, 0), "{status}");
        if status == "cached" {
            assert_eq!(report.gates.first().and_then(|g| g.cache_commit.as_deref()), Some(SHA));
        }
    }
    Ok(())
}

#[test]
fn only_a_complete_set_of_successful_shards_counts() -> Result<()> {
    let part = json!({"shard":"1/2","gates":[verified(&["a::one"])]});
    let missing = decode(&json!([part]))?;
    assert_eq!(missing.first().map(|g| g.proof.status), Some(Status::Incomplete));
    let all = decode(&json!([part,{"shard":"2/2","gates":[verified(&["a::two"])]}]))?;
    assert!(all.iter().all(|g| g.proof.status == Status::Verified));
    let mixed = decode(&json!([part,{"shard":"2/2","gates":[gate("failed",&json!({"failed":"timeout"}),&[])]}]))?;
    assert!(mixed.iter().all(|g| g.proof.status != Status::Verified));
    assert!(decode(&json!([part, part])).is_err());
    Ok(())
}

#[test]
fn inconsistent_evidence_is_rejected_before_reconciliation() {
    for row in [
        verified(&[]),
        verified(&["a::one", "a::one"]),
        verified(&["path/to/file"]),
        gate(
            "verified",
            &json!({"passed":{"slow":false},"failed":"timeout"}),
            &["one"],
        ),
        gate("verified", &json!({"cached":{}}), &["one"]),
        gate("passed", &json!({"passed":{}}), &[]),
        gate("skipped", &json!({"skipped":"out-of-scope"}), &["one"]),
    ] {
        assert!(audit(&["one"], &row).is_err());
    }
    let unsupported = br#"{"proofs":{"schema":2},"jobs":[]}"#;
    assert_eq!(report::decode(unsupported).err(), Some("unsupported"));
    let short = br#"{"proofs":{"schema":1,"head":"0123456"},"jobs":[]}"#;
    assert_eq!(report::decode(short).err(), Some("malformed"));
    assert!(report::decode(br#"{"proofs":{"schema":1,"head":null},"jobs":[]}"#).is_ok_and(|r| r.head.is_none()));
}
