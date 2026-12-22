//! The reserve fallback only accepts individually identifiable rustc library outputs, in the flat
//! `<profile>/deps/` layout and in the `<profile>/build/<package>/<hash>/out/` layout.
//! Keep the dep-info, fingerprints, binaries, links, diagnostics, build script products, every `out/`
//! directory itself and every unrecognized file.
use super::{disposable, real_dir, Held};
use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

pub(super) const LIMIT: usize = 3;
/// Output directories under a profile, after `incremental` is exhausted.
pub(super) const KINDS: [&str; 2] = ["deps", "build"];

/// What one batch did: how many libraries it removed, and whether a directory or removal that could not be proven
/// safe aborted it. An abort keeps the count of earlier removals and ends the batch and the pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Batch {
    pub(crate) removed: usize,
    pub(crate) aborted: bool,
}

fn ordinary(path: &Path, volume: &Metadata, now: SystemTime) -> Option<Metadata> {
    let meta = path.symlink_metadata().ok()?;
    (meta.is_file() && links(&meta) == 1 && disposable(&meta, volume, now)).then_some(meta)
}

fn unit_hash(hash: &str) -> bool {
    hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

// Dep-info escapes spaces, colons and a few other characters. Never guess at an escaped target.
fn plain(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    (!text.is_empty() && !text.contains([' ', '\t', '\n', '\\', ':', '#', '$'])).then(|| text.to_owned())
}

/// The only accepted dep-info targets: this file by its absolute path as walked or canonicalized,
/// or relative to the checkout root, which is where Cargo runs rustc.
fn targets(path: &Path, wt: &Path) -> Option<Vec<String>> {
    let canonical = path.parent()?.canonicalize().ok()?.join(path.file_name()?);
    [path, canonical.as_path(), path.strip_prefix(wt).ok()?]
        .into_iter()
        .map(plain)
        .collect()
}

/// A dep-info line names `target: inputs`. The file is an output only when a rule's whole left side equals an
/// accepted target and lists inputs. rustc also writes an empty rule for every input it read, such as an
/// `include_bytes!` file, so an empty rule or any mention among the inputs marks a compiler input instead.
fn names_target(text: &str, targets: &[String]) -> bool {
    let mut produced = false;
    for (left, rest) in text.lines().filter_map(|line| line.split_once(':')) {
        let mut inputs = rest.split_whitespace().peekable();
        if !rest.is_empty() && !rest.starts_with(' ') {
            continue;
        }
        if targets.iter().any(|t| t == left) {
            if inputs.peek().is_none() {
                return false;
            }
            produced = true;
        }
        if inputs.any(|input| targets.iter().any(|t| t == input)) {
            return false;
        }
    }
    produced
}

/// A recognized library, still open, with the metadata it had when it was judged and the header it must carry.
struct Verified {
    file: File,
    snapshot: Metadata,
    magic: &'static [u8],
}

impl Verified {
    /// `meta` is the same unchanged file: same identity, single link, length and modification time, and the open
    /// file still starts with the library header. An in-place rewrite keeps the identity but not the rest.
    fn unchanged(&self, meta: &Metadata) -> bool {
        let mut header = [0u8; 8];
        meta.is_file()
            && same_file(meta, &self.snapshot)
            && links(meta) == 1
            && meta.len() == self.snapshot.len()
            && meta.modified().is_ok_and(|m| self.snapshot.modified().ok() == Some(m))
            && (&self.file).seek(SeekFrom::Start(0)).is_ok()
            && (&self.file).read_exact(&mut header).is_ok()
            && header.starts_with(self.magic)
    }
}

/// Returns the verified library still open, so removal can prove it deletes this file and no replacement.
fn recognizable(path: &Path, unit: Option<&str>, wt: &Path, volume: &Metadata, now: SystemTime) -> Option<Verified> {
    let magic: &'static [u8] = match path.extension()?.to_str()? {
        "rlib" => b"!<arch>\n",
        "rmeta" => b"rust\0\0\0",
        _ => return None,
    };
    let stem = path.file_stem()?.to_str()?.strip_prefix("lib")?;
    let (name, hash) = stem.rsplit_once('-')?;
    if name.is_empty()
        || !name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric())
        || !unit_hash(hash)
        || unit.is_some_and(|unit| unit != hash)
    {
        return None;
    }
    let meta = ordinary(path, volume, now)?;
    let dep = path.with_file_name(format!("{stem}.d"));
    if ordinary(&dep, volume, now)?.len() > 1024 * 1024 {
        return None;
    }
    if !names_target(&fs::read_to_string(dep).ok()?, &targets(path, wt)?) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    if !same_file(&file.metadata().ok()?, &meta) {
        return None;
    }
    let mut header = [0u8; 8];
    file.read_exact(&mut header).ok()?;
    header.starts_with(magic).then_some(Verified {
        file,
        snapshot: meta,
        magic,
    })
}

