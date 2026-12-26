use super::*;
use crate::local_http::json_body;
use farrier_service::Runner;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub(crate) const OLD: &str = "1111111111111111111111111111111111111111";
pub(crate) const NEW: &str = "2222222222222222222222222222222222222222";

pub(crate) struct Fake {
    pub(crate) heads: BTreeMap<String, String>,
    assets: RefCell<BTreeMap<(String, String), Vec<u8>>>,
    fetched: Cell<usize>,
    in_git: bool,
    loaded: bool,
    pub(crate) healthy: bool,
    pub(crate) restarts: Cell<usize>,
    pub(crate) newer: bool,
    pub(crate) serves: bool,
    pub(crate) handed: Cell<usize>,
    pub(crate) drive_free: Cell<bool>,
    pub(crate) finish: Option<(Config, PathBuf)>,
    pub(crate) no_helper: bool,
    pub(crate) drive_lock: Option<PathBuf>,
    launchd: Option<(ServeJob, Arc<Mutex<Launchd>>)>,
}

impl Fake {
    pub(crate) fn new() -> Self {
        Self {
            heads: BTreeMap::from([("drover".into(), NEW.into()), ("drover-ui".into(), NEW.into())]),
            assets: RefCell::new(BTreeMap::new()),
            fetched: Cell::new(0),
            in_git: false,
            loaded: true,
            healthy: true,
            restarts: Cell::new(0),
            newer: true,
            serves: true,
            handed: Cell::new(0),
            drive_free: Cell::new(false),
            finish: None,
            no_helper: false,
            drive_lock: None,
            launchd: None,
        }
    }

    pub(crate) fn publish(&self, tag: &str, name: &str, bytes: &[u8], sum: Option<&str>) {
        let digest: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        let line = format!("{}  {name}\n", sum.unwrap_or(&digest));
        let mut a = self.assets.borrow_mut();
        a.insert((tag.into(), name.into()), bytes.to_vec());
        a.insert((tag.into(), SUMS.into()), line.into_bytes());
    }
}

impl World for Fake {
    fn head(&self, repo: &str, _branch: &str) -> Result<String> {
        self.heads.get(repo).cloned().ok_or_else(|| anyhow!("no repo {repo}"))
    }

    fn fetch(&self, _src: &ReleaseSource, tag: &str, name: &str, dest: &Path) -> Result<()> {
        self.fetched.set(self.fetched.get() + 1);
        let a = self.assets.borrow();
        let bytes = a
            .get(&(tag.to_string(), name.to_string()))
            .ok_or_else(|| NotPublished(format!("no {tag}")))?;
        std::fs::write(dest, bytes)?;
        Ok(())
    }

    fn version_of(&self, exe: &Path) -> Result<String> {
        Ok(std::fs::read_to_string(exe)?)
    }

    fn untar(&self, tarball: &Path, into: &Path) -> Result<()> {
        std::fs::create_dir_all(into.join("dist"))?;
        std::fs::copy(tarball, into.join("dist/index.html"))?;
        Ok(())
    }

    fn in_git(&self, _dir: &Path) -> bool {
        self.in_git
    }

    fn serve_loaded(&self) -> Result<bool> {
        Ok(self.loaded)
    }

    fn restart_serve(&self) -> Result<()> {
        self.restarts.set(self.restarts.get() + 1);
        self.launchd.as_ref().map_or(Ok(()), |(job, _)| job.restart())
    }

    fn signature_refused(&self) -> Result<bool> {
        let job = self.launchd.as_ref();
        job.map_or(Ok(false), |(job, _)| job.signature_refused())
    }

    fn reregister_serve(&self) -> Result<()> {
        self.launchd.as_ref().map_or(Ok(()), |(job, _)| job.reregister())
    }

    fn restore_serve(&self) -> Result<()> {
        self.launchd.as_ref().map_or(Ok(()), |(job, _)| job.restore())
    }

    fn wait_healthy(&self, sha: &str) -> Result<()> {
        let launchd = self.launchd.as_ref();
        if self.healthy && launchd.is_none_or(|(_, l)| l.lock().unwrap().running) {
            Ok(())
        } else {
            Err(anyhow!("no healthy serve on {sha}"))
        }
    }

    fn is_newer(&self, _live: &str, _head: &str) -> Result<bool> {
        Ok(self.newer)
    }

    fn serves_here(&self) -> Result<bool> {
        Ok(self.serves)
    }

