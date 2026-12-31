use crate::config::{ProviderKind, RepoConfig};
use crate::db::{Store, StoreAccess};
use crate::drive::{drive_repo_with_context, DriveTurn, WorktreeManager};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::liveness::LaneAccounts;
use crate::model::{HostIssue, IssueStage, LaneInfo, SpikeState, SPIKE_DROP_OPTION, SPIKE_PROMOTE_OPTION};
use crate::shed::FakeLaneRunner;
use crate::spike::{branch_name, Fleet};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod names_file;

const TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");
const HOME: &str = "globex-portal";
const LANE: &str = "spike-lane";
const HEAD: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

struct NoTree;

impl WorktreeManager for NoTree {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        anyhow::bail!("a finished spike needs no worktree")
    }
    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        anyhow::bail!("a spike runs no checks")
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        anyhow::bail!("no job runs here")
    }
    fn delete_branch(&self, _: &str, _: &RepoConfig, _: &str) -> Result<()> {
        Ok(())
    }
    fn remote_head(&self, _: &str, _: &RepoConfig, _: &str) -> Result<Option<String>> {
        Ok(Some(HEAD.into()))
    }
}

struct Bench {
    store: Store,
    home: FakeHost,
    widgets: FakeHost,
    lanes: FakeLaneRunner,
    repos: BTreeMap<String, RepoConfig>,
}

impl Bench {
    fn new(home: ProviderKind, widgets: ProviderKind) -> Result<Self> {
        let repo = |provider, slug: &str, name: &str| RepoConfig {
            provider,
            slug: slug.into(),
            private_names: vec![name.into()],
            ..RepoConfig::default()
        };
        let bench = Self {
            store: Store::open_memory()?,
            home: FakeHost::new(),
            widgets: FakeHost::new(),
            lanes: FakeLaneRunner::new(),
            repos: BTreeMap::from([
                (HOME.to_string(), repo(home, "team/globex-portal", "Globex")),
                ("widgets".to_string(), repo(widgets, "acme/widgets", "Initech")),
            ]),
        };
        let title = "Globex single sign-on";
        let issue = bench.home.create_issue(title, "Can we?", &[])?.number;
        let spike = SpikeState {
            timebox_secs: 7200,
            branch: branch_name(issue, title),
            started_at: Some(Store::now_ts()),
            ..SpikeState::default()
        };
        let mut entry = bench
            .store
            .queue_add_spike(HOME, issue, Some(title), None, spike, "t")?;
        entry.stage = IssueStage::Spike;
        entry.lane = Some(LANE.into());
        bench.store.queue_upsert(&entry)?;
        Ok(bench)
    }

    fn drive(&self) -> Result<()> {
        let cfg = self.repos.get(HOME).context("no home repo")?;
        let open = |_: &str| -> Result<Arc<dyn RepoHost>> { Ok(Arc::new(self.widgets.clone())) };
        for _ in 0..2 {
            drive_repo_with_context(
                HOME,
                cfg,
                StoreAccess::Direct(&self.store),
                &self.home,
                &self.lanes,
                &NoTree,
                "t",
                &[],
                None,
                LaneAccounts::default(),
                &mut DriveTurn::default(),
                None,
                &mut || None,
                &mut Vec::new(),
                None,
                Fleet {
                    repos: Some(&self.repos),
                    open: &open,
                },
            )?;
        }
        Ok(())
    }

    fn ends_with(&self, answer: &str, proposed: &str) -> Result<String> {
        let note = format!(
            "## Spike findings\n### Question\nCan we?\n### Answer\n{answer}\n### Recommendation\nBuild it.\n\
             ### Proposed issues\n{proposed}\nADR needed: no"
        );
        self.says(&note)
    }

    fn says(&self, note: &str) -> Result<String> {
        self.lane_ends_with(note)?;
        self.drive()?;
        self.ask()
    }

