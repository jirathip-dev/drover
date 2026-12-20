//! `/api/v1/status` returns every signed-in Shed provider (including `antigravity-acp` & `codex`) with usage window
//! and reset metadata (#86).

use super::DummyWorktree;
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{AccountInfo, AccountSummary, UsageWindow};
use crate::service::DroverService;
use crate::shed::{provider_of, FakeLaneRunner, ShedRunner};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use shed_client::fake::Server;
use shed_client::proto::Method;
use std::collections::BTreeMap;
use std::sync::Arc;

fn service_with_shed(agent: &str, socket: &std::path::Path) -> Result<DroverService> {
    let host = FakeHost::new();
    let mut repos = BTreeMap::new();
    repos.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            agent: agent.into(),
            ..RepoConfig::default()
        },
    );
    let cfg = Config {
        shed_socket: socket.to_path_buf(),
        repo: repos,
        ..Config::default()
    };
    Ok(DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(ShedRunner::new(socket)),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    ))
}

fn shed_row(provider: &str, name: &str, state: &str, runs: u32, windows: &Value, limited_until: Option<u64>) -> Value {
    let mut row = json!({
        "provider": provider,
        "name": name,
        "flow": {"state": state, "since": 1, "row": "A1"},
        "runs": runs,
    });
    if let Some(obj) = row.as_object_mut() {
        if !windows.is_null() {
            obj.insert(
                "usage".into(),
                json!({"windows": windows, "read_at": 1_797_726_400_u64}),
            );
        }
        if let Some(until) = limited_until {
            obj.insert("limited_until".into(), json!(until));
        }
    }
    row
}

fn multi_provider_shed_server() -> Result<Server> {
    let server = Server::start()?;
    server.answer(Method::Ls, json!([]));
    let ag_work_win = json!([{"id": "quota", "used_pct": 5, "resets_at": 1_797_742_511_u64}]);
    let ag_syn_win = json!([{"id": "quota", "used_pct": 83, "resets_at": null}]);
    let claude_guy_win = json!([
        {"id": "5h", "used_pct": 25, "resets_at": 1_797_740_000_u64},
        {"id": "7d", "used_pct": 88, "resets_at": 1_798_174_800_u64}
    ]);
    let claude_work_win = json!([{"id": "7d", "used_pct": 100, "resets_at": 1_797_818_400_u64}]);
    let codex_win = json!([{"id": "7d", "used_pct": 0, "resets_at": 1_798_330_355_u64}]);
    server.answer(
        Method::AccountLs,
        json!([
            shed_row("antigravity-acp", "default", "signed_out", 0, &Value::Null, None),
            shed_row("antigravity-acp", "work", "signed_in", 10, &ag_work_win, None),
            shed_row("antigravity-acp", "work-syn", "signed_in", 0, &ag_syn_win, None),
            shed_row("claude", "default", "signed_out", 0, &Value::Null, None),
            shed_row("claude", "guyjrt", "signed_in", 6, &claude_guy_win, None),
            shed_row("claude", "work", "at_limit", 0, &claude_work_win, Some(1_797_818_400)),
            shed_row("codex", "default", "signed_out", 0, &Value::Null, None),
            shed_row("codex", "guyjrt", "signed_in", 1, &codex_win, None),
            shed_row("gemini", "default", "signed_out", 0, &Value::Null, None),
        ]),
    );
    Ok(server)
}

fn find_provider<'a>(accounts: &'a [AccountSummary], provider: &str) -> Result<&'a AccountSummary> {
    accounts
        .iter()
        .find(|a| a.provider == provider)
        .ok_or_else(|| anyhow!("missing provider `{provider}`"))
}

fn find_account<'a>(summary: &'a AccountSummary, name: &str) -> Result<&'a AccountInfo> {
    summary
        .accounts
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| anyhow!("missing account `{name}` under `{}`", summary.provider))
}

#[test]
fn provider_of_normalizes_known_agents_and_preserves_antigravity_acp() {
    assert_eq!(provider_of("claude"), "claude");
    assert_eq!(provider_of("claude-acp"), "claude");
    assert_eq!(provider_of("codex"), "codex");
    assert_eq!(provider_of("codex-acp"), "codex");
    assert_eq!(provider_of("antigravity"), "antigravity-acp");
    assert_eq!(provider_of("antigravity-acp"), "antigravity-acp");
    assert_eq!(provider_of("  antigravity-acp "), "antigravity-acp");
    assert_eq!(provider_of("gemini"), "gemini");
}

#[test]
fn status_returns_all_signed_in_shed_providers_and_normalizes_antigravity_acp() -> Result<()> {
    let server = multi_provider_shed_server()?;
    // Repo uses `antigravity` (without `-acp`): status normalizes to `antigravity-acp`, populates its accounts,
    // includes signed-in `claude` and `codex`, and omits signed-out-only `gemini`.
    let svc = service_with_shed("antigravity", server.socket())?;
    let status = svc.status()?;
    let providers: Vec<&str> = status.accounts.iter().map(|s| s.provider.as_str()).collect();
    assert_eq!(providers, vec!["antigravity-acp", "claude", "codex"]);

    let ag = find_provider(&status.accounts, "antigravity-acp")?;
    assert_eq!(ag.rotation, vec!["work".to_string(), "work-syn".to_string()]);
    assert_eq!(ag.accounts.len(), 3);

    let ag_work = find_account(ag, "work")?;
    assert_eq!(
        (ag_work.max_used_pct, ag_work.left_pct, ag_work.runs),
        (Some(5), Some(95), 10)
    );
    assert_eq!(
        ag_work.windows,
        vec![UsageWindow {
            label: "quota".into(),
            used_pct: 5,
            resets_at: Some(1_797_742_511),
        }]
    );

    let claude = find_provider(&status.accounts, "claude")?;
    let guy = find_account(claude, "guyjrt")?;
    assert_eq!(
        (guy.max_used_pct, guy.left_pct, guy.windows.len()),
        (Some(88), Some(12), 2)
    );
    let work = find_account(claude, "work")?;
    assert_eq!(
        (work.max_used_pct, work.left_pct, work.limited_until),
        (Some(100), Some(0), Some(1_797_818_400))
    );

    let codex_guy = find_account(find_provider(&status.accounts, "codex")?, "guyjrt")?;
    assert_eq!((codex_guy.max_used_pct, codex_guy.left_pct), (Some(0), Some(100)));
    assert_eq!(
        codex_guy.windows,
        vec![UsageWindow {
            label: "7d".into(),
            used_pct: 0,
            resets_at: Some(1_798_330_355),
        }]
    );
    Ok(())
}