    fn hand_over(&self, sha: &str, _stop: &dyn Fn() -> bool) -> Result<()> {
        self.handed.set(self.handed.get() + 1);
        self.drive_free.set(match &self.drive_lock {
            Some(path) => crate::lockfile::try_acquire(path)?.is_some(),
            None => true,
        });
        anyhow::ensure!(!self.no_helper, "systemd-run: not found");
        if let Some((cfg, exe)) = &self.finish {
            let rep = handover::finish_in(self, cfg, exe, sha, &Store::open(&cfg.state_db)?);
            anyhow::ensure!(rep.ok, "{:?}", rep.lines);
        }
        Ok(())
    }
}

pub(crate) fn line(sha: &str) -> String {
    format!("drover 0.1.0 ({sha})\n")
}

struct Bed {
    dir: PathBuf,
    exe: PathBuf,
    cfg: Config,
}

fn bed(name: &str) -> Bed {
    let dir = std::env::temp_dir().join(format!("drover-self-update-{name}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("drover");
    std::fs::write(&exe, line(OLD)).unwrap();
    Bed {
        exe,
        cfg: Config::default(),
        dir,
    }
}

impl Bed {
    fn opts(&self) -> UpdateOpts {
        UpdateOpts {
            exe: self.exe.clone(),
            dry_run: false,
            channel: None,
            restart: true,
        }
    }

    fn live(&self) -> String {
        std::fs::read_to_string(&self.exe).unwrap()
    }

    fn leftovers(&self) -> bool {
        sibling(&self.exe, ".new").exists() || sibling(&self.exe, ".update").exists()
    }
}

impl Drop for Bed {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

pub(crate) fn asset() -> &'static str {
    release::asset_name().unwrap()
}

#[test]
fn installs_the_head_build_keeps_the_old_one_and_restarts_serve() {
    let b = bed("install");
    let f = Fake::new();
    f.publish("build-2222222", asset(), line(NEW).as_bytes(), None);
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok, "{:?}", rep.lines);
    assert_eq!(b.live(), line(NEW));
    assert_eq!(std::fs::read_to_string(sibling(&b.exe, ".old")).unwrap(), line(OLD));
    assert_eq!(f.restarts.get(), 1);
    assert!(!b.leftovers());
    assert!(rep.lines.iter().any(|l| l.contains("installed drover build-2222222")));
    assert!(rep.lines.iter().any(|l| l.contains("healthy on 2222222")));
}

#[test]
fn up_to_date_downloads_nothing() {
    let b = bed("current");
    std::fs::write(&b.exe, line(NEW)).unwrap();
    let f = Fake::new();
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok);
    assert_eq!(f.fetched.get(), 0);
    assert_eq!(rep.lines, vec!["= drover is at build-2222222".to_string()]);
}

#[test]
fn a_checksum_mismatch_leaves_the_live_binary() {
    let b = bed("checksum");
    let f = Fake::new();
    f.publish("build-2222222", asset(), line(NEW).as_bytes(), Some(&"0".repeat(64)));
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(!rep.ok);
    assert!(rep.lines.iter().any(|l| l.contains("checksum")), "{:?}", rep.lines);
    assert_eq!(b.live(), line(OLD));
    assert!(!b.leftovers());
    assert_eq!(f.restarts.get(), 0);
}

#[test]
fn a_download_naming_another_commit_is_refused() {
    let b = bed("version");
    let f = Fake::new();
    f.publish("build-2222222", asset(), line(OLD).as_bytes(), None);
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(!rep.ok);
    assert!(rep.lines.iter().any(|l| l.contains("not 2222222")), "{:?}", rep.lines);
    assert_eq!(b.live(), line(OLD));
    assert!(!b.leftovers());
}

#[test]
fn an_unhealthy_serve_is_rolled_back() {
    let b = bed("rollback");
    let f = Fake {
        healthy: false,
        ..Fake::new()
    };
    f.publish("build-2222222", asset(), line(NEW).as_bytes(), None);
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(!rep.ok);
    assert!(rep.lines.iter().any(|l| l.contains("rolled back")), "{:?}", rep.lines);
    assert_eq!(b.live(), line(OLD));
    assert_eq!(f.restarts.get(), 2, "restarted on the new build, then on the old one");
}

#[test]
fn an_unpublished_build_waits_without_failing() {
    let b = bed("pending");
    let f = Fake::new();
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok, "{:?}", rep.lines);
    assert!(rep.lines.iter().any(|l| l.contains("waiting for the build")));
    assert_eq!(b.live(), line(OLD));
}