    fn lane_ends_with(&self, note: &str) -> Result<()> {
        self.lanes.with_state(|s| {
            let lane = LaneInfo {
                name: LANE.into(),
                repo: Some(HOME.into()),
                issue: Some(1),
                role: Some("spike".into()),
                state: "done".into(),
                ..LaneInfo::default()
            };
            s.lanes.insert(LANE.into(), lane);
            s.messages.insert(LANE.into(), vec![note.into()]);
        })
    }

    fn ask(&self) -> Result<String> {
        let asks = self.store.list_asks(Some(HOME), true)?;
        assert_eq!(asks.len(), 1, "one ask tells it all: {asks:?}");
        Ok(asks.into_iter().next().context("no ask")?.question)
    }

    fn answer(&self, option: &str) -> Result<()> {
        let asks = self.store.list_asks(Some(HOME), true)?;
        let ask = asks.first().context("no ask")?;
        self.store.answer_ask(&ask.id, option, "owner")?;
        self.drive()
    }

    fn promote(&self) -> Result<()> {
        self.answer(SPIKE_PROMOTE_OPTION)
    }

    fn comments(&self) -> Result<String> {
        self.home
            .with_state(|s| s.comments.iter().map(|(_, c)| format!("{c}\n")).collect())
    }
}

fn filed(host: &FakeHost) -> Result<Vec<HostIssue>> {
    let mut issues = host.list_issues(false)?;
    issues.sort_by_key(|i| i.number);
    Ok(issues)
}

fn text(issue: &HostIssue) -> String {
    format!("{}\n{}", issue.title, issue.body)
}

#[test]
fn bug_385_a_public_repo_gets_a_proposal_without_a_trace_of_the_private_spike() -> Result<()> {
    let bench = Bench::new(ProviderKind::Anvil, ProviderKind::Github)?;
    let ask = bench.ends_with(
        "Yes.",
        "- widgets: Add a buffer for GLOBEX and Initech :: Keep 3 rows for globex.",
    )?;
    assert!(
        ask.contains("- `widgets` (public tracker): Add a buffer for *** and ***"),
        "{ask}"
    );

    bench.promote()?;
    let there = filed(&bench.widgets)?;
    let issue = there.first().context("nothing was filed in widgets")?;
    assert_eq!(issue.title, "Add a buffer for *** and ***");
    assert_eq!(
        issue.body,
        "Keep 3 rows for ***.\n\nSeeded by a spike in another repo. Start fresh from `staging`."
    );
    assert!(bench.comments()?.contains("widgets#1"), "{}", bench.comments()?);
    Ok(())
}

#[test]
fn bug_385_a_public_repo_gets_no_name_of_another_private_repo_that_gets_an_issue_too() -> Result<()> {
    let mut bench = Bench::new(ProviderKind::Anvil, ProviderKind::Github)?;
    let vault = RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "globex/vault".into(),
        private_names: vec!["Hooli".into()],
        ..RepoConfig::default()
    };
    bench.repos.insert("vault".into(), vault);
    let ask = bench.ends_with(
        "Yes.",
        "- widgets: Add a hook for Hooli :: As vault needs it.\n- globex/vault: Use the hook :: Then.",
    )?;
    assert!(
        ask.contains("- `widgets` (public tracker): Add a hook for ***"),
        "{ask}"
    );
    bench.promote()?;
    let there = filed(&bench.widgets)?;
    assert_eq!(there.len(), 2, "both proposals are filed");
    assert_eq!(there[0].title, "Add a hook for ***");
    assert!(there[0].body.starts_with("As *** needs it.\n"), "{}", there[0].body);
    Ok(())
}

