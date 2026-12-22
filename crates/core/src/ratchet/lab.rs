//! The real processes behind the ratchet: `sh` with a budget, and a PR's base and head trees through git.
//!
//! No `#[cfg(test)]` in this file: gatekeeper's test-sleeps gate reads everything after one as test code.

use super::check::Lab;
use super::measure::{self, NetworkAb, Runner};
use super::recipe::{self, Metric, Network, Resolved, Tree};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs a measure under `sh -c` in its own process group, killing the whole group past its budget.
#[derive(Default)]
pub(crate) struct ShellRunner {
    fixed_bugs: Option<BTreeSet<u64>>,
}

impl ShellRunner {
    pub(crate) fn with_fixed_bugs(fixed_bugs: BTreeSet<u64>) -> Self {
        Self {
            fixed_bugs: Some(fixed_bugs),
        }
    }
}

impl ShellRunner {
    fn exec(&self, cwd: &Path, cmd: &str, budget_secs: u64, env: &[(&str, &str)]) -> Result<String> {
        self.exec_within(cwd, cmd, Duration::from_secs(budget_secs.max(1)), env)
    }

    pub(crate) fn exec_within(&self, cwd: &Path, cmd: &str, budget: Duration, env: &[(&str, &str)]) -> Result<String> {
        if env.is_empty() {
            if let Some(result) = try_run_builtin_scanner(cwd, cmd, self.fixed_bugs.as_ref()) {
                return result;
            }
        }
        let mut command = Command::new("sh");
        command
            .args(["-c", cmd])
            .current_dir(cwd)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        if let Some(ref bugs) = self.fixed_bugs {
            command.env(super::bugs::FIXED_BUGS_ENV, super::bugs::format_fixed_bugs_list(bugs));
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("starting measure `{cmd}` in {}", cwd.display()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("measure `{cmd}`: no stdout"))?;
        let (eof_tx, eof_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let reader = std::thread::spawn(move || {
            let mut out = String::new();
            let res = stdout.read_to_string(&mut out).map(|_| out);
            eof_tx.send(()).ok();
            res
        });
        let status = wait_for_child(&mut child, &eof_rx, cmd, budget)?;
        let out = reader
            .join()
            .map_err(|_| anyhow!("measure `{cmd}`: reading its output failed"))?
            .with_context(|| format!("measure `{cmd}`: reading its output"))?;
        if !status.success() {
            bail!("measure `{cmd}` failed ({status})");
        }
        Ok(out)
    }
}

fn kill_process_group(pid: u32) {
    // The measure's own children (a build, a bench) go too, not just `sh`.
    drop(
        Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    );
}

fn wait_for_child(
    child: &mut std::process::Child,
    eof_rx: &std::sync::mpsc::Receiver<()>,
    cmd: &str,
    budget: Duration,
) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + budget;
    let mut stdout_closed = false;
    let mut poll = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            // Always kill the group: a child left running (`server &`) may hold stdout open, or may have redirected
            // it away and so be invisible to the reader, and either way must not outlive the measure.
            kill_process_group(child.id());
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            kill_process_group(child.id());
            drop(child.kill());
            drop(child.wait());
            bail!("measure `{cmd}` ran past its budget of {}s", budget.as_secs());
        }
        let wait = poll.min(deadline.saturating_duration_since(now));
        if stdout_closed {
            std::thread::sleep(wait);
        } else if eof_rx.recv_timeout(wait).is_ok() {
            stdout_closed = true;
            continue;
        }
        poll = (poll * 2).min(Duration::from_millis(50));
    }
}

impl Runner for ShellRunner {
    fn run(&self, cwd: &Path, cmd: &str, budget_secs: u64) -> Result<String> {
        self.exec(cwd, cmd, budget_secs, &[])
    }

    fn run_with_env(&self, cwd: &Path, cmd: &str, budget_secs: u64, env: &[(&str, &str)]) -> Result<String> {
        self.exec(cwd, cmd, budget_secs, env)
    }
}

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(git_raw(dir, args)?.trim().to_string())
}

/// `git args` in `dir`: its raw stdout bytes.
fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("git {} in {}", args.join(" "), dir.display()))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// `git args` in `dir`: its stdout as is.
fn git_raw(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args)?).into_owned())
}

/// The commit checked out in `dir`, or `unknown`.
pub(crate) fn head_sha(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"]).unwrap_or_else(|_| "unknown".into())
}

