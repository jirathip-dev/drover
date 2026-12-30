use super::SCRATCH_ENV;
use crate::shed::tests::test_spec;
use crate::shed::{LaneRunner, ShedRunner};
use anyhow::Result;
use serde_json::{json, Value};
use shed_client::fake::Server;
use shed_client::proto::Method;

#[test]
fn a_lane_may_write_to_its_scratch_folder_from_a_sandbox() -> Result<()> {
    let server = Server::start()?;
    let roots = json!(["/work/scratch-issue-50"]);
    let own = json!({"options": {"strictMcpConfig": true}});
    for (agent, dir, meta) in [
        ("codex", None, Value::Null),
        (
            "codex",
            Some("/work/scratch-issue-50"),
            json!({"additionalRoots": roots}),
        ),
        (
            "claude",
            Some("/work/scratch-issue-50"),
            json!({"additionalRoots": roots, "claudeCode": own}),
        ),
    ] {
        let mut spec = test_spec(&format!("drv-plush-50-{agent}{}", dir.is_some()));
        spec.agent = agent.into();
        spec.env.extend(dir.map(|dir| (SCRATCH_ENV.into(), dir.into())));
        ShedRunner::beside(&server).spawn_lane(&spec)?;
        let seen = server.seen();
        let run = seen.iter().rfind(|(m, _)| *m == Method::Run);
        assert_eq!(run.and_then(|(_, p)| p.get("meta").cloned()).unwrap_or_default(), meta);
    }
    Ok(())
}