#[test]
fn bug_385_a_proposal_that_is_not_in_the_final_note_does_not_change_what_the_owner_approved() -> Result<()> {
    let mut bench = Bench::new(ProviderKind::Anvil, ProviderKind::Github)?;
    let tools = RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "acme/tools".into(),
        ..RepoConfig::default()
    };
    bench.repos.insert("tools".into(), tools);
    let ask = bench.says(
        "A draft:\n- tools: Try it :: Now.\n\n## Spike findings\n### Question\nCan we?\n### Answer\nYes.\n\
         ### Recommendation\nBuild it.\n### Proposed issues\n- widgets: Add a page on tools :: Now.\nADR needed: no",
    )?;
    assert!(ask.contains("Add a page on tools"), "{ask}");
    bench.promote()?;
    let there: Vec<String> = filed(&bench.widgets)?.into_iter().map(|i| i.title).collect();
    assert_eq!(there, ["Add a page on tools"], "filed at once, as the ask said");
    Ok(())
}

#[test]
fn bug_385_proposals_that_differ_only_in_a_private_name_are_all_filed() -> Result<()> {
    let mut bench = Bench::new(ProviderKind::Anvil, ProviderKind::Github)?;
    let home = bench.repos.get_mut(HOME).context("no home repo")?;
    home.private_names.push("Initrode".into());
    bench.ends_with(
        "Yes.",
        "- Update the page of Globex :: Now.\n- Update the page of Initrode :: Now.",
    )?;
    bench.promote()?;
    let titles: Vec<String> = filed(&bench.home)?.into_iter().skip(1).map(|i| i.title).collect();
    assert_eq!(titles, ["Update the page of ***", "Update the page of ***"]);
    Ok(())
}

#[test]
fn bug_385_a_private_repo_keeps_the_link_to_the_spike_with_both_repos_names_masked() -> Result<()> {
    let bench = Bench::new(ProviderKind::Anvil, ProviderKind::Anvil)?;
    let ask = bench.ends_with("Yes.", "- widgets: Add a buffer :: Keep 3 rows.")?;
    assert!(ask.contains("- `widgets`: Add a buffer"), "{ask}");
    bench.promote()?;
    let there = filed(&bench.widgets)?;
    let body = &there.first().context("nothing was filed in widgets")?.body;
    assert!(
        body.contains("Seeded by spike ***-portal#1.") && body.contains(HEAD),
        "{body}"
    );
    assert!(!body.to_lowercase().contains("globex"), "{body}");
    Ok(())
}

#[test]
fn bug_385_a_proposal_that_may_not_leave_is_filed_at_home_and_the_ask_says_so() -> Result<()> {
    let secret = format!("- widgets: Rotate {TOKEN} :: Then test.");
    let commit = format!("- widgets: Add a buffer :: Start from {HEAD}.");
    let proposals = [
        (secret.as_str(), "looks like a secret"),
        ("- widgets: Close the login bypass :: Check the role.", "about security"),
        (
            "- widgets: Take the queue of globex-portal :: As is.",
            "names the spike's repo",
        ),
        (commit.as_str(), "names the spike's repo"),
        (
            "- widgets: Add a buffer :: Start from 5A5A5A5.",
            "names the spike's repo",
        ),
    ];
    for (proposal, why) in proposals {
        let mut bench = Bench::new(ProviderKind::Anvil, ProviderKind::Github)?;
        for cfg in bench.repos.values_mut() {
            cfg.private_names.clear();
        }
        let ask = bench.ends_with("Yes.", proposal)?;
        assert!(ask.contains("One issue for `widgets`") && ask.contains(why), "{ask}");
        bench.promote()?;
        assert_eq!(filed(&bench.widgets)?.len(), 0, "{proposal}");
        assert_eq!(filed(&bench.home)?.len(), 2, "{proposal}");
        let comments = bench.comments()?;
        assert!(
            comments.contains("- #2 (`widgets`): ") && comments.contains(why),
            "{comments}"
        );
        let shown: Vec<String> = filed(&bench.home)?.iter().map(text).chain([ask, comments]).collect();
        assert!(!shown.join("\n").contains(TOKEN), "{why}");
    }
    Ok(())
}