/// This machine's name, which held values are tied to.
pub(crate) fn host_name() -> String {
    Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

/// This drover binary, for `{drover}` in a measure.
pub(crate) fn drover_exe() -> String {
    std::env::current_exe().map_or_else(|_| "drover".into(), |p| p.display().to_string())
}

const MAX_GIT_SYMLINK_HOPS: usize = 8;

enum GitTreeEntry {
    File(String),
    Symlink(String),
    Tree,
    Other,
}

fn parse_ls_tree_entry(raw: &[u8], expected_path: &str) -> Option<GitTreeEntry> {
    let record = raw.split(|&b| b == 0).next().filter(|r| !r.is_empty())?;
    let tab = record.iter().position(|&b| b == b'\t')?;
    let header = std::str::from_utf8(record.get(..tab)?).ok()?;
    let path = std::str::from_utf8(record.get(tab.saturating_add(1)..)?).ok()?;
    if path != expected_path {
        return None;
    }
    let mut parts = header.split_whitespace();
    let mode = parts.next()?;
    let kind = parts.next()?;
    let oid = parts.next()?;
    match (mode, kind) {
        ("100644" | "100755", "blob") => Some(GitTreeEntry::File(oid.to_string())),
        ("120000", "blob") => Some(GitTreeEntry::Symlink(oid.to_string())),
        ("040000", "tree") => Some(GitTreeEntry::Tree),
        _ => Some(GitTreeEntry::Other),
    }
}

fn normalize_git_rel_path(base_dir: &[String], target: &str) -> Option<Vec<String>> {
    if target.is_empty() || target.starts_with('/') {
        return None;
    }
    let mut parts = base_dir.to_vec();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            normal => parts.push(normal.to_string()),
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn strict_rel_parts(path: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = Path::new(path)
        .components()
        .map(|c| match c {
            std::path::Component::Normal(seg) => seg
                .to_str()
                .ok_or_else(|| anyhow!("invalid relative config path `{path}`")),
            _ => bail!("invalid relative config path `{path}`"),
        })
        .collect::<Result<Vec<_>>>()?;
    if parts.is_empty() {
        bail!("invalid relative config path `{path}`");
    }
    Ok(parts)
}

/// One commit's files, read through git in a checkout.
pub(crate) struct GitTree<'a> {
    pub dir: &'a Path,
    pub sha: &'a str,
}

impl GitTree<'_> {
    fn ls_entry(&self, rel: &str) -> Result<Option<GitTreeEntry>> {
        let raw = git_bytes(self.dir, &["--literal-pathspecs", "ls-tree", "-z", self.sha, "--", rel])?;
        Ok(parse_ls_tree_entry(&raw, rel))
    }

    fn read_blob(&self, oid: &str) -> Result<Vec<u8>> {
        git_bytes(self.dir, &["cat-file", "blob", oid])
    }

    fn expand_symlink(&self, dir_parts: &[String], oid: &str, rest: &[String]) -> Result<Option<Vec<String>>> {
        let raw = self.read_blob(oid)?;
        let Ok(target) = std::str::from_utf8(&raw) else {
            return Ok(None);
        };
        let Some(mut resolved) = normalize_git_rel_path(dir_parts, target) else {
            return Ok(None);
        };
        resolved.extend(rest.iter().cloned());
        Ok(Some(resolved))
    }

    fn expand_symlink_parent(&self, parts: &[String]) -> Result<Option<Vec<String>>> {
        for i in 1..parts.len() {
            let prefix = parts.get(..i).unwrap_or(&[]).join("/");
            match self.ls_entry(&prefix)? {
                Some(GitTreeEntry::Symlink(oid)) => {
                    let parent = parts.get(..i.saturating_sub(1)).unwrap_or(&[]);
                    let rest = parts.get(i..).unwrap_or(&[]);
                    return self.expand_symlink(parent, &oid, rest);
                }
                Some(GitTreeEntry::Tree) => {}
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Resolve `path` through intra-repo symlinks to a regular-file blob OID, or `Ok(None)` if absent/non-file.
    fn resolve_blob(&self, path: &str) -> Result<Option<String>> {
        let Some(mut parts) = normalize_git_rel_path(&[], path) else {
            return Ok(None);
        };
        for _ in 0..=MAX_GIT_SYMLINK_HOPS {
            let joined = parts.join("/");
            match self.ls_entry(&joined)? {
                Some(GitTreeEntry::File(oid)) => return Ok(Some(oid)),
                Some(GitTreeEntry::Symlink(oid)) => {
                    let parent = parts.get(..parts.len().saturating_sub(1)).unwrap_or(&[]);
                    let Some(next) = self.expand_symlink(parent, &oid, &[])? else {
                        return Ok(None);
                    };
                    parts = next;
                }
                Some(GitTreeEntry::Tree | GitTreeEntry::Other) => return Ok(None),
                None => {
                    let Some(expanded) = self.expand_symlink_parent(&parts)? else {
                        return Ok(None);
                    };
                    parts = expanded;
                }
            }
        }
        Ok(None)
    }

    fn read_recipe_strict(&self, path: &str) -> Result<Option<String>> {
        let parts = strict_rel_parts(path)?;
        for i in 1..parts.len() {
            let prefix = parts.get(..i).unwrap_or(&[]).join("/");
            match self.ls_entry(&prefix)? {
                None => return Ok(None),
                Some(GitTreeEntry::Tree) => {}
                Some(GitTreeEntry::Symlink(_)) => bail!("refusing to follow symlink at {prefix}"),
                Some(_) => bail!("expected directory at {prefix}"),
            }
        }
        let joined = parts.join("/");
        let oid = match self.ls_entry(&joined)? {
            None => return Ok(None),
            Some(GitTreeEntry::File(oid)) => oid,
            Some(_) => bail!("refusing to read non-regular file {joined}"),
        };
        let max = crate::setup_scan::MAX_CHECKOUT_CONFIG_BYTES;
        let size = git(self.dir, &["cat-file", "-s", &oid])?
            .parse::<usize>()
            .with_context(|| format!("parsing blob size for {joined}"))?;
        if size > max {
            bail!("{joined} exceeds max size ({max} bytes)");
        }
        let bytes = self.read_blob(&oid)?;
        if bytes.len() > max {
            bail!("{joined} exceeds max size ({max} bytes)");
        }
        String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("invalid UTF-8 in {joined}"))
    }
}

impl Tree for GitTree<'_> {
    fn exists(&self, path: &str) -> bool {
        self.resolve_blob(path).ok().flatten().is_some()
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        let Some(oid) = self.resolve_blob(path)? else {
            return Ok(None);
        };
        let bytes = self.read_blob(&oid)?;
        String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("invalid UTF-8 in {path}"))
    }

    fn read_recipe(&self, path: &str) -> Result<Option<String>> {
        self.read_recipe_strict(path)
    }
}

