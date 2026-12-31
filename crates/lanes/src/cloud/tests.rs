use super::{howto, may_leave, pr_body, shown, tell, tell_live, Cleared, CloudPrompt, BODY_END, BODY_FILE, BODY_START};
use crate::config::cloud::{validate, CloudConfig, MayUse};
use crate::config::{Config, RepoConfig};
use crate::db::StoreAccess;
use crate::git::out;
use crate::model::{IssueStage, LaneInfo};
use crate::scratch::ScratchDir;
use crate::shed::{FakeLaneRunner, LaneRunner, ShedRunner};
use crate::test_support::{cloud_server, flow, lane_spec};
use anyhow::{Context, Result};
use drover_store::test_support::queue_entry;
use shed_client::proto::flow::Life;
use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn cloud_is_off_by_default_and_allows_only_listed_repos() -> Result<()> {
    let mut cfg = Config {
        repo: BTreeMap::from([("demo".to_string(), RepoConfig::default())]),
        ..Config::default()
    };
    let off = MayUse {
        ttl_mins: 120,
        ..MayUse::default()
    };
    assert_eq!(cfg.cloud.allows("demo"), off);
    assert!(!toml::to_string(&cfg)?.contains("[cloud]"));
    for (list, impls) in [("repos", true), ("fix_repos", false)] {
        cfg.cloud = toml::from_str(&format!("{list} = ['demo']"))?;
        assert_eq!(cfg.cloud.allows("demo"), off, "a list alone turns nothing on");
        cfg.cloud.enabled = true;
        validate(&cfg)?;
        let fixes = !impls;
        let ttl_mins = cfg.cloud.vm_ttl_mins;
        assert_eq!(cfg.cloud.allows("demo"), MayUse { impls, fixes, ttl_mins }, "{list}");
        assert_eq!(cfg.cloud.allows("other"), off);
        cfg.cloud = toml::from_str(&format!("{list} = ['gone']"))?;
        let refused = validate(&cfg).err().map_or_default(|e| e.to_string());
        assert!(refused.contains(&format!("cloud.{list} names `gone`")), "{refused}");
    }
    assert!(toml::from_str::<CloudConfig>("enable = true").is_err());
    Ok(())
}

fn commit(work: &Path, author: &str, file: &str, text: &str, message: &str) -> Result<()> {
    std::fs::write(work.join(file), text)?;
    out(work, &["add", "-A"])?;
    let author = format!("--author={author} <alice@example.com>");
    out(work, &["commit", "-q", "-m", message, &author]).map(drop)
}