#[test]
fn bug_197_spike_findings_with_a_secret_or_a_security_problem_stay_off_a_public_tracker() -> Result<()> {
    for answer in [format!("Yes, with {TOKEN}."), "Yes, the login can be bypassed.".into()] {
        let bench = Bench::new(ProviderKind::Github, ProviderKind::Anvil)?;
        let ask = bench.ends_with(&answer, "- Fix it :: Soon.")?;
        assert!(ask.contains("`drover held 1`"), "{ask}");
        assert!(!ask.contains(&answer) && !ask.contains("Build it."), "{ask}");
        let comments = bench.comments()?;
        assert!(
            !comments.contains(&answer) && comments.contains("`drover held 1`"),
            "{comments}"
        );
        assert!(!comments.to_lowercase().contains("globex"), "{comments}");
        let kept = bench.store.held_texts()?;
        assert!(kept.first().is_some_and(|h| h.text.contains(&answer)));
        bench.promote()?;
        assert_eq!(filed(&bench.home)?.len(), 2);
    }
    let bench = Bench::new(ProviderKind::Anvil, ProviderKind::Anvil)?;
    let ask = bench.ends_with("Yes, the login can be bypassed.", "- Fix it :: Soon.")?;
    assert!(ask.contains("The full findings note is on the issue"), "{ask}");
    assert!(bench.comments()?.contains("the login can be bypassed"));
    Ok(())
}

#[test]
fn bug_197_a_proposed_issue_in_the_spikes_own_repo_is_checked_too() -> Result<()> {
    let proposed = format!("- Fix the login bypass :: Check the role.\n- Rotate {TOKEN} :: Now.\n- Add rows :: Three.");
    for (provider, titles) in [
        (
            ProviderKind::Github,
            [
                "Proposed issue from spike #1",
                "Proposed issue from spike #1",
                "Add rows",
            ],
        ),
        (
            ProviderKind::Anvil,
            ["Fix the login bypass", "Proposed issue from spike #1", "Add rows"],
        ),
    ] {
        let bench = Bench::new(provider, ProviderKind::Anvil)?;
        bench.ends_with("Yes.", &proposed)?;
        bench.promote()?;
        let issues = filed(&bench.home)?;
        let got: Vec<&str> = issues.iter().skip(1).map(|i| i.title.as_str()).collect();
        assert_eq!(got, titles);
        assert!(issues.iter().all(|i| !text(i).contains(TOKEN)));
        let kept: Vec<String> = bench.store.held_texts()?.into_iter().map(|h| h.text).collect();
        assert!(kept.iter().any(|k| k.contains(TOKEN)), "the whole text is kept");
    }
    Ok(())
}

#[test]
fn bug_385_a_promote_files_only_where_the_ask_said() -> Result<()> {
    type Change = fn(&mut BTreeMap<String, RepoConfig>, RepoConfig);
    let changes: [(ProviderKind, bool, Change); 4] = [
        (ProviderKind::Github, false, |repos, widgets| {
            repos.insert("widgets".into(), widgets);
        }),
        (ProviderKind::Anvil, true, |repos, widgets| {
            let provider = ProviderKind::Github;
            repos.insert("widgets".into(), RepoConfig { provider, ..widgets });
        }),
        (ProviderKind::Anvil, true, |repos, widgets| {
            let slug = "acme/other".into();
            repos.insert("widgets".into(), RepoConfig { slug, ..widgets });
        }),
        (ProviderKind::Anvil, true, |repos, _| {
            repos.remove("widgets");
        }),
    ];
    for (at, (provider, is_attached, change)) in changes.into_iter().enumerate() {
        let mut bench = Bench::new(ProviderKind::Anvil, provider)?;
        let widgets = bench.repos.get("widgets").context("no widgets")?.clone();
        if !is_attached {
            bench.repos.remove("widgets");
        }
        bench.ends_with("Yes.", "- widgets: Add a buffer :: Keep 3 rows.")?;
        change(&mut bench.repos, widgets);
        bench.promote()?;
        let found = (filed(&bench.home)?.len(), filed(&bench.widgets)?.len());
        assert_eq!(found, (1, 0), "change {at}: nothing is filed yet");
        let ask = bench.ask()?;
        assert!(ask.contains("is not what an earlier ask said"), "{ask}");
        bench.promote()?;
        let found = (filed(&bench.home)?.len(), filed(&bench.widgets)?.len());
        assert_eq!(found, if at == 3 { (2, 0) } else { (1, 1) }, "change {at}");
    }
    Ok(())
}