/// A PR's base (its merge base with `origin/<integration>`) and head, for the `ratchet` check part.
pub(crate) struct GitLab {
    head: PathBuf,
    integration: String,
    max_secs: u64,
    /// When the whole part's measuring must end (`ratchet_check_max_minutes` from the lab's making).
    deadline: Instant,
    base: Option<String>,
    base_dir: Option<PathBuf>,
    fixed_bugs: Option<BTreeSet<u64>>,
}

impl GitLab {
    /// `max_minutes` caps one measure run, `total_minutes` all of them together.
    pub(crate) fn new(head: &Path, integration: &str, max_minutes: u64, total_minutes: u64) -> Self {
        Self {
            head: head.to_path_buf(),
            integration: integration.to_string(),
            max_secs: max_minutes.saturating_mul(60),
            deadline: Instant::now() + Duration::from_secs(total_minutes.saturating_mul(60)),
            base: None,
            base_dir: None,
            fixed_bugs: None,
        }
    }

    /// Filter `bug-tests` counts to merged `--repro` / `bug`-labelled issues from drover's event log.
    pub(crate) fn with_fixed_bugs(mut self, fixed_bugs: BTreeSet<u64>) -> Self {
        self.fixed_bugs = Some(fixed_bugs);
        self
    }

    /// The base tree checked out beside the head: `<head>-ratchet-base`, detached at the merge base.
    fn base_checkout(&mut self) -> Result<PathBuf> {
        let sha = self.base_sha()?;
        if let Some(dir) = &self.base_dir {
            return Ok(dir.clone());
        }
        let name = self
            .head
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned());
        let dir = self.head.with_file_name(format!("{name}-ratchet-base"));
        if dir.join(".git").exists() {
            git(&dir, &["checkout", "--quiet", "--force", "--detach", &sha])?;
            git(&dir, &["clean", "-fdq"])?;
        } else {
            let path = dir.display().to_string();
            git(
                &self.head,
                &["worktree", "add", "--quiet", "--force", "--detach", &path, &sha],
            )?;
        }
        self.base_dir = Some(dir.clone());
        Ok(dir)
    }
}

