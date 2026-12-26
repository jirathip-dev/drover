#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI binary prints user-facing output to stdout/stderr"
)]

mod promote;
use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use drover_core::config::{Config, ProviderKind, RepoConfig};
use drover_core::triage::{CloseWhy, TriageReport};
use drover_core::DroverService;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "drover",
    about = "Lean workflow lane orchestrator with MCP + Forgejo/GitHub integration"
)]
struct Cli {
    #[arg(help = "Path to drover.toml (defaults to ~/.config/drover/drover.toml)")]
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[arg(help = "Output JSON instead of human-readable text")]
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliProvider {
    Anvil,
    Forgejo,
    Github,
    Azure,
}

impl From<CliProvider> for ProviderKind {
    fn from(p: CliProvider) -> Self {
        match p {
            CliProvider::Anvil => Self::Anvil,
            CliProvider::Forgejo => Self::Forgejo,
            CliProvider::Github => Self::Github,
            CliProvider::Azure => Self::Azure,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CliSignalSeverity {
    Crash,
    Error,
    Warn,
}

impl From<CliSignalSeverity> for drover_core::signal::SignalSeverity {
    fn from(s: CliSignalSeverity) -> Self {
        match s {
            CliSignalSeverity::Crash => Self::Crash,
            CliSignalSeverity::Error => Self::Error,
            CliSignalSeverity::Warn => Self::Warn,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    #[command(about = "Inspect or reserve heavy command capacity")]
    Heavy {
        #[command(subcommand)]
        sub: HeavyCmd,
    },
    #[command(about = "Inspect tested staging snapshots or explicitly request validation or prepare owner review")]
    Promote(promote::Args),
    #[command(about = "Initialize config file if it does not exist")]
    Init,
    #[command(about = "Attach or update a git repo hosted on Forgejo or GitHub")]
    Attach {
        name: String,
        #[arg(long, value_enum)]
        provider: CliProvider,
        #[arg(long)]
        slug: String,
        #[arg(long)]
        api_url: Option<String>,
        #[arg(long)]
        web_url: Option<String>,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        clone_url: Option<String>,
        #[arg(long, default_value = "staging")]
        integration: String,
        #[arg(long)]
        check_cmd: Option<String>,
        #[arg(long, default_value_t = 4)]
        max_in_flight: usize,
        #[arg(long)]
        paused: bool,
        #[arg(long)]
        heavy: bool,
        #[arg(long, default_value = "claude")]
        agent: String,
        #[arg(long)]
        model: Option<String>,
    },
    #[command(about = "Show fleet status across all attached repos")]
    Status,
    #[command(about = "Print the diagram of how an issue becomes a merge, as Mermaid")]
    Workflow {
        #[arg(
            long,
            value_name = "PAGE",
            help = "Rewrite the generated diagram block in this page instead"
        )]
        write: Option<PathBuf>,
    },
    #[command(about = "Manage the issue queue")]
    Queue {
        #[command(subcommand)]
        sub: QueueCmd,
    },
    #[command(about = "List or create issues on the attached repo host")]
    Issues {
        #[command(subcommand)]
        sub: IssuesCmd,
    },
    #[command(about = "List or inspect PRs on the attached repo host")]
    Prs {
        #[command(subcommand)]
        sub: PrsCmd,
    },
    #[command(about = "Inspect active shed agent lanes")]
    Lanes {
        #[command(subcommand)]
        sub: LanesCmd,
    },
    #[command(about = "List, create, or answer owner asks (issue-level or fleet-wide)")]
    Asks {
        #[command(subcommand)]
        sub: AsksCmd,
    },
    #[command(
        about = "Record an inbound signal (Beacon Signals Hub): deduped issue + crash auto-queue or warning owner-ask"
    )]
    Signal {
        repo: String,
        #[arg(long)]
        source: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        text: String,
        #[arg(help = "File as an issue (auto-queues at the front when paired with `--severity crash`)")]
        #[arg(long)]
        issue: bool,
        #[arg(help = "Auto-queue the filed issue at the front of the repo's queue (when unpaused)")]
        #[arg(long)]
        queue: bool,
        #[arg(help = "Signal severity (`crash`, `error`, or `warn`)")]
        #[arg(long, value_enum, default_value_t = CliSignalSeverity::Warn)]
        severity: CliSignalSeverity,
    },
    #[command(about = "Show recent workflow events")]
    Events {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    #[command(about = "Validate the detached integration snapshot locally for optional status mirroring")]
    MirrorCheck {
        repo: String,
        #[arg(long)]
        head: String,
        #[arg(long)]
        base: String,
        #[arg(long)]
        pr_body: PathBuf,
    },
    #[command(about = "Push configured external git mirrors (with leak check)")]
    MirrorSync {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(
        about = "Watch GitHub mirrors: file `nightly` bugs for red Actions runs, publish releases, take in issues"
    )]
    MirrorWatch {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(about = "Prune completed/idle worktrees and enforce `worktree_budget_gb`")]
    Housekeep,
    #[command(
        about = "Check this host is ready: shed, accounts, Anvil, Gatekeeper, backup, worktrees (exit 1 on a failed row)"
    )]
    Doctor,
    #[command(about = "Everything that needs you: open asks, stuck lanes and failing mirrors")]
    NeedsYou,
    #[command(about = "Explain why each queued or in-flight issue is waiting, who it waits on, and what moves it")]
    Waiting {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(
        about = "Add an owner note to a queued or in-flight issue (issue body, later prompts, and its live lane)"
    )]
    Amend {
        repo: String,
        issue: u64,
        #[arg(help = "One line: the change to the spec")]
        text: String,
        #[arg(help = "Replace the earlier notes instead of adding to them")]
        #[arg(long)]
        replace: bool,
    },
    #[command(about = "Pause or resume PR merges (lanes keep working), per repo or fleet-wide")]
    Land {
        #[command(subcommand)]
        sub: LandCmd,
    },
    #[command(
        about = "Prune dead lanes, orphan worktrees, and stale `drover/issue-*` / `wip/` remote branches (dry run unless --yes)"
    )]
    Clean {
        #[arg(long)]
        repo: Option<String>,
        #[arg(help = "Remove what the dry run lists")]
        #[arg(long)]
        yes: bool,
        #[arg(help = "Days a `wip/` branch may sit untouched before it is pruned")]
        #[arg(long, default_value_t = drover_core::clean::WIP_STALE_DAYS)]
        wip_days: u64,
    },
    #[command(
        about = "Safe issue and follow-up-digest hygiene; never touches an issue with a live lane, open PR, open ask, active claim or `keep`"
    )]
    Triage {
        #[command(subcommand)]
        sub: TriageCmd,
    },
    #[command(about = "Check `.drover/rules.md` and `.drover/lessons/*.md`")]
    Lessons {
        #[command(subcommand)]
        sub: LessonsCmd,
    },
    #[command(about = "Ratchet jobs: held values, a lane's own before/after, and filing ideas (`docs/ratchet.md`)")]
    Ratchet {
        #[command(subcommand)]
        sub: RatchetCmd,
    },
    #[command(
        about = "Run built-in runtime benchmarks (`status`, `idle-pass`) or wall-clock command timings (`wall`)"
    )]
    Bench {
        #[command(subcommand)]
        sub: BenchCmd,
    },
    #[command(about = "Inspect or scan feature and tool setup gaps")]
    Setup {
        #[command(subcommand)]
        sub: SetupCmd,
    },
    #[command(about = "Run due scheduled/nightly jobs")]
    Jobs {
        #[command(subcommand)]
        sub: JobsCmd,
    },
    #[command(about = "Encrypted R2 backup via Litestream (drover.db + anvil.db)")]
    Backup {
        #[command(subcommand)]
        sub: BackupCmd,
    },
    #[command(about = "Run one workflow drive tick immediately")]
    Drive {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(about = "Run HTTP /api/v1, SSE, Streamable HTTP /mcp, and 4-tab monitor UI")]
    Serve {
        #[arg(long)]
        bind: Option<String>,
        #[arg(help = "Optional separate bind address serving ONLY POST /api/v1/hooks/{repo} and GET /api/v1/health")]
        #[arg(long)]
        hooks_bind: Option<String>,
        #[arg(help = "Background drive interval in seconds (0 disables automatic ticks)")]
        #[arg(long, default_value_t = 30)]
        drive_secs: u64,
        #[arg(help = "External UI dist directory (e.g. drover-ui/dist); default: `ui_dir` in the config")]
        #[arg(long)]
        ui_dir: Option<PathBuf>,
    },
    #[command(about = "One-time leak-scanned migration of a repository between Anvil, GitHub, and Azure DevOps")]
    Move {
        repo: String,
        #[arg(long, help = "Target provider: anvil, github, or azure")]
        to: String,
        #[arg(long, help = "Target repository slug (e.g. owner/repo or org/project/repo)")]
        slug: String,
        #[arg(long)]
        api_url: Option<String>,
        #[arg(long)]
        web_url: Option<String>,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        clone_url: Option<String>,
        #[arg(long, help = "Perform the migration instead of dry-run")]
        apply: bool,
        #[arg(long, help = "Skip already-existing numbers when importing into Anvil")]
        skip_existing: bool,
    },
    #[command(about = "Manage trusted authors for remote hosts (stranger quarantine allowlist)")]
    Trust {
        #[command(subcommand)]
        sub: TrustCmd,
    },
    #[command(about = "Run MCP JSON-RPC server over stdio")]
    Mcp,
    #[command(
        about = "Install the release build of the channel's head (and the UI's), swap it in, restart `dev.drover.serve`"
    )]
    SelfUpdate {
        #[arg(help = "Say what would install; change nothing")]
        #[arg(long)]
        dry_run: bool,
        #[arg(help = "Branch to follow instead of `[self_update] channel` (`main` or `staging`)")]
        #[arg(long)]
        channel: Option<String>,
        #[arg(help = "Binary to replace (default: this one)")]
        #[arg(long)]
        exe: Option<PathBuf>,
        #[arg(help = "Swap the binary but do not restart `dev.drover.serve`")]
        #[arg(long)]
        no_restart: bool,
        #[arg(help = "Swap in the build of this commit that `drover serve` staged (it runs this itself)")]
        #[arg(long, hide = true, conflicts_with_all = ["dry_run", "channel", "no_restart"])]
        finish: Option<String>,
    },
    #[command(about = "Install or check drover's launchd/systemd jobs (`dev.drover.serve`, `dev.drover.backup`)")]
    Timer {
        #[command(subcommand)]
        sub: TimerCmd,
    },
    #[command(about = "Manage revocable Bearer agent keys for Streamable HTTP /mcp")]
    Key {
        #[command(subcommand)]
        sub: KeyCmd,
    },
}

#[derive(Subcommand)]
enum LandCmd {
    #[command(about = "Preflight a single owner-authorized review waiver on Anvil staging")]
    Override {
        repo: String,
        issue: u64,
        #[arg(long)]
        pr: u64,
        #[arg(long, help = "Full checked PR head SHA")]
        head: String,
        #[arg(long, value_parser = ["owner", "agent"], help = "Operator acting on an explicit owner instruction")]
        actor: String,
        #[arg(long, help = "Scope and justification, without private information")]
        reason: String,
        #[arg(long, help = "Apply this single waiver, otherwise perform a read-only preflight")]
        apply: bool,
    },
    #[command(about = "Hold merges in REPO, or in every repo without one")]
    Pause {
        repo: Option<String>,
        #[arg(long, default_value = "")]
        reason: String,
    },
    #[command(about = "Release the hold on REPO, or the fleet-wide hold without one")]
    Resume { repo: Option<String> },
    #[command(about = "List the holds in place")]
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliCloseWhy {
    Done,
    Duplicate,
    Superseded,
}

impl From<CliCloseWhy> for CloseWhy {
    fn from(w: CliCloseWhy) -> Self {
        match w {
            CliCloseWhy::Done => Self::Done,
            CliCloseWhy::Duplicate => Self::Duplicate,
            CliCloseWhy::Superseded => Self::Superseded,
        }
    }
}

#[derive(Subcommand)]
enum TriageCmd {
    #[command(about = "Close an issue as done, a duplicate, or superseded, citing evidence")]
    Close {
        repo: String,
        issue: u64,
        #[arg(long, value_enum)]
        why: CliCloseWhy,
        #[arg(help = "`#N`, an https URL, or (for done) a commit sha on the integration branch")]
        #[arg(long)]
        evidence: String,
    },
    #[command(about = "Fold an issue's `## Amendments` into a new current spec read from FILE")]
    Fold {
        repo: String,
        issue: u64,
        #[arg(long)]
        spec: PathBuf,
    },
    #[command(about = "Add labels to an issue")]
    Label {
        repo: String,
        issue: u64,
        #[arg(required = true)]
        labels: Vec<String>,
    },
    #[command(about = "Drop a duplicate follow-up digest line")]
    Dedupe {
        repo: String,
        #[arg(help = "The line to keep (or a unique part of it)")]
        #[arg(long)]
        line: String,
        #[arg(help = "The duplicate line to drop")]
        #[arg(long)]
        dup: String,
    },
    #[command(about = "Drop follow-up digest lines dated more than DAYS ago")]
    Age {
        repo: String,
        #[arg(long, default_value_t = drover_core::triage::MAX_AGE_DAYS)]
        days: u64,
    },
    #[command(about = "File a bug-tagged digest line as its own issue and queue it")]
    Promote {
        repo: String,
        #[arg(long)]
        line: String,
    },
    #[command(about = "Gather stray `follow-up …` issues into the follow-ups digest")]
    Gather { repo: String },
    #[command(
        about = "File one issue for 2 to 6 small open issues, so they are built, checked, reviewed and merged once"
    )]
    Bundle {
        repo: String,
        #[arg(required = true)]
        issues: Vec<u64>,
        #[arg(long)]
        title: String,
        #[arg(help = "A file with the bundle's spec; each issue's title and text are added under it")]
        #[arg(long)]
        spec: PathBuf,
        #[arg(help = "Keep the issues open until the bundle's PR merges, instead of closing them now")]
        #[arg(long)]
        keep_open: bool,
    },
    #[command(about = "Put issues of a bundle back in the queue alone; with no issue, undo the whole bundle")]
    Unbundle {
        repo: String,
        bundle: u64,
        issues: Vec<u64>,
        #[arg(help = "Why they leave, such as `too large` or `blocked`")]
        #[arg(long)]
        why: Option<String>,
    },
}