#[test]
fn bug_385_an_ask_from_before_the_repos_were_saved_is_asked_again_only_for_another_repo() -> Result<()> {
    for (proposal, is_asked_again) in [("- widgets: Add rows :: Three.", true), ("- Add rows :: Three.", false)] {
        let bench = Bench::new(ProviderKind::Anvil, ProviderKind::Anvil)?;
        bench.ends_with("Yes.", proposal)?;
        let mut entry = bench.store.queue_get(HOME, 1)?.context("no entry")?;
        let spike = entry.workflow.spike.as_mut().context("no spike")?;
        let mut saved = serde_json::to_value(&*spike)?;
        saved.as_object_mut().context("no object")?.remove("targets");
        *spike = serde_json::from_value(saved)?;
        bench.store.queue_upsert(&entry)?;
        bench.promote()?;
        let asks = bench.store.list_asks(Some(HOME), true)?;
        assert_eq!(asks.len(), usize::from(is_asked_again), "{proposal}");
        assert_eq!(filed(&bench.widgets)?.len(), 0);
        assert_eq!(filed(&bench.home)?.len(), if is_asked_again { 1 } else { 2 });
    }
    Ok(())
}

#[test]
fn bug_385_the_closing_comment_names_no_secret_and_no_private_repo() -> Result<()> {
    let proposed = format!("- {TOKEN}: Fix parser :: Soon.\n- widgets: Close the bypass :: Now.");
    for provider in [ProviderKind::Github, ProviderKind::Anvil] {
        let bench = Bench::new(provider, ProviderKind::Anvil)?;
        let ask = bench.ends_with("Yes.", &proposed)?;
        assert!(ask.contains("- `widgets`: "), "{ask}");
        assert_eq!(ask.contains("the bypass"), provider == ProviderKind::Anvil, "{ask}");
        bench.promote()?;
        assert_eq!(filed(&bench.widgets)?.len(), 1);
        let comments = bench.comments()?;
        assert!(comments.contains("**Spike promoted.**") && !comments.contains(TOKEN));
        assert_eq!(
            comments.contains("widgets"),
            provider == ProviderKind::Anvil,
            "{comments}"
        );
    }
    Ok(())
}

#[test]
fn bug_385_the_branch_is_masked_in_every_comment_on_a_private_tracker() -> Result<()> {
    for (option, said) in [
        (SPIKE_PROMOTE_OPTION, "**Spike promoted.**"),
        (SPIKE_DROP_OPTION, "**Spike dropped.**"),
    ] {
        let bench = Bench::new(ProviderKind::Anvil, ProviderKind::Anvil)?;
        bench.ends_with("Yes.", "- Add rows :: Three.")?;
        bench.answer(option)?;
        let comments = bench.comments()?;
        assert!(
            comments.contains(said) && comments.contains("`wip/spike-1-***-"),
            "{comments}"
        );
        assert!(!comments.to_lowercase().contains("globex"), "{comments}");
    }
    Ok(())
}