/// Library directories with the unit hash they must carry. In the `build` layout only
/// `<package>/<hash>/out` with a sibling `fingerprint/` qualifies; build script units have no libraries.
fn units(cache: &Path) -> Option<Vec<(PathBuf, Option<String>)>> {
    if cache.ends_with("deps") {
        return Some(vec![(cache.to_path_buf(), None)]);
    }
    let mut found = Vec::new();
    for package in fs::read_dir(cache).ok()? {
        let package = package.ok()?.path();
        if !real_dir(&package) {
            continue;
        }
        for unit in fs::read_dir(&package).ok()? {
            let unit = unit.ok()?.path();
            let Some(hash) = unit.file_name().and_then(|n| n.to_str()).filter(|h| unit_hash(h)) else {
                continue;
            };
            if [unit.as_path(), &unit.join("out"), &unit.join("fingerprint")]
                .into_iter()
                .all(real_dir)
            {
                found.push((unit.join("out"), Some(hash.to_owned())));
            }
        }
    }
    found.sort();
    Some(found)
}

/// Where a test hook runs: right before a removal is checked, or right after the private name was unlinked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Remove,
    Unlinked,
}

struct Claim<'a> {
    wt: &'a Path,
    root: &'a Path,
    volume: Metadata,
    profile: &'a Path,
    lock: PathBuf,
    held: &'a Held,
    now: SystemTime,
    /// Production passes a no-op; tests swap files or block cleanup here.
    hook: &'a dyn Fn(Stage, &Path),
}

impl Claim<'_> {
    // Every directory from the file up to the work root, including the checkout and its repository directory, is
    // still a real directory on the work volume, owned by the work root's owner, and the profile lock is still held.
    // The work root itself is still the very directory pinned when the batch began. A mount, a foreign directory or
    // a checkout or work root replaced by a symlink never qualifies.
    fn intact(&self, dir: &Path) -> bool {
        self.held.verify(&self.lock).is_some()
            && dir.starts_with(self.profile)
            && self.profile.starts_with(self.wt)
            && dir
                .strip_prefix(self.root)
                .is_ok_and(|rest| rest.components().all(|c| matches!(c, Component::Normal(_))))
            && self
                .root
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && same_file(&meta, &self.volume))
            && dir.ancestors().take_while(|p| *p != self.root).all(|p| {
                p.symlink_metadata()
                    .is_ok_and(|meta| meta.is_dir() && same_owner(&meta, &self.volume))
            })
    }

    // The directory is still the one swept, below intact ancestors, and `path` still names the verified file.
    fn settled(&self, dir: &Path, pinned: &Metadata, path: &Path, verified: &Verified) -> bool {
        self.intact(dir)
            && dir.symlink_metadata().is_ok_and(|here| same_file(&here, pinned))
            && path
                .symlink_metadata()
                .is_ok_and(|current| verified.unchanged(&current))
    }

    fn remove(&self, dir: &Path, pinned: &Metadata, path: &Path, verified: &Verified) -> Option<()> {
        (self.hook)(Stage::Remove, path);
        self.settled(dir, pinned, path, verified).then_some(())?;
        self.dispose(path, verified)
    }

    // A name can be swapped between any check and the unlink. Move the candidate atomically into a fresh private
    // directory on the work volume outside the checkout, prove the moved object is the unchanged verified file, and
    // unlink only that private name. The real checkout and every ancestor through the work root are validated again
    // right before and right after the move. Anything else is preserved and put back without replacing a file that
    // took its original name meanwhile.
    fn dispose(&self, path: &Path, verified: &Verified) -> Option<()> {
        let dir = path.parent()?;
        let private = private_dir(self.root)?;
        let moved = private.join(path.file_name()?);
        if !self.intact(dir) || fs::rename(path, &moved).is_err() {
            drop(fs::remove_dir(&private));
            return None;
        }
        let proven = self.intact(dir) && moved.symlink_metadata().is_ok_and(|meta| verified.unchanged(&meta));
        if !proven || fs::remove_file(&moved).is_err() {
            restore(&moved, path);
            drop(fs::remove_dir(&private));
            return None;
        }
        (self.hook)(Stage::Unlinked, &moved);
        // The library is gone. An empty private directory left behind must not hide the removal from the count.
        drop(fs::remove_dir(&private));
        Some(())
    }

    /// Sweep one directory. A directory with links or unreadable entries is skipped; a removal that cannot be
    /// proven safe aborts.
    fn sweep(&self, dir: &Path, unit: Option<&str>, batch: &mut Batch) {
        let Ok(pinned) = dir.symlink_metadata() else { return };
        let Ok(entries) = fs::read_dir(dir) else { return };
        let Ok(mut entries) = entries.collect::<std::io::Result<Vec<_>>>() else {
            return;
        };
        if entries
            .iter()
            .any(|entry| entry.file_type().map_or(true, |kind| kind.is_symlink()))
        {
            return;
        }
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let Some(verified) = recognizable(&path, unit, self.wt, &self.volume, self.now) else {
                continue;
            };
            if self.remove(dir, &pinned, &path, &verified).is_none() {
                batch.aborted = true;
                return;
            }
            batch.removed += 1;
        }
    }
}

