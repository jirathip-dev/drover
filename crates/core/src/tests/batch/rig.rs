use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::batch::MAX_ERRORS;
use crate::drive::{GitWorktreeManager, WorktreeManager};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{
    CheckState, EventRecord, HostIssue, HostPr, IssueStage, PendingMerge, QueueEntry, StageVerdict, WorkflowState,
};
use crate::needs::LANE_BODY as LANE_PR_BODY;
use crate::records::batch::Batch;
use crate::scratch::ScratchDir;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
pub(super) use crate::tests::test_git as git;
use anyhow::{anyhow, ensure, Result};
use drover_laws::merge::MayMerge;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub(super) const GATE: &str = "! ls bad* 2>/dev/null";

#[derive(Default)]
pub(super) struct Crash {
    pub(super) at: AtomicUsize,
    pub(super) after: bool,
    calls: AtomicUsize,
    pub(super) hit: AtomicUsize,
}

impl Crash {
    pub(super) fn new(at: usize, after: bool) -> Self {
        Self {
            at: AtomicUsize::new(at),
            after,
            ..Self::default()
        }
    }

    fn around<R>(&self, act: impl FnOnce() -> R) -> R {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let now = call == self.at.load(Ordering::SeqCst);
        if now && !self.after {
            self.stop();
        }
        let out = act();
        if now {
            self.stop();
        }
        out
    }

    fn stop(&self) {
        self.hit.fetch_add(1, Ordering::SeqCst);
        std::panic::resume_unwind(Box::new("killed"));
    }
}

type MergeHook = Box<dyn FnOnce() -> Result<()> + Send>;

#[derive(Clone)]
pub(super) struct GitHost {
    pub(super) fake: FakeHost,
    pub(super) origin: PathBuf,
    pub(super) crash: Arc<Crash>,
    pub(super) before_merge: Arc<Mutex<Option<MergeHook>>>,
}

impl GitHost {
    fn live(&self, mut pr: HostPr) -> HostPr {
        if pr.state == "open" {
            if let Ok(sha) = git(&self.origin, &["rev-parse", &format!("refs/heads/{}", pr.head_branch)]) {
                pr.head_sha = sha;
            }
        }
        pr
    }

    fn merge_in_git(&self, head: &str, base: &str) -> Result<()> {
        let branch = format!("refs/heads/{base}");
        let tip = git(&self.origin, &["rev-parse", &branch])?;
        let tree = git(&self.origin, &["merge-tree", "--write-tree", &tip, head])?;
        let commit = git(
            &self.origin,
            &["commit-tree", &tree, "-p", &tip, "-p", head, "-m", "merge"],
        )?;
        git(&self.origin, &["update-ref", &branch, &commit, &tip])?;
        Ok(())
    }
}

impl RepoHost for GitHost {
    fn provider_name(&self) -> &'static str {
        "fake"
    }
    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        self.fake.list_issues(open_only)
    }
    fn get_issue(&self, number: u64) -> Result<HostIssue> {
        self.fake.get_issue(number)
    }
    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        self.fake.create_issue(title, body, labels)
    }
    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        self.crash.around(|| self.fake.comment_issue(number, body))
    }
    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        self.fake.edit_issue_body(number, body)
    }
    fn close_issue(&self, number: u64) -> Result<()> {
        self.crash.around(|| self.fake.close_issue(number))
    }
    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        self.fake.add_labels(number, labels)
    }
    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        Ok(self
            .fake
            .list_prs(open_only)?
            .into_iter()
            .map(|p| self.live(p))
            .collect())
    }
    fn get_pr(&self, number: u64) -> Result<HostPr> {
        self.fake.get_pr(number).map(|p| self.live(p))
    }
    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        self.crash
            .around(|| self.fake.create_pr(title, body, head, base).map(|p| self.live(p)))
    }
    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        self.crash.around(|| self.fake.edit_pr(pr_number, title, body))
    }
    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        self.fake.mark_pr_ready(pr_number)
    }
    fn close_pr(&self, pr_number: u64) -> Result<bool> {
        self.crash.around(|| self.fake.close_pr(pr_number))
    }
    fn pr_diff(&self, number: u64) -> Result<String> {
        self.fake.pr_diff(number)
    }
    fn pr_changed_files(&self, number: u64) -> Result<Vec<String>> {
        self.fake.pr_changed_files(number)
    }
    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        self.fake.pr_checks(pr)
    }
    fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<crate::model::CheckRunInfo>> {
        self.fake.pr_check_runs(pr)
    }
    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        self.crash
            .around(|| self.fake.post_commit_status(sha, state, context, description))
    }
    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()> {
        let pr = self.get_pr(target.pr)?;
        ensure!(pr.state == "open", "PR #{} is {}", target.pr, pr.state);
        ensure!(
            self.fake.pr_checks(&pr)? == CheckState::Pass && pr.head_sha == target.head,
            "PR #{} is not checked at its head",
            target.pr
        );
        let hook = self
            .before_merge
            .lock()
            .map_err(|_| anyhow!("hook lock poisoned"))?
            .take();
        if let Some(hook) = hook {
            hook()?;
        }
        self.crash.around(|| {
            let answer = self.fake.merge_pr(target, grant);
            if self.fake.get_pr(target.pr)?.state == "merged" {
                self.merge_in_git(&target.head, &target.base)?;
                let mut merged = self.fake.get_pr(target.pr)?;
                merged.head_sha.clone_from(&target.head);
                self.fake.with_state(|s| s.prs.insert(target.pr, merged))?;
            }
            answer
        })
    }
    fn confirmed_merge_commit(&self, target: &PendingMerge) -> Result<Option<String>> {
        ensure!(self.fake.get_pr(target.pr)?.state == "merged", "not merged");
        git(&self.origin, &["rev-parse", &format!("refs/heads/{}", target.base)]).map(Some)
    }
}

