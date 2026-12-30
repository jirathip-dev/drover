use crate::process::run_group_stdout;
use std::fs;
use std::io::{Error, ErrorKind};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const LSOF: &str = "/usr/sbin/lsof";
const LSOF_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 10 });
const NO_SUCH_PROCESS: i32 = 3;
const REREADS: u8 = 10;
const REREAD_GAP: Duration = Duration::from_millis(10);
const SESSION_HELPERS: [&str; 5] = ["(sd-pam)", "ssh-agent", "sshd", "sshd-session", "systemd"];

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
    ended: bool,
    alone: bool,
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
                ended: field("State:").is_some_and(|state| state.starts_with(['Z', 'X'])),
                alone: matches!(field("Threads:"), Some("0" | "1")),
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
            Some(false) => {}
            found => return found,
        }
    }
    Some(false)
}

fn uses(process: &Path, wt: &Path, own: u32) -> Option<bool> {
    for _ in 0..=REREADS {
        let who = match Identity::read(process) {
            Ok(who) => who,
            Err(e) => return vanished(&e).then_some(false),
        };
        if who.ended && who.alone || !who.uids.contains(&own) {
            return Some(false);
        }
        let hidden = who.uids.get(1) != Some(&own) || SESSION_HELPERS.contains(&who.name.as_str());
        match look(process, wt) {
            Sight::Inside => return Some(true),
            Sight::Outside if !who.ended => return Some(false),
            Sight::Denied if !who.ended && hidden => return Some(false),
            _ => std::thread::sleep(REREAD_GAP),
        }
    }
    None
}

enum Sight {
    Inside,
    Outside,
    Denied,
    Unknown,
}

fn look(process: &Path, wt: &Path) -> Sight {
    let cwd = process.join("cwd");
    let mut links = Vec::new();
    let mut errors = Vec::new();
    match fs::read_dir(process.join("fd")) {
        Ok(fds) => {
            for fd in fds {
                match fd {
                    Ok(fd) => links.push(fd.path()),
                    Err(e) => errors.push(e),
                }
            }
        }
        Err(e) => errors.push(e),
    }
    links.extend([process.join("exe"), cwd.clone()]);
    for link in links {
        match fs::read_link(&link) {
            Ok(path) if path.starts_with(wt) => return Sight::Inside,
            Ok(_) => {}
            Err(e) if link == cwd && vanished(&e) => return Sight::Unknown,
            Err(e) => errors.push(e),
        }
    }
    errors.retain(|e| !vanished(e));
    if errors.is_empty() {
        Sight::Outside
    } else if errors.iter().all(|e| e.kind() == ErrorKind::PermissionDenied) {
        Sight::Denied
    } else {
        Sight::Unknown
    }
}