impl Lab for GitLab {
    fn base_sha(&mut self) -> Result<String> {
        if let Some(sha) = &self.base {
            return Ok(sha.clone());
        }
        let base = format!("origin/{}", self.integration);
        if git(
            &self.head,
            &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")],
        )
        .is_err()
        {
            bail!(
                "`{base}` is missing in {}: the PR's base can't be found until `git fetch origin {}` succeeds",
                self.head.display(),
                self.integration
            );
        }
        let sha = git(&self.head, &["merge-base", &base, "HEAD"])?;
        self.base = Some(sha.clone());
        Ok(sha)
    }

    fn host(&self) -> String {
        host_name()
    }

    fn resolve(&mut self, job: &str) -> Result<Resolved> {
        let sha = self.base_sha()?;
        recipe::resolve(
            &GitTree {
                dir: &self.head,
                sha: &sha,
            },
            job,
        )
    }

    fn changed_files(&mut self) -> Result<Vec<String>> {
        let sha = self.base_sha()?;
        // `-z`: paths as they are, not C-quoted (`"caf\303\251.rs"`), so non-ASCII ones still match a glob.
        Ok(git_raw(&self.head, &["diff", "-z", "--name-only", &sha, "HEAD"])?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect())
    }

    fn ab(&mut self, metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)> {
        let base = self.base_checkout()?;
        let deadline = self.deadline;
        let left_secs = move || deadline.saturating_duration_since(Instant::now()).as_secs();
        let limits = measure::Limits {
            max_secs: self.max_secs,
            left_secs: &left_secs,
        };
        let runner = ShellRunner {
            fixed_bugs: self.fixed_bugs.clone(),
        };
        measure::interleaved(&runner, &base, &self.head, metric, &drover_exe(), limits)
    }

    fn law_list_change(&mut self) -> Result<Option<super::invariants::LawListChange>> {
        let sha = self.base_sha()?;
        let base = base_law_gates(&self.head, &sha);
        let head = super::invariants::scan_law_gates_dir(&self.head)?;
        Ok(super::invariants::diff_law_lists(&base, &head))
    }

    fn ab_network(&mut self, job: &str, net: &Network) -> Result<NetworkAb> {
        let base = self.base_checkout()?;
        let deadline = self.deadline;
        let left_secs = move || deadline.saturating_duration_since(Instant::now()).as_secs();
        let limits = measure::Limits {
            max_secs: self.max_secs,
            left_secs: &left_secs,
        };
        measure::interleaved_network(
            &ShellRunner::default(),
            &base,
            &self.head,
            job,
            net,
            &drover_exe(),
            limits,
        )
    }
}

/// Read `[law]` gates from `.gatekeeper/gates/**/*.toml` at commit `sha` via git.
fn base_law_gates(dir: &Path, sha: &str) -> Vec<super::invariants::LawGate> {
    let Ok(listing) = git_raw(
        dir,
        &[
            "ls-tree",
            "-z",
            "-r",
            "--name-only",
            sha,
            super::invariants::gates_dir(),
        ],
    ) else {
        return Vec::new();
    };
    let mut paths: Vec<&str> = listing
        .split('\0')
        .filter(|p| {
            Path::new(p)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        })
        .collect();
    paths.sort_unstable();
    let mut out = Vec::new();
    for path in paths {
        let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if let Ok(text) = git_raw(dir, &["show", &format!("{sha}:{path}")]) {
            if let Some(gate) = super::invariants::parse_law_gate(stem, path, &text) {
                out.push(gate);
            }
        }
    }
    out
}

enum BuiltinScanner {
    Bugs {
        root: PathBuf,
        lang: Option<recipe::Lang>,
        mutants: bool,
    },
    Invariants {
        root: PathBuf,
        kind: String,
        lang: Option<recipe::Lang>,
    },
}