#[test]
fn a_milestone_release_is_ignored_and_only_the_build_release_installs() {
    let b = bed("milestone");
    let f = Fake::new();
    let milestone = format!("drover 0.2.0 ({NEW})\n");
    f.publish("v0.2.0", asset(), milestone.as_bytes(), None);
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok, "{:?}", rep.lines);
    assert!(rep.lines.iter().any(|l| l.contains("waiting for the build")));
    assert_eq!((b.live(), f.restarts.get()), (line(OLD), 0));
    f.publish("build-2222222", asset(), line(NEW).as_bytes(), None);
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok, "{:?}", rep.lines);
    assert!(rep.lines.iter().any(|l| l.contains("installed drover build-2222222")));
    assert_eq!(b.live(), line(NEW));
}

#[test]
fn dry_run_and_unloaded_serve_change_nothing_they_should_not() {
    let b = bed("dry");
    let f = Fake {
        loaded: false,
        ..Fake::new()
    };
    f.publish("build-2222222", asset(), line(NEW).as_bytes(), None);
    let dry = UpdateOpts {
        dry_run: true,
        ..b.opts()
    };
    let rep = update(&f, &b.cfg, &dry);
    assert!(
        rep.ok
            && rep
                .lines
                .iter()
                .any(|l| l.starts_with("would install drover build-2222222"))
    );
    assert_eq!((f.fetched.get(), b.live()), (0, line(OLD)));
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok, "{:?}", rep.lines);
    assert_eq!(b.live(), line(NEW));
    assert_eq!(f.restarts.get(), 0);
    assert!(rep.lines.iter().any(|l| l.contains("is not loaded")));
}

#[test]
fn a_staging_channel_reads_staging_tags() {
    let b = bed("staging");
    let f = Fake::new();
    f.publish("build-staging-2222222", asset(), line(NEW).as_bytes(), None);
    let opts = UpdateOpts {
        channel: Some("staging".into()),
        ..b.opts()
    };
    let rep = update(&f, &b.cfg, &opts);
    assert!(rep.ok, "{:?}", rep.lines);
    assert_eq!(b.live(), line(NEW));
}

fn ui_bed(name: &str) -> (Bed, PathBuf) {
    let mut b = bed(name);
    std::fs::write(&b.exe, line(NEW)).unwrap();
    let ui = b.dir.join("ui/dist");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(ui.join("index.html"), "old ui").unwrap();
    b.cfg.ui_dir = Some(ui.clone());
    b.cfg.self_update.ui = Some(ReleaseSource {
        repo: "drover-ui".into(),
        github: None,
        releases_dir: None,
    });
    (b, ui)
}

#[test]
fn the_ui_tarball_installs_into_ui_dir_once() {
    let (b, ui) = ui_bed("ui");
    let f = Fake::new();
    f.publish("build-2222222", UI_ASSET, b"new ui", None);
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok, "{:?}", rep.lines);
    assert_eq!(std::fs::read_to_string(ui.join("index.html")).unwrap(), "new ui");
    assert_eq!(std::fs::read_to_string(ui.join(UI_MARK)).unwrap().trim(), NEW);
    assert!(!sibling(&ui, ".old").exists() && !sibling(&ui, ".update").exists());
    let fetched = f.fetched.get();
    let again = update(&f, &b.cfg, &b.opts());
    assert!(again.lines.iter().any(|l| l == "= drover-ui is at build-2222222"));
    assert_eq!(f.fetched.get(), fetched);
}

#[test]
fn a_git_checkout_ui_dir_is_left_to_ui_sync() {
    let (b, ui) = ui_bed("ui-git");
    let f = Fake {
        in_git: true,
        ..Fake::new()
    };
    f.publish("build-2222222", UI_ASSET, b"new ui", None);
    let rep = update(&f, &b.cfg, &b.opts());
    assert!(rep.ok);
    assert!(rep.lines.iter().any(|l| l.contains("git checkout")));
    assert_eq!(std::fs::read_to_string(ui.join("index.html")).unwrap(), "old ui");
}

