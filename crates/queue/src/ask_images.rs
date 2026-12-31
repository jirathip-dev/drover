use crate::records::ask_images::AskImage;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

pub(crate) const DESIGN_IMAGES_DIR: &str = "docs/design";
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Collected {
    pub images: Vec<AskImage>,
    pub left_out: Vec<String>,
}

#[must_use]
pub(crate) fn spike_dir(issue: u64) -> String {
    format!("{DESIGN_IMAGES_DIR}/spike-{issue}")
}

#[must_use]
pub fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0'])
}

fn real_dir(cwd: &Path, rel: &str) -> Option<PathBuf> {
    if !cwd.is_absolute() {
        return None;
    }
    let mut dir = cwd.to_path_buf();
    for part in Path::new(rel).components() {
        let Component::Normal(part) = part else {
            return None;
        };
        dir.push(part);
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            return None;
        }
    }
    Some(dir)
}

#[must_use]
pub(crate) fn list(cwd: &Path, rel: &str) -> Vec<PathBuf> {
    let Some(entries) = real_dir(cwd, rel).and_then(|dir| fs::read_dir(dir).ok()) else {
        return Vec::new();
    };
    let mut images: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("png")))
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .collect();
    images.sort();
    images
}

#[cfg(unix)]
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.len() == b.len()
}

fn read_inside(cwd: &Path, rel: &str, path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let file = File::open(path)?;
    let opened = file.metadata()?;
    let listed = fs::symlink_metadata(path)?;
    if real_dir(cwd, rel).is_none() || !listed.is_file() || !same_file(&opened, &listed) {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    let mut bytes = Vec::new();
    let read = file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(u64::try_from(read).is_ok_and(|n| n <= max).then_some(bytes))
}

/// Reads an image that an ask names by its path in a worktree. `None` when it is gone, or when any part of the path below the worktree is a symlink.
pub fn read_design(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let depth = Path::new(DESIGN_IMAGES_DIR).components().count();
    let Some(cwd) = path.ancestors().nth(depth.saturating_add(1)) else {
        return Ok(None);
    };
    if path.parent() != Some(cwd.join(DESIGN_IMAGES_DIR).as_path()) {
        return Ok(None);
    }
    match read_inside(cwd, DESIGN_IMAGES_DIR, path, u64::MAX) {
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied) => Ok(None),
        read => read,
    }
}

#[must_use]
pub(crate) fn collect(cwd: &Path, rel: &str) -> Collected {
    collect_within(cwd, rel, MAX_IMAGE_BYTES, MAX_TOTAL_BYTES)
}

fn collect_within(cwd: &Path, rel: &str, max_image: u64, max_total: u64) -> Collected {
    let mut out = Collected::default();
    let mut room = max_total;
    for path in list(cwd, rel) {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let servable = path.file_name().is_some_and(|n| n == name.as_str()) && is_plain_file_name(&name);
        match read_inside(cwd, rel, &path, max_image.min(room)) {
            Ok(Some(bytes)) if servable => {
                room = room.saturating_sub(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                out.images.push(AskImage { name, bytes });
            }
            _ => out.left_out.push(name),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;
    use anyhow::Result;

    const REL: &str = "docs/design/spike-7";

    fn names(found: &Collected) -> Vec<&str> {
        found.images.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn only_plain_png_files_are_collected_under_their_own_names() -> Result<()> {
        let tree = ScratchDir::new("ask-images")?;
        let dir = tree.join(REL);
        fs::create_dir_all(dir.join("nested.png"))?;
        fs::write(dir.join("five problems, dark.png"), b"dark")?;
        fs::write(dir.join("OK.PNG"), b"ok")?;
        fs::write(dir.join("page.html"), b"<script>")?;
        fs::write(dir.join(".hidden.png"), b"hidden")?;
        let found = collect(&tree, REL);
        assert_eq!(names(&found), ["OK.PNG", "five problems, dark.png"]);
        assert_eq!(found.left_out, [".hidden.png"]);
        assert_eq!(collect(&tree, "docs/other"), Collected::default());
        assert_eq!(collect(&tree, "docs/design/../design/spike-7"), Collected::default());
        assert_eq!(collect(Path::new("relative"), REL), Collected::default());
        Ok(())
    }

    #[test]
    fn oversized_images_are_named_as_left_out() -> Result<()> {
        let tree = ScratchDir::new("ask-images-big")?;
        let dir = tree.join(REL);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("a.png"), b"1234")?;
        fs::write(dir.join("b.png"), b"12345")?;
        fs::write(dir.join("c.png"), b"123")?;
        fs::write(dir.join("d.png"), b"12")?;
        let found = collect_within(&tree, REL, 4, 6);
        assert_eq!(names(&found), ["a.png", "d.png"]);
        assert_eq!(found.left_out, ["b.png", "c.png"]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_any_level_attaches_nothing_from_outside() -> Result<()> {
        use std::os::unix::fs::symlink;
        let outside = ScratchDir::new("ask-images-outside")?;
        fs::create_dir_all(outside.join("design/spike-7"))?;
        fs::write(outside.join("design/spike-7/secret.png"), b"secret")?;
        for (link, target) in [
            ("docs", outside.to_path_buf()),
            ("docs/design", outside.join("design")),
            (REL, outside.join("design/spike-7")),
            (
                "docs/design/spike-7/secret.png",
                outside.join("design/spike-7/secret.png"),
            ),
        ] {
            let tree = ScratchDir::new("ask-images-link")?;
            let at = tree.join(link);
            if let Some(parent) = at.parent() {
                fs::create_dir_all(parent)?;
            }
            symlink(target, &at)?;
            assert_eq!(collect(&tree, REL), Collected::default(), "{link}");
            let secret = tree.join(REL).join("secret.png");
            assert!(read_inside(&tree, REL, &secret, 100).is_err(), "{link}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bug_142_a_folder_swapped_for_a_symlink_after_the_ask_serves_nothing() -> Result<()> {
        use std::os::unix::fs::symlink;
        let outside = ScratchDir::new("ask-images-swap-outside")?;
        fs::create_dir_all(outside.join("design"))?;
        fs::write(outside.join("design/home.png"), b"secret")?;
        for (swapped, target) in [
            ("docs", outside.to_path_buf()),
            ("docs/design", outside.join("design")),
            ("docs/design/home.png", outside.join("design/home.png")),
        ] {
            let tree = ScratchDir::new("ask-images-swap")?;
            fs::create_dir_all(tree.join(DESIGN_IMAGES_DIR))?;
            let image = tree.join(DESIGN_IMAGES_DIR).join("home.png");
            fs::write(&image, b"mine")?;
            assert_eq!(list(&tree, DESIGN_IMAGES_DIR), std::slice::from_ref(&image));
            assert_eq!(read_design(&image)?.as_deref(), Some(&b"mine"[..]));
            let at = tree.join(swapped);
            fs::rename(&at, tree.join("moved"))?;
            assert_eq!(read_design(&image)?, None, "{swapped} gone");
            symlink(target, &at)?;
            assert_eq!(fs::read(&image)?, b"secret");
            assert_eq!(read_design(&image)?, None, "{swapped}");
        }
        assert_eq!(read_design(&outside.join("design/home.png"))?, None);
        assert_eq!(read_design(Path::new("home.png"))?, None);
        Ok(())
    }
}