#[test]
fn status_serializes_window_and_reset_metadata_and_omits_absent_fields() -> Result<()> {
    let server = multi_provider_shed_server()?;
    let svc = service_with_shed("antigravity", server.socket())?;
    let v = serde_json::to_value(svc.status()?)?;

    let ag_default = v
        .pointer("/accounts/0/accounts/0")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing ag default json"))?;
    assert!(!ag_default.contains_key("windows"));
    assert!(!ag_default.contains_key("max_used_pct"));
    assert!(!ag_default.contains_key("left_pct"));

    let syn_win = v
        .pointer("/accounts/0/accounts/2/windows/0")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing work-syn window json"))?;
    assert_eq!(syn_win.get("label").and_then(Value::as_str), Some("quota"));
    assert_eq!(syn_win.get("used_pct").and_then(Value::as_u64), Some(83));
    assert!(!syn_win.contains_key("resets_at"));

    let claude_7d = v
        .pointer("/accounts/1/accounts/1/windows/1")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing claude 7d window json"))?;
    assert_eq!(claude_7d.get("label").and_then(Value::as_str), Some("7d"));
    assert_eq!(claude_7d.get("used_pct").and_then(Value::as_u64), Some(88));
    assert_eq!(claude_7d.get("resets_at").and_then(Value::as_u64), Some(1_798_174_800));
    Ok(())
}

#[test]
fn status_keeps_configured_signed_out_provider_and_unconfigured_at_limit_provider() -> Result<()> {
    let server = Server::start()?;
    server.answer(Method::Ls, json!([]));
    server.answer(
        Method::AccountLs,
        json!([
            shed_row("gemini", "default", "signed_out", 0, &Value::Null, None),
            shed_row("codex", "work", "at_limit", 0, &Value::Null, Some(1_798_000_000)),
            shed_row("deepseek", "default", "signed_out", 0, &Value::Null, None),
        ]),
    );
    let svc = service_with_shed("gemini", server.socket())?;
    let status = svc.status()?;
    let providers: Vec<&str> = status.accounts.iter().map(|s| s.provider.as_str()).collect();
    assert_eq!(providers, vec!["codex", "gemini"]);
    Ok(())
}

#[test]
fn account_info_deserializes_legacy_json_without_left_pct_or_windows() -> Result<()> {
    let legacy = json!({
        "name": "work",
        "state": "signed_in",
        "max_used_pct": 42,
        "ending": false,
        "runs": 2
    });
    let info: AccountInfo = serde_json::from_value(legacy)?;
    assert_eq!(info.name, "work");
    assert_eq!(info.max_used_pct, Some(42));
    assert_eq!(info.left_pct, None);
    assert_eq!(info.windows, Vec::<UsageWindow>::new());
    Ok(())
}

fn ag_account(name: &str, state: &str, used_pct: u32, resets_at: u64) -> AccountInfo {
    AccountInfo {
        name: name.into(),
        state: state.into(),
        limited_until: (state == "at_limit").then_some(resets_at),
        max_used_pct: Some(used_pct),
        left_pct: Some(100_u32.saturating_sub(used_pct)),
        windows: vec![UsageWindow {
            label: "quota".into(),
            used_pct,
            resets_at: Some(resets_at),
        }],
        ending: false,
        runs: 0,
    }
}

#[test]
fn antigravity_acp_rotation_and_status_share_normalized_provider() -> Result<()> {
    let host = FakeHost::new();
    let lanes = Arc::new(FakeLaneRunner::new());
    let mut repos = BTreeMap::new();
    repos.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            agent: "antigravity-acp".into(),
            ..RepoConfig::default()
        },
    );
    let host_clone = host.clone();
    let svc = DroverService::with_components(
        Config {
            repo: repos,
            ..Config::default()
        },
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    lanes.with_state(|s| {
        s.accounts.insert(
            "antigravity-acp".into(),
            vec![
                ag_account("work", "at_limit", 100, 1_797_742_511),
                ag_account("work-syn", "signed_in", 20, 1_798_114_325),
            ],
        );
    })?;

    let issue = host.create_issue("Rotate AG", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    lanes.with_state(|s| {
        if let Some(l) = s.lanes.get_mut("drv-demo-1-impl") {
            l.state = "rate-limited".into();
            l.account = Some("work".into());
        }
    })?;
    svc.drive_now(Some("demo"), "test")?;

    let status = svc.status()?;
    let ag = find_provider(&status.accounts, "antigravity-acp")?;
    assert_eq!(ag.active.as_deref(), Some("work-syn"));
    assert_eq!(ag.rotation, vec!["work".to_string(), "work-syn".to_string()]);
    assert_eq!(ag.accounts.len(), 2);
    Ok(())
}
