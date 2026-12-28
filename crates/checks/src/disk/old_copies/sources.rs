use std::path::{Path, PathBuf};
use std::time::SystemTime;

const TRACKED_HEADER: [u8; 6] = [1, 0, 0, 0, 0xff, 1];

pub(super) struct Built {
    pub(super) at: SystemTime,
    pub(super) tracked: Vec<PathBuf>,
}

fn cut<'a>(left: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, rest) = left.split_at_checked(len)?;
    *left = rest;
    Some(head)
}

fn number(left: &mut &[u8]) -> Option<usize> {
    let bytes = cut(left, 4)?.try_into().ok()?;
    u32::from_le_bytes(bytes).try_into().ok()
}

fn tracked_file(left: &mut &[u8]) -> Option<PathBuf> {
    let kind = cut(left, 1)?;
    let len = number(left)?;
    let path = std::str::from_utf8(cut(left, len)?).ok()?;
    let checksum = cut(left, 1)?;
    (matches!(kind, [0 | 1]) && checksum == [0]).then(|| PathBuf::from(path))
}

pub(super) fn tracked(mut info: &[u8]) -> Option<Vec<PathBuf>> {
    let left = &mut info;
    if cut(left, TRACKED_HEADER.len())? != TRACKED_HEADER {
        return None;
    }
    let files = number(left)?;
    (0..files).map(|_| tracked_file(left)).collect()
}

fn unescaped(path: &str) -> PathBuf {
    PathBuf::from(path.replace("\\ ", " "))
}

pub(super) fn parse(info: &str, own: &Path) -> Option<Vec<PathBuf>> {
    let lines = info.lines().filter(|line| !line.is_empty() && !line.starts_with('#'));
    let (sources, rules): (Vec<&str>, Vec<&str>) = lines.partition(|line| line.ends_with(':'));
    let sources: Vec<&str> = sources.iter().filter_map(|line| line.strip_suffix(':')).collect();
    let listed = format!(": {}", sources.join(" "));
    let outputs: Vec<&str> = rules
        .iter()
        .map(|rule| rule.strip_suffix(&listed))
        .collect::<Option<_>>()?;
    let complete = !sources.is_empty() && outputs.iter().any(|output| unescaped(output).ends_with(own));
    complete.then(|| sources.into_iter().map(unescaped).collect())
}

pub(super) fn registry_folder(source: &Path) -> Option<&str> {
    let parts: Vec<&str> = source.iter().filter_map(|part| part.to_str()).collect();
    parts
        .windows(4)
        .filter(|_| source.is_absolute())
        .find_map(|part| match part {
            ["registry", "src", _, folder] => {
                let mut rest = folder.split('-').skip(1);
                rest.any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
                    .then_some(*folder)
            }
            _ => None,
        })
}

pub(super) fn downloaded(source: &Path) -> bool {
    let parts: Vec<&str> = source.iter().filter_map(|part| part.to_str()).collect();
    let git = source.is_absolute() && parts.windows(2).any(|part| part == ["git", "checkouts"]);
    git || registry_folder(source).is_some()
}
