use super::{check_state, parse_check_runs};
use crate::model::CheckState;
use serde_json::json;

#[test]
fn bug_204_a_state_anvil_checks_do_not_know_is_a_failure() {
    for (state, want) in [
        (json!("pass"), CheckState::Pass),
        (json!("success"), CheckState::Pass),
        (json!("Pass "), CheckState::Pass),
        (json!("pending"), CheckState::Pending),
        (json!("running"), CheckState::Pending),
        (json!("queued"), CheckState::Pending),
        (json!("in_progress"), CheckState::Pending),
        (json!("fail"), CheckState::Fail),
        (json!("failure"), CheckState::Fail),
        (json!("error"), CheckState::Fail),
        (json!("cancelled"), CheckState::Fail),
        (json!("timed_out"), CheckState::Fail),
        (json!("skipped"), CheckState::Fail),
        (json!(""), CheckState::Fail),
        (json!(7), CheckState::Fail),
        (json!(null), CheckState::Fail),
    ] {
        let drover = [json!({"name": "drover/checks", "state": state})];
        assert_eq!(check_state(&drover), want, "drover/checks {state}");
        let beside = [
            json!({"name": "ci", "state": state}),
            json!({"name": "drover/checks", "state": "pass"}),
        ];
        assert_eq!(check_state(&beside), want, "ci {state}");
    }
    let missing = [json!({"name": "drover/checks"})];
    assert_eq!(check_state(&missing), CheckState::Fail);
}

#[test]
fn check_state_requires_drover_checks_context() {
    let foreign = vec![json!({"name": "ci", "state": "pass", "updated_at": 10})];
    assert_eq!(check_state(&foreign), CheckState::None);
    let both = vec![
        json!({"name": "ci", "state": "pass", "updated_at": 10}),
        json!({"name": "drover/checks", "state": "pass", "updated_at": 12}),
    ];
    assert_eq!(check_state(&both), CheckState::Pass);
    assert_eq!(parse_check_runs(&both).len(), 2);
}
