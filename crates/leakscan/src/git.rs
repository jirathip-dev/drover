use crate::identity::scan_identities;
use crate::patterns::{is_sensitive_filename, scan_text, Names};
use crate::{LeakFinding, ScanReport};
use anyhow::{bail, Context, Result};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

fn real_git() -> Command {
    let mut git = Command::new("git");
    git.env("GIT_NO_REPLACE_OBJECTS", "1");
    git
}

fn run_git(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let out = real_git()
        .env("LC_ALL", "C")
        .current_dir(repo_dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed ({}): {}", args.join(" "), out.status, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

struct PatchScan<'a> {
    names: &'a Names,
    report: ScanReport,
    commit: String,
    file: String,
    unchecked_path: Option<String>,
    parents: usize,
    next_line: usize,
    left: usize,
}

fn header_path(line: &str) -> Option<&str> {
    let combined = ["diff --cc ", "diff --combined "];
    let path = if let Some(path) = combined.iter().find_map(|start| line.strip_prefix(start)) {
        path.trim_matches('"')
    } else {
        let both = line.strip_prefix("diff --git ")?;
        let new = both.get(both.len() / 2 + 1..)?.trim_matches('"');
        new.strip_prefix("b/")?
    };
    Some(path)
}

fn masked_path(path: &str, names: &Names) -> String {
    let is_safe = |text: &str| scan_text("", text, names).is_empty();
    if is_safe(path) {
        return path.to_string();
    }
    let parts = path
        .split('/')
        .map(|part| if is_safe(part) { part } else { "[hidden]" });
    let masked = parts.collect::<Vec<_>>().join("/");
    if is_safe(&masked) {
        masked
    } else {
        "[hidden]".into()
    }
}

impl<'a> PatchScan<'a> {
    fn new(names: &'a Names) -> Self {
        Self {
            names,
            report: ScanReport::default(),
            commit: String::new(),
            file: String::new(),
            unchecked_path: None,
            parents: 1,
            next_line: 0,
            left: 0,
        }
    }

    fn location(&self) -> String {
        format!("{}:{}", self.commit, self.file)
    }

    fn check_path(&mut self) {
        let Some(path) = self.unchecked_path.take() else {
            return;
        };
        let location = self.location();
        let mut kinds: Vec<String> = Vec::new();
        if is_sensitive_filename(&path) {
            kinds.push("sensitive-file".into());
        }
        let hits = scan_text(&location, &path, self.names);
        kinds.extend(hits.into_iter().map(|hit| format!("{} in the file name", hit.kind)));
        self.report.findings.extend(kinds.into_iter().map(|kind| LeakFinding {
            kind,
            location: location.clone(),
            line: None,
        }));
    }

    fn hunk_line(&mut self, line: &str) {
        let marks = line.get(..self.parents).unwrap_or_default();
        if line.starts_with('\\') || marks.contains('-') {
            return;
        }
        let number = self.next_line;
        self.next_line += 1;
        self.left -= 1;
        if marks.is_empty() || !marks.bytes().all(|b| b == b'+') {
            return;
        }
        let text = line.get(self.parents..).unwrap_or_default();
        let location = self.location();
        let mut hits = scan_text(&location, text, self.names);
        if text.contains('\0') {
            for hit in scan_text(&location, &text.replace('\0', ""), self.names) {
                if !hits.contains(&hit) {
                    hits.push(hit);
                }
            }
        }
        self.report.findings.extend(hits.into_iter().map(|hit| LeakFinding {
            line: Some(number),
            ..hit
        }));
    }

    fn feed(&mut self, line: &str) -> Result<()> {
        if self.left > 0 {
            self.hunk_line(line);
        } else if let Some(sha) = line.strip_prefix("commit ") {
            self.check_path();
            self.commit = sha.chars().take(12).collect();
        } else if line.starts_with("diff --") {
            self.check_path();
            let path = header_path(line).with_context(|| format!("unreadable patch header in {}", self.commit))?;
            self.file = masked_path(path, self.names);
            self.unchecked_path = Some(path.to_string());
        } else if line.starts_with("deleted file mode") {
            self.unchecked_path = None;
        } else if line.starts_with("@@") {
            self.check_path();
            let (parents, first, count) =
                parse_hunk(line).with_context(|| format!("unreadable patch hunk in {}", self.location()))?;
            self.parents = parents;
            self.next_line = first;
            self.left = count;
        }
        Ok(())
    }
}

fn parse_hunk(header: &str) -> Option<(usize, usize, usize)> {
    let parents = header.bytes().take_while(|b| *b == b'@').count().checked_sub(1)?;
    let range = header.split(' ').find_map(|part| part.strip_prefix('+'))?;
    let (first, count) = range.split_once(',').unwrap_or((range, "1"));
    Some((parents, first.parse().ok()?, count.parse().ok()?))
}

fn scan_patches(repo_dir: &Path, at: &[&str], revs: &[&str], names: &Names) -> Result<ScanReport> {
    let mut child = real_git()
        .env("LC_ALL", "C")
        .current_dir(repo_dir)
        .args(at)
        .args(["-c", "core.quotePath=false", "-c", "log.showRoot=true"])
        .args([
            "-c",
            "diff.suppressBlankEmpty=false",
            "log",
            "-c",
            "--text",
            "--unified=0",
        ])
        .args([
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--no-show-signature",
        ])
        .args(["--src-prefix=a/", "--dst-prefix=b/", "--format=commit %H"])
        .args(revs)
        .arg("--")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git log for the leak scan")?;
    let mut scan = PatchScan::new(names);
    let mut reader = BufReader::new(child.stdout.take().context("git log has no output pipe")?);
    let mut raw = Vec::new();
    while reader.read_until(b'\n', &mut raw)? > 0 {
        let line = raw.strip_suffix(b"\n").unwrap_or(&raw);
        scan.feed(&String::from_utf8_lossy(line))?;
        raw.clear();
    }
    scan.check_path();
    let done = child
        .wait_with_output()
        .context("waiting for the leak scan's git log")?;
    if !done.status.success() {
        let stderr = String::from_utf8_lossy(&done.stderr);
        bail!("git log for the leak scan failed ({}): {}", done.status, stderr.trim());
    }
    Ok(scan.report)
}

fn scan_authors(repo_dir: &Path, at: &[&str], revs: &[&str], private_names: &[String]) -> Result<ScanReport> {
    let show = ["log", "--no-show-signature", "--format=%an <%ae>%x00%cn <%ce>"];
    let args = [at, &show, revs, &["--"]].concat();
    let people = run_git(repo_dir, &args)?;
    let commits = || people.lines().filter_map(|line| line.split_once('\0'));
    let mut report = scan_identities("commit-author", commits().map(|(author, _)| author), private_names);
    let committers = commits().map(|(_, committer)| committer);
    report.extend(scan_identities("commit-committer", committers, private_names));
    Ok(report)
}

/// Scan the message, author, committer, added lines and file names of every commit `revs` selects (e.g. `HEAD --not --remotes=origin`), so a secret that a later commit removes is still found.
pub fn scan_commits(repo_dir: &Path, revs: &[&str], private_names: &[String]) -> Result<ScanReport> {
    scan_at(repo_dir, &[], revs, private_names)
}

/// `scan_commits` in the bare repository `git_dir`. It is named to Git, which may be set to use no bare repository that it only finds (`safe.bareRepository`).
pub fn scan_bare_commits(git_dir: &Path, revs: &[&str], private_names: &[String]) -> Result<ScanReport> {
    scan_at(git_dir, &["--git-dir=."], revs, private_names)
}

fn scan_at(repo_dir: &Path, at: &[&str], revs: &[&str], private_names: &[String]) -> Result<ScanReport> {
    let args = [at, &["log", "--no-show-signature", "--format=%H%n%B"], revs, &["--"]].concat();
    let messages = run_git(repo_dir, &args)?;
    let names = Names::new(private_names);
    let mut report = ScanReport {
        findings: scan_text("commit-message", &messages, &names),
    };
    report.extend(scan_authors(repo_dir, at, revs, private_names)?);
    report.extend(scan_patches(repo_dir, at, revs, &names)?);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TestDir(std::path::PathBuf);

    impl std::ops::Deref for TestDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    impl TestDir {
        fn first_free(mut paths: impl Iterator<Item = std::path::PathBuf>) -> Result<Self> {
            let made = paths.find_map(|path| match fs::create_dir(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                made => Some(made.map(|()| Self(path))),
            });
            Ok(made.context("no free name")??)
        }
    }

    fn temp_repo() -> Result<TestDir> {
        let dir = TestDir::first_free(std::iter::repeat_with(|| {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            std::env::temp_dir().join(format!("drover-leakscan-test-{}-{id}", std::process::id()))
        }))?;
        run_git(&dir, &["init", "-b", "staging"])?;
        run_git(&dir, &["config", "user.name", "Test"])?;
        run_git(&dir, &["config", "user.email", "test@example.com"])?;
        fs::write(dir.join("README.md"), "hello\n")?;
        run_git(&dir, &["add", "."])?;
        run_git(&dir, &["commit", "-m", "init"])?;
        Ok(dir)
    }

    fn commit(dir: &Path, file: &str, text: &str) -> Result<()> {
        fs::write(dir.join(file), text)?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-m", "edit"])?;
        Ok(())
    }

    fn kinds(dir: &Path, revs: &[&str]) -> Result<Vec<String>> {
        let report = scan_commits(dir, revs, &[])?;
        Ok(report.findings.into_iter().map(|f| f.kind).collect())
    }

    #[test]
    fn a_folder_that_was_already_there_is_passed_over_and_kept() -> Result<()> {
        let repo = temp_repo()?;
        let paths = || ["README.md", "taken", "free"].map(|name| repo.join(name)).into_iter();
        fs::create_dir(repo.join("taken"))?;
        fs::write(repo.join("taken/file"), "keep")?;
        let made = TestDir::first_free(paths())?;
        assert_eq!(*made, repo.join("free"));
        assert!(TestDir::first_free(paths()).is_err(), "no name is free");
        assert!(TestDir::first_free([repo.join("no/parent")].into_iter()).is_err());
        drop(made);
        assert!(!repo.join("free").exists());
        assert_eq!(fs::read_to_string(repo.join("taken/file"))?, "keep");
        Ok(())
    }

    fn secret() -> String {
        format!("{}{}", concat!("gh", "p_"), "1234567890abcdefghij1234")
    }

    #[test]
    fn a_secret_or_sensitive_file_is_found_after_a_later_commit_removes_it() -> Result<()> {
        let dir = temp_repo()?;
        commit(&dir, ".env.production", &format!("A=1\nTOKEN={}\n", secret()))?;
        fs::remove_file(dir.join(".env.production"))?;
        commit(&dir, "README.md", "bye\n")?;
        let report = scan_commits(&dir, &["HEAD~2..HEAD"], &[])?;
        let found: Vec<_> = report.findings.iter().map(|f| (f.kind.as_str(), f.line)).collect();
        assert_eq!(found, [("sensitive-file", None), ("github-classic-token", Some(2))]);
        assert_eq!(kinds(&dir, &["HEAD~1..HEAD"])?.len(), 0);
        assert!(scan_commits(&dir, &["no-such-ref"], &[]).is_err());
        Ok(())
    }

    #[test]
    fn a_local_replacement_of_a_commit_hides_nothing_of_the_commit_that_is_pushed() -> Result<()> {
        let dir = temp_repo()?;
        commit(&dir, "key.txt", &secret())?;
        run_git(&dir, &["commit", "--allow-empty", "-m", &secret()])?;
        let clean = run_git(&dir, &["commit-tree", "HEAD~2^{tree}", "-p", "HEAD~2", "-m", "clean"])?;
        for at in ["HEAD~1", "HEAD"] {
            let leaks = run_git(&dir, &["rev-parse", at])?;
            run_git(&dir, &["replace", leaks.trim(), clean.trim()])?;
        }
        let mut followed = Command::new("git");
        followed.env_remove("GIT_NO_REPLACE_OBJECTS").current_dir(&*dir);
        let shown = followed
            .args(["-c", "core.useReplaceRefs=true", "log", "-p"])
            .output()?;
        assert!(shown.status.success() && !String::from_utf8_lossy(&shown.stdout).contains(&secret()));
        let report = scan_commits(&dir, &["HEAD~2..HEAD"], &[])?;
        let found: Vec<_> = report.findings.iter().map(|f| f.location.as_str()).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.contains(&"commit-message"), "{found:?}");
        Ok(())
    }

    #[test]
    fn a_leak_in_a_file_name_is_found_without_repeating_it() -> Result<()> {
        let dir = temp_repo()?;
        let names = ["SecretClient".to_string()];
        fs::create_dir_all(dir.join("docs/SecretClient"))?;
        commit(&dir, "docs/SecretClient/my plan.md", "public\n")?;
        commit(&dir, "for secretclient \"q\".txt", "")?;
        commit(&dir, &secret(), "")?;
        let report = scan_commits(&dir, &["HEAD~3..HEAD"], &names)?;
        let summary = report.summary();
        assert_eq!(report.findings.len(), 3, "{summary}");
        for part in [
            "private-name in the file name",
            "docs/[hidden]/my plan.md",
            "github-classic-token in the file name",
        ] {
            assert!(summary.contains(part), "{part} is missing from: {summary}");
        }
        assert!(!summary.to_lowercase().contains("secretclient") && !summary.contains(&secret()));

        fs::remove_dir_all(dir.join("docs"))?;
        commit(&dir, "README.md", "the named files are gone\n")?;
        let removal = scan_commits(&dir, &["HEAD~1..HEAD"], &names)?;
        assert!(
            removal.is_clean(),
            "removing a leaked name is allowed: {}",
            removal.summary()
        );
        Ok(())
    }

    #[test]
    fn bug_357_a_private_name_in_an_author_or_committer_is_counted_and_not_repeated() -> Result<()> {
        let dir = temp_repo()?;
        let names = ["SecretClient".to_string()];
        commit(&dir, "a.txt", "a\n")?;
        assert!(scan_commits(&dir, &["HEAD"], &names)?.is_clean());

        run_git(&dir, &["config", "user.name", "Jane"])?;
        run_git(&dir, &["config", "user.email", "jane@secretclient.example"])?;
        commit(&dir, "a.txt", "b\n")?;
        run_git(&dir, &["config", "user.name", "Joe SecretClient"])?;
        commit(&dir, "a.txt", "c\n")?;
        run_git(&dir, &["config", "user.name", "Test"])?;
        run_git(&dir, &["config", "user.email", "test@example.com"])?;
        run_git(&dir, &["commit", "--amend", "-m", "edit"])?;

        let report = scan_commits(&dir, &["HEAD~2..HEAD"], &names)?;
        let summary = report.summary();
        let found = "private-identity in commit-author (2 found, 2 different); \
                     private-identity in commit-committer (1 found, 1 different). ";
        assert!(summary.starts_with(found), "{summary}");
        assert!(summary.contains("--reset-author"), "{summary}");
        assert!(!format!("{report:?}{summary}").to_lowercase().contains("secretclient"));
        assert!(scan_commits(&dir, &["HEAD"], &["Initech".into()])?.is_clean());
        Ok(())
    }

    #[test]
    fn a_nul_byte_hides_no_secret() -> Result<()> {
        let dir = temp_repo()?;
        commit(&dir, "dump.db", &format!("x\0y\nkey {}\n", secret()))?;
        commit(&dir, "joined.db", &format!("x\0{}\n", secret()))?;
        let utf16: Vec<u8> = format!("a\n{}\n", secret())
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        commit(&dir, "utf16.txt", &String::from_utf8(utf16)?)?;
        let report = scan_commits(&dir, &["HEAD~3..HEAD"], &[])?;
        let lines: Vec<_> = report.findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, [Some(2), Some(1), Some(2)], "{}", report.summary());
        Ok(())
    }

    #[test]
    fn a_secret_cannot_hide_in_a_header_like_line_an_attribute_or_a_merge() -> Result<()> {
        let dir = temp_repo()?;
        commit(&dir, "notes.txt", &format!("++ b/{}\n", secret()))?;
        assert_eq!(kinds(&dir, &["HEAD~1..HEAD"])?, ["github-classic-token"]);

        commit(&dir, ".gitattributes", "*.lock -diff\n")?;
        commit(&dir, "my deps.lock", &format!("{}\n", secret()))?;
        assert_eq!(kinds(&dir, &["HEAD~1..HEAD"])?, ["github-classic-token"]);

        run_git(&dir, &["checkout", "-b", "side", "HEAD~1"])?;
        commit(&dir, "side.txt", "side\n")?;
        run_git(&dir, &["merge", "--no-commit", "staging"])?;
        commit(&dir, "side.txt", &format!("side\n{}\n", secret()))?;
        let merge = ["HEAD", "--not", "HEAD^1", "HEAD^2"];
        assert_eq!(kinds(&dir, &merge)?, ["github-classic-token"]);
        Ok(())
    }
}
