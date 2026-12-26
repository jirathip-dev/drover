use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskUsage {
    pub used_pct: u8,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&p) {
                if meta.is_dir() {
                    stack.push(p);
                } else {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

pub fn mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

pub fn has_recent_mtime(path: &Path, now: SystemTime, window_secs: u64) -> Option<bool> {
    let window = Duration::from_secs(window_secs);
    let is_recent = |m: SystemTime| match now.duration_since(m) {
        Ok(age) => age <= window,
        Err(_) => true,
    };
    let root_meta = std::fs::symlink_metadata(path).ok()?;
    if is_recent(root_meta.modified().ok()?) {
        return Some(true);
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir).ok()?;
        for entry in rd {
            let entry = entry.ok()?;
            let p = entry.path();
            let meta = std::fs::symlink_metadata(&p).ok()?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if is_recent(meta.modified().ok()?) {
                return Some(true);
            }
            if meta.is_dir() {
                stack.push(p);
            }
        }
    }
    Some(false)
}

pub(crate) fn parse_df_pk(output: &str) -> Option<DiskUsage> {
    let line = output.lines().nth(1)?;
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for w in tokens.windows(4) {
        let [total_s, used_s, avail_s, pct_s] = *w else {
            continue;
        };
        let Some(pct_num) = pct_s.strip_suffix('%') else {
            continue;
        };
        let (Ok(total_kib), Ok(_used_kib), Ok(avail_kib), Ok(used_pct)) = (
            total_s.parse::<u64>(),
            used_s.parse::<u64>(),
            avail_s.parse::<u64>(),
            pct_num.parse::<u8>(),
        ) else {
            continue;
        };
        if used_pct <= 100 {
            return Some(DiskUsage {
                used_pct,
                total_bytes: total_kib.saturating_mul(1024),
                available_bytes: avail_kib.saturating_mul(1024),
            });
        }
    }
    None
}

fn existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| p.exists())
}

pub fn disk_usage(path: &Path) -> Option<DiskUsage> {
    let target = existing_ancestor(path)?;
    let out = Command::new("df").arg("-Pk").arg(target).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_df_pk(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::{parse_df_pk, DiskUsage};

    #[test]
    fn disk_use_is_read_from_df_output() {
        let mac_out = "Filesystem   1024-blocks      Used Available Capacity  Mounted on\n\
                       /dev/disk3s5   482746452 370382872  68140204    86%    /System/Volumes/Data\n";
        assert_eq!(
            parse_df_pk(mac_out),
            Some(DiskUsage {
                used_pct: 86,
                total_bytes: 482_746_452 * 1024,
                available_bytes: 68_140_204 * 1024,
            })
        );

        let linux_spaces = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n\
                            map auto_home     1000000    910000     90000      91% /Volumes/My Drive\n";
        assert_eq!(
            parse_df_pk(linux_spaces),
            Some(DiskUsage {
                used_pct: 91,
                total_bytes: 1_000_000 * 1024,
                available_bytes: 90_000 * 1024,
            })
        );
        assert_eq!(parse_df_pk("header only\n"), None);
    }
}
