use super::super::elsewhere::is_repository;
use super::super::targets::lookup;
use super::super::{registration, relative};
use super::{below, is_output, kind, Kind};
use crate::worktree::hold::{git, worktree_hold};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

const TESTS: &str = "tmp";
const NO_HISTORY: &str = "unreadable history, so could not check unpushed commits";

pub(super) struct Search<'a> {
    pub scratch: &'a Path,
    pub base: &'a Path,
    pub merged: Option<&'a str>,
}

#[derive(Default)]
pub(super) struct Found {
    pub held: Vec<(PathBuf, String)>,
    pub owners: BTreeSet<PathBuf>,
}

impl Search<'_> {
    pub(super) fn run(&self, part: &Path) -> Found {
        let mut found = Found::default();
        let mut stack = vec![part.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let ours = |why| {
                if is_fixture(self.scratch, &dir) {
                    Ok(None)
                } else {
                    Err(why)
                }
            };
            let owner = self.owner(part, &dir).or_else(ours);
            match owner.and_then(|owner| Ok((owner, below(&dir).map_err(|e| unreadable(&e))?))) {
                Ok((owner, more)) => {
                    found.owners.extend(owner);
                    stack.extend(more);
                }
                Err(why) => found.held.push((dir, why)),
            }
        }
        found
    }

    fn owner(&self, part: &Path, dir: &Path) -> Result<Option<PathBuf>, String> {
        match kind(self.scratch, dir).map_err(|e| unreadable(&e))? {
            Kind::Plain | Kind::Output => Ok(None),
            Kind::Bare => Err("a bare repository, so could not check unpushed commits".into()),
            Kind::Checkout => self.checkout(part, dir),
        }
    }

    fn checkout(&self, part: &Path, dir: &Path) -> Result<Option<PathBuf>, String> {
        let refuse = |why: Option<String>| why.map_or(Ok(()), Err);
        refuse(worktree_hold(dir, self.merged))?;
        let part = part.canonicalize().map_err(|e| unreadable(&e))?;
        let (admin, common) = git_folders(dir).ok_or(NO_HISTORY)?;
        let linked = admin != common;
        if linked {
            refuse(registration(&common, dir))?;
        }
        let goes = admin.starts_with(&part);
        if goes && !linked {
            refuse(self.unpublished(&common))?;
        }
        if goes || linked {
            for inner in repositories(&admin).map_err(|e| unreadable(&e))? {
                refuse(self.unpublished(&inner))?;
            }
        }
        Ok(linked.then_some(common))
    }

    fn unpublished(&self, history: &Path) -> Option<String> {
        let dir = history.to_string_lossy();
        let mut args = vec!["--git-dir", &dir, "--work-tree", &dir, "rev-list", "--count"];
        args.extend(["--ignore-missing", "--all", "--not", "--remotes"]);
        let Some(tags) = git(self.base, &["for-each-ref", "--format=%(objectname)", "refs/tags"]) else {
            return Some(NO_HISTORY.into());
        };
        args.extend(tags.lines().chain(self.merged).filter(|id| !id.is_empty()));
        match git(history, &args).and_then(|count| count.trim().parse::<u64>().ok()) {
            Some(0) => None,
            Some(count) => Some(format!(
                "{count} commit(s) on other branches, on tags or in the stash of {}, not on origin",
                history.strip_prefix(self.scratch).unwrap_or(history).display()
            )),
            None => Some(NO_HISTORY.into()),
        }
    }
}

fn unreadable(e: &io::Error) -> String {
    format!("a folder that cannot be read: {}", e.kind())
}

fn git_folders(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let args = ["--absolute-git-dir", "--git-common-dir", "--show-toplevel"];
    let said = git(dir, &[&["rev-parse", "--path-format=absolute"], &args[..]].concat())?;
    let mut paths = said.lines().map(|line| Path::new(line).canonicalize().ok());
    let (admin, common, top) = (paths.next()??, paths.next()??, paths.next()??);
    (paths.next().is_none() && dir.canonicalize().ok()? == top).then_some((admin, common))
}

fn repositories(admin: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![admin.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let repository = is_repository(&dir);
        let more = below(&dir)?.into_iter();
        stack.extend(more.filter(|path| !(repository && path.ends_with("objects"))));
        if repository && dir != admin {
            found.push(dir);
        }
    }
    Ok(found)
}

fn is_fixture(scratch: &Path, dir: &Path) -> bool {
    let is_tests =
        |dir: &&Path| dir.ends_with(TESTS) && dir.parent().is_some_and(|up| matches!(is_output(up), Ok(true)));
    let mut inside = dir.ancestors().take_while(|dir| *dir != scratch);
    let Some(tests) = inside.find(is_tests).and_then(|dir| dir.canonicalize().ok()) else {
        return false;
    };
    let own = git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let is_own = own.is_some_and(|common| Path::new(common.trim_end()).starts_with(&tests));
    let from = |line: &str| {
        line.split_once('\t')
            .is_some_and(|(_, url)| Path::new(url).starts_with(&tests))
    };
    is_own && git(dir, &["remote", "-v"]).is_some_and(|remotes| remotes.lines().all(from))
}

pub(super) fn is_tracked(scratch: &Path, output: &Path) -> bool {
    let mut inside = output.ancestors().skip(1).take_while(|dir| dir.starts_with(scratch));
    let is_checkout = |dir: &&Path| !matches!(lookup(&dir.join(".git")), Ok(None));
    let Some(checkout) = inside.find(is_checkout) else {
        return false;
    };
    let spec = format!(":(top,icase,literal){}", relative(checkout, output));
    git(checkout, &["ls-files", "--", &spec]).is_none_or(|files| !files.is_empty())
}
