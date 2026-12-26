use crate::process::run_group_stdout;
use std::fs;
use std::io::{Error, ErrorKind};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const LSOF: &str = "/usr/sbin/lsof";
const LSOF_LIMIT: Duration = Duration::from_secs(10);
const NO_SUCH_PROCESS: i32 = 3;
const SESSION_HELPERS: [&str; 4] = ["(sd-pam)", "ssh-agent", "sshd", "sshd-session"];

pub(super) fn in_use(wt: &Path) -> Option<bool> {
    let wt = wt.canonicalize().ok()?;
    let proc = Path::new("/proc");
    if proc.join("self/fd").is_dir() {
        return open_in_proc(proc, &wt);
    }
    let plain = |c: char| c.is_ascii_graphic() && c != '\\' || c == ' ';
    if !wt.to_str()?.chars().all(plain) {
        return None;
    }
    let mut lsof = Command::new(LSOF);
    lsof.args(["-w", "-n", "-P", "-F", "n"]);
    let out = run_group_stdout(&mut lsof, LSOF_LIMIT, Stdio::null()).ok()?;
    out.status.success().then(|| named(&out.stdout, &wt))?
}

fn named(listing: &[u8], wt: &Path) -> Option<bool> {
    let text = String::from_utf8_lossy(listing);
    let mut paths = text.lines().filter_map(|line| line.strip_prefix('n')).peekable();
    paths.peek()?;
    Some(paths.any(|path| Path::new(path).starts_with(wt)))
}

struct Identity {
    name: String,
    uids: Vec<u32>,
}

impl Identity {
    fn read(process: &Path) -> Result<Self, Error> {
        let status = fs::read(process.join("status"))?;
        let status = String::from_utf8_lossy(&status);
        let field = |key: &str| status.lines().find_map(|line| line.strip_prefix(key)).map(str::trim);
        let uids = field("Uid:").and_then(|ids| ids.split_whitespace().map(|id| id.parse().ok()).collect());
        match (field("Name:"), uids) {
            (Some(name), Some(uids)) => Ok(Self {
                name: name.to_owned(),
                uids,
            }),
            _ => Err(ErrorKind::InvalidData.into()),
        }
    }
}

fn open_in_proc(proc: &Path, wt: &Path) -> Option<bool> {
    let own = *Identity::read(&proc.join("self")).ok()?.uids.get(1)?;
    for entry in fs::read_dir(proc).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        match uses(&entry.path(), wt, own) {
            Ok(false) => {}
            Ok(true) => return Some(true),
            Err(e) if vanished(&e) => {}
            Err(_) => return None,
        }
    }
    Some(false)
}

fn uses(process: &Path, wt: &Path, own: u32) -> Result<bool, Error> {
    let who = Identity::read(process)?;
    if !who.uids.contains(&own) {
        return Ok(false);
    }
    match holds(process, wt) {
        Err(e) if !vanished(&e) && SESSION_HELPERS.contains(&who.name.as_str()) => Ok(false),
        found => found,
    }
}

fn holds(process: &Path, wt: &Path) -> Result<bool, Error> {
    let mut links = vec![process.join("cwd"), process.join("exe")];
    for fd in fs::read_dir(process.join("fd"))? {
        links.push(fd?.path());
    }
    for link in links {
        match fs::read_link(link) {
            Ok(path) if path.starts_with(wt) => return Ok(true),
            Err(e) if !vanished(&e) => return Err(e),
            _ => {}
        }
    }
    Ok(false)
}

fn vanished(e: &Error) -> bool {
    e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(NO_SUCH_PROCESS)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    const WT: &str = "/work/demo/issue-1";

    type Break<'a> = &'a dyn Fn(&Path) -> std::io::Result<()>;

    fn process(proc: &Path, pid: &str, name: &str, uid: u32) -> anyhow::Result<PathBuf> {
        let dir = proc.join(pid);
        fs::create_dir_all(dir.join("fd"))?;
        fs::write(
            dir.join("status"),
            format!("Name:\t{name}\nState:\tS (sleeping)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )?;
        Ok(dir)
    }

    #[test]
    fn a_process_listing_names_paths_inside_the_folder_only() {
        let wt = Path::new(WT);
        let listing = |path: &str| format!("p7\nfcwd\nn/usr\nf3\nn{path}\n");
        for (path, used) in [
            ("/work/demo/issue-1", true),
            ("/work/demo/issue-1/target/debug/app", true),
            ("/work/demo/issue-10/target", false),
        ] {
            assert_eq!(named(listing(path).as_bytes(), wt), Some(used), "{path}");
        }
        assert_eq!(named(b"p7\nfcwd\n", wt), None, "a listing without paths tells nothing");
    }

    #[test]
    fn a_proc_tree_shows_working_directories_programs_and_open_files() -> anyhow::Result<()> {
        let tmp = ScratchDir::new("activity-proc")?;
        let wt = Path::new(WT);
        for link in ["cwd", "exe", "fd/4"] {
            let proc = tmp.join(link.replace('/', "-"));
            process(&proc, "self", "drover", 501)?;
            fs::create_dir_all(proc.join("sys"))?;
            let shell = process(&proc, "12", "zsh", 501)?;
            symlink("/work/demo/issue-10/a", shell.join("fd/3"))?;
            assert_eq!(open_in_proc(&proc, wt), Some(false));
            symlink(wt.join("target"), shell.join(link))?;
            assert_eq!(open_in_proc(&proc, wt), Some(true), "{link}");
        }
        assert_eq!(open_in_proc(&tmp.join("missing"), wt), None);
        Ok(())
    }

    #[test]
    fn a_process_of_this_user_that_cannot_be_read_leaves_the_answer_open() -> anyhow::Result<()> {
        let tmp = ScratchDir::new("activity-unreadable")?;
        let wt = Path::new(WT);
        let unreadable_list = |dir: &Path| fs::remove_dir(dir.join("fd")).and_then(|()| fs::write(dir.join("fd"), ""));
        let unreadable_link = |dir: &Path| fs::write(dir.join("fd/3"), "");
        let no_owner = |dir: &Path| fs::write(dir.join("status"), "Name:\tzsh\n");
        let exited = |dir: &Path| fs::remove_dir_all(dir).and_then(|()| fs::create_dir(dir));
        let cases: [(&str, &str, u32, Break<'_>, Option<bool>); 7] = [
            ("list", "zsh", 501, &unreadable_list, None),
            ("link", "zsh", 501, &unreadable_link, None),
            ("owner", "zsh", 501, &no_owner, None),
            ("other-user", "zsh", 502, &unreadable_list, Some(false)),
            ("exited", "zsh", 501, &exited, Some(false)),
            ("helper", "(sd-pam)", 501, &unreadable_list, Some(false)),
            ("similar", "sd-pam", 501, &unreadable_list, None),
        ];
        for (case, name, uid, damage, expected) in cases {
            let proc = tmp.join(case);
            process(&proc, "self", "drover", 501)?;
            damage(&process(&proc, "12", name, uid)?)?;
            assert_eq!(open_in_proc(&proc, wt), expected, "{case}");
        }
        let helper = process(&tmp.join("busy-helper"), "12", "ssh-agent", 501)?;
        process(&tmp.join("busy-helper"), "self", "drover", 501)?;
        symlink(wt, helper.join("cwd"))?;
        assert_eq!(open_in_proc(&tmp.join("busy-helper"), wt), Some(true));
        Ok(())
    }
}
