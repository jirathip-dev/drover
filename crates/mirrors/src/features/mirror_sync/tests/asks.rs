use super::*;
use crate::model::events::MIRROR_ASK_KIND;
use crate::model::AskRecord;

const HOUR: i64 = 3600;
const LEAK: &str = "anvil HTTP 400 on POST /repos/demo/mirror: {\"error\":\"mirror push refused — potential secret leak detected: private-key in refs/heads/staging:tests/key.pem\"}";

fn refusing(why: &'static str) -> Fake {
    Fake::new(move |_| bail!("{why}"))
}

fn asks(svc: &TestService) -> Result<Vec<AskRecord>> {
    let asks = svc.with_store(|s| s.list_asks(Some("demo"), false))?;
    assert!(asks.iter().all(|a| a.kind == MIRROR_ASK_KIND && a.issue.is_none()));
    Ok(asks)
}

fn states(svc: &TestService) -> Result<Vec<String>> {
    Ok(asks(svc)?.into_iter().map(|a| a.status).collect())
}

fn failing_since(svc: &TestService) -> Result<String> {
    let failures = svc.with_store(|s| s.mirror_failures("demo", REMOTE, "staging"))?;
    let first = failures.first().ok_or_else(|| anyhow!("no failure"))?;
    Ok(crate::host::format_utc_timestamp(first.at))
}

fn failing_for_hours(svc: &TestService, remote: &dyn Remote) -> Result<()> {
    for _ in 0..3 {
        pass(svc, remote)?;
        later(svc, HOUR)?;
    }
    pass(svc, remote).map(drop)
}

#[test]
fn a_mirror_that_keeps_failing_gets_one_ask_that_ends_with_the_next_push() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let down = refusing("anvil HTTP 500: git push -- x failed: no route to host");
    for streak in 1..=2 {
        for _ in 0..2 {
            pass(&svc, &down)?;
            later(&svc, HOUR)?;
        }
        assert_eq!(asks(&svc)?.len(), streak - 1);
        pass(&svc, &down)?;
        let since = failing_since(&svc)?;
        assert_eq!(asks(&svc)?.len(), streak);
        failing_for_hours(&svc, &down)?;
        let all = asks(&svc)?;
        assert_eq!(all.len(), streak);
        let ask = all.last().ok_or_else(|| anyhow!("no ask"))?;
        assert_eq!(ask.status, "open");
        for part in [
            "`staging`",
            "git.example.com",
            &since,
            "(3 failed pushes)",
            "Last reason: Anvil or the mirror could not be reached.",
            "--repo demo",
        ] {
            assert!(ask.question.contains(part), "no `{part}` in {}", ask.question);
        }
        assert!(!ask.question.contains("hunter2"), "{}", ask.question);
        assert_eq!(pass(&svc, &working())?, [true]);
        assert!(states(&svc)?.iter().all(|s| s == "answered"));
        forge.commit()?;
    }
    Ok(())
}

#[test]
fn an_answered_ask_does_not_come_back_while_the_same_failure_lasts() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let down = refusing("no route");
    failing_for_hours(&svc, &down)?;
    let ask = asks(&svc)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    svc.answer_ask(&ask.id, "1", "owner")?;
    failing_for_hours(&svc, &down)?;
    assert_eq!(states(&svc)?, ["answered"]);
    Ok(())
}

#[test]
fn a_short_outage_asks_nothing_however_often_it_is_tried() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let down = refusing("no route");
    for _ in 0..8 {
        pass(&svc, &down)?;
    }
    later(&svc, HOUR - 60)?;
    pass(&svc, &down)?;
    assert_eq!(asks(&svc)?.len(), 0);
    pass(&svc, &working())?;

    forge.commit()?;
    for _ in 0..2 {
        pass(&svc, &down)?;
        later(&svc, 5 * HOUR)?;
    }
    assert_eq!(asks(&svc)?.len(), 0, "two failures are not enough");
    Ok(())
}

