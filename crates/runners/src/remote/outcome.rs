use anyhow::{bail, ensure, Context, Result};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Seen {
    EmptyShard,
    Passed,
    NotRun,
    After,
    WrongHost,
    Red,
}

impl Seen {
    pub(super) fn of(outcome: &Value) -> Result<Self> {
        if outcome == "over-budget" {
            return Ok(Self::Red);
        }
        let (kind, detail) = only(outcome.as_object().context("unknown outcome")?)?;
        match kind {
            "passed" if detail.get("slow").is_some_and(Value::is_boolean) => Ok(Self::Passed),
            "cached" if is_hit(detail) => Ok(Self::Passed),
            "skipped" if detail == "after-failed" => Ok(Self::After),
            "skipped" if detail == "empty-shard" => Ok(Self::EmptyShard),
            "skipped" if is_reason(detail) => Ok(Self::NotRun),
            "off" if detail.is_string() => Ok(Self::NotRun),
            "failed" => Self::failed(detail),
            "passed" | "cached" | "skipped" | "off" => bail!("malformed `{kind}` outcome"),
            _ => bail!("unknown outcome"),
        }
    }

    fn failed(why: &Value) -> Result<Self> {
        if why == "timeout" {
            return Ok(Self::Red);
        }
        let (kind, detail) = only(why.as_object().context("malformed `failed` outcome")?)?;
        match kind {
            "exit" if detail.is_i64() => Ok(Self::Red),
            "cache-mismatch" if is_proof(detail) => Ok(Self::Red),
            "cannot-run-here" if detail.is_string() => Ok(Self::WrongHost),
            "missing-tool" if detail.is_string() => bail!("the machine lacks its tool"),
            _ => bail!("malformed `failed` outcome"),
        }
    }
}

fn only(fields: &Map<String, Value>) -> Result<(&str, &Value)> {
    ensure!(fields.len() == 1, "not exactly one outcome");
    let (kind, detail) = fields.iter().next().context("unknown outcome")?;
    Ok((kind, detail))
}

fn is_reason(skip: &Value) -> bool {
    let known = |fields: &Map<String, Value>| only(fields).is_ok_and(|(_, detail)| detail.is_string());
    skip.is_string() || skip.as_object().is_some_and(known)
}

fn is_hit(hit: &Value) -> bool {
    hit.get("proof").is_some_and(is_proof) && hit.get("took").is_some_and(Value::is_u64)
}

fn is_proof(proof: &Value) -> bool {
    let tier = proof.get("tier").is_some_and(|tier| {
        tier == "integration" || tier == "host" || tier.get("pull-request").is_some_and(Value::is_u64)
    });
    let commit = proof.get("commit").is_none_or(|c| c.is_null() || c.is_string());
    tier && commit && proof.get("at").is_some_and(Value::is_u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn issue_440_each_outcome_that_gatekeeper_writes_is_read() -> Result<()> {
        let proof = |tier: Value, commit: Value| json!({"tier": tier, "at": 1, "commit": commit});
        let hit = |proof: Value| json!({"cached": {"proof": proof, "took": 5}});
        for (outcome, seen) in [
            (json!({"passed": {"slow": false}}), Seen::Passed),
            (json!({"passed": {"slow": true}}), Seen::Passed),
            (hit(proof(json!("host"), json!(null))), Seen::Passed),
            (hit(proof(json!("integration"), json!("abc"))), Seen::Passed),
            (hit(proof(json!({"pull-request": 7}), json!("abc"))), Seen::Passed),
            (json!({"skipped": "after-failed"}), Seen::After),
            (json!({"skipped": "empty-shard"}), Seen::EmptyShard),
            (json!({"skipped": "nightly"}), Seen::NotRun),
            (json!({"skipped": {"ci-only": "containers"}}), Seen::NotRun),
            (json!({"off": "no doctests"}), Seen::NotRun),
            (json!("over-budget"), Seen::Red),
            (json!({"failed": {"exit": -1}}), Seen::Red),
            (json!({"failed": "timeout"}), Seen::Red),
            (
                json!({"failed": {"cache-mismatch": proof(json!("host"), json!(null))}}),
                Seen::Red,
            ),
            (json!({"failed": {"cannot-run-here": "macos"}}), Seen::WrongHost),
        ] {
            assert_eq!(Seen::of(&outcome)?, seen, "{outcome}");
        }
        let missing = Seen::of(&json!({"failed": {"missing-tool": "jscpd"}}));
        assert!(missing.is_err_and(|why| why.to_string().contains("lacks its tool")));
        Ok(())
    }

    #[test]
    fn issue_440_a_malformed_outcome_is_no_verdict() {
        let proof = json!({"tier": "host", "at": 1, "commit": null});
        for outcome in [
            json!(null),
            json!("passed"),
            json!({}),
            json!({"passed": false}),
            json!({"passed": true}),
            json!({"passed": null}),
            json!({"passed": {}}),
            json!({"passed": {"slow": "no"}}),
            json!({"passed": {"slow": false}, "failed": "timeout"}),
            json!({"cached": true}),
            json!({"cached": {}}),
            json!({"cached": {"proof": proof}}),
            json!({"cached": {"proof": {}, "took": 5}}),
            json!({"cached": {"proof": {"tier": "moon", "at": 1, "commit": null}, "took": 5}}),
            json!({"cached": {"proof": {"tier": "host", "commit": null}, "took": 5}}),
            json!({"cached": {"proof": {"tier": "host", "at": 1, "commit": 7}, "took": 5}}),
            json!({"skipped": false}),
            json!({"skipped": {"ci-only": 1}}),
            json!({"off": null}),
            json!({"failed": null}),
            json!({"failed": {}}),
            json!({"failed": {"exit": "1"}}),
            json!({"failed": {"cache-mismatch": {}}}),
            json!({"failed": {"cannot-run-here": null}}),
            json!({"failed": {"exit": 1, "cannot-run-here": "macos"}}),
            json!({"done": {"slow": false}}),
        ] {
            assert!(Seen::of(&outcome).is_err(), "{outcome}");
        }
    }
}
