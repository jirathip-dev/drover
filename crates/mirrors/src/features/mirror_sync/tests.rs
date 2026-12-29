use super::remote::{remote_tip, Anvil, Remote};
use super::*;
use crate::config::Config;
use crate::db::outbound::MIRROR_RECEIPT_TTL_SECS;
use crate::records::mirror::{MAY_RUN_SECS, STARTED};
use crate::records::needs_you::PushFailure;
use crate::test_service::TestService;
use crate::test_support::{config, repo, route};
use anyhow::{anyhow, bail};
use drover_base::scratch::ScratchDir;
use drover_store::test_support::{answer_each, answer_once, test_git};
use serde_json::json;
use std::cell::RefCell;
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;

const REMOTE: &str = "https://bot:hunter2@git.example.com/acme/demo.git?token=hunter2";
const KINDS: [&str; 3] = [STARTED, PUSHED, FAILED];

struct Forge {
    dir: ScratchDir,
}

impl Forge {
    fn new() -> Result<Self> {
        let dir = ScratchDir::new("mirror-sync")?;
        test_git(&dir, &["init", "-q", "-b", "staging", "work"])?;
        test_git(&dir, &["init", "-q", "--bare", "bare.git"])?;
        test_git(&dir, &["init", "-q", "--bare", "mirror.git"])?;
        Ok(Self { dir })
    }

    fn bare(&self) -> PathBuf {
        self.dir.join("bare.git")
    }

    fn mirror(&self) -> String {
        format!("file://{}", self.dir.join("mirror.git").display())
    }

    fn commit(&self) -> Result<String> {
        let work = self.dir.join("work");
        test_git(&work, &["commit", "-q", "--allow-empty", "-m", "next"])?;
        test_git(&work, &["push", "-q", "../bare.git", "staging"])?;
        Ok(test_git(&work, &["rev-parse", "HEAD"])?.trim().to_string())
    }

    fn service(&self, remote: &str, edit: impl FnOnce(&mut RepoConfig)) -> Result<TestService> {
        let mut cfg = RepoConfig {
            clone_url: Some(self.bare().display().to_string()),
            batch_mirrors: false,
            outbound_ci: None,
            mirror: vec![serde_json::from_value(
                json!({ "remote_url": remote, "branch": "staging" }),
            )?],
            ..repo(route())?
        };
        edit(&mut cfg);
        TestService::open(Config {
            state_db: ":memory:".into(),
            mirror_push_secs: 0,
            ..config(cfg)
        })
    }
}

fn no_answer() -> anyhow::Error {
    let ask = || -> Result<Value> {
        let cfg = RepoConfig {
            api_url: Some(answer_once(|| None)?.0),
            ..repo(route())?
        };
        crate::host::anvil_host(&cfg)?.request("GET", "/health", None)
    };
    ask().err().unwrap_or_else(|| anyhow!("the silent host answered"))
}

fn working() -> Fake {
    Fake::new(|sha| Ok(sha.to_string()))
}

type Answer = Box<dyn Fn(&str) -> Result<String>>;

struct Fake {
    answer: RefCell<Answer>,
    tip: RefCell<Result<Option<String>, ()>>,
    pushes: RefCell<Vec<String>>,
}

impl Fake {
    fn new(answer: impl Fn(&str) -> Result<String> + 'static) -> Self {
        Self {
            answer: RefCell::new(Box::new(answer)),
            tip: RefCell::new(Ok(None)),
            pushes: RefCell::default(),
        }
    }

    fn silent() -> Self {
        Self::new(|_| Err(no_answer()))
    }

    fn has(&self, tip: Result<Option<&str>, ()>) {
        *self.tip.borrow_mut() = tip.map(|t| t.map(ToString::to_string));
    }

    fn pushed(&self) -> Vec<String> {
        self.pushes.take()
    }
}

impl Remote for Fake {
    fn push(&self, _: &RepoConfig, push: &MirrorPush<'_>) -> Result<String> {
        self.pushes.borrow_mut().push(push.sha.to_string());
        (self.answer.borrow())(push.sha)
    }

    fn tip(&self, _: &RepoConfig, _: &str, _: &str) -> Result<Option<String>> {
        self.tip.borrow().clone().map_err(|()| anyhow!("cannot read"))
    }
}

fn receipts(svc: &TestService) -> Result<Vec<(Value, bool)>> {
    let done = log(svc)?.into_iter().filter(|(kind, _)| kind == PUSHED);
    Ok(done
        .map(|(_, data)| {
            let scanned = data.get("leak_check") == Some(&json!(true));
            (data.get("sha").cloned().unwrap_or_default(), scanned)
        })
        .collect())
}