fn checkout() -> Result<ScratchDir> {
    let dir = ScratchDir::new("cloud-scan")?;
    out(&dir, &["init", "-q", "-b", "staging"])?;
    out(&dir, &["config", "user.name", "alice"])?;
    out(&dir, &["config", "user.email", "alice@example.com"])?;
    commit(&dir, "alice", "old.md", "for Acme Corp\n", "start")?;
    out(&dir, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
    Ok(dir)
}

#[test]
fn a_private_name_in_the_prompt_or_an_unmerged_commit_keeps_the_lane_here() -> Result<()> {
    let names = ScratchDir::new("cloud-names")?;
    let file = names.join("names.txt");
    std::fs::write(&file, "Acme Corp\n")?;
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    for (listed, files) in [(vec!["Acme Corp".into()], vec![]), (vec![], vec![file.clone()])] {
        let cfg = RepoConfig {
            integration: "staging".into(),
            private_names: listed,
            private_names_files: files,
            ..RepoConfig::default()
        };
        private_names_stay_here(&cfg)?;
    }
    let cfg = RepoConfig {
        integration: "staging".into(),
        private_names_files: vec![file.with_extension("gone")],
        ..RepoConfig::default()
    };
    let said = may_leave(&cfg, &checkout()?, "Fix the widget").err();
    let said = said.map_or_default(|e| format!("{e:#}"));
    assert!(said.contains("names.gone"), "nothing leaves without the names: {said}");
    Ok(())
}

fn private_names_stay_here(cfg: &RepoConfig) -> Result<()> {
    let clean = checkout()?;
    may_leave(cfg, &clean, "Fix the widget")?;
    commit(&clean, "alice", "new.md", "text\n", "widget")?;
    may_leave(cfg, &clean, "Fix the widget")?;
    assert!(may_leave(cfg, &clean, "Fix it for acme corp").is_err());

    for (author, file, text, message) in [
        ("alice", "new.md", "for Acme Corp\n", "widget"),
        ("alice", "Acme Corp.md", "text\n", "widget"),
        ("alice", "new.md", "text\n", "widget for ACME CORP"),
        ("Acme Corp", "new.md", "text\n", "widget"),
    ] {
        let dir = checkout()?;
        commit(&dir, author, file, text, message)?;
        assert!(may_leave(cfg, &dir, "Fix").is_err(), "{author} {file} {text} {message}");
        commit(&dir, "alice", "new.md", "other\n", "later")?;
        assert!(
            may_leave(cfg, &dir, "Fix").is_err(),
            "a later commit does not hide it: {message}"
        );
    }

    let replaced = checkout()?;
    commit(&replaced, "Acme Corp", "new.md", "text\n", "widget")?;
    let other = ["commit-tree", "HEAD~1^{tree}", "-p", "HEAD~1", "-m", "clean"];
    let named = ["-c", "user.name=alice", "-c", "user.email=alice@example.com"];
    let other = out(&replaced, &[&named[..], &other[..]].concat())?;
    out(&replaced, &["replace", "HEAD", &other])?;
    let why = may_leave(cfg, &replaced, "Fix")
        .err()
        .context("a replacement hid the author")?;
    assert!(why.to_string().contains("holds a private name"), "{why:#}");

    out(&clean, &["update-ref", "-d", "refs/remotes/origin/staging"])?;
    assert!(
        may_leave(cfg, &clean, "Fix").is_err(),
        "without the integration branch nothing is known to be clean"
    );
    Ok(())
}

pub(crate) fn cleared(text: &str) -> Cleared<'_> {
    Cleared(text)
}

#[test]
fn a_lane_that_may_run_on_a_cloud_machine_is_told_only_what_may_leave_this_host() -> Result<()> {
    let cfg = RepoConfig {
        private_names: vec!["Acme Corp".into()],
        ..RepoConfig::default()
    };
    let token = concat!("ghp_", "1234567890abcdef1234");
    let refused = [
        ("Fix it for acme corp", "private"),
        (token, "message:1"),
        ("Fix it for ***", "masked"),
    ];
    let lanes = FakeLaneRunner::new();
    let entry = queue_entry("demo", 7, 1, IssueStage::Impl);
    for (name, repo, issue, cloud) in [
        ("here", "demo", 7, false),
        ("away", "demo", 7, true),
        ("other-repo", "de_mo", 7, false),
        ("other-issue", "demo", 8, false),
    ] {
        let lane = LaneInfo {
            name: name.into(),
            repo: Some(repo.into()),
            issue: Some(issue),
            cloud,
            ..LaneInfo::default()
        };
        lanes.with_state(|s| s.lanes.insert(name.into(), lane))?;
    }
    let sent = |lane: &str, may_use_cloud: bool, text: &str| -> Result<Option<String>> {
        let before = lanes.with_state(|s| s.sent.len())?;
        let told = tell(&lanes, (&cfg, may_use_cloud), &entry, lane, text);
        let refusal = told.err().map(|e| format!("{e:#}"));
        let arrived = lanes.with_state(|s| s.sent.get(before).cloned())?;
        let whole = (lane.to_string(), text.to_string());
        assert_eq!(arrived, refusal.is_none().then_some(whole), "{lane}: {refusal:?}");
        Ok(refusal)
    };
    for (listed, may_use_cloud) in [(true, true), (true, false), (false, true), (false, false)] {
        lanes.with_state(|s| s.fail_list = !listed)?;
        for lane in ["here", "away", "other-repo", "other-issue"] {
            let case = format!("{lane}, listed: {listed}, cloud repo: {may_use_cloud}");
            assert_eq!(sent(lane, may_use_cloud, "Fix the widget")?, None, "{case}");
            for (text, kind) in refused {
                let why = sent(lane, may_use_cloud, text)?;
                if lane == "here" && listed && !may_use_cloud {
                    assert_eq!(why, None, "{case}");
                    continue;
                }
                let why = why.unwrap_or_default();
                assert!(why.contains(kind) && why.starts_with("not sent"), "{case}: {why}");
                assert!(!why.to_lowercase().contains("acme") && !why.contains(token), "{why}");
            }
        }
    }
    Ok(())
}

