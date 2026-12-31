use super::{add_rate_limited_lane, push_service_on, pushed_titles, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::model::{binding_window, normalize_windows, AccountInfo, AccountSummary, QuotaWindow, UsageWindow};
use crate::service::DroverService;
use crate::shed::{provider_of, FakeLaneRunner, LaneRunner, ShedRunner};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use shed_client::fake::Server;
use shed_client::proto::Method;
use std::collections::BTreeMap;
use std::sync::Arc;

mod starts;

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
    Ok(crate::tests::service_on(
        cfg,
        Store::open_memory()?,
        Arc::new(ShedRunner::new(socket)),
        Arc::new(DummyWorktree { checks_ok: true }),
        &host,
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
    let svc = service_with_shed("antigravity", server.socket())?;
    let status = svc.status()?;
    let providers: Vec<&str> = status.accounts.iter().map(|s| s.provider.as_str()).collect();
    assert_eq!(providers, vec!["antigravity-acp", "claude", "codex"]);

    let ag = find_provider(&status.accounts, "antigravity-acp")?;
    assert_eq!(ag.rotation, vec!["work".to_string(), "work-syn".to_string()]);
    assert_eq!(ag.accounts.len(), 3);

    let ag_work = find_account(ag, "work")?;
    assert_eq!(
        (
            ag_work.used_pct,
            ag_work.resets_at,
            ag_work.max_used_pct,
            ag_work.left_pct,
            ag_work.runs
        ),
        (Some(5), Some(1_797_742_511), Some(5), Some(95), 10)
    );
    assert_eq!(ag_work.windows, vec![QuotaWindow::new("quota", 5, Some(1_797_742_511))]);

    let claude = find_provider(&status.accounts, "claude")?;
    let guy = find_account(claude, "guyjrt")?;
    assert_eq!(
        (
            guy.used_pct,
            guy.resets_at,
            guy.max_used_pct,
            guy.left_pct,
            guy.windows.len()
        ),
        (Some(88), Some(1_798_174_800), Some(88), Some(12), 2)
    );
    let work = find_account(claude, "work")?;
    assert_eq!(
        (
            work.used_pct,
            work.resets_at,
            work.max_used_pct,
            work.left_pct,
            work.limited_until
        ),
        (Some(100), Some(1_797_818_400), Some(100), Some(0), Some(1_797_818_400))
    );

    let codex_guy = find_account(find_provider(&status.accounts, "codex")?, "guyjrt")?;
    assert_eq!(
        (
            codex_guy.used_pct,
            codex_guy.resets_at,
            codex_guy.max_used_pct,
            codex_guy.left_pct
        ),
        (Some(0), Some(1_798_330_355), Some(0), Some(100))
    );
    assert_eq!(codex_guy.windows, vec![QuotaWindow::new("7d", 0, Some(1_798_330_355))]);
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
    assert!(!ag_default.contains_key("used_pct"));
    assert!(!ag_default.contains_key("resets_at"));
    assert!(!ag_default.contains_key("max_used_pct"));
    assert!(!ag_default.contains_key("left_pct"));

    let syn = v
        .pointer("/accounts/0/accounts/2")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing work-syn json"))?;
    assert_eq!(syn.get("used_pct").and_then(Value::as_u64), Some(83));
    assert!(!syn.contains_key("resets_at"));

    let syn_win = v
        .pointer("/accounts/0/accounts/2/windows/0")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing work-syn window json"))?;
    assert_eq!(syn_win.get("id").and_then(Value::as_str), Some("quota"));
    assert_eq!(syn_win.get("label").and_then(Value::as_str), Some("quota"));
    assert_eq!(syn_win.get("used_pct").and_then(Value::as_u64), Some(83));
    assert!(!syn_win.contains_key("resets_at"));

    let claude_guy = v
        .pointer("/accounts/1/accounts/1")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing claude guyjrt json"))?;
    assert_eq!(claude_guy.get("used_pct").and_then(Value::as_u64), Some(88));
    assert_eq!(claude_guy.get("resets_at").and_then(Value::as_u64), Some(1_798_174_800));

    let claude_7d = v
        .pointer("/accounts/1/accounts/1/windows/1")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing claude 7d window json"))?;
    assert_eq!(claude_7d.get("id").and_then(Value::as_str), Some("7d"));
    assert_eq!(claude_7d.get("label").and_then(Value::as_str), Some("7d"));
    assert_eq!(claude_7d.get("used_pct").and_then(Value::as_u64), Some(88));
    assert_eq!(claude_7d.get("resets_at").and_then(Value::as_u64), Some(1_798_174_800));
    Ok(())
}

fn dual_window_shed_server() -> Result<Server> {
    let server = Server::start()?;
    server.answer(Method::Ls, json!([]));
    let ag_dual = json!([
        {"id": "7d", "used_pct": 18, "resets_at": 1_798_200_000_u64},
        {"id": "5h", "used_pct": 72, "resets_at": 1_797_770_000_u64}
    ]);
    let claude_multi = json!([
        {"id": "7d-sonnet", "used_pct": 45, "resets_at": 1_798_174_800_u64},
        {"id": "5h", "used_pct": 30, "resets_at": 1_797_760_000_u64},
        {"id": "7d", "used_pct": 91, "resets_at": 1_798_174_800_u64}
    ]);
    let codex_tied = json!([
        {"id": "5h", "used_pct": 64, "resets_at": 1_797_765_000_u64},
        {"id": "7d", "used_pct": 64, "resets_at": 1_798_330_355_u64}
    ]);
    server.answer(
        Method::AccountLs,
        json!([
            shed_row("antigravity-acp", "work", "signed_in", 4, &ag_dual, None),
            shed_row("claude", "guyjrt", "signed_in", 2, &claude_multi, None),
            shed_row("codex", "guyjrt", "signed_in", 1, &codex_tied, None),
        ]),
    );
    Ok(server)
}

fn assert_binding(acct: &AccountInfo, used_pct: u32, resets_at: u64, expected_windows: &[QuotaWindow]) {
    assert_eq!(
        (acct.used_pct, acct.resets_at, acct.max_used_pct, acct.left_pct),
        (
            Some(used_pct),
            Some(resets_at),
            Some(used_pct),
            Some(100_u32.saturating_sub(used_pct))
        )
    );
    assert_eq!(acct.windows, expected_windows);
}

#[test]
fn status_passes_through_dual_windows_and_picks_binding_window_for_all_three_providers() -> Result<()> {
    let server = dual_window_shed_server()?;
    let svc = service_with_shed("antigravity-acp", server.socket())?;
    let status = svc.status()?;

    assert_binding(
        find_account(find_provider(&status.accounts, "antigravity-acp")?, "work")?,
        72,
        1_797_770_000,
        &[
            QuotaWindow::new("5h", 72, Some(1_797_770_000)),
            QuotaWindow::new("7d", 18, Some(1_798_200_000)),
        ],
    );
    assert_binding(
        find_account(find_provider(&status.accounts, "claude")?, "guyjrt")?,
        91,
        1_798_174_800,
        &[
            QuotaWindow::new("5h", 30, Some(1_797_760_000)),
            QuotaWindow::new("7d", 91, Some(1_798_174_800)),
            QuotaWindow::new("7d-sonnet", 45, Some(1_798_174_800)),
        ],
    );
    assert_binding(
        find_account(find_provider(&status.accounts, "codex")?, "guyjrt")?,
        64,
        1_798_330_355,
        &[
            QuotaWindow::new("5h", 64, Some(1_797_765_000)),
            QuotaWindow::new("7d", 64, Some(1_798_330_355)),
        ],
    );
    Ok(())
}

#[test]
fn status_dual_windows_wire_json_exposes_binding_fields_and_window_ids() -> Result<()> {
    let server = dual_window_shed_server()?;
    let svc = service_with_shed("antigravity-acp", server.socket())?;
    let v = serde_json::to_value(svc.status()?)?;

    assert_eq!(v.pointer("/accounts/0/accounts/0/used_pct"), Some(&json!(72)));
    assert_eq!(
        v.pointer("/accounts/0/accounts/0/resets_at"),
        Some(&json!(1_797_770_000_u64))
    );
    assert_eq!(v.pointer("/accounts/0/accounts/0/windows/0/id"), Some(&json!("5h")));
    assert_eq!(v.pointer("/accounts/0/accounts/0/windows/1/id"), Some(&json!("7d")));
    assert_eq!(v.pointer("/accounts/1/accounts/0/used_pct"), Some(&json!(91)));
    assert_eq!(
        v.pointer("/accounts/1/accounts/0/windows/2/id"),
        Some(&json!("7d-sonnet"))
    );
    assert_eq!(v.pointer("/accounts/2/accounts/0/used_pct"), Some(&json!(64)));
    assert_eq!(
        v.pointer("/accounts/2/accounts/0/resets_at"),
        Some(&json!(1_798_330_355_u64))
    );
    Ok(())
}

#[test]
fn normalize_windows_and_binding_window_handle_edge_cases() {
    let normalized = normalize_windows(vec![
        QuotaWindow::new(" 7D ", 40, Some(200)),
        QuotaWindow::new("5H", 120, Some(100)),
        QuotaWindow::new("5h", 80, Some(90)),
        QuotaWindow::new("   ", 15, None),
        QuotaWindow::new("30D", 10, Some(500)),
    ]);
    assert_eq!(
        normalized,
        vec![
            QuotaWindow::new("5h", 100, Some(100)),
            QuotaWindow::new("7d", 40, Some(200)),
            QuotaWindow::new("30d", 10, Some(500)),
            QuotaWindow::new("quota", 15, None),
        ]
    );
    assert_eq!(binding_window(&normalized), normalized.first());
    assert_eq!(binding_window(&[]), None);

    let some_vs_none = vec![QuotaWindow::new("5h", 50, None), QuotaWindow::new("7d", 50, Some(900))];
    assert_eq!(binding_window(&some_vs_none).map(|w| w.id.as_str()), Some("7d"));

    let no_reset_binding = vec![QuotaWindow::new("5h", 95, None), QuotaWindow::new("7d", 20, Some(900))];
    let picked = binding_window(&no_reset_binding);
    assert_eq!(picked.map(|w| (w.id.as_str(), w.resets_at)), Some(("5h", None)));
}

#[test]
fn quota_window_deserializes_from_either_id_or_label() -> Result<()> {
    let from_id: QuotaWindow = serde_json::from_value(json!({
        "id": "5h",
        "used_pct": 33,
        "resets_at": 1_797_740_000_u64
    }))?;
    assert_eq!(from_id, QuotaWindow::new("5h", 33, Some(1_797_740_000)));

    let from_label: QuotaWindow = serde_json::from_value(json!({
        "label": "7d",
        "used_pct": 88
    }))?;
    assert_eq!(from_label, QuotaWindow::new("7d", 88, None));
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
    assert_eq!(info.used_pct, None);
    assert_eq!(info.resets_at, None);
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
        used_pct: Some(used_pct),
        resets_at: Some(resets_at),
        max_used_pct: Some(used_pct),
        left_pct: Some(100_u32.saturating_sub(used_pct)),
        windows: vec![QuotaWindow::new("quota", used_pct, Some(resets_at))],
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
    let svc = crate::tests::service_on(
        Config {
            repo: repos,
            ..Config::default()
        },
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        &host,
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

    crate::tests::queued(&svc, &host, "Rotate AG", "AC: done")?;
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

struct FlakyLanes {
    inner: FakeLaneRunner,
    fail: std::sync::atomic::AtomicBool,
}

impl LaneRunner for FlakyLanes {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<crate::model::LaneInfo>> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("shed unavailable");
        }
        self.inner.list_lanes(repo)
    }
    fn stop_lane(&self, name: &str) -> Result<crate::shed::Left> {
        self.inner.stop_lane(name)
    }
    fn kill_lane(&self, name: &str) -> Result<crate::shed::Closed> {
        self.inner.kill_lane(name)
    }
    drover_lanes::lane_calls!(self.inner: spawn_lane read_lane close_lane send_lane);
}

#[test]
fn a_failed_lane_listing_does_not_re_alert_an_ongoing_rate_limit() -> Result<()> {
    let lanes = Arc::new(FlakyLanes {
        inner: FakeLaneRunner::new(),
        fail: std::sync::atomic::AtomicBool::new(false),
    });
    let (svc, fake) = push_service_on(Store::open_memory()?, lanes.clone(), Some("mailto:owner@example.com"))?;
    add_rate_limited_lane(&lanes.inner)?;
    svc.drive_now(Some("demo"), "test")?;
    lanes.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    svc.drive_now(Some("demo"), "test")?;
    lanes.fail.store(false, std::sync::atomic::Ordering::SeqCst);
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(pushed_titles(&fake)?, vec!["demo is rate-limited"]);
    Ok(())
}