#[test]
fn a_leak_refusal_asks_at_once_and_waits_for_a_new_commit_or_the_owner() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let leak = refusing(LEAK);
    assert_eq!(pass(&svc, &leak)?, [false]);
    let ask = asks(&svc)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    for part in [
        "The mirror of `staging` in demo to git.example.com",
        &format!("commit {head} of `staging`"),
        "on the machine that runs Anvil",
        "`anvil mirror demo https://git.example.com/acme/demo.git --branch staging`",
        "it pushes the branch to the mirror if the scan finds nothing",
    ] {
        assert!(ask.question.contains(part), "no `{part}` in {}", ask.question);
    }
    for part in ["private-key", "key.pem", "HTTP", "hunter2"] {
        assert!(!ask.question.contains(part), "`{part}` in {}", ask.question);
    }
    later(&svc, 9 * HOUR)?;
    assert_eq!(pass(&svc, &leak)?, NOTHING);
    assert_eq!(leak.pushed(), std::slice::from_ref(&head));
    sync_with(&svc, &leak, None, "cli")?;
    assert_eq!(leak.pushed(), [head], "the owner can try the same commit");
    let next = forge.commit()?;
    assert_eq!(pass(&svc, &leak)?, [false]);
    assert_eq!(leak.pushed(), [next]);
    assert_eq!(states(&svc)?, ["open"]);
    forge.commit()?;
    assert_eq!(pass(&svc, &working())?, [true]);
    assert_eq!(states(&svc)?, ["answered"]);
    Ok(())
}

#[test]
fn a_leak_refusal_during_an_outage_gets_its_own_ask_also_after_the_first_was_answered() -> Result<()> {
    for answered in [false, true] {
        let forge = Forge::new()?;
        forge.commit()?;
        let svc = forge.service(REMOTE, |_| {})?;
        let down = refusing("no route");
        failing_for_hours(&svc, &down)?;
        let first = asks(&svc)?.pop().ok_or_else(|| anyhow!("no ask"))?;
        if answered {
            svc.answer_ask(&first.id, "1", "owner")?;
        }
        let head = forge.commit()?;
        assert_eq!(pass(&svc, &refusing(LEAK))?, [false]);
        let all = asks(&svc)?;
        let open: Vec<_> = all.iter().filter(|a| a.status == "open").collect();
        assert_eq!((all.len(), open.len()), (2, 1), "answered: {answered}");
        for part in [&format!("commit {head} of `staging`"), "`anvil mirror demo "] {
            assert!(open[0].question.contains(part), "no `{part}` in {}", open[0].question);
        }
        assert_ne!(open[0].id, first.id);
        svc.answer_ask(&open[0].id, "1", "owner")?;
        forge.commit()?;
        failing_for_hours(&svc, &down)?;
        assert_eq!(states(&svc)?, ["answered", "answered"], "answered: {answered}");
    }
    Ok(())
}

#[test]
fn pushes_that_nobody_can_confirm_ask_nothing() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let remote = Fake::silent();
    remote.has(Err(()));
    failing_for_hours(&svc, &remote)?;
    assert_eq!(asks(&svc)?.len(), 0);
    remote.has(Ok(None));
    failing_for_hours(&svc, &remote)?;
    assert_eq!(states(&svc)?, ["open"], "the mirror was read and lacks the commit");
    Ok(())
}

#[test]
fn an_answer_that_git_timed_out_is_a_failure_and_asks() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let down = refusing("anvil HTTP 400: ssh: connect to host git.example.com port 22: Operation timed out");
    failing_for_hours(&svc, &down)?;
    assert_eq!(unconfirmed(&svc)?, [false; 4]);
    assert_eq!(states(&svc)?, ["open"]);
    Ok(())
}

#[test]
fn a_login_in_an_odd_form_appears_nowhere() -> Result<()> {
    const TEXT: &str = "anvil HTTP 400: git push -- https://bot:hun'ter2@git.example.com/acme/demo.git/info/refs?service=x&token=hun\"ter3 bot:hun'ter2@git.example.com failed: rejected";
    let forge = Forge::new()?;
    forge.commit()?;
    let remote = "https://bot:hun'ter2@git.example.com/acme/demo.git?token=hun\"ter3";
    let svc = forge.service(remote, |_| {})?;
    failing_for_hours(&svc, &refusing(TEXT))?;
    let results = sync_with(&svc, &refusing(TEXT), None, "cli")?;
    let cfg = svc.read_cfg()?;
    let seen = svc.with_store(|s| {
        let health = mirror_health(s, "demo", cfg.repo("demo")?)?;
        Ok(format!("{health:?} {:?}", s.recent_events(None, 99)?))
    })?;
    let shown = format!("{results:?} {:?} {seen}", asks(&svc)?);
    assert_eq!(states(&svc)?, ["open"]);
    for part in ["ter2", "ter3", "bot", "token", "rejected"] {
        assert!(!shown.contains(part), "`{part}` in {shown}");
    }
    assert!(shown.contains("the push failed for another reason"), "{shown}");
    Ok(())
}