fn pass(svc: &TestService, remote: &dyn Remote) -> Result<Vec<bool>> {
    let results = sync_with(svc, remote, None, "daemon")?;
    let shown = serde_json::to_string(&results)?;
    assert!(!shown.contains("hunter2"), "{shown}");
    Ok(results.iter().map(|r| r.ok).collect())
}

fn log(svc: &TestService) -> Result<Vec<(String, Value)>> {
    let events = svc.with_store(|s| s.events_of_kinds("demo", &KINDS))?;
    let log: Vec<_> = events.into_iter().map(|e| (e.kind, e.data)).collect();
    assert!(!format!("{log:?}").contains("hunter2"), "{log:?}");
    Ok(log)
}

fn kinds(svc: &TestService) -> Result<Vec<String>> {
    Ok(log(svc)?.into_iter().map(|(kind, _)| kind).collect())
}

fn later(svc: &TestService, secs: i64) -> Result<()> {
    svc.with_store(|s| s.shift_event_timestamps_for_test(-secs))
}

fn unconfirmed(svc: &TestService) -> Result<Vec<bool>> {
    let failures = svc.with_store(|s| s.mirror_failures("demo", REMOTE, "staging"))?;
    Ok(failures.iter().map(PushFailure::is_unconfirmed).collect())
}

const NOTHING: [bool; 0] = [];

#[test]
fn a_confirmed_push_leaves_one_receipt_and_is_not_repeated() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = working();
    assert_eq!(pass(&svc, &remote)?, [true]);
    assert_eq!(pass(&svc, &remote)?, NOTHING);
    assert_eq!(remote.pushed(), [head]);
    assert_eq!(kinds(&svc)?, [STARTED, PUSHED]);
    let (_, receipt) = log(&svc)?.pop().ok_or_else(|| anyhow!("no receipt"))?;
    assert_eq!(receipt.get("leak_check"), Some(&json!(true)));
    Ok(())
}

#[test]
fn a_push_without_an_answer_that_landed_is_done_and_not_repeated() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = Fake::silent();
    remote.has(Ok(Some(&head)));
    assert_eq!(pass(&svc, &remote)?, [true]);
    later(&svc, MAY_RUN_SECS)?;
    assert_eq!(pass(&svc, &remote)?, NOTHING);
    assert_eq!(remote.pushed(), [head]);
    assert_eq!(kinds(&svc)?, [STARTED, PUSHED]);
    Ok(())
}

#[test]
fn a_push_that_did_not_land_fails_and_is_tried_again_only_when_the_first_is_over() -> Result<()> {
    let forge = Forge::new()?;
    let old = forge.commit()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = Fake::silent();
    remote.has(Ok(Some(&old)));
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(remote.pushed(), std::slice::from_ref(&head), "the first may still run");
    assert_eq!(kinds(&svc)?, [STARTED, FAILED], "waiting is not another failure");
    assert_eq!(unconfirmed(&svc)?, [false]);
    later(&svc, MAY_RUN_SECS)?;
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(remote.pushed(), [head]);
    Ok(())
}

#[test]
fn a_push_that_lands_late_is_found_before_the_next_one() -> Result<()> {
    let forge = Forge::new()?;
    let first = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = Fake::silent();
    assert_eq!(pass(&svc, &remote)?, [false]);
    remote.has(Ok(Some(&first)));
    assert_eq!(pass(&svc, &remote)?, [true], "found while waiting");
    assert_eq!(remote.pushed(), std::slice::from_ref(&first));

    let second = forge.commit()?;
    assert_eq!(pass(&svc, &remote)?, [false]);
    remote.has(Ok(Some(&second)));
    let third = forge.commit()?;
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(remote.pushed(), [second.clone(), third]);
    let (receipts, _): (Vec<_>, Vec<_>) = log(&svc)?.into_iter().partition(|(kind, _)| kind == PUSHED);
    let shas: Vec<_> = receipts.iter().filter_map(|(_, data)| data.get("sha")).collect();
    assert_eq!(
        shas,
        [&json!(first), &json!(second)],
        "each landed commit ends its failures"
    );
    Ok(())
}

#[test]
fn a_mirror_that_cannot_be_read_leaves_the_push_unconfirmed() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = Fake::silent();
    remote.has(Err(()));
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(unconfirmed(&svc)?, [true]);
    Ok(())
}