#[derive(Subcommand)]
enum LessonsCmd {
    #[command(about = "Lint the rules and lessons (exit 1 on a problem); with --run, run their checks too")]
    Check {
        #[arg(help = "Repo root")]
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(help = "Also run each rule's check command with `sh -c` at the root, as you: only on a repo you trust")]
        #[arg(long)]
        run: bool,
    },
}

#[derive(Subcommand)]
enum TimerCmd {
    #[command(about = "Write and load each job; idempotent. A job file with other contents is kept unless `--force`")]
    Install {
        #[arg(long)]
        force: bool,
    },
    #[command(
        about = "Each job's files against this build, and whether it is loaded (exit 1 when one is not current)"
    )]
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliFileKind {
    #[value(help = "An idea bigger than one PR: an architect issue queued by its share of the goal")]
    Idea,
    #[value(
        help = "A feature removal proposal (`shrink` only): unqueued `proposal:` issue plus owner ask `[queue it] [keep it]`"
    )]
    Removal,
    #[value(help = "A failing repro / counterexample found by `bug-tests` or `invariants`, queued at the front")]
    Counterexample,
}

#[derive(Subcommand)]
enum RatchetCmd {
    #[command(about = "Each ratchet job of a repo: its skip line, or each metric's held value")]
    Ls { repo: String },
    #[command(about = "Measure a job's metrics in a checkout (default: this directory); records nothing")]
    Measure {
        repo: String,
        #[arg(long)]
        job: String,
        #[arg(long)]
        metric: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    #[command(about = "File from a ratchet job's issue (`--kind idea`, `--kind removal`, or `--kind counterexample`)")]
    File {
        repo: String,
        #[arg(help = "The ratchet job's issue this lane works")]
        from: u64,
        #[arg(long, value_enum)]
        kind: CliFileKind,
        #[arg(help = "The idea's estimated share of the goal: `40x`, `50%` or `all` (required for `--kind idea`)")]
        #[arg(long)]
        share: Option<String>,
        #[arg(long)]
        title: String,
        #[arg(long)]
        body_file: PathBuf,
    },
    #[command(about = "Measure bug-test coverage or surviving mutants in a checkout (default: `.`)")]
    Bugs {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(help = "Optional repo name: count only tests linked to merged bug/`repro` issues in drover's event log")]
        #[arg(long)]
        repo: Option<String>,
        #[arg(help = "Language filter (`rust`, `ts`, `swift`, `python`, `go`, `any`)")]
        #[arg(long)]
        lang: Option<String>,
        #[arg(help = "Count surviving mutants in `.gatekeeper/baseline/rust-mutants.txt` instead of bug tests")]
        #[arg(long)]
        mutants: bool,
    },
    #[command(about = "Measure `[law]` gates, Kani proofs, or property tests in a checkout (default: `.`)")]
    Invariants {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(help = "What to count: `laws`, `kani`, `proptest`, or `all`")]
        #[arg(long, default_value = drover_core::ratchet::invariants::DEFAULT_KIND)]
        kind: String,
        #[arg(help = "Language filter (`rust`, `ts`, `swift`, `python`, `go`, `any`)")]
        #[arg(long)]
        lang: Option<String>,
        #[arg(help = "Audit law and Kani execution in a Gatekeeper report relative to the checkout")]
        #[arg(long, value_name = "REPORT", num_args = 0..=1, default_missing_value = drover_core::ratchet::evidence::DEFAULT_REPORT)]
        evidence: Option<PathBuf>,
    },
    #[command(about = "Show stored setup gaps (or run a live scan with `--scan` / `--items`)")]
    Setup {
        #[arg(long)]
        repo: Option<String>,
        #[arg(help = "Run a live scan of the checkout and record a `setup-scanned` event")]
        #[arg(long)]
        scan: bool,
        #[arg(help = "Run a live scan and print one JSON `{item, report, fleet?}` line per required gap")]
        #[arg(long)]
        items: bool,
        #[arg(help = "Optional ad-hoc checkout directory to scan (does not record a `setup-scanned` event)")]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    #[command(about = "Scrub and analyze HAR captures in a directory (deletes raw HARs; optionally files repro bugs)")]
    Har {
        #[arg(help = "Configured repository name")]
        repo: String,
        #[arg(help = "Directory containing `<screen>.har` files")]
        #[arg(long)]
        dir: PathBuf,
        #[arg(help = "Slow request threshold in milliseconds (default: 800)")]
        #[arg(long)]
        slow_ms: Option<u64>,
        #[arg(help = "Allowed host(s) for unknown-host checks (may be repeated)")]
        #[arg(long)]
        allow_host: Vec<String>,
        #[arg(
            help = "File unsafe/N+1/unbounded findings as deduped `--repro` bugs on `repo` (security findings are held locally on public GitHub trackers)"
        )]
        #[arg(long)]
        file: bool,
        #[arg(help = "Delete scrubbed `.har` files instead of keeping redacted copies on disk")]
        #[arg(long)]
        delete_after: bool,
    },
}

#[derive(Subcommand)]
enum SetupCmd {
    #[command(
        about = "Scan a repo checkout for missing needs and `<tool> setup --json` gaps, recording `setup-scanned`"
    )]
    Scan {
        repo: String,
        #[arg(help = "Print one JSON `{item, report, fleet?}` line per required gap")]
        #[arg(long)]
        items: bool,
        #[arg(help = "Optional ad-hoc checkout directory to scan (does not record a `setup-scanned` event)")]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    #[command(about = "Show stored setup gaps from the last `setup-scanned` event (read-only)")]
    Ls {
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum BenchCmd {
    #[command(about = "Measure mean ms per `DroverService::status()` call over a deterministic in-memory fleet")]
    Status {
        #[arg(help = "Output milliseconds per call (default unit; accepted explicitly for recipe readability)")]
        #[arg(long)]
        ms: bool,
        #[arg(help = "Number of status iterations to average")]
        #[arg(long, default_value_t = drover_core::ratchet::bench::DEFAULT_STATUS_ITERS)]
        iters: u32,
    },
    #[command(
        about = "Run idle `drive_now` passes over a deterministic in-memory fleet and print peak RSS memory (MiB)"
    )]
    IdlePass {
        #[arg(help = "Output peak resident memory in MiB (default unit; accepted explicitly for recipe readability)")]
        #[arg(long)]
        peak_mb: bool,
        #[arg(help = "Number of idle drive passes to run")]
        #[arg(long, default_value_t = drover_core::ratchet::bench::DEFAULT_IDLE_PASSES)]
        passes: u32,
        #[arg(help = "Internal child mode invoked under `/usr/bin/time -l` on macOS to measure true peak RSS")]
        #[arg(long, hide = true)]
        inner: bool,
    },
    #[command(about = "Time a build or test command's wall-clock duration in milliseconds")]
    Wall {
        #[arg(help = "Untimed shell prep command run via `sh -c` before starting the timer")]
        #[arg(long)]
        prep: Option<String>,
        #[arg(help = "Warm Cargo dependencies and clean only workspace packages before timing")]
        #[arg(long)]
        clean_rust_workspace: bool,
        #[arg(
            help = "Install JS/TS dependencies with the detected package manager before timing (cached via `node_modules` stamp)"
        )]
        #[arg(long)]
        pm_install: bool,
        #[arg(help = "Run `<detected package manager> run <script>` when defined in `package.json`")]
        #[arg(long)]
        pm_script: Option<String>,
        #[arg(help = "Command and arguments to time (after `--`)")]
        #[arg(last = true)]
        cmd: Vec<String>,
    },
}

#[derive(Subcommand)]
enum JobsCmd {
    #[command(
        about = "List every job of one or all repos (built-in `nightly`, `rethink`, `hotspots`, `setup`, `speed-app`, `speed-build`, `shrink`, `bug-tests`, `invariants`, then configured jobs)"
    )]
    Ls {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(about = "Run due jobs now")]
    Run {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum BackupCmd {
    #[command(about = "Write ~/.config/drover/backup/litestream.yml")]
    Install,
    #[command(about = "Stream drover.db + `extra_dbs` to R2 with SSE-C encryption")]
    Stream,
}

#[derive(Subcommand)]
enum QueueCmd {
    #[command(about = "Inspect an interrupted integration merge. With --apply, restore the normal fix request")]
    ResumeConflict {
        repo: String,
        issue: u64,
        #[arg(long)]
        apply: bool,
    },
    Ls {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Add {
        repo: String,
        issue: u64,
        #[arg(help = "Adopt an existing open same-repo PR targeting the repo's integration branch")]
        #[arg(long, conflicts_with = "spike")]
        from_pr: Option<u64>,
        #[arg(
            help = "Run the issue as a spike: a time-boxed lane on `wip/spike-<slug>` with no gates, review or PR. It ends with a findings note on the issue and one promote-or-drop ask; its code is never merged"
        )]
        #[arg(long, conflicts_with = "from_pr")]
        spike: bool,
        #[arg(help = "The spike's time box (`2h`, `90m`, or seconds); default: the repo's `spike_timebox_secs` (2h)")]
        #[arg(long, requires = "spike", value_parser = drover_core::spike::parse_timebox)]
        spike_timebox: Option<u64>,
    },
    Rm {
        repo: String,
        issue: u64,
    },
    Reorder {
        repo: String,
        issues: Vec<u64>,
    },
    Blockers {
        repo: String,
        issue: u64,
        blockers: Vec<u64>,
    },
    #[command(about = "Claim an issue with a lease TTL for an outside agent")]
    Claim {
        repo: String,
        issue: u64,
        #[arg(long, help = "Actor name holding the claim (e.g. t3-code, claude, owner)")]
        by: String,
        #[arg(long, help = "Lease duration (`4h`, `30m`, `3600s`, or seconds); default: 4h", value_parser = drover_core::model::parse_claim_ttl)]
        ttl: Option<u64>,
        #[arg(
            long,
            help = "Override an existing claim, active Drover stage or open PR; a running lane keeps working, so end it after claiming (`shed kill <lane>`)"
        )]
        force: bool,
    },
    #[command(about = "Release a claimed issue back to queued, or settle it as closed if the host issue is closed")]
    Unclaim {
        repo: String,
        issue: u64,
        #[arg(
            long,
            help = "Actor releasing the claim (refused if held by another actor unless --force)"
        )]
        by: Option<String>,
        #[arg(
            long,
            help = "Release even if claimed by another actor, or if a merged PR (or an open one Drover won't adopt) exists for it"
        )]
        force: bool,
    },
}

#[derive(Subcommand)]
enum IssuesCmd {
    Ls {
        repo: String,
        #[arg(long)]
        all: bool,
    },
    New {
        repo: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long)]
        enqueue: bool,
    },
}

#[derive(Subcommand)]
enum PrsCmd {
    Ls {
        repo: String,
        #[arg(long)]
        all: bool,
    },
    Diff {
        repo: String,
        number: u64,
    },
    #[command(about = "Replace a pull request's body and/or title on the host")]
    Edit {
        repo: String,
        number: u64,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        #[arg(help = "Read the new body from this file")]
        #[arg(long)]
        body_file: Option<PathBuf>,
    },
    #[command(about = "Mark a draft pull request ready for review on the host")]
    Ready {
        repo: String,
        number: u64,
    },
}

#[derive(Subcommand)]
enum LanesCmd {
    Ls {
        #[arg(long)]
        repo: Option<String>,
    },
    Tail {
        name: String,
        #[arg(long, default_value_t = 120)]
        lines: usize,
    },
}

#[derive(Subcommand)]
enum AsksCmd {
    Ls {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        all: bool,
    },
    New {
        repo: String,
        #[arg(long)]
        question: String,
        #[arg(long)]
        issue: Option<u64>,
        #[arg(long, default_value = "owner")]
        kind: String,
        #[arg(long = "option")]
        options: Vec<String>,
    },
    Answer {
        id: String,
        choice: String,
    },
}

#[derive(Subcommand)]
enum KeyCmd {
    Create {
        name: String,
        #[arg(
            long,
            help = "The key can list and read, and is refused by every tool that changes something"
        )]
        read_only: bool,
    },
    Ls,
    Revoke {
        name: String,
    },
}

fn print_ratchet_ls(lines: &[drover_core::ratchet::job::JobLine]) {
    for l in lines {
        let every = format!("{}d", l.every_secs / 86_400);
        if let Some(skip) = &l.skip {
            println!("{:<12} {every:<4} {skip}", l.job);
            continue;
        }
        let held: Vec<String> = l
            .held
            .iter()
            .map(|h| format!("{} {}{}", h.metric, h.value, if h.slipped { " (slipped)" } else { "" }))
            .collect();
        let issue = l.last_issue.map_or_else(String::new, |n| format!("last #{n}  "));
        let held = if held.is_empty() {
            "no held value yet".into()
        } else {
            held.join(", ")
        };
        println!("{:<12} {every:<4} {issue}{held}", l.job);
    }
}

fn parse_ratchet_lang(raw: Option<&str>) -> Result<Option<drover_core::ratchet::recipe::Lang>> {
    use drover_core::ratchet::recipe::Lang;
    let Some(s) = raw else {
        return Ok(None);
    };
    let lang = match s.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Lang::Rust,
        "ts" | "typescript" | "js" | "javascript" => Lang::Ts,
        "swift" => Lang::Swift,
        "python" | "py" => Lang::Python,
        "go" => Lang::Go,
        "any" => Lang::Any,
        other => anyhow::bail!("unknown --lang `{other}`; expected rust, ts, swift, python, go, or any"),
    };
    Ok(Some(lang))
}

