use super::{parse_tool_output_checked, DeclaredTool, Scope};
use crate::setup_runner::ToolOutput;
use crate::test_support::tool_test_config;
use anyhow::{anyhow, Result};

#[test]
fn tool_setup_json_parses_real_schema_and_collapses_bad_lines() -> Result<()> {
    let cfg = tool_test_config();
    let gk = DeclaredTool {
        name: "gatekeeper".into(),
        bin: Some("gatekeeper".into()),
        repo: None,
    };
    let out = ToolOutput {
        exit_code: Some(0),
        stdout: [
            r#"{"gap":"rust/coverage","what":"rust has no line coverage set up","fix":"install cargo-llvm-cov","scope":"repo"}"#,
            r#"{"gap":"stale-pin","id":"pin-v1","fix":"update pin","scope":"tool","repo":"org/gatekeeper"}"#,
            "not json at all",
            "{also broken",
            r#"{"gap":"missing-fix","fix":"","scope":"repo"}"#,
        ]
        .join("\n"),
        stderr: String::new(),
    };
    let (gaps, clean) = parse_tool_output_checked(&gk, &out, &cfg);
    assert!(!clean, "malformed JSONL lines must mark the tool probe unverified");
    assert_eq!(gaps.len(), 3, "two valid lines + one collapsed bad-json-line gap");
    let g0 = gaps.first().ok_or_else(|| anyhow!("missing gap 0"))?;
    let g1 = gaps.get(1).ok_or_else(|| anyhow!("missing gap 1"))?;
    let g2 = gaps.get(2).ok_or_else(|| anyhow!("missing gap 2"))?;
    assert_eq!(g0.id, "gatekeeper:rust/coverage");
    assert_eq!(g0.gap, "rust/coverage: rust has no line coverage set up");
    assert_eq!(g0.scope, Scope::Repo);
    assert_eq!(g1.id, "gatekeeper:pin-v1");
    assert_eq!(
        g1.scope,
        Scope::Tool {
            tool: "gatekeeper".into(),
            fleet: Some("gatekeeper".into())
        }
    );
    assert_eq!(g2.id, "gatekeeper:bad-json-line");
    assert_eq!(
        g2.scope,
        Scope::Tool {
            tool: "gatekeeper".into(),
            fleet: Some("gatekeeper".into())
        }
    );
    Ok(())
}

#[test]
fn tool_setup_json_handles_unknown_subcommand_and_clean_exit() -> Result<()> {
    let cfg = tool_test_config();
    let shed = DeclaredTool {
        name: "shed".into(),
        bin: None,
        repo: None,
    };
    let shed_out = ToolOutput {
        exit_code: Some(2),
        stdout: String::new(),
        stderr: "error: unrecognized subcommand 'setup'\n".into(),
    };
    let (shed_gaps, shed_clean) = parse_tool_output_checked(&shed, &shed_out, &cfg);
    assert!(!shed_clean);
    let sg0 = shed_gaps.first().ok_or_else(|| anyhow!("missing shed gap"))?;
    assert_eq!(shed_gaps.len(), 1);
    assert_eq!(sg0.id, "shed:no-setup-json");
    assert_eq!(
        sg0.scope,
        Scope::Tool {
            tool: "shed".into(),
            fleet: None
        }
    );

    let gk = DeclaredTool {
        name: "gatekeeper".into(),
        bin: Some("gatekeeper".into()),
        repo: None,
    };
    let (clean, gk_clean) = parse_tool_output_checked(
        &gk,
        &ToolOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        },
        &cfg,
    );
    assert!(gk_clean);
    assert_eq!(clean.len(), 0);
    Ok(())
}