/// Fast-path `{drover} ratchet bugs|invariants ...` measures in-process so `GitLab` works identically inside
/// `cargo test -p drover-core` (where `current_exe()` is the test harness binary) and avoids fork/exec overhead.
fn try_run_builtin_scanner(cwd: &Path, cmd: &str, fixed_bugs: Option<&BTreeSet<u64>>) -> Option<Result<String>> {
    let scanner = parse_builtin_scanner(cwd, cmd)?;
    Some(run_builtin_scanner(scanner, fixed_bugs))
}

fn strip_drover_prefix(cmd: &str) -> Option<&str> {
    let trimmed = cmd.trim();
    let exe = drover_exe();
    let quoted = measure::shell_quote(&exe);
    for prefix in [quoted.as_str(), exe.as_str()] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if rest.starts_with(char::is_whitespace) {
                return Some(rest.trim_start());
            }
        }
    }
    None
}

fn parse_scanner_lang(raw: &str) -> Option<recipe::Lang> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some(recipe::Lang::Rust),
        "ts" | "typescript" | "js" | "javascript" => Some(recipe::Lang::Ts),
        "swift" => Some(recipe::Lang::Swift),
        "python" | "py" => Some(recipe::Lang::Python),
        "go" => Some(recipe::Lang::Go),
        "any" => Some(recipe::Lang::Any),
        _ => None,
    }
}

fn has_shell_meta(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '|' | '&' | ';' | '>' | '<' | '`' | '$' | '\n' | '(' | ')' | '\'' | '"' | '\\' | '*' | '?' | '[' | ']'
        )
    })
}

fn parse_builtin_scanner(cwd: &Path, cmd: &str) -> Option<BuiltinScanner> {
    let rest = strip_drover_prefix(cmd)?;
    if has_shell_meta(rest) {
        return None;
    }
    let mut args = rest.split_whitespace();
    if args.next() != Some("ratchet") {
        return None;
    }
    match args.next()? {
        "bugs" => parse_bugs_args(cwd, args),
        "invariants" => parse_invariants_args(cwd, args),
        _ => None,
    }
}

fn parse_bugs_args<'a>(cwd: &Path, mut args: impl Iterator<Item = &'a str>) -> Option<BuiltinScanner> {
    let mut root = cwd.to_path_buf();
    let mut lang = None;
    let mut mutants = false;
    while let Some(arg) = args.next() {
        match arg {
            "--root" => root = cwd.join(args.next()?),
            "--lang" => lang = Some(parse_scanner_lang(args.next()?)?),
            "--mutants" => mutants = true,
            _ => return None,
        }
    }
    Some(BuiltinScanner::Bugs { root, lang, mutants })
}

fn parse_invariants_args<'a>(cwd: &Path, mut args: impl Iterator<Item = &'a str>) -> Option<BuiltinScanner> {
    let mut root = cwd.to_path_buf();
    let mut kind = String::from(super::invariants::DEFAULT_KIND);
    let mut lang = None;
    while let Some(arg) = args.next() {
        match arg {
            "--root" => root = cwd.join(args.next()?),
            "--kind" => {
                let normalized = args.next()?.trim().to_ascii_lowercase();
                if !matches!(normalized.as_str(), "laws" | "kani" | "proptest" | "all") {
                    return None;
                }
                kind = normalized;
            }
            "--lang" => lang = Some(parse_scanner_lang(args.next()?)?),
            _ => return None,
        }
    }
    Some(BuiltinScanner::Invariants { root, kind, lang })
}

fn run_builtin_scanner(scanner: BuiltinScanner, fixed_bugs: Option<&BTreeSet<u64>>) -> Result<String> {
    let count = match scanner {
        BuiltinScanner::Bugs {
            root, mutants: true, ..
        } => super::bugs::count_mutant_survivors(&root)?.survivors,
        BuiltinScanner::Bugs {
            root,
            lang,
            mutants: false,
        } => super::bugs::scan_bugs(&root, lang, fixed_bugs)?.count,
        BuiltinScanner::Invariants { root, kind, lang } => {
            let rep = super::invariants::scan_invariants(&root, lang)?;
            match kind.as_str() {
                "laws" => rep.laws_count,
                "kani" => rep.kani_count,
                "proptest" => rep.proptest_count,
                "all" => rep.total,
                other => bail!("unknown --kind `{other}`"),
            }
        }
    };
    Ok(format!("{count}\n"))
}
