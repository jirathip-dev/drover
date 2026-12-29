use super::{sample_entry, test_git as git, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::build_host;
use crate::model::{IssueStage, QueueEntry, StageVerdict, StatusSnapshot};
use crate::service::{DroverService, OwnerMerge};
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

fn request() -> OwnerMerge {
    OwnerMerge {
        repo: "demo".into(),
        pr: 17,
        issue: 12,
        head: "a".repeat(40),
        actor: "agent".into(),
        reason: "Owner approved PR 17 for this repair".into(),
    }
}

fn service(url: &str, edit: impl FnOnce(&mut QueueEntry)) -> Result<DroverService> {
    service_with_roles(url, RepoConfig::default().roles, edit)
}

fn service_with_roles(url: &str, roles: Vec<String>, edit: impl FnOnce(&mut QueueEntry)) -> Result<DroverService> {
    let mut config = Config::default();
    config.repo.insert(
        "demo".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            api_url: Some(url.to_owned()),
            roles,
            ..RepoConfig::default()
        },
    );
    let store = Store::open_memory()?;
    let mut e = sample_entry(12, IssueStage::Checking);
    e.head_sha = Some(request().head);
    e.pr_number = Some(17);
    e.workflow.pr_head_branch = Some("issue-12".into());
    edit(&mut e);
    store.queue_upsert(&e)?;
    store.append_event(
        "demo",
        Some(12),
        "checks-pass",
        "ci",
        &json!({"pr":17,"head_sha":request().head}),
    )?;
    Ok(DroverService::with_components(
        config,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(build_host),
    ))
}

fn checkout(merged: bool, head: &str) -> Value {
    json!({"repo":"demo","issue":12,"number":17,"head_branch":"issue-12","head_sha":head,
    "state":if merged{"merged"}else{"open"},"draft":false,"base_branch":"staging","body":"Closes #12",
    "merge_sha":if merged{Some("b".repeat(40))}else{None}})
}
fn check(name: &str, state: &str) -> Value {
    json!({"repo":"demo","name":name,"sha":request().head,"state":state})
}
fn receive(stream: &mut TcpStream) -> Result<Option<(String, Value)>> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut input = BufReader::new(stream);
    let mut first = String::new();
    if input.read_line(&mut first)? == 0 {
        return Ok(None);
    }
    let mut len = 0;
    for s in input.by_ref().lines() {
        let s = s?;
        if s.is_empty() {
            break;
        }
        if let Some(x) = s.to_lowercase().strip_prefix("content-length:") {
            len = x.trim().parse::<usize>()?;
        }
    }
    let mut body = vec![0; len];
    input.read_exact(&mut body)?;
    Ok(Some((
        first,
        if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)?
        },
    )))
}

type Run = (DroverService, Vec<(String, Value)>, Option<StatusSnapshot>);

fn exercise(replies: Vec<Option<Value>>, apply: bool, success: bool) -> Result<(DroverService, Vec<(String, Value)>)> {
    let (svc, seen, _) = serve(replies, apply, success, false)?;
    Ok((svc, seen))
}

fn serve(replies: Vec<Option<Value>>, apply: bool, success: bool, with_status: bool) -> Result<Run> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let svc = service(&format!("http://{address}"), |_| {})?;
    let join = answer(listener, replies, with_status);
    let primed = if with_status { Some(svc.status()) } else { None };
    let result = svc.owner_merge_checked(&request(), apply, false);
    let after = primed.map(|p| p.and_then(|_| svc.status())).transpose();
    drop(TcpStream::connect(address)?);
    let seen = join.join().map_err(|_| anyhow!("fixture failed"))??;
    assert_eq!(result.is_ok(), success, "{:?}", result.err());
    Ok((svc, seen, after?))
}

fn answer(
    listener: TcpListener,
    replies: Vec<Option<Value>>,
    with_status: bool,
) -> std::thread::JoinHandle<Result<Vec<(String, Value)>>> {
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut responses = replies.into_iter();
        for stream in listener.incoming() {
            let mut stream = stream?;
            let Some(req) = receive(&mut stream)? else { break };
            let data = if with_status && req.0.starts_with("GET /api/v1/repos/demo/prs?open=") {
                json!([])
            } else {
                seen.push(req);
                let Some(Some(data)) = responses.next() else { continue };
                data
            };
            let body = serde_json::to_string(&data)?;
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}",body.len())?;
        }
        Ok(seen)
    })
}
fn good() -> Vec<Option<Value>> {
    vec![
        Some(checkout(false, &request().head)),
        Some(json!({"number":12,"state":"open","labels":["bug"]})),
        Some(json!([check("drover/checks", "pass")])),
    ]
}