#[test]
fn a_tip_that_was_only_read_is_no_leak_checked_receipt() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |r| r.outbound_ci = Some(route()))?;
    let scanned = || -> Result<Option<String>> {
        let tip = MirrorTip {
            repo: "demo",
            remote: REMOTE,
            branch: "staging",
            require_scan: true,
        };
        svc.with_store(|s| s.last_mirror_tip(&tip, Store::now_ts()))
    };
    let remote = Fake::silent();
    remote.has(Ok(Some(&head)));
    assert_eq!(pass(&svc, &remote)?, [true]);
    assert_eq!(scanned()?, None);
    *remote.answer.borrow_mut() = Box::new(|sha| Ok(sha.to_string()));
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(remote.pushed(), std::slice::from_ref(&head), "the first may still run");
    later(&svc, MAY_RUN_SECS)?;
    assert_eq!(pass(&svc, &remote)?, [true]);
    assert_eq!(scanned()?, Some(head));
    Ok(())
}

#[test]
fn a_push_that_still_runs_elsewhere_is_left_alone_until_it_ends() -> Result<()> {
    for outbound in [false, true] {
        let forge = Forge::new()?;
        let first = forge.commit()?;
        let svc = forge.service(REMOTE, |r| r.outbound_ci = outbound.then(route))?;
        let push = push_of(&first);
        assert!(svc
            .with_store(|s| s.begin_mirror_push(&push, "cli", Store::now_ts()))?
            .is_some());
        let remote = working();
        remote.has(Ok(Some(&first)));
        assert_eq!(pass(&svc, &remote)?, [false]);
        let second = forge.commit()?;
        assert_eq!(pass(&svc, &remote)?, [false], "a new commit waits too");
        assert_eq!(remote.pushed(), Vec::<String>::new());
        assert_eq!(kinds(&svc)?, [STARTED], "nothing ended the running push");
        later(&svc, MAY_RUN_SECS)?;
        assert_eq!(pass(&svc, &remote)?, [true]);
        assert_eq!(remote.pushed(), [second]);
        assert_eq!(kinds(&svc)?, [STARTED, PUSHED, STARTED, PUSHED]);
    }
    Ok(())
}

#[test]
fn a_repo_without_a_local_copy_is_pushed_from_what_anvil_says() -> Result<()> {
    let forge = Forge::new()?;
    let head = "a".repeat(40);
    let branches = json!([{ "name": "staging", "sha": head }]).to_string();
    let (api, anvil) = answer_each(vec![Some(branches), Some("[]".into()), None])?;
    let svc = forge.service(REMOTE, |r| {
        r.clone_url = Some("https://anvil.example.com/git/demo.git".into());
        r.api_url = Some(api);
    })?;
    let remote = working();
    assert_eq!(pass(&svc, &remote)?, [true]);
    assert_eq!(pass(&svc, &remote)?, NOTHING, "Anvil has no such branch");
    assert_eq!(pass(&svc, &remote)?, [false], "Anvil gave no answer");
    assert_eq!(remote.pushed(), [head]);
    assert_eq!(kinds(&svc)?, [STARTED, PUSHED, FAILED]);
    anvil.join().map_err(|_| anyhow!("the stand-in for Anvil failed"))??;
    Ok(())
}

#[test]
fn an_error_answer_is_a_failure_without_a_look_at_the_mirror() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = Fake::new(|_| bail!("anvil HTTP 400: git push -- {REMOTE} failed: rejected"));
    remote.has(Ok(Some(&head)));
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(
        pass(&svc, &remote)?,
        [false],
        "an answered push is over, so the next may start"
    );
    assert_eq!(remote.pushed().len(), 2);
    assert_eq!(kinds(&svc)?, [STARTED, FAILED, STARTED, FAILED]);
    Ok(())
}

struct Unreadable;

impl Remote for Unreadable {
    fn head(&self, _: &RepoConfig, _: &str) -> Result<Option<String>> {
        bail!("Anvil is down")
    }

    fn push(&self, _: &RepoConfig, _: &MirrorPush<'_>) -> Result<String> {
        bail!("nothing to push")
    }

    fn tip(&self, _: &RepoConfig, _: &str, _: &str) -> Result<Option<String>> {
        bail!("nothing to read")
    }
}

