use super::scan_new_commits;
use crate::config::RepoConfig;
use crate::git::{self, real_git};
use anyhow::{bail, ensure, Context, Result};
use drover_leakscan::{scan_labeled_texts, ScanReport};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const FOLDER: &str = "drover-sent";
const LANE_INDEX: &str = "lane-index";
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const NOT_FOR_LANES: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
];

fn holds_settings(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or_default();
    let sample = ["example", "sample", "template"].iter().any(|end| name.ends_with(end));
    name.starts_with(".env") && !sample
}

/// A copy of a lane's checkout that nothing but its owner changes, with a short history of its own. It holds no commit, branch or file that was not scanned.
pub struct Frozen {
    /// The copy. It has the same path each time, so a build machine finds its earlier build again.
    pub dir: PathBuf,
    root: PathBuf,
    base: String,
    head: String,
    files: String,
    _lock: File,
}

impl Frozen {
    /// Copies the commit, the index and the files that Git does not ignore from `root`, a checkout of the lanes of `repo` whose clone is `bare`.
    pub fn new(root: &Path, bare: &Path, cfg: &RepoConfig, repo: &str) -> Result<Self> {
        let inside = NOT_FOR_LANES.iter().find(|name| std::env::var_os(name).is_some());
        ensure!(
            inside.is_none(),
            "a command inside Git, such as a hook, is not sent: {} is set",
            inside.copied().unwrap_or_default()
        );
        let places = ["--git-common-dir", "--git-dir", "--git-path", "objects"];
        let files = ["--git-path", "info/exclude", "--git-path", "index"];
        let places = git::out(
            root,
            &[&["rev-parse", "--path-format=absolute"], &places[..], &files].concat(),
        )?;
        let mut places = places.lines().map(PathBuf::from);
        let mut place = || places.next().context("Git does not say where this checkout is");
        let (clone, own, lane) = (place()?, place()?, [place()?, place()?, place()?]);
        ensure!(
            clone.canonicalize()? == bare.canonicalize()?,
            "the current folder is not in a checkout of this lane's repo"
        );
        let lock = File::create(own.join(format!("{FOLDER}.lock")))?;
        ensure!(
            lock.try_lock().is_ok(),
            "another command of this checkout is on a build machine"
        );
        let mut frozen = Self {
            dir: own.join(FOLDER),
            root: root.to_path_buf(),
            base: String::new(),
            head: String::new(),
            files: String::new(),
            _lock: lock,
        };
        if frozen.fill(cfg, repo, &lane).is_err() {
            fs::remove_dir_all(&frozen.dir)?;
            frozen.fill(cfg, repo, &lane)?;
        }
        Ok(frozen)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        self.git_at(&self.dir, "index", args)
    }