fn managed_lane() -> Option<String> {
    std::env::var_os("DROVER_MANAGED_LANE").map(|name| name.to_string_lossy().into_owned())
}

fn in_managed_lane() -> bool {
    std::env::var_os("DROVER_MANAGED_LANE").is_some()
}

fn print_json<T: serde::Serialize>(val: &T) -> Result<()> {
    if in_managed_lane() {
        let mut val = serde_json::to_value(val)?;
        drover_core::mirror_watch::intake::withhold(&mut val);
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("{}", serde_json::to_string_pretty(val)?);
    }
    Ok(())
}

fn emit<T: serde::Serialize>(json: bool, val: &T, human: impl FnOnce(&T)) -> Result<()> {
    if json {
        print_json(val)
    } else {
        human(val);
        Ok(())
    }
}

fn load_config(path: &std::path::Path) -> Result<Config> {
    if path.exists() {
        Config::load(path)
    } else {
        Ok(Config::default())
    }
}

fn run_ratchet_bugs(
    root: &std::path::Path,
    lang: Option<&str>,
    mutants: bool,
    fixed_bugs: Option<&std::collections::BTreeSet<u64>>,
    json: bool,
) -> Result<()> {
    if mutants {
        let rep = drover_core::ratchet::bugs::count_mutant_survivors(root)?;
        return emit(json, &rep, |r| println!("{}", r.survivors));
    }
    let lang = parse_ratchet_lang(lang)?;
    let env_bugs = fixed_bugs
        .is_none()
        .then(drover_core::ratchet::bugs::fixed_bugs_from_env)
        .flatten();
    let rep = drover_core::ratchet::bugs::scan_bugs(root, lang, fixed_bugs.or(env_bugs.as_ref()))?;
    emit(json, &rep, |r| println!("{}", r.count))
}

fn run_ratchet_invariants(
    root: &std::path::Path,
    kind: &str,
    lang: Option<&str>,
    evidence: Option<&std::path::Path>,
    json: bool,
) -> Result<()> {
    use drover_core::ratchet::{evidence, invariants};
    #[derive(serde::Serialize)]
    struct Audited {
        #[serde(flatten)]
        inventory: invariants::InvariantReport,
        evidence: evidence::Audit,
    }
    let lang = parse_ratchet_lang(lang)?;
    let (rep, audit) = if let Some(path) = evidence {
        let (inventory, audit) = evidence::scan(root, lang, path)?;
        (inventory, Some(audit))
    } else {
        (invariants::scan_invariants(root, lang)?, None)
    };
    let count = match kind.trim().to_ascii_lowercase().as_str() {
        "laws" => rep.laws_count,
        "kani" => rep.kani_count,
        "proptest" => rep.proptest_count,
        "all" => rep.total,
        other => anyhow::bail!("unknown --kind `{other}`; expected laws, kani, proptest, or all"),
    };
    let Some(evidence) = audit else {
        return emit(json, &rep, |_| println!("{count}"));
    };
    emit(
        json,
        &Audited {
            inventory: rep,
            evidence,
        },
        |r| {
            println!("{}", r.evidence.summary());
            if let Some(head) = &r.evidence.report_head {
                println!("Report commit {head}");
            }
            for gate in &r.evidence.gates {
                let scope = if gate.proof.nightly { "nightly" } else { "regular" };
                println!(
                    "  {} {} ({scope}) reported {:?}",
                    gate.id, gate.shard, gate.proof.status
                );
            }
            for name in &r.evidence.ambiguous_names {
                println!("  ambiguous {name}");
            }
            for name in r
                .evidence
                .unobserved_laws
                .iter()
                .chain(&r.evidence.unverified_harnesses)
            {
                println!("  no current evidence for {name}");
            }
        },
    )
}

fn age(secs: i64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn print_triage(rep: &TriageReport, json: bool) -> Result<()> {
    emit(json, rep, |r| {
        if r.changed.is_empty() && r.left.is_empty() {
            println!("{} {}: nothing to do", r.repo, r.verb);
        }
        for c in &r.changed {
            println!("{} {}", r.repo, c);
        }
        for l in &r.left {
            println!("{} left {}", r.repo, l);
        }
        if let Some(undo) = &r.undo {
            println!("undo: `{undo}`");
        }
    })
}

fn print_lessons(rep: &drover_core::lessons::LessonReport) {
    use drover_core::lessons::Outcome;
    if rep.files.is_empty() {
        println!("no .drover/rules.md or .drover/lessons/");
    }
    for f in &rep.files {
        let path = f.path.display();
        if f.problems.is_empty() {
            println!("ok   {path}");
        }
        for p in &f.problems {
            println!("FAIL {path}: {p}");
        }
        for c in &f.checks {
            let mode = if c.check.active { "active" } else { "shadow" };
            let label = format!("{path}:{} {} ({mode})", c.check.line, c.check.name);
            match c.outcome {
                Outcome::Pass => println!("ok   {label}"),
                Outcome::Fail => println!("FAIL {label}\n{}", c.output.trim_end()),
                Outcome::WouldFail => println!("would-fail {label}\n{}", c.output.trim_end()),
                Outcome::NotRun => println!("--   {label}: not run (pass --run)"),
            }
        }
    }
}

fn print_clean(rep: &drover_core::clean::CleanReport) {
    let verb = if rep.dry_run { "would prune" } else { "pruned" };
    for (kind, items) in [
        ("lane", &rep.lanes),
        ("worktree", &rep.worktrees),
        ("branch", &rep.branches),
    ] {
        for i in items {
            match &i.error {
                Some(e) => println!("{} {kind} {}: failed: {e}", i.repo, i.target),
                None if i.done || rep.dry_run => println!("{} {verb} {kind} {}: {}", i.repo, i.target, i.why),
                None => {}
            }
        }
    }
    for i in &rep.held {
        println!("{} kept {}: {}", i.repo, i.target, i.why);
    }
    if rep.lanes.is_empty() && rep.worktrees.is_empty() && rep.branches.is_empty() {
        println!("nothing to prune");
    } else if rep.dry_run {
        println!("dry run: nothing changed; pass --yes to remove");
    }
}

fn this_exe() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.canonicalize()?)
}

fn timer(sub: &TimerCmd, cfg: &Config, cfg_path: &std::path::Path, json: bool) -> Result<()> {
    let exe = this_exe()?;
    let rows = match sub {
        TimerCmd::Install { force } => drover_core::timer::install(cfg, cfg_path, &exe, *force)?,
        TimerCmd::Status => drover_core::timer::status(cfg, cfg_path, &exe)?,
    };
    emit(json, &rows, |rs| {
        for r in rs {
            let mark = if r.ok() { "✓" } else { "✗" };
            let pid = r.pid.map_or_else(String::new, |p| format!(" pid={p}"));
            let refused = r
                .refused
                .as_deref()
                .map_or_else(String::new, |w| format!(" refused={w}"));
            println!(
                "{mark} {:<18} files={:<8} loaded={}{pid}{refused} {}",
                r.label, r.files, r.loaded, r.note
            );
        }
    })?;
    if !rows.iter().all(drover_core::timer::JobRow::ok) {
        std::process::exit(1);
    }
    Ok(())
}

fn report_update(rep: &drover_core::self_update::UpdateReport, json: bool) -> Result<()> {
    emit(json, rep, |r| {
        for l in &r.lines {
            println!("{l}");
        }
    })?;
    if !rep.ok {
        std::process::exit(1);
    }
    Ok(())
}

fn run_bench(sub: &BenchCmd, json: bool) -> Result<()> {
    let (metric, unit, value) = match sub {
        BenchCmd::Status { ms: _, iters } => ("status-ms", "ms", drover_core::ratchet::bench::status_ms(*iters)?),
        BenchCmd::IdlePass {
            peak_mb: _,
            passes,
            inner: true,
        } => {
            drover_core::ratchet::bench::run_idle_passes(*passes)?;
            return Ok(());
        }
        BenchCmd::IdlePass {
            peak_mb: _,
            passes,
            inner: false,
        } => (
            "idle-pass-mem",
            "MiB",
            drover_core::ratchet::bench::idle_pass_peak_mb(*passes, Some(&this_exe()?))?,
        ),
        BenchCmd::Wall {
            prep,
            clean_rust_workspace,
            pm_install,
            pm_script,
            cmd,
        } => {
            let cwd = std::env::current_dir().context("determining current directory")?;
            let spec = drover_core::ratchet::bench::WallSpec {
                prep: prep.clone(),
                clean_rust_workspace: *clean_rust_workspace,
                pm_install: *pm_install,
                pm_script: pm_script.clone(),
                cmd: cmd.clone(),
            };
            ("wall-ms", "ms", drover_core::ratchet::bench::wall_ms(&cwd, &spec)?)
        }
    };
    emit(
        json,
        &serde_json::json!({ "metric": metric, "unit": unit, "value": value }),
        |_| {
            if value.abs() < 10.0 {
                println!("{value:.4}");
            } else {
                println!("{value:.2}");
            }
        },
    )
}

#[derive(Subcommand)]
enum HeavyCmd {
    #[command(about = "Show heavy commands and queue times")]
    Status,
    #[command(about = "Run one build tree inside the shared heavy command pool")]
    Run {
        #[arg(long)]
        repo: String,
        #[arg(long, default_value_t = 1800)]
        wait_secs: u64,
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum FastCmd {
    Version,
    Bench {
        sub: BenchCmd,
        json: bool,
    },
    Status {
        config: Option<PathBuf>,
        json: bool,
    },
    Drive {
        config: Option<PathBuf>,
        repo: Option<String>,
    },
    QueueLs {
        config: Option<PathBuf>,
        json: bool,
        repo: Option<String>,
        all: bool,
    },
    AsksLs {
        config: Option<PathBuf>,
        json: bool,
        repo: Option<String>,
        all: bool,
    },
    LanesLs {
        config: Option<PathBuf>,
        json: bool,
        repo: Option<String>,
    },
    Events {
        config: Option<PathBuf>,
        json: bool,
        repo: Option<String>,
        limit: usize,
    },
}

enum OptVal<'a> {
    NoMatch,
    Missing,
    Value(&'a str),
}

fn take_opt_val<'a>(arg: &'a str, flag: &str, iter: &mut std::slice::Iter<'a, String>) -> OptVal<'a> {
    if arg == flag {
        return iter.next().map_or(OptVal::Missing, |v| OptVal::Value(v.as_str()));
    }
    if let Some(rest) = arg.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
        return OptVal::Value(rest);
    }
    OptVal::NoMatch
}

fn consume_global_flag<'a>(
    arg: &'a str,
    iter: &mut std::slice::Iter<'a, String>,
    config: &mut Option<PathBuf>,
    json: &mut bool,
) -> Option<bool> {
    if arg == "--json" {
        if *json {
            return None;
        }
        *json = true;
        return Some(true);
    }
    match take_opt_val(arg, "--config", iter) {
        OptVal::Value(path) => {
            if config.is_some() || path.is_empty() {
                return None;
            }
            *config = Some(PathBuf::from(path));
            Some(true)
        }
        OptVal::Missing => None,
        OptVal::NoMatch => Some(false),
    }
}

fn parse_fast_bench_status(
    iter: &mut std::slice::Iter<'_, String>,
    config: &mut Option<PathBuf>,
    json: &mut bool,
) -> Option<FastCmd> {
    let mut ms = false;
    let mut iters: Option<u32> = None;
    while let Some(arg) = iter.next().map(String::as_str) {
        if consume_global_flag(arg, iter, config, json)? {
            continue;
        }
        if arg == "--ms" {
            if ms {
                return None;
            }
            ms = true;
        } else if let OptVal::Value(val) = take_opt_val(arg, "--iters", iter) {
            if iters.is_some() {
                return None;
            }
            iters = Some(val.parse().ok()?);
        } else {
            return None;
        }
    }
    Some(FastCmd::Bench {
        sub: BenchCmd::Status {
            ms,
            iters: iters.unwrap_or(drover_core::ratchet::bench::DEFAULT_STATUS_ITERS),
        },
        json: *json,
    })
}

fn parse_fast_bench_idle_pass(
    iter: &mut std::slice::Iter<'_, String>,
    config: &mut Option<PathBuf>,
    json: &mut bool,
) -> Option<FastCmd> {
    let mut peak_mb = false;
    let mut passes: Option<u32> = None;
    let mut inner = false;
    while let Some(arg) = iter.next().map(String::as_str) {
        if consume_global_flag(arg, iter, config, json)? {
            continue;
        }
        if arg == "--peak-mb" {
            if peak_mb {
                return None;
            }
            peak_mb = true;
        } else if arg == "--inner" {
            if inner {
                return None;
            }
            inner = true;
        } else if let OptVal::Value(val) = take_opt_val(arg, "--passes", iter) {
            if passes.is_some() {
                return None;
            }
            passes = Some(val.parse().ok()?);
        } else {
            return None;
        }
    }
    Some(FastCmd::Bench {
        sub: BenchCmd::IdlePass {
            peak_mb,
            passes: passes.unwrap_or(drover_core::ratchet::bench::DEFAULT_IDLE_PASSES),
            inner,
        },
        json: *json,
    })
}