#[test]
fn a_branch_that_cannot_be_read_does_not_end_a_running_push() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let push = push_of(&head);
    let begin = || svc.with_store(|s| s.begin_mirror_push(&push, "cli", Store::now_ts()));
    let running = begin()?.ok_or_else(|| anyhow!("the first push did not start"))?;
    assert_eq!(pass(&svc, &Unreadable)?, [false]);
    assert_eq!(kinds(&svc)?, [STARTED, FAILED]);
    assert!(begin()?.is_none(), "a second push started beside the first");
    let remote = working();
    assert_eq!(pass(&svc, &remote)?, [false]);
    assert_eq!(remote.pushed(), Vec::<String>::new());

    later(&svc, MAY_RUN_SECS)?;
    let next = begin()?.ok_or_else(|| anyhow!("the first push is over"))?;
    svc.append_event("demo", None, FAILED, "cli", &running.failed(PushReason::Other))?;
    assert!(begin()?.is_none(), "the late answer of the first push ended the second");
    svc.append_event("demo", None, FAILED, "cli", &next.failed(PushReason::Other))?;
    assert!(begin()?.is_some());
    Ok(())
}

#[test]
fn a_commit_is_pushed_again_after_a_failure_even_with_a_fresh_receipt() -> Result<()> {
    for actor in ["daemon", "cli"] {
        let forge = Forge::new()?;
        let head = forge.commit()?;
        let svc = forge.service(REMOTE, |_| {})?;
        let remote = working();
        assert_eq!(pass(&svc, &remote)?, [true]);
        assert_eq!(pass(&svc, &Unreadable)?, [false]);
        assert_eq!(unconfirmed(&svc)?, [false]);
        assert!(sync_with(&svc, &remote, None, actor)?.iter().all(|r| r.ok));
        assert_eq!(remote.pushed(), [head.clone(), head]);
        assert_eq!(unconfirmed(&svc)?, NOTHING);
        assert_eq!(pass(&svc, &remote)?, NOTHING);
    }
    Ok(())
}

#[test]
fn nothing_is_pushed_while_a_names_file_cannot_be_used() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let file = forge.dir.join("names.txt");
    let svc = forge.service(REMOTE, |r| r.private_names_files = vec![file.clone()])?;
    let remote = working();
    for actor in ["daemon", "cli"] {
        let results = sync_with(&svc, &remote, None, actor)?;
        assert!(results.iter().all(|r| !r.ok && r.detail.contains("names.txt")));
        assert_eq!(results.len(), 1);
    }
    assert_eq!(remote.pushed(), Vec::<String>::new());
    assert_eq!(kinds(&svc)?, [FAILED, FAILED]);
    let (_, told) = log(&svc)?.pop().ok_or_else(|| anyhow!("no event"))?;
    assert_eq!(told.get("reason"), Some(&json!("names-unknown")));
    assert!(told.to_string().contains("names.txt"), "{told}");

    std::fs::write(&file, "Hooli\n")?;
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    assert_eq!(pass(&svc, &remote)?, [true]);
    assert_eq!(remote.pushed(), [head]);
    std::fs::remove_file(&file)?;
    assert_eq!(pass(&svc, &remote)?, NOTHING, "there is nothing to push");
    Ok(())
}

fn push_of(sha: &str) -> MirrorPush<'_> {
    MirrorPush {
        repo: "demo",
        remote: REMOTE,
        branch: "staging",
        sha,
        leak_check: true,
    }
}

#[test]
fn an_answer_that_names_another_commit_counts_only_for_what_the_mirror_holds() -> Result<()> {
    let newer = "b".repeat(40);
    for (batched, named) in [(false, newer.as_str()), (true, newer.as_str()), (false, "")] {
        for lands in [true, false] {
            let forge = Forge::new()?;
            let first = forge.commit()?;
            let svc = forge.service(REMOTE, |r| r.batch_mirrors = batched)?;
            let answer = named.to_string();
            let remote = Fake::new(move |_| Ok(answer.clone()));
            remote.has(Ok(Some(if lands { &first } else { &newer })));
            assert_eq!(pass(&svc, &remote)?, [lands]);
            let first = lands.then(|| (json!(first), false));
            assert_eq!(
                receipts(&svc)?,
                Vec::from_iter(first.clone()),
                "a tip that was read is not scanned"
            );
            assert_eq!(unconfirmed(&svc)?, vec![false; usize::from(!lands)]);

            let second = forge.commit()?;
            later(&svc, MAY_RUN_SECS)?;
            assert_eq!(
                pass(&svc, &working())?,
                [true],
                "the newer commit was not taken for pushed"
            );
            let second = (json!(second), true);
            assert_eq!(receipts(&svc)?, Vec::from_iter(first.into_iter().chain([second])));
        }
    }
    Ok(())
}

