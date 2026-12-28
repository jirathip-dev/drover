use super::{adopt, Need, Offers, Pick, RUNNER_WAIT, WORKER_WAIT};
use crate::config::runners::{RunnerConfig, RunnerName};
use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::model::{IssueStage, QueueEntry, RunnerSkip, SlotNeed};
use crate::scratch::ScratchDir;
use anyhow::{Error, Result};
use drover_store::test_support::queue_entry;
use std::os::unix::fs::PermissionsExt;

const LOCAL: RunnerName = RunnerName::Local;
const RUNNERS: RunnerName = RunnerName::Runners;

struct Desk {
    dir: ScratchDir,
    own: RunnerName,
    cfg: Config,
    entry: QueueEntry,
    now: i64,
}

impl Desk {
    fn new(tag: &str) -> Result<Self> {
        let dir = ScratchDir::new(tag)?;
        let bin = dir.join("adapter");
        let asked = dir.join("asked");
        let script = format!(
            "#!/bin/sh\necho x >>'{}'\necho saved here >&2\nexit 75\n",
            asked.display()
        );
        std::fs::write(&bin, script)?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
        let own = RunnerName::try_from("foo".to_string()).map_err(Error::msg)?;
        let mut cfg = Config::default();
        for name in [own, RUNNERS] {
            let settings = RunnerConfig {
                enabled: true,
                repos: vec!["demo".into()],
                bin: Some(bin.clone()),
                ..RunnerConfig::default()
            };
            cfg.check_runner.insert(name, settings);
        }
        Ok(Self {
            dir,
            own,
            cfg,
            entry: queue_entry("demo", 1, 1, IssueStage::Checking),
            now: Store::now_ts(),
        })
    }

    fn offers(&self, list: &[RunnerName], running: &[RunnerName]) -> Offers {
        Offers::new(&self.cfg, "demo", &repo(list), running)
    }

    fn pick(&mut self, list: &[RunnerName], running: &[RunnerName], head: &str, heavy_full: bool) -> String {
        let need = Need {
            heavy_full,
            ..need(head)
        };
        let offers = self.offers(list, running);
        match offers.pick(&mut self.entry, &need, (&repo(list), &self.dir), self.now) {
            Pick::Run(runner) => runner.name.as_str().into(),
            Pick::HeavyFull => "heavy full".into(),
            Pick::Busy => "busy".into(),
            Pick::Nowhere(why) => why,
        }
    }

    fn waits(&self, list: &[RunnerName], running: &[RunnerName]) -> (Option<RunnerName>, String) {
        let offers = self.offers(list, running);
        let slot = SlotNeed {
            finishing: false,
            ..SlotNeed::local("h")
        };
        let reason = offers.wait_reason(&self.entry, &need("h"), self.now);
        (offers.waits_at(&self.entry, &slot, self.now), reason)
    }

    fn all_busy(&self, list: &[RunnerName], running: &[RunnerName], plain_gate: bool) -> bool {
        let need = Need {
            plain_gate,
            ..need("h")
        };
        self.offers(list, running).all_busy(&self.entry, &need, self.now)
    }

    fn asked(&self) -> usize {
        std::fs::read_to_string(self.dir.join("asked")).map_or(0, |log| log.lines().count())
    }
}

fn need(head: &str) -> Need<'_> {
    Need {
        head,
        plain_gate: true,
        finishing: false,
        heavy_full: false,
    }
}

fn repo(list: &[RunnerName]) -> RepoConfig {
    RepoConfig {
        check_runners: list.to_vec(),
        ..RepoConfig::default()
    }
}