fn parse_fast_bench_wall(
    iter: &mut std::slice::Iter<'_, String>,
    config: &mut Option<PathBuf>,
    json: &mut bool,
) -> Option<FastCmd> {
    let mut prep: Option<String> = None;
    let mut clean_rust_workspace = false;
    let mut pm_install = false;
    let mut pm_script: Option<String> = None;
    let mut cmd: Vec<String> = Vec::new();
    while let Some(arg) = iter.next().map(String::as_str) {
        if arg == "--" {
            cmd.extend(iter.cloned());
            break;
        }
        if consume_global_flag(arg, iter, config, json)? {
            continue;
        }
        if arg == "--clean-rust-workspace" {
            if clean_rust_workspace {
                return None;
            }
            clean_rust_workspace = true;
        } else if arg == "--pm-install" {
            if pm_install {
                return None;
            }
            pm_install = true;
        } else if let OptVal::Value(val) = take_opt_val(arg, "--prep", iter) {
            if prep.is_some() {
                return None;
            }
            prep = Some(val.to_string());
        } else if let OptVal::Value(val) = take_opt_val(arg, "--pm-script", iter) {
            if pm_script.is_some() {
                return None;
            }
            pm_script = Some(val.to_string());
        } else {
            return None;
        }
    }
    Some(FastCmd::Bench {
        sub: BenchCmd::Wall {
            prep,
            clean_rust_workspace,
            pm_install,
            pm_script,
            cmd,
        },
        json: *json,
    })
}

fn parse_fast_bench(
    iter: &mut std::slice::Iter<'_, String>,
    config: &mut Option<PathBuf>,
    json: &mut bool,
) -> Option<FastCmd> {
    match iter.next()?.as_str() {
        "status" => parse_fast_bench_status(iter, config, json),
        "idle-pass" => parse_fast_bench_idle_pass(iter, config, json),
        "wall" => parse_fast_bench_wall(iter, config, json),
        _ => None,
    }
}

fn parse_fast_repo_all(
    iter: &mut std::slice::Iter<'_, String>,
    config: &mut Option<PathBuf>,
    json: &mut bool,
    allow_all: bool,
) -> Option<(Option<String>, bool)> {
    let mut repo: Option<String> = None;
    let mut all = false;
    while let Some(arg) = iter.next().map(String::as_str) {
        if consume_global_flag(arg, iter, config, json)? {
            continue;
        }
        if allow_all && arg == "--all" {
            if all {
                return None;
            }
            all = true;
        } else if let OptVal::Value(r) = take_opt_val(arg, "--repo", iter) {
            if repo.is_some() || r.starts_with('-') {
                return None;
            }
            repo = Some(r.to_string());
        } else {
            return None;
        }
    }
    Some((repo, all))
}

fn parse_fast_events(
    iter: &mut std::slice::Iter<'_, String>,
    mut config: Option<PathBuf>,
    mut json: bool,
) -> Option<FastCmd> {
    let mut repo: Option<String> = None;
    let mut limit: Option<usize> = None;
    while let Some(arg) = iter.next().map(String::as_str) {
        if consume_global_flag(arg, iter, &mut config, &mut json)? {
            continue;
        }
        if let OptVal::Value(r) = take_opt_val(arg, "--repo", iter) {
            if repo.is_some() || r.starts_with('-') {
                return None;
            }
            repo = Some(r.to_string());
        } else if let OptVal::Value(val) = take_opt_val(arg, "--limit", iter) {
            if limit.is_some() {
                return None;
            }
            limit = Some(val.parse().ok()?);
        } else {
            return None;
        }
    }
    Some(FastCmd::Events {
        config,
        json,
        repo,
        limit: limit.unwrap_or(40),
    })
}

fn parse_fast_path(args: &[String]) -> Option<FastCmd> {
    if args.is_empty()
        || args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "-h" || a == "--help")
    {
        return None;
    }
    if args.len() == 1 && matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        return Some(FastCmd::Version);
    }
    let mut iter = args.iter();
    let mut config: Option<PathBuf> = None;
    let mut json = false;
    let cmd = loop {
        let arg = iter.next()?.as_str();
        if consume_global_flag(arg, &mut iter, &mut config, &mut json)? {
            continue;
        }
        break arg;
    };
    match cmd {
        "bench" => parse_fast_bench(&mut iter, &mut config, &mut json),
        "status" => {
            while let Some(arg) = iter.next().map(String::as_str) {
                if !consume_global_flag(arg, &mut iter, &mut config, &mut json)? {
                    return None;
                }
            }
            Some(FastCmd::Status { config, json })
        }
        "drive" => {
            let (repo, _) = parse_fast_repo_all(&mut iter, &mut config, &mut json, false)?;
            Some(FastCmd::Drive { config, repo })
        }
        "queue" | "asks" | "lanes" => parse_fast_list_subcmd(cmd, &mut iter, config, json),
        "events" => parse_fast_events(&mut iter, config, json),
        _ => None,
    }
}

fn parse_fast_list_subcmd(
    cmd: &str,
    iter: &mut std::slice::Iter<'_, String>,
    mut config: Option<PathBuf>,
    mut json: bool,
) -> Option<FastCmd> {
    if iter.next().map(String::as_str) != Some("ls") {
        return None;
    }
    let allow_all = cmd != "lanes";
    let (repo, all) = parse_fast_repo_all(iter, &mut config, &mut json, allow_all)?;
    match cmd {
        "queue" => Some(FastCmd::QueueLs {
            config,
            json,
            repo,
            all,
        }),
        "asks" => Some(FastCmd::AsksLs {
            config,
            json,
            repo,
            all,
        }),
        "lanes" => Some(FastCmd::LanesLs { config, json, repo }),
        _ => None,
    }
}

fn open_service(config: Option<PathBuf>) -> Result<DroverService> {
    let cfg_path = config.unwrap_or_else(Config::default_path);
    let cfg = load_config(&cfg_path)?;
    DroverService::open_with_path(cfg, Some(cfg_path))
}

fn warn_heavy_bypass(bypass: &[String]) {
    for reason in bypass {
        eprintln!("warning: heavy_commands is on but lane limits stay in effect: {reason}");
    }
}

fn print_heavy_status(heavy: drover_core::heavy::HeavySlots, bind: &str) -> Result<()> {
    let report = drover_core::heavy::report::StatusReport::compare(heavy, bind);
    warn_heavy_bypass(&report.heavy.bypass);
    for difference in &report.mismatch {
        eprintln!("warning: {difference} (a service keeps the config it started with; restart it to apply the file)");
    }
    print_json(&report)
}

fn run_status_cmd(svc: &DroverService, json: bool) -> Result<()> {
    emit(json, &svc.status()?, |snap| {
        for r in &snap.repos {
            let ext = if r.external_prs.is_empty() {
                String::new()
            } else {
                format!(" external_prs={}", r.external_prs.len())
            };
            let claimed = snap
                .queue_items
                .iter()
                .filter(|it| it.repo == r.name && it.is_claimed_at(snap.now))
                .count();
            let claimed_str = if claimed == 0 {
                String::new()
            } else {
                format!(" claimed={claimed}")
            };
            println!(
                "{:<14} {:<7} {:<24} in_flight={}/{}{} queued={} asks={}{claimed_str}{ext}",
                r.name,
                r.provider,
                r.slug,
                r.in_flight,
                r.effective_cap,
                if r.recovery_active { "(rec)" } else { "" },
                r.queued,
                r.open_asks
            );
        }
        let active_claims: Vec<_> = snap
            .queue_items
            .iter()
            .filter(|it| it.is_claimed_at(snap.now))
            .collect();
        for it in &active_claims {
            let by = it.claimed_by.as_deref().unwrap_or("external");
            let until = drover_core::host::format_utc_timestamp(it.claimed_until.unwrap_or(snap.now));
            println!("claim {} #{} by={by} until={until}", it.repo, it.issue);
        }
        println!(
            "lanes={} open_asks={} recent_events={}",
            snap.active_lanes.len(),
            snap.open_asks.len(),
            snap.recent_events.len()
        );
    })
}

fn bundle_tag(link: Option<&drover_core::model::BundleLink>) -> String {
    link.map_or_else(String::new, |l| format!(" [{l}]"))
}

fn run_queue_ls_cmd(svc: &DroverService, repo: Option<&str>, all: bool, json: bool) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    emit(json, &svc.queue_list(repo, all)?, |items| {
        for it in items {
            let claim = match (it.claimed_by.as_deref(), it.claimed_until) {
                (Some(by), Some(until)) => {
                    let ts = drover_core::host::format_utc_timestamp(until);
                    let suffix = if now >= until { " (expired)" } else { "" };
                    format!(" claimed_by={by} until={ts}{suffix}")
                }
                _ => String::new(),
            };
            println!(
                "{} #{} [{}] pr={:?} blockers={:?}{claim}{} {}",
                it.repo,
                it.issue,
                it.stage.as_str(),
                it.pr_number,
                it.blocked_by,
                bundle_tag(it.bundle.as_ref()),
                it.title.as_deref().unwrap_or_default()
            );
        }
    })
}

fn run_asks_ls_cmd(svc: &DroverService, repo: Option<&str>, all: bool, json: bool) -> Result<()> {
    let mut asks = svc.list_asks(repo, !all)?;
    if in_managed_lane() {
        asks.iter_mut()
            .for_each(drover_core::mirror_watch::intake::withhold_ask);
    }
    emit(json, &asks, |asks| {
        for a in asks {
            let scope = a.issue.map_or_else(|| "fleet".into(), |n| format!("#{n}"));
            println!("{} {} {} [{}] {}", a.id, a.repo, scope, a.kind, a.question);
        }
    })
}

fn run_needs_you_cmd(svc: &DroverService, json: bool) -> Result<()> {
    emit(json, &svc.needs_you()?, |answer| {
        if answer.ok {
            println!("nothing needs you");
        }
        for i in &answer.items {
            let issue = i.issue.map_or_else(String::new, |n| format!(" #{n}"));
            let since = drover_core::host::format_utc_timestamp(i.since);
            println!(
                "{} {}{issue} since {since}: {} ({})",
                i.kind.as_str(),
                i.repo,
                i.title,
                i.id
            );
        }
        for u in &answer.unreadable {
            let repo = u.repo.as_deref().map_or_else(String::new, |r| format!(" {r}"));
            println!("unknown{repo}: {}", u.detail);
        }
    })
}

fn run_lanes_ls_cmd(svc: &DroverService, repo: Option<&str>, json: bool) -> Result<()> {
    emit(json, &svc.list_lanes(repo)?, |lanes| {
        for l in lanes {
            println!(
                "{} state={} repo={:?} issue={:?} role={:?}",
                l.name, l.state, l.repo, l.issue, l.role
            );
        }
    })
}

fn run_events_cmd(svc: &DroverService, repo: Option<&str>, limit: usize, json: bool) -> Result<()> {
    emit(json, &svc.recent_events(repo, limit)?, |evs| {
        for e in evs {
            println!("{} {} {} {:?} {}", e.seq, e.repo, e.kind, e.issue, e.data);
        }
    })
}

fn execute_fast_cmd(cmd: FastCmd) -> Result<()> {
    match cmd {
        FastCmd::Version => {
            println!("drover {}", drover_core::version_line());
            Ok(())
        }
        FastCmd::Bench { sub, json } => run_bench(&sub, json),
        FastCmd::Status { config, json } => run_status_cmd(&open_service(config)?, json),
        FastCmd::Drive { config, repo } => {
            let svc = open_service(config)?;
            warn_heavy_bypass(&svc.config_snapshot()?.heavy_bypass);
            print_json(&svc.drive_now(repo.as_deref(), "cli")?)
        }
        FastCmd::QueueLs {
            config,
            json,
            repo,
            all,
        } => run_queue_ls_cmd(&open_service(config)?, repo.as_deref(), all, json),
        FastCmd::AsksLs {
            config,
            json,
            repo,
            all,
        } => run_asks_ls_cmd(&open_service(config)?, repo.as_deref(), all, json),
        FastCmd::LanesLs { config, json, repo } => run_lanes_ls_cmd(&open_service(config)?, repo.as_deref(), json),
        FastCmd::Events {
            config,
            json,
            repo,
            limit,
        } => run_events_cmd(&open_service(config)?, repo.as_deref(), limit, json),
    }
}

#[cold]
#[inline(never)]
fn parse_clap_cli() -> Result<Cli> {
    let version: &'static str = drover_core::version_line().leak();
    Ok(Cli::from_arg_matches(&Cli::command().version(version).get_matches())?)
}

#[derive(Subcommand)]
enum TrustCmd {
    #[command(about = "List trusted authors for a repo")]
    Ls { repo: String },
    #[command(about = "Trust an author for a repo")]
    Add { repo: String, author: String },
    #[command(about = "Remove an author from the trusted allowlist for a repo")]
    Rm { repo: String, author: String },
}

#[cold]
#[inline(never)]
fn run_serve(
    svc: Arc<DroverService>,
    addr: &str,
    hooks_bind: Option<&str>,
    drive_secs: u64,
    ui_dir: Option<PathBuf>,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting tokio runtime for `drover serve`")?;
    rt.block_on(drover_server::serve_with_hooks(
        svc, addr, hooks_bind, drive_secs, ui_dir,
    ))
}

fn run_workflow(page: Option<&std::path::Path>) -> Result<()> {
    if let Some(path) = page {
        let text = std::fs::read_to_string(path)?;
        std::fs::write(path, drover_core::workflow::rewrite(&text)?)?;
        println!("Rewrote the diagram in {}", path.display());
    } else {
        println!("{}", drover_core::workflow::diagram());
    }
    Ok(())
}