#[test]
fn a_push_that_nobody_can_confirm_does_not_make_an_outage_longer() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    let silent = Fake::silent();
    silent.has(Err(()));
    pass(&svc, &silent)?;
    later(&svc, HOUR + 300)?;
    let down = refusing("no route");
    for _ in 0..3 {
        pass(&svc, &down)?;
    }
    assert_eq!(unconfirmed(&svc)?, [true, false, false, false]);
    assert_eq!(asks(&svc)?.len(), 0, "the confirmed failures just began");
    later(&svc, HOUR)?;
    pass(&svc, &down)?;
    let ask = asks(&svc)?.pop().ok_or_else(|| anyhow!("no ask"))?;
    assert!(ask.question.contains("(4 failed pushes)"), "{}", ask.question);
    Ok(())
}

#[test]
fn a_refused_commit_stays_refused_after_another_kind_of_failure() -> Result<()> {
    let forge = Forge::new()?;
    let head = forge.commit()?;
    let svc = forge.service(REMOTE, |_| {})?;
    assert_eq!(pass(&svc, &refusing(LEAK))?, [false]);
    sync_with(&svc, &refusing("no route"), None, "cli")?;
    let remote = working();
    assert_eq!(pass(&svc, &remote)?, NOTHING);
    let silent = Fake::silent();
    sync_with(&svc, &silent, None, "cli")?;
    later(&svc, MAY_RUN_SECS)?;
    assert_eq!(pass(&svc, &remote)?, NOTHING);
    assert_eq!(remote.pushed(), Vec::<String>::new());
    remote.has(Ok(Some(&head)));
    assert_eq!(pass(&svc, &remote)?, [true]);
    assert_eq!(states(&svc)?, ["answered"], "the retry of the owner landed late");

    let next = forge.commit()?;
    assert_eq!(pass(&svc, &refusing(LEAK))?, [false]);
    assert_eq!(pass(&svc, &remote)?, NOTHING);
    let last = forge.commit()?;
    assert_eq!(pass(&svc, &remote)?, [true], "{next} is refused, not {last}");
    assert_eq!(remote.pushed(), [last]);
    Ok(())
}

struct Split {
    refuse: &'static [&'static str],
}

impl Remote for Split {
    fn push(&self, _: &RepoConfig, push: &MirrorPush<'_>) -> Result<String> {
        let line = format!("{} {}", push.branch, push.remote);
        if self.refuse.iter().any(|part| line.contains(part)) {
            bail!("{LEAK}");
        }
        Ok(push.sha.to_string())
    }

    fn tip(&self, _: &RepoConfig, _: &str, _: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

#[test]
fn branches_and_remotes_are_asked_about_one_by_one_and_two_addresses_of_one_place_together() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    test_git(&forge.dir.join("work"), &["push", "-q", "../bare.git", "staging:main"])?;
    let https = "https://other.example.com/o/r.git";
    let ssh = "git@other.example.com:o/r.git";
    let svc = forge.service(REMOTE, |r| {
        let entry = |remote: &str| serde_json::from_value(json!({ "remote_url": remote, "branch": "*" })).ok();
        r.mirror = [REMOTE, https, ssh].into_iter().filter_map(entry).collect();
    })?;
    let open_after = |refuse| -> Result<Vec<String>> {
        sync_with(&svc, &Split { refuse }, None, "cli")?;
        let open = asks(&svc)?.into_iter().filter(|a| a.status == "open");
        Ok(open
            .filter_map(|a| a.question.lines().next().map(ToString::to_string))
            .collect())
    };
    let about =
        |branch: &str, host: &str| format!("The mirror of `{branch}` in demo to {host} is refused by the leak scan");
    let main = about("main", "git.example.com");
    let others = ["staging", "main"].map(|branch| about(branch, "other.example.com"));
    let [other_staging, other_main] = others;
    assert_eq!(
        open_after(&["main ", "other"])?,
        [main, other_staging.clone(), other_main.clone()]
    );
    assert_eq!(open_after(&["other"])?, [other_staging.clone(), other_main.clone()]);
    assert_eq!(
        open_after(&["git@other"])?,
        [other_staging, other_main],
        "one address still fails"
    );
    assert_eq!(open_after(&[])?, Vec::<String>::new());
    Ok(())
}

const HTTPS: &str = "https://other.example.com/o/r.git";
const SSH: &str = "git@other.example.com:o/r.git";

fn at(addresses: &[&str]) -> impl Fn(&mut RepoConfig) {
    let entry = |remote: &&str| serde_json::from_value(json!({ "remote_url": remote, "branch": "staging" })).ok();
    let mirror: Vec<MirrorConfig> = addresses.iter().filter_map(entry).collect();
    move |r| r.mirror.clone_from(&mirror)
}

#[test]
fn failures_that_overlap_on_two_addresses_of_one_place_are_one_ask() -> Result<()> {
    for acknowledged in [false, true] {
        let forge = Forge::new()?;
        let svc = forge.service(REMOTE, at(&[HTTPS, SSH]))?;
        let push = |refuse| -> Result<Vec<String>> {
            forge.commit()?;
            sync_with(&svc, &Split { refuse }, None, "daemon")?;
            states(&svc)
        };
        assert_eq!(push(&["https://other"])?, ["open"]);
        let during = if acknowledged { "answered" } else { "open" };
        if acknowledged {
            let ask = asks(&svc)?.pop().ok_or_else(|| anyhow!("no ask"))?;
            svc.answer_ask(&ask.id, "1", "owner")?;
        }
        for refuse in [&["other"][..], &["git@other"], &["other"], &["https://other"]] {
            assert_eq!(push(refuse)?, [during], "{refuse:?}");
        }
        assert_eq!(push(&[])?, ["answered"]);
        assert_eq!(push(&["git@other"])?, ["answered", "open"], "a new failure asks again");
    }
    Ok(())
}

#[test]
fn a_place_that_fails_at_its_new_address_too_is_not_asked_about_again() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, at(&[HTTPS]))?;
    let refuse = |refuse| -> Result<Vec<String>> {
        sync_with(&svc, &Split { refuse }, None, "daemon")?;
        states(&svc)
    };
    assert_eq!(refuse(&["other"])?, ["open"]);
    let mut moved = Config::clone(&*svc.read_cfg()?);
    moved.repo.values_mut().for_each(at(&[SSH]));
    svc.replace_config(moved)?;
    assert_eq!(refuse(&["other"])?, ["open"]);
    forge.commit()?;
    assert_eq!(refuse(&[])?, ["answered"]);
    forge.commit()?;
    assert_eq!(refuse(&["other"])?, ["answered", "open"]);
    Ok(())
}