    fn git_at(&self, at: &Path, index: &str, args: &[&str]) -> Result<String> {
        let own = self.dir.join(".git");
        let mut git = real_git();
        for role in ["AUTHOR", "COMMITTER"] {
            git.env(format!("GIT_{role}_NAME"), "drover")
                .env(format!("GIT_{role}_EMAIL"), "drover@localhost")
                .env(format!("GIT_{role}_DATE"), "946684800 +0000");
        }
        git.args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false", "-C"])
            .arg(at)
            .args(["--work-tree=.", "--git-dir"])
            .arg(&own)
            .env("GIT_INDEX_FILE", own.join(index))
            .args(args);
        let out = git.output()?;
        ensure!(
            out.status.success(),
            "git {} for the copy to send: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn fill(&mut self, cfg: &RepoConfig, repo: &str, [objects, exclude, index]: &[PathBuf; 3]) -> Result<()> {
        let own = self.dir.join(".git");
        fs::create_dir_all(&self.dir)?;
        if !own.exists() {
            self.git(&["init", "-q", "--template="])?;
        }
        for folder in ["objects/info", "info"] {
            fs::create_dir_all(own.join(folder))?;
        }
        fs::write(own.join("objects/info/alternates"), format!("{}\n", objects.display()))?;
        fs::write(own.join("info/exclude"), fs::read(exclude).unwrap_or_default())?;

        let commit = |tree: &str, parent: &[&str]| {
            let says = format!("{repo}: files of a lane, without their history");
            self.git(&[&["commit-tree", tree, "-m", &says], parent].concat())
        };
        let tip = format!("refs/remotes/origin/{}", cfg.integration);
        let now = git::out(
            &self.root,
            &["rev-parse", &format!("{tip}^{{commit}}"), "HEAD^{commit}"],
        )?;
        let (tip, now) = now.split_once('\n').context("no commit to send")?;
        let fork = git::out(&self.root, &["merge-base", tip, now])?;
        let root = commit(EMPTY_TREE, &[])?;
        let fork = commit(&format!("{fork}^{{tree}}"), &["-p", &root])?;
        let base = commit(&format!("{tip}^{{tree}}"), &["-p", &fork])?;
        let head = commit(&format!("{now}^{{tree}}"), &["-p", &fork])?;

        fs::copy(index, own.join(LANE_INDEX)).context("reading the index of the checkout")?;
        let index = self.git_at(&self.root, LANE_INDEX, &["write-tree"])?;
        self.git_at(&self.root, LANE_INDEX, &["add", "-A"])?;
        let files = self.git_at(&self.root, LANE_INDEX, &["write-tree"])?;
        let staged = commit(&index, &["-p", &head])?;
        let files = commit(&files, &["-p", &staged])?;

        self.git(&["add", "-A"])?;
        self.git(&["read-tree", "--reset", "-u", &files])?;
        self.git(&["clean", "-ffdxq"])?;
        self.git(&["read-tree", "-m", &index])?;
        if own.join("refs/remotes").exists() {
            fs::remove_dir_all(own.join("refs/remotes"))?;
        }
        self.git(&["update-ref", &format!("refs/remotes/origin/{}", cfg.integration), &base])?;
        self.git(&["update-ref", "--no-deref", "HEAD", &head])?;
        (self.base, self.head, self.files) = (base, head, files);
        Ok(())
    }

    /// The scan of a push, for every file, file name and link in the copy, its short history, its ref names and `words`, the command. An `.env` file is an error.
    pub fn scan(&self, cfg: &RepoConfig, words: &str) -> Result<ScanReport> {
        let all = [self.files.as_str(), &self.base];
        let list = ["log", "--format=", "--name-only", "--no-renames", "--root", "-z"];
        let names = git::raw(&self.dir, &[&list[..], &all].concat())?;
        let settings = names.split(['\0', '\n']).find(|file| holds_settings(file));
        ensure!(
            settings.is_none(),
            "Git does not ignore `{}`, so it would be sent",
            settings.unwrap_or_default()
        );
        let mut report = scan_new_commits(&self.dir, cfg, &all)?;
        let refs = git::raw(&self.dir, &["for-each-ref", "--format=%(refname) %(symref)"])?;
        let head = git::raw(&self.dir, &["rev-parse", "--symbolic-full-name", "HEAD"])?;
        let texts = [("the command", words), ("a ref name", &refs), ("a ref name", &head)];
        report.extend(scan_labeled_texts(texts, &cfg.all_private_names()?));
        Ok(report)
    }

    /// Puts what a command changed in the copy into the checkout, all of it or nothing. If the checkout has changed too much for that, the error names the patch.
    pub fn bring_back(&self) -> Result<()> {
        self.git(&["add", "-A"])?;
        let now = self.git(&["write-tree"])?;
        let kind = ["diff-tree", "-p", "--binary", "--full-index", "--no-renames"];
        let plain = ["--no-ext-diff", "--no-textconv", "--no-color"];
        let patch = git::bytes(&self.dir, &[&kind[..], &plain, &[&self.files, &now]].concat())?;
        if patch.is_empty() {
            return Ok(());
        }
        let file = self.dir.with_file_name(format!("drover-{now}.patch"));
        fs::write(&file, patch)?;
        let kept = file.to_string_lossy();
        if let Err(why) = git::out(&self.root, &["apply", "--whitespace=nowarn", &kept]) {
            bail!("the files it changed do not fit the checkout, which has changed since; they are in {kept}: {why:#}");
        }
        Ok(fs::remove_file(&file)?)
    }
}