#[test]
fn a_commit_kept_here_goes_to_no_other_machine_also_while_it_waits() -> Result<()> {
    let mut d = Desk::new("kept-here")?;
    let list = [d.own, RUNNERS, LOCAL];
    assert_eq!(d.pick(&list, &[LOCAL], "h", false), "busy", "never the free `runners`");
    assert_eq!(d.waits(&list, &[LOCAL]), (Some(LOCAL), WORKER_WAIT.into()));
    assert_eq!(d.waits(&list, &[]).0, None);
    assert_eq!(d.pick(&list, &[LOCAL], "h", false), "busy");
    assert_eq!(d.pick(&list, &[], "h", true), "heavy full");
    assert_eq!(d.pick(&list, &[], "h", false), "local");
    assert_eq!(d.asked(), 1);
    assert_eq!(d.pick(&list, &[], "h2", false), "local");
    assert_eq!(d.asked(), 2, "a new commit is asked about again");
    let runners_first = [RUNNERS, d.own, LOCAL];
    assert_eq!(d.pick(&runners_first, &[RUNNERS], "h", false), "local");
    assert_eq!(
        d.pick(&runners_first, &[LOCAL], "h", false),
        "busy",
        "`runners` is free again"
    );
    Ok(())
}

#[test]
fn a_commit_kept_here_is_free_to_go_once_that_choice_no_longer_counts() -> Result<()> {
    let mut d = Desk::new("kept-no-more")?;
    let own = d.own;
    let kept = [own, RUNNERS, LOCAL];
    for (list, on, goes) in [
        (vec![own], true, "foo"),
        (vec![own, RUNNERS], true, "foo"),
        (vec![RUNNERS, LOCAL], true, "runners"),
        (kept.to_vec(), false, "runners"),
    ] {
        assert_eq!(d.pick(&kept, &[LOCAL], "h", false), "busy");
        d.cfg.check_runner.entry(own).or_default().enabled = on;
        let all = [own, RUNNERS, LOCAL];
        let (at, reason) = d.waits(&list, &all);
        assert_eq!(at.map(|r| r.as_str().to_string()).as_deref(), Some(goes), "{list:?}");
        assert!(reason.starts_with(RUNNER_WAIT), "{reason}");
        assert_eq!(d.pick(&list, &[], "h", false), goes, "{list:?}");
        assert!(d.entry.workflow.runner_skips.is_empty(), "{list:?}");
        d.cfg.check_runner.entry(own).or_default().enabled = true;
    }
    Ok(())
}

#[test]
fn a_noisy_adapter_gives_its_last_line_as_the_reason_or_none() -> Result<()> {
    let mut d = Desk::new("noisy")?;
    let noise = "head -c 4000000 /dev/zero | tr '\\0' x";
    for (head, last, why) in [
        ("h", "echo; echo saved here", "saved here"),
        ("h2", ":", "it belongs on this host"),
    ] {
        let script = format!("#!/bin/sh\n{noise}\n{{ {noise}; {last}; }} >&2\nexit 75\n");
        std::fs::write(d.dir.join("adapter"), script)?;
        assert_eq!(d.pick(&[d.own, LOCAL], &[], head, false), "local");
        let skips = d.entry.workflow.runner_skips.iter();
        assert_eq!(skips.map(|s| s.why.as_str()).collect::<Vec<_>>(), [why]);
    }
    Ok(())
}

#[test]
fn a_runner_that_failed_stays_left_out_without_a_local_runner() -> Result<()> {
    let mut d = Desk::new("failed-there")?;
    let failed = RunnerSkip::new(d.own, "h", d.now.saturating_add(9), "no VM".into());
    failed.note(&mut d.entry.workflow.runner_skips, d.now);
    let nowhere = d.pick(&[d.own], &[], "h", false);
    assert_eq!(nowhere, "no check runner can take this PR: foo: no VM");
    assert_eq!(d.pick(&[d.own, RUNNERS], &[], "h", false), "runners");
    assert_eq!(d.asked(), 0);
    Ok(())
}