fn main() -> Result<()> {
    drover_core::heavy::commands::run_shim()?;
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = parse_fast_path(&raw_args) {
        return execute_fast_cmd(cmd);
    }
    let cli = parse_clap_cli()?;
    let cfg_path = cli.config.unwrap_or_else(Config::default_path);
    let json = cli.json;

    match cli.cmd {
        Cmd::Init => {
            if cfg_path.exists() {
                println!("Config already exists at {}", cfg_path.display());
            } else {
                Config::default().save(&cfg_path)?;
                println!("Initialized {}", cfg_path.display());
            }
            return Ok(());
        }
        Cmd::Attach {
            name,
            provider,
            slug,
            api_url,
            web_url,
            token_file,
            clone_url,
            integration,
            check_cmd,
            max_in_flight,
            paused,
            heavy,
            agent,
            model,
        } => {
            let attached = RepoConfig {
                provider: provider.into(),
                slug: slug.clone(),
                api_url,
                web_url,
                token_file,
                clone_url,
                integration,
                check_cmd,
                max_in_flight,
                paused,
                heavy,
                agent,
                model,
                ..RepoConfig::default()
            };
            Config::edit(&cfg_path, |cfg| {
                cfg.repo.insert(name.clone(), attached);
            })?;
            println!("Attached repo `{name}` ({slug}) in {}", cfg_path.display());
            return Ok(());
        }
        Cmd::Lessons {
            sub: LessonsCmd::Check { root, run },
        } => {
            let rep = drover_core::lessons::check_repo(&root, run)?;
            emit(json, &rep, print_lessons)?;
            if !rep.ok {
                std::process::exit(1);
            }
            return Ok(());
        }
        Cmd::Ratchet {
            sub:
                RatchetCmd::Bugs {
                    root,
                    repo: None,
                    lang,
                    mutants,
                },
        } => return run_ratchet_bugs(&root, lang.as_deref(), mutants, None, json),
        Cmd::Ratchet {
            sub:
                RatchetCmd::Invariants {
                    root,
                    kind,
                    lang,
                    evidence,
                },
        } => return run_ratchet_invariants(&root, &kind, lang.as_deref(), evidence.as_deref(), json),
        Cmd::Bench { ref sub } => return run_bench(sub, json),
        Cmd::Workflow { write } => return run_workflow(write.as_deref()),
        _ => {}
    }

    let mut cfg = load_config(&cfg_path)?;
    if matches!(cli.cmd, Cmd::Heavy { sub: HeavyCmd::Status } | Cmd::Serve { .. }) {
        drover_core::heavy::commands::enforce(&mut cfg);
    }
    let (bind_default, ui_dir_default) = (cfg.bind.clone(), cfg.ui_dir.clone());
    match cli.cmd {
        Cmd::Heavy { sub: HeavyCmd::Status } if cfg.command_mode() => {
            return print_heavy_status(drover_core::heavy::HeavySlots::snapshot(&cfg)?, &cfg.bind);
        }
        Cmd::Heavy {
            sub: HeavyCmd::Run {
                repo,
                wait_secs,
                command,
            },
        } => {
            return drover_core::heavy::commands::run(&cfg, &repo, &command, std::time::Duration::from_secs(wait_secs));
        }
        Cmd::Promote(args) => return promote::run(&cfg, &args),
        Cmd::SelfUpdate {
            dry_run,
            channel,
            exe,
            no_restart,
            finish,
        } => {
            let exe = exe.map_or_else(this_exe, |e| Ok(e.canonicalize()?))?;
            if let Some(sha) = finish {
                return report_update(&drover_core::self_update::finish(&cfg, &cfg_path, &exe, &sha), json);
            }
            let opts = drover_core::self_update::UpdateOpts {
                exe,
                dry_run,
                channel,
                restart: !no_restart,
            };
            return report_update(&drover_core::self_update::run(&cfg, &cfg_path, &opts), json);
        }
        Cmd::Timer { sub } => return timer(&sub, &cfg, &cfg_path, json),
        _ => {}
    }
    let svc = Arc::new(DroverService::open_with_path(cfg, Some(cfg_path.clone()))?);
    let pushes = Arc::clone(&svc);

    match cli.cmd {
        Cmd::Status => run_status_cmd(&svc, json)?,
        Cmd::Queue { sub } => match sub {
            QueueCmd::ResumeConflict { repo, issue, apply } => {
                let conflict = svc.resume_conflict(&repo, issue, apply, "cli")?;
                emit(json, &conflict, |c| {
                    let state = if apply { "queued" } else { "eligible (dry run)" };
                    println!("{repo} #{issue}: {state} at {} ({} files)", c.head, c.files.len());
                    if !c.extra.is_empty() {
                        println!("also edited outside the conflict: {}", c.extra.join(", "));
                    }
                })?;
            }
            QueueCmd::Ls { repo, all } => run_queue_ls_cmd(&svc, repo.as_deref(), all, json)?,
            QueueCmd::Add {
                repo,
                issue,
                from_pr,
                spike,
                spike_timebox,
            } => {
                let item = if spike {
                    svc.queue_add_spike(&repo, issue, spike_timebox, "cli")?
                } else if let Some(pr_number) = from_pr {
                    svc.queue_add_from_pr(&repo, issue, pr_number, "cli")?
                } else {
                    svc.queue_add(&repo, issue, "cli")?
                };
                print_json(&item)?;
            }
            QueueCmd::Rm { repo, issue } => println!("removed={}", svc.queue_remove(&repo, issue, "cli")?),
            QueueCmd::Reorder { repo, issues } => {
                svc.queue_reorder(&repo, &issues, "cli")?;
                println!("reordered `{repo}`");
            }
            QueueCmd::Blockers { repo, issue, blockers } => {
                svc.queue_set_blockers(&repo, issue, &blockers, "cli")?;
                println!("updated blockers for {repo} #{issue}");
            }
            QueueCmd::Claim {
                repo,
                issue,
                by,
                ttl,
                force,
            } => {
                let item = svc.queue_claim(&repo, issue, &by, ttl, force, "cli")?;
                emit(json, &item, |it| {
                    let until = it.claimed_until.map_or_default(drover_core::host::format_utc_timestamp);
                    println!(
                        "{} #{} claimed by {} until {until}",
                        it.repo,
                        it.issue,
                        it.claimed_by.as_deref().unwrap_or(&by)
                    );
                })?;
            }
            QueueCmd::Unclaim { repo, issue, by, force } => {
                let item = svc.queue_unclaim(&repo, issue, by.as_deref(), force, "cli")?;
                emit(json, &item, |it| {
                    println!("{} #{} unclaimed [{}]", it.repo, it.issue, it.stage.as_str());
                })?;
            }
        },
        Cmd::Issues { sub } => match sub {
            IssuesCmd::Ls { repo, all } => emit(json, &svc.list_issues(&repo, !all)?, |issues| {
                for i in issues {
                    println!("#{} [{}] {} ({})", i.number, i.state, i.title, i.url);
                }
            })?,
            IssuesCmd::New {
                repo,
                title,
                body,
                labels,
                enqueue,
            } => print_json(&svc.create_issue(&repo, &title, &body, &labels, enqueue, "cli")?)?,
        },
        Cmd::Prs { sub } => match sub {
            PrsCmd::Ls { repo, all } => emit(json, &svc.list_prs(&repo, !all)?, |prs| {
                for p in prs {
                    println!(
                        "PR #{} [{}] {} -> {} {} ({})",
                        p.number, p.state, p.head_branch, p.base_branch, p.title, p.url
                    );
                }
            })?,
            PrsCmd::Diff { repo, number } => println!("{}", svc.pr_diff(&repo, number)?),
            PrsCmd::Edit {
                repo,
                number,
                title,
                body,
                body_file,
            } => {
                let body = match body_file {
                    Some(path) => Some(
                        std::fs::read_to_string(&path)
                            .with_context(|| format!("reading --body-file {}", path.display()))?,
                    ),
                    None => body,
                };
                let (pr, warnings) = svc.edit_pr(&repo, number, title.as_deref(), body.as_deref(), "cli")?;
                for warning in warnings {
                    eprintln!("warning: {warning}");
                }
                emit(json, &pr, |pr| match pr {
                    Some(pr) => println!("PR #{} updated ({})", pr.number, pr.url),
                    None => println!("PR #{number} updated"),
                })?;
            }
            PrsCmd::Ready { repo, number } => {
                svc.mark_pr_ready(&repo, number, "cli")?;
                emit(
                    json,
                    &serde_json::json!({ "ok": true, "repo": repo, "pr": number, "draft": false }),
                    |_| println!("PR #{number} marked ready for review"),
                )?;
            }
        },
        Cmd::Lanes { sub } => match sub {
            LanesCmd::Ls { repo } => run_lanes_ls_cmd(&svc, repo.as_deref(), json)?,
            LanesCmd::Tail { name, lines } => println!("{}", svc.read_lane_tail(&name, lines)?),
        },
        Cmd::Asks { sub } => match sub {
            AsksCmd::Ls { repo, all } => run_asks_ls_cmd(&svc, repo.as_deref(), all, json)?,
            AsksCmd::New {
                repo,
                question,
                issue,
                kind,
                options,
            } => print_json(&svc.create_ask(&repo, issue, &kind, &question, &options, "cli")?)?,
            AsksCmd::Answer { id, choice } => {
                if in_managed_lane() {
                    svc.check_agent_may_answer(&id)?;
                }
                print_json(&svc.answer_ask(&id, &choice, "cli")?)?;
            }
        },
        Cmd::Signal {
            repo,
            source,
            key,
            text,
            issue,
            queue,
            severity,
        } => {
            let rep = svc.signal(
                &drover_core::signal::SignalRequest {
                    repo,
                    source,
                    key,
                    text,
                    issue,
                    queue,
                    severity: severity.into(),
                },
                "cli",
            )?;
            emit(json, &rep, |r| println!("{}", r.reference))?;
        }
        Cmd::Events { repo, limit } => run_events_cmd(&svc, repo.as_deref(), limit, json)?,
        Cmd::MirrorCheck {
            repo,
            head,
            base,
            pr_body,
        } => {
            svc.mirror_check(&repo, &head, &base, &pr_body)?;
            print_json(&serde_json::json!({"repo":repo,"head":head,"base":base,"local_gate":"passed"}))?;
        }
        Cmd::MirrorSync { repo } => print_json(&svc.sync_mirrors(repo.as_deref(), "cli")?)?,
        Cmd::MirrorWatch { repo } => print_json(&svc.watch_mirrors(repo.as_deref(), "cli")?)?,
        Cmd::Housekeep => print_json(&svc.housekeep("cli")?)?,
        Cmd::Doctor => {
            let rep = svc.doctor()?;
            emit(json, &rep, |r| {
                for c in &r.checks {
                    let fix = c.fix.as_deref().map_or_else(String::new, |f| format!(" → {f}"));
                    println!("{} {} — {}{fix}", c.status.mark(), c.name, c.detail);
                }
            })?;
            if !rep.ok() {
                std::process::exit(1);
            }
        }
        Cmd::NeedsYou => run_needs_you_cmd(&svc, json)?,
        Cmd::Waiting { repo } => emit(json, &svc.waiting(repo.as_deref())?, |rows| {
            if rows.is_empty() {
                println!("nothing queued or in flight");
                return;
            }
            for r in rows {
                let next = r.next.as_deref().map_or_else(String::new, |n| format!(" → {n}"));
                println!(
                    "{} #{}{} {}: {} ({}, {}){next}",
                    r.repo,
                    r.issue,
                    bundle_tag(r.bundle.as_ref()),
                    r.who,
                    r.why,
                    r.stage.as_str(),
                    age(r.age_secs)
                );
            }
        })?,
        Cmd::Amend {
            repo,
            issue,
            text,
            replace,
        } => emit(json, &svc.amend(&repo, issue, &text, replace, "cli")?, |rep| {
            let lane = match (&rep.lane_notified, &rep.lane_error) {
                (Some(l), _) => format!("; sent to lane {l}"),
                (None, Some(e)) => format!("; sending to its lane failed: {e}"),
                (None, None) => String::new(),
            };
            println!("{repo} #{issue}: amended{lane}");
        })?,
        Cmd::Land { sub } => {
            let holds = match sub {
                LandCmd::Pause { repo, reason } => svc.land_set_paused(repo.as_deref(), true, &reason, "cli")?,
                LandCmd::Resume { repo } => svc.land_set_paused(repo.as_deref(), false, "", "cli")?,
                LandCmd::Status => svc.land_holds()?,
                LandCmd::Override {
                    repo,
                    issue,
                    pr,
                    head,
                    actor,
                    reason,
                    apply,
                } => {
                    let request = drover_core::service::OwnerMerge {
                        repo,
                        issue,
                        pr,
                        head,
                        actor,
                        reason,
                    };
                    let receipt = svc.owner_merge(&request, apply)?;
                    return emit(json, &receipt, |r| {
                        println!(
                            "{} #{} PR #{} at {} — {}",
                            request.repo, request.issue, request.pr, request.head, r.status
                        );
                        if let Some(sha) = &r.merge_sha {
                            println!("staging {sha}");
                        }
                        for action in &r.follow_up {
                            println!("{action}");
                        }
                    });
                }
            };
            emit(json, &holds, |hs| {
                if hs.is_empty() {
                    println!("landing: on everywhere");
                    return;
                }
                for h in hs {
                    let scope = if h.scope == drover_core::model::FLEET_SCOPE {
                        "fleet-wide"
                    } else {
                        &h.scope
                    };
                    let why = if h.reason.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", h.reason)
                    };
                    println!("landing paused {scope} by {}{why}", h.actor);
                }
            })?;
        }
        Cmd::Clean { repo, yes, wip_days } => {
            emit(json, &svc.clean(repo.as_deref(), yes, wip_days, "cli")?, print_clean)?;
        }
        Cmd::Triage { sub } => {
            let rep = match sub {
                TriageCmd::Close {
                    repo,
                    issue,
                    why,
                    evidence,
                } => svc.triage_close(&repo, issue, why.into(), &evidence, "cli")?,
                TriageCmd::Fold { repo, issue, spec } => {
                    let text = std::fs::read_to_string(&spec)?;
                    svc.triage_fold(&repo, issue, &text, "cli")?
                }
                TriageCmd::Label { repo, issue, labels } => svc.triage_label(&repo, issue, &labels, "cli")?,
                TriageCmd::Dedupe { repo, line, dup } => svc.triage_dedupe(&repo, &line, &dup, "cli")?,
                TriageCmd::Age { repo, days } => svc.triage_age(&repo, days, "cli")?,
                TriageCmd::Promote { repo, line } => svc.triage_promote(&repo, &line, "cli")?,
                TriageCmd::Gather { repo } => svc.triage_gather(&repo, "cli")?,
                TriageCmd::Bundle {
                    repo,
                    issues,
                    title,
                    spec,
                    keep_open,
                } => {
                    let text = std::fs::read_to_string(&spec).with_context(|| format!("--spec {}", spec.display()))?;
                    let lane = managed_lane();
                    let ask = drover_core::triage::bundling::BundleAsk {
                        repo: &repo,
                        issues: &issues,
                        title: &title,
                        spec: &text,
                        keep_open,
                        lane: lane.as_deref(),
                    };
                    svc.triage_bundle(&ask, lane.as_deref().unwrap_or("cli"))?
                }
                TriageCmd::Unbundle {
                    repo,
                    bundle,
                    issues,
                    why,
                } => {
                    let lane = managed_lane();
                    let actor = lane.as_deref().unwrap_or("cli");
                    svc.triage_unbundle(&repo, bundle, &issues, why.as_deref(), lane.as_deref(), actor)?
                }
            };
            print_triage(&rep, json)?;
        }
        Cmd::Ratchet { sub } => match sub {
            RatchetCmd::Ls { repo } => emit(json, &drover_core::ratchet::job::ls(svc.as_ref(), &repo)?, |ls| {
                print_ratchet_ls(ls);
            })?,
            RatchetCmd::Measure { repo, job, metric, dir } => {
                let dir = dir.map_or_else(std::env::current_dir, Ok)?;
                let lines =
                    drover_core::ratchet::job::measure_for_repo(svc.as_ref(), &repo, &dir, &job, metric.as_deref())?;
                emit(json, &lines, |ls| {
                    for l in ls {
                        println!(
                            "{} {}: {} {} (band {:.1}%, runs {:?})",
                            l.job, l.metric, l.median, l.unit, l.band_pct, l.values
                        );
                    }
                })?;
            }
            RatchetCmd::File {
                repo,
                from,
                kind,
                share,
                title,
                body_file,
            } => {
                let body = std::fs::read_to_string(&body_file)?;
                match kind {
                    CliFileKind::Idea => {
                        let Some(share) = share else {
                            anyhow::bail!("--share is required for --kind idea (e.g. `40x`, `50%`, or `all`)");
                        };
                        let filed = drover_core::ratchet::file::file_idea(
                            svc.as_ref(),
                            &repo,
                            from,
                            &share,
                            &title,
                            &body,
                            "cli",
                        )?;
                        emit(json, &filed, |f| {
                            let place = if f.ahead {
                                "ahead of the other ideas"
                            } else {
                                "after the whole-goal ideas"
                            };
                            println!("filed #{} ({} idea, {}): queued {place}", f.issue, f.job, f.share);
                        })?;
                    }
                    CliFileKind::Removal | CliFileKind::Counterexample => {
                        if share.is_some() {
                            anyhow::bail!("--share only applies to --kind idea");
                        }
                        if matches!(kind, CliFileKind::Removal) {
                            let filed = drover_core::ratchet::file::file_removal(
                                svc.as_ref(),
                                &repo,
                                from,
                                &title,
                                &body,
                                "cli",
                            )?;
                            emit(json, &filed, |f| {
                                println!("filed #{} ({}, unqueued; owner ask {})", f.issue, f.title, f.ask_id);
                            })?;
                        } else {
                            let filed = drover_core::ratchet::file::file_counterexample(
                                svc.as_ref(),
                                &repo,
                                from,
                                &title,
                                &body,
                                "cli",
                            )?;
                            emit(json, &filed, |f| {
                                println!("filed #{} ({} counterexample): queued at front", f.issue, f.job);
                            })?;
                        }
                    }
                }
            }
            RatchetCmd::Bugs {
                root,
                repo: Some(repo),
                lang,
                mutants,
            } => {
                let fixed = drover_core::ratchet::bugs::fixed_bug_issues(svc.as_ref(), &repo)?;
                run_ratchet_bugs(&root, lang.as_deref(), mutants, Some(&fixed), json)?;
            }
            RatchetCmd::Bugs { repo: None, .. } | RatchetCmd::Invariants { .. } => {}
            RatchetCmd::Setup { repo, scan, items, dir } => {
                handle_ratchet_setup(&svc, repo.as_deref(), scan, items, dir.as_deref(), json)?;
            }
            RatchetCmd::Har {
                repo,
                dir,
                slow_ms,
                allow_host,
                file,
                delete_after,
            } => handle_ratchet_har(
                &svc,
                &HarCliOpts {
                    repo,
                    dir,
                    slow_ms,
                    allow_host,
                    file,
                    delete_after,
                },
                json,
            )?,
        },
        Cmd::Setup { sub } => handle_setup_cmd(&svc, sub, json)?,
        Cmd::Jobs { sub } => match sub {
            JobsCmd::Ls { repo } => {
                print_json(&drover_core::ops::list_jobs(&svc.config_snapshot()?, repo.as_deref())?)?;
            }
            JobsCmd::Run { repo, force } => {
                let mut res = svc.run_due_non_ratchet_jobs(force, repo.as_deref(), "cli")?;
                let ratchet = svc.run_due_ratchet_jobs_notifying(force, repo.as_deref(), "cli", || {
                    for r in &res {
                        eprintln!("completed {} {}: {} ({})", r.repo, r.job, r.status, r.detail);
                    }
                    eprintln!("waiting for another drover ratchet pass to release ratchet.lock...");
                })?;
                res.extend(ratchet);
                print_json(&res)?;
            }
        },
        Cmd::Backup { sub } => {
            let cfg_snap = svc.config_snapshot()?;
            match sub {
                BackupCmd::Install => println!("{}", drover_core::ops::write_litestream_config(&cfg_snap)?.display()),
                BackupCmd::Stream => drover_core::ops::run_backup_stream(&cfg_snap)?,
            }
        }
        Cmd::Drive { repo } => print_json(&svc.drive_now(repo.as_deref(), "cli")?)?,
        Cmd::Serve {
            bind,
            hooks_bind,
            drive_secs,
            ui_dir,
        } => {
            let addr = bind.unwrap_or(bind_default);
            warn_heavy_bypass(&svc.config_snapshot()?.heavy_bypass);
            run_serve(svc, &addr, hooks_bind.as_deref(), drive_secs, ui_dir.or(ui_dir_default))?;
        }
        Cmd::Move {
            repo,
            to,
            slug,
            api_url,
            web_url,
            token_file,
            clone_url,
            apply,
            skip_existing,
        } => {
            let target_provider = match to.trim().to_ascii_lowercase().as_str() {
                "anvil" => drover_core::config::ProviderKind::Anvil,
                "github" => drover_core::config::ProviderKind::Github,
                "azure" => drover_core::config::ProviderKind::Azure,
                "forgejo" => drover_core::config::ProviderKind::Forgejo,
                other => {
                    anyhow::bail!("unsupported target provider `{other}` (expected anvil, github, azure, or forgejo)")
                }
            };
            let report = svc.move_repo(&drover_core::migrate::MoveOptions {
                repo,
                target_provider,
                target_slug: slug,
                target_api_url: api_url,
                target_web_url: web_url,
                target_token_file: token_file,
                target_clone_url: clone_url,
                apply,
                skip_existing,
            })?;
            emit(json, &report, |r| {
                println!(
                    "Move {} ({}:{} -> {}:{}) [{}]",
                    r.repo,
                    r.source_provider,
                    r.source_slug,
                    r.target_provider,
                    r.target_slug,
                    if r.applied { "APPLIED" } else { "DRY-RUN" }
                );
                println!(
                    "  exported: {} issues, {} PRs, {} comments",
                    r.issues_exported, r.prs_exported, r.comments_exported
                );
                println!("  leak scan: {}", r.leak_report.summary());
                if !r.collisions.is_empty() {
                    println!("  collisions: {:?}", r.collisions);
                }
                if let Some(s) = &r.import_summary {
                    println!(
                        "  imported: {} issues ({} skipped), {} PRs ({} skipped), {} comments",
                        s.issues_imported, s.issues_skipped, s.prs_imported, s.prs_skipped, s.comments_imported
                    );
                }
                for left in &r.not_moved {
                    println!("  not moved: {left}");
                }
                println!("\nSuggested drover.toml block:\n{}", r.config_snippet);
            })?;
        }
        Cmd::Trust { sub } => match sub {
            TrustCmd::Ls { repo } => {
                let authors = svc.list_trusted_authors(&repo)?;
                emit(json, &authors, |list| {
                    for a in list {
                        println!("{a}");
                    }
                })?;
            }
            TrustCmd::Add { repo, author } => {
                let added = svc.add_trusted_author(&repo, &author, "cli")?;
                emit(
                    json,
                    &serde_json::json!({ "repo": repo, "author": author, "added": added }),
                    |v| {
                        println!("{v}");
                    },
                )?;
            }
            TrustCmd::Rm { repo, author } => {
                let removed = svc.remove_trusted_author(&repo, &author, "cli")?;
                emit(
                    json,
                    &serde_json::json!({ "repo": repo, "author": author, "removed": removed }),
                    |v| {
                        println!("{v}");
                    },
                )?;
            }
        },
        Cmd::Mcp => drover_server::mcp::serve_stdio(&svc)?,
        Cmd::Key { sub } => match sub {
            KeyCmd::Create { name, read_only } => println!("{}", svc.create_agent_key(&name, read_only)?),
            KeyCmd::Ls => emit(json, &svc.list_agent_keys()?, |keys| {
                for k in keys {
                    let access = if k.read_only { "read-only" } else { "full" };
                    println!(
                        "{:<20} created={} revoked={:?} access={access}",
                        k.name, k.created_at, k.revoked_at
                    );
                }
            })?,
            KeyCmd::Revoke { name } => println!("revoked={}", svc.revoke_agent_key(&name)?),
        },
        Cmd::Heavy { sub: HeavyCmd::Status } => print_heavy_status(svc.status()?.heavy, &bind_default)?,
        Cmd::Init
        | Cmd::Heavy {
            sub: HeavyCmd::Run { .. },
        }
        | Cmd::Promote(_)
        | Cmd::Attach { .. }
        | Cmd::Lessons { .. }
        | Cmd::Bench { .. }
        | Cmd::Workflow { .. }
        | Cmd::SelfUpdate { .. }
        | Cmd::Timer { .. } => {}
    }

    pushes.drain_apns();
    pushes.drain_webhooks();
    Ok(())
}