fn vanished(e: &Error) -> bool {
    e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(NO_SUCH_PROCESS)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;
    use std::os::unix::fs::{symlink, PermissionsExt};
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
        point(&dir.join("cwd"), "/")?;
        Ok(dir)
    }

    fn point(link: &Path, to: impl AsRef<Path>) -> std::io::Result<()> {
        fs::remove_file(link).or_else(|e| if vanished(&e) { Ok(()) } else { Err(e) })?;
        symlink(to, link)
    }

    fn allow(dir: &Path, mode: u32) -> std::io::Result<()> {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))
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
            point(&shell.join(link), wt.join("target"))?;
            assert_eq!(open_in_proc(&proc, wt), Some(true), "{link}");
        }
        assert_eq!(open_in_proc(&tmp.join("missing"), wt), None);
        Ok(())
    }

    #[test]
    fn a_child_that_ended_but_was_not_waited_for_does_not_keep_the_folder() -> anyhow::Result<()> {
        let tmp = ScratchDir::new("activity-zombie")?;
        let mut child = Command::new("true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut ended = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no stdout"))?;
        std::io::Read::read_to_end(&mut ended, &mut Vec::new())?;
        let found = in_use(&tmp);
        child.wait()?;
        assert_eq!(found, Some(false));
        Ok(())
    }

    #[test]
    fn a_process_of_this_user_that_cannot_be_read_leaves_the_answer_open() -> anyhow::Result<()> {
        let tmp = ScratchDir::new("activity-unreadable")?;
        let wt = Path::new(WT);
        let unreadable_list = |dir: &Path| fs::remove_dir(dir.join("fd")).and_then(|()| fs::write(dir.join("fd"), ""));
        let unreadable_link = |dir: &Path| fs::write(dir.join("fd/3"), "");
        let no_owner = |dir: &Path| fs::write(dir.join("status"), "Name:\tzsh\n");
        let state = |dir: &Path, state: &str, threads: u8| {
            let status = format!("Name:\tgit\nState:\t{state}\nUid:\t501\t501\t501\t501\nThreads:\t{threads}\n");
            fs::write(dir.join("status"), status).and_then(|()| unreadable_list(dir))
        };
        let zombie = |dir: &Path| state(dir, "Z (zombie)", 1);
        let dead = |dir: &Path| state(dir, "X (dead)", 0);
        let threads_left = |dir: &Path| state(dir, "Z (zombie)", 2);
        let threads_unknown = |dir: &Path| {
            unreadable_list(dir)?;
            fs::write(
                dir.join("status"),
                "Name:\tgit\nState:\tZ (zombie)\nUid:\t501\t501\t501\t501\n",
            )
        };
        let ending = |dir: &Path| fs::remove_file(dir.join("cwd"));
        let threads_left_hidden = |dir: &Path| {
            threads_left(dir)?;
            fs::remove_file(dir.join("fd"))?;
            fs::create_dir(dir.join("fd"))?;
            ending(dir)
        };
        let exited = |dir: &Path| fs::remove_dir_all(dir).and_then(|()| fs::create_dir(dir));
        let cases: [(&str, &str, u32, Break<'_>, Option<bool>); 14] = [
            ("list", "zsh", 501, &unreadable_list, None),
            ("link", "zsh", 501, &unreadable_link, None),
            ("owner", "zsh", 501, &no_owner, None),
            ("other-user", "zsh", 502, &unreadable_list, Some(false)),
            ("exited", "zsh", 501, &exited, Some(false)),
            ("zombie", "git", 501, &zombie, Some(false)),
            ("dead", "git", 501, &dead, Some(false)),
            ("threads-left", "git", 501, &threads_left, None),
            ("threads-left-hidden", "git", 501, &threads_left_hidden, None),
            ("threads-unknown", "git", 501, &threads_unknown, None),
            ("ending", "git", 501, &ending, None),
            ("ending-helper", "systemd", 501, &ending, None),
            ("helper-list-error", "(sd-pam)", 501, &unreadable_list, None),
            ("helper-link-error", "systemd", 501, &unreadable_link, None),
        ];
        for (case, name, uid, damage, expected) in cases {
            let proc = tmp.join(case);
            process(&proc, "self", "drover", 501)?;
            damage(&process(&proc, "12", name, uid)?)?;
            assert_eq!(open_in_proc(&proc, wt), expected, "{case}");
        }
        Ok(())
    }

    #[test]
    fn bug_448_a_running_sudo_is_idle_only_when_all_that_can_be_read_is_elsewhere() -> anyhow::Result<()> {
        let tmp = ScratchDir::new("activity-sudo")?;
        let wt = Path::new(WT);
        for (case, uids, refused) in [
            ("sudo", "501\t0\t0\t0", Some(false)),
            ("own", "501\t501\t501\t501", None),
            ("acts-as-us", "0\t501\t0\t501", None),
        ] {
            let proc = tmp.join(case);
            process(&proc, "self", "drover", 501)?;
            let dir = process(&proc, "12", "sudo", 501)?;
            fs::write(
                dir.join("status"),
                format!("Name:\tsudo\nState:\tS (sleeping)\nUid:\t{uids}\nThreads:\t1\n"),
            )?;
            let fds = dir.join("fd");
            allow(&fds, 0o000)?;
            let denied = open_in_proc(&proc, wt);
            point(&dir.join("cwd"), wt)?;
            let inside = open_in_proc(&proc, wt);
            point(&dir.join("cwd"), "/")?;
            fs::write(dir.join("exe"), "")?;
            let other_error = open_in_proc(&proc, wt);
            allow(&fds, 0o700)?;
            assert_eq!(denied, refused, "{case}");
            assert_eq!(inside, Some(true), "{case}");
            assert_eq!(other_error, None, "{case}");
        }
        Ok(())
    }

    #[test]
    fn a_session_helper_is_idle_only_when_all_that_can_be_read_is_elsewhere() -> anyhow::Result<()> {
        let tmp = ScratchDir::new("activity-helper")?;
        let wt = Path::new(WT);
        for (name, idle) in [
            ("(sd-pam)", Some(false)),
            ("systemd", Some(false)),
            ("sd-pam", None),
            ("systemd-run", None),
        ] {
            for (mode, fault) in [(0o000, "list"), (0o400, "links")] {
                let proc = tmp.join(format!("{name}-{fault}"));
                process(&proc, "self", "drover", 501)?;
                let dir = process(&proc, "12", name, 501)?;
                let (fds, exe) = (dir.join("fd"), dir.join("exe"));
                symlink("/usr", fds.join("3"))?;
                allow(&fds, mode)?;
                let denied = open_in_proc(&proc, wt);
                point(&exe, wt.join("target/debug/tool"))?;
                let program_inside = open_in_proc(&proc, wt);
                fs::remove_file(&exe)?;
                fs::write(&exe, "")?;
                let other_error = open_in_proc(&proc, wt);
                allow(&fds, 0o700)?;
                assert_eq!(denied, idle, "{name} {fault}");
                assert_eq!(program_inside, Some(true), "{name} {fault}");
                assert_eq!(other_error, None, "{name} {fault}");
            }
            let proc = tmp.join(format!("{name}-cwd"));
            process(&proc, "self", "drover", 501)?;
            let dir = process(&proc, "12", name, 501)?;
            point(&dir.join("cwd"), wt)?;
            assert_eq!(open_in_proc(&proc, wt), Some(true), "{name}");
            fs::remove_file(dir.join("cwd"))?;
            fs::write(dir.join("cwd"), "")?;
            assert_eq!(open_in_proc(&proc, wt), None, "{name}");
            symlink(wt.join("target/debug/tool"), dir.join("exe"))?;
            assert_eq!(open_in_proc(&proc, wt), Some(true), "{name}");
        }
        Ok(())
    }
}