#[test]
fn health_reads_the_sha_field() {
    let raw = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{{\"ok\":true,\"sha\":\"{NEW}\"}}");
    assert_eq!(json_body(&raw).and_then(|v| named_sha(&v)).unwrap(), NEW);
    assert!(json_body("HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}")
        .and_then(|v| named_sha(&v))
        .is_err());
}

const REFUSED: &str = "OS_REASON_CODESIGNING";
const PLIST: &str = "Library/LaunchAgents/dev.drover.serve.plist";

#[derive(Default)]
struct Launchd {
    exe: PathBuf,
    loaded: bool,
    leaving: usize,
    rule: Option<String>,
    running: bool,
    reason: &'static str,
    new_never_starts: Option<&'static str>,
    calls: Vec<String>,
}

impl Launchd {
    fn spawn(&mut self) -> (bool, String) {
        let signature = std::fs::read_to_string(&self.exe).unwrap();
        let rule = self.rule.get_or_insert_with(|| signature.clone());
        let failure = self.new_never_starts.filter(|_| signature == line(NEW));
        let failure = failure.or((*rule != signature).then_some(REFUSED));
        self.running = failure.is_none();
        self.reason = failure.unwrap_or(self.reason);
        (true, String::new())
    }

    fn answer(&mut self, args: &[String]) -> (bool, String) {
        let verb = args[0].as_str();
        if verb != "print" {
            self.calls.push(verb.into());
        } else if self.leaving > 0 {
            self.leaving -= 1;
            self.loaded = self.leaving > 0;
        }
        match verb {
            "print" if self.loaded => {
                let pid = if self.running { "\tpid = 42\n" } else { "" };
                (true, format!("{pid}\tlast exit reason = {}\n", self.reason))
            }
            "bootout" if self.loaded => {
                (self.leaving, self.running, self.rule) = (3, false, None);
                (false, "36: Operation now in progress".into())
            }
            "bootstrap" if !self.loaded && Path::new(&args[2]).is_file() => {
                self.loaded = true;
                self.spawn()
            }
            "kickstart" if self.loaded && self.leaving == 0 => self.spawn(),
            _ => (false, format!("{verb} failed")),
        }
    }
}

fn launchd_bed(name: &str, new_never_starts: Option<&'static str>) -> (Bed, Fake, Arc<Mutex<Launchd>>) {
    let b = bed(name);
    let plist = b.dir.join(PLIST);
    std::fs::create_dir_all(plist.parent().unwrap()).unwrap();
    std::fs::write(&plist, "hand-written").unwrap();
    let state = Arc::new(Mutex::new(Launchd {
        exe: b.exe.clone(),
        loaded: true,
        rule: Some(line(OLD)),
        running: true,
        reason: "OS_REASON_SIGNAL",
        new_never_starts,
        ..Launchd::default()
    }));
    let shared = Arc::clone(&state);
    let run = move |_: &str, args: &[String], _: Duration| Ok(shared.lock().unwrap().answer(args));
    let env = crate::timer::tests::launchd_env(&b.dir, Runner(Arc::new(run)));
    let job = ServeJob::new(env, &b.cfg, &b.dir.join("drover.toml"), &b.exe).unwrap();
    let f = Fake {
        launchd: Some((job, Arc::clone(&state))),
        ..Fake::new()
    };
    f.publish("build-2222222", asset(), line(NEW).as_bytes(), None);
    (b, f, state)
}

#[test]
fn only_a_signature_refusal_registers_the_job_again_and_serve_always_ends_up_running() {
    let repair = ["kickstart", "bootout", "bootstrap"];
    let repair_twice = ["kickstart", "bootout", "bootstrap", "bootout", "bootstrap"];
    let restart_twice = ["kickstart", "kickstart"];
    for (name, new_never_starts, healthy, plist, calls, said) in [
        ("repaired", None, true, true, &repair[..], "healthy on 2222222"),
        ("refused-again", Some(REFUSED), true, true, &repair_twice, "rolled back"),
        ("repaired-unhealthy", None, false, true, &repair_twice, "rolled back"),
        ("no-plist", None, true, false, &restart_twice, "serve.plist is missing"),
        (
            "crash",
            Some("OS_REASON_DYLD"),
            true,
            true,
            &restart_twice,
            "rolled back",
        ),
    ] {
        let (b, mut f, state) = launchd_bed(name, new_never_starts);
        f.healthy = healthy;
        if !plist {
            state.lock().unwrap().reason = REFUSED;
            std::fs::remove_file(b.dir.join(PLIST)).unwrap();
        }
        let rep = update(&f, &b.cfg, &b.opts());
        let last = rep.lines.last().unwrap();
        assert!(last.contains(said) && !last.contains("failed too"), "{name}: {last}");
        assert_eq!(rep.ok, name == "repaired", "{name}");
        assert_eq!(b.live(), line(if rep.ok { NEW } else { OLD }), "{name}");
        assert_eq!(rep.lines.iter().any(|l| l.contains(REFUSED)), name != "crash", "{name}");
        let kept = std::fs::read_to_string(b.dir.join(PLIST));
        assert_eq!(kept.ok().as_deref(), plist.then_some("hand-written"), "{name}");
        let l = state.lock().unwrap();
        assert!(l.loaded && l.running, "{name}");
        assert_eq!(l.calls, calls, "{name}");
    }
}

#[test]
fn a_running_job_that_still_names_an_old_refusal_is_not_refused() {
    let old = format!("\tlast exit reason = {REFUSED}\n");
    assert!(serve_job::refused_for_signature(&old));
    assert!(!serve_job::refused_for_signature(&format!("\tpid = 42\n{old}")));
}