/// A fresh directory only this pass can name, owner-only, directly under the work root.
fn private_dir(root: &Path) -> Option<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = root.join(format!(".drover-reclaim-{}-{n}", std::process::id()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir).ok()?;
    Some(dir)
}

/// Return a moved object to its name. A hard link never replaces an existing file, so a file created at `path` in
/// the meantime wins and the moved one stays in its private directory for a person to inspect.
fn restore(moved: &Path, path: &Path) {
    if fs::hard_link(moved, path).is_ok() {
        drop(fs::remove_file(moved));
    }
}

#[cfg(unix)]
fn same_owner(meta: &Metadata, volume: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.dev() == volume.dev() && meta.uid() == volume.uid()
}

#[cfg(not(unix))]
fn same_owner(_meta: &Metadata, _volume: &Metadata) -> bool {
    false
}

#[cfg(unix)]
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(_a: &Metadata, _b: &Metadata) -> bool {
    false
}

#[cfg(unix)]
fn links(meta: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn links(_meta: &Metadata) -> u64 {
    u64::MAX
}

/// Remove recognized libraries in one checkout's `deps` or `build` directory. One call is one batch. Every file
/// and directory is judged against the work directory `root`, never against a directory found inside the cache.
/// The first directory or removal that cannot be proven safe aborts the whole batch.
pub(super) fn reclaim(cache: &Path, wt: &Path, root: &Path, now: SystemTime, held: &Held) -> Batch {
    reclaim_with(cache, wt, root, now, held, &|_, _| {})
}

fn reclaim_with(
    cache: &Path,
    wt: &Path,
    root: &Path,
    now: SystemTime,
    held: &Held,
    hook: &dyn Fn(Stage, &Path),
) -> Batch {
    let mut batch = Batch::default();
    let Some(profile) = cache.parent() else { return batch };
    let Ok(volume) = root.symlink_metadata() else {
        return batch;
    };
    let claim = Claim {
        wt,
        root,
        volume,
        profile,
        lock: profile.join(".cargo-lock"),
        held,
        now,
        hook,
    };
    let Some(units) = units(cache) else { return batch };
    for (dir, unit) in units {
        if claim.intact(&dir) {
            claim.sweep(&dir, unit.as_deref(), &mut batch);
        } else {
            batch.aborted = true;
        }
        if batch.aborted {
            break;
        }
    }
    batch
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Fixture {
        tmp: crate::scratch::ScratchDir,
        wt: PathBuf,
        profile: PathBuf,
        out: PathBuf,
        lib: PathBuf,
        held: Held,
    }

    /// One `build/<package>/<hash>/` unit with a library and the dep-info naming it. Returns the library.
    fn unit(profile: &Path, package: &str, hash: &str) -> anyhow::Result<PathBuf> {
        let unit = profile.join("build").join(package).join(hash);
        let out = unit.join("out");
        fs::create_dir_all(&out)?;
        fs::create_dir_all(unit.join("fingerprint"))?;
        let lib = out.join(format!("libdemo-{hash}.rlib"));
        fs::write(&lib, b"!<arch>\ncompiled")?;
        fs::write(
            out.join(format!("demo-{hash}.d")),
            format!("{}: src/lib.rs\n", lib.display()),
        )?;
        Ok(lib)
    }

    // The checkout sits in a repository directory under the work root, as managed worktrees do.
    fn fixture(name: &str) -> anyhow::Result<Fixture> {
        let tmp = crate::scratch::ScratchDir::new(name)?;
        let wt = tmp.join("demo/issue-1");
        let profile = wt.join("target/debug");
        let lib = unit(&profile, "demo", "0123456789abcdef")?;
        let out = lib.parent().ok_or_else(|| anyhow::anyhow!("out"))?.to_path_buf();
        fs::write(profile.join(".cargo-lock"), "")?;
        let held = super::super::checkout_locks(&wt).ok_or_else(|| anyhow::anyhow!("locks"))?;
        Ok(Fixture {
            tmp,
            wt,
            profile,
            out,
            lib,
            held,
        })
    }

    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(3600)
    }

    fn claim<'a>(f: &'a Fixture, root: &'a Path) -> anyhow::Result<Claim<'a>> {
        Ok(Claim {
            wt: &f.wt,
            root,
            volume: root.symlink_metadata()?,
            profile: &f.profile,
            lock: f.profile.join(".cargo-lock"),
            held: &f.held,
            now: later(),
            hook: &|_, _| {},
        })
    }

    // The checkout, its repository directory and the work root itself are ancestors too. Any of them replaced by a
    // symlink to the very same locked tree after the batch began keeps every library: in the batch and on the move
    // path, where the work root identity was pinned before the replacement.
    #[test]
    fn a_replaced_checkout_repository_directory_or_work_root_keeps_libraries() -> anyhow::Result<()> {
        let f = fixture("outputs-replaced")?;
        let root: &Path = &f.tmp;
        let cache = f.profile.join("build");
        for replaced in [f.wt.clone(), root.join("demo"), root.to_path_buf()] {
            let real = replaced.with_extension("real");
            let replace = || -> std::io::Result<()> {
                fs::rename(&replaced, &real)?;
                std::os::unix::fs::symlink(&real, &replaced)
            };
            let put_back = || -> std::io::Result<()> {
                fs::remove_file(&replaced)?;
                fs::rename(&real, &replaced)
            };
            let swapped = std::cell::Cell::new(false);
            let hook = |stage: Stage, _: &Path| {
                if stage == Stage::Remove && !swapped.get() {
                    swapped.set(replace().is_ok());
                }
            };
            let batch = reclaim_with(&cache, &f.wt, root, later(), &f.held, &hook);
            assert!(swapped.get(), "{}", replaced.display());
            assert_eq!(
                batch,
                Batch {
                    removed: 0,
                    aborted: true
                },
                "{}",
                replaced.display()
            );
            assert!(f.lib.is_file());
            put_back()?;
            let claim = claim(&f, root)?;
            let verified = recognizable(&f.lib, None, &f.wt, &claim.volume, claim.now)
                .ok_or_else(|| anyhow::anyhow!("not recognized"))?;
            replace()?;
            assert!(claim.dispose(&f.lib, &verified).is_none(), "{}", replaced.display());
            assert!(f.lib.is_file());
            put_back()?;
        }
        assert_eq!(
            reclaim(&cache, &f.wt, root, later(), &f.held),
            Batch {
                removed: 1,
                aborted: false
            }
        );
        assert!(!f.lib.exists());
        Ok(())
    }

    // Once the private name is unlinked the library is gone. A private directory that cannot be removed afterwards
    // must not turn that removal into an abort or drop it from the count.
    #[test]
    fn a_stuck_private_directory_still_counts_the_removal() -> anyhow::Result<()> {
        let f = fixture("outputs-stuck")?;
        let root: &Path = &f.tmp;
        let stray = std::cell::RefCell::new(None);
        let hook = |stage: Stage, moved: &Path| {
            if stage == Stage::Unlinked {
                let path = moved.with_file_name("stray");
                *stray.borrow_mut() = fs::write(&path, b"keep").is_ok().then_some(path);
            }
        };
        let batch = reclaim_with(&f.profile.join("build"), &f.wt, root, later(), &f.held, &hook);
        assert_eq!(
            batch,
            Batch {
                removed: 1,
                aborted: false
            }
        );
        assert!(!f.lib.exists());
        let stray = stray.borrow().clone().ok_or_else(|| anyhow::anyhow!("no stray"))?;
        assert_eq!(fs::read(&stray)?, b"keep");
        Ok(())
    }

    // A replacement on the n-th removal, whatever the directory order, aborts the whole batch: every later build
    // unit survives and the count of earlier removals is kept.
    #[test]
    fn a_replacement_aborts_the_batch_and_keeps_earlier_counts() -> anyhow::Result<()> {
        for swap_at in [1, 2] {
            let f = fixture("outputs-abort")?;
            let root: &Path = &f.tmp;
            let libs = [
                f.lib.clone(),
                unit(&f.profile, "other", "1111111111111111")?,
                unit(&f.profile, "third", "2222222222222222")?,
            ];
            let calls = std::cell::Cell::new(0);
            let swapped = std::cell::RefCell::new(None);
            let before = |stage: Stage, path: &Path| {
                if stage != Stage::Remove {
                    return;
                }
                calls.set(calls.get() + 1);
                if calls.get() == swap_at {
                    let swap = path.with_extension("swap");
                    let replaced = fs::write(&swap, b"!<arch>\nunverified").and_then(|()| fs::rename(&swap, path));
                    *swapped.borrow_mut() = replaced.is_ok().then(|| path.to_path_buf());
                }
            };
            let batch = reclaim_with(&f.profile.join("build"), &f.wt, root, later(), &f.held, &before);
            assert_eq!(
                batch,
                Batch {
                    removed: swap_at - 1,
                    aborted: true
                },
                "swap at {swap_at}"
            );
            let swapped = swapped.borrow().clone().ok_or_else(|| anyhow::anyhow!("no swap"))?;
            assert_eq!(fs::read(&swapped)?, b"!<arch>\nunverified");
            let kept = libs.iter().filter(|lib| lib.is_file()).count();
            assert_eq!(kept, libs.len() - (swap_at - 1), "swap at {swap_at}");
        }
        Ok(())
    }

    // A nested `out/` on another volume or owner must not become its own reference. `/dev` stands in for a
    // foreign work root: a different device and owner from the scratch checkout, which is not below it either.
    #[test]
    fn every_ancestor_is_judged_against_the_work_root() -> anyhow::Result<()> {
        let Fixture {
            tmp,
            wt,
            profile,
            out,
            lib,
            held,
        } = fixture("outputs-root")?;
        let cache = profile.join("build");
        assert_eq!(reclaim(&cache, &wt, Path::new("/dev"), later(), &held).removed, 0);
        assert!(lib.is_file());
        assert_eq!(reclaim(&cache, &wt, &tmp, later(), &held).removed, 1);
        assert!(!lib.exists() && out.is_dir());
        Ok(())
    }

    // A file or directory swapped in after recognition was never verified, so it must survive. Only the very file
    // that was recognized may be unlinked.
    #[test]
    fn replacement_after_recognition_is_kept() -> anyhow::Result<()> {
        let f = fixture("outputs-swap")?;
        let root = &*f.tmp;
        let claim = claim(&f, root)?;
        let recognize = || {
            recognizable(&f.lib, Some("0123456789abcdef"), &f.wt, &claim.volume, claim.now)
                .ok_or_else(|| anyhow::anyhow!("not recognized"))
        };
        let pinned = f.out.symlink_metadata()?;

        let verified = recognize()?;
        let swap = f.out.join("swap");
        fs::write(&swap, b"!<arch>\nunverified")?;
        fs::rename(&swap, &f.lib)?;
        assert!(claim.remove(&f.out, &pinned, &f.lib, &verified).is_none());
        assert_eq!(fs::read(&f.lib)?, b"!<arch>\nunverified");

        let verified = recognize()?;
        let moved = f.out.with_file_name("moved");
        fs::rename(&f.out, &moved)?;
        fs::create_dir(&f.out)?;
        fs::copy(moved.join("libdemo-0123456789abcdef.rlib"), &f.lib)?;
        assert!(claim.remove(&f.out, &pinned, &f.lib, &verified).is_none());
        assert!(f.lib.is_file() && moved.join("libdemo-0123456789abcdef.rlib").is_file());
        fs::remove_dir_all(&f.out)?;
        fs::rename(&moved, &f.out)?;

        // Rewritten in place: same identity, different bytes. Neither a new length nor, with the time put back,
        // a lost header may be deleted.
        let verified = recognize()?;
        fs::write(&f.lib, b"replacement")?;
        assert!(claim.remove(&f.out, &pinned, &f.lib, &verified).is_none());
        assert!(claim.dispose(&f.lib, &verified).is_none());
        assert_eq!(fs::read(&f.lib)?, b"replacement");
        fs::write(&f.lib, b"!<arch>\nunverified")?;
        let verified = recognize()?;
        let rewrite = fs::OpenOptions::new().write(true).open(&f.lib)?;
        std::io::Write::write_all(&mut &rewrite, b"XXXXXXXX")?;
        rewrite.set_modified(verified.snapshot.modified()?)?;
        drop(rewrite);
        assert!(claim.dispose(&f.lib, &verified).is_none());
        assert!(fs::read(&f.lib)?.starts_with(b"XXXXXXXX"));
        fs::write(&f.lib, b"!<arch>\nunverified")?;

        let verified = recognize()?;
        assert!(claim.remove(&f.out, &pinned, &f.lib, &verified).is_some());
        assert!(!f.lib.exists());
        assert_eq!(fs::read_dir(&f.out)?.count(), 1, "only the dep-info stays");
        Ok(())
    }

    // A swap right before the move: the moved object is not the verified file, so it returns to its name. A file
    // that took the original name in the meantime is never overwritten, and the moved object is kept.
    #[test]
    fn a_swap_before_the_move_is_put_back_without_overwriting() -> anyhow::Result<()> {
        let f = fixture("outputs-park")?;
        let root = &*f.tmp;
        let claim = claim(&f, root)?;
        let private = || -> anyhow::Result<Vec<PathBuf>> {
            Ok(fs::read_dir(root)?
                .map(|e| e.map(|e| e.path()))
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(".drover-reclaim-"))
                })
                .collect())
        };
        let verified = recognizable(&f.lib, None, &f.wt, &claim.volume, claim.now)
            .ok_or_else(|| anyhow::anyhow!("not recognized"))?;
        let swap = f.out.join("swap");
        fs::write(&swap, b"!<arch>\nunverified")?;
        fs::rename(&swap, &f.lib)?;
        assert!(claim.dispose(&f.lib, &verified).is_none());
        assert_eq!(fs::read(&f.lib)?, b"!<arch>\nunverified");
        assert_eq!(private()?, Vec::<PathBuf>::new());

        let moved = private_dir(root)
            .ok_or_else(|| anyhow::anyhow!("private"))?
            .join("lib.rlib");
        fs::rename(&f.lib, &moved)?;
        fs::write(&f.lib, b"newcomer")?;
        restore(&moved, &f.lib);
        assert_eq!(fs::read(&f.lib)?, b"newcomer");
        assert_eq!(fs::read(&moved)?, b"!<arch>\nunverified");
        fs::remove_file(&f.lib)?;
        restore(&moved, &f.lib);
        assert!(!moved.exists() && fs::read(&f.lib)? == b"!<arch>\nunverified");
        Ok(())
    }
}
