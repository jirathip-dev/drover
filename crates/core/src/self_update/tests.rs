use super::*;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";

struct Fake {
    heads: BTreeMap<String, String>,
    assets: RefCell<BTreeMap<(String, String), Vec<u8>>>,
    fetched: Cell<usize>,
    in_git: bool,
    loaded: bool,
    healthy: bool,
    restarts: Cell<usize>,
}

impl Fake {
    fn new() -> Self {
        Self {
            heads: BTreeMap::from([("drover".into(), NEW.into()), ("drover-ui".into(), NEW.into())]),
            assets: RefCell::new(BTreeMap::new()),
            fetched: Cell::new(0),
            in_git: false,
            loaded: true,
            healthy: true,
            restarts: Cell::new(0),
        }
    }

    fn publish(&self, tag: &str, name: &str, bytes: &[u8], sum: Option<&str>) {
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
        Ok(())
    }

    fn wait_healthy(&self, sha: &str) -> Result<()> {
        if self.healthy {
            Ok(())
        } else {
            Err(anyhow!("no healthy serve on {sha}"))
        }
    }
}

fn line(sha: &str) -> String {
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

fn asset() -> &'static str {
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