fn handle_setup_cmd(svc: &DroverService, sub: SetupCmd, json: bool) -> Result<()> {
    match sub {
        SetupCmd::Scan { repo, items, dir } => {
            let scan = svc.setup_scan(&repo, dir.as_deref(), "cli")?;
            if items {
                print_setup_items(&[scan])
            } else {
                emit(json, &scan, |s| print_setup_gaps(&s.repo, &s.gaps))
            }
        }
        SetupCmd::Ls { repo } => print_setup_snapshot(&svc.setup_snapshot(repo.as_deref())?, json),
    }
}

fn handle_ratchet_setup(
    svc: &DroverService,
    repo: Option<&str>,
    scan: bool,
    items: bool,
    dir: Option<&std::path::Path>,
    json: bool,
) -> Result<()> {
    if !scan && !items {
        return print_setup_snapshot(&svc.setup_snapshot(repo)?, json);
    }
    let targets: Vec<String> = match repo {
        Some(r) => vec![r.to_string()],
        None => svc.config_snapshot()?.repo.keys().cloned().collect(),
    };
    let scans: Vec<_> = targets
        .into_iter()
        .map(|name| svc.setup_scan(&name, dir, "cli"))
        .collect::<Result<_>>()?;
    if items {
        return print_setup_items(&scans);
    }
    emit(json, &scans, |all| {
        for s in all {
            print_setup_gaps(&s.repo, &s.gaps);
        }
    })
}

fn print_setup_items(scans: &[drover_core::setup_scan::ScanResult]) -> Result<()> {
    for item in scans.iter().flat_map(|s| &s.items) {
        println!("{}", serde_json::to_string(item)?);
    }
    Ok(())
}

fn print_setup_gaps(repo: &str, gaps: &[drover_core::setup_scan::Gap]) {
    if gaps.is_empty() {
        println!("{repo}: no setup gaps");
        return;
    }
    println!("{repo}: {} gap(s)", gaps.len());
    for g in gaps {
        let tag = if g.required { "required" } else { "optional" };
        let scope = match &g.scope {
            drover_core::setup_scan::Scope::Repo => "repo".to_string(),
            drover_core::setup_scan::Scope::Tool { tool, fleet } => match fleet {
                Some(f) => format!("tool:{tool}->{f}"),
                None => format!("tool:{tool}"),
            },
        };
        println!("  [{tag}] ({scope}) {}: {} — {}", g.id, g.gap, g.fix);
    }
}

fn print_setup_snapshot(snap: &drover_core::setup_scan::SetupSnapshot, json: bool) -> Result<()> {
    emit(json, snap, |s| {
        for r in &s.repos {
            if r.scanned_at.is_none() {
                println!("{}: not scanned yet (run `drover setup scan {}`)", r.repo, r.repo);
            } else {
                print_setup_gaps(&r.repo, &r.gaps);
            }
        }
    })
}

struct HarCliOpts {
    repo: String,
    dir: PathBuf,
    slow_ms: Option<u64>,
    allow_host: Vec<String>,
    file: bool,
    delete_after: bool,
}

struct HarCliOutput {
    report: drover_core::har::HarReport,
    filed: Vec<drover_core::har::FiledFinding>,
    slow_ms: u64,
}

impl HarCliOutput {
    fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({ "report": &self.report, "filed": &self.filed })
    }
}