#[test]
fn a_secret_is_never_shown_also_when_a_private_name_is_a_part_of_it() {
    let cfg = RepoConfig {
        private_names: vec!["Acme Corp".into(), "ghp".into()],
        ..RepoConfig::default()
    };
    let token = concat!("ghp_", "1234567890abcdef1234");
    for (text, want) in [
        ("for Acme Corp\nas before".to_string(), "for ***\nas before"),
        (format!("for Acme Corp\nuse {token}\nas before"), "***"),
        (token.to_string(), "***"),
        ("as before".into(), "as before"),
    ] {
        assert_eq!(shown(&cfg, &text), want);
    }
}

#[test]
fn the_error_of_a_shed_that_does_not_answer_names_no_private_name() {
    let cfg = RepoConfig {
        private_names: vec!["Acme Corp".into()],
        ..RepoConfig::default()
    };
    let shed = ShedRunner::new("/nowhere/Acme Corp/shed.sock");
    let mut entry = queue_entry("demo", 7, 1, IssueStage::Impl);
    entry.lane = Some("drv-demo-7-impl".into());
    let live = tell_live(&shed, (&cfg, true), &entry, "Use the v2 API").and_then(|(_, sent)| sent.err());
    let direct = tell(&shed, (&cfg, true), &entry, "drv-demo-7-impl", "Use the v2 API").err();
    for why in [live, direct] {
        let why = why.map_or_default(|e| format!("{e:#}"));
        assert!(why.contains("***") && !why.contains("Acme"), "{why}");
    }
}

#[test]
fn the_pr_body_is_read_from_the_final_message_only() {
    let told = howto(None, "drover/issue-7", "staging", 7);
    assert!(told.contains("Do NOT run `git push`") && told.contains("Fixes #7"));
    assert_eq!(pr_body(&told), None, "an echoed prompt is no body");
    let file = crate::needs::path(crate::needs::Need::PrBody);
    let gated = howto(Some(&format!("Write it to `{file}`.")), "drover/issue-7", "staging", 7);
    assert!(gated.contains(&format!("`{BODY_FILE}`")) && !gated.contains(file));
    let said = |body: &str| format!("{told}\nDone.\n  {BODY_START}\n{body}\n{BODY_END}\nbye");
    assert_eq!(
        pr_body(&said("Fixes #7\n\nText.")).as_deref(),
        Some("Fixes #7\n\nText.")
    );
    assert_eq!(pr_body(&said(" ")), None);
    assert_eq!(pr_body(&said("[REPLACE: words]")), None);
    assert_eq!(pr_body(&format!("{BODY_START}\ncut off")), None);
    let joined = format!("All tests pass.{BODY_START}\nFixes #7\n\nText.\n{BODY_END}Bye.");
    assert_eq!(pr_body(&joined).as_deref(), Some("Fixes #7\n\nText."));
}

#[test]
fn issue_488_a_cloud_start_records_what_the_lane_it_replaced_left_here() -> Result<()> {
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    let store = std::sync::Mutex::new(crate::db::Store::open_memory()?);
    let store = StoreAccess::Locked(&store);
    let dir = checkout()?;
    let mut spec = lane_spec("drv-demo-1-impl", "impl", "claude");
    runner.spawn_lane(&spec)?;
    let sleeps = server.with(|w| w.terminal(&spec.name).map(|t| t.flow = flow(Life::Asleep)));
    sleeps.map_err(|e| anyhow::anyhow!("{e}"))?;
    spec.cwd = dir.to_path_buf();
    let cfg = RepoConfig {
        integration: "staging".into(),
        ..RepoConfig::default()
    };
    let prompt = CloudPrompt {
        text: "go".into(),
        may_fall_back: false,
        miss: &mut None,
    };
    assert_eq!(prompt.start(&runner, (store, "test"), &cfg, &spec), None);
    let events = store.with(|s| s.list_events(Some("demo"), None, &["lane-closed".into()], 9))?;
    let until: Vec<bool> = events.iter().map(|e| e.data["temp_folder_until"].is_i64()).collect();
    assert_eq!(until, [true]);
    Ok(())
}