#[test]
fn only_a_runner_that_may_take_the_check_is_waited_for() -> Result<()> {
    let mut d = Desk::new("may-take")?;
    let own = d.own;
    let all = [own, RUNNERS, LOCAL];
    assert!(d.all_busy(&[own], &all, true) && !d.all_busy(&[own], &[], true));
    assert!(!d.all_busy(&[own], &all, false), "it never gets another command");
    assert!(d.all_busy(&[own, LOCAL], &[LOCAL], false), "only this host may");
    let failed = RunnerSkip::new(own, "h", d.now.saturating_add(9), "no VM".into());
    failed.note(&mut d.entry.workflow.runner_skips, d.now);
    assert!(!d.all_busy(&[own], &all, true), "a free slot there would not help");
    assert_eq!(
        d.pick(&[own], &all, "h", false),
        "no check runner can take this PR: foo: no VM"
    );
    assert!(d.all_busy(&[own, RUNNERS], &all, true));
    assert_eq!(d.waits(&[own, RUNNERS], &all).1, format!("{RUNNER_WAIT} (runners)"));
    d.now = d.now.saturating_add(9);
    assert!(d.all_busy(&[own], &all, true), "it may be tried again");
    assert_eq!(d.waits(&[own], &all).1, format!("{RUNNER_WAIT} (foo)"));
    Ok(())
}

#[test]
fn an_adapter_path_that_is_blank_or_not_full_is_refused_at_the_start_and_in_a_live_edit() -> Result<()> {
    let d = Desk::new("bad-bin")?;
    let (blank, relative) = ("bin must be the path", "bin must be a full path");
    let path = d.dir.join("drover.toml");
    for (name, bin, wrong) in [
        ("foo", "/opt/adapter", None),
        ("foo", "~/bin/adapter", None),
        ("foo", "", Some(blank)),
        ("foo", " \t", Some(blank)),
        ("foo", "./bin/adapter", Some(relative)),
        ("foo", "bin/adapter", Some(relative)),
        ("foo", "../adapter", Some(relative)),
        ("foo", "~other/adapter", Some(relative)),
        ("foo", "adapter", Some(relative)),
        ("runners", " ", Some(blank)),
        ("runners", "./runners", Some(relative)),
        ("runners", "runners", None),
    ] {
        std::fs::write(&path, format!("[check_runner.{name}]\nenabled = true\nbin = {bin:?}\n"))?;
        let refused = [Config::load(&path).err(), adopt(&d.cfg, &path).err()];
        for said in refused.map(|e| e.map(|e| format!("{e:#}"))) {
            let as_expected = match (&said, wrong) {
                (Some(said), Some(wrong)) => said.contains(wrong),
                (said, wrong) => said.is_none() && wrong.is_none(),
            };
            assert!(as_expected, "{name} {bin:?}: {said:?}");
        }
    }
    Ok(())
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let load = |text: &str| -> String {
        let cfg: Result<Config, _> = toml::from_str(text);
        match cfg {
            Ok(cfg) => cfg.validate().err().map_or_else(String::new, |e| e.to_string()),
            Err(e) => e.to_string(),
        }
    };
    let repo = "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n";
    for (text, why) in [
        (format!("{repo}check_runners = [\"runners\", \"local\"]\n"), ""),
        (
            format!("{repo}check_runners = [\"local\", \"local\"]\n"),
            "names a runner twice",
        ),
        (format!("{repo}check_runners = [\"boat\"]\n"), "no [check_runner.boat]"),
        ("[check_runner.boat]\nenabled = true\n".into(), "needs `bin`"),
        (
            "[check_runner.boat]\nbin = \"/b\"\ntag = \"macos\"\n".into(),
            "no `tag`",
        ),
        (
            "[check_runner.Boat]\nbin = \"/b\"\n".into(),
            "cannot name a check runner",
        ),
        ("[check_runner.runners]\nmax_running = 17\n".into(), "1 to 16"),
        ("[check_runner.local]\ntimeout_secs = 0\n".into(), "greater than 0"),
        ("[check_runner.runners]\nenable = true\n".into(), "unknown field"),
    ] {
        let said = load(&text);
        assert!(
            if why.is_empty() {
                said.is_empty()
            } else {
                said.contains(why)
            },
            "{text}: {said}"
        );
    }
}
