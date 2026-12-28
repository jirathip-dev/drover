use super::check::{run, Pr};
use super::lab::{drover_exe, GitLab, ShellRunner};
use super::measure::Runner;
use super::recipe::{parse, repo_recipe_path, Metric};
use super::store;
use crate::db::Store;
use crate::process::{running::Unsettled, Stopped};
use crate::ratchet::check::Lab;
use crate::test_support::FakeLab;
use anyhow::{ensure, Context, Result};
use drover_base::scratch::ScratchDir;
use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const NETWORK: &str = "[network]\ncapture = \"true\"\nslow_ms = 500\n";

fn metric(name: &str, measure: &str) -> String {
    format!("[[metric]]\nname = \"{name}\"\nunit = \"n\"\nbetter = \"lower\"\nmeasure = \"{measure}\"\nruns = 1\n\n")
}

fn stopped_while_measuring(lab: &mut (dyn Lab + 'static)) -> Result<()> {
    let store = Store::open_memory()?;
    store::record_job_issue(&store, "demo", "speed-app", 5, None, "t")?;
    let pr = Pr {
        repo: "demo",
        issue: 5,
        head_sha: "h1",
        body: "",
    };
    let err = run(&store, &pr, Some(lab), "t").err().context("the part went on")?;
    ensure!(err.is::<Stopped>(), "{err:#}");
    Ok(())
}

#[test]
fn a_stop_ends_the_part_at_the_running_measurement() -> Result<()> {
    let metrics = [metric("first", "true"), metric("second", "true"), NETWORK.into()].concat();
    for (recipe, ran) in [(metrics.as_str(), "first"), (NETWORK, "speed-app[network]")] {
        let mut lab = FakeLab {
            recipes: [("speed-app".to_string(), recipe.to_string())].into(),
            values: [].into(),
            changed: Vec::new(),
            measured: Vec::new(),
            broken: vec!["stopped"],
            network_ab: None,
            law_change: None,
        };
        stopped_while_measuring(&mut lab)?;
        assert_eq!(lab.measured, [ran]);
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "user.name=Test", "-c", "user.email=test@example.com"]);
    ensure!(cmd.args(args).current_dir(dir).status()?.success(), "git {args:?}");
    Ok(())
}

fn commit_all(head: &Path) -> Result<()> {
    git(head, &["init", "-q"])?;
    git(head, &["add", "."])?;
    git(head, &["commit", "-qm", "init"])?;
    git(head, &["update-ref", "refs/remotes/origin/staging", "HEAD"])
}

#[test]
fn no_command_or_built_in_scanner_starts_after_a_stop() -> Result<()> {
    let dir = ScratchDir::new("ratchet-stop")?;
    let (head, log) = (dir.join("head"), dir.join("log"));
    let say = |what: &str| format!("echo {what} >>{}", log.display());
    let recipe = [
        metric("first", &format!("{}; exec tail -f /dev/null", say("first"))),
        metric("scanned", "{drover} ratchet bugs --mutants"),
        metric("last", &format!("{}; echo 1", say("last"))),
        NETWORK.replace("true", &say("network")),
    ];
    let file = head.join(repo_recipe_path("speed-app"));
    std::fs::create_dir_all(file.parent().context("no recipe folder")?)?;
    std::fs::write(file, recipe.concat())?;
    commit_all(&head)?;

    let started = log.clone();
    let mut lab = GitLab::new(&head, "staging", 1, 1);
    lab.stop_when(Rc::new(move || started.exists()));
    stopped_while_measuring(&mut lab)?;
    assert_eq!(std::fs::read_to_string(&log)?, "first\n");
    Ok(())
}

#[test]
fn a_built_in_scanner_looks_at_the_stop_first() -> Result<()> {
    let dir = ScratchDir::new("ratchet-stop-scan")?;
    let scan = format!("{} ratchet bugs --mutants", drover_exe());
    let mut runner = ShellRunner::default();
    assert_eq!(runner.run(&dir, &scan, 5)?, "0\n");
    runner.stop = Some(Rc::new(|| true));
    let err = runner.run(&dir, &scan, 5).err().context("the scanner ran")?;
    assert!(err.is::<Stopped>(), "{err:#}");
    Ok(())
}

fn blocked_scan(dir: &Path) -> Result<(Arc<AtomicBool>, JoinHandle<std::io::Result<File>>)> {
    let survivors = dir.join(super::bugs::rust_mutants_baseline());
    std::fs::create_dir_all(survivors.parent().context("no baseline folder")?)?;
    ensure!(
        Command::new("mkfifo").arg(&survivors).status()?.success(),
        "mkfifo failed"
    );
    let reading = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&reading);
    let writer = std::thread::spawn(move || {
        let held = File::options().write(true).open(survivors);
        seen.store(true, Ordering::Release);
        held
    });
    Ok((reading, writer))
}

#[test]
fn a_stop_or_the_budget_ends_the_wait_for_a_built_in_scanner_that_is_already_reading() -> Result<()> {
    let scan = format!("{} ratchet bugs --root . --mutants", drover_exe());
    for stopped in [true, false] {
        let dir = ScratchDir::new("ratchet-blocked-scan")?;
        let (reading, writer) = blocked_scan(&dir)?;
        let begun = Arc::clone(&reading);
        let mut runner = ShellRunner::default();
        runner.stop = Some(Rc::new(move || stopped && reading.load(Ordering::Acquire)));
        let ran = runner.run(&dir, &scan, if stopped { 60 } else { 1 });
        let err = ran.err().context("the worker waited for the scan")?;
        assert!(begun.load(Ordering::Acquire), "ended before the scan: {err:#}");
        assert_eq!(err.is::<Stopped>(), stopped, "{err:#}");
        let late = err.to_string().ends_with("ran past its budget of 1s");
        assert_eq!(late, !stopped, "{err:#}");
        drop(writer.join().ok().context("the writer panicked")??);
    }
    Ok(())
}