fn run_ratchet_har(svc: &DroverService, opts: &HarCliOpts) -> Result<HarCliOutput> {
    let cfg_snap = svc.config_snapshot()?;
    let _ = cfg_snap.repo(&opts.repo)?;
    let meta = std::fs::metadata(&opts.dir).with_context(|| format!("invalid --dir `{}`", opts.dir.display()))?;
    if !meta.is_dir() {
        anyhow::bail!("--dir `{}` is not a directory", opts.dir.display());
    }
    let scrubbed = drover_core::har::scrub_dir(&opts.dir, !opts.delete_after)?;
    let mut cfg = drover_core::har::AnalysisConfig::default();
    if let Some(ms) = opts.slow_ms {
        cfg.slow_ms = ms;
    }
    if !opts.allow_host.is_empty() {
        cfg.allow_hosts.clone_from(&opts.allow_host);
    }
    let report = drover_core::har::analyze(&scrubbed, &cfg);
    let filed = if opts.file && !report.findings.is_empty() {
        let paired: Vec<_> = report.findings.iter().cloned().map(|f| (f, None)).collect();
        drover_core::har::file_findings(svc, &opts.repo, &paired, "cli")?
    } else {
        Vec::new()
    };
    Ok(HarCliOutput {
        report,
        filed,
        slow_ms: cfg.slow_ms,
    })
}

fn handle_ratchet_har(svc: &DroverService, opts: &HarCliOpts, json: bool) -> Result<()> {
    let out = run_ratchet_har(svc, opts)?;
    emit(json, &out.to_json_value(), |_| {
        print_har_report(&out.report, out.slow_ms, &out.filed);
    })
}