#[test]
fn an_old_receipt_is_checked_again() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = working();
    pass(&svc, &remote)?;
    later(&svc, MIRROR_RECEIPT_TTL_SECS + 1)?;
    assert_eq!(pass(&svc, &remote)?, [true]);
    Ok(())
}

#[test]
fn a_lost_connection_to_anvil_is_settled_by_reading_the_real_remote() -> Result<()> {
    for lands in [true, false] {
        let forge = Forge::new()?;
        let head = forge.commit()?;
        let (bare, mirror) = (forge.bare(), forge.mirror());
        let (api, anvil) = answer_once(move || {
            let pushed = lands.then(|| test_git(&bare, &["push", "-q", &mirror, "staging"]));
            assert!(pushed.is_none_or(|p| p.is_ok()));
            None
        })?;
        let svc = forge.service(&forge.mirror(), |r| r.api_url = Some(api))?;
        assert_eq!(pass(&svc, &Anvil)?, [lands]);
        let request = anvil.join().map_err(|_| anyhow!("the stand-in for Anvil failed"))??;
        assert!(request.contains("\"leak_check\":true"), "{request}");
        assert_eq!(kinds(&svc)?, [STARTED, if lands { PUSHED } else { FAILED }]);
        let last = log(&svc)?.pop().and_then(|(_, data)| data.get("sha").cloned());
        assert_eq!(last, Some(json!(head)));
    }
    Ok(())
}

#[test]
fn a_push_may_take_longer_than_other_calls_to_anvil() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let silent = TcpListener::bind("127.0.0.1:0")?;
    let mut other = RepoConfig {
        api_url: Some(format!("http://{}", silent.local_addr()?)),
        ..repo(route())?
    };
    other.remote.host_timeout_secs = 5;
    let answer = json!({ "sha": head }).to_string();
    let (api, anvil) = answer_once(move || {
        let ordinary = crate::host::anvil_host(&other).and_then(|a| a.request("GET", "/health", None));
        assert!(
            may_have_arrived(&ordinary.err()?),
            "the ordinary call did not run out of time"
        );
        Some(answer)
    })?;
    let svc = forge.service(REMOTE, |r| {
        r.api_url = Some(api);
        r.remote.host_timeout_secs = 5;
    })?;
    assert_eq!(pass(&svc, &Anvil)?, [true]);
    anvil.join().map_err(|_| anyhow!("the stand-in for Anvil failed"))??;
    assert_eq!(kinds(&svc)?, [STARTED, PUSHED]);
    let (_, receipt) = log(&svc)?.pop().ok_or_else(|| anyhow!("no receipt"))?;
    assert_eq!(
        receipt.get("leak_check"),
        Some(&json!(true)),
        "the push was not confirmed by its answer"
    );
    Ok(())
}

#[test]
fn reading_a_mirror_names_no_remote_and_leaves_no_process_behind() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let bare = forge.bare().display().to_string();
    let read = |remote: &str, limit| remote_tip(&bare, remote, "staging", limit);
    let long = Duration::from_secs(9);
    assert_eq!(read(&forge.mirror(), long)?, None);
    let no_copy = remote_tip("https://127.0.0.1:1/x.git", &forge.mirror(), "staging", long);
    assert_eq!(no_copy?, None, "a mirror can be read without a local copy");
    let err = read("file:///nowhere/hunter2.git", long).err();
    let shown = format!("{:#}", err.ok_or_else(|| anyhow!("a missing mirror was read"))?);
    assert!(!shown.contains("hunter2"), "{shown}");
    let command = format!("ext::sh -c touch% {}", forge.dir.join("ran").display());
    assert!(read(&command, long).is_err());
    assert!(!forge.dir.join("ran").exists(), "a remote ran a command");

    let silent = TcpListener::bind("127.0.0.1:0")?;
    let remote = format!("http://{}/o/r.git", silent.local_addr()?);
    let reader = std::thread::spawn(move || remote_tip(&bare, &remote, "staging", Duration::from_secs(1)));
    let (stream, _) = silent.accept()?;
    assert!(reader.join().map_err(|_| anyhow!("the reader failed"))?.is_err());
    stream.set_read_timeout(Some(long))?;
    let mut rest = Vec::new();
    let closed = (&stream).read_to_end(&mut rest);
    assert!(closed.is_ok(), "git still holds its connection");
    Ok(())
}

mod asks;