struct SlowCheckout {
    dir: ScratchDir,
    metric: Metric,
}

impl SlowCheckout {
    fn new(tag: &str) -> Result<Self> {
        let dir = ScratchDir::new(tag)?;
        let head = dir.join("head");
        std::fs::create_dir_all(&head)?;
        std::fs::write(head.join("n.txt"), "7\n")?;
        std::fs::write(head.join(".gitattributes"), "n.txt filter=slow\n")?;
        commit_all(&head)?;
        let recipe = parse(&metric("n", "cat n.txt"), "speed-app")?;
        let metric = recipe.metrics.into_iter().next().context("no metric")?;
        Ok(Self { dir, metric })
    }

    fn wait_in(&self, part: &str) -> Result<()> {
        let at = |name: &str| self.dir.join(name).display().to_string();
        let wait = format!("echo >{}; sleep 3; echo >{}", at("started"), at("finished"));
        let hook = self.dir.join("head/.git/hooks/post-checkout");
        let (filter, script) = match part {
            "filter" => (format!("{wait}; cat"), "exit 0"),
            "hook" => ("cat".into(), wait.as_str()),
            _ => ("cat".into(), "exit 0"),
        };
        git(&self.dir.join("head"), &["config", "filter.slow.smudge", &filter])?;
        std::fs::create_dir_all(hook.parent().context("no hooks folder")?)?;
        std::fs::write(&hook, format!("#!/bin/sh\n{script}\n"))?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn lab(&self) -> GitLab {
        GitLab::new(&self.dir.join("head"), "staging", 1, 1)
    }

    fn measures(&self) -> Result<()> {
        self.wait_in("nothing")?;
        ensure!(self.lab().ab(&self.metric)? == (vec![7.0], vec![7.0]), "other values");
        Ok(())
    }
}

#[test]
fn a_stop_ends_a_base_checkout_and_the_next_one_works() -> Result<()> {
    for part in ["filter", "hook"] {
        for exists in [false, true] {
            let slow = SlowCheckout::new(&format!("ratchet-stop-{part}-{exists}"))?;
            if exists {
                slow.measures()?;
                std::fs::remove_file(slow.dir.join("head-ratchet-base/n.txt"))?;
            }
            slow.wait_in(part)?;
            let started = slow.dir.join("started");
            let mut lab = slow.lab();
            lab.stop_when(Rc::new(move || started.exists()));
            let err = lab.ab(&slow.metric).err().context("the checkout went on")?;
            assert!(err.is::<Stopped>(), "{part}, exists {exists}: {err:#}");
            assert!(
                !slow.dir.join("finished").exists(),
                "{part}, exists {exists}: not cut off"
            );
            slow.measures()
                .with_context(|| format!("after {part}, exists {exists}"))?;
        }
    }
    Ok(())
}

#[test]
fn a_base_checkout_ends_with_the_time_of_the_part() -> Result<()> {
    let slow = SlowCheckout::new("ratchet-late-checkout")?;
    slow.wait_in("hook")?;
    let mut lab = slow.lab();
    lab.finish_by(Instant::now() + Duration::from_secs(1));
    let err = lab.ab(&slow.metric).err().context("the checkout went on")?;
    let said = format!("{err:#}");
    assert!(said.contains("ran out of time (`ratchet_check_max_minutes`"), "{said}");
    assert!(!slow.dir.join("finished").exists(), "not cut off");
    Ok(())
}

#[test]
fn a_measurement_of_a_batch_gets_time_to_clean_up_when_its_budget_ends() -> Result<()> {
    let dir = ScratchDir::new("ratchet-batch-grace")?;
    let measure = "trap 'sleep 0.5; touch cleaned; exit 1' TERM; while :; do sleep 0.1; done";
    let ran = ShellRunner::default().run(&dir, measure, 1);
    let err = ran.err().context("it had no budget")?;
    assert!(err.to_string().ends_with("ran past its budget of 1s"), "{err:#}");
    assert!(dir.join("cleaned").exists());
    Ok(())
}

#[test]
fn a_checkout_that_is_not_settled_is_no_failed_measurement() -> Result<()> {
    let dir = ScratchDir::new("ratchet-unsettled")?;
    let head = dir.join("head");
    let file = head.join(repo_recipe_path("speed-app"));
    std::fs::create_dir_all(file.parent().context("no recipe folder")?)?;
    std::fs::write(file, metric("first", "echo 1"))?;
    commit_all(&head)?;
    let record = head.join(".git/drover-checks/2-0-gone/record");
    std::fs::create_dir_all(record)?;
    let store = Store::open_memory()?;
    store::record_job_issue(&store, "demo", "speed-app", 5, None, "t")?;
    let pr = Pr {
        repo: "demo",
        issue: 5,
        head_sha: "h1",
        body: "",
    };
    let mut lab = GitLab::new(&head, "staging", 1, 1);
    let err = run(&store, &pr, Some(&mut lab), "t").err();
    assert!(err.is_some_and(|err| err.is::<Unsettled>()));
    Ok(())
}