#[test]
fn an_outage_that_ends_while_another_address_fails_closes_its_ask_before_the_next_opens() -> Result<()> {
    let forge = Forge::new()?;
    let svc = forge.service(REMOTE, at(&[HTTPS, SSH]))?;
    let push = |refuse| -> Result<Vec<String>> {
        forge.commit()?;
        sync_with(&svc, &Split { refuse }, None, "daemon")?;
        states(&svc)
    };
    assert_eq!(push(&["https://other"])?, ["open"]);
    assert_eq!(
        push(&["git@other"])?,
        ["answered", "open"],
        "recovery and failure in one pass"
    );
    assert_eq!(push(&[])?, ["answered", "answered"]);
    Ok(())
}

#[test]
fn an_ask_is_opened_only_from_what_is_recorded_when_it_opens() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, at(&[HTTPS, SSH]))?;
    let record = |kind: &str, remote: &str| {
        let data = json!({ "remote_url": remote, "branch": "staging", "sha": "a", "error": LEAK });
        svc.append_event("demo", None, kind, "daemon", &data)
    };
    let cfg = svc.read_cfg()?;
    let open = || ask::open_new(&svc, "demo", cfg.repo("demo")?);
    record(FAILED, HTTPS)?;
    assert_eq!(open()?.map(|asks| asks.len()), Some(1));
    record(PUSHED, HTTPS)?;
    record(FAILED, SSH)?;
    assert!(open()?.is_none(), "the ask of the first outage is still open");
    assert_eq!(states(&svc)?, ["open"]);
    record(PUSHED, SSH)?;
    settle_asks(&svc, "demo", cfg.repo("demo")?)?;
    assert_eq!(states(&svc)?, ["answered"]);
    assert_eq!(open()?.map(|asks| asks.len()), Some(0), "the mirror works again");
    Ok(())
}

#[test]
fn a_new_address_that_fails_later_than_the_ask_was_closed_asks_again() -> Result<()> {
    let forge = Forge::new()?;
    forge.commit()?;
    let svc = forge.service(REMOTE, at(&[HTTPS]))?;
    let down = Split { refuse: &["other"] };
    sync_with(&svc, &down, None, "daemon")?;
    let mut moved = Config::clone(&*svc.read_cfg()?);
    moved.repo.values_mut().for_each(at(&[SSH]));
    svc.replace_config(moved)?;
    settle_asks(&svc, "demo", svc.read_cfg()?.repo("demo")?)?;
    assert_eq!(states(&svc)?, ["answered"], "nothing failed at the new address");
    sync_with(&svc, &down, None, "daemon")?;
    assert_eq!(states(&svc)?, ["answered", "open"]);
    Ok(())
}