fn print_har_report(report: &drover_core::har::HarReport, slow_ms: u64, filed: &[drover_core::har::FiledFinding]) {
    println!(
        "HAR summary: {} requests, {} bytes, {} dupes, {} slow (>{slow_ms}ms), max waterfall {}ms",
        report.requests, report.bytes, report.dupes, report.slow, report.max_waterfall_ms
    );
    for s in &report.screens {
        println!(
            "  screen `{}`: {} reqs, {} bytes, {} dupes, {} slow, waterfall {}ms",
            s.screen, s.requests, s.bytes, s.dupes, s.slow, s.waterfall_ms
        );
        for ep in &s.slowest_endpoints {
            println!(
                "    slowest: {} {}{} ({:.0}ms, {} bytes, status {})",
                ep.method, ep.host, ep.path, ep.time_ms, ep.bytes, ep.status
            );
        }
    }
    for b in &report.budget_breaches {
        println!("  budget breach: {}", b.detail);
    }
    for f in &report.findings {
        println!(
            "  finding [{}]: {} ({}{}, screen `{}`)",
            f.class().as_str(),
            f.kind.summary(),
            f.host,
            f.path,
            f.screen
        );
    }
    for f in filed {
        if f.held_public {
            println!("  held (public tracker): {} on `{}`", f.kind, f.screen);
        } else if let Some(issue) = f.issue {
            let tag = if f.deduped { "deduped" } else { "filed" };
            println!("  {tag} #{issue}: {} on `{}`", f.kind, f.screen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_fast_path, BenchCmd, Cli, CliSignalSeverity, Cmd, HeavyCmd, PrsCmd, RatchetCmd, SetupCmd};
    use clap::{CommandFactory, Parser};

    #[test]
    fn heavy_commands_skip_the_fast_path_and_still_parse_with_clap() {
        for argv in [
            vec!["heavy", "status"],
            vec!["--json", "heavy", "run", "--repo", "demo", "--", "cargo", "build"],
        ] {
            let args: Vec<String> = argv.iter().map(ToString::to_string).collect();
            assert!(parse_fast_path(&args).is_none(), "{argv:?} must reach clap");
        }
        let run = Cli::try_parse_from(["drover", "heavy", "run", "--repo", "demo", "--", "cargo", "build"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            &run,
            Some(Cmd::Heavy { sub: HeavyCmd::Run { repo, wait_secs: 1800, command } })
                if repo == "demo" && command.len() == 2
        ));
    }

    #[test]
    fn setup_and_ratchet_setup_cli_parse() {
        let scan = Cli::try_parse_from(["drover", "setup", "scan", "demo", "--items"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            &scan,
            Some(Cmd::Setup {
                sub: SetupCmd::Scan { repo, items: true, dir: None }
            }) if repo == "demo"
        ));
        let ls = Cli::try_parse_from(["drover", "setup", "ls", "--repo", "demo"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            &ls,
            Some(Cmd::Setup {
                sub: SetupCmd::Ls { repo: Some(r) }
            }) if r == "demo"
        ));
        let ratchet_setup = Cli::try_parse_from(["drover", "ratchet", "setup", "--repo", "demo", "--scan"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            &ratchet_setup,
            Some(Cmd::Ratchet {
                sub: RatchetCmd::Setup { repo: Some(r), scan: true, items: false, dir: None }
            }) if r == "demo"
        ));
        let ratchet_bugs = Cli::try_parse_from(["drover", "ratchet", "bugs", "--repo", "demo", "--lang", "rust"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            &ratchet_bugs,
            Some(Cmd::Ratchet {
                sub: RatchetCmd::Bugs { repo: Some(r), lang: Some(l), mutants: false, .. }
            }) if r == "demo" && l == "rust"
        ));
        let ratchet_inv = Cli::try_parse_from(["drover", "ratchet", "invariants"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            &ratchet_inv,
            Some(Cmd::Ratchet {
                sub: RatchetCmd::Invariants { kind, .. }
            }) if kind == drover_core::ratchet::invariants::DEFAULT_KIND
        ));
    }

    #[test]
    fn ratchet_har_cli_parse() {
        let parsed = Cli::try_parse_from([
            "drover",
            "ratchet",
            "har",
            "demo",
            "--dir",
            "/tmp/hars",
            "--slow-ms",
            "300",
            "--allow-host",
            "app.example",
            "--file",
        ])
        .ok()
        .map(|c| c.cmd);
        assert!(matches!(
            &parsed,
            Some(Cmd::Ratchet {
                sub: RatchetCmd::Har {
                    repo,
                    dir,
                    slow_ms: Some(300),
                    allow_host,
                    file: true,
                    delete_after: false,
                }
            }) if repo == "demo" && dir == std::path::Path::new("/tmp/hars") && allow_host == &["app.example"]
        ));
    }

    #[test]
    fn ratchet_har_help_mentions_public_tracker_policy_and_default_slow_ms() -> anyhow::Result<()> {
        let cmd = Cli::command();
        let mut har_cmd = cmd
            .get_subcommands()
            .find(|c| c.get_name() == "ratchet")
            .and_then(|c| c.get_subcommands().find(|s| s.get_name() == "har"))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing `drover ratchet har` subcommand"))?;
        let help = har_cmd.render_long_help().to_string();
        assert!(
            help.contains("security findings are held locally on public GitHub trackers"),
            "help text must mention public GitHub tracker policy:\n{help}"
        );
        let default_slow = drover_core::har::AnalysisConfig::default().slow_ms;
        assert!(
            help.contains(&format!("default: {default_slow}")),
            "help text must match AnalysisConfig::default().slow_ms ({default_slow}):\n{help}"
        );
        Ok(())
    }

    const RAW_HAR_WITH_SECRET: &str = r#"{"log":{"entries":[{"startedDateTime":"2026-01-01T00:00:00.000Z","time":100.0,"request":{"method":"GET","url":"https://app.example/api","headers":[{"name":"Authorization","value":"Bearer supersecret99"}],"queryString":[],"cookies":[]},"response":{"status":200,"headers":[],"cookies":[],"content":{"size":2,"mimeType":"application/json","text":"{}"}}}]}}"#;

    struct HarFixture {
        root: std::path::PathBuf,
        har_dir: std::path::PathBuf,
        har_file: std::path::PathBuf,
        svc: super::DroverService,
    }

    impl Drop for HarFixture {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.root));
        }
    }

    fn setup_har_fixture(name: &str) -> anyhow::Result<HarFixture> {
        let root = std::env::temp_dir().join(format!("drover-cli-har-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let har_dir = root.join("hars");
        std::fs::create_dir_all(&har_dir)?;
        let har_file = har_dir.join("home.har");
        std::fs::write(&har_file, RAW_HAR_WITH_SECRET)?;
        let mut cfg = super::Config {
            state_db: root.join("state.db"),
            ..super::Config::default()
        };
        cfg.repo.insert("demo".into(), super::RepoConfig::default());
        Ok(HarFixture {
            root,
            har_dir,
            har_file,
            svc: super::DroverService::open(cfg)?,
        })
    }

    fn har_opts(repo: &str, dir: std::path::PathBuf, allow_host: Vec<String>, delete_after: bool) -> super::HarCliOpts {
        super::HarCliOpts {
            repo: repo.into(),
            dir,
            slow_ms: None,
            allow_host,
            file: false,
            delete_after,
        }
    }

    #[test]
    fn ratchet_har_validates_repo_and_dir_before_scrubbing() -> anyhow::Result<()> {
        let fx = setup_har_fixture("val")?;

        let bad_repo = super::handle_ratchet_har(
            &fx.svc,
            &har_opts("unknown-repo", fx.har_dir.clone(), Vec::new(), true),
            true,
        );
        assert!(bad_repo.is_err(), "unknown repo must be rejected");
        assert_eq!(
            std::fs::read_to_string(&fx.har_file)?,
            RAW_HAR_WITH_SECRET,
            "raw HAR must not be scrubbed/deleted when repo is invalid"
        );

        let missing_dir = super::handle_ratchet_har(
            &fx.svc,
            &har_opts("demo", fx.root.join("does-not-exist"), Vec::new(), false),
            true,
        );
        assert!(missing_dir.is_err(), "missing --dir must be rejected");

        let file_as_dir =
            super::handle_ratchet_har(&fx.svc, &har_opts("demo", fx.har_file.clone(), Vec::new(), true), true);
        assert!(file_as_dir.is_err(), "non-directory --dir must be rejected");
        assert_eq!(
            std::fs::read_to_string(&fx.har_file)?,
            RAW_HAR_WITH_SECRET,
            "file passed to --dir must not be mutated"
        );

        let valid = har_opts("demo", fx.har_dir.clone(), vec!["app.example".into()], false);
        super::handle_ratchet_har(&fx.svc, &valid, true)?;
        let scrubbed = std::fs::read_to_string(&fx.har_file)?;
        assert!(!scrubbed.contains("supersecret99"), "secret must be scrubbed");
        assert!(
            scrubbed.contains("<redacted>"),
            "scrubbed HAR should remain with redaction marker"
        );
        Ok(())
    }

    #[test]
    fn ratchet_har_scrubs_multipart_and_rejects_malformed_hars_safely() -> anyhow::Result<()> {
        let fx = setup_har_fixture("edges")?;
        std::fs::write(
            &fx.har_file,
            r#"{"log":{"entries":[{"request":{"method":"POST","url":"https://user:password@app.example/?token=canary","postData":{"mimeType":"multipart/form-data; boundary=xyz","text":"--xyz\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nCanaryPass42\r\n--xyz--\r\n"}},"response":{"status":200}}]}}"#,
        )?;
        super::handle_ratchet_har(&fx.svc, &har_opts("demo", fx.har_dir.clone(), Vec::new(), false), true)?;
        let retained = std::fs::read_to_string(&fx.har_file)?;
        assert!(!retained.contains("CanaryPass42"), "{retained}");
        assert!(!retained.contains("user:password"), "{retained}");
        assert!(retained.contains("https://<redacted>@app.example/"), "{retained}");

        for bad in [
            r#"{"log":{"entries":[{"request":{"cookies":"session=CanarySensitive42","method":"POST","url":"https://app.example/"},"response":{"status":200}}]}}"#,
            r#"{"log":{}}"#,
        ] {
            std::fs::write(&fx.har_file, bad)?;
            let err =
                super::handle_ratchet_har(&fx.svc, &har_opts("demo", fx.har_dir.clone(), Vec::new(), false), true)
                    .err()
                    .ok_or_else(|| anyhow::anyhow!("malformed HAR must fail"))?;
            let rendered = format!("{err:#}");
            assert!(!fx.har_file.exists(), "raw malformed HAR must be deleted");
            assert!(
                !rendered.contains("CanarySensitive42"),
                "error leaked secret: {rendered}"
            );
        }
        Ok(())
    }

    const RAW_HAR_JSON_KEYS_AND_TUPLES: &str = r#"{
        "log": {
            "entries": [{
                "request": {
                    "method": "POST",
                    "url": "https://app.example/batch?token=urlCanaryTok1",
                    "headers": [],
                    "queryString": [{"name": "token", "value": "urlCanaryTok1"}],
                    "cookies": [],
                    "postData": {
                        "mimeType": "application/json",
                        "text": "{\"https://app.example/cb?token=keyCanaryTok2&page=1\":{\"status\":200},\"https://keyCanaryUser:keyCanaryPass@app.example/items\":{\"keep\":\"benign-json-val\"},\"headers\":[[\"Authorization\",\"Bearer tupleCanaryBearer3\"],[\"X-Api-Key\",\"tupleCanaryApiKey4\"],[\"Cookie\",\"sid=tupleCanaryCookie5\"],[\"password\",\"tupleCanaryPass6\"],[\"X-Request-Id\",\"req-keep-42\"]]}"
                    }
                },
                "response": {
                    "status": 200,
                    "headers": [],
                    "cookies": [],
                    "content": {
                        "size": 64,
                        "mimeType": "application/json",
                        "text": "{\"https://respCanaryUser:respCanaryPass@app.example/me?api_key=respKeyCanary7\":\"ok\",\"pairs\":[[\"Authorization\",\"respTupleCanary8\"]]}"
                    }
                }
            }]
        }
    }"#;

    #[test]
    fn ratchet_har_scrubs_json_object_keys_and_credential_tuples_in_retained_har_and_cli_json() -> anyhow::Result<()> {
        let fx = setup_har_fixture("json-keys-tuples")?;
        std::fs::write(&fx.har_file, RAW_HAR_JSON_KEYS_AND_TUPLES)?;

        let out = super::run_ratchet_har(&fx.svc, &har_opts("demo", fx.har_dir.clone(), Vec::new(), false))?;
        assert!(
            !out.report.findings.is_empty(),
            "expected finding so CLI JSON output embeds redacted HAR entry"
        );
        let retained = std::fs::read_to_string(&fx.har_file)?;
        let cli_json = serde_json::to_string_pretty(&out.to_json_value())?;

        for (label, text) in [("retained HAR", &retained), ("CLI JSON output", &cli_json)] {
            for secret in [
                "urlCanaryTok1",
                "keyCanaryTok2",
                "keyCanaryUser:keyCanaryPass",
                "tupleCanaryBearer3",
                "tupleCanaryApiKey4",
                "tupleCanaryCookie5",
                "tupleCanaryPass6",
                "respCanaryUser:respCanaryPass",
                "respKeyCanary7",
                "respTupleCanary8",
            ] {
                assert!(!text.contains(secret), "{label} leaked `{secret}`:\n{text}");
            }
            assert!(
                text.contains("https://app.example/cb?token=<redacted>&page=1"),
                "{label} missing scrubbed query URL key:\n{text}"
            );
            assert!(
                text.contains("https://<redacted>@app.example/items"),
                "{label} missing scrubbed userinfo URL key:\n{text}"
            );
            assert!(
                text.contains("benign-json-val"),
                "{label} dropped benign value:\n{text}"
            );
            assert!(text.contains("req-keep-42"), "{label} dropped benign tuple:\n{text}");
        }
        Ok(())
    }

    #[test]
    fn signal_cli_parses_beacon_and_queue_flags() {
        let default = Cli::try_parse_from([
            "drover",
            "signal",
            "demo",
            "--source",
            "beacon",
            "--key",
            "sig-1",
            "--text",
            "High error rate",
        ])
        .ok()
        .map(|c| c.cmd);
        assert!(matches!(
            &default,
            Some(Cmd::Signal {
                repo,
                source,
                key,
                text,
                issue: false,
                queue: false,
                severity: CliSignalSeverity::Warn,
            }) if repo == "demo" && source == "beacon" && key == "sig-1" && text == "High error rate"
        ));

        let crash = Cli::try_parse_from([
            "drover",
            "signal",
            "demo",
            "--source",
            "beacon",
            "--key",
            "crash-1",
            "--text",
            "Worker panic",
            "--issue",
            "--queue",
            "--severity",
            "crash",
        ])
        .ok()
        .map(|c| c.cmd);
        assert!(matches!(
            &crash,
            Some(Cmd::Signal {
                issue: true,
                queue: true,
                severity: CliSignalSeverity::Crash,
                ..
            })
        ));
    }

    #[test]
    fn prs_edit_takes_a_body_or_a_body_file_not_both() {
        let parsed = Cli::try_parse_from([
            "drover",
            "prs",
            "edit",
            "demo",
            "7",
            "--body-file",
            "b.md",
            "--title",
            "t",
        ]);
        let edit = parsed.ok().map(|c| c.cmd);
        assert!(
            matches!(
                &edit,
                Some(Cmd::Prs {
                    sub: PrsCmd::Edit {
                        number: 7,
                        body: None,
                        body_file: Some(_),
                        title: Some(_),
                        ..
                    }
                })
            ),
            "parsed as an edit with a body file and a title"
        );
        let both = Cli::try_parse_from([
            "drover",
            "prs",
            "edit",
            "demo",
            "7",
            "--body",
            "b",
            "--body-file",
            "b.md",
        ]);
        assert!(both.is_err(), "--body and --body-file conflict");
    }

    const COMMANDS_DOC: &str = include_str!("../../../docs/commands.md");

    fn command_paths() -> Vec<String> {
        let mut paths = Vec::new();
        for cmd in Cli::command().get_subcommands() {
            let top = format!("drover {}", cmd.get_name());
            let subs: Vec<String> = cmd
                .get_subcommands()
                .map(|s| format!("{top} {}", s.get_name()))
                .collect();
            if subs.is_empty() {
                paths.push(top);
            } else {
                paths.extend(subs);
            }
        }
        paths
    }

    #[test]
    fn docs_cover_every_command() {
        let missing: Vec<String> = command_paths()
            .into_iter()
            .filter(|p| !COMMANDS_DOC.contains(&format!("`{p}")))
            .collect();
        assert_eq!(
            missing,
            Vec::<String>::new(),
            "docs/commands.md does not document these commands"
        );
    }

    #[test]
    fn bench_cli_parses_status_and_idle_pass_invocations() {
        let status = Cli::try_parse_from(["drover", "bench", "status", "--ms"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            status,
            Some(Cmd::Bench {
                sub: BenchCmd::Status { ms: true, .. }
            })
        ));
        let idle = Cli::try_parse_from(["drover", "bench", "idle-pass", "--peak-mb"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            idle,
            Some(Cmd::Bench {
                sub: BenchCmd::IdlePass {
                    peak_mb: true,
                    inner: false,
                    ..
                }
            })
        ));
        let idle_inner = Cli::try_parse_from(["drover", "bench", "idle-pass", "--passes", "3", "--inner"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            idle_inner,
            Some(Cmd::Bench {
                sub: BenchCmd::IdlePass {
                    passes: 3,
                    inner: true,
                    ..
                }
            })
        ));
    }

    #[test]
    fn bench_cli_parses_wall_invocations() {
        let wall = Cli::try_parse_from([
            "drover",
            "bench",
            "wall",
            "--clean-rust-workspace",
            "--",
            "cargo",
            "check",
            "--workspace",
        ])
        .ok()
        .map(|c| c.cmd);
        assert!(matches!(
            wall,
            Some(Cmd::Bench {
                sub: BenchCmd::Wall {
                    clean_rust_workspace: true,
                    pm_install: false,
                    pm_script: None,
                    cmd,
                    ..
                }
            }) if cmd == ["cargo", "check", "--workspace"]
        ));
        let pm = Cli::try_parse_from(["drover", "bench", "wall", "--pm-install", "--pm-script", "build"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            pm,
            Some(Cmd::Bench {
                sub: BenchCmd::Wall {
                    pm_install: true,
                    pm_script: Some(script),
                    ..
                }
            }) if script == "build"
        ));
    }

    #[test]
    fn resume_conflict_requires_explicit_apply() {
        for apply in [false, true] {
            let mut args = vec!["drover", "queue", "resume-conflict", "demo", "42"];
            if apply {
                args.push("--apply");
            }
            let tail: Vec<String> = args.iter().skip(1).map(|s| (*s).to_string()).collect();
            assert_eq!(super::parse_fast_path(&tail), None);
            for global in [["--json", "queue"], ["--config=/tmp/d.toml", "queue"]] {
                let mut prefixed: Vec<String> = global.iter().map(|s| (*s).to_string()).collect();
                prefixed.extend(tail.iter().skip(1).cloned());
                assert_eq!(super::parse_fast_path(&prefixed), None);
            }
            assert!(matches!(
                Cli::try_parse_from(args).map(|c| c.cmd),
                Ok(Cmd::Queue { sub: super::QueueCmd::ResumeConflict { issue: 42, apply: flag, .. } }) if flag == apply
            ));
        }
    }

    #[test]
    fn queue_add_from_pr_and_prs_ready_cli_parse() {
        let adopt = Cli::try_parse_from(["drover", "queue", "add", "demo", "42", "--from-pr", "9"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            adopt,
            Some(Cmd::Queue {
                sub: super::QueueCmd::Add {
                    repo,
                    issue: 42,
                    from_pr: Some(9),
                    spike: false,
                    ..
                }
            }) if repo == "demo"
        ));
        assert!(
            Cli::try_parse_from(["drover", "queue", "add", "demo", "42", "--from-pr", "9", "--spike"]).is_err(),
            "--from-pr and --spike must conflict"
        );
        let ready = Cli::try_parse_from(["drover", "prs", "ready", "demo", "9"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            ready,
            Some(Cmd::Prs {
                sub: super::PrsCmd::Ready { repo, number: 9 }
            }) if repo == "demo"
        ));
    }

    fn parse_fast_argv(argv: &[&str]) -> Option<super::FastCmd> {
        let owned: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        super::parse_fast_path(&owned)
    }

    #[test]
    fn fast_path_dispatch_core_commands_and_fallbacks() {
        assert_eq!(parse_fast_argv(&["--version"]), Some(super::FastCmd::Version));
        assert_eq!(parse_fast_argv(&["-V"]), Some(super::FastCmd::Version));
        assert_eq!(
            parse_fast_argv(&["--json", "--config", "/tmp/d.toml", "status"]),
            Some(super::FastCmd::Status {
                config: Some(std::path::PathBuf::from("/tmp/d.toml")),
                json: true,
            })
        );
        assert_eq!(
            parse_fast_argv(&["status", "--config=/tmp/d.toml", "--json"]),
            Some(super::FastCmd::Status {
                config: Some(std::path::PathBuf::from("/tmp/d.toml")),
                json: true,
            })
        );
        assert_eq!(
            parse_fast_argv(&["drive", "--repo", "alpha"]),
            Some(super::FastCmd::Drive {
                config: None,
                repo: Some("alpha".into()),
            })
        );
        assert_eq!(
            parse_fast_argv(&["queue", "ls", "--repo=alpha", "--all", "--json"]),
            Some(super::FastCmd::QueueLs {
                config: None,
                json: true,
                repo: Some("alpha".into()),
                all: true,
            })
        );
        assert_eq!(
            parse_fast_argv(&["asks", "ls", "--all"]),
            Some(super::FastCmd::AsksLs {
                config: None,
                json: false,
                repo: None,
                all: true,
            })
        );
        assert_eq!(
            parse_fast_argv(&["lanes", "ls", "--repo", "alpha"]),
            Some(super::FastCmd::LanesLs {
                config: None,
                json: false,
                repo: Some("alpha".into()),
            })
        );
        assert_eq!(
            parse_fast_argv(&["events", "--repo", "alpha", "--limit", "25"]),
            Some(super::FastCmd::Events {
                config: None,
                json: false,
                repo: Some("alpha".into()),
                limit: 25,
            })
        );
    }

    #[test]
    fn fast_path_dispatch_bench_parity_and_clap_fallbacks() {
        for argv in [
            vec!["bench", "status", "--ms", "--iters", "10"],
            vec!["bench", "idle-pass", "--peak-mb", "--passes", "3", "--inner"],
            vec![
                "bench",
                "wall",
                "--prep",
                "true",
                "--clean-rust-workspace",
                "--pm-install",
                "--pm-script",
                "build",
                "--",
                "echo",
                "hi",
            ],
        ] {
            let fast = parse_fast_argv(&argv);
            let mut clap_argv = vec!["drover"];
            clap_argv.extend_from_slice(&argv);
            let clap_parsed = Cli::try_parse_from(&clap_argv).ok();
            match (fast, clap_parsed) {
                (
                    Some(super::FastCmd::Bench {
                        sub: fast_sub,
                        json: fast_json,
                    }),
                    Some(Cli {
                        json: clap_json,
                        cmd: Cmd::Bench { sub: clap_sub },
                        ..
                    }),
                ) => {
                    assert_eq!(fast_json, clap_json);
                    assert_eq!(fast_sub, clap_sub);
                }
                _ => panic!("expected fast-path and clap parity for {argv:?}"),
            }
        }

        for fallback in [
            vec!["--help"],
            vec!["-h"],
            vec!["status", "--help"],
            vec!["bench", "--help"],
            vec!["status", "--unknown"],
            vec!["drive", "--repo", "a", "--repo", "b"],
            vec!["events", "--limit", "nope"],
            vec!["serve"],
            vec!["queue", "add", "alpha", "1"],
        ] {
            assert_eq!(
                parse_fast_argv(&fallback),
                None,
                "expected None fallback for {fallback:?}"
            );
        }
    }

    #[test]
    fn queue_claim_cli_parses_flags_and_durations() {
        let default_claim = Cli::try_parse_from(["drover", "queue", "claim", "demo", "333", "--by", "t3-code"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            default_claim,
            Some(Cmd::Queue {
                sub: super::QueueCmd::Claim {
                    ref repo,
                    issue: 333,
                    ref by,
                    ttl: None,
                    force: false,
                }
            }) if repo == "demo" && by == "t3-code"
        ));

        let custom_claim = Cli::try_parse_from([
            "drover", "queue", "claim", "demo", "333", "--by", "claude", "--ttl", "30m", "--force",
        ])
        .ok()
        .map(|c| c.cmd);
        assert!(matches!(
            custom_claim,
            Some(Cmd::Queue {
                sub: super::QueueCmd::Claim {
                    issue: 333,
                    ttl: Some(1800),
                    force: true,
                    ..
                }
            })
        ));

        let secs_claim = Cli::try_parse_from([
            "drover", "queue", "claim", "demo", "333", "--by", "owner", "--ttl", "3600",
        ])
        .ok()
        .map(|c| c.cmd);
        assert!(matches!(
            secs_claim,
            Some(Cmd::Queue {
                sub: super::QueueCmd::Claim { ttl: Some(3600), .. }
            })
        ));

        assert!(
            Cli::try_parse_from(["drover", "queue", "claim", "demo", "333", "--by", "owner", "--ttl", "0"]).is_err()
        );
    }

    #[test]
    fn queue_unclaim_cli_parses_flags() {
        let unclaim = Cli::try_parse_from([
            "drover", "queue", "unclaim", "demo", "333", "--by", "t3-code", "--force",
        ])
        .ok()
        .map(|c| c.cmd);
        assert!(matches!(
            unclaim,
            Some(Cmd::Queue {
                sub: super::QueueCmd::Unclaim {
                    ref repo,
                    issue: 333,
                    by: Some(ref actor),
                    force: true,
                }
            }) if repo == "demo" && actor == "t3-code"
        ));

        let bare_unclaim = Cli::try_parse_from(["drover", "queue", "unclaim", "demo", "333"])
            .ok()
            .map(|c| c.cmd);
        assert!(matches!(
            bare_unclaim,
            Some(Cmd::Queue {
                sub: super::QueueCmd::Unclaim {
                    issue: 333,
                    by: None,
                    force: false,
                    ..
                }
            })
        ));
    }
}