#[test]
fn preflight_never_posts_or_claims_a_review() -> Result<()> {
    let (svc, seen) = exercise(good(), false, true)?;
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|(path, _)| path.starts_with("GET ")));
    svc.with_store(|s| {
        let events = s.events_of_kinds("demo", &["merged", "owner-merge-requested", "review-verdict"])?;
        assert_eq!(events, Vec::<crate::model::EventRecord>::new());
        Ok(())
    })
}

#[test]
fn pinned_merge_is_audited_once_even_if_reply_is_lost() -> Result<()> {
    for lost in [false, true] {
        let mut steps = good();
        if lost {
            steps.push(None);
        }
        steps.push(Some(checkout(true, &request().head)));
        steps.push(Some(json!({})));
        let (svc, seen) = exercise(steps, true, true)?;
        let posts = seen.iter().filter(|(p, _)| p.starts_with("POST ")).collect::<Vec<_>>();
        assert_eq!(posts.len(), 1);
        let (path, body) = posts.first().ok_or_else(|| anyhow!("missing pinned request"))?;
        assert_eq!(path.trim(), "POST /api/v1/repos/demo/prs/17/merge-reviewed HTTP/1.1");
        assert_eq!(
            body,
            &json!({"actor":"owner-delegated-agent","expected_head":request().head})
        );
        assert!(seen
            .iter()
            .any(|(p, _)| p.starts_with("PATCH /api/v1/repos/demo/issues/12 ")));
        assert!(svc.owner_merge_checked(&request(), true, false).is_err());
        svc.with_store(|s| {
            let entry = s.queue_get("demo", 12)?.ok_or_else(|| anyhow!("missing entry"))?;
            assert_eq!(entry.stage, IssueStage::Merged);
            assert_eq!(entry.last_verdict, None);
            let events = s.events_of_kinds("demo", &["owner-merge-requested", "merged", "review-verdict"])?;
            assert_eq!(
                events.iter().map(|ev| ev.kind.as_str()).collect::<Vec<_>>(),
                ["owner-merge-requested", "merged"]
            );
            let e = events.last().ok_or_else(|| anyhow!("missing receipt"))?;
            assert_eq!(e.actor, "owner-delegated-agent");
            assert_eq!(e.data.get("merge_sha"), Some(&json!("b".repeat(40))));
            assert_eq!(e.data.get("head_sha"), Some(&json!(request().head)));
            assert_eq!(e.data.get("reason"), Some(&json!(request().reason)));
            assert_eq!(e.data.get("review_waived"), Some(&json!(true)));
            assert_eq!(e.data.get("reconciled"), Some(&json!(lost)));
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn an_owner_merge_of_part_of_the_issue_comments_and_leaves_it_open() -> Result<()> {
    let mut steps = good();
    if let Some(body) = steps.iter_mut().flatten().find_map(|s| s.get_mut("body")) {
        *body = json!("Part of #12");
    }
    steps.push(Some(checkout(true, &request().head)));
    steps.push(Some(json!({})));
    let (svc, seen) = exercise(steps, true, true)?;
    assert!(seen.iter().all(|(p, _)| !p.starts_with("PATCH ")), "{seen:?}");
    let told = seen.iter().find(|(p, _)| p.contains("/issues/12/comments"));
    assert!(told.is_some_and(|(_, c)| c.to_string().contains("only part of this issue")));
    let merged = svc.with_store(|s| s.events_of_kinds("demo", &["merged"]))?;
    assert!(merged.iter().all(|e| e.data.get("part") == Some(&json!(true))) && merged.len() == 1);
    Ok(())
}

#[test]
fn fail_closed_on_wrong_head_incomplete_checks_and_uncertain_merge() -> Result<()> {
    for runs in [
        json!([]),
        json!([check("custom", "pass")]),
        json!([check("drover/checks", "unknown")]),
        json!([check("drover/checks", "pass"), check("lint", "pending")]),
        json!([check("drover/checks", "fail")]),
        json!([{"repo":"demo","name":"drover/checks","state":"pass","sha":"c".repeat(40)}]),
    ] {
        let mut steps = good();
        steps.pop();
        steps.push(Some(runs));
        let (svc, seen) = exercise(steps, true, false)?;
        assert!(seen.iter().all(|(path, _)| path.starts_with("GET ")));
        assert!(svc.with_store(|s| s.has_event("demo", 12, "owner-merge-refused"))?);
    }
    for (key, val) in [
        ("draft", json!(true)),
        ("base_branch", json!("main")),
        ("repo", json!("elsewhere")),
        ("issue", json!(11)),
        ("head_sha", json!("c".repeat(40))),
    ] {
        let mut bad = checkout(false, &request().head);
        *bad.get_mut(key).ok_or_else(|| anyhow!("unknown key"))? = val;
        let (_, seen) = exercise(vec![Some(bad)], true, false)?;
        assert_eq!(seen.len(), 1);
    }
    let mut steps = good();
    steps.push(None);
    steps.push(Some(checkout(true, &"c".repeat(40))));
    let (svc, seen) = exercise(steps, true, false)?;
    assert_eq!(seen.iter().filter(|(p, _)| p.starts_with("POST ")).count(), 1);
    assert!(svc.with_store(|s| s.has_event("demo", 12, "owner-merge-unconfirmed"))?);
    assert!(!svc.with_store(|s| s.has_event("demo", 12, "merged"))?);
    Ok(())
}

#[test]
fn refuse_holds_in_progress_work_and_findings_before_any_call() -> Result<()> {
    let changes: [fn(&mut QueueEntry); 8] = [
        |e| e.stage = IssueStage::Parked,
        |e| e.stage = IssueStage::Fix,
        |e| e.lane = Some("busy".into()),
        |e| e.pr_draft = true,
        |e| e.blocked_by.push(33),
        |e| e.last_verdict = Some("FAIL".into()),
        |e| e.failed_heads.push(request().head),
        |e| {
            e.workflow.verify = Some(StageVerdict {
                pass: false,
                sha: request().head,
            });
        },
    ];
    for change in changes {
        let svc = service("http://127.0.0.1:1", change)?;
        assert!(svc.owner_merge_checked(&request(), true, false).is_err());
        assert!(!svc.with_store(|s| s.has_event("demo", 12, "owner-merge-requested"))?);
    }
    let svc = service("http://127.0.0.1:1", |e| {
        e.workflow.pending_merge = Some(crate::model::PendingMerge {
            pr: 17,
            head: request().head,
            branch: "issue-12".into(),
            base: "staging".into(),
        });
    })?;
    let refusal = svc
        .owner_merge_checked(&request(), true, false)
        .err()
        .map(|e| e.to_string());
    assert!(refusal.is_some_and(|m| m.contains("automated merge is unconfirmed")));
    assert!(!svc.with_store(|s| s.has_event("demo", 12, "owner-merge-requested"))?);
    let svc = service("http://127.0.0.1:1", |_| {})?;
    svc.land_set_paused(None, true, "hold", "test")?;
    assert!(svc
        .owner_merge_checked(&request(), true, false)
        .is_err_and(|e| e.to_string().contains("hold")));
    svc.land_set_paused(None, false, "", "test")?;
    svc.with_store(|s| {
        s.append_event(
            "demo",
            Some(12),
            "review-verdict",
            "test",
            &json!({"head_sha":request().head,"verdict":"FAIL"}),
        )
    })?;
    assert!(svc
        .owner_merge_checked(&request(), true, false)
        .is_err_and(|e| e.to_string().contains("repair")));
    Ok(())
}

#[test]
fn refuse_missing_verification_whatever_the_role_case() -> Result<()> {
    for role in ["verify", "Verify", "VERIFY"] {
        let roles = vec!["impl".to_owned(), "rev".to_owned(), role.to_owned()];
        let svc = service_with_roles("http://127.0.0.1:1", roles, |_| {})?;
        assert!(svc
            .owner_merge_checked(&request(), true, false)
            .is_err_and(|e| e.to_string().contains("required verification")));
        assert!(!svc.with_store(|s| s.has_event("demo", 12, "owner-merge-requested"))?);
    }
    Ok(())
}

#[test]
fn refuse_lane_origin_and_invalid_authorization() -> Result<()> {
    let svc = service("http://127.0.0.1:1", |_| {})?;
    assert!(svc
        .owner_merge_checked(&request(), true, true)
        .is_err_and(|e| e.to_string().contains("lanes")));
    let mut r = request();
    r.head = "abcdef1".into();
    assert!(svc.owner_merge_checked(&r, true, false).is_err());
    r = request();
    r.reason = " ".into();
    assert!(svc.owner_merge_checked(&r, true, false).is_err());
    r = request();
    r.actor = "lane".into();
    assert!(svc.owner_merge_checked(&r, true, false).is_err());
    assert!(!svc.with_store(|s| s.has_event("demo", 12, "owner-merge-requested"))?);
    Ok(())
}

#[test]
fn status_tracks_owner_audit_without_rebuild_and_rebuilds_after_merge() -> Result<()> {
    let mut steps = good();
    steps.pop();
    steps.push(Some(json!([check("drover/checks", "fail")])));
    let (svc, _, after) = serve(steps, true, false, true)?;
    let after = after.ok_or_else(|| anyhow!("missing status"))?;
    assert_eq!(svc.status_projection_rebuilds(), 1);
    assert_eq!(
        after.recent_events.first().map(|e| e.kind.as_str()),
        Some("owner-merge-refused")
    );

    let mut steps = good();
    steps.push(Some(checkout(true, &request().head)));
    steps.push(Some(json!({})));
    let (svc, seen, after) = serve(steps, true, true, true)?;
    let after = after.ok_or_else(|| anyhow!("missing status"))?;
    assert_eq!(seen.iter().filter(|(p, _)| p.starts_with("POST ")).count(), 1);
    assert_eq!(svc.status_projection_rebuilds(), 2);
    let done = after
        .recent_done
        .first()
        .ok_or_else(|| anyhow!("merge missing from status"))?;
    assert_eq!((done.issue, done.merge_sha.clone()), (12, Some("b".repeat(40))));
    let kinds = after.recent_events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>();
    assert!(
        kinds.contains(&"merged") && kinds.contains(&"owner-merge-requested"),
        "{kinds:?}"
    );
    Ok(())
}

fn owner_merge_landing(dir: &std::path::Path, head: &str, files: &str) -> Result<Vec<crate::model::EventRecord>> {
    let merge = git(dir, &["commit-tree", files, "-p", "HEAD~1", "-m", "squash"])?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let svc = service(&format!("http://{address}"), |e| e.head_sha = Some(head.into()))?;
    let mut cfg = (*svc.read_cfg()?).clone();
    let repo = cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("repo"))?;
    repo.clone_url = Some(dir.join(".git").to_string_lossy().into_owned());
    repo.outbound_ci = Some(serde_json::from_value(
        json!({"enabled":true,"provider":"github","project":"example/demo","publish_checks":true}),
    )?);
    svc.replace_config(cfg)?;
    svc.with_store(|s| s.append_event("demo", Some(12), "checks-pass", "ci", &json!({"pr":17,"head_sha":head})))?;
    let mut steps = good();
    steps.push(None);
    steps.push(Some(checkout(true, head)));
    steps.push(Some(json!({})));
    for reply in steps.iter_mut().flatten() {
        for (key, value) in [("/head_sha", head), ("/merge_sha", &merge), ("/0/sha", head)] {
            if let Some(field) = reply.pointer_mut(key).filter(|v| v.is_string()) {
                *field = json!(value);
            }
        }
    }
    let join = answer(listener, steps, false);
    let owner = OwnerMerge {
        head: head.into(),
        ..request()
    };
    let result = svc.owner_merge_checked(&owner, true, false);
    drop(TcpStream::connect(address)?);
    join.join().map_err(|_| anyhow!("fixture failed"))??;
    assert_eq!(result?.merge_sha.as_deref(), Some(merge.as_str()));
    svc.with_store(|s| s.events_of_kinds("demo", &["outbound-same-tree"]))
}

#[test]
fn an_owner_merge_records_same_tree_evidence_only_for_identical_files() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("owner-tree")?;
    git(&dir, &["init", "-q", "-b", "staging"])?;
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "base"])?;
    std::fs::write(dir.join("a.txt"), "a")?;
    git(&dir, &["add", "."])?;
    git(&dir, &["commit", "-q", "-m", "head"])?;
    let head = git(&dir, &["rev-parse", "HEAD"])?;
    let same = owner_merge_landing(&dir, &head, "HEAD^{tree}")?;
    assert_eq!(same.len(), 1);
    assert!(same.iter().all(|e| e.data["checked_sha"] == head.as_str()));
    assert_eq!(owner_merge_landing(&dir, &head, "HEAD~1^{tree}")?.len(), 0);
    Ok(())
}