pub(super) struct Rig {
    pub(super) dir: ScratchDir,
    pub(super) host: GitHost,
    pub(super) lanes: Arc<FakeLaneRunner>,
    pub(super) cfg: Config,
    pub(super) svc: Option<Arc<DroverService>>,
}

impl Rig {
    pub(super) fn new(batch_max: Option<usize>, gate: &str) -> Result<Self> {
        Self::crashing(batch_max, gate, Crash::default())
    }

    pub(super) fn crashing(batch_max: Option<usize>, gate: &str, crash: Crash) -> Result<Self> {
        let dir = ScratchDir::new("batch")?;
        let origin = dir.join("origin.git");
        git(&dir, &["init", "-q", "--bare", "-b", "staging", "origin.git"])?;
        git(&dir, &["init", "-q", "-b", "staging", "src"])?;
        let src = dir.join("src");
        std::fs::write(src.join("README.md"), "hello\n")?;
        git(&src, &["add", "."])?;
        git(&src, &["commit", "-q", "-m", "init"])?;
        git(&src, &["remote", "add", "origin", &origin.to_string_lossy()])?;
        git(&src, &["push", "-q", "origin", "staging"])?;
        let repo = RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            clone_url: Some(origin.to_string_lossy().into_owned()),
            check_cmd: Some(format!("echo run >> '{}'; {gate}", dir.join("runs").display())),
            max_in_flight: 9,
            batch_max,
            ..RepoConfig::default()
        };
        let cfg = Config {
            work_dir: dir.join("work"),
            repo: BTreeMap::from([("demo".to_string(), repo)]),
            ..Config::default()
        };
        let mut rig = Self {
            host: GitHost {
                fake: FakeHost::new(),
                origin,
                crash: Arc::new(crash),
                before_merge: Arc::default(),
            },
            lanes: Arc::new(FakeLaneRunner::new()),
            cfg,
            svc: None,
            dir,
        };
        rig.restart()?;
        Ok(rig)
    }

    pub(super) fn repo_mut(&mut self) -> Result<&mut RepoConfig> {
        self.cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("no demo repo"))
    }

    pub(super) fn restart(&mut self) -> Result<()> {
        self.svc = None;
        let host = self.host.clone();
        let store = Store::open(&self.dir.join("state.db"))?;
        let svc = DroverService::with_components(
            self.cfg.clone(),
            store,
            self.lanes.clone(),
            Arc::new(self.worktrees()),
            Arc::new(move |_| Ok(Box::new(host.clone()))),
        );
        self.svc = Some(Arc::new(svc.with_drive_lock_for_test(self.drive_lock())));
        Ok(())
    }

    fn worktrees(&self) -> GitWorktreeManager {
        GitWorktreeManager {
            work_dir: self.cfg.work_dir.clone(),
        }
    }

    pub(super) fn drive_lock(&self) -> PathBuf {
        self.dir.join("drive.lock")
    }

    pub(super) fn gate_wants_body(&mut self, text: &str) -> Result<()> {
        let runs = self.dir.join("runs").display().to_string();
        self.gate_script(&format!(
            "#!/bin/sh\necho run >> '{runs}'\nwhile [ \"$1\" != --pr-body ]; do shift; done\ngrep -q '{text}' \"$2\"\n"
        ))
    }

    pub(super) fn gate_script(&mut self, script: &str) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let run = crate::needs::path(crate::needs::Need::GatekeeperRun);
        let file = self.dir.join("src").join(run);
        std::fs::create_dir_all(file.parent().ok_or_else(|| anyhow!("no gate dir"))?)?;
        std::fs::write(&file, "")?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))?;
        self.commit("origin/staging", "staging", run, script)?;
        self.repo_mut()?.check_cmd = Some(crate::needs::gatekeeper_check_cmd());
        self.restart()
    }

    pub(super) fn leave_body(&self, issue: u64, text: &str) -> Result<()> {
        let cfg = self.cfg.repo("demo")?;
        let cwd = self
            .worktrees()
            .prepare("demo", cfg, issue, &format!("drover/issue-{issue}"))?;
        let file = cwd.join(LANE_PR_BODY);
        std::fs::create_dir_all(file.parent().ok_or_else(|| anyhow!("no body dir"))?)?;
        Ok(std::fs::write(file, format!("Fixes #{issue}\n\n{text}"))?)
    }

    pub(super) fn svc(&self) -> Result<&Arc<DroverService>> {
        self.svc.as_ref().ok_or_else(|| anyhow!("service stopped"))
    }

    pub(super) fn commit(&self, from: &str, branch: &str, file: &str, text: &str) -> Result<String> {
        let src = self.dir.join("src");
        git(&src, &["fetch", "-q", "origin"])?;
        git(&src, &["checkout", "-q", "-B", "work", from])?;
        let path = src.join(file);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
        git(&src, &["add", "."])?;
        git(&src, &["commit", "-q", "-m", file])?;
        git(&src, &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")])?;
        git(&src, &["rev-parse", "HEAD"])
    }

    pub(super) fn reviewed(&self, file: &str, text: &str) -> Result<u64> {
        let issue = self.host.fake.create_issue(&format!("Add {file}"), "", &[])?.number;
        let branch = format!("drover/issue-{issue}");
        let head = self.commit("origin/staging", &branch, file, text)?;
        let pr = self
            .host
            .fake
            .create_pr(&format!("Add {file}"), &format!("Fixes #{issue}"), &branch, "staging")?;
        self.host.fake.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr.number) {
                p.issue = Some(issue);
            }
        })?;
        self.svc()?.queue_add("demo", issue, "test")?;
        self.edit(issue, |e| {
            e.stage = IssueStage::Review;
            e.pr_number = Some(pr.number);
            e.head_sha = Some(head.clone());
            e.last_verdict = Some("PASS".into());
            e.workflow = WorkflowState {
                pr_head_branch: Some(branch.clone()),
                ..WorkflowState::default()
            };
        })?;
        self.svc()?.with_store(|s| {
            s.append_event(
                "demo",
                Some(issue),
                "review-verdict",
                "test",
                &serde_json::json!({"verdict": "PASS", "head_sha": head}),
            )
        })?;
        Ok(issue)
    }

    pub(super) fn edit(&self, issue: u64, edit: impl FnOnce(&mut QueueEntry)) -> Result<()> {
        let mut entry = self.entry(issue)?;
        edit(&mut entry);
        self.svc()?.with_store(|s| s.queue_upsert(&entry))
    }

    pub(super) fn entry(&self, issue: u64) -> Result<QueueEntry> {
        self.svc()?
            .with_store(|s| s.queue_get("demo", issue))?
            .ok_or_else(|| anyhow!("#{issue} is not queued"))
    }

    pub(super) fn verified(&self, issue: u64) -> Result<()> {
        self.edit(issue, |e| {
            e.workflow.verify = e.head_sha.clone().map(|sha| StageVerdict { sha, pass: true });
        })
    }

    pub(super) fn drive(&self) -> Result<Vec<String>> {
        Ok(self
            .svc()?
            .drive_now(Some("demo"), "test")?
            .into_iter()
            .flat_map(|r| r.actions)
            .collect())
    }

    pub(super) fn drive_times(&self, times: usize) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for _ in 0..times {
            out.extend(self.drive()?);
        }
        Ok(out)
    }

    pub(super) fn daemon_times(&self, times: usize) -> Result<()> {
        for _ in 0..times {
            self.svc()?.drive_daemon(None, "daemon")?;
            self.svc()?.wait_check_worker();
        }
        Ok(())
    }

    pub(super) fn edit_batches(&self, edit: impl Fn(&mut Batch)) -> Result<()> {
        self.svc()?.with_store(|s| {
            for mut b in s.batches("demo")? {
                edit(&mut b);
                s.batch_put(&b)?;
            }
            Ok(())
        })
    }

    pub(super) fn retry_until_dissolved(&self) -> Result<()> {
        for _ in 0..=MAX_ERRORS {
            self.edit_batches(|b| b.retry_at = 0)?;
            self.drive()?;
        }
        ensure!(self.count("batch-dissolved")? == 1, "{:?}", self.kinds()?);
        Ok(())
    }

    pub(super) fn reviewed_again(&self, issue: u64) -> Result<()> {
        self.svc()?
            .with_store(|s| s.append_event("demo", Some(issue), "review-verdict", "test", &serde_json::json!({})))?;
        Ok(())
    }

    pub(super) fn ready_to_merge(&self, file: &str) -> Result<u64> {
        let issue = self.reviewed(file, file)?;
        let head = self.entry(issue)?.head_sha.unwrap_or_default();
        self.host
            .fake
            .post_commit_status(&head, "success", "drover/checks", "passed")?;
        Ok(issue)
    }

    pub(super) fn events(&self) -> Result<Vec<EventRecord>> {
        self.svc()?.with_store(|s| {
            let mut all = s.recent_events(Some("demo"), 500)?;
            all.sort_by_key(|e| e.seq);
            Ok(all)
        })
    }

    pub(super) fn kinds(&self) -> Result<Vec<String>> {
        Ok(self.events()?.into_iter().map(|e| e.kind).collect())
    }

    pub(super) fn count(&self, kind: &str) -> Result<usize> {
        Ok(self.kinds()?.iter().filter(|k| *k == kind).count())
    }

    pub(super) fn runs(&self) -> usize {
        std::fs::read_to_string(self.dir.join("runs")).map_or(0, |s| s.lines().count())
    }

    pub(super) fn files(&self) -> Result<BTreeSet<String>> {
        Ok(
            git(&self.host.origin, &["ls-tree", "--name-only", "refs/heads/staging"])?
                .lines()
                .map(String::from)
                .collect(),
        )
    }

    pub(super) fn merged_prs(&self) -> Result<Vec<(u64, String)>> {
        self.host.fake.with_state(|s| s.merged_prs.clone())
    }

    pub(super) fn member_pr(&self, issue: u64) -> Result<HostPr> {
        let n = self.entry(issue)?.pr_number.ok_or_else(|| anyhow!("no PR"))?;
        self.host.fake.get_pr(n)
    }

    pub(super) fn assert_landed(&self, issues: &[u64]) -> Result<()> {
        for issue in issues {
            let entry = self.entry(*issue)?;
            ensure!(entry.stage == IssueStage::Merged, "#{issue} is {:?}", entry.stage);
            let state = self.host.fake.get_issue(*issue)?.state;
            ensure!(state == "closed", "issue #{issue} is {state}");
            let pr = self.member_pr(*issue)?;
            ensure!(
                pr.state != "open" || pr.title.starts_with(crate::drive::batch::LANDED_TITLE),
                "PR of #{issue} still looks open: {}",
                pr.title
            );
            let merged = self
                .events()?
                .iter()
                .filter(|e| e.kind == "merged" && e.issue == Some(*issue))
                .count();
            ensure!(merged == 1, "#{issue} has {merged} merged events");
        }
        Ok(())
    }

    pub(super) fn assert_only_checked_heads_pass(&self) -> Result<()> {
        let checked: BTreeSet<String> = self
            .events()?
            .iter()
            .filter(|e| matches!(e.kind.as_str(), "batch-checks-pass" | "checks-pass"))
            .filter_map(|e| e.data.get("head_sha")?.as_str().map(String::from))
            .collect();
        let passed = self.host.fake.with_state(|s| {
            s.checks
                .iter()
                .filter(|(_, c)| **c == CheckState::Pass)
                .map(|(sha, _)| sha.clone())
                .collect::<Vec<_>>()
        })?;
        for sha in passed {
            ensure!(checked.contains(&sha), "{sha} passed without a check");
        }
        Ok(())
    }

    pub(super) fn no_batch_left(&self) -> Result<bool> {
        let rows = self.svc()?.with_store(|s| s.batches("demo"))?.is_empty();
        let branches = git(&self.host.origin, &["branch", "--list", "drover/batch-*"])?;
        Ok(rows && branches.is_empty())
    }
}
