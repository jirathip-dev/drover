use super::{end_of, NoLane};
use crate::model::cloud::run::CloudEnd;
use anyhow::Result;
use serde_json::{json, Value};

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn whole() -> CloudEnd {
    CloudEnd {
        head: Some(HEAD.into()),
        landed: true,
        kept: Some("refs/shed-cloud/x".into()),
        unsaved_lost: Some(false),
        gone: true,
    }
}

#[test]
fn the_end_of_a_machine_is_read_as_shed_says_it() -> Result<()> {
    let said = |ended: Value| -> Result<Option<CloudEnd>> {
        let cloud = json!({"place": "cloud", "name": "vm-1", "ended": ended});
        Ok(end_of(&serde_json::from_value(cloud)?))
    };
    let full = json!({"machine": "vm-1", "deleted": true, "commit": HEAD, "branch": "at", "kept": "refs/shed-cloud/x",
                      "unsaved_lost": false, "a field added later": 1});
    assert_eq!(said(full.clone())?, Some(whole()));
    assert_eq!(said(Value::Null)?, None);

    let with = |key: &str, value: Value| {
        let mut end = full.clone();
        if let Some(fields) = end.as_object_mut() {
            fields.insert(key.into(), value);
        }
        said(end)
    };
    let unknown = |change: &dyn Fn(&mut CloudEnd)| {
        let mut end = whole();
        change(&mut end);
        Some(end)
    };
    for branch in [Value::Null, json!("past"), json!("lacks")] {
        let past = unknown(&|e| e.landed = false);
        assert_eq!(with("branch", branch.clone())?, past, "{branch}");
    }
    for commit in [Value::Null, json!("HEAD")] {
        let headless = unknown(&|e| (e.head, e.landed) = (None, false));
        assert_eq!(with("commit", commit.clone())?, headless, "{commit}");
    }
    assert_eq!(with("deleted", json!(false))?, unknown(&|e| e.gone = false));
    assert_eq!(with("unsaved_lost", Value::Null)?, unknown(&|e| e.unsaved_lost = None));
    for kept in [Value::Null, json!("--force")] {
        assert_eq!(with("kept", kept.clone())?, unknown(&|e| e.kept = None), "{kept}");
    }
    Ok(())
}

#[test]
fn a_failed_start_names_the_machine_that_shed_could_not_delete() {
    for (cause, machine) in [
        ("no answer; vm-7 still needs deletion: timed out", Some("vm-7")),
        ("vm-7 still needs deletion: timed out", Some("vm-7")),
        ("no answer", None),
    ] {
        let said = format!("cloud VM start failed: {cause}");
        assert_eq!(NoLane::left_machine(&said), machine, "{said}");
    }
}