#[test]
fn bug_197_the_last_output_of_a_lane_is_checked_before_it_is_cut() -> Result<()> {
    let output = |start: &str| format!("{start}\n{}\nthe end", "still looking\n".repeat(200));
    for (provider, start) in [
        (ProviderKind::Github, "the login can be bypassed".to_string()),
        (ProviderKind::Anvil, format!("sent {TOKEN}")),
    ] {
        let bench = Bench::new(provider, ProviderKind::Anvil)?;
        let ask = bench.says(&output(&start))?;
        let kept = bench.store.held_texts()?;
        assert!(
            kept.first().is_some_and(|h| h.text.contains(output(&start).as_str())),
            "{ask}"
        );
        let comments = bench.comments()?;
        assert_eq!(
            comments.contains("the end"),
            provider == ProviderKind::Anvil,
            "{comments}"
        );
        assert!(
            comments.contains("`drover held 1`") && !comments.contains(&start),
            "{comments}"
        );
    }
    Ok(())
}

const HEADER: &str = "X-Globex-Api-Key: exampleopaquevalue123";

#[test]
fn bug_197_a_private_name_in_a_header_does_not_hide_its_credential() -> Result<()> {
    let value = "exampleopaquevalue123";
    for provider in [ProviderKind::Github, ProviderKind::Anvil] {
        let bench = Bench::new(provider, ProviderKind::Anvil)?;
        let answer = format!("Yes, it sent {HEADER} to the host.");
        let ask = bench.ends_with(
            &answer,
            &format!("- Rotate it :: Now, {HEADER} is old.\n- Add rows :: Three."),
        )?;
        let kept = bench.store.held_texts()?;
        assert!(kept.first().is_some_and(|h| h.text.contains(&answer)), "{kept:?}");
        let saved = serde_json::to_string(&bench.store.queue_get(HOME, 1)?)?;
        bench.promote()?;
        let issues: String = filed(&bench.home)?.iter().map(text).collect();
        assert!(issues.contains("Add rows"), "{issues}");
        let events = serde_json::to_string(&bench.store.recent_events(Some(HOME), 100)?)?;
        for shown in [ask, saved, bench.comments()?, issues, events] {
            assert!(!shown.contains(value), "{provider:?}: {shown}");
        }
        assert!(bench.store.held_texts()?.iter().any(|h| h.what == "proposed issue"));
    }
    Ok(())
}

#[test]
fn bug_197_public_findings_do_not_name_the_private_repo_a_proposal_is_for() -> Result<()> {
    let answer = "Yes, Initech runs it in acme/widgets.";
    let proposed = "- widgets: Add a buffer for Initech :: Keep 3 rows.\n- Call widgets :: As Initech does.";
    for (home, is_hidden) in [(ProviderKind::Github, true), (ProviderKind::Anvil, false)] {
        let bench = Bench::new(home, ProviderKind::Anvil)?;
        let ask = bench.ends_with(answer, proposed)?;
        assert!(ask.contains("- `widgets`: Add a buffer for ***"), "{ask}");
        let findings = bench.comments()?;
        assert!(findings.contains("Keep 3 rows."), "{findings}");
        assert_eq!(
            findings.contains("- ***: Add a buffer for *** :: Keep 3 rows."),
            is_hidden,
            "{findings}"
        );
        bench.promote()?;
        assert_eq!(filed(&bench.widgets)?.len(), 1, "it still goes where the ask said");
        let here = filed(&bench.home)?;
        let public = [bench.comments()?, here.iter().map(text).collect()]
            .join("\n")
            .to_lowercase();
        for name in ["widgets", "initech"] {
            assert_eq!(public.contains(name), !is_hidden, "{name}: {public}");
        }
    }
    let bench = Bench::new(ProviderKind::Github, ProviderKind::Anvil)?;
    bench.says("No note yet.\n- widgets: Add a buffer :: Initech asks.")?;
    let findings = bench.comments()?.to_lowercase();
    assert!(findings.contains("no note yet"), "{findings}");
    assert!(
        !findings.contains("widgets") && !findings.contains("initech"),
        "{findings}"
    );
    Ok(())
}
