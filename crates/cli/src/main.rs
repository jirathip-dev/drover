#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI binary prints user-facing output to stdout/stderr"
)]

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use drover_core::config::{Config, ProviderKind, RepoConfig};
use drover_core::DroverService;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "drover",
    about = "Lean workflow lane orchestrator with MCP + Forgejo/GitHub integration"
)]
struct Cli {
    /// Path to drover.toml (defaults to ~/.config/drover/drover.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Output JSON instead of human-readable text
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
}

impl From<CliProvider> for ProviderKind {
    fn from(p: CliProvider) -> Self {
        match p {
            CliProvider::Anvil => Self::Anvil,
            CliProvider::Forgejo => Self::Forgejo,
            CliProvider::Github => Self::Github,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Initialize config file if it does not exist
    Init,
    /// Attach or update a git repo hosted on Forgejo or GitHub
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
    /// Show fleet status across all attached repos
    Status,
    /// Manage the issue queue
    Queue {
        #[command(subcommand)]
        sub: QueueCmd,
    },
    /// List or create issues on the attached repo host
    Issues {
        #[command(subcommand)]
        sub: IssuesCmd,
    },
    /// List or inspect PRs on the attached repo host
    Prs {
        #[command(subcommand)]
        sub: PrsCmd,
    },
    /// Inspect active shed agent lanes
    Lanes {
        #[command(subcommand)]
        sub: LanesCmd,
    },
    /// List, create, or answer owner asks (issue-level or fleet-wide)
    Asks {
        #[command(subcommand)]
        sub: AsksCmd,
    },
    /// Show recent workflow events
    Events {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    /// Push configured external git mirrors (with leak check)
    MirrorSync {
        #[arg(long)]
        repo: Option<String>,
    },
    /// Watch GitHub mirrors: file `nightly` bugs for red Actions runs, publish releases
    MirrorWatch {
        #[arg(long)]
        repo: Option<String>,
    },
    /// Prune completed/idle worktrees and enforce `worktree_budget_gb`
    Housekeep,
    /// Run due scheduled/nightly jobs
    Jobs {
        #[command(subcommand)]
        sub: JobsCmd,
    },
    /// Encrypted R2 backup via Litestream (drover.db + anvil.db)
    Backup {
        #[command(subcommand)]
        sub: BackupCmd,
    },
    /// Run one workflow drive tick immediately
    Drive {
        #[arg(long)]
        repo: Option<String>,
    },
    /// Run HTTP /api/v1, SSE, Streamable HTTP /mcp, and 4-tab monitor UI
    Serve {
        #[arg(long)]
        bind: Option<String>,
        /// Background drive interval in seconds (0 disables automatic ticks)
        #[arg(long, default_value_t = 30)]
        drive_secs: u64,
        /// External UI dist directory (e.g. drover-ui/dist); default: `ui_dir` in the config
        #[arg(long)]
        ui_dir: Option<PathBuf>,
    },
    /// Run MCP JSON-RPC server over stdio
    Mcp,
    /// Install the release build of the channel's head (and the UI's), swap it in, restart `dev.drover.serve`
    SelfUpdate {
        /// Say what would install; change nothing
        #[arg(long)]
        dry_run: bool,
        /// Branch to follow instead of `[self_update] channel` (`main` or `staging`)
        #[arg(long)]
        channel: Option<String>,
        /// Binary to replace (default: this one)
        #[arg(long)]
        exe: Option<PathBuf>,
        /// Swap the binary but do not restart `dev.drover.serve`
        #[arg(long)]
        no_restart: bool,
    },
    /// Install or check drover's launchd/systemd jobs (`dev.drover.serve`, `dev.drover.backup`)
    Timer {
        #[command(subcommand)]
        sub: TimerCmd,
    },
    /// Manage revocable Bearer agent keys for Streamable HTTP /mcp
    Key {
        #[command(subcommand)]
        sub: KeyCmd,
    },
}

#[derive(Subcommand)]
enum TimerCmd {
    /// Write and load each job; idempotent. A job file with other contents is kept unless `--force`
    Install {
        #[arg(long)]
        force: bool,
    },
    /// Each job's files against this build, and whether it is loaded (exit 1 when one is not current)
    Status,
}

#[derive(Subcommand)]
enum JobsCmd {
    /// List every job of one or all repos (built-in `nightly` and `rethink`, then configured jobs)
    Ls {
        #[arg(long)]
        repo: Option<String>,
    },
    /// Run due jobs now
    Run {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum BackupCmd {
    /// Write ~/.config/drover/backup/litestream.yml
    Install,
    /// Stream drover.db + `extra_dbs` to R2 with SSE-C encryption
    Stream,
}

#[derive(Subcommand)]
enum QueueCmd {
    Ls {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Add {
        repo: String,
        issue: u64,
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
    Create { name: String },
    Ls,
    Revoke { name: String },
}

fn print_json<T: serde::Serialize>(val: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(val)?);
    Ok(())
}

/// This binary, resolved through symlinks: what the jobs run and `self-update` replaces.
fn this_exe() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.canonicalize()?)
}

fn print_timer(rows: &[drover_core::timer::JobRow], json: bool) -> Result<()> {
    if json {
        return print_json(&rows);
    }
    for r in rows {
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
    Ok(())
}

fn timer(sub: &TimerCmd, cfg: &Config, cfg_path: &std::path::Path, json: bool) -> Result<()> {
    let exe = this_exe()?;
    let rows = match sub {
        TimerCmd::Install { force } => drover_core::timer::install(cfg, cfg_path, &exe, *force)?,
        TimerCmd::Status => drover_core::timer::status(cfg, cfg_path, &exe)?,
    };
    print_timer(&rows, json)?;
    if !rows.iter().all(drover_core::timer::JobRow::ok) {
        std::process::exit(1);
    }
    Ok(())
}

fn self_update(
    cfg: &Config,
    cfg_path: &std::path::Path,
    opts: &drover_core::self_update::UpdateOpts,
    json: bool,
) -> Result<()> {
    let rep = drover_core::self_update::run(cfg, cfg_path, opts);
    if json {
        print_json(&rep)?;
    } else {
        for l in &rep.lines {
            println!("{l}");
        }
    }
    if !rep.ok {
        std::process::exit(1);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    // `drover <version> (<sha>)`: `self-update` reads the commit back from a downloaded binary.
    let version: &'static str = drover_core::version_line().leak();
    let cli = Cli::from_arg_matches(&Cli::command().version(version).get_matches())?;
    let cfg_path = cli.config.unwrap_or_else(Config::default_path);

    match cli.cmd {
        Cmd::Init => {
            if cfg_path.exists() {
                println!("Config already exists at {}", cfg_path.display());
            } else {
                let cfg = Config::default();
                cfg.save(&cfg_path)?;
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
            let mut cfg = if cfg_path.exists() {
                Config::load(&cfg_path)?
            } else {
                Config::default()
            };
            cfg.repo.insert(
                name.clone(),
                RepoConfig {
                    provider: provider.into(),
                    slug: slug.clone(),
                    api_url,
                    web_url,
                    token_file,
                    clone_url,
                    integration,
                    check_cmd,
                    max_in_flight,
                    max_rounds: 3,
                    auto_recovery: true,
                    paused,
                    update_before_review: true,
                    serialize_overlaps: true,
                    heavy,
                    serial: Vec::new(),
                    roles: vec!["impl".into(), "rev".into()],
                    role_labels: BTreeMap::new(),
                    host_tools_skip: Vec::new(),
                    mirror: Vec::new(),
                    local_nightly: false,
                    nightly_cmd: None,
                    ci_flaky_retries: 1,
                    job: BTreeMap::new(),
                    max_job_lanes: 1,
                    agent,
                    model,
                    review_agent: None,
                    review_model: None,
                    account: None,
                    ..RepoConfig::default()
                },
            );
            cfg.save(&cfg_path)?;
            println!("Attached repo `{name}` ({slug}) in {}", cfg_path.display());
            return Ok(());
        }
        _ => {}
    }

    let cfg = if cfg_path.exists() {
        Config::load(&cfg_path)?
    } else {
        Config::default()
    };
    let bind_default = cfg.bind.clone();
    let ui_dir_default = cfg.ui_dir.clone();
    // Neither opens the state DB: a self-update must not migrate it before the new build is checked.
    match cli.cmd {
        Cmd::SelfUpdate {
            dry_run,
            channel,
            exe,
            no_restart,
        } => {
            let exe = match exe {
                Some(e) => e.canonicalize()?,
                None => this_exe()?,
            };
            let opts = drover_core::self_update::UpdateOpts {
                exe,
                dry_run,
                channel,
                restart: !no_restart,
            };
            return self_update(&cfg, &cfg_path, &opts, cli.json);
        }
        Cmd::Timer { sub } => return timer(&sub, &cfg, &cfg_path, cli.json),
        _ => {}
    }
    let svc = Arc::new(DroverService::open_with_path(cfg, Some(cfg_path.clone()))?);

    match cli.cmd {
        Cmd::Status => {
            let snap = svc.status()?;
            if cli.json {
                print_json(&snap)?;
            } else {
                for r in &snap.repos {
                    println!(
                        "{:<14} {:<7} {:<24} in_flight={}/{}{} queued={} asks={}",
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
                println!(
                    "lanes={} open_asks={} recent_events={}",
                    snap.active_lanes.len(),
                    snap.open_asks.len(),
                    snap.recent_events.len()
                );
            }
        }
        Cmd::Queue { sub } => match sub {
            QueueCmd::Ls { repo, all } => {
                let items = svc.queue_list(repo.as_deref(), all)?;
                if cli.json {
                    print_json(&items)?;
                } else {
                    for it in items {
                        println!(
                            "{} #{} [{}] pr={:?} blockers={:?} {}",
                            it.repo,
                            it.issue,
                            it.stage.as_str(),
                            it.pr_number,
                            it.blocked_by,
                            it.title.unwrap_or_default()
                        );
                    }
                }
            }
            QueueCmd::Add { repo, issue } => {
                let item = svc.queue_add(&repo, issue, "cli")?;
                print_json(&item)?;
            }
            QueueCmd::Rm { repo, issue } => {
                let removed = svc.queue_remove(&repo, issue, "cli")?;
                println!("removed={removed}");
            }
            QueueCmd::Reorder { repo, issues } => {
                svc.queue_reorder(&repo, &issues, "cli")?;
                println!("reordered `{repo}`");
            }
            QueueCmd::Blockers { repo, issue, blockers } => {
                svc.queue_set_blockers(&repo, issue, &blockers, "cli")?;
                println!("updated blockers for {repo} #{issue}");
            }
        },
        Cmd::Issues { sub } => match sub {
            IssuesCmd::Ls { repo, all } => {
                let issues = svc.list_issues(&repo, !all)?;
                if cli.json {
                    print_json(&issues)?;
                } else {
                    for i in issues {
                        println!("#{} [{}] {} ({})", i.number, i.state, i.title, i.url);
                    }
                }
            }
            IssuesCmd::New {
                repo,
                title,
                body,
                labels,
                enqueue,
            } => {
                let issue = svc.create_issue(&repo, &title, &body, &labels, enqueue, "cli")?;
                print_json(&issue)?;
            }
        },
        Cmd::Prs { sub } => match sub {
            PrsCmd::Ls { repo, all } => {
                let prs = svc.list_prs(&repo, !all)?;
                if cli.json {
                    print_json(&prs)?;
                } else {
                    for p in prs {
                        println!(
                            "PR #{} [{}] {} -> {} {} ({})",
                            p.number, p.state, p.head_branch, p.base_branch, p.title, p.url
                        );
                    }
                }
            }
            PrsCmd::Diff { repo, number } => {
                let diff = svc.pr_diff(&repo, number)?;
                println!("{diff}");
            }
        },
        Cmd::Lanes { sub } => match sub {
            LanesCmd::Ls { repo } => {
                let lanes = svc.list_lanes(repo.as_deref())?;
                if cli.json {
                    print_json(&lanes)?;
                } else {
                    for l in lanes {
                        println!(
                            "{} state={} repo={:?} issue={:?} role={:?}",
                            l.name, l.state, l.repo, l.issue, l.role
                        );
                    }
                }
            }
            LanesCmd::Tail { name, lines } => {
                println!("{}", svc.read_lane_tail(&name, lines)?);
            }
        },
        Cmd::Asks { sub } => match sub {
            AsksCmd::Ls { repo, all } => {
                let asks = svc.list_asks(repo.as_deref(), !all)?;
                if cli.json {
                    print_json(&asks)?;
                } else {
                    for a in asks {
                        let scope = a.issue.map_or_else(|| "fleet".into(), |n| format!("#{n}"));
                        println!("{} {} {} [{}] {}", a.id, a.repo, scope, a.kind, a.question);
                    }
                }
            }
            AsksCmd::New {
                repo,
                question,
                issue,
                kind,
                options,
            } => {
                let ask = svc.create_ask(&repo, issue, &kind, &question, &options, "cli")?;
                print_json(&ask)?;
            }
            AsksCmd::Answer { id, choice } => {
                let ask = svc.answer_ask(&id, &choice, "cli")?;
                print_json(&ask)?;
            }
        },
        Cmd::Events { repo, limit } => {
            let evs = svc.recent_events(repo.as_deref(), limit)?;
            if cli.json {
                print_json(&evs)?;
            } else {
                for e in evs {
                    println!("{} {} {} {:?} {}", e.seq, e.repo, e.kind, e.issue, e.data);
                }
            }
        }
        Cmd::MirrorSync { repo } => {
            let res = svc.sync_mirrors(repo.as_deref(), "cli")?;
            print_json(&res)?;
        }
        Cmd::MirrorWatch { repo } => {
            let res = svc.watch_mirrors(repo.as_deref(), "cli")?;
            print_json(&res)?;
        }
        Cmd::Housekeep => {
            let res = svc.housekeep("cli")?;
            print_json(&res)?;
        }
        Cmd::Jobs { sub } => match sub {
            JobsCmd::Ls { repo } => {
                let res = drover_core::ops::list_jobs(&svc.config_snapshot()?, repo.as_deref())?;
                print_json(&res)?;
            }
            JobsCmd::Run { repo, force } => {
                let res = svc.run_due_jobs(force, repo.as_deref(), "cli")?;
                print_json(&res)?;
            }
        },
        Cmd::Backup { sub } => match sub {
            BackupCmd::Install => {
                let cfg_snap = svc.config_snapshot()?;
                let path = drover_core::ops::write_litestream_config(&cfg_snap)?;
                println!("{}", path.display());
            }
            BackupCmd::Stream => {
                let cfg_snap = svc.config_snapshot()?;
                drover_core::ops::run_backup_stream(&cfg_snap)?;
            }
        },
        Cmd::Drive { repo } => {
            let reps = svc.drive_now(repo.as_deref(), "cli")?;
            print_json(&reps)?;
        }
        Cmd::Serve {
            bind,
            drive_secs,
            ui_dir,
        } => {
            let addr = bind.unwrap_or(bind_default);
            drover_server::serve(svc, &addr, drive_secs, ui_dir.or(ui_dir_default)).await?;
        }
        Cmd::Mcp => {
            drover_server::mcp::serve_stdio(&svc)?;
        }
        Cmd::Key { sub } => match sub {
            KeyCmd::Create { name } => {
                let token = svc.create_agent_key(&name)?;
                println!("{token}");
            }
            KeyCmd::Ls => {
                let keys = svc.list_agent_keys()?;
                if cli.json {
                    print_json(&keys)?;
                } else {
                    for k in keys {
                        println!("{:<20} created={} revoked={:?}", k.name, k.created_at, k.revoked_at);
                    }
                }
            }
            KeyCmd::Revoke { name } => {
                let ok = svc.revoke_agent_key(&name)?;
                println!("revoked={ok}");
            }
        },
        Cmd::Init | Cmd::Attach { .. } | Cmd::SelfUpdate { .. } | Cmd::Timer { .. } => {}
    }

    Ok(())
}
